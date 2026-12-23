//! Input is sampled against the last submitted image. Window geometry, source
//! generation and completion ownership must survive until dispatch.
use jterm_core::vim9::{
    Vim9BufferPosition, Vim9Command, Vim9CompletionAction, Vim9RenderFrame, Vim9RenderMetrics,
    Vim9Viewport,
};
use std::time::{Duration, Instant};

/// X11 delivers precision bursts in line units. Some individual deltas are
/// integers, even in the middle of a two-finger gesture or its momentum.
#[derive(Default)]
pub(super) struct Precision {
    last: Option<(i64, Instant)>,
}

impl Precision {
    pub fn eased(&mut self, window: i64, notch: bool, now: Instant) -> bool {
        let direct = !notch
            || self.last.is_some_and(|(id, at)| {
                id == window && now.saturating_duration_since(at) < Duration::from_millis(90)
            });
        self.last = direct.then_some((window, now));
        !direct
    }
}

#[derive(Default)]
pub(super) struct Completion {
    click: Option<(u64, usize, f32, f32, Instant)>,
    wheel: Option<(u64, f64, Instant)>,
}

pub(super) enum MenuInput {
    Consumed,
    Send(Vim9Command),
}

#[derive(Clone, Copy)]
pub(super) struct Hit {
    pub row: usize,
    pub column: usize,
    id: u64,
    index: usize,
    scrollbar: bool,
}

impl Hit {
    pub fn at(frame: &Vim9RenderFrame, metrics: Vim9RenderMetrics, x: f32, y: f32) -> Option<Self> {
        let menu = frame.completion.as_ref()?;
        let (row, column) = metrics.cell_at(x, y)?;
        frame.completion_input(row, column, Vim9CompletionAction::Next)?;
        Some(Self {
            row,
            column,
            id: menu.menu_id,
            index: menu.first.checked_add(row - menu.view.row)?,
            scrollbar: menu.scrollbar && column - menu.view.column + 1 == menu.view.columns,
        })
    }

    pub fn selectable(self) -> bool {
        !self.scrollbar
    }

    pub fn current(self, frame: &Vim9RenderFrame) -> bool {
        frame.supported
            && frame
                .completion
                .as_ref()
                .is_some_and(|menu| menu.menu_id == self.id)
    }
}

impl Completion {
    pub fn press(
        &mut self,
        frame: &Vim9RenderFrame,
        hit: Hit,
        x: f32,
        y: f32,
        now: Instant,
    ) -> MenuInput {
        self.wheel = None;
        let previous = self.click.take();
        if !hit.selectable() {
            return MenuInput::Consumed;
        }
        // Qualify double-clicks by candidate as well as distance. Scrolling a
        // second candidate under a stationary mouse must never accept it.
        let accept = previous.is_some_and(|(id, index, left, top, then)| {
            id == hit.id
                && index == hit.index
                && (left - x).hypot(top - y) <= 6.0
                && now.saturating_duration_since(then) <= Duration::from_millis(400)
        });
        let action = if accept {
            Vim9CompletionAction::Accept
        } else {
            self.click = Some((hit.id, hit.index, x, y, now));
            Vim9CompletionAction::Select
        };
        frame
            .completion_input(hit.row, hit.column, action)
            .map_or(MenuInput::Consumed, MenuInput::Send)
    }

    pub fn wheel(
        &mut self,
        frame: &Vim9RenderFrame,
        hit: Hit,
        delta: f64,
        now: Instant,
    ) -> MenuInput {
        self.click = None;
        if !delta.is_finite() || delta == 0.0 {
            return MenuInput::Consumed;
        }
        let residue = self
            .wheel
            .take()
            .filter(|(id, remainder, then)| {
                *id == hit.id
                    && *remainder * delta > 0.0
                    && now.saturating_duration_since(*then) < Duration::from_millis(180)
            })
            .map_or(0.0, |(_, remainder, _)| remainder);
        let distance = residue + delta;
        // Bound a burst to one action per sample. Keep sub-row input out of
        // the terminal's generic wheel accumulator, including after dismissal.
        self.wheel = Some((hit.id, distance.fract(), now));
        if distance.abs() < 1.0 {
            return MenuInput::Consumed;
        }
        let action = if distance > 0.0 {
            Vim9CompletionAction::Next
        } else {
            Vim9CompletionAction::Previous
        };
        frame
            .completion_input(hit.row, hit.column, action)
            .map_or(MenuInput::Consumed, MenuInput::Send)
    }
}

/// Keep a captured drag on its own split. Only a supplied margin row can
/// extend the selection outside it. Vim follows the resulting source cursor.
#[derive(Default, Clone, Debug)]
pub(super) struct Drag {
    next: Option<Instant>,
    awaiting_view: Option<(u64, Instant)>,
    pinned: Option<(i64, u64, usize, f32)>,
}

impl Drag {
    /// A short keyboard animation is interrupted on press. Preserve its
    /// exact submitted transform until Vim actually changes the view.
    pub fn begin(frame: &Vim9RenderFrame, window: i64, offset: f32) -> Self {
        let pinned = frame
            .windows
            .iter()
            .find(|w| w.window == window)
            .map(|w| (window, w.topline, w.skipcol, offset));
        Self {
            pinned,
            ..Self::default()
        }
    }

    pub fn offset(
        &self,
        frame: &Vim9RenderFrame,
        window: i64,
        metrics: Vim9RenderMetrics,
    ) -> Option<f32> {
        let (id, line, skip, offset) = self.pinned?;
        (id == window
            && frame.windows.iter().any(|w| {
                w.window == id && w.topline == line && w.skipcol == skip && w.native_pointer
            })
            && Vim9Viewport::new(frame, id, metrics, offset).is_some())
        .then_some(offset)
    }

    pub fn extending(&self) -> bool {
        self.next.is_some()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn target(
        &mut self,
        frame: &Vim9RenderFrame,
        current: &Vim9RenderFrame,
        metrics: Vim9RenderMetrics,
        offset: f32,
        last: Vim9BufferPosition,
        x: f32,
        y: f32,
        release: bool,
        now: Instant,
    ) -> Option<Vim9BufferPosition> {
        let next = self.next.take();
        let awaiting = self.awaiting_view.take();
        if !x.is_finite() || !y.is_finite() || frame.has_overlays() || current.has_overlays() {
            return None;
        }
        let belongs = |w: &&jterm_core::vim9::Vim9RenderWindow| {
            w.native_pointer
                && (w.window, w.buffer, w.changedtick)
                    == (last.window, last.buffer, last.changedtick)
        };
        let old = frame.windows.iter().find(belongs)?;
        let new = current.windows.iter().find(belongs)?;
        if old.view != new.view || old.leftcol != new.leftcol || old.textoff != new.textoff {
            return None;
        }
        let view = Vim9Viewport::new(frame, last.window, metrics, offset)?;
        let clip = view.clip();
        let overshoot = if y < clip.y {
            clip.y - y
        } else if y >= clip.y + clip.height {
            clip.y + clip.height - y - 0.01
        } else {
            0.0
        };
        if overshoot != 0.0 {
            if release && next.is_some() {
                return Some(last);
            }
            if !release {
                // A newly published viewport may not have been presented yet.
                // A repeat must wait for its real pixels and source rows.
                if !old.same_first_row(new) {
                    self.awaiting_view = awaiting;
                    self.next = Some(now + Duration::from_millis(16));
                    return None;
                }
                if next.is_some_and(|deadline| now < deadline) {
                    self.awaiting_view = awaiting;
                    self.next = next;
                    return None;
                }
                // Project the nearest one to four rows according to distance.
                // A split can have fewer usable rows than requested.
                let steps = (overshoot.abs() / metrics.line_height)
                    .ceil()
                    .clamp(1.0, 4.0) as i32;
                for step in (1..=steps).rev() {
                    let dy = overshoot.signum() * step as f32 * metrics.line_height;
                    if let Some(anchor) = Vim9Viewport::new(frame, last.window, metrics, dy)
                        .and_then(|projected| projected.drag_anchor_at(x, y))
                    {
                        if anchor.position != last {
                            self.next = Some(now + Duration::from_millis(65));
                            self.awaiting_view =
                                Some((frame.revision, now + Duration::from_millis(500)));
                        } else if awaiting.is_some_and(|(revision, deadline)| {
                            revision == frame.revision && now < deadline
                        }) {
                            // A slow acknowledgement can leave the same margin
                            // under a stationary pointer for multiple frames.
                            // Poll for its replacement without resending a drag.
                            self.awaiting_view = awaiting;
                            self.next = Some(now + Duration::from_millis(16));
                            return None;
                        }
                        return Some(anchor.position);
                    }
                }
            }
        }
        view.drag_anchor_at(x, y).map(|a| a.position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics() -> Vim9RenderMetrics {
        Vim9RenderMetrics {
            origin_x: 1.25,
            origin_y: 2.5,
            cell_width: 8.0,
            line_height: 20.0,
        }
    }

    fn menu(first: usize) -> Vim9RenderFrame {
        serde_json::from_value(serde_json::json!({
            "supported":true,"mode":"ic","window":1,"rows":20,"columns":40,
            "completion":{"menu_id":3,"first":first,"scrollbar":true,
                "view":{"row":2,"column":5,"rows":4,"columns":10}}
        }))
        .unwrap()
    }

    #[test]
    fn precision_burst_keeps_integral_samples_until_pause_or_split_change() {
        let now = Instant::now();
        let mut p = Precision::default();
        assert!(p.eased(1, true, now));
        assert!(!p.eased(1, false, now));
        for i in 1..8 {
            assert!(!p.eased(1, true, now + Duration::from_millis(i * 16)));
        }
        assert!(p.eased(1, true, now + Duration::from_millis(300)));
        assert!(!p.eased(1, false, now));
        assert!(p.eased(2, true, now));
    }

    #[test]
    fn clicks_keep_absolute_match_and_scrollbar_cannot_accept() {
        let now = Instant::now();
        let mut input = Completion::default();
        let a = menu(16);
        let b = menu(20);
        let hit = |f| Hit::at(f, metrics(), 65.0, 75.0).unwrap();
        assert!(matches!(
            input.press(&a, hit(&a), 65.0, 75.0, now),
            MenuInput::Send(Vim9Command::CompletionInput {
                menu_id: 3,
                index: 17,
                motion: Vim9CompletionAction::Select
            })
        ));
        assert!(matches!(
            input.press(&b, hit(&b), 65.0, 75.0, now),
            MenuInput::Send(Vim9Command::CompletionInput {
                index: 21,
                motion: Vim9CompletionAction::Select,
                ..
            })
        ));
        assert!(matches!(
            input.press(&b, hit(&b), 66.0, 77.0, now),
            MenuInput::Send(Vim9Command::CompletionInput {
                index: 21,
                motion: Vim9CompletionAction::Accept,
                ..
            })
        ));
        let track = Hit::at(&b, metrics(), 117.0, 75.0).unwrap();
        assert!(matches!(
            input.press(&b, track, 117.0, 75.0, now),
            MenuInput::Consumed
        ));
        assert!(matches!(
            input.wheel(&b, track, 1.0, now),
            MenuInput::Send(Vim9Command::CompletionInput {
                motion: Vim9CompletionAction::Next,
                ..
            })
        ));
        assert!(Hit::at(&b, metrics(), 121.25, 75.0).is_none());
    }

    #[test]
    fn menu_precision_reverses_and_ignores_obsolete_or_covered_items() {
        let frame = menu(4);
        let hit = Hit::at(&frame, metrics(), 65.0, 75.0).unwrap();
        let now = Instant::now();
        let mut input = Completion::default();
        for delta in [0.75, -0.5] {
            assert!(matches!(
                input.wheel(&frame, hit, delta, now),
                MenuInput::Consumed
            ));
        }
        assert!(matches!(
            input.wheel(&frame, hit, -0.5, now),
            MenuInput::Send(Vim9Command::CompletionInput {
                motion: Vim9CompletionAction::Previous,
                ..
            })
        ));
        let mut next = frame.clone();
        next.completion.as_mut().unwrap().menu_id += 1;
        assert!(!hit.current(&next));
        next.completion.as_mut().unwrap().menu_id = 0;
        assert!(Hit::at(&next, metrics(), 65.0, 75.0).is_none());
        let mut covered = frame;
        covered.popups.push(jterm_core::vim9::Vim9RenderPopup {
            zindex: 100,
            view: covered.completion.as_ref().unwrap().view.clone(),
            ..Default::default()
        });
        assert!(Hit::at(&covered, metrics(), 65.0, 75.0).is_none());
    }
}
