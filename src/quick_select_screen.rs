//! Read complete logical rows from the same immutable frame as the renderer.
//! Work only on demand. A spacer, collapsed block or resize seam must never
//! splice two unrelated fragments into a new address.
use crate::{
    quick_select::QuickSelect,
    terminal::{ProjectedRowKind, ProjectedViewport, TerminalState},
};
use jterm_engine::WrapMargin;

impl QuickSelect {
    pub(crate) fn from_frame(frame: &ProjectedViewport, terminal: &TerminalState) -> Self {
        let mut picker = Self::new();
        let rows = frame.cells();
        let wraps = frame.row_wrapped();
        let margins = frame.link_wrap_margins();
        let wrapped = |row| wraps.get(row) == Some(&true);
        picker.scan_grid(rows.len(), wrapped, |row, line| {
            let margin = margins.get(row).copied().unwrap_or_default();
            if frame.row_kinds().get(row) != Some(&ProjectedRowKind::Raw)
                || margin == WrapMargin::Resized
                || frame.reference_boundaries().iter().any(|&(r, _)| r == row)
            {
                return None;
            }
            // The first visible row can be a continuation of an offscreen
            // line even on the live-grid fast path. Reflow can also start
            // inside a raw row. Do not copy that suffix as a different path.
            if !terminal.is_alt_buffer_active() && (row == 0 || !wrapped(row - 1)) {
                let previous = frame
                    .view_row_absolute(row)
                    .and_then(|raw| raw.checked_sub(1));
                if previous.is_some_and(|raw| terminal.absolute_row_is_wrapped(raw) != Some(false))
                    || frame
                        .first_raw_anchor_in_row(row)
                        .is_some_and(|head| head.column != 0)
                {
                    return None;
                }
            }
            let cells = &rows[row];
            let width = if wrapped(row) {
                cells
                    .len()
                    .saturating_sub(usize::from(margin == WrapMargin::SyntheticGap))
            } else {
                cells
                    .iter()
                    .rposition(|cell| !cell.is_reflow_trimmable_blank())
                    .map_or(0, |col| col + 1)
            };
            for (column, cell) in cells[..width].iter().enumerate() {
                if cell.flags.wide_continuation() {
                    continue;
                }
                if cell.flags.concealed() {
                    return None;
                }
                let mut scalar = [0; 4];
                let text = terminal
                    .native_grapheme_paint_text(frame, row, column)
                    .ok()?
                    .unwrap_or_else(|| cell.character.encode_utf8(&mut scalar));
                line.push(text)?;
            }
            Some(())
        });
        // An inline CLI owns its own scoped transcript, like an alternate
        // screen. Never reintroduce an earlier command via the archive.
        if !terminal.is_alt_buffer_active() && terminal.inline_cli_scope_floor().is_none() {
            let records = terminal.command_records();
            if records.len() > 32 {
                picker.mark_limited();
            }
            for record in records.iter().rev().take(32) {
                if frame.effective_collapsed().contains(&record.sequence) {
                    continue;
                }
                if let Some(output) = &record.captured_output {
                    if output.truncated || !record.complete {
                        picker.mark_limited();
                    } else {
                        let hidden = record
                            .captured_annotations
                            .iter()
                            .flat_map(|annotations| &annotations.spans)
                            .filter(|span| span.style.flags.concealed())
                            .map(|span| span.bytes.clone());
                        picker.scan_archive(&output.text, hidden);
                    }
                }
            }
        }
        picker
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(terminal: &mut TerminalState) -> QuickSelect {
        let frame =
            terminal.projected_viewport(crate::terminal::HistoryProjection::identity(), false);
        QuickSelect::from_frame(&frame, terminal)
    }

    #[test]
    fn joins_real_soft_wraps_and_wide_cells_only_in_the_captured_frame() {
        let mut terminal = TerminalState::new(12, 8);
        terminal.process_input("https://ab/中文/rust\r\n./one\r\n./two\r\n".as_bytes());
        let picker = capture(&mut terminal);
        terminal.process_input(b"\x1b[2J\x1b[H./later");
        assert_eq!(
            picker.copy_all().as_deref(),
            Some("./two\n./one\nhttps://ab/中文/rust")
        );
        assert_eq!(
            capture(&mut terminal).copy_all().as_deref(),
            Some("./later")
        );
    }

    #[test]
    fn a_scrolled_away_url_head_never_leaves_a_copyable_path_at_the_top() {
        let mut terminal = TerminalState::new(12, 3);
        terminal.process_input(b"https://abc/./fragment\r\n./ok\r\n./end");
        assert_eq!(
            capture(&mut terminal).copy_all().as_deref(),
            Some("./end\n./ok")
        );
    }

    #[test]
    fn completing_a_command_does_not_restore_hidden_text_from_the_archive() {
        let mut terminal = TerminalState::new(52, 8);
        terminal.process_input(
            b"\x1b]133;A\x07$ \x1b]133;B\x07pwd\r\n\x1b]133;C\x07/tmp/out\r\n/tmp/\x1b[8msecret\x1b[28m\r\n./ok\r\n\x1b]133;D;0\x07",
        );
        terminal.process_input(b"\x1b[2J\x1b[H");
        assert_eq!(
            capture(&mut terminal).copy_all().as_deref(),
            Some("./ok\n/tmp/out")
        );
    }

    #[test]
    fn collapsed_output_is_not_restored_from_the_archive() {
        let mut terminal = TerminalState::new(52, 6);
        terminal.process_input(
            b"\x1b]133;A\x07$ \x1b]133;B\x07pwd\r\n\x1b]133;C\x07/tmp/out\r\n\x1b]133;D;0\x07",
        );
        assert_eq!(
            capture(&mut terminal).copy_all().as_deref(),
            Some("/tmp/out")
        );
        let zone = terminal.command_records().back().unwrap().sequence;
        let mut policy = crate::terminal::ProjectionPolicy::new();
        assert!(policy.collapse(zone));
        let frame = terminal.projected_viewport_with_state(
            crate::terminal::HistoryProjection::identity(),
            true,
            &policy,
            &mut crate::terminal::ProjectionViewState::new(),
        );
        assert!(frame.effective_collapsed().contains(&zone));
        assert_eq!(QuickSelect::from_frame(&frame, &terminal).copy_all(), None);
    }

    #[test]
    fn alternate_screen_excludes_primary_captures_and_hidden_link_targets() {
        let mut terminal = TerminalState::new(52, 6);
        terminal.process_input(
            b"\x1b]133;A\x07$ \x1b]133;B\x07pwd\r\n\x1b]133;C\x07/tmp/out\r\n\x1b]133;D;0\x07",
        );
        terminal.process_input(b"\x1b[2J\x1b[H./later");
        assert_eq!(
            capture(&mut terminal).copy_all().as_deref(),
            Some("./later\n/tmp/out")
        );
        terminal.process_input(b"\x1b[?1049h\x1b[2J\x1b[H\x1b]8;;https://hidden/\x07./real\x1b]8;;\x07\r\n\x1b[8m/tmp/concealed\x1b[28m");
        assert_eq!(capture(&mut terminal).copy_all().as_deref(), Some("./real"));
    }
}
