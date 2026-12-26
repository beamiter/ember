//! Linux VA → DMA-BUF → Vulkan. No filenames, decoder names or launch strings
//! come from the PTY. Reject incompatible devices before taking the JTS reader.
use super::KittyImage;
use egui_wgpu::{RenderState, WgpuSetup};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::{AppSink, AppSrc};
use jterm_core::inline_media::{self as media, Playback, StreamInput};
use std::{
    collections::HashMap,
    io::{self, Read},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, Weak,
    },
    thread,
    time::{Duration, Instant},
};

mod final_frame;
mod vulkan;
use final_frame::{Finished, Hidden, Retained};
pub(super) use vulkan::Lease;

fn direct_requested() -> bool {
    std::env::var_os("JTERM_MEDIA_EMBER").is_some_and(|v| v == "vaapi-nv12")
}

fn requested() -> bool {
    std::env::var_os("JTERM_MEDIA_EMBER").is_some_and(|v| v == "vaapi" || v == "vaapi-nv12")
        && std::env::var_os("JTERM_MEDIA_HWACCEL").is_none_or(|v| v == "auto" || v == "vaapi")
}

pub(crate) fn setup(default: &WgpuSetup) -> Option<WgpuSetup> {
    if !requested() {
        return None;
    }
    if !std::path::Path::new("/dev/dri").is_dir() {
        log::info!("VA Vulkan unavailable: no /dev/dri, using the regular player");
        return None;
    }
    let WgpuSetup::CreateNew(config) = default else {
        return None;
    };
    let mut config = config.clone();
    config.native_device_factory = Some(vulkan::open_device);
    Some(config.into())
}

#[derive(Default)]
pub(super) struct Streams {
    players: HashMap<u64, Player>,
    workers: Arc<()>,
    retained: Arc<Retained>,
}

struct Player {
    source: Weak<Playback>,
    shared: Arc<Mutex<Mailbox>>,
}

// Record only a flag per visible player. The window must never keep a
// retired player, compressed reader, or Vulkan lease alive.
struct Visit {
    hidden: Arc<Hidden>,
    marked: bool,
}

#[derive(Clone, Default)]
pub(super) struct Visibility(Arc<parking_lot::Mutex<Vec<Visit>>>);

impl Visibility {
    fn mark(&self, hidden: &Arc<Hidden>) {
        let mut visits = self.0.lock();
        if let Some(visit) = visits.iter_mut().find(|v| Arc::ptr_eq(&v.hidden, hidden)) {
            visit.marked = true;
        } else {
            visits.push(Visit {
                hidden: hidden.clone(),
                marked: true,
            });
        }
    }

    pub(super) fn discard(&self) {
        for visit in self.0.lock().iter_mut() {
            visit.marked = false;
        }
    }

    pub(super) fn finish(&self) {
        self.0.lock().retain_mut(|visit| {
            let visible = std::mem::take(&mut visit.marked);
            visit.hidden.set(!visible);
            visible
        });
    }
}

struct Mailbox {
    visible: Instant,
    hidden: Arc<Hidden>,
    submitted: Arc<AtomicUsize>,
    pending: Option<Lease>,
    // Before stream ownership transfers, failure leaves FFmpeg available.
    fallback: bool,
    ended: bool,
}

impl Mailbox {
    fn live(&self, now: Instant, progress: Instant, attached: bool, playing: bool) -> bool {
        if !attached {
            return false;
        }
        if self.submitted.load(Ordering::Acquire) == 0 {
            // Keep both sinks paused while a cold compositor starts up.
            return now.saturating_duration_since(progress) < Duration::from_secs(60);
        }
        let visibility_lease = if self.hidden.get() {
            final_frame::HIDDEN_LEASE
        } else {
            Duration::from_secs(5)
        };
        now.saturating_duration_since(self.visible) < visibility_lease
            && (!playing || now.saturating_duration_since(progress) < Duration::from_secs(10))
    }
}

pub(super) struct Frame {
    pub(super) lease: Lease,
    pub(super) submitted: Arc<AtomicUsize>,
}

struct Wake {
    ctx: egui::Context,
    viewport: egui::ViewportId,
    revision: u64,
}

impl Wake {
    fn notify(&self) {
        // The frame is already ready. A zero delay also schedules a second,
        // redundant settling pass. Target the owner even during a child pass.
        self.ctx
            .request_repaint_after_for(Duration::from_nanos(1), self.viewport);
    }
}

impl Streams {
    pub(super) fn prune(&mut self) {
        self.players.retain(|_, p| p.source.strong_count() > 0);
    }

    // The UI is the only allocator. A worker holds its permit until play()
    // returns, even if the placement disappears while it is winding down.
    // Retained final frames and failed probes keep their records, not permits.
    fn reserve_worker(&mut self) -> Option<Arc<()>> {
        const MAX_WORKERS: usize = 4;
        // One reference belongs to Streams itself.
        (Arc::strong_count(&self.workers) <= MAX_WORKERS).then(|| self.workers.clone())
    }

    // None: use FFmpeg. Some(None): no new texture since the previous draw.
    pub(super) fn poll(
        &mut self,
        image: &KittyImage,
        owner: Option<(&RenderState, &egui::Context)>,
        visibility: Option<&Visibility>,
    ) -> Option<Option<Frame>> {
        let Some((state, ctx)) = owner else {
            // A hidden root or observer may reuse an existing VA binding, but
            // cannot start a worker, renew visibility or consume its preroll.
            // A failed probe leaves the shared FFmpeg preview available.
            let player = self.players.get(&image.revision)?;
            let status = player.shared.lock().ok()?;
            return (!status.fallback).then_some(None);
        };
        if !state
            .device
            .features()
            .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF)
            || !requested()
        {
            return None;
        }
        let playback = image.playback.as_ref()?;
        let size = (image.width, image.height);
        if !self.players.contains_key(&image.revision) {
            let permit = self.reserve_worker()?;
            let retained = self.retained.clone();
            let shared = Arc::new(Mutex::new(Mailbox {
                visible: Instant::now(),
                hidden: Arc::new(Hidden::new(visibility.is_some())),
                submitted: Arc::default(),
                pending: None,
                fallback: false,
                ended: false,
            }));
            let mailbox = shared.clone();
            let weak = Arc::downgrade(playback);
            let worker_source = weak.clone();
            let device = state.device.clone();
            let queue = state.queue.clone();
            let repaint = Wake {
                ctx: ctx.clone(),
                viewport: ctx.viewport_id(),
                revision: image.revision,
            };
            thread::Builder::new()
                .name("ember-vaapi".to_owned())
                .spawn(move || {
                    let claimed = play(&worker_source, &mailbox, &device, &queue, &repaint, size);
                    // play() has already stopped the pipeline and released its
                    // audio sink. Waiting for a tab must not occupy a decoder.
                    drop(permit);
                    let fallback = claimed.is_none();
                    if fallback {
                        log::info!(
                            "VA Vulkan probe declined before stream claim: revision={}",
                            repaint.revision
                        );
                    }
                    if let Some(Finished::Hidden(frame)) = claimed {
                        frame.restore(&retained, &worker_source, &mailbox, &device, &queue, size);
                    }
                    let Ok(mut status) = mailbox.lock() else {
                        return;
                    };
                    status.fallback = fallback;
                    status.ended = true;
                    let notify = fallback || !status.hidden.get();
                    drop(status);
                    if notify {
                        repaint.notify();
                    }
                })
                .ok()?;
            self.players.insert(
                image.revision,
                Player {
                    source: weak,
                    shared,
                },
            );
        }
        let player = self.players.get(&image.revision)?;
        let sample = {
            let mut status = player.shared.lock().ok()?;
            if status.fallback {
                return None;
            }
            if let Some(window) = visibility {
                window.mark(&status.hidden);
            }
            status.visible = Instant::now();
            // Renew the owner's visibility lease even with no new frame.
            if !status.ended {
                ctx.request_repaint_after(Duration::from_millis(350));
            }
            let ready = status
                .pending
                .take()
                .filter(|lease| lease.belongs_to(state));
            // Handing a texture to egui does not submit it. An offscreen or
            // discarded pass must not start either sink's playback clock.
            ready.map(|lease| Frame {
                lease,
                submitted: status.submitted.clone(),
            })
        };
        Some(sample)
    }
}

// Direct VA exports have a separate caps path. Never let negotiation
// silently add a converter or supply CPU memory instead of a DMA-BUF.
fn launch(av1: bool, audio: bool, (w, h): (u32, u32), formats: &[vulkan::Format]) -> String {
    let format_list = formats
        .iter()
        .map(|f| f.fourcc())
        .collect::<Vec<_>>()
        .join(",");
    let codec = if av1 { "av1" } else { "h264" };
    let direct = formats == [vulkan::Format::Nv12];
    let (convert, color) = if direct {
        (String::new(), ",colorimetry=(string){bt601,bt709},chroma-site=(string){mpeg2,jpeg},interlace-mode=progressive")
    } else {
        (
            format!(
                "video/x-raw(memory:VAMemory),width={w},height={h} ! vapostproc name=convert ! "
            ),
            "",
        )
    };
    let queue = "queue max-size-buffers=12 max-size-bytes=524288 max-size-time=300000000";
    let mut pipeline = format!(
        "appsrc name=input format=bytes block=true max-buffers=8 max-bytes=131072 ! matroskademux name=d \
         d.video_0 ! video/x-{codec},width={w},height={h} ! {queue} ! {codec}parse ! \
         va{codec}dec name=decoder ! {convert}video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=(string){{{format_list}}},width={w},height={h}{color} ! \
         appsink name=video sync=true max-buffers=2 drop=true wait-on-eos=false enable-last-sample=false"
    );
    if audio {
        pipeline.push_str(&format!(
            " d.audio_0 ! audio/x-opus ! {queue} ! opusdec ! audioconvert ! audioresample ! volume name=audio_gate mute=true ! autoaudiosink"
        ));
    }
    pipeline
}

struct Running(gst::Pipeline, Arc<AtomicBool>);
impl Drop for Running {
    fn drop(&mut self) {
        self.1.store(true, Ordering::Release);
        // Unblocks appsrc if its reader is waiting for a full queue.
        let _ = self.0.set_state(gst::State::Null);
    }
}

fn supports_direct(available: &gst::CapsRef, wanted: &gst::CapsRef) -> bool {
    // A wildcard source-pad template says nothing about the actual driver's
    // DMA-BUF formats. Test the explicit structure together with its features.
    !wanted.is_any()
        && available.iter_with_features().any(|(s, features)| {
            !features.is_any()
                && features.contains("memory:DMABuf")
                && s.has_field("drm-format")
                && gst::Caps::builder_full()
                    .structure_with_features(s.to_owned(), features.to_owned())
                    .build()
                    .can_intersect(wanted)
        })
}

fn prepare(
    av1: bool,
    audio: bool,
    size: (u32, u32),
    formats: &[vulkan::Format],
    render_node: (u32, u32),
) -> Option<(Running, AppSrc, AppSink)> {
    if formats.is_empty() {
        return None;
    }
    let description = launch(av1, audio, size, formats);
    let pipeline = gst::parse::launch(&description)
        .ok()?
        .downcast::<gst::Pipeline>()
        .ok()?;
    let running = Running(pipeline, Arc::new(AtomicBool::new(false)));
    let pipeline = &running.0;
    let input = pipeline.by_name("input")?.downcast::<AppSrc>().ok()?;
    let sink = pipeline.by_name("video")?.downcast::<AppSink>().ok()?;
    sink.set_callbacks(
        gstreamer_app::AppSinkCallbacks::builder()
            .propose_allocation(|_, query| {
                query.add_allocation_meta::<gstreamer_video::VideoMeta>(None);
                true
            })
            .build(),
    );

    pipeline.set_state(gst::State::Ready).ok()?;
    for name in ["decoder", "convert"] {
        if name == "convert" && formats == [vulkan::Format::Nv12] {
            continue;
        }
        use std::os::unix::fs::MetadataExt;
        let element = pipeline.by_name(name)?;
        element.find_property("device-path")?;
        let path = element.property::<Option<String>>("device-path")?;
        let node = std::fs::metadata(path).ok()?.rdev();
        if (libc::major(node), libc::minor(node)) != render_node {
            return None;
        }
        let pad = element.static_pad("src")?;
        let available = pad.query_caps(None);
        let wanted = pad.peer_query_caps(None);
        if available.is_any()
            || !available.can_intersect(&wanted)
            || (formats == [vulkan::Format::Nv12] && !supports_direct(&available, &wanted))
        {
            return None;
        }
    }
    // All allocations and plugin discovery are on a worker. Both sinks use
    // the same GStreamer clock, including for variable-rate video.
    pipeline.set_state(gst::State::Paused).ok()?;
    Some((running, input, sink))
}

// The decoder worker owns all calls into GStreamer. Re-read visibility after
// pulling a sample because the sink may have waited across a tab switch.
struct Outputs {
    hidden: Arc<Hidden>,
    gate: Option<gst::Element>,
    muted: bool,
}

impl Outputs {
    fn hidden(&mut self) -> bool {
        let hidden = self.hidden.get();
        if self.muted != hidden {
            if let Some(gate) = &self.gate {
                gate.set_property("mute", hidden);
            }
            self.muted = hidden;
        }
        hidden
    }

    fn take_visible<T>(&mut self, deferred: &mut Option<T>) -> Option<T> {
        if self.hidden() {
            None
        } else {
            deferred.take()
        }
    }
}

fn play(
    source: &Weak<Playback>,
    mailbox: &Arc<Mutex<Mailbox>>,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    wake: &Wake,
    size: (u32, u32),
) -> Option<Finished> {
    let supported = vulkan::compatible_device(device, size)?;
    let playback = source.upgrade()?;
    let info = media::stream_info(playback.raster())?;
    let audio = info.has_audio && std::env::var_os("JTERM_MEDIA_AUDIO").is_some_and(|v| v == "1");
    gst::init().ok()?;
    // No compressed bytes have been consumed yet. If the requested VA
    // decoder cannot export NV12, retain the original postprocessor path.
    let direct = [vulkan::Format::Nv12];
    let ((running, input, sink), formats) = [direct.as_slice(), supported.formats.as_slice()]
        .into_iter()
        .filter(|f| *f != direct || supported.direct_nv12)
        .find_map(|formats| {
            prepare(info.av1, audio, size, formats, supported.node).map(|ready| (ready, formats))
        })?;
    let pipeline = &running.0;
    let bus = pipeline.bus()?;
    // Probe the control before taking ownership of the compressed stream.
    // Both tracks keep running on the same clock behind a muted volume.
    let gate = if audio {
        let gate = pipeline.by_name("audio_gate")?;
        gate.find_property("mute")?;
        Some(gate)
    } else {
        None
    };
    let mut outputs = Outputs {
        hidden: mailbox.lock().ok()?.hidden.clone(),
        gate,
        muted: true,
    };
    let converter = if formats == direct {
        "shader"
    } else {
        "vapostproc"
    };
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let stopped = running.1.clone();
    thread::Builder::new()
        .name("ember-va-feed".into())
        .spawn(move || {
            if let Ok(reader) = rx.recv() {
                feed(reader, input, stopped);
            }
        })
        .ok()?;
    if Arc::strong_count(mailbox) <= 1 {
        return None;
    }
    let reader = media::take_stream_input(playback.raster())?;
    drop(playback);
    let _ = tx.send(reader);
    let mut last = Instant::now();
    // Count the visible surface, the mailbox and all in-flight releases.
    // One reference stays on this worker and at most four belong to frames.
    let slots = Arc::new(());
    let mut imported = 0_u64;
    let mut replaced = 0_u64;
    let mut superseded = 0_u64;
    let mut fence_retries = 0_u64;
    let mut repeated = 0_u64;
    let revision = wake.revision;
    let mut playing = false;
    let mut eos = false;
    let mut preroll: Option<gst::Sample> = None;
    let mut deferred = None;
    let mut finished = Finished::Done;
    let reason = 'playback: loop {
        // Drain the bus even when there is no GLib main loop.
        for msg in bus.iter() {
            match msg.view() {
                gst::MessageView::Error(e) => {
                    log::warn!("VA stream ended: {}", e.error());
                    break 'playback "pipeline-error";
                }
                gst::MessageView::Eos(_) => eos = true,
                _ => {}
            }
        }
        let Ok(status) = mailbox.lock() else {
            break "mailbox-error";
        };
        let attached = source.strong_count() > 0 && Arc::strong_count(mailbox) > 1;
        if !status.live(Instant::now(), last, attached, playing) {
            break if attached {
                "lease-expired"
            } else {
                "detached"
            };
        }
        let presented = status.submitted.load(Ordering::Acquire) > 0;
        let last_visible = status.visible;
        drop(status);
        let hidden = outputs.hidden();
        if !playing && presented {
            if pipeline.set_state(gst::State::Playing).is_err() {
                break "clock-error";
            }
            log::info!(
                "VA Vulkan DMA-BUF first frame submitted: revision={revision} audio={audio}"
            );
            last = Instant::now();
            playing = true;
        }
        let timeout = if deferred.is_some() && !hidden {
            gst::ClockTime::ZERO
        } else {
            gst::ClockTime::from_mseconds(50)
        };
        let next = if playing {
            sink.try_pull_sample(timeout)
        } else if imported != 0 {
            thread::sleep(Duration::from_millis(8));
            continue;
        } else if deferred.is_some() {
            None // Retry the exact preroll surface until it becomes readable.
        } else {
            sink.try_pull_preroll(timeout)
        };
        if let Some(sample) = next {
            // The preroll buffer is normally also the first playing sample.
            // Avoid acquiring the same foreign image twice.
            if let Some(first) = preroll.take() {
                if first
                    .buffer()
                    .zip(sample.buffer())
                    .is_some_and(|(a, b)| std::ptr::eq(a, b))
                {
                    continue;
                }
            }
            if !playing {
                preroll = Some(sample.clone());
            }
            // Never stall the compressed/audio queues behind a late paint.
            // Retain only the newest sample, including the final one at EOS.
            if deferred.replace(sample).is_some() {
                superseded += 1;
            }
            if hidden {
                last = Instant::now();
            }
        }
        // Keep draining the decoder while hidden. The only retained sample
        // is the most recent one, including at EOS. Do not wait on fences,
        // allocate an imported surface or wake the renderer for it.
        if outputs.hidden() {
            if playing && sink.is_eos() && (eos || !audio) {
                // There is no more decoder progress to renew the watchdog.
                // Carry only the last producer-owned sample out of play().
                finished = Finished::at_eos(deferred, &slots, formats, last_visible);
                break "hidden-eos";
            }
            if !playing || sink.is_eos() {
                thread::sleep(Duration::from_millis(8));
            }
            continue;
        }
        if deferred.is_some() {
            if Arc::strong_count(&slots) > 4 {
                let _ = device.poll(wgpu::PollType::Poll);
                if Arc::strong_count(&slots) > 4 {
                    thread::sleep(Duration::from_millis(4));
                    continue;
                }
            }
            let Some(sample) = outputs.take_visible(&mut deferred) else {
                continue;
            };
            let lease = match Lease::import(device, queue, &sample, size, slots.clone(), formats) {
                Ok(lease) => lease,
                Err(vulkan::ImportError::Pending) => {
                    deferred = Some(sample);
                    fence_retries += 1;
                    continue;
                }
                Err(vulkan::ImportError::AlreadyAcquired) if playing => {
                    // Repeated presentations can reference the same surface
                    // via a distinct buffer or fd. Keep the current picture
                    // and let queued releases run instead of reacquiring.
                    repeated += 1;
                    let _ = device.poll(wgpu::PollType::Poll);
                    continue;
                }
                Err(error) => {
                    log::warn!("VA producer returned a rejected DMA-BUF: revision={revision} stage={error:?}");
                    break "import-error";
                }
            };
            if imported == 0 {
                log::info!(
                    "VA Vulkan DMA-BUF import active: linear {:?} {}x{}",
                    lease.texture.format(),
                    size.0,
                    size.1,
                );
                log::info!(
                    "VA Vulkan stream path: revision={revision} codec={} format={:?} node={}:{} converter={converter}",
                    if info.av1 { "av1" } else { "h264" },
                    lease.texture.format(),
                    supported.node.0,
                    supported.node.1,
                );
            }
            imported += 1;
            last = Instant::now();
            let Ok(mut status) = mailbox.lock() else {
                break "mailbox-error";
            };
            let retired = status.pending.replace(lease);
            drop(status);
            if retired.is_some() {
                replaced += 1;
            }
            drop(retired);
            // A fence can span the switch. Keep the completed import in its
            // existing one-slot mailbox without waking a hidden tab. This
            // also preserves an unsubmitted preroll on a cold surface.
            if !outputs.hidden() {
                wake.notify();
            }
        } else if sink.is_eos() {
            // The last video frame can precede the final Opus packets. Keep
            // the audio clock running until both sinks report completion.
            if eos || !audio {
                break "eos";
            }
            thread::sleep(Duration::from_millis(10));
        }
    };
    // The final texture can outlive the pipeline and be submitted later.
    if let Ok(status) = mailbox.lock() {
        let submitted = status.submitted.load(Ordering::Acquire);
        log::info!("VA Vulkan stream stopped: revision={revision} reason={reason} imported={imported} submitted_at_stop={submitted} pending_replaced={replaced} deferred_replaced={superseded} fence_retries={fence_retries} duplicate_surface={repeated}");
    }
    Some(finished)
}

#[test]
fn frame_ready_requests_one_pass_in_the_owning_viewport() {
    let wake = Wake {
        ctx: egui::Context::default(),
        viewport: egui::ViewportId::from_hash_of("video"),
        revision: 1,
    };
    let paint = |notify| {
        let mut input = egui::RawInput {
            viewport_id: wake.viewport,
            ..Default::default()
        };
        input.viewports.insert(wake.viewport, Default::default());
        let mut output = wake.ctx.run_ui(input, |_| {
            if notify {
                wake.notify();
            }
        });
        output.textures_delta.clear();
        output.viewport_output[&wake.viewport].repaint_delay
    };
    for _ in 0..4 {
        paint(false);
    }
    assert_eq!(paint(true), Duration::ZERO);
    assert_eq!(paint(false), Duration::MAX);
}

#[test]
fn passive_poll_preserves_va_binding_and_never_claims_the_stream() {
    let mut streams = Streams::default();
    let image = super::tests::unopened_audio_stream();
    let playback = image.playback.as_ref().unwrap();
    assert!(streams.poll(&image, None, None).is_none());
    assert!(streams.players.is_empty());

    let last = Instant::now() - Duration::from_secs(1);
    let shared = Arc::new(Mutex::new(Mailbox {
        visible: last,
        hidden: Arc::default(),
        submitted: Arc::default(),
        pending: None,
        fallback: false,
        ended: false,
    }));
    streams.players.insert(
        image.revision,
        Player {
            source: Arc::downgrade(playback),
            shared: shared.clone(),
        },
    );
    // Reuse the last binding while probing, playing and after EOS.
    for (presented, ended) in [(false, false), (true, false), (true, true)] {
        {
            let mut status = shared.lock().unwrap();
            status
                .submitted
                .store(usize::from(presented), Ordering::Release);
            status.ended = ended;
        }
        assert!(matches!(streams.poll(&image, None, None), Some(None)));
        let status = shared.lock().unwrap();
        assert_eq!(status.visible, last);
        assert_eq!(status.submitted.load(Ordering::Acquire) > 0, presented);
    }

    shared.lock().unwrap().fallback = true;
    assert!(streams.poll(&image, None, None).is_none());
    let raster = playback.raster();
    assert!(media::sample_stream(raster, Instant::now(), false).is_some());
    assert!(media::take_stream_input(raster).is_some());
}

#[test]
fn only_committed_visible_placements_enable_import_and_audio() {
    let window = Visibility::default();
    let hidden = Arc::new(Hidden::new(true));
    let other = Arc::new(Hidden::new(true));
    let mut outputs = Outputs {
        hidden: hidden.clone(),
        gate: None,
        muted: true,
    };
    let mut frame = Some(1);
    window.mark(&hidden);
    window.discard();
    window.mark(&other);
    window.finish();
    assert!(outputs.take_visible(&mut frame).is_none());
    assert!(outputs.muted);
    assert_eq!(frame, Some(1));
    assert!(!other.get());

    window.mark(&hidden);
    window.mark(&hidden);
    window.finish();
    assert!(other.get());
    assert_eq!(outputs.take_visible(&mut frame), Some(1));
    assert!(!outputs.muted);
    window.discard();
    assert!(
        !outputs.hidden(),
        "discard alone does not revoke the last pass"
    );
    window.finish();
    frame = Some(2);
    assert!(outputs.take_visible(&mut frame).is_none());
    assert!(outputs.muted);
    assert_eq!(frame.replace(3), Some(2));
    window.mark(&hidden);
    assert!(outputs.take_visible(&mut frame).is_none());
    window.finish();
    assert_eq!(outputs.take_visible(&mut frame), Some(3));
    assert!(!outputs.muted);
}

#[test]
#[ignore = "requires the GStreamer volume plugin"]
fn gstreamer_volume_follows_hidden_and_resumed_video() {
    gst::init().unwrap();
    let gate = gst::ElementFactory::make("volume")
        .property("mute", true)
        .build()
        .unwrap();
    let hidden = Arc::new(Hidden::new(true));
    let mut outputs = Outputs {
        hidden: hidden.clone(),
        gate: Some(gate.clone()),
        muted: true,
    };
    for muted in [true, false, true, true, false] {
        hidden.set(muted);
        assert_eq!(outputs.hidden(), muted);
        assert_eq!(gate.property::<bool>("mute"), muted);
    }
}

#[test]
fn lease_allows_cold_preroll_and_transient_stalls_but_not_detach() {
    let start = Instant::now();
    let mut mailbox = Mailbox {
        visible: start,
        hidden: Arc::default(),
        submitted: Arc::default(),
        pending: None,
        ended: false,
        fallback: false,
    };
    let at = |seconds| start + Duration::from_secs(seconds);
    assert!(mailbox.live(at(59), start, true, false));
    assert!(!mailbox.live(at(60), start, true, false));
    assert!(!mailbox.live(at(1), start, false, false));
    mailbox.submitted.store(1, Ordering::Release);
    assert!(mailbox.live(at(4), start, true, true));
    assert!(!mailbox.live(at(5), start, true, true));
    mailbox.hidden.set(true);
    assert!(mailbox.live(at(59), at(58), true, true));
    assert!(!mailbox.live(at(60), at(59), true, true));
    assert!(!mailbox.live(at(12), start, true, true));
    assert!(!mailbox.live(at(1), start, false, true));
    mailbox.hidden.set(false);
    mailbox.visible = at(59);
    assert!(mailbox.live(at(59), start, true, false));
    assert!(!mailbox.live(at(59), start, true, true));
}

// Read the compressed packet directly into the buffer handed to appsrc.
// Bound both the byte count and the number of partially filled allocations.
fn read_packet(stream: &mut impl Read) -> io::Result<gst::Buffer> {
    let mut packet = gst::Buffer::with_size(32768).map_err(io::Error::other)?;
    let buffer = packet.get_mut().expect("fresh appsrc buffer");
    let bytes = stream.read(
        buffer
            .map_writable()
            .map_err(io::Error::other)?
            .as_mut_slice(),
    )?;
    buffer.set_size(bytes);
    Ok(packet)
}

fn feed(mut stream: StreamInput, src: AppSrc, stopped: Arc<AtomicBool>) {
    while !stopped.load(Ordering::Acquire) {
        match read_packet(&mut stream) {
            Ok(packet) if packet.size() == 0 => break,
            Ok(packet) => {
                if src.push_buffer(packet).is_err() {
                    return;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
            Err(_) => break,
        }
    }
    let _ = src.end_of_stream();
}

#[test]
fn appsrc_owns_the_original_packet_allocation() {
    gst::init().unwrap();
    struct Probe(usize);
    impl Read for Probe {
        fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
            self.0 = data.as_ptr() as usize;
            data[..3].copy_from_slice(b"jts");
            Ok(3)
        }
    }
    let mut reader = Probe(0);
    let packet = read_packet(&mut reader).unwrap();
    let bytes = packet.map_readable().unwrap();
    assert_eq!(bytes.as_slice(), b"jts");
    assert_eq!(bytes.as_slice().as_ptr() as usize, reader.0);
    assert_eq!(read_packet(&mut io::empty()).unwrap().size(), 0);
}

#[test]
fn direct_caps_exclude_unsupported_layouts_before_stream_claim() {
    gst::init().unwrap();
    for av1 in [false, true] {
        let text = launch(av1, true, (320, 180), &[vulkan::Format::Nv12]);
        assert!(!text.contains("vapostproc"));
        assert!(!text.contains("memory:VAMemory"));
        let wanted: gst::Caps = text
            .split(" ! ")
            .find(|s| s.starts_with("video/x-raw(memory:DMABuf)"))
            .unwrap()
            .parse()
            .unwrap();
        let prefix = "video/x-raw(memory:DMABuf),format=DMA_DRM";
        let source = |tail: &str| format!("{prefix}{tail}").parse::<gst::Caps>().unwrap();
        assert!(supports_direct(
            &source(",drm-format=(string){NV12,AB24}"),
            &wanted
        ));
        assert!(!supports_direct(&gst::Caps::new_any(), &wanted));
        for tail in [
            "",
            ",drm-format=P010",
            ",drm-format=NV12:0x0100000000000002",
            ",drm-format=NV12,colorimetry=bt2020",
            ",drm-format=NV12,width=640",
        ] {
            assert!(!supports_direct(&source(tail), &wanted));
        }
    }
}

#[test]
fn va_chain_is_explicit_and_never_admits_system_memory() {
    gst::init().unwrap();
    let formats = [vulkan::Format::Ar24, vulkan::Format::Ab24];
    for av1 in [true, false] {
        let text = launch(av1, false, (320, 180), &formats);
        assert!(text.contains(if av1 { "vaav1dec" } else { "vah264dec" }));
        assert!(text.contains("memory:VAMemory"));
        assert!(text
            .contains("appsrc name=input format=bytes block=true max-buffers=8 max-bytes=131072"));
        assert!(text.contains("memory:DMABuf),format=DMA_DRM,drm-format=(string){AR24,AB24}"));
        let caps = text
            .split(" ! ")
            .find(|s| s.starts_with("video/x-raw(memory:DMABuf)"))
            .unwrap();
        let caps: gst::Caps = caps.parse().unwrap();
        for format in ["AR24", "AB24", "NV12", "XR24", "AB24:0x0100000000000002"] {
            let candidate: gst::Caps = format!("video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format={format},width=320,height=180").parse().unwrap();
            assert_eq!(
                caps.can_intersect(&candidate),
                matches!(format, "AR24" | "AB24")
            );
        }
        assert!(!text.contains("audio_0"));
        assert!(!text.contains("decodebin"));
        let rgba_only = launch(av1, true, (320, 180), &formats[1..]);
        assert!(rgba_only.contains("audio/x-opus"));
        assert!(rgba_only.contains("volume name=audio_gate mute=true"));
        assert!(rgba_only.contains("drm-format=(string){AB24}"));
        assert!(!rgba_only.contains("AR24"));
    }
}

#[test]
fn completed_streams_and_failed_probes_do_not_consume_worker_permits() {
    let mut streams = Streams::default();
    for id in 0..8 {
        streams.players.insert(
            id,
            Player {
                source: Weak::new(),
                shared: Arc::new(Mutex::new(Mailbox {
                    visible: Instant::now(),
                    hidden: Arc::default(),
                    submitted: Arc::new(AtomicUsize::new(usize::from(id % 2 == 0))),
                    pending: None,
                    fallback: id % 2 != 0,
                    ended: true,
                })),
            },
        );
    }
    let mut running: Vec<_> = (0..4).map(|_| streams.reserve_worker().unwrap()).collect();
    assert_eq!(streams.players.len(), 8);
    assert!(streams.reserve_worker().is_none());
    running.pop();
    running.push(streams.reserve_worker().unwrap());
    assert_eq!(streams.players.len(), 8);
    streams.prune();
    assert!(streams.players.is_empty());
    assert!(streams.reserve_worker().is_none());
    drop(running);
    assert!(streams.reserve_worker().is_some());
}
