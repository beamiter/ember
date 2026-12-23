//! Short transitions between two published Normal-mode views. Never predict a
//! keystroke or retain outgoing glyphs. Only the new frame supplies text.
use jterm_core::vim9::{Vim9PixelRect, Vim9RenderFrame, Vim9RenderMetrics, Vim9Viewport};
use std::{sync::Arc, time::Instant};

#[derive(Default, Clone, Copy, Debug)]
struct Shift {
    viewport: f32,
    x: f32,
    y: f32,
    width: f32,
}

#[derive(Default)]
pub(super) struct Navigation {
    last: Option<(Arc<Vim9RenderFrame>, Vim9RenderMetrics)>,
    start: Option<Instant>,
    resume: Option<Instant>,
    from: Shift,
    displayed: Shift,
}

impl Navigation {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn interrupt(&mut self) {
        // Pointer acknowledgements may arrive after the button is released.
        self.reset();
        self.resume = Some(Instant::now() + std::time::Duration::from_millis(150));
    }

    /// When keys take over from a resting sub-row gesture, ease the text
    /// and its caret home together, starting at the last submitted pixels.
    pub fn resume_keyboard(
        &mut self,
        frame: &Arc<Vim9RenderFrame>,
        metrics: Vim9RenderMetrics,
        offset: f32,
        now: Instant,
    ) {
        if !frame.supported
            || frame.mode != "n"
            || frame.has_overlays()
            || offset == 0.0
            || offset.abs() >= metrics.line_height
            || Vim9Viewport::new(frame, frame.window, metrics, offset).is_none()
        {
            return;
        }
        self.last = Some((Arc::clone(frame), metrics));
        self.resume = None;
        self.start = Some(now);
        self.from = Shift {
            viewport: offset,
            x: 0.0,
            y: offset,
            width: 0.0,
        };
        self.displayed = self.from;
    }

    /// Sample once before both the OS input-method request and painting.
    /// The result remains frozen through the recording of pointer geometry.
    pub fn sample(
        &mut self,
        frame: &Arc<Vim9RenderFrame>,
        metrics: Vim9RenderMetrics,
        now: Instant,
        enabled: bool,
    ) -> bool {
        if self.resume.is_some_and(|resume| now < resume) {
            return false;
        }
        if !enabled
            || !frame.supported
            || frame.mode != "n"
            || frame.has_overlays()
            || !frame.cursor.visible
            || !metrics.is_valid()
        {
            self.reset();
            return false;
        }
        // Advance the previous trajectory before retargeting. If every
        // display frame carries a new key repeat, motion must still progress.
        self.advance(now);
        if let Some((old, previous)) = &self.last {
            if *previous != metrics {
                self.reset();
            } else if old.revision != frame.revision {
                match self.transition(old, frame, metrics) {
                    None => self.reset(),
                    Some(shift) if shift.viewport != 0.0 || shift.x != 0.0 || shift.y != 0.0 => {
                        self.start = Some(now);
                        self.from = shift;
                        self.displayed = shift;
                    }
                    _ => {}
                }
            }
        }
        self.last = Some((Arc::clone(frame), metrics));
        self.start.is_some()
    }

    fn advance(&mut self, now: Instant) {
        let Some(start) = self.start else {
            return;
        };
        let duration = if self.from.viewport != 0.0 {
            0.100
        } else {
            0.060
        };
        let t = now.saturating_duration_since(start).as_secs_f32() / duration;
        let weight = (1.0 - t).max(0.0).powi(3);
        self.displayed = Shift {
            viewport: self.from.viewport * weight,
            x: self.from.x * weight,
            y: self.from.y * weight,
            width: self.from.width * weight,
        };
        if t >= 1.0 {
            self.start = None;
        }
    }

    fn transition(
        &self,
        old: &Vim9RenderFrame,
        new: &Vim9RenderFrame,
        metrics: Vim9RenderMetrics,
    ) -> Option<Shift> {
        let a = &old.cursor;
        let b = &new.cursor;
        if new.revision <= old.revision
            || old.window != new.window
            || old.buffer != new.buffer
            || old.changedtick != new.changedtick
            || old.default_style != new.default_style
            || old.rows != new.rows
            || old.columns != new.columns
            || old.windows.len() != new.windows.len()
            || old
                .windows
                .iter()
                .zip(&new.windows)
                .any(|(a, b)| a.window != b.window || a.buffer != b.buffer || a.view != b.view)
            || !(1..=2).contains(&a.width)
            || !(1..=2).contains(&b.width)
            || a.appearance != b.appearance
            || a.row.abs_diff(b.row) > 3
            || a.column.abs_diff(b.column) > 12
            || a.line.abs_diff(b.line) > 3
        {
            return None;
        }
        let before = old.windows.iter().find(|w| w.window == old.window)?;
        let after = new.windows.iter().find(|w| w.window == new.window)?;
        if before.leftcol != after.leftcol
            || before.textoff != after.textoff
            || before.scroll_ack != after.scroll_ack
            || !after.view.contains(b.row, b.column)
            || !before.view.contains(a.row, a.column)
        {
            return None;
        }
        let rows = before.topline_shift(after)?;
        let shift = Shift {
            viewport: self.displayed.viewport + rows as f32 * metrics.line_height,
            x: self.displayed.x + (a.column as f32 - b.column as f32) * metrics.cell_width,
            y: self.displayed.y + (a.row as f32 - b.row as f32) * metrics.line_height,
            // Preserve both painted edges when a repeat crosses a CJK cell.
            width: self.displayed.width + (a.width as f32 - b.width as f32) * metrics.cell_width,
        };
        if shift.viewport != 0.0 {
            // As for touchpad pixels, custom mouse bindings do not affect
            // scroll eligibility. Newly exposed rows need real source samples.
            if !after.native_scroll
                || rows.abs() > 3
                || rows.unsigned_abs() >= after.view.rows as u64
            {
                return None;
            }
            Vim9Viewport::new(new, new.window, metrics, shift.viewport)?;
        }
        if rows == 0 && a.row == b.row && a.column == b.column {
            // A syntax refresh should neither restart nor prolong a glide.
            return Some(Shift::default());
        }
        if shift.viewport == 0.0 && shift.x == 0.0 && shift.y == 0.0 {
            // A reversal that lands exactly on the visible image has settled.
            return None;
        }
        Some(shift)
    }

    fn active(&self, frame: &Vim9RenderFrame) -> bool {
        self.start.is_some()
            && self
                .last
                .as_ref()
                .is_some_and(|(last, _)| std::ptr::eq(last.as_ref(), frame))
    }

    pub fn offset(&self, frame: &Vim9RenderFrame, window: i64) -> f32 {
        if window == frame.window && self.active(frame) {
            self.displayed.viewport
        } else {
            0.0
        }
    }

    /// Interpolate screen positions independently from the moving viewport.
    /// At 'scrolloff' the cursor can stay on the same screen row throughout.
    pub fn caret(&self, frame: &Vim9RenderFrame) -> Option<Vim9PixelRect> {
        if !self.active(frame) {
            return None;
        }
        let mut cell = self.last.as_ref()?.1.cursor_rect(&frame.cursor)?;
        cell.x += self.displayed.x;
        cell.y += self.displayed.y;
        cell.width += self.displayed.width;
        Some(cell)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn metrics() -> Vim9RenderMetrics {
        Vim9RenderMetrics {
            origin_x: 0.0,
            origin_y: 0.0,
            cell_width: 8.0,
            line_height: 20.0,
        }
    }

    fn frame(revision: u64, top: u64, col: usize) -> Arc<Vim9RenderFrame> {
        let mut frame: Vim9RenderFrame = serde_json::from_value(serde_json::json!({
            "revision":revision, "supported":true, "mode":"n", "rows":8,"columns":40,
            "window":1,"buffer":2,"changedtick":4,
            "view":{"rows":6,"columns":40},
            "cursor":{"row":2,"column":col,"width":1,"visible":true,"line":top+2},
            "windows":[{"window":1,"buffer":2,"changedtick":4,
                "view":{"rows":6,"columns":40}, "topline":top,"botline":top+5,
                "native_pointer":true, "native_scroll":true,
                "overscan":[{"row":-1,"line":top-1},{"row":6,"line":top+6}]}]
        }))
        .unwrap();
        frame.windows[0].cursor = frame.cursor.clone();
        Arc::new(frame)
    }

    #[test]
    fn repeated_keys_retarget_from_displayed_cell_and_refresh_does_not_extend_the_glide() {
        let start = Instant::now();
        let mut m = Navigation::default();
        let next = frame(2, 10, 5);
        assert!(!m.sample(&frame(1, 10, 1), metrics(), start, true));
        assert!(m.sample(&next, metrics(), start, true));
        assert_eq!(m.caret(&next).unwrap().x, 8.0);
        let half = start + Duration::from_millis(30);
        m.sample(&next, metrics(), half, true);
        assert_eq!(m.caret(&next).unwrap().x, 36.0);
        let back = frame(3, 10, 2);
        m.sample(&back, metrics(), half, true);
        assert_eq!(m.caret(&back).unwrap().x, 36.0);
        assert!(m.caret(&next).is_none());
        let refresh = frame(4, 10, 2);
        assert!(m.sample(&refresh, metrics(), half + Duration::from_millis(25), true));
        assert!(!m.sample(&refresh, metrics(), half + Duration::from_millis(61), true));
        assert!(m.caret(&refresh).is_none());
    }

    #[test]
    fn wide_glyph_retarget_keeps_both_caret_edges_at_fractional_scale() {
        let mut nav = Navigation::default();
        let mut geometry = metrics();
        geometry.origin_x = 1.25;
        geometry.cell_width = 8.5;
        let now = Instant::now();
        let narrow = frame(1, 10, 1);
        let mut wide = frame(2, 10, 2);
        Arc::make_mut(&mut wide).cursor.width = 2;
        nav.sample(&narrow, geometry, now, true);
        assert!(nav.sample(&wide, geometry, now, true));
        assert_eq!(nav.caret(&wide).unwrap().width, 8.5);
        let mid = now + Duration::from_millis(30);
        nav.sample(&wide, geometry, mid, true);
        let painted = nav.caret(&wide).unwrap();
        assert!(painted.width > 8.5 && painted.width < 17.0);
        let next = frame(3, 10, 4);
        assert!(nav.sample(&next, geometry, mid, true));
        let retarget = nav.caret(&next).unwrap();
        assert_eq!((retarget.x, retarget.width), (painted.x, painted.width));
        assert!(!nav.sample(&next, geometry, mid + Duration::from_millis(65), true));
    }

    #[test]
    fn key_repeat_on_every_refresh_keeps_advancing() {
        let mut m = Navigation::default();
        let start = Instant::now();
        let mut x = 0.0;
        for revision in 1..=10 {
            let next = frame(revision, 10, revision as usize);
            m.sample(
                &next,
                metrics(),
                start + Duration::from_millis(revision * 16),
                true,
            );
            if revision > 1 {
                let position = m.caret(&next).unwrap().x;
                assert!(position > x);
                assert!(position <= revision as f32 * 8.0);
                x = position;
            }
        }
    }

    #[test]
    fn scroll_uses_only_real_margins_and_keeps_screen_caret_on_its_row() {
        let start = Instant::now();
        let mut m = Navigation::default();
        let mut next = frame(2, 11, 3);
        Arc::make_mut(&mut next).windows[0].native_pointer = false;
        m.sample(&frame(1, 10, 3), metrics(), start, true);
        assert!(m.sample(&next, metrics(), start, true));
        assert_eq!(m.offset(&next, 1), 20.0);
        assert_eq!(m.offset(&next, 2), 0.0);
        assert!(m.sample(&next, metrics(), start + Duration::from_millis(50), true));
        assert_eq!(m.offset(&next, 1), 2.5);
        assert_eq!(m.caret(&next).unwrap().y, 40.0);
        let mut missing = frame(3, 12, 3);
        Arc::make_mut(&mut missing).windows[0].overscan.clear();
        assert!(!m.sample(&missing, metrics(), start + Duration::from_millis(60), true));
        assert_eq!(m.offset(&missing, 1), 0.0);
    }

    #[test]
    fn keyboard_handoff_keeps_the_visible_fraction_under_the_caret() {
        let start = Instant::now();
        let mut m = Navigation::default();
        let old = frame(1, 10, 2);
        m.resume_keyboard(&old, metrics(), -7.25, start);
        assert_eq!(m.offset(&old, 1), -7.25);
        assert_eq!(m.caret(&old).unwrap().y, 32.75);
        let right = frame(2, 10, 3);
        assert!(m.sample(&right, metrics(), start, true));
        assert_eq!(m.caret(&right).unwrap().y, 32.75);
        assert_eq!(m.caret(&right).unwrap().x, 16.0);
        assert!(!m.sample(&right, metrics(), start + Duration::from_millis(105), true));
        assert_eq!(m.offset(&right, 1), 0.0);
        m.resume_keyboard(&right, metrics(), 3.5, start);
        assert!(!m.sample(&right, metrics(), start, false));
        assert!(m.caret(&right).is_none());
    }

    #[test]
    fn edits_jumps_input_and_replacements_drop_motion() {
        for case in 0..9 {
            let start = Instant::now();
            let mut m = Navigation::default();
            m.sample(&frame(1, 10, 1), metrics(), start, true);
            assert!(m.sample(&frame(2, 10, 4), metrics(), start, true));
            let mut next = frame(3, 10, 5);
            let f = Arc::make_mut(&mut next);
            match case {
                0 => f.mode = "i".into(),
                1 => f.window = 8,
                2 => f.changedtick += 1,
                3 => f.cursor.column = 32,
                4 => f.completion = Some(Default::default()),
                5 => f.windows[0].leftcol = 2,
                6 => f.windows[0].scroll_ack = 2,
                7 => m.interrupt(),
                _ => {}
            }
            assert!(!m.sample(&next, metrics(), start, case != 8));
            assert!(m.caret(&next).is_none());
        }
    }
}
