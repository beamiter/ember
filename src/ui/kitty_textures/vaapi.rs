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
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    thread,
    time::{Duration, Instant},
};

mod vulkan;
pub(super) use vulkan::Lease;

fn requested() -> bool {
    std::env::var_os("JTERM_MEDIA_EMBER").is_some_and(|v| v == "vaapi")
        && std::env::var_os("JTERM_MEDIA_HWACCEL").is_none_or(|v| v == "auto" || v == "vaapi")
}

pub(crate) fn setup(default: &WgpuSetup) -> Option<WgpuSetup> {
    if !requested() || !std::path::Path::new("/dev/dri").is_dir() {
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
}

struct Player {
    source: Weak<Playback>,
    shared: Arc<Mutex<Mailbox>>,
}

struct Mailbox {
    visible: Instant,
    presented: bool,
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
        if !self.presented {
            // Keep both sinks paused while a cold compositor starts up.
            return now.saturating_duration_since(progress) < Duration::from_secs(60);
        }
        now.saturating_duration_since(self.visible) < Duration::from_secs(5)
            && (!playing || now.saturating_duration_since(progress) < Duration::from_secs(10))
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
    ) -> Option<Option<Lease>> {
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
            let shared = Arc::new(Mutex::new(Mailbox {
                visible: Instant::now(),
                presented: false,
                pending: None,
                fallback: false,
                ended: false,
            }));
            let mailbox = shared.clone();
            let weak = Arc::downgrade(playback);
            let worker_source = weak.clone();
            let device = state.device.clone();
            let queue = state.queue.clone();
            let repaint = ctx.clone();
            thread::Builder::new()
                .name("ember-vaapi".to_owned())
                .spawn(move || {
                    let claimed = play(&worker_source, &mailbox, &device, &queue, &repaint, size);
                    if let Ok(mut status) = mailbox.lock() {
                        status.fallback = claimed.is_none();
                        status.ended = true;
                    }
                    drop(permit);
                    repaint.request_repaint();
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
            status.visible = Instant::now();
            // Renew the owner's visibility lease even with no new frame.
            if !status.ended {
                ctx.request_repaint_after(Duration::from_millis(350));
            }
            let ready = status
                .pending
                .take()
                .filter(|lease| lease.belongs_to(state));
            status.presented |= ready.is_some();
            ready
        };
        Some(sample)
    }
}

// Keep VA surfaces through color conversion. Only offer single-plane
// linear layouts that the selected Vulkan device can import and filter.
fn launch(av1: bool, audio: bool, (w, h): (u32, u32), formats: &[vulkan::Format]) -> String {
    let format_list = formats
        .iter()
        .map(|f| f.fourcc())
        .collect::<Vec<_>>()
        .join(",");
    let codec = if av1 { "av1" } else { "h264" };
    let queue = "queue max-size-buffers=12 max-size-bytes=524288 max-size-time=300000000";
    let mut pipeline = format!(
        "appsrc name=input format=bytes block=true max-buffers=8 max-bytes=131072 ! matroskademux name=d \
         d.video_0 ! video/x-{codec},width={w},height={h} ! {queue} ! {codec}parse ! \
         va{codec}dec name=decoder ! video/x-raw(memory:VAMemory),width={w},height={h} ! \
         vapostproc name=convert ! video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=(string){{{format_list}}},width={w},height={h} ! \
         appsink name=video sync=true max-buffers=2 drop=true wait-on-eos=false enable-last-sample=false"
    );
    if audio {
        pipeline.push_str(&format!(
            " d.audio_0 ! audio/x-opus ! {queue} ! opusdec ! audioconvert ! audioresample ! autoaudiosink"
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

fn play(
    source: &Weak<Playback>,
    mailbox: &Arc<Mutex<Mailbox>>,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    ctx: &egui::Context,
    size: (u32, u32),
) -> Option<()> {
    let supported = vulkan::compatible_device(device, size)?;
    let playback = source.upgrade()?;
    let info = media::stream_info(playback.raster())?;
    let audio = info.has_audio && std::env::var_os("JTERM_MEDIA_AUDIO").is_some_and(|v| v == "1");
    gst::init().ok()?;
    let description = launch(info.av1, audio, size, &supported.formats);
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
    let bus = pipeline.bus()?;
    pipeline.set_state(gst::State::Ready).ok()?;
    for name in ["decoder", "convert"] {
        use std::os::unix::fs::MetadataExt;
        let element = pipeline.by_name(name)?;
        element.find_property("device-path")?;
        let path = element.property::<Option<String>>("device-path")?;
        let node = std::fs::metadata(path).ok()?.rdev();
        if (libc::major(node), libc::minor(node)) != supported.node {
            return None;
        }
        let pad = element.static_pad("src")?;
        let available = pad.query_caps(None);
        if available.is_any() || !available.can_intersect(&pad.peer_query_caps(None)) {
            return None;
        }
    }
    // All allocations and plugin discovery are on a worker. Both sinks use
    // the same GStreamer clock, including for variable-rate video.
    pipeline.set_state(gst::State::Paused).ok()?;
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
    let mut imported = false;
    let mut playing = false;
    let mut eos = false;
    let mut preroll: Option<gst::Sample> = None;
    let mut deferred = None;
    loop {
        // Drain the bus even when there is no GLib main loop.
        for msg in bus.iter() {
            match msg.view() {
                gst::MessageView::Error(e) => {
                    log::warn!("VA stream ended: {}", e.error());
                    return Some(());
                }
                gst::MessageView::Eos(_) => eos = true,
                _ => {}
            }
        }
        let Ok(status) = mailbox.lock() else {
            break;
        };
        let attached = source.strong_count() > 0 && Arc::strong_count(mailbox) > 1;
        if !status.live(Instant::now(), last, attached, playing) {
            break;
        }
        let presented = status.presented;
        drop(status);
        if !playing && presented {
            if pipeline.set_state(gst::State::Playing).is_err() {
                break;
            }
            last = Instant::now();
            playing = true;
        }
        let timeout = gst::ClockTime::from_mseconds(50);
        let next = if playing {
            sink.try_pull_sample(timeout)
        } else if imported {
            thread::sleep(Duration::from_millis(8));
            continue;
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
            deferred = Some(sample);
        }
        if deferred.is_some() {
            if Arc::strong_count(&slots) > 4 {
                let _ = device.poll(wgpu::PollType::Poll);
                if Arc::strong_count(&slots) > 4 {
                    thread::sleep(Duration::from_millis(4));
                    continue;
                }
            }
            let sample = deferred.take().expect("one deferred sample");
            let Some(lease) = Lease::import(
                device,
                queue,
                sample,
                size,
                slots.clone(),
                &supported.formats,
            ) else {
                log::warn!("VA producer returned an incompatible or unsignalled DMA-BUF");
                break;
            };
            if !imported {
                log::info!(
                    "VA Vulkan DMA-BUF import active: linear {:?} {}x{}",
                    lease.texture.format(),
                    size.0,
                    size.1
                );
                imported = true;
            }
            last = Instant::now();
            let Ok(mut status) = mailbox.lock() else {
                break;
            };
            let retired = status.pending.replace(lease);
            drop(status);
            drop(retired);
            ctx.request_repaint();
        } else if sink.is_eos() {
            // The last video frame can precede the final Opus packets. Keep
            // the audio clock running until both sinks report completion.
            if eos || !audio {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
    Some(())
}

#[test]
fn passive_poll_preserves_va_binding_and_never_claims_the_stream() {
    let mut streams = Streams::default();
    let image = super::tests::unopened_audio_stream();
    let playback = image.playback.as_ref().unwrap();
    assert!(streams.poll(&image, None).is_none());
    assert!(streams.players.is_empty());

    let last = Instant::now() - Duration::from_secs(1);
    let shared = Arc::new(Mutex::new(Mailbox {
        visible: last,
        presented: false,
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
            status.presented = presented;
            status.ended = ended;
        }
        assert!(matches!(streams.poll(&image, None), Some(None)));
        let status = shared.lock().unwrap();
        assert_eq!(status.visible, last);
        assert_eq!(status.presented, presented);
    }

    shared.lock().unwrap().fallback = true;
    assert!(streams.poll(&image, None).is_none());
    let raster = playback.raster();
    assert!(media::sample_stream(raster, Instant::now(), false).is_some());
    assert!(media::take_stream_input(raster).is_some());
}

#[test]
fn lease_allows_cold_preroll_and_transient_stalls_but_not_detach() {
    let start = Instant::now();
    let mut mailbox = Mailbox {
        visible: start,
        presented: false,
        pending: None,
        ended: false,
        fallback: false,
    };
    let at = |seconds| start + Duration::from_secs(seconds);
    assert!(mailbox.live(at(59), start, true, false));
    assert!(!mailbox.live(at(60), start, true, false));
    assert!(!mailbox.live(at(1), start, false, false));
    mailbox.presented = true;
    assert!(mailbox.live(at(4), start, true, true));
    assert!(!mailbox.live(at(5), start, true, true));
    assert!(!mailbox.live(at(1), start, false, true));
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
                    presented: id % 2 == 0,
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
