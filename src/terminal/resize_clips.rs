//! Hard rows have no soft-wrap seam. Once resized, a path ending in ":5"
//! and one shortened from ":58" have identical cells. Remember the loss
//! while the old cells are still available, without saving any hidden text.
use super::{HashMap, HashSet, RawRowId, RowMutation, ScreenState, TerminalCell, TerminalGrid};

#[derive(Clone, Copy)]
struct Clip {
    end: usize,
    redrawn: usize,
}

#[derive(Default)]
pub(super) struct ResizeClips(HashMap<RawRowId, Clip>);

fn text_cell(cell: &TerminalCell) -> bool {
    cell.flags.wide_continuation() || (cell.character != '\0' && !cell.character.is_whitespace())
}

impl ResizeClips {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn contains(&self, id: RawRowId) -> bool {
        self.0.contains_key(&id)
    }

    pub(super) fn before_resize(
        &mut self,
        grid: &TerminalGrid,
        cols: usize,
        rows: usize,
        transferred: usize,
    ) {
        // Transferred top rows enter history with their original width and ID.
        let bottom = grid.rows().min(transferred + rows);
        if !self.is_empty() {
            for row in bottom..grid.rows() {
                self.remove(grid.row_id(row));
            }
        }
        if cols >= grid.row_len() {
            return;
        }
        for row in transferred..bottom {
            let id = grid.row_id(row);
            let cells = &grid[row];
            // The engine erases a dangling wide lead at the new right edge.
            let end = cols - usize::from(cells[cols - 1].flags.wide());
            if end == 0 || !id.is_tracked() {
                self.remove(id);
            } else if text_cell(&cells[end - 1]) && text_cell(&cells[end]) {
                self.0.insert(id, Clip { end, redrawn: 0 });
            } else if let Some(clip) = self.0.get_mut(&id) {
                // Growing the grid only adds blanks. A subsequent shrink
                // through those blanks must not certify the old fragment.
                clip.end = clip.end.min(end);
                if clip.redrawn >= clip.end {
                    self.remove(id);
                }
            }
        }
    }

    pub(super) fn on_mutation(&mut self, screen: &ScreenState, effect: &RowMutation) {
        let Some(clip) = self.0.get_mut(&effect.row_id) else {
            return;
        };
        let grid = &screen.grid;
        if let Some(printed) = &effect.printed {
            // IRM prints a glyph and shifts the old suffix to its right.
            if screen.insert_mode && effect.changed.end > printed.end && printed.start < clip.end {
                clip.end = (clip.end + printed.len()).min(grid.row_len());
            }
            // A redraw can arrive as many ASCII runs and wide glyphs. A
            // cursor jump and an isolated edit do not replace the old row.
            if printed.start <= clip.redrawn {
                clip.redrawn = clip.redrawn.max(printed.end);
            }
            if clip.redrawn >= clip.end {
                self.remove(effect.row_id);
            }
        } else if effect.changed.start < clip.end {
            // DCH/ICH also report changed cells. They can move a clipped
            // fragment, so only trust a clear or a subsequent full redraw.
            clip.redrawn = clip.redrawn.min(effect.changed.start);
            let tail = &grid[effect.row][clip.redrawn..];
            if let Some(last) = tail.iter().rposition(text_cell) {
                clip.end = clip.redrawn + last + 1;
            } else {
                self.remove(effect.row_id);
            }
        }
    }

    pub(super) fn on_erase(&mut self, grid: &TerminalGrid, spans: &[(usize, usize, usize)]) {
        if !self.is_empty() {
            for &(row, start, end) in spans {
                if row < grid.rows() && start == 0 && end >= grid.row_len() {
                    self.remove(grid.row_id(row));
                }
            }
        }
    }

    pub(super) fn copy_row(&mut self, source: RawRowId, copy: RawRowId) {
        if let Some(clip) = self.0.get(&source).copied().filter(|_| copy.is_tracked()) {
            self.0.insert(copy, clip);
        }
    }

    pub(super) fn remove(&mut self, id: RawRowId) {
        self.0.remove(&id);
    }

    pub(super) fn forget_history(&mut self, evicted: &HashSet<RawRowId>) {
        self.0.retain(|id, _| !evicted.contains(id));
    }
}

#[cfg(test)]
mod tests {
    use crate::terminal::TerminalState;
    use jterm_engine::native_terminal::NativeTerminalHost;

    #[test]
    fn han_prefix_leaves_the_last_wide_head_live_across_a_read_and_wrap() {
        let mut term = TerminalState::new(8, 3);
        assert!(term.enable_native_grapheme_model());
        assert!(term.permits_grapheme_han_prefix());
        term.process_batch("春夏秋冬".as_bytes());
        term.process_batch("\u{fe0f}九".as_bytes());
        assert_eq!(term.native_cluster_at(0, 6), Some("冬\u{fe0f}"));
        assert_eq!(term.vt.screen.grid[1][0].character, '九');
        assert_eq!(term.vt.screen.last_printed_char, Some('九'));
    }

    #[test]
    fn ascii_batch_resumes_on_other_rows_and_after_complete_redraw() {
        let mut term = TerminalState::new(60, 4);
        assert!(term.permits_grapheme_ascii_batch());
        assert!(term.permits_grapheme_han_prefix());
        term.process_batch(b"tests/smoke.rs:58");
        term.on_resize("tests/smoke.rs:5".len(), 4);
        assert!(!term.permits_grapheme_ascii_batch());
        assert!(!term.permits_grapheme_han_prefix());
        term.process_batch(b"\r\na different row");
        assert!(term.permits_grapheme_ascii_batch());
        assert!(term.permits_grapheme_han_prefix());
        term.process_batch(b"\x1b[Htests/");
        assert!(!term.permits_grapheme_ascii_batch());
        assert!(!term.permits_grapheme_han_prefix());
        term.process_batch(b"smoke.rs:5");
        assert!(term.permits_grapheme_ascii_batch());
        assert!(term.permits_grapheme_han_prefix());
    }

    #[test]
    fn height_transfers_keep_old_width_and_dropped_rows_release_their_markers() {
        let mut term = TerminalState::new(40, 4);
        term.process_batch(b"./first.rs:58\r\n./second.rs:58\r\n./third.rs:58\r\n./fourth.rs:58");
        let ids: Vec<_> = (0..4).map(|i| term.vt.screen.grid.row_id(i)).collect();
        term.on_resize(10, 3);
        assert_eq!(term.scrollback[0].raw_row_id(), ids[0]);
        assert!(!term.resize_clips.contains(ids[0]));
        assert!(ids[1..].iter().all(|&id| term.resize_clips.contains(id)));

        // Shrink from the top cursor position, discarding the bottom row.
        term.process_batch(b"\x1b[H");
        term.on_resize(10, 2);
        assert!(!term.resize_clips.contains(ids[3]));
        term.process_batch(b"\x1b[2;1H\r\n\r\n");
        term.set_max_scrollback(1);
        assert!(!term.resize_clips.contains(ids[1]));
        assert!(term.resize_clips.contains(ids[2]));
        term.process_batch(b"\x1b[3J");
        assert!(term.resize_clips.is_empty());
    }

    #[test]
    fn changes_in_padding_do_not_restore_a_cut_token_but_a_split_redraw_does() {
        let mut term = TerminalState::new(60, 4);
        term.process_batch(b"tests/smoke.rs:58");
        let width = "tests/smoke.rs:5".len();
        term.on_resize(width, 4);
        term.on_resize(60, 4);
        term.on_resize(width + 2, 4);
        assert!(!term.resize_clips.is_empty());
        term.process_batch(b"\rtests/");
        assert!(!term.resize_clips.is_empty());
        term.process_batch(b"smoke.rs:5");
        assert!(term.resize_clips.is_empty());
    }

    #[test]
    fn inferred_completion_keeps_byte_limit_separate_from_physical_loss() {
        let mut term = TerminalState::new(60, 4);
        term.process_batch(b"\x1b]133;A\x07\x1b]133;C;id=first\x07tests/smoke.rs:58\r\n");
        term.on_resize("tests/smoke.rs:5".len(), 4);
        term.process_batch(b"\x1b]133;A\x07");
        let record = term.command_record("first").unwrap();
        assert!(record.complete && record.capture_clipped_by_resize);
        assert!(!record.captured_output.as_ref().unwrap().truncated);
        assert!(term.command_output_text("first", 512).unwrap().truncated);
    }

    #[test]
    fn clipped_capture_round_trips_without_relocating_styles_or_inventing_bytes() {
        let mut term = TerminalState::new(60, 4);
        term.process_batch(
            b"\x1b]133;A\x07$ \x1b]133;B\x07show\r\n\x1b]133;C;id=cut\x07\x1b[1mtests/smoke.rs:58\x1b[0m\r\n",
        );
        term.on_resize("tests/smoke.rs:5".len(), 4);
        term.process_batch(b"\x1b]133;D;0;id=cut\x07");
        let output = term.take_completed_command_outputs().pop().unwrap();
        assert!(output.truncated);
        assert_eq!(output.output, "tests/smoke.rs:5\n");
        assert_eq!(output.total_bytes, output.output.len());
        let live = term.command_record("cut").unwrap();
        assert!(live.capture_clipped_by_resize);
        assert!(!live.captured_output.as_ref().unwrap().truncated);

        let history = term.completed_history_checkpoint("pane").unwrap();
        let mut restored = TerminalState::new(60, 4);
        restored.restore_completed_history(history).unwrap();
        let record = restored.command_records().back().unwrap();
        let text = record.captured_output.as_ref().unwrap();
        assert!(text.truncated);
        assert_eq!(text.text, output.output);
        let attrs = record.captured_annotations.as_ref().unwrap();
        assert_eq!(&text.text[attrs.spans[0].bytes.clone()], "tests/smoke.rs:5");
        assert!(attrs.spans[0].style.flags.bold());
    }
}
