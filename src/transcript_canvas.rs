//! Session-owned pixel motion for the projected Block/Chat document.
//!
//! The terminal still owns every cell. This state only chooses a continuous
//! viewport over that document; no animation manufactures output or changes
//! the PTY's size. Precision devices already supply their own momentum.
use jterm_core::transcript_canvas::CanvasMotion;

#[derive(Clone, Debug, Default)]
pub struct TranscriptCanvas {
    motion: CanvasMotion,
    initialized: bool,
    resume_pending: bool,
    resume_input: Vec<ResumeInput>,
    keyboard_pages: Vec<(isize, Option<usize>)>,
    expected_offset: usize,
    document_rows: usize,
    projection_revision: u64,
    columns: usize,
    visible_rows: usize,
    line_height: f64,
    follows_live: bool,
    expected_follow: bool,
    /// Only a plain release of this press may give the viewport back to live.
    live_history_press: bool,
    last_time: Option<f64>,
    wheel_started: bool,
    wheel_travel: Option<f64>,
}

#[derive(Clone, Copy, Debug)]
enum ResumeInput {
    Scroll(f64, bool),
    Seek(f64),
    PauseFollow,
    Stop,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CanvasPresentation {
    pub offset_rows: usize,
    /// Positive value moves history upwards inside the viewport.
    pub translation: f32,
    pub margin: bool,
    pub follows_live: bool,
    pub animating: bool,
}

impl TranscriptCanvas {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Hidden tabs keep their terminal and reading anchor, but have no visible
    /// frames to animate. Never replay an old wheel target or background output
    /// when their viewport becomes visible again.
    pub fn suspend(&mut self) {
        self.resume_pending = true;
        self.live_history_press = false;
        // Inputs from a visible frame that never presented must not survive a
        // second hide and replay on a later activation.
        self.resume_input.clear();
        self.keyboard_pages.clear();
        self.wheel_started = false;
        self.wheel_travel = None;
        self.motion.cancel();
        self.last_time = None;
    }

    pub fn stop(&mut self) {
        if self.resume_pending {
            self.resume_input.push(ResumeInput::Stop);
            return;
        }
        self.wheel_started = false;
        self.wheel_travel = None;
        self.motion.cancel();
    }

    pub fn pause_follow(&mut self) {
        if self.resume_pending {
            self.resume_input.push(ResumeInput::PauseFollow);
            return;
        }
        self.wheel_started = false;
        self.wheel_travel = None;
        self.motion.cancel();
        self.follows_live = false;
        self.expected_follow = false;
    }

    /// Hold the selection anchor immediately, before the pointer has moved
    /// far enough to distinguish a click from a drag. A reader stays a reader.
    pub fn begin_history_press(&mut self, follows_bottom: bool) {
        // A preceding click can restore the projection before its repaint.
        // A still-unpresented wheel away from live takes precedence instead.
        self.live_history_press = follows_bottom
            && (!self.expected_follow || self.follows_live)
            && self.keyboard_pages.is_empty();
        self.pause_follow();
    }

    pub(crate) fn take_live_history_press(&mut self) -> bool {
        std::mem::take(&mut self.live_history_press)
    }

    /// Admit raw pixels without multiplying touchpad momentum. Discrete wheel
    /// deltas are expressed in pixels by the host and use the shared spring.
    pub fn scroll(&mut self, pixels: f64, precision: bool) {
        if !self.initialized || !pixels.is_finite() || pixels == 0.0 {
            return;
        }
        self.live_history_press = false;
        if self.resume_pending {
            self.resume_input
                .push(ResumeInput::Scroll(pixels, precision));
            return;
        }
        if precision {
            self.wheel_started = false;
            self.wheel_travel = None;
            self.motion.jump_to(self.motion.position() + pixels);
        } else {
            let idle = !self.motion.is_animating();
            self.motion.scroll_by(pixels);
            self.wheel_travel = self
                .motion
                .is_animating()
                .then(|| (self.motion.target() - self.motion.position()).abs());
            if idle && self.motion.is_animating() {
                self.wheel_started = true;
            }
        }
        self.follows_live = self.motion.target() <= 0.0;
    }

    /// Direct scrollbar control preserves fractional rows and cancels momentum.
    /// False means this surface has no canvas and needs its native fallback.
    pub fn seek_pixels(&mut self, pixels: f64) -> bool {
        if !self.initialized || !pixels.is_finite() {
            return false;
        }
        self.live_history_press = false;
        if self.resume_pending {
            self.resume_input.push(ResumeInput::Seek(pixels));
            return true;
        }
        self.wheel_started = false;
        self.wheel_travel = None;
        self.motion.jump_to(pixels);
        self.follows_live = self.motion.position() <= 0.0;
        true
    }

    pub fn page(&mut self, rows: isize, line_height: f32) -> bool {
        if !self.initialized {
            return false;
        }
        self.scroll(rows as f64 * f64::from(line_height.max(1.0)), false);
        true
    }

    /// A keyboard Page event is decided against the new projection, not the
    /// last painted extent. In particular the first retained rows can arrive
    /// in the same UI frame as PageUp.
    pub fn page_on_present(&mut self, rows: isize) {
        self.live_history_press = false;
        self.keyboard_pages.push((rows, None));
    }

    /// Only the page crossing a live Codex overlay needs a smaller stride.
    /// Multiple keys in the same frame are resolved in order at presentation.
    pub fn reader_page_on_present(&mut self, rows: isize, native_rows: usize) {
        self.live_history_press = false;
        self.keyboard_pages.push((rows, Some(native_rows)));
    }

    /// Rebase against the terminal's stable reading anchor before advancing.
    /// A streaming append follows gently only while the user owns the tail.
    #[allow(clippy::too_many_arguments)]
    pub fn present(
        &mut self,
        offset_rows: usize,
        document_rows: usize,
        projection_revision: u64,
        visible_rows: usize,
        columns: usize,
        follows_live: bool,
        line_height: f32,
        time: f64,
        reduced_motion: bool,
    ) -> CanvasPresentation {
        let height = f64::from(line_height.max(1.0));
        let max = document_rows.saturating_sub(visible_rows) as f64 * height;
        let geometry_changed = self.columns != columns
            || self.visible_rows != visible_rows
            || self.line_height != height;
        // Capture the presented anchor before reduced-motion can snap an old
        // wheel target. That destination belongs to the old layout, not to
        // the fractional row the projection has just reflowed.
        let remainder =
            if self.initialized && !self.follows_live && follows_live == self.expected_follow {
                self.motion.position() / self.line_height - self.expected_offset as f64
            } else {
                0.0
            };
        self.motion.set_reduced_motion(reduced_motion);
        if !self.initialized || geometry_changed || self.resume_pending {
            // The projection supplies a reflowed whole-row anchor. Preserve
            // the reader's position within that row across resize/font zoom,
            // but never carry an obsolete wheel destination into new geometry.
            // Ember projects ceil(position), so this remainder is non-positive.
            let position = if follows_live
                && (self.resume_pending || (self.initialized && self.follows_live))
            {
                0.0
            } else {
                offset_rows as f64 + remainder
            };
            self.motion.set_bounds(0.0, max);
            self.motion.jump_to(position * height);
            self.follows_live = follows_live;
            self.wheel_travel = None;
            self.initialized = true;
            self.resume_pending = false;
        } else if follows_live != self.expected_follow {
            // A keyboard action or explicit Return to live can change follow
            // ownership even when it names the same whole-row offset.
            self.motion.jump_to(offset_rows as f64 * height);
            self.follows_live = follows_live;
        } else if document_rows != self.document_rows
            || projection_revision != self.projection_revision
        {
            // Rebase before applying a smaller extent: clamping first would
            // move the reading anchor twice after collapse/history eviction.
            self.motion.set_bounds(
                0.0,
                (self
                    .document_rows
                    .max(document_rows)
                    .saturating_sub(visible_rows) as f64
                    * height)
                    .max(max),
            );
            if self.follows_live && follows_live {
                self.wheel_travel = None;
                let appended = document_rows.saturating_sub(self.document_rows) as f64 * height;
                // Preserve the old writing position, then move towards the
                // newest output. Retargeting never restarts the spring clock.
                self.motion.shift(appended);
                // A large output burst is already in the document. Animate
                // only a bounded distance to its tail, not thousands of rows
                // of unread intermediate output in a fraction of a second.
                let limit = visible_rows.saturating_mul(2).max(1) as f64 * height;
                if self.motion.position() > limit {
                    self.motion.jump_to(limit);
                }
                self.motion.set_target(0.0);
            } else {
                let rebase = offset_rows as f64 - self.expected_offset as f64;
                self.motion.shift(rebase * height);
            }
        } else if offset_rows != self.expected_offset {
            // Search, keyboard navigation, scrollbar dragging, and return to
            // live own explicit destinations and cancel old wheel motion.
            self.live_history_press = false;
            self.motion.jump_to(offset_rows as f64 * height);
            self.follows_live = follows_live;
        }
        self.motion.set_bounds(0.0, max);
        // Input admitted on the first visible frame belongs to the restored
        // viewport, not to the old hidden animation. Apply it after rebasing,
        // in order, so a fresh thumb seek, wheel, page or selection wins.
        for input in std::mem::take(&mut self.resume_input) {
            match input {
                ResumeInput::Scroll(pixels, precision) => self.scroll(pixels, precision),
                ResumeInput::Seek(pixels) => {
                    self.seek_pixels(pixels);
                }
                ResumeInput::PauseFollow => self.pause_follow(),
                ResumeInput::Stop => self.stop(),
            }
        }
        let pages = std::mem::take(&mut self.keyboard_pages);
        if !pages.is_empty() {
            self.wheel_travel = None;
            // An easing live tail can still be painting older pixels while
            // its logical viewport is at zero. Page from the rebased row,
            // not from that transient paint position.
            let mut position = if follows_live {
                0.0
            } else {
                offset_rows as f64 * height
            };
            for (rows, reader_rows) in pages {
                let rows = reader_rows.map_or(rows, |native| {
                    let offset = (position / height).round() as usize;
                    jterm_core::codex_conversation::reader_page_delta(offset, rows, native)
                });
                position = (position + rows as f64 * height).clamp(0.0, max);
            }
            self.motion.jump_to(position);
            self.follows_live = position <= 0.0;
        }
        let dt = self
            .last_time
            .filter(|previous| time.is_finite() && time >= *previous)
            .map_or(0.0, |previous| time - previous);
        self.last_time = time.is_finite().then_some(time);
        // On an idle pane the last paint can predate this input by minutes.
        // Do not spend that time advancing the new gesture. Account for at
        // most one initial 120 Hz step. A late frame can otherwise consume
        // the whole spring in one jump. Pace the first two thirds of a wheel
        // at up to one 24 Hz step per paint, discarding excess elapsed time.
        // Treat gaps of at least 750 ms as suspension and settle immediately.
        let remaining = (self.motion.target() - self.motion.position()).abs();
        let dt = if std::mem::take(&mut self.wheel_started) {
            dt.min(1.0 / 120.0)
        } else if dt < 0.75 && self.wheel_travel.is_some_and(|d| remaining > d / 3.0) {
            dt.min(1.0 / 24.0)
        } else {
            dt
        };
        let position = self.motion.advance(dt).clamp(0.0, max);
        if !self.motion.is_animating() {
            self.wheel_travel = None;
        }
        let rows = position / height;
        let rounded = rows.ceil() as usize;
        let translation = (rounded as f64 * height - position) as f32;
        let margin = translation > 0.001;
        self.expected_offset = rounded;
        self.expected_follow = self.follows_live;
        self.document_rows = document_rows;
        self.projection_revision = projection_revision;
        self.columns = columns;
        self.visible_rows = visible_rows;
        self.line_height = height;
        CanvasPresentation {
            offset_rows: rounded,
            translation: if margin { translation } else { 0.0 },
            margin,
            follows_live: self.follows_live,
            animating: self.motion.is_animating(),
        }
    }
}

/// One mapping is used by glyphs, card chrome and pointer hit testing. The
/// extra history row occupies a real document row; Chat's composer is moved
/// back by that one row so it remains fixed while history flows behind it.
#[derive(Clone, Copy, Debug, Default)]
pub struct CanvasGeometry {
    pub translation: f32,
    pub margin: bool,
    pub composer_start: Option<usize>,
}

impl CanvasGeometry {
    pub fn row_offset(self, row: usize, line_height: f32) -> f32 {
        if self.composer_start.is_some_and(|start| row >= start) {
            if self.margin {
                line_height
            } else {
                0.0
            }
        } else {
            self.translation
        }
    }

    pub fn inverse_y(self, y: f32, origin: f32, line_height: f32) -> f32 {
        let dock = self
            .composer_start
            .map(|start| origin + start as f32 * line_height - self.row_offset(start, line_height));
        y + if dock.is_some_and(|top| y >= top) {
            if self.margin {
                line_height
            } else {
                0.0
            }
        } else {
            self.translation
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn present(
        canvas: &mut TranscriptCanvas,
        offset: usize,
        rows: usize,
        follow: bool,
        t: f64,
    ) -> CanvasPresentation {
        canvas.present(offset, rows, rows as u64, 20, 80, follow, 20.0, t, false)
    }

    #[test]
    fn reader_pages_apply_the_short_stride_only_at_the_live_boundary() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 0, 100, true, 0.0);
        for _ in 0..3 {
            canvas.reader_page_on_present(18, 8);
        }
        let older = present(&mut canvas, 0, 100, true, 0.016);
        assert_eq!(older.offset_rows, 6 + 18 * 2);
        assert!(!older.follows_live);
        for _ in 0..2 {
            canvas.reader_page_on_present(-18, 8);
        }
        let near = present(&mut canvas, older.offset_rows, 100, false, 0.032);
        assert_eq!(near.offset_rows, 6);
        canvas.reader_page_on_present(-18, 8);
        assert!(present(&mut canvas, 6, 100, false, 0.048).follows_live);
    }

    #[test]
    fn keyboard_page_counts_from_latest_bounds_not_a_painted_spring() {
        let mut canvas = TranscriptCanvas::default();
        let initial = present(&mut canvas, 0, 20, true, 0.0);
        assert_eq!(initial.offset_rows, 0);
        canvas.page_on_present(18);
        let older = present(&mut canvas, 0, 100, true, 0.016);
        assert_eq!(older.offset_rows, 18);
        assert!(!older.follows_live);
        assert!(!older.animating);
        assert_eq!(older.translation, 0.0);

        canvas.page_on_present(-18);
        let live = present(&mut canvas, 18, 100, false, 0.032);
        assert_eq!(live.offset_rows, 0);
        assert!(live.follows_live);
    }

    #[test]
    fn hidden_live_tab_resumes_at_tail_without_replaying_background_growth() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 0, 200, true, 0.0);
        let moving = present(&mut canvas, 0, 210, true, 0.016);
        assert!(moving.animating);
        canvas.suspend();
        canvas.suspend(); // Multiple hidden frames must be idempotent.
        let resumed = present(&mut canvas, moving.offset_rows, 10_000, true, 0.032);
        assert_eq!(resumed.offset_rows, 0);
        assert_eq!(resumed.translation, 0.0);
        assert!(resumed.follows_live);
        assert!(!resumed.animating);
        // Once visible, ordinary new output keeps its existing animation.
        let next = present(&mut canvas, 0, 10_001, true, 0.048);
        assert!(next.animating);
    }

    #[test]
    fn hidden_reader_keeps_rebased_fractional_anchor_without_old_wheel_target() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 10, 200, false, 0.0);
        canvas.scroll(3.25, true);
        let before = present(&mut canvas, 10, 200, false, 0.016);
        canvas.page(18, 20.0); // This destination must not resume after hiding.
        canvas.suspend();
        // Projection rebases the same reading anchor by 100 appended rows.
        let resumed = present(&mut canvas, before.offset_rows + 100, 300, false, 30.0);
        assert_eq!(resumed.offset_rows, before.offset_rows + 100);
        assert_eq!(resumed.translation, before.translation);
        assert!(!resumed.follows_live);
        assert!(!resumed.animating);
    }

    #[test]
    fn hidden_reader_resize_and_explicit_return_to_live_keep_ownership() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 10, 200, false, 0.0);
        canvas.suspend();
        let resumed = canvas.present(22, 400, 4, 30, 100, false, 24.0, 10.0, false);
        assert_eq!(resumed.offset_rows, 22);
        assert!(!resumed.follows_live);
        assert!(!resumed.animating);
        canvas.suspend();
        let live = canvas.present(0, 400, 4, 30, 100, true, 24.0, 11.0, false);
        assert_eq!(live.offset_rows, 0);
        assert!(live.follows_live);
        assert!(!live.animating);
    }

    #[test]
    fn resumed_first_frame_thumb_seek_wins_over_live_tail() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 0, 200, true, 0.0);
        canvas.suspend();
        assert!(canvas.seek_pixels(123.25));
        let resumed = present(&mut canvas, 0, 10_000, true, 0.032);
        assert_eq!(resumed.offset_rows, 7);
        assert_eq!(resumed.translation, 16.75);
        assert!(!resumed.follows_live);
        assert!(!resumed.animating);
    }

    #[test]
    fn resumed_first_frame_wheel_and_page_keep_new_input_in_order() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 0, 200, true, 0.0);
        canvas.suspend();
        canvas.scroll(3.25, true);
        assert!(canvas.page(18, 20.0));
        let resumed = present(&mut canvas, 0, 10_000, true, 0.032);
        assert_eq!(resumed.offset_rows, 1);
        assert_eq!(resumed.translation, 16.75);
        assert!(!resumed.follows_live);
        assert!(resumed.animating);
        let settled = present(&mut canvas, 1, 10_000, false, 1.0);
        assert_eq!(settled.offset_rows, 19);
        assert_eq!(settled.translation, 16.75);
    }

    #[test]
    fn resumed_first_frame_selection_cancels_new_page_not_new_thumb() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 0, 200, true, 0.0);
        canvas.suspend();
        canvas.page(18, 20.0);
        canvas.pause_follow();
        let paused = present(&mut canvas, 0, 10_000, true, 0.032);
        assert!(!paused.follows_live);
        assert!(!paused.animating);
        assert_eq!(paused.offset_rows, 0);
        canvas.suspend();
        canvas.page(18, 20.0);
        canvas.stop();
        canvas.seek_pixels(123.25);
        let thumb = present(&mut canvas, 0, 10_000, false, 0.064);
        assert_eq!(thumb.offset_rows, 7);
        assert!(!thumb.animating);
    }

    #[test]
    fn paging_animates_and_scrollbar_seeks_keep_fractional_pixels() {
        let mut canvas = TranscriptCanvas::default();
        assert!(!canvas.page(18, 20.0));
        assert!(!canvas.seek_pixels(23.5));
        present(&mut canvas, 0, 200, true, 0.0);
        assert!(canvas.page(18, 20.0));
        let moving = present(&mut canvas, 0, 200, true, 0.016);
        assert!(moving.animating);
        assert!(moving.offset_rows > 0 && moving.offset_rows < 18);
        assert!(!moving.follows_live);
        assert!(canvas.seek_pixels(183.25));
        let seek = present(&mut canvas, moving.offset_rows, 200, false, 0.032);
        assert_eq!(seek.offset_rows, 10);
        assert_eq!(seek.translation, 16.75);
        assert!(!seek.animating);
        assert!(canvas.seek_pixels(0.0));
        let live = present(&mut canvas, 10, 200, false, 0.048);
        assert_eq!(live.offset_rows, 0);
        assert!(live.follows_live);
    }

    #[test]
    fn late_frames_do_not_skip_the_middle_of_a_discrete_wheel() {
        for interval in [0.075, 0.25, 0.57] {
            let mut canvas = TranscriptCanvas::default();
            present(&mut canvas, 10, 200, false, 0.0);
            canvas.scroll(60.0, false);
            let mut offset = 10;
            let mut positions = Vec::new();
            for tick in 0..8 {
                let frame = present(
                    &mut canvas,
                    offset,
                    200,
                    false,
                    3.0 + interval * tick as f64,
                );
                offset = frame.offset_rows;
                let value = (offset as f32 * 20.0 - frame.translation).round() as i32;
                positions.push(value);
            }
            assert!(positions.windows(2).all(|p| p[0] <= p[1]));
            positions.dedup();
            assert!(positions.len() >= 3, "interval {interval}, {positions:?}");
            assert_eq!(positions.last(), Some(&260));
            assert!(!canvas.motion.is_animating());
        }
    }

    #[test]
    fn first_wheel_after_idle_starts_at_the_painted_position() {
        for gap in [0.016, 0.4, 300.0] {
            let mut canvas = TranscriptCanvas::default();
            present(&mut canvas, 10, 200, false, 0.0);
            canvas.scroll(60.0, false);
            let first = present(&mut canvas, 10, 200, false, gap);
            let displacement = first.offset_rows as f32 * 20.0 - first.translation - 200.0;
            assert!(first.animating && (1.0..3.0).contains(&displacement));
            let second = present(&mut canvas, first.offset_rows, 200, false, gap + 0.016);
            assert!(second.offset_rows as f32 * 20.0 - second.translation > 209.0);
            let end = present(&mut canvas, second.offset_rows, 200, false, gap + 1.0);
            assert!(!end.animating);
            assert_eq!(end.offset_rows, 13);
        }
    }

    #[test]
    fn idle_wheel_does_not_delay_a_direct_seek_or_reduced_motion() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 5, 200, false, 0.0);
        canvas.scroll(60.0, false);
        canvas.seek_pixels(81.5);
        let direct = present(&mut canvas, 5, 200, false, 10.0);
        assert!(!direct.animating);
        assert_eq!(direct.translation, 18.5);
        canvas.scroll(40.0, false);
        let reduced = canvas.present(5, 200, 1, 20, 80, false, 20.0, 50.0, true);
        assert!(!reduced.animating);
        assert_eq!(reduced.offset_rows, 7);
        assert_eq!(reduced.translation, 18.5);
    }

    #[test]
    fn precision_pixels_remain_fractional_after_input_stops() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 0, 200, true, 0.0);
        canvas.scroll(3.25, true);
        let frame = present(&mut canvas, 0, 200, true, 0.016);
        assert_eq!(frame.offset_rows, 1);
        assert_eq!(frame.translation, 16.75);
        assert!(!frame.animating);
        assert!(!frame.follows_live);
        let idle = present(&mut canvas, 1, 200, false, 3.0);
        assert_eq!(idle.translation, frame.translation);
    }

    #[test]
    fn resize_and_font_zoom_preserve_fractional_reading_anchor() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 10, 200, false, 0.0);
        canvas.scroll(5.0, true);
        let before = present(&mut canvas, 10, 200, false, 0.016);
        assert_eq!(before.offset_rows, 11);
        let resized = canvas.present(16, 220, 2, 30, 100, false, 24.0, 0.032, false);
        assert_eq!(resized.offset_rows, 16);
        assert_eq!(resized.translation, 18.0);
        assert!(!resized.follows_live);
        assert!(!resized.animating);
    }

    #[test]
    fn resize_during_streaming_keeps_follow_at_the_live_edge() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 0, 200, true, 0.0);
        let moving = present(&mut canvas, 0, 205, true, 0.016);
        assert!(moving.animating);
        let resized = canvas.present(
            moving.offset_rows,
            205,
            2,
            30,
            100,
            true,
            24.0,
            0.032,
            false,
        );
        assert_eq!(resized.offset_rows, 0);
        assert_eq!(resized.translation, 0.0);
        assert!(resized.follows_live);
        assert!(!resized.animating);
    }

    #[test]
    fn resize_with_reduced_motion_uses_presented_anchor_not_old_destination() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 10, 200, false, 0.0);
        canvas.scroll(-5.0, true);
        let old = present(&mut canvas, 10, 200, false, 0.016);
        assert_eq!(old.translation, 5.0);
        canvas.scroll(120.0, false);
        let resized = canvas.present(16, 220, 2, 30, 100, false, 24.0, 0.032, true);
        assert_eq!(resized.offset_rows, 16);
        assert_eq!(resized.translation, 6.0);
        assert!(!resized.animating);
        assert!(!resized.follows_live);
        let idle = canvas.present(16, 220, 2, 30, 100, false, 24.0, 0.048, true);
        assert_eq!(idle, resized);
    }

    #[test]
    fn reduced_motion_without_reflow_still_completes_requested_wheel_motion() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 10, 200, false, 0.0);
        canvas.scroll(120.0, false);
        let frame = canvas.present(10, 200, 200, 20, 80, false, 20.0, 0.016, true);
        assert_eq!(frame.offset_rows, 16);
        assert!(!frame.animating);
        assert!(!frame.follows_live);
    }

    #[test]
    fn resize_does_not_preserve_fraction_over_explicit_return_to_live() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 10, 200, false, 0.0);
        canvas.scroll(5.0, true);
        present(&mut canvas, 10, 200, false, 0.016);
        let live = canvas.present(0, 200, 2, 30, 100, true, 24.0, 0.032, false);
        assert_eq!(live.offset_rows, 0);
        assert_eq!(live.translation, 0.0);
        assert!(live.follows_live);
    }

    #[test]
    fn output_growth_keeps_reading_anchor_and_subpixel_remainder() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 10, 200, false, 0.0);
        canvas.scroll(4.5, true);
        let before = present(&mut canvas, 10, 200, false, 0.016);
        let after = present(&mut canvas, 16, 205, false, 0.032);
        assert_eq!(after.offset_rows, before.offset_rows + 5);
        assert_eq!(after.translation, before.translation);
        assert!(!after.animating);
    }

    #[test]
    fn streaming_tail_moves_continuously_and_then_sleeps() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 0, 200, true, 0.0);
        let mut frame = present(&mut canvas, 0, 201, true, 0.016);
        assert!(frame.animating);
        assert!(frame.offset_rows > 0);
        assert!(frame.translation > 0.0 && frame.translation < 20.0);
        for tick in 2..180 {
            frame = present(
                &mut canvas,
                frame.offset_rows,
                201,
                true,
                tick as f64 / 60.0,
            );
        }
        assert_eq!(frame.offset_rows, 0);
        assert!(!frame.animating);
        assert!(frame.follows_live);
    }

    #[test]
    fn large_streaming_bursts_bound_visual_catch_up_without_changing_extent() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 0, 200, true, 0.0);
        let mut frame = present(&mut canvas, 0, 10_200, true, 0.016);
        assert!(frame.animating);
        assert!(frame.follows_live);
        assert!(frame.offset_rows <= 40);
        assert_eq!(canvas.document_rows, 10_200);
        for tick in 2..180 {
            frame = present(
                &mut canvas,
                frame.offset_rows,
                10_200,
                true,
                tick as f64 / 60.0,
            );
        }
        assert_eq!(frame.offset_rows, 0);
        assert!(!frame.animating);
    }

    #[test]
    fn repeated_bursts_stay_bounded_but_never_pull_a_reader_to_live() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 0, 200, true, 0.0);
        let mut frame = present(&mut canvas, 0, 10_200, true, 0.016);
        for tick in 2..20 {
            frame = present(
                &mut canvas,
                frame.offset_rows,
                200 + tick * 10_000,
                true,
                tick as f64 / 60.0,
            );
            assert!(frame.offset_rows <= 40);
        }
        canvas.scroll(5.25, true);
        frame = present(&mut canvas, frame.offset_rows, 190_200, true, 0.34);
        assert!(!frame.follows_live);
        let held = frame;
        frame = present(&mut canvas, held.offset_rows + 10_000, 200_200, false, 0.36);
        assert_eq!(frame.offset_rows, held.offset_rows + 10_000);
        assert_eq!(frame.translation, held.translation);
        assert!(!frame.follows_live);
        assert!(!frame.animating);
    }

    #[test]
    fn large_burst_never_caps_an_old_history_reading_anchor() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 8_000, 10_200, false, 0.0);
        canvas.scroll(7.25, true);
        let before = present(&mut canvas, 8_000, 10_200, false, 0.016);
        let after = present(
            &mut canvas,
            before.offset_rows + 10_000,
            20_200,
            false,
            0.032,
        );
        assert_eq!(after.offset_rows, before.offset_rows + 10_000);
        assert_eq!(after.translation, before.translation);
        assert!(!after.follows_live);
        assert!(!after.animating);
    }

    #[test]
    fn reduced_motion_burst_goes_directly_to_live() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 0, 200, true, 0.0);
        let frame = canvas.present(0, 10_200, 2, 20, 80, true, 20.0, 0.016, true);
        assert_eq!(frame.offset_rows, 0);
        assert_eq!(frame.translation, 0.0);
        assert!(frame.follows_live);
        assert!(!frame.animating);
    }

    #[test]
    fn composer_and_history_share_an_invertible_geometry() {
        let geometry = CanvasGeometry {
            translation: 7.25,
            margin: true,
            composer_start: Some(18),
        };
        for row in [0, 5, 17, 18, 19] {
            let y = 10.0 + row as f32 * 20.0 + 5.0 - geometry.row_offset(row, 20.0);
            let restored = geometry.inverse_y(y, 10.0, 20.0);
            assert_eq!(restored, 10.0 + row as f32 * 20.0 + 5.0);
        }
        assert_eq!(18.0 * 20.0 - geometry.row_offset(18, 20.0), 17.0 * 20.0);
    }

    #[test]
    fn shrinking_history_rebases_before_clamping_the_old_position() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 80, 200, false, 0.0);
        canvas.scroll(3.5, true);
        let before = present(&mut canvas, 80, 200, false, 0.016);
        let after = present(&mut canvas, 11, 40, false, 0.032);
        assert_eq!(after.offset_rows, 11);
        assert_eq!(after.translation, before.translation);
    }

    #[test]
    fn fixed_capacity_history_replacement_keeps_fractional_anchor() {
        let mut canvas = TranscriptCanvas::default();
        canvas.present(10, 200, 1, 20, 80, false, 20.0, 0.0, false);
        canvas.scroll(7.5, true);
        let before = canvas.present(10, 200, 1, 20, 80, false, 20.0, 0.016, false);
        let after = canvas.present(9, 200, 2, 20, 80, false, 20.0, 0.032, false);
        assert_eq!(after.offset_rows, 9);
        assert_eq!(after.translation, before.translation);
    }

    #[test]
    fn suspended_tab_settles_pending_motion_without_replaying_it() {
        let mut canvas = TranscriptCanvas::default();
        present(&mut canvas, 0, 200, true, 0.0);
        canvas.scroll(90.0, false);
        let moving = present(&mut canvas, 0, 200, true, 0.016);
        assert!(moving.animating);
        let resumed = present(&mut canvas, moving.offset_rows, 200, false, 3.0);
        assert!(!resumed.animating);
        assert_eq!(resumed.offset_rows, 5);
        assert_eq!(resumed.translation, 10.0);
    }
    #[test]
    fn hiding_again_discards_unpresented_resume_input() {
        let mut canvas = TranscriptCanvas::default();
        canvas.present(0, 200, 1, 20, 80, true, 20.0, 0.0, false);
        canvas.suspend();
        canvas.page(18, 20.0);
        assert!(canvas.seek_pixels(123.25));
        canvas.suspend();
        let restored = canvas.present(0, 400, 2, 20, 80, true, 20.0, 0.032, false);
        assert_eq!(restored.offset_rows, 0);
        assert!(restored.follows_live);
        assert!(!restored.animating);
    }
}
