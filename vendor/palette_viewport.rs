//! Geometry from the last completed palette layout. One bounded buffer is
//! reused across repaints. No query or clipboard text is kept in this cache.
#[derive(Default)]
pub(crate) struct Viewport {
    height: f32,
    rows: Vec<(f32, f32)>,
}

impl Viewport {
    pub(crate) fn reset(&mut self, height: f32) {
        self.height = height;
        self.rows.clear();
    }

    #[allow(
        dead_code,
        reason = "Only the desktop renderer records row bounds in the shared palette model"
    )]
    pub(crate) fn record(&mut self, top: f32, bottom: f32) {
        self.rows.push((top, bottom));
    }

    /// Advance by fully displayed rows, with a row of overlap. If a filter
    /// changed before layout, or a single row is taller than the viewport,
    /// still allow one step, but never skip an unseen result.
    pub(crate) fn target(&self, current: usize, len: usize, forward: bool) -> usize {
        let last = len.saturating_sub(1);
        let current = current.min(last);
        let step = if forward { 1 } else { -1 };
        let adjacent = current.saturating_add_signed(step).min(last);
        if self.rows.len() != len || self.height <= 0. || current == adjacent {
            return adjacent;
        }
        let (top, bottom) = self.rows[current];
        let mut next = adjacent;
        while let Some(i) = next.checked_add_signed(step).filter(|&i| i < len) {
            let (y, end) = self.rows[i];
            let span = if forward { end - top } else { bottom - y };
            if !span.is_finite() || span <= 0. || span > self.height + 0.5 {
                break;
            }
            next = i;
        }
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_respect_gaps_oversized_rows_and_live_resizing() {
        let rows = [
            (0., 20.),
            (23., 72.),
            (75., 96.),
            (100., 340.),
            (344., 366.),
        ];
        let mut page = Viewport::default();
        for height in [100., 55.] {
            page.reset(height);
            for (start, end) in rows {
                page.record(start, end);
            }
            assert_eq!(page.target(0, 5, true), if height == 100. { 2 } else { 1 });
            assert_eq!(page.target(2, 5, false), if height == 100. { 0 } else { 1 });
            assert_eq!(page.target(2, 5, true), 3);
            assert_eq!(page.target(3, 5, true), 4);
            assert_eq!(page.target(4, 5, false), 3);
            assert_eq!(page.target(4, 5, true), 4);
            assert_eq!(page.target(0, 5, false), 0);
        }
        page.reset(0.);
        assert_eq!(page.target(0, 20, true), 1);
        assert_eq!(page.target(100, 0, true), 0);
    }
}
