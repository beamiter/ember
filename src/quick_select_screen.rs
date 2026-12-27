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
        let mut clipped = false;
        picker.scan_grid(rows.len(), wrapped, |row, line| {
            if frame.row_clipped_by_resize(row) {
                clipped = true;
                return None;
            }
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
        if clipped {
            picker.note_clipped_row();
        }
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
                    if output.truncated || record.capture_clipped_by_resize || !record.complete {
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

    const CUT_WIDTH: usize = "Check    tests/smoke.rs:5".len();

    fn clipped_smoke_location() -> TerminalState {
        let mut terminal = TerminalState::new(60, 4);
        terminal.process_batch(b"Check    tests/smoke.rs:58\r\n");
        terminal.on_resize(CUT_WIDTH, 4);
        terminal
    }

    fn assert_only_clipped(picker: QuickSelect) {
        assert!(picker.has_clipped_rows());
        assert_eq!(picker.copy_all(), None);
    }

    #[test]
    fn narrowing_keeps_complete_edge_values_but_never_copies_a_shortened_line_number() {
        let mut terminal = TerminalState::new(60, 4);
        terminal.process_batch(
            b"Build    src/main.rs:12:4    src/app/input.rs:42:9\r\n\
              Check    tests/smoke.rs:58   ./scripts/check.py\r\n\
              Server   127.0.0.1:8080\r\n",
        );
        terminal.on_resize(CUT_WIDTH, 4);
        let picker = capture(&mut terminal);
        assert!(picker.has_clipped_rows());
        assert_eq!(
            picker.copy_all().as_deref(),
            Some("127.0.0.1:8080\nsrc/main.rs:12:4")
        );
    }

    #[test]
    fn a_redraw_can_legitimately_print_the_same_prefix_as_a_complete_value() {
        let mut terminal = clipped_smoke_location();
        let before =
            terminal.projected_viewport(crate::terminal::HistoryProjection::identity(), false);
        terminal.process_batch(b"\x1b[HCheck    tests/smoke.rs:5\r\n");
        let after = capture(&mut terminal);
        assert!(!after.has_clipped_rows());
        assert_eq!(after.copy_all().as_deref(), Some("tests/smoke.rs:5"));
        // The old frame has identical cells but predates the real redraw.
        assert_only_clipped(QuickSelect::from_frame(&before, &terminal));
    }

    #[test]
    fn clipping_survives_an_unrelated_edit_growth_and_dch_until_the_line_is_erased() {
        let mut terminal = clipped_smoke_location();
        terminal.process_batch(b"\x1b[H!");
        assert_only_clipped(capture(&mut terminal));
        terminal.on_resize(60, 4);
        assert_only_clipped(capture(&mut terminal));
        // DCH shifts the damaged value left. It does not overwrite that value.
        terminal.process_batch(b"\x1b[H\x1b[P");
        assert_only_clipped(capture(&mut terminal));
        terminal.process_batch(b"\x1b[H\x1b[2K./fresh.rs");
        let fresh = capture(&mut terminal);
        assert!(!fresh.has_clipped_rows());
        assert_eq!(fresh.copy_all().as_deref(), Some("./fresh.rs"));
    }

    #[test]
    fn moving_a_fragment_is_not_a_redraw_even_in_insert_mode() {
        for shift in [b"\x1b[P".as_slice(), b"\x1b[@", b"\x1b[4h \x1b[4l"] {
            let mut terminal = clipped_smoke_location();
            terminal.on_resize(60, 4);
            terminal.process_batch(b"\x1b[H");
            terminal.process_batch(shift);
            assert_only_clipped(capture(&mut terminal));
            if shift != b"\x1b[P" {
                // One damaged digit now survives past the original edge.
                terminal.process_batch(b"\x1b[HCheck    tests/smoke.rs:5");
                assert_only_clipped(capture(&mut terminal));
            }
            terminal.process_batch(b"\x1b[HCheck    tests/smoke.rs:58\r\n");
            let picker = capture(&mut terminal);
            assert!(!picker.has_clipped_rows());
            assert_eq!(picker.copy_all().as_deref(), Some("tests/smoke.rs:58"));
        }
    }

    #[test]
    fn both_scroll_transfers_and_clear_screen_snapshots_preserve_clipping() {
        // A physical scroll moves the original row. ED 2 instead archives a
        // fresh copy and clears the live row while keeping its original ID.
        for operation in [b"\r\n\r\n\r\n".as_slice(), b"\x1b[2J"] {
            let mut terminal = clipped_smoke_location();
            terminal.process_batch(operation);
            terminal.scroll(1);
            assert_only_clipped(capture(&mut terminal));
            terminal.scroll_to_bottom();
            terminal.process_batch(b"\x1b[H./fresh.rs");
            assert_eq!(
                capture(&mut terminal).copy_all().as_deref(),
                Some("./fresh.rs")
            );
        }
    }

    #[test]
    fn height_transfer_reflows_the_intact_line_number_at_the_new_width() {
        let mut terminal = TerminalState::new(60, 6);
        terminal.process_batch(b"\r\nCheck    tests/smoke.rs:58\r\n\r\n\r\n\r\n");
        // Losing height moves the row into history at its original width.
        // Both halves of the reflowed line are now visible together.
        terminal.on_resize(CUT_WIDTH, 2);
        terminal.scroll(4);
        let picker = capture(&mut terminal);
        assert!(!picker.has_clipped_rows());
        assert_eq!(picker.copy_all().as_deref(), Some("tests/smoke.rs:58"));
    }

    #[test]
    fn scrolling_over_a_reflowed_url_never_offers_its_prefix_or_path_suffix() {
        let mut terminal = TerminalState::new(60, 2);
        terminal.process_batch(b"\r\n\r\nhttps://example.test/aaa/src/lib.rs:58\r\n\r\n");
        // Both halves would be valid candidates in isolation.
        terminal.on_resize("https://example.test/aaa/".len(), 2);
        terminal.scroll(3);
        assert_eq!(capture(&mut terminal).copy_all(), None);
        terminal.scroll(-1);
        assert_eq!(
            capture(&mut terminal).copy_all().as_deref(),
            Some("https://example.test/aaa/src/lib.rs:58")
        );
        terminal.scroll(-1);
        assert_eq!(capture(&mut terminal).copy_all(), None);
    }

    #[test]
    fn shrinking_the_alternate_screen_also_clips_the_hidden_primary_grid() {
        let mut terminal = TerminalState::new(60, 4);
        terminal.process_batch(
            b"Check    tests/smoke.rs:58\r\n\x1b[?1049h\x1b[HOther    tests/other.rs:58\r\n",
        );
        terminal.on_resize(CUT_WIDTH, 4);
        assert_only_clipped(capture(&mut terminal));
        terminal.process_batch(b"\x1b[?1049l");
        assert_only_clipped(capture(&mut terminal));
    }

    #[test]
    fn clipping_at_a_wide_glyph_handles_both_the_lead_and_continuation_cells() {
        for width in ["./lib.rs".len() + 1, "./lib.rs".len() + 2] {
            let mut terminal = TerminalState::new(40, 4);
            terminal.process_batch("./lib.rs界.txt\r\n".as_bytes());
            terminal.on_resize(width, 4);
            assert_only_clipped(capture(&mut terminal));
        }
    }

    #[test]
    fn native_wide_redraw_keeps_the_cluster_and_exact_source_location() {
        for glyph in ["🇨🇳", "✈️"] {
            let path = format!("./{glyph}.rs:86:9");
            let redraw = format!("\r{path}");
            for packet_size in [redraw.len(), 1] {
                let mut terminal = TerminalState::new_native_session(40, 4);
                assert!(terminal.enable_native_grapheme_model());
                terminal.process_batch("./界.rs:58:7".as_bytes());
                let before = terminal
                    .projected_viewport(crate::terminal::HistoryProjection::identity(), false);

                // Overwrite in place without erasing. A one-cell rendering
                // leaves the old final 7 behind and turns column 9 into 97.
                for packet in redraw.as_bytes().chunks(packet_size) {
                    terminal.process_batch(packet);
                }
                let mut picker = capture(&mut terminal);
                assert_eq!(picker.copy_all().as_deref(), Some(path.as_str()));
                picker.filter("line:86 col:9");
                assert_eq!(picker.copy_json(), Some(format!(r#"["{path}"]"#)));
                let previous = QuickSelect::from_frame(&before, &terminal);
                assert_eq!(previous.copy_all().as_deref(), Some("./界.rs:58:7"));
            }
        }
    }

    #[test]
    fn native_non_emoji_variation_selector_excludes_the_whole_path() {
        let mut terminal = TerminalState::new_native_session(40, 4);
        assert!(terminal.enable_native_grapheme_model());
        terminal.process_batch("./a\u{fe0f}.rs:86:9 ./ok.rs".as_bytes());
        let picker = capture(&mut terminal);
        assert_eq!(picker.copy_all().as_deref(), Some("./ok.rs"));
    }

    #[test]
    fn command_archive_only_restores_locations_captured_before_the_resize() {
        for completed_first in [false, true] {
            let mut terminal = TerminalState::new(60, 4);
            terminal.process_batch(
                b"\x1b]133;A\x07$ \x1b]133;B\x07echo\r\n\x1b]133;C\x07Check    tests/smoke.rs:58\r\n",
            );
            if !completed_first {
                terminal.on_resize(CUT_WIDTH, 4);
            }
            terminal.process_batch(b"\x1b]133;D;0\x07");
            if completed_first {
                terminal.on_resize(CUT_WIDTH, 4);
            }
            let expected = completed_first.then_some("tests/smoke.rs:58");
            let picker = capture(&mut terminal);
            assert!(picker.has_clipped_rows());
            assert_eq!(picker.copy_all().as_deref(), expected);
            terminal.process_batch(b"\x1b[2J\x1b[H");
            assert_eq!(capture(&mut terminal).copy_all().as_deref(), expected);
        }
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
