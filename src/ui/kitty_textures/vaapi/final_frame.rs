//! A hidden decoder at EOS has no more progress to report. Stop both
//! sinks, return its worker permit, and keep only the producer's last
//! sample for the remainder of the tab's visibility lease.
use super::{vulkan, Lease, Mailbox, Playback};
use gstreamer as gst;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    thread,
    time::{Duration, Instant},
};

pub(super) const HIDDEN_LEASE: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Hidden {
    value: AtomicBool,
    waiter: parking_lot::Mutex<Option<thread::Thread>>,
}

impl Hidden {
    pub(super) fn new(value: bool) -> Self {
        Self {
            value: AtomicBool::new(value),
            ..Default::default()
        }
    }

    pub(super) fn get(&self) -> bool {
        self.value.load(Ordering::Acquire)
    }

    pub(super) fn set(&self, hidden: bool) {
        let was_hidden = self.value.swap(hidden, Ordering::AcqRel);
        if was_hidden && !hidden {
            if let Some(waiter) = self.waiter.lock().take() {
                waiter.unpark();
            }
        }
    }

    fn wait_visible(&self, last_visible: Instant, attached: impl Fn() -> bool) -> bool {
        while attached() {
            let left = HIDDEN_LEASE.saturating_sub(last_visible.elapsed());
            if left.is_zero() {
                return false;
            }
            // Check under the waiter lock so a commit cannot lose its
            // wake between the visibility check and the registration.
            let mut waiter = self.waiter.lock();
            if !self.get() {
                return true;
            }
            *waiter = Some(thread::current());
            drop(waiter);
            // A deleted image may never be observed by another UI pass.
            thread::park_timeout(left.min(Duration::from_secs(1)));
            self.waiter.lock().take();
        }
        false
    }
}

// A separate bounded pool prevents a sequence of hidden endings from
// retaining unbounded VA allocations or reserving all decoder slots.
#[derive(Default)]
pub(super) struct Retained(parking_lot::Mutex<Arc<()>>);

impl Retained {
    fn reserve(&self) -> Option<Arc<()>> {
        let slots = self.0.lock();
        (Arc::strong_count(&slots) <= 4).then(|| Arc::clone(&slots))
    }
}

pub(super) enum Finished {
    Done,
    Hidden(FinalFrame),
}

pub(super) struct FinalFrame {
    sample: gst::Sample,
    slots: Arc<()>,
    formats: Vec<vulkan::Format>,
    last_visible: Instant,
}

impl Finished {
    pub(super) fn at_eos(
        sample: Option<gst::Sample>,
        slots: &Arc<()>,
        formats: &[vulkan::Format],
        last_visible: Instant,
    ) -> Self {
        match sample {
            Some(sample) => Self::Hidden(FinalFrame {
                sample,
                slots: slots.clone(),
                formats: formats.to_vec(),
                last_visible,
            }),
            None => Self::Done,
        }
    }
}

impl FinalFrame {
    pub(super) fn restore(
        self,
        retained: &Retained,
        source: &Weak<Playback>,
        mailbox: &Arc<Mutex<Mailbox>>,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        size: (u32, u32),
    ) {
        // An older pending import has never been handed to the UI.
        // Release it outside the lock before retaining the final sample.
        let (hidden, retired) = match mailbox.lock() {
            Ok(mut status) => (status.hidden.clone(), status.pending.take()),
            Err(_) => return,
        };
        drop(retired);
        let Some(_permit) = retained.reserve() else {
            log::warn!("VA hidden final frame limit reached");
            return;
        };
        let attached = || source.strong_count() > 0 && Arc::strong_count(mailbox) > 1;
        while hidden.wait_visible(self.last_visible, attached) {
            // The same per-stream limit and fence checks apply after EOS.
            if Arc::strong_count(&self.slots) > 4 {
                let _ = device.poll(wgpu::PollType::Poll);
                thread::sleep(Duration::from_millis(4));
                continue;
            }
            match Lease::import(
                device,
                queue,
                &self.sample,
                size,
                self.slots.clone(),
                &self.formats,
            ) {
                Ok(lease) => {
                    // Producer fences can span another tab switch. Keep
                    // the lease bounded even if the user never returns.
                    if hidden.wait_visible(self.last_visible, attached) {
                        if let Ok(mut status) = mailbox.lock() {
                            status.pending = Some(lease);
                        }
                    }
                    return;
                }
                Err(vulkan::ImportError::Pending) => continue,
                // A repeated final picture can already be held by the UI.
                Err(vulkan::ImportError::AlreadyAcquired) => return,
                Err(error) => {
                    log::warn!("VA final surface rejected after EOS: {error:?}");
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Running, Streams, Visibility};
    use super::*;
    use gst::prelude::*;
    use gstreamer_app::{AppSink, AppSrc};

    #[test]
    fn hidden_eos_keeps_the_last_sample_after_pipeline_teardown_and_idle_timeout() {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let stopped = Arc::new(AtomicBool::new(false));
        let running = Running(pipeline.clone(), stopped.clone());
        let src = AppSrc::builder().build();
        let sink = AppSink::builder()
            .sync(false)
            .wait_on_eos(false)
            .enable_last_sample(false)
            .build();
        pipeline.add(&src).unwrap();
        pipeline.add(&sink).unwrap();
        src.link(&sink).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        for size in [8, 16] {
            src.push_buffer(gst::Buffer::with_size(size).unwrap())
                .unwrap();
        }
        src.end_of_stream().unwrap();
        let mut deferred = None;
        while let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_seconds(3)) {
            deferred = Some(sample);
        }
        assert!(sink.is_eos());
        // BufferRef::to_owned copies the mini-object. Record the address
        // without creating another owner that could outlive the pipeline.
        let last = deferred.as_ref().unwrap().buffer().unwrap();
        assert_eq!(last.size(), 16);
        let address = last.as_ptr();
        let slots = Arc::new(());
        let formats = [vulkan::Format::Nv12];
        // Past the 10 s progress watchdog, inside the hidden tab lease.
        let previous = Instant::now() - Duration::from_secs(11);
        let Finished::Hidden(frame) = Finished::at_eos(deferred, &slots, &formats, previous) else {
            panic!("lost the held sample");
        };
        drop((running, src, sink));
        assert!(stopped.load(Ordering::Acquire));
        assert_eq!(pipeline.current_state(), gst::State::Null);
        drop(pipeline);

        let window = Visibility::default();
        let hidden = Arc::new(Hidden::new(true));
        let signal = hidden.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            assert!(signal.wait_visible(frame.last_visible, || tx.send(()).is_ok()));
            frame
        });
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
        window.mark(&hidden);
        window.discard();
        window.finish();
        assert!(hidden.get());
        window.mark(&hidden);
        window.finish();
        let frame = worker.join().unwrap();
        let restored = frame.sample.buffer().unwrap();
        assert_eq!(restored.as_ptr(), address);
        assert_eq!(restored.size(), 16);
        assert_eq!(frame.formats, formats);
        assert!(Arc::ptr_eq(&frame.slots, &slots));
    }

    #[test]
    fn expired_or_deleted_hidden_samples_cannot_reach_import() {
        let hidden = Hidden::new(true);
        assert!(!hidden.wait_visible(Instant::now(), || false));
        let expired = Instant::now() - HIDDEN_LEASE;
        assert!(!hidden.wait_visible(expired, || true));
        assert!(!Hidden::default().wait_visible(expired, || true));
        assert!(matches!(
            Finished::at_eos(None, &Arc::new(()), &[], expired),
            Finished::Done
        ));
    }

    #[test]
    fn hidden_endings_are_bounded_independently_of_running_decoders() {
        let mut streams = Streams::default();
        let mut held: Vec<_> = (0..4)
            .map(|_| streams.retained.reserve().unwrap())
            .collect();
        assert!(streams.retained.reserve().is_none());
        let running: Vec<_> = (0..4).map(|_| streams.reserve_worker().unwrap()).collect();
        assert!(streams.reserve_worker().is_none());
        held.pop();
        assert!(streams.retained.reserve().is_some());
        drop(running);
        assert!(streams.reserve_worker().is_some());
    }
}
