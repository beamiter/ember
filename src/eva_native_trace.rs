//! Opt-in evidence for actually drawn Eva widget states and animated body frames.
use std::sync::Mutex;

#[derive(Clone, Copy)]
pub(crate) enum Metric {
    Click,
    CardOpened,
    LocalFact,
    Cancel,
}

impl Metric {
    const ALL: [Self; 4] = [Self::Click, Self::CardOpened, Self::LocalFact, Self::Cancel];

    fn key(self) -> &'static str {
        match self {
            Self::Click => "click",
            Self::CardOpened => "card_opened",
            Self::LocalFact => "local_fact",
            Self::Cancel => "cancel",
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Motion {
    Animated,
    Static,
    #[default]
    Hidden,
}

impl Motion {
    fn key(self) -> &'static str {
        match self {
            Self::Animated => "animated",
            Self::Static => "static",
            Self::Hidden => "hidden",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Intent {
    generation: u64,
    value: u64,
}

#[derive(Clone, Copy)]
struct Mark {
    intent: Intent,
    drawn_ns: u64,
}

#[derive(Clone, Copy)]
struct Body {
    motion: Motion,
    pose: &'static str,
    frame: usize,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Frame {
    marks: [Option<Mark>; 4],
    motion: Motion,
    submissions: u64,
}

#[derive(Default)]
struct State {
    generation: u64,
    intents: [Option<Intent>; 4],
    drawn: [Option<Mark>; 4],
    fact: Option<u64>,
    body: Option<Body>,
    previous_body: Option<Body>,
    confirmed_motion: Option<Motion>,
    submissions: u64,
}

impl State {
    fn arm(&mut self, metric: Metric, value: u64) {
        self.generation = self.generation.saturating_add(1);
        self.intents[metric as usize] = Some(Intent {
            generation: self.generation,
            value,
        });
    }
}

pub(crate) struct Trace(Option<Mutex<State>>);

impl Default for Trace {
    fn default() -> Self {
        let state = (std::env::var_os("EVA_COMPANION_NATIVE_TRACE").as_deref() == Some("1".as_ref()))
            .then(|| {
                log::info!(target: "eva_native_latency", "EVA_NATIVE_LATENCY {{\"kind\":\"ready\",\"clock\":\"CLOCK_MONOTONIC\"}}");
                Mutex::new(State::default())
            });
        Self(state)
    }
}

impl Trace {
    pub(crate) fn enabled(&self) -> bool {
        self.0.is_some()
    }

    pub(crate) fn begin_draw(&self) {
        if let Some(state) = &self.0 {
            let mut state = state.lock().unwrap();
            state.drawn = [None; 4];
            state.body = None;
        }
    }

    pub(crate) fn arm(&self, metric: Metric, value: u64) {
        if let Some(state) = &self.0 {
            state.lock().unwrap().arm(metric, value);
        }
    }

    pub(crate) fn close_card(&self) {
        if let Some(state) = &self.0 {
            let mut state = state.lock().unwrap();
            state.intents = [None; 4];
            state.fact = None;
        }
    }

    /// Called by a visible widget draw, never when assembling a view or receiving IPC.
    pub(crate) fn drawn(&self, metric: Metric, value: u64) {
        let Some(state) = &self.0 else { return };
        let mut state = state.lock().unwrap();
        if matches!(metric, Metric::LocalFact) && state.fact != Some(value) {
            state.fact = Some(value);
            state.arm(metric, value);
        }
        let index = metric as usize;
        if let Some(intent) = state.intents[index].filter(|intent| intent.value == value) {
            if let Some(drawn_ns) = monotonic_ns() {
                state.drawn[index] = Some(Mark { intent, drawn_ns });
            }
        }
    }

    pub(crate) fn body_drawn(&self, motion: Motion, pose: &'static str, frame: usize) {
        if let Some(state) = &self.0 {
            state.lock().unwrap().body = Some(Body {
                motion,
                pose,
                frame,
            });
        }
    }

    /// Capture immutable proof candidates before the toolkit submits this draw.
    pub(crate) fn capture(&self) -> Option<Frame> {
        let mut state = self.0.as_ref()?.lock().unwrap();
        let body = state.body;
        if let (Some(before), Some(next)) = (state.previous_body, body) {
            if before.motion == Motion::Animated
                && next.motion == Motion::Animated
                && before.pose == next.pose
                && before.frame != next.frame
            {
                state.submissions = state.submissions.saturating_add(1);
            }
        }
        state.previous_body = body;
        let motion = body.map_or(Motion::Hidden, |body| body.motion);
        (state.confirmed_motion != Some(motion) || state.drawn.iter().any(Option::is_some))
            .then_some(Frame {
                marks: state.drawn,
                motion,
                submissions: state.submissions,
            })
    }

    /// Called only after this captured native pass has an exact compositor receipt.
    pub(crate) fn presented(&self, pass: u64, frame: Frame) {
        let Some(state) = &self.0 else { return };
        let mut state = state.lock().unwrap();
        for metric in Metric::ALL {
            let index = metric as usize;
            let Some(mark) = frame.marks[index] else {
                continue;
            };
            if state.intents[index] != Some(mark.intent) {
                continue;
            }
            state.intents[index] = None;
            let metric = metric.key();
            let value = mark.intent.value;
            let marked_ns = mark.drawn_ns;
            log::info!(target: "eva_native_latency",
                "EVA_NATIVE_LATENCY {{\"kind\":\"widget_frame\",\"metric\":\"{metric}\",\"value\":{value},\"marked_ns\":{marked_ns},\"pass\":{pass}}}");
        }
        let previous = state.confirmed_motion.replace(frame.motion);
        if previous != Some(frame.motion) {
            if let Some(at_ns) = monotonic_ns() {
                let mode = frame.motion.key();
                let previous =
                    previous.map_or("null".to_owned(), |mode| format!("\"{}\"", mode.key()));
                let submissions = frame.submissions;
                log::info!(target: "eva_native_latency",
                    "EVA_NATIVE_LATENCY {{\"kind\":\"motion\",\"previous\":{previous},\"mode\":\"{mode}\",\"at_ns\":{at_ns},\"submissions\":{submissions},\"pass\":{pass}}}");
            }
        }
    }
}

#[allow(dead_code)] // Shared with hosts that only trace the companion widgets.
pub(crate) fn trace_terminal_stage(pass: u64, stage: &'static str) {
    if let Some(at_ns) = monotonic_ns() {
        log::trace!(target: "eva_terminal_latency", "terminal stage={stage} pass={pass} monotonic_ns={at_ns}");
    }
}

#[cfg(unix)]
fn monotonic_ns() -> Option<u64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) } != 0 {
        return None;
    }
    u64::try_from(time.tv_sec)
        .ok()?
        .checked_mul(1_000_000_000)?
        .checked_add(u64::try_from(time.tv_nsec).ok()?)
}

#[cfg(not(unix))]
fn monotonic_ns() -> Option<u64> {
    None
}
