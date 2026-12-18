//! Frontend adapter. Runtime workers only receive the shared wake handle.
use eframe::egui::{Context, ViewportId};
use jterm_core::runtime_wake::WakeSink;
use std::{
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

pub fn egui_wake(context: Context) -> WakeSink {
    WakeSink::new(move || repaint_output(&context, Duration::ZERO))
}

/// Only PTY output can be batched. Egui subtracts predicted_dt from a
/// nonzero request; a zero request would also force a second repaint.
pub fn repaint_output(context: &Context, wait: Duration) {
    let delay = if wait.is_zero() {
        Duration::from_millis(1)
    } else {
        let predicted = context.input_for(ViewportId::ROOT, |input| input.predicted_dt);
        wait.saturating_add(Duration::try_from_secs_f32(predicted).unwrap_or_default())
    };
    context.request_repaint_after_for(delay, ViewportId::ROOT);
}

/// Avoid filling a slow presentation queue with intermediate frames of a
/// rapidly scrolling log. All decisions are local to one foreground PTY.
/// The counter is a scheduling hint only. The actor owns the entire FIFO.
struct OutputPacing {
    origin: Instant,
    publications: AtomicUsize,
    due_micros: AtomicU64,
}

impl OutputPacing {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
            publications: AtomicUsize::new(0),
            due_micros: AtomicU64::new(0),
        }
    }

    fn timestamp(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.origin).as_micros() as u64
    }

    fn published(&self) {
        self.publications.fetch_add(1, Ordering::Relaxed);
    }

    fn begin_pass(&self, now: Instant, previous: Option<Instant>, allow_batch: bool) {
        let batches = self.publications.swap(0, Ordering::Relaxed);
        let interval = previous.map(|last| now.saturating_duration_since(last));
        // At least two publications faster than 100 Hz on a slower surface.
        // Leave fast frames, a fresh command, and isolated replies alone.
        let burst = interval.is_some_and(|elapsed| {
            (Duration::from_millis(12)..=Duration::from_millis(48)).contains(&elapsed)
                && elapsed.as_micros() < batches as u128 * 10_000
        });
        let due = if allow_batch && burst {
            self.timestamp(now).saturating_add(32_000)
        } else {
            0
        };
        // A later wake never moves this deadline. Only an actual UI pass can.
        self.due_micros.store(due, Ordering::Relaxed);
    }

    fn delay(&self, now: Instant) -> Duration {
        let due = self.due_micros.load(Ordering::Relaxed);
        Duration::from_micros(due.saturating_sub(self.timestamp(now)))
    }
}

/// Per-PTY repaint state. The worker only counts publications, and the
/// foreground pass owns the timing of the last actual poll.
pub(crate) struct OutputSchedule {
    pacing: Arc<OutputPacing>,
    last_pass: Option<Instant>,
    last_input: Option<Instant>,
}

impl OutputSchedule {
    pub fn begin_pass(&mut self, now: Instant, allow_batch: bool, input_sent: bool) {
        // The foreground may paint unrelated output before the child replies.
        // Keep those follow-up passes from rearming a 32 ms hold for the echo.
        // Only actual input extends the window, never PTY publications.
        if input_sent {
            self.last_input = Some(now);
        }
        let awaiting_reply = self
            .last_input
            .is_some_and(|last| now.saturating_duration_since(last) < Duration::from_millis(48));
        let allow_batch = allow_batch && !awaiting_reply;
        self.pacing
            .begin_pass(now, self.last_pass.replace(now), allow_batch);
    }

    pub fn delay(&self) -> Duration {
        self.pacing.delay(Instant::now())
    }
}

pub(crate) struct ShellWake {
    pub wake: WakeSink,
    pub schedule: Option<OutputSchedule>,
}

impl From<WakeSink> for ShellWake {
    fn from(wake: WakeSink) -> Self {
        // Preserve external notifications, including any caller-installed
        // publication continuation, when embedding ShellSession directly.
        Self {
            wake,
            schedule: None,
        }
    }
}

pub(crate) fn shell_wake(context: Context) -> ShellWake {
    let pacing = Arc::new(OutputPacing::new());
    let schedule = pacing.clone();
    let observe = pacing.clone();
    let wake = WakeSink::new(move || repaint_output(&context, schedule.delay(Instant::now())))
        .with_published_output(move || observe.published());
    ShellWake {
        wake,
        schedule: Some(OutputSchedule {
            pacing,
            last_pass: None,
            last_input: None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_sustained_burst_on_a_slow_surface_can_delay_output() {
        let pacing = OutputPacing::new();
        let start = pacing.origin;
        for (frame_ms, count, allow, delay_ms) in [
            (16, 1, true, 0),
            (16, 2, true, 32),
            (32, 3, true, 0),
            (32, 4, true, 32),
            (8, 4, true, 0),
            (400, 50, true, 0),
            (16, 4, false, 0),
        ] {
            for _ in 0..count {
                pacing.published();
            }
            let now = start + Duration::from_millis(frame_ms);
            pacing.begin_pass(now, Some(start), allow);
            assert_eq!(pacing.delay(now), Duration::from_millis(delay_ms));
        }
    }

    #[test]
    fn new_wakes_cannot_postpone_a_paint_or_pace_an_unrelated_session() {
        let pacing = OutputPacing::new();
        let other = OutputPacing::new();
        let now = pacing.origin + Duration::from_millis(16);
        for _ in 0..4 {
            pacing.published();
        }
        pacing.begin_pass(now, Some(pacing.origin), true);
        for _ in 0..12 {
            pacing.published();
        }
        assert_eq!(
            pacing.delay(now + Duration::from_millis(25)),
            Duration::from_millis(7)
        );
        assert_eq!(
            pacing.delay(now + Duration::from_millis(32)),
            Duration::ZERO
        );
        assert_eq!(other.delay(now), Duration::ZERO);
        let key = now + Duration::from_millis(16);
        pacing.begin_pass(key, Some(now), false);
        assert_eq!(pacing.delay(key), Duration::ZERO);
        pacing.begin_pass(now, None, true);
        assert_eq!(pacing.delay(now), Duration::ZERO);
    }

    #[test]
    fn a_busy_session_keeps_echo_passes_immediate_then_resumes_batching() {
        let mut schedule = shell_wake(Context::default()).schedule.unwrap();
        let origin = schedule.pacing.origin;
        for (ms, input, expected) in [
            (0, false, 0),
            (16, false, 32),
            (32, true, 0),
            (48, false, 0),
            (64, true, 0),
            (80, false, 0),
            (96, false, 0),
            (112, false, 32),
        ] {
            let now = origin + Duration::from_millis(ms);
            for _ in 0..4 {
                schedule.pacing.published();
            }
            schedule.begin_pass(now, true, input);
            assert_eq!(schedule.pacing.delay(now), Duration::from_millis(expected));
        }
    }

    #[test]
    fn egui_receives_one_root_repaint_with_the_requested_delay() {
        let ctx = Context::default();
        let (send, receive) = crossbeam_channel::unbounded();
        ctx.set_request_repaint_callback(move |info| {
            send.send((info.viewport_id, info.delay)).unwrap();
        });
        repaint_output(&ctx, Duration::from_millis(20));
        assert_eq!(
            receive.try_recv(),
            Ok((ViewportId::ROOT, Duration::from_millis(20)))
        );
        repaint_output(&ctx, Duration::ZERO);
        assert_eq!(receive.try_recv(), Ok((ViewportId::ROOT, Duration::ZERO)));
        assert!(receive.is_empty());
    }
}
