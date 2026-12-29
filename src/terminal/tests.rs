use super::hyperlink::{MAX_OSC8_PARAMS_BYTES, MAX_OSC8_URI_BYTES};
use super::state::{
    PROJECTION_PLAN_BUILD_COUNT, PROJECTION_PLAN_HISTORY_LAYOUT_VISITS,
    PROJECTION_PLAN_ORACLE_HISTORY_DECOMPRESSES, PROJECTION_VIEW_HISTORY_DECOMPRESSES,
    VISIBLE_CELLS_RECYCLE_COUNT,
};
use super::ChatInputAction;
use super::{
    ClipboardReadKind, ClipboardReadRequest, Color, CommandState, CursorShape, DisplayPoint,
    ExtractedText, HistoryProjection, HyperlinkId, ProjectedBufferAnchorLocation, ProjectedRowKind,
    ProjectionPolicy, ProjectionViewState, RawCellAnchor, RawRowId, ScrollbackLine, StyleFlags,
    TerminalCell, TerminalDefaultColors, TerminalHostContext, TerminalState, UnderlineStyle,
    FINISHED_OUTPUT_EVICTION_ROW_CHECKS, MAX_CAPTURED_COMMAND_OUTPUT_BYTES, MAX_COMMAND_MARKS,
    MAX_COMPLETED_COMMAND_OUTPUT_BYTES, MAX_OSC_133_COMMAND_BYTES, MAX_OSC_133_CWD_BYTES,
    MAX_OSC_133_ID_BYTES, MAX_PENDING_ESCAPE, MAX_TITLE_STACK_DEPTH, MAX_WINDOW_TITLE_CHARS,
};

#[test]
fn dense_scroll_history_evicts_old_rows_at_the_shared_byte_limit() {
    use jterm_engine::retained_history::{RetainedRow, RETAINED_HISTORY_BYTES};

    let mut terminal = TerminalState::new(8, 4);
    let cells: Vec<_> = (0..512)
        .map(|column| TerminalCell {
            character: 'λ',
            background: Color::Rgb(column as u8, (column / 256) as u8, 88),
            ..TerminalCell::default()
        })
        .collect();
    let dense = ScrollbackLine::compress(&cells, false);
    let charge = dense.clone().retained_bytes();
    let keep = RETAINED_HISTORY_BYTES / charge;
    terminal.set_max_scrollback(keep + 8);
    terminal.push_scrollback_compressed(dense.clone());
    let oldest = terminal.scrollback.front().unwrap().raw_row_id();
    for _ in 0..=keep {
        terminal.push_scrollback_compressed(dense.clone());
    }

    assert_eq!(terminal.total_lines_scrolled, (keep + 2) as u64);
    assert_eq!(terminal.scrollback.len(), keep);
    assert_eq!(terminal.scrollback.retained_bytes(), keep * charge);
    assert_ne!(terminal.scrollback.front().unwrap().raw_row_id(), oldest);
    assert_eq!(terminal.scrollback.back().unwrap().decompress(), cells);
}

#[test]
fn process_history_pressure_expires_ember_selection_and_raw_projection_anchor() {
    use jterm_engine::retained_history::{HistoryBudget, RetainedHistory, RetainedRow};
    use std::sync::Arc;

    let mut terminal = TerminalState::new(8, 4);
    let make_row = |character| {
        ScrollbackLine::compress(
            &[TerminalCell {
                character,
                ..Default::default()
            }; 8],
            false,
        )
    };
    let initial = make_row('a');
    let charge = initial.retained_bytes();
    let budget = Arc::new(HistoryBudget::new(charge * 2));
    terminal.scrollback = RetainedHistory::with_process_budget(charge * 4, Arc::clone(&budget));
    let mut peer = terminal.scrollback.empty_sibling();
    assert!(peer.push_back(make_row('p')));
    terminal.push_scrollback_compressed(initial);
    let old = terminal.raw_row_id_at_absolute(0).unwrap();
    terminal.scroll_offset = 1;
    terminal.start_selection((0, 0));
    terminal.update_selection((0, 2));
    assert!(terminal.selection.is_some());

    terminal.push_scrollback_compressed(make_row('b'));
    assert!(terminal.selection.is_none());
    assert_ne!(terminal.raw_row_id_at_absolute(0), Some(old));
    assert_eq!(
        terminal
            .identity_projection_plan(8)
            .raw_cell_document_row(RawCellAnchor {
                row_id: old,
                column: 0
            }),
        None
    );
    assert_eq!(terminal.scrollback[0].decompress()[0].character, 'b');
    assert_eq!(peer[0].decompress()[0].character, 'p');
    assert_eq!(budget.usage().retained_bytes, charge * 2);
}

fn emit_completed_block(terminal: &mut TerminalState, index: usize) -> u64 {
    terminal.process_input(
        format!(
            "\x1b]133;A\x07$ \x1b]133;B\x07cmd-{index}\r\n\x1b]133;C\x07out-{index}\r\n\x1b]133;D;0\x07"
        )
        .as_bytes(),
    );
    terminal.command_records().back().unwrap().sequence
}

#[test]
fn collapsed_projection_changes_document_without_mutating_raw_terminal() {
    let mut terminal = TerminalState::new(8, 4);
    terminal
        .process_input(b"\x1b]133;A\x07\x1b]133;C;id=fold\x07OUT\r\nMORE\x1b]133;D;0;id=fold\x07");
    let record = terminal.command_records().back().unwrap();
    let zone_id = record.sequence;
    let range = terminal.finished_output_range(zone_id).unwrap();
    let raw_grid: Vec<_> = terminal
        .vt
        .screen
        .grid
        .iter()
        .map(|row| row.to_vec())
        .collect();
    let raw_grid_ids = terminal.vt.screen.grid.row_ids().to_vec();
    let raw_scrollback_ids: Vec<_> = terminal
        .scrollback
        .iter()
        .map(ScrollbackLine::raw_row_id)
        .collect();
    let raw_scrollback: Vec<_> = terminal
        .scrollback
        .iter()
        .map(ScrollbackLine::decompress)
        .collect();
    let raw_version = terminal.grid_version;
    let mut policy = ProjectionPolicy::new();
    assert!(policy.collapse(zone_id));
    let mut view_state = ProjectionViewState::new();

    let viewport = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut view_state,
    );

    assert!(viewport.is_transformed());
    assert!(viewport.effective_collapsed().contains(&zone_id));
    assert_eq!(
        viewport
            .row_kinds()
            .iter()
            .filter(|kind| matches!(kind, ProjectedRowKind::CollapsedSummary { .. }))
            .count(),
        1
    );
    assert_eq!(
        viewport.display_point_for(RawCellAnchor {
            row_id: range.start.row,
            column: range.start.col,
        }),
        None
    );
    let current_grid: Vec<_> = terminal
        .vt
        .screen
        .grid
        .iter()
        .map(|row| row.to_vec())
        .collect();
    assert_cell_grids_equal(&current_grid, &raw_grid, "collapse raw grid");
    assert_eq!(terminal.vt.screen.grid.row_ids(), raw_grid_ids);
    let current_scrollback: Vec<_> = terminal
        .scrollback
        .iter()
        .map(ScrollbackLine::decompress)
        .collect();
    assert_cell_grids_equal(
        &current_scrollback,
        &raw_scrollback,
        "collapse raw scrollback",
    );
    assert_eq!(
        terminal
            .scrollback
            .iter()
            .map(ScrollbackLine::raw_row_id)
            .collect::<Vec<_>>(),
        raw_scrollback_ids
    );
    assert_eq!(terminal.grid_version, raw_version);

    assert!(policy.expand(zone_id));
    let identity = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut view_state,
    );
    let legacy = terminal.get_visible_cells();
    assert!(!identity.is_transformed());
    assert!(std::sync::Arc::ptr_eq(&identity.cells_arc(), &legacy));
}

#[test]
fn same_row_output_suffix_keeps_columns_around_a_hard_summary() {
    let mut terminal = TerminalState::new(12, 4);
    terminal
        .process_input(b"\x1b]133;A\x07P>\x1b]133;C;id=same\x07OUT\x1b]133;D;0;id=same\x07TAIL");
    let zone_id = terminal.command_records().back().unwrap().sequence;
    let range = terminal.finished_output_range(zone_id).unwrap();
    assert_eq!((range.start.col, range.end.col), (2, 5));
    let mut policy = ProjectionPolicy::new();
    policy.collapse(zone_id);
    let mut state = ProjectionViewState::new();
    let bottom = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    state.set_offset(bottom.max_scroll_offset(), &bottom);
    let viewport = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    let summary = viewport
        .row_kinds()
        .iter()
        .position(|kind| matches!(kind, ProjectedRowKind::CollapsedSummary { .. }))
        .unwrap();
    assert!(summary > 0 && summary + 1 < viewport.rows());
    assert_eq!(viewport.cells()[summary - 1][0].character, 'P');
    assert_eq!(viewport.cells()[summary - 1][1].character, '>');
    assert_eq!(viewport.cells()[summary + 1][5].character, 'T');
    assert!(!viewport.row_wrapped()[summary]);
    assert_eq!(viewport.raw_anchor_at(DisplayPoint::new(summary, 0)), None);

    // The same physical row contains a visible prompt, hidden output and
    // visible suffix. Both browse and exact-match navigation must reveal OUT.
    let start = terminal.command_output_line_anchor("same", 1).unwrap();
    let hit = terminal
        .command_output_match_anchor("same", 1, 1, 3)
        .unwrap();
    assert_eq!((start.column, hit.column), (2, 3));
    for anchor in [start, hit] {
        assert_eq!(
            terminal.reveal_buffer_anchor_in_projection(&policy, &mut state, anchor),
            ProjectedBufferAnchorLocation::Hidden { zone_id }
        );
    }
}

#[test]
fn transformed_selection_copies_only_visible_fragments_across_one_hard_barrier() {
    let mut terminal = TerminalState::new(12, 4);
    terminal
        .process_input(b"\x1b]133;A\x07P>\x1b]133;C;id=same\x07OUT\x1b]133;D;0;id=same\x07TAIL");
    let zone_id = terminal.command_records().back().unwrap().sequence;
    let mut policy = ProjectionPolicy::new();
    assert!(policy.collapse(zone_id));
    let mut state = ProjectionViewState::new();
    let bottom = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    state.set_offset(bottom.max_scroll_offset(), &bottom);
    let viewport = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    let summary = viewport
        .row_kinds()
        .iter()
        .position(|kind| matches!(kind, ProjectedRowKind::CollapsedSummary { .. }))
        .unwrap();

    terminal.start_selection_projected(&viewport, (summary - 1, 0));
    terminal.update_selection_projected(&viewport, (summary + 1, 8));

    assert_eq!(terminal.copy_selection().as_deref(), Some("P>\nTAIL"));
    assert_eq!(
        terminal.row_selection_cols_projected(&viewport, summary - 1),
        Some((0, 1))
    );
    assert_eq!(
        terminal.row_selection_cols_projected(&viewport, summary),
        None
    );
    assert_eq!(
        terminal.row_selection_cols_projected(&viewport, summary + 1),
        Some((5, 8))
    );
    assert!(!terminal.copy_selection().unwrap().contains("OUT"));

    // Column two is structural space left by the same-row prefix splice.
    terminal.start_selection_projected(&viewport, (summary - 1, 2));
    assert!(!terminal.has_text_selection());
    terminal.start_selection_projected(&viewport, (summary, 0));
    assert!(!terminal.has_text_selection());
}

#[test]
fn transformed_empty_raw_row_selects_but_padding_and_summary_do_not() {
    let mut terminal = TerminalState::new(12, 8);
    terminal.process_input(
        b"\x1b]133;A\x07$ \x1b]133;B\x07one\r\n\x1b]133;C\x07\r\nout\r\n\x1b]133;D;0\x07",
    );
    terminal.process_input(
        b"\x1b]133;A\x07$ \x1b]133;B\x07two\r\n\x1b]133;C\x07hide\r\nmore\r\n\x1b]133;D;0\x07",
    );
    let first_id = terminal.command_records()[0].sequence;
    let blank_id = terminal
        .finished_output_range(first_id)
        .expect("blank output range")
        .start
        .row;
    let hidden_id = terminal.command_records()[1].sequence;
    let mut policy = ProjectionPolicy::new();
    assert!(policy.collapse(hidden_id));
    let mut state = ProjectionViewState::new();
    let viewport = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    let blank_row = viewport
        .raw_row_view_bounds(blank_id)
        .expect("empty raw row stays addressable")
        .0;
    terminal.start_selection_projected(&viewport, (blank_row, 0));
    terminal.update_selection_projected(&viewport, (blank_row, 5));
    assert_eq!(terminal.copy_selection().as_deref(), Some("      "));

    let summary = viewport
        .row_kinds()
        .iter()
        .position(|kind| matches!(kind, ProjectedRowKind::CollapsedSummary { .. }))
        .unwrap();
    terminal.start_selection_projected(&viewport, (summary, 0));
    assert!(!terminal.has_text_selection());
    if let Some(padding) = viewport
        .row_kinds()
        .iter()
        .position(|kind| matches!(kind, ProjectedRowKind::Padding))
    {
        terminal.start_selection_projected(&viewport, (padding, 0));
        assert!(!terminal.has_text_selection());
    }
}

#[test]
fn transformed_wide_selection_normalizes_continuation_and_highlights_whole_glyph() {
    let mut terminal = TerminalState::new(12, 6);
    terminal.process_input(
        "\x1b]133;A\x07$ \x1b]133;B\x07one\r\n\x1b]133;C\x07中\r\n\x1b]133;D;0\x07".as_bytes(),
    );
    terminal.process_input(
        b"\x1b]133;A\x07$ \x1b]133;B\x07two\r\n\x1b]133;C\x07hide\r\n\x1b]133;D;0\x07",
    );
    let hidden_id = terminal.command_records()[1].sequence;
    let mut policy = ProjectionPolicy::new();
    assert!(policy.collapse(hidden_id));
    let mut state = ProjectionViewState::new();
    let viewport = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    let (row, body) = viewport
        .cells()
        .iter()
        .enumerate()
        .find_map(|(row, cells)| {
            cells
                .iter()
                .position(|cell| cell.character == '中')
                .map(|col| (row, col))
        })
        .unwrap();
    assert!(viewport.cells()[row][body + 1].flags.wide_continuation());

    terminal.start_selection_projected(&viewport, (row, body + 1));

    assert_eq!(terminal.copy_selection().as_deref(), Some("中"));
    assert_eq!(
        terminal.row_selection_cols_projected(&viewport, row),
        Some((body, body + 1))
    );
}

#[test]
fn transformed_text_selection_reanchors_across_output_plan_updates() {
    let mut terminal = TerminalState::new(24, 8);
    for (command, output) in [("one", "LEFT"), ("two", "SECRET"), ("three", "RIGHT")] {
        terminal.process_input(
            format!(
                "\x1b]133;A\x07$ \x1b]133;B\x07{command}\r\n\x1b]133;C\x07{output}\r\n\x1b]133;D;0\x07"
            )
            .as_bytes(),
        );
    }
    let hidden_id = terminal.command_records()[1].sequence;
    for index in 0..12 {
        terminal.process_input(format!("F{index} filler\r\n").as_bytes());
    }
    terminal.process_input(b"MARKONE\r\nMARKTWO\r\n");

    let mut policy = ProjectionPolicy::new();
    assert!(policy.collapse(hidden_id));
    let mut state = ProjectionViewState::new();
    let viewport = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    let locate = |needle: char| {
        viewport
            .cells()
            .iter()
            .enumerate()
            .find_map(|(row, cells)| {
                cells
                    .iter()
                    .position(|cell| cell.character == needle)
                    .map(|column| (row, column))
            })
            .expect("visible selection endpoint")
    };
    terminal.start_selection_projected(&viewport, locate('M'));
    terminal.update_selection_projected(&viewport, locate('W'));
    let before = terminal.copy_selection().expect("selection copies");
    assert!(before.contains("MARKONE"));
    assert!(!before.contains("SECRET"));
    drop(viewport);

    // An ordinary scrolling line advances/rebuilds the transformed plan. The
    // selection must follow its retained raw endpoints instead of vanishing.
    terminal.process_input(b"tick\r\n");
    let after_view = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    assert!(terminal.has_text_selection());
    let after = terminal
        .copy_selection()
        .expect("selection remains copyable");
    assert!(
        after
            .lines()
            .map(str::trim_end)
            .eq(before.lines().map(str::trim_end)),
        "selection retargeted: {before:?} -> {after:?}"
    );
    assert!(!after.contains("SECRET"));
    assert!(after_view.is_transformed());
}

#[test]
fn transformed_block_selection_expands_a_middle_row_wide_continuation() {
    let mut terminal = TerminalState::new(12, 10);
    terminal.process_input(
        "\x1b]133;A\x07$ \x1b]133;B\x07one\r\n\x1b]133;C\x07ab\r\n中x\r\ncd\x1b]133;D;0\x07"
            .as_bytes(),
    );
    terminal.process_input(
        b"\r\n\x1b]133;A\x07$ \x1b]133;B\x07two\r\n\x1b]133;C\x07hide\x1b]133;D;0\x07",
    );
    let hidden_id = terminal.command_records()[1].sequence;
    let mut policy = ProjectionPolicy::new();
    assert!(policy.collapse(hidden_id));
    let mut state = ProjectionViewState::new();
    let viewport = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    let (middle_row, body) = viewport
        .cells()
        .iter()
        .enumerate()
        .find_map(|(row, cells)| {
            cells
                .iter()
                .position(|cell| cell.character == '中')
                .map(|column| (row, column))
        })
        .unwrap();
    let continuation = body + 1;
    assert!(middle_row > 0 && middle_row + 1 < viewport.rows());
    assert_eq!(
        viewport.cells()[middle_row - 1][continuation].character,
        'b'
    );
    assert!(viewport.cells()[middle_row][continuation]
        .flags
        .wide_continuation());
    assert_eq!(
        viewport.cells()[middle_row + 1][continuation].character,
        'd'
    );

    terminal.start_block_selection_projected(&viewport, (middle_row - 1, continuation));
    terminal.update_selection_projected(&viewport, (middle_row + 1, continuation));

    assert_eq!(terminal.copy_selection().as_deref(), Some("b\n中\nd"));
    assert_eq!(
        terminal.row_selection_cols_projected(&viewport, middle_row),
        Some((body, continuation))
    );
}

#[test]
fn transformed_selection_is_plan_stable_and_fails_closed_after_rebuild() {
    let mut terminal = TerminalState::new(20, 8);
    let ids: Vec<_> = (0..3)
        .map(|index| emit_completed_block(&mut terminal, index))
        .collect();
    let mut first_policy = ProjectionPolicy::new();
    assert!(first_policy.collapse(ids[0]));
    let mut first_state = ProjectionViewState::new();
    let first = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &first_policy,
        &mut first_state,
    );
    let visible = first
        .cells()
        .iter()
        .enumerate()
        .find_map(|(row, cells)| {
            cells
                .iter()
                .position(|cell| cell.character == 'o')
                .map(|col| (row, col))
        })
        .unwrap();
    terminal.start_selection_projected(&first, visible);
    let selection_revision = terminal.selection_revision();
    let same = terminal.projected_viewport_with_state(
        HistoryProjection::identity_at_revision(99),
        true,
        &first_policy,
        &mut first_state,
    );
    assert_eq!(same.plan_revision(), first.plan_revision());
    assert_eq!(terminal.selection_revision(), selection_revision);
    assert!(terminal.copy_selection().is_some());

    // A different exact policy can carry the same public policy revision.
    let mut second_policy = ProjectionPolicy::new();
    assert!(second_policy.collapse(ids[1]));
    assert_eq!(second_policy.revision(), first_policy.revision());
    let mut second_state = ProjectionViewState::new();
    let second = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &second_policy,
        &mut second_state,
    );
    assert_ne!(second.plan_revision(), first.plan_revision());
    assert!(!terminal.has_text_selection());
    assert_eq!(terminal.copy_selection(), None);

    terminal.start_selection_projected(
        &second,
        second
            .cells()
            .iter()
            .enumerate()
            .find_map(|(row, cells)| {
                cells
                    .iter()
                    .position(|cell| cell.character == '$')
                    .map(|col| (row, col))
            })
            .unwrap(),
    );
    terminal.on_resize(20, 7);
    assert_eq!(terminal.copy_selection(), None);
    assert_eq!(
        terminal.row_selection_cols_projected(&second, visible.0),
        None
    );
}

#[test]
fn transformed_and_bypass_selection_spaces_are_mutually_exclusive() {
    let mut terminal = TerminalState::new(16, 6);
    let hidden_id = emit_completed_block(&mut terminal, 0);
    emit_completed_block(&mut terminal, 1);
    let mut policy = ProjectionPolicy::new();
    assert!(policy.collapse(hidden_id));
    let mut state = ProjectionViewState::new();
    let transformed = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    let real = transformed
        .row_kinds()
        .iter()
        .position(|kind| matches!(kind, ProjectedRowKind::Raw))
        .unwrap();
    terminal.start_selection_projected(&transformed, (real, 0));
    assert!(terminal.has_text_selection());

    let bypass = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        false,
        &policy,
        &mut state,
    );
    assert!(!bypass.is_transformed());
    assert!(!terminal.has_text_selection());
    terminal.start_selection_projected(&bypass, (0, 0));
    assert!(terminal.selection.is_some());

    let _transformed_again = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    assert!(terminal.selection.is_none());
    assert!(!terminal.has_text_selection());
}

#[test]
fn projected_buffer_anchor_reveal_classifies_visible_hidden_and_identity_exactly() {
    let mut terminal = TerminalState::new(16, 4);
    let mut ids = Vec::new();
    let mut anchors = Vec::new();
    for index in 0..8 {
        ids.push(emit_completed_block(&mut terminal, index));
        anchors.push(
            terminal
                .command_records()
                .back()
                .and_then(|record| record.output_start)
                .unwrap(),
        );
    }
    let mut policy = ProjectionPolicy::new();
    assert!(policy.collapse(ids[5]));
    let mut state = ProjectionViewState::new();
    let initial = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    state.set_offset(1, &initial);
    let before_hidden = state.offset_from_bottom();

    assert_eq!(
        terminal.reveal_buffer_anchor_in_projection(&policy, &mut state, anchors[5]),
        ProjectedBufferAnchorLocation::Hidden { zone_id: ids[5] }
    );
    assert_eq!(state.offset_from_bottom(), before_hidden);

    assert!(terminal.reveal_collapsed_summary(&policy, &mut state, ids[5]));
    let summary_view = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    assert!(summary_view.row_kinds().iter().any(|kind| {
        matches!(kind, ProjectedRowKind::CollapsedSummary { key, .. } if key.zone_id == ids[5])
    }));

    let raw_scroll_offset = terminal.scroll_offset;
    let ProjectedBufferAnchorLocation::Visible { document_row } =
        terminal.reveal_buffer_anchor_in_projection(&policy, &mut state, anchors[1])
    else {
        panic!("visible raw output should survive the transform");
    };
    assert_eq!(terminal.scroll_offset, raw_scroll_offset);
    let revealed = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    assert_eq!(
        revealed.document_start(),
        document_row.min(revealed.max_scroll_offset())
    );
    assert!(terminal
        .buffer_anchor_to_projected(&revealed, anchors[1])
        .is_some());

    let mut identity_state = ProjectionViewState::new();
    let identity_policy = ProjectionPolicy::new();
    assert_eq!(
        terminal.reveal_buffer_anchor_in_projection(
            &identity_policy,
            &mut identity_state,
            anchors[1]
        ),
        ProjectedBufferAnchorLocation::Identity
    );
}

#[test]
fn projected_buffer_anchor_reveal_fails_closed_for_a_stale_policy() {
    let mut terminal = TerminalState::new(16, 6);
    let hidden_id = emit_completed_block(&mut terminal, 0);
    let anchor = terminal
        .command_records()
        .back()
        .unwrap()
        .output_start
        .unwrap();
    let mut policy = ProjectionPolicy::new();
    assert!(policy.collapse(hidden_id));
    let mut state = ProjectionViewState::new();
    let viewport = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    state.set_offset(1, &viewport);
    let before = state.offset_from_bottom();

    terminal.on_resize(16, 5);

    assert_eq!(
        terminal.reveal_buffer_anchor_in_projection(&policy, &mut state, anchor),
        ProjectedBufferAnchorLocation::Unmapped
    );
    assert_eq!(state.offset_from_bottom(), before);
}

#[test]
fn stale_collapse_policy_returns_the_exact_identity_fast_path() {
    let mut terminal = TerminalState::new(8, 3);
    terminal.process_input(b"visible");
    let identity = terminal.projected_viewport(HistoryProjection::identity(), true);
    let mut policy = ProjectionPolicy::new();
    policy.collapse(u64::MAX - 1);
    let mut state = ProjectionViewState::new();
    PROJECTION_PLAN_HISTORY_LAYOUT_VISITS.with(|count| count.set(0));
    PROJECTION_PLAN_BUILD_COUNT.with(|count| count.set(0));
    let stale = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    assert!(!stale.is_transformed());
    assert_eq!(stale.key(), identity.key());
    assert!(std::sync::Arc::ptr_eq(
        &stale.cells_arc(),
        &identity.cells_arc()
    ));
    assert_eq!(PROJECTION_PLAN_BUILD_COUNT.with(std::cell::Cell::get), 0);
    assert_eq!(
        PROJECTION_PLAN_HISTORY_LAYOUT_VISITS.with(std::cell::Cell::get),
        0,
        "stale policies resolve before the full history plan"
    );
}

#[test]
fn live_collapse_after_csi_3j_uses_the_monotonic_grid_source_base() {
    let mut terminal = TerminalState::new(12, 6);
    for index in 0..12 {
        terminal.process_input(format!("old-{index}\r\n").as_bytes());
    }
    assert!(terminal.total_lines_scrolled > 0);
    terminal.process_input(b"\x1b[3J\x1b[1;1H");
    assert!(terminal.scrollback.is_empty());

    let zone_id = emit_completed_block(&mut terminal, 0);
    assert!(terminal.scrollback.is_empty());
    let mut policy = ProjectionPolicy::new();
    assert!(policy.collapse(zone_id));
    let viewport = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut ProjectionViewState::new(),
    );

    assert!(viewport.is_transformed());
    assert!(viewport.effective_collapsed().contains(&zone_id));
}

#[test]
fn streamed_ineffective_collapse_stays_on_the_identity_fast_path() {
    let mut terminal = TerminalState::new(8, 3);
    terminal.process_input(
        b"xx\x1b[5G\x1b]133;A\x07\x1b]133;C;id=trimmed\x07  \x1b]133;D;0;id=trimmed\x07",
    );
    let zone_id = terminal.command_record("trimmed").unwrap().sequence;
    terminal.process_input(b"\r\none\r\ntwo\r\nthree\r\n");
    assert!(terminal.finished_output_range(zone_id).is_some());

    let mut policy = ProjectionPolicy::new();
    assert!(policy.collapse(zone_id));
    let mut state = ProjectionViewState::new();
    PROJECTION_PLAN_BUILD_COUNT.with(|count| count.set(0));
    let before = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    assert!(!before.is_transformed());
    assert_eq!(PROJECTION_PLAN_BUILD_COUNT.with(std::cell::Cell::get), 1);

    terminal.process_input(b"four\r\n");
    let after = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    assert!(!after.is_transformed());
    assert_eq!(
        PROJECTION_PLAN_BUILD_COUNT.with(std::cell::Cell::get),
        1,
        "an incrementally advanced ineffective plan must remain identity"
    );
}

#[test]
fn transformed_plan_and_viewport_caches_have_independent_exact_keys() {
    let mut terminal = TerminalState::new(12, 4);
    let zone_ids: Vec<_> = (0..6)
        .map(|index| emit_completed_block(&mut terminal, index))
        .collect();
    let mut first_policy = ProjectionPolicy::new();
    assert!(first_policy.collapse(zone_ids[1]));
    let mut first_state = ProjectionViewState::new();
    PROJECTION_PLAN_BUILD_COUNT.with(|count| count.set(0));

    let first = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &first_policy,
        &mut first_state,
    );
    let cached = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &first_policy,
        &mut first_state,
    );
    assert!(std::sync::Arc::ptr_eq(
        &first.cells_arc(),
        &cached.cells_arc()
    ));

    first_state.scroll(1, &cached);
    let scrolled = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &first_policy,
        &mut first_state,
    );
    assert_eq!(PROJECTION_PLAN_BUILD_COUNT.with(std::cell::Cell::get), 1);
    assert!(!std::sync::Arc::ptr_eq(
        &cached.cells_arc(),
        &scrolled.cells_arc()
    ));

    terminal.process_batch(b"!");
    let repainted = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &first_policy,
        &mut first_state,
    );
    assert_eq!(
        PROJECTION_PLAN_BUILD_COUNT.with(std::cell::Cell::get),
        1,
        "ordinary cell paint invalidates only the viewport slice"
    );
    assert!(!std::sync::Arc::ptr_eq(
        &scrolled.cells_arc(),
        &repainted.cells_arc()
    ));

    // Both policies are at revision two. Exact id vectors, rather than a
    // digest or revision alone, must keep their plans distinct.
    let mut second_policy = ProjectionPolicy::new();
    assert!(second_policy.collapse(zone_ids[3]));
    assert_eq!(second_policy.revision(), first_policy.revision());
    let mut second_state = ProjectionViewState::new();
    let second = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &second_policy,
        &mut second_state,
    );
    assert_eq!(PROJECTION_PLAN_BUILD_COUNT.with(std::cell::Cell::get), 2);
    assert_eq!(
        second.effective_collapsed(),
        &std::collections::BTreeSet::from([zone_ids[3]])
    );

    let last = terminal.vt.screen.grid.rows() - 1;
    terminal.vt.screen.grid.row_wrapped[last] = !terminal.vt.screen.grid.row_wrapped[last];
    let _rewrapped = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &second_policy,
        &mut second_state,
    );
    assert_eq!(
        PROJECTION_PLAN_BUILD_COUNT.with(std::cell::Cell::get),
        3,
        "the exact live wrap vector is part of plan topology"
    );
}

#[test]
fn collapsed_plan_advances_streaming_history_without_rescanning_it() {
    let mut terminal = TerminalState::new(16, 4);
    terminal.set_max_scrollback(20_000);
    let zone_id = emit_completed_block(&mut terminal, 0);
    for index in 0..10_000 {
        terminal.process_input(format!("history-{index}\r\n").as_bytes());
    }
    let mut policy = ProjectionPolicy::new();
    assert!(policy.collapse(zone_id));
    let mut state = ProjectionViewState::new();
    PROJECTION_PLAN_BUILD_COUNT.with(|count| count.set(0));
    PROJECTION_PLAN_HISTORY_LAYOUT_VISITS.with(|count| count.set(0));
    let before = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    assert!(before.is_transformed());
    assert_eq!(PROJECTION_PLAN_BUILD_COUNT.with(std::cell::Cell::get), 1);

    PROJECTION_PLAN_HISTORY_LAYOUT_VISITS.with(|count| count.set(0));
    terminal.process_input(b"next\r\n");
    let after = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    assert!(after.is_transformed());
    assert_eq!(PROJECTION_PLAN_BUILD_COUNT.with(std::cell::Cell::get), 1);
    assert!(
        PROJECTION_PLAN_HISTORY_LAYOUT_VISITS.with(std::cell::Cell::get) <= 1,
        "one streamed row must not revisit 10k retained layouts"
    );
    assert_eq!(after.cells().len(), before.cells().len());

    let incremental_cells = after.cells().to_vec();
    let mut incremental_origins = Vec::new();
    for row in 0..after.rows() {
        for column in 0..after.columns() {
            incremental_origins.push(after.raw_anchor_at(DisplayPoint::new(row, column)));
        }
    }
    assert!(policy.expand(zone_id));
    assert!(policy.collapse(zone_id));
    let rebuilt = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut ProjectionViewState::new(),
    );
    assert_cell_grids_equal(
        rebuilt.cells(),
        incremental_cells.as_slice(),
        "incremental append matches forced rebuild",
    );
    let mut rebuilt_origins = Vec::new();
    for row in 0..rebuilt.rows() {
        for column in 0..rebuilt.columns() {
            rebuilt_origins.push(rebuilt.raw_anchor_at(DisplayPoint::new(row, column)));
        }
    }
    assert_eq!(rebuilt_origins, incremental_origins);
}

#[test]
fn collapsed_plan_advances_more_than_one_viewport_per_input_batch() {
    let mut terminal = TerminalState::new(16, 4);
    terminal.set_max_scrollback(20_000);
    let zone_id = emit_completed_block(&mut terminal, 0);
    for index in 0..1_000 {
        terminal.process_input(format!("history-{index}\r\n").as_bytes());
    }
    let mut policy = ProjectionPolicy::new();
    assert!(policy.collapse(zone_id));
    let mut state = ProjectionViewState::new();
    PROJECTION_PLAN_BUILD_COUNT.with(|count| count.set(0));
    let _ = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );

    PROJECTION_PLAN_HISTORY_LAYOUT_VISITS.with(|count| count.set(0));
    terminal.process_batch(b"a\r\nb\r\nc\r\nd\r\ne\r\nf\r\ng\r\nh\r\n");
    let incremental = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    assert_eq!(PROJECTION_PLAN_BUILD_COUNT.with(std::cell::Cell::get), 1);
    assert!(PROJECTION_PLAN_HISTORY_LAYOUT_VISITS.with(std::cell::Cell::get) <= 8);

    let incremental_cells = incremental.cells().to_vec();
    let mut incremental_origins = Vec::new();
    for row in 0..incremental.rows() {
        for column in 0..incremental.columns() {
            incremental_origins.push(incremental.raw_anchor_at(DisplayPoint::new(row, column)));
        }
    }
    assert!(policy.expand(zone_id));
    assert!(policy.collapse(zone_id));
    let rebuilt = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut ProjectionViewState::new(),
    );
    assert_cell_grids_equal(
        rebuilt.cells(),
        incremental_cells.as_slice(),
        "multi-viewport incremental append matches forced rebuild",
    );
    let mut rebuilt_origins = Vec::new();
    for row in 0..rebuilt.rows() {
        for column in 0..rebuilt.columns() {
            rebuilt_origins.push(rebuilt.raw_anchor_at(DisplayPoint::new(row, column)));
        }
    }
    assert_eq!(rebuilt_origins, incremental_origins);
}

#[test]
fn collapsed_plan_rebuilds_when_batch_eviction_exceeds_old_history() {
    let mut terminal = TerminalState::new(12, 12);
    terminal.set_max_scrollback(3);
    terminal
        .process_input(b"\x1b[9;1H\x1b]133;A\x07\x1b]133;C;id=kept\x07OUT\x1b]133;D;0;id=kept\x07");
    let zone_id = terminal.command_record("kept").unwrap().sequence;
    assert_eq!(terminal.scrollback_len(), 0);

    let mut policy = ProjectionPolicy::new();
    assert!(policy.collapse(zone_id));
    let mut state = ProjectionViewState::new();
    PROJECTION_PLAN_BUILD_COUNT.with(|count| count.set(0));
    let before = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    assert!(before.is_transformed());
    drop(before);

    let total_before = terminal.total_lines_scrolled;
    terminal.process_batch(b"\r\n0\r\n1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7\r\n");
    let appended = terminal.total_lines_scrolled - total_before;
    assert!(appended as usize > terminal.max_scrollback());
    assert_eq!(terminal.scrollback_len(), terminal.max_scrollback());
    assert!(terminal.finished_output_range(zone_id).is_some());

    let after = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    assert!(after.is_transformed());
    assert_eq!(
        PROJECTION_PLAN_BUILD_COUNT.with(std::cell::Cell::get),
        2,
        "evicting newly transferred grid rows must fall back to a full plan"
    );
    let fallback_cells = after.cells().to_vec();
    let fallback_kinds = after.row_kinds().to_vec();
    let fallback_document_rows = after.document_rows();
    let mut fallback_origins = Vec::new();
    for row in 0..after.rows() {
        for column in 0..after.columns() {
            fallback_origins.push(after.raw_anchor_at(DisplayPoint::new(row, column)));
        }
    }

    terminal.projection_plan_cache = None;
    terminal.transformed_viewport_cache = None;
    let rebuilt = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut ProjectionViewState::new(),
    );
    assert_eq!(PROJECTION_PLAN_BUILD_COUNT.with(std::cell::Cell::get), 3);
    assert_cell_grids_equal(
        rebuilt.cells(),
        fallback_cells.as_slice(),
        "small-capacity fallback matches an independent full rebuild",
    );
    assert_eq!(rebuilt.row_kinds(), fallback_kinds.as_slice());
    assert_eq!(rebuilt.document_rows(), fallback_document_rows);
    let mut rebuilt_origins = Vec::new();
    for row in 0..rebuilt.rows() {
        for column in 0..rebuilt.columns() {
            rebuilt_origins.push(rebuilt.raw_anchor_at(DisplayPoint::new(row, column)));
        }
    }
    assert_eq!(rebuilt_origins, fallback_origins);
}

#[test]
fn collapsed_plan_advances_across_capped_front_trim_with_exact_origins() {
    let mut terminal = TerminalState::new(12, 3);
    terminal.set_max_scrollback(64);
    for index in 0..40 {
        terminal.process_input(format!("prefix-{index}\r\n").as_bytes());
    }
    let zone_id = emit_completed_block(&mut terminal, 0);
    for index in 0..30 {
        terminal.process_input(format!("suffix-{index}\r\n").as_bytes());
    }
    let mut policy = ProjectionPolicy::new();
    assert!(policy.collapse(zone_id));
    let mut state = ProjectionViewState::new();
    PROJECTION_PLAN_BUILD_COUNT.with(|count| count.set(0));
    let _before = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    let retained_before: Vec<_> = terminal
        .scrollback
        .iter()
        .map(ScrollbackLine::raw_row_id)
        .collect();

    terminal.process_input(b"trimmed-tail\r\n");
    let after = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    assert_eq!(PROJECTION_PLAN_BUILD_COUNT.with(std::cell::Cell::get), 1);
    assert_ne!(
        terminal.scrollback.front().map(ScrollbackLine::raw_row_id),
        retained_before.first().copied()
    );
    for row in 0..after.rows() {
        if let Some(raw) = after.raw_anchor_at(DisplayPoint::new(row, 0)) {
            assert!(
                terminal
                    .scrollback
                    .iter()
                    .any(|line| line.raw_row_id() == raw.row_id)
                    || terminal.vt.screen.grid.row_ids().contains(&raw.row_id)
            );
        }
    }
    let incremental_cells = after.cells().to_vec();
    let mut incremental_origins = Vec::new();
    for row in 0..after.rows() {
        for column in 0..after.columns() {
            incremental_origins.push(after.raw_anchor_at(DisplayPoint::new(row, column)));
        }
    }
    assert!(policy.expand(zone_id));
    assert!(policy.collapse(zone_id));
    let rebuilt = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut ProjectionViewState::new(),
    );
    assert_cell_grids_equal(
        rebuilt.cells(),
        incremental_cells.as_slice(),
        "capped incremental append matches forced rebuild",
    );
    let mut rebuilt_origins = Vec::new();
    for row in 0..rebuilt.rows() {
        for column in 0..rebuilt.columns() {
            rebuilt_origins.push(rebuilt.raw_anchor_at(DisplayPoint::new(row, column)));
        }
    }
    assert_eq!(rebuilt_origins, incremental_origins);
}

#[test]
fn transformed_materializer_decodes_each_visible_history_source_once() {
    let mut terminal = TerminalState::new(12, 3);
    terminal
        .process_input(b"\x1b]133;A\x07P>\x1b]133;C;id=same\x07OUT\x1b]133;D;0;id=same\x07TAIL");
    let zone_id = terminal.command_records().back().unwrap().sequence;
    terminal.process_input(b"\r\n\r\n\r\n");
    assert_eq!(terminal.scrollback.len(), 1);

    let mut policy = ProjectionPolicy::new();
    assert!(policy.collapse(zone_id));
    let mut state = ProjectionViewState::new();
    let bottom = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    state.set_offset(bottom.max_scroll_offset(), &bottom);
    PROJECTION_VIEW_HISTORY_DECOMPRESSES.with(|count| count.set(0));
    let top = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );

    assert!(matches!(
        top.row_kinds()[1],
        ProjectedRowKind::CollapsedSummary { .. }
    ));
    assert_eq!(top.cells()[0][0].character, 'P');
    assert_eq!(top.cells()[2][5].character, 'T');
    assert_eq!(
        PROJECTION_VIEW_HISTORY_DECOMPRESSES.with(std::cell::Cell::get),
        1,
        "prefix and suffix slices share one decoded history source"
    );
}

#[test]
fn projection_view_state_preserves_bottom_and_summary_anchor_across_rebuilds() {
    let mut terminal = TerminalState::new(12, 4);
    let zone_ids: Vec<_> = (0..8)
        .map(|index| emit_completed_block(&mut terminal, index))
        .collect();
    let target = zone_ids[3];
    let range = terminal.finished_output_range(target).unwrap();
    let mut policy = ProjectionPolicy::new();
    assert!(policy.collapse(target));
    let mut state = ProjectionViewState::new();

    let bottom = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    assert_eq!(bottom.scroll_offset(), 0);
    emit_completed_block(&mut terminal, 99);
    let appended = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    assert_eq!(
        appended.scroll_offset(),
        0,
        "bottom follows appended output"
    );

    let mut summary_top = None;
    let mut viewport = appended;
    for offset in 0..=viewport.max_scroll_offset() {
        state.set_offset(offset, &viewport);
        viewport = terminal.projected_viewport_with_state(
            HistoryProjection::identity(),
            true,
            &policy,
            &mut state,
        );
        if matches!(
            viewport.row_kinds()[viewport.top_padding()],
            ProjectedRowKind::CollapsedSummary { key, .. } if key.zone_id == target
        ) {
            summary_top = Some(viewport.clone());
            break;
        }
    }
    let summary_top = summary_top.expect("summary can be placed at the viewport top");
    let parked_offset = state.offset_from_bottom();
    let bypass = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        false,
        &policy,
        &mut state,
    );
    assert!(bypass.key().is_bypass());
    assert_eq!(state.offset_from_bottom(), parked_offset);
    let resumed = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    assert!(matches!(
        resumed.row_kinds()[resumed.top_padding()],
        ProjectedRowKind::CollapsedSummary { key, .. } if key.zone_id == target
    ));
    assert_eq!(resumed.document_start(), summary_top.document_start());

    assert!(policy.expand(target));
    let expanded = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
    );
    assert!(!expanded.is_transformed());
    assert_eq!(
        expanded
            .display_point_for(RawCellAnchor {
                row_id: range.start.row,
                column: range.start.col,
            })
            .map(|point| point.row),
        Some(0),
        "expanding a top summary restores its first raw output row"
    );
}

#[test]
fn identity_full_document_plan_matches_legacy_bytes_for_non_wide_reflow() {
    let mut terminal = TerminalState::new(8, 3);
    let mut linked_blank = vec![TerminalCell::default(); 8];
    linked_blank[0].character = 'a';
    linked_blank[1].character = 'b';
    let hyperlink = HyperlinkId::from_raw(1);
    linked_blank[4].hyperlink_id = hyperlink;
    terminal.push_scrollback_compressed(ScrollbackLine::compress(&linked_blank, true));
    let mut tail = vec![TerminalCell::default(); 8];
    tail[0].character = 'c';
    tail[1].background = Color::Blue;
    terminal.push_scrollback_compressed(ScrollbackLine::compress(&tail, false));
    terminal.process_input(b"GRID");

    let plan = terminal.identity_projection_plan(8);
    let (materialized, wrapped) = terminal.materialize_identity_projection_plan(&plan);

    // The oracle covers the complete document, while legacy visible cells are
    // its viewport suffix. Grid rows remain a hard, full-width tail.
    assert_eq!(materialized.len(), plan.rows.len());
    assert_eq!(wrapped.len(), materialized.len());
    assert_eq!(materialized.last().unwrap()[0].character, ' ');
    assert!(materialized
        .iter()
        .flatten()
        .any(|cell| cell.hyperlink_id == hyperlink));
    assert!(materialized
        .iter()
        .flatten()
        .any(|cell| cell.background == Color::Blue));
}

#[test]
fn identity_full_document_plan_is_linear_and_does_not_decode_deep_history() {
    let mut terminal = TerminalState::new(80, 2);
    terminal.set_max_scrollback(10_001);
    let mut cells = vec![TerminalCell::default(); 80];
    cells[0].character = 'x';
    cells[0].foreground = Color::Red;
    for _ in 0..10_000 {
        terminal.push_scrollback_compressed(ScrollbackLine::compress(&cells, false));
    }
    PROJECTION_PLAN_HISTORY_LAYOUT_VISITS.with(|count| count.set(0));
    PROJECTION_PLAN_ORACLE_HISTORY_DECOMPRESSES.with(|count| count.set(0));

    let plan = terminal.identity_projection_plan(80);

    assert_eq!(
        PROJECTION_PLAN_HISTORY_LAYOUT_VISITS.with(std::cell::Cell::get),
        10_000
    );
    assert_eq!(
        PROJECTION_PLAN_ORACLE_HISTORY_DECOMPRESSES.with(std::cell::Cell::get),
        0,
        "planning must not invoke even the test oracle decompressor"
    );
    assert!(plan.metadata_units() <= 30_010);
}

#[test]
fn identity_full_document_plan_matches_eager_history_and_grid_across_widths() {
    for cols in [3, 4, 5, 8] {
        let mut terminal = TerminalState::new(cols, 2);

        let mut first = vec![TerminalCell::default(); 8];
        first[0].character = 'A';
        first[1].character = '界';
        first[1].flags.set_wide(true);
        first[2].flags.set_wide_continuation(true);
        first[5].hyperlink_id = HyperlinkId::from_raw(1);

        let mut second = vec![TerminalCell::default(); 8];
        second[0].character = 'B';
        second[1].character = 'C';
        second[4].background = Color::Blue;
        // Compression retains this styled cell, but projection's cached P0
        // active length must still trim it after the painted background.
        second[7].foreground = Color::Red;

        let mut untracked = vec![TerminalCell::default(); 8];
        untracked[0].character = 'U';
        let history = vec![
            ScrollbackLine::compress(&first, true),
            ScrollbackLine::compress(&second, false),
            ScrollbackLine::compress(&[TerminalCell::default(); 8], false),
            // A trailing wrapped history row must end at the history/grid
            // boundary rather than consuming the first live-grid row.
            ScrollbackLine::compress(&untracked, true),
        ];
        for line in history.iter().cloned() {
            terminal.push_scrollback_compressed(line);
        }
        let mut archived = terminal.scrollback[3].clone();
        archived.set_raw_row_id(RawRowId::UNTRACKED);
        terminal.scrollback.replace(3, archived).unwrap();
        terminal.vt.screen.grid.get_mut(0, 0).character = 'G';
        terminal.vt.screen.grid.get_mut(1, 0).character = 'H';
        terminal.vt.screen.grid.row_wrapped[0] = true;
        terminal.vt.screen.grid.row_ids_mut()[1] = RawRowId::UNTRACKED;

        let plan = terminal.identity_projection_plan(cols);
        let (actual, actual_wrapped) = terminal.materialize_identity_projection_plan(&plan);

        let eager_history = TerminalState::reflow_lines(&history, cols, &TerminalCell::default());
        let mut expected: Vec<_> = eager_history
            .iter()
            .map(ScrollbackLine::decompress)
            .collect();
        let mut expected_wrapped: Vec<_> =
            eager_history.iter().map(|line| line.is_wrapped).collect();
        let grid_start = expected.len();
        expected.extend(terminal.vt.screen.grid.iter().map(|row| row.to_vec()));
        expected_wrapped.extend(terminal.vt.screen.grid.row_wrapped.iter().copied());

        assert_cell_grids_equal(&actual, &expected, &format!("identity plan width {cols}"));
        assert_eq!(actual_wrapped, expected_wrapped, "wrapped width {cols}");
        assert_eq!(actual[grid_start][0].character, 'G');
        assert_eq!(actual[grid_start + 1][0].character, 'H');

        for absolute_row in [3, terminal.scrollback.len() + 1] {
            let slices: Vec<_> = plan
                .rows
                .iter()
                .flat_map(|row| &row.raw_slices)
                .filter(|slice| slice.source.absolute_row == absolute_row)
                .collect();
            assert!(!slices.is_empty(), "UNTRACKED source {absolute_row}");
            assert!(slices.iter().all(|slice| slice.origin.is_none()));
        }
    }
}

#[test]
fn identity_full_document_plan_materializes_a_narrow_wide_body() {
    let mut terminal = TerminalState::new(1, 1);
    let mut history = vec![TerminalCell::default(); 4];
    history[0].character = '界';
    history[0].flags.set_wide(true);
    history[1].flags.set_wide_continuation(true);
    history[2].character = 'Z';
    history[3].hyperlink_id = HyperlinkId::from_raw(1);
    terminal.push_scrollback_compressed(ScrollbackLine::compress(&history, false));
    let mut archived = terminal.scrollback[0].clone();
    archived.set_raw_row_id(RawRowId::UNTRACKED);
    terminal.scrollback.replace(0, archived).unwrap();
    terminal.vt.screen.grid.get_mut(0, 0).character = 'G';

    let plan = terminal.identity_projection_plan(1);
    let (actual, wrapped) = terminal.materialize_identity_projection_plan(&plan);

    assert_eq!(actual.len(), 4);
    assert_eq!(actual[0][0].character, '界');
    assert!(!actual[0][0].flags.wide());
    assert!(!actual[0][0].flags.wide_continuation());
    assert_eq!(actual[1][0].character, 'Z');
    assert_eq!(actual[2][0].hyperlink_id, HyperlinkId::from_raw(1));
    assert_eq!(actual[3][0].character, 'G');
    assert_eq!(wrapped, vec![true, true, false, false]);
    assert!(plan
        .rows
        .iter()
        .take(3)
        .flat_map(|row| &row.raw_slices)
        .all(|slice| slice.origin.is_none()));
}

// `a=t` is the protocol default. Omitting it also guards against regressing to
// heuristic routing based on searching the body for an `a=` substring.
const KITTY_ONE_PIXEL_RGBA_APC: &[u8] = b"\x1b_Gi=41,f=32,s=1,v=1;/wAA/w==\x1b\\";

#[test]
fn osc8_hyperlink_survives_every_input_batch_boundary() {
    const TARGET: &str = "https://example.test/real-target";
    const LABEL: &str = "masked label";
    let opening = format!("\x1b]8;id=fragmented;{TARGET}\x1b\\");

    for split_at in 1..opening.len() {
        let mut terminal = TerminalState::new(32, 2);
        terminal.process_input(&opening.as_bytes()[..split_at]);
        terminal.process_input(&opening.as_bytes()[split_at..]);
        terminal.process_input(LABEL.as_bytes());
        terminal.process_input(b"\x1b]8;;\x1b\\X");

        let id = terminal.vt.screen.grid[0][0].hyperlink_id;
        assert!(!id.is_none(), "OSC 8 was lost at input split {split_at}");
        assert_eq!(terminal.hyperlink_uri(id), Some(TARGET));
        assert!(terminal.vt.screen.grid[0][..LABEL.len()]
            .iter()
            .all(|cell| cell.hyperlink_id == id));
        assert_eq!(terminal.vt.screen.grid[0][LABEL.len()].character, 'X');
        assert_eq!(
            terminal.vt.screen.grid[0][LABEL.len()].hyperlink_id,
            HyperlinkId::NONE
        );
    }
}

#[test]
fn osc8_rejects_oversized_control_and_unsafe_targets() {
    fn rendered_id(params: &str, target: &str) -> HyperlinkId {
        let mut terminal = TerminalState::new(4, 1);
        let sequence = format!("\x1b]8;{params};{target}\x1b\\X");
        terminal.process_input(sequence.as_bytes());
        terminal.vt.screen.grid[0][0].hyperlink_id
    }

    assert!(rendered_id(&"p".repeat(MAX_OSC8_PARAMS_BYTES + 1), "https://safe.test").is_none());
    assert!(rendered_id("id=bad\u{1}", "https://safe.test").is_none());
    assert!(rendered_id(
        "",
        &format!("https://safe.test/{}", "x".repeat(MAX_OSC8_URI_BYTES))
    )
    .is_none());
    assert!(rendered_id("", "https://safe.test/bad\u{7f}").is_none());
    assert!(rendered_id("", "javascript:alert(1)").is_none());
    assert!(rendered_id("", "data:text/html,hello").is_none());
    assert!(rendered_id("", "unknown-scheme:payload").is_none());

    // A rejected opening must not leave the preceding safe target active.
    let mut terminal = TerminalState::new(4, 1);
    terminal.process_input(b"\x1b]8;;https://safe.test\x1b\\A\x1b]8;;javascript:alert(1)\x1b\\B");
    assert!(!terminal.vt.screen.grid[0][0].hyperlink_id.is_none());
    assert!(terminal.vt.screen.grid[0][1].hyperlink_id.is_none());
}

#[test]
fn osc8_link_ids_survive_scrollback_reflow_and_selection() {
    const TARGET: &str = "https://example.test/history";
    let mut terminal = TerminalState::new(5, 2);
    terminal.process_input(format!("\x1b]8;;{TARGET}\x1b\\abcdefghijk\x1b]8;;\x1b\\").as_bytes());

    assert!(!terminal.scrollback.is_empty());
    let archived = terminal.scrollback[0].decompress();
    let id = archived[0].hyperlink_id;
    assert!(!id.is_none());
    assert_eq!(terminal.hyperlink_uri(id), Some(TARGET));
    assert!(archived[..5].iter().all(|cell| cell.hyperlink_id == id));

    let historical: Vec<ScrollbackLine> = terminal.scrollback.iter().cloned().collect();
    let reflowed = TerminalState::reflow_lines(&historical, 3, &TerminalCell::default());
    let reflowed_linked: Vec<_> = reflowed
        .iter()
        .flat_map(ScrollbackLine::decompress)
        .filter(|cell| cell.character != ' ')
        .collect();
    assert_eq!(reflowed_linked.len(), 5);
    assert!(reflowed_linked.iter().all(|cell| cell.hyperlink_id == id));

    terminal.on_resize(3, 2);
    terminal.scroll(1);
    let visible = terminal.get_visible_cells();
    assert!(visible.iter().flatten().any(|cell| cell.hyperlink_id == id));

    // Selection copies the masked text and leaves the cell metadata intact.
    terminal.scroll(-1);
    terminal.start_selection((0, 0));
    terminal.update_selection((0, 2));
    let before = terminal.vt.screen.grid[0][0].hyperlink_id;
    assert_eq!(terminal.copy_selection().as_deref(), Some("fgh"));
    assert_eq!(terminal.vt.screen.grid[0][0].hyperlink_id, before);
    assert_eq!(terminal.hyperlink_uri(before), Some(TARGET));
}

#[test]
fn osc8_marks_both_cells_of_a_wide_masked_label() {
    let mut terminal = TerminalState::new(4, 1);
    terminal.process_input("\x1b]8;;https://example.test/wide\x1b\\点\x1b]8;;\x1b\\".as_bytes());

    let id = terminal.vt.screen.grid[0][0].hyperlink_id;
    assert!(!id.is_none());
    assert_eq!(terminal.vt.screen.grid[0][1].hyperlink_id, id);
    assert!(terminal.vt.screen.grid[0][1].flags.wide_continuation());
}

#[test]
fn inline_media_split_osc_plays_gif_and_scrolls_at_the_bottom() {
    use std::time::{Duration, Instant};

    // Exact synthetic colors.gif from jterm_media at core 99921f8.
    // Keep the wire payload independent of a sibling core checkout.
    let body = concat!(
        "R0lGODlhEAAQAPf/MQAA/v0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0A",
        "AP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0A",
        "AP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0A",
        "AP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0A",
        "AP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0A",
        "AP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0A",
        "AP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0A",
        "AP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0A",
        "AP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0A",
        "AP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0A",
        "AP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0A",
        "AP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0A",
        "AP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0A",
        "AP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAP0AAAD/ACH/C05FVFNDQVBFMi4wAwEA",
        "AAAh+QQFMgACACwAAAAAEAAQAIEAAP79AAAA/wD///8IHQADCBxIsKDBgwgTKlzIsKHDhxAjSpxI",
        "saLFgQEBACH5BAUyAP8ALAAAAAAQABAAAAgdAAEIHEiwoMGDCBMqXMiwocOHECNKnEixosWBAQEA",
        "Ow==",
    );
    let mut terminal = TerminalState::new_native_session(16, 4);
    terminal.process_input(b"\x1b[4;2H");
    let packet =
        format!("\x1b]1337;File=inline=1;width=4;height=2;preserveAspectRatio=0:{body}\x1b\\");
    for fragment in packet.as_bytes().chunks(7) {
        terminal.process_input(fragment);
    }
    let placed = terminal.kitty_graphics.get_placements();
    assert_eq!(placed.len(), 1);
    let p = &placed[0];
    assert_eq!((p.x, p.y, p.width, p.height), (1, 2, 4, 2));
    let image = terminal.kitty_graphics.get_image(p.image_id).unwrap();
    let playback = image.playback.as_ref().unwrap();
    let now = Instant::now();
    let first = playback.sample(now);
    let second = playback.sample(now + Duration::from_millis(500));
    assert_eq!((first.index, second.index), (0, 1));
    assert!(first.rgba[0] > 200 && second.rgba[2] > 200);
    assert_eq!(
        (terminal.vt.screen.cursor_col, terminal.vt.screen.cursor_row),
        (5, 3)
    );
    // The storage ID of an OSC placement is private. A later named
    // Kitty upload must leave the placement pointing at its animation.
    let id = p.image_id;
    let kitty = format!("\x1b_Ga=t,f=32,s=1,v=1,i={id};AQIDBA==\x1b\\");
    terminal.process_input(kitty.as_bytes());
    let moved = terminal.kitty_graphics.get_placements()[0].image_id;
    assert_ne!(moved, id);
    assert!(terminal
        .kitty_graphics
        .get_image(moved)
        .unwrap()
        .playback
        .is_some());
    assert!(terminal
        .kitty_graphics
        .get_image(id)
        .unwrap()
        .playback
        .is_none());
    terminal.process_input(b"X");
    assert_eq!(terminal.vt.screen.grid[3][5].character, 'X');
}

#[test]
fn inline_media_stream_progress_keeps_placement_and_pending_wrap() {
    use base64::Engine;
    use std::io::Read;
    let packet = |sequence: u32, payload: &[u8]| {
        let mut data = jterm_engine::terminal::STREAM_MAGIC.to_vec();
        data.extend_from_slice(&1u64.to_be_bytes());
        data.extend_from_slice(&sequence.to_be_bytes());
        data.extend_from_slice(payload);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&data);
        format!("\x1b]1337;File=inline=1;size={}:{b64}\x07", data.len())
    };
    let mut terminal = TerminalState::new(16, 4);
    terminal.process_input(packet(0, &[0, 8, 0, 8, 24, 0]).as_bytes());
    let placements = terminal.kitty_graphics.get_placements();
    assert_eq!(placements.len(), 1);
    let id = placements[0].image_id;
    let image = terminal.kitty_graphics.get_image(id).unwrap();
    let playback = image.playback.as_ref().unwrap();
    let mut stream = jterm_core::inline_media::take_stream_input(playback.raster()).unwrap();
    terminal.process_input(b"\x1b[3;16HX");
    assert!(terminal.vt.screen.pending_wrap);
    for part in [packet(1, b"first"), packet(2, b"second"), packet(3, b"")] {
        for fragment in part.as_bytes().chunks(5) {
            terminal.process_input(fragment);
        }
    }
    let mut read = Vec::new();
    stream.read_to_end(&mut read).unwrap();
    assert_eq!(read, b"firstsecond");
    let placements = terminal.kitty_graphics.get_placements();
    assert_eq!(placements.len(), 1);
    assert_eq!(placements[0].image_id, id);
    assert!(terminal.vt.screen.pending_wrap);
    terminal.process_input(b"Y");
    assert_eq!(terminal.vt.screen.grid[3][0].character, 'Y');
}

#[test]
fn inline_media_rejects_downloads_and_corruption_without_cursor_or_grid_damage() {
    let mut terminal = TerminalState::new(16, 4);
    terminal.process_input(b"\x1b]1337;File=inline=0:AA==\x07\x1b]1337;File=inline=1:bogus!\x07X");
    assert_eq!(terminal.kitty_graphics.image_count(), 0);
    assert_eq!(terminal.vt.screen.grid[0][0].character, 'X');
    assert_eq!(terminal.vt.screen.cursor_col, 1);
}

#[test]
fn kitty_graphics_routes_only_standard_g_apc() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(KITTY_ONE_PIXEL_RGBA_APC);

    let image = terminal
        .kitty_graphics
        .get_image(41)
        .expect("standard Kitty APC should reach the graphics state");
    assert_eq!((image.width, image.height), (1, 1));
    assert_eq!(image.data.as_slice(), [255, 0, 0, 255]);
}

#[test]
fn kitty_graphics_apc_survives_every_input_batch_boundary() {
    for split_at in 1..KITTY_ONE_PIXEL_RGBA_APC.len() {
        let mut terminal = TerminalState::new(8, 2);

        terminal.process_input(&KITTY_ONE_PIXEL_RGBA_APC[..split_at]);
        assert!(
            terminal.kitty_graphics.get_image(41).is_none(),
            "incomplete APC was applied at split {split_at}"
        );
        terminal.process_input(&KITTY_ONE_PIXEL_RGBA_APC[split_at..]);

        assert!(
            terminal.kitty_graphics.get_image(41).is_some(),
            "APC was lost at input split {split_at}"
        );
    }
}

#[test]
fn fragmented_kitty_apc_advances_its_scan_cursor_and_stays_bounded() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1b_Gi=52,f=32,s=1,v=1;");
    assert_eq!(
        terminal.vt.parser.snapshot().pending_apc_scan_from,
        terminal
            .vt
            .parser
            .snapshot()
            .pending_apc
            .len()
            .saturating_sub(1)
    );

    for fragment in [
        b"AQ".as_slice(),
        b"ID".as_slice(),
        b"BA".as_slice(),
        b"==".as_slice(),
    ] {
        let old_len = terminal.vt.parser.snapshot().pending_apc.len();
        terminal.process_input(fragment);
        assert_eq!(
            terminal.vt.parser.snapshot().pending_apc.len(),
            old_len + fragment.len()
        );
        assert_eq!(
            terminal.vt.parser.snapshot().pending_apc_scan_from,
            terminal
                .vt
                .parser
                .snapshot()
                .pending_apc
                .len()
                .saturating_sub(1),
            "unterminated fragments must resume scanning at the previous tail"
        );
    }
    terminal.process_input(b"\x1b\\");
    assert!(terminal.vt.parser.snapshot().pending_apc.is_empty());
    assert!(terminal.kitty_graphics.get_image(52).is_some());
    std::mem::take(&mut terminal.output_buffer);

    let mut oversized = b"\x1b_Ga=p,i=53,q=0;".to_vec();
    oversized.resize(MAX_PENDING_ESCAPE + 3, b'A');
    terminal.process_input(&oversized);
    assert!(terminal.vt.parser.snapshot().pending_apc.is_empty());
    assert_eq!(terminal.vt.parser.rejected_count(), 1);
    let response = std::mem::take(&mut terminal.output_buffer);
    // Resource rejection is opaque: no reflected Kitty recovery reply.
    assert!(response.is_empty());

    // Discard through ST without allocating the oversized packet, then resume
    // ordinary terminal parsing on the same input batch.
    terminal.process_input(b"\x1b\\Z");
    assert_eq!(
        terminal.vt.parser.pending_kind(),
        jterm_engine::parser::PendingKind::None
    );
    assert_eq!(terminal.vt.screen.grid[0][0].character, 'Z');

    // The bytes after ST belong to the normal stream, not the APC. Even when
    // they make the whole read exceed the cap, a packet whose terminator is
    // itself within the cap must be completed and the remainder preserved.
    let mut near_limit = b"\x1b_Gi=55,f=32,s=1,v=1,q=2;".to_vec();
    near_limit.resize(MAX_PENDING_ESCAPE - 2, b'A');
    terminal.process_input(&near_limit);
    terminal.process_input(b"\x1b\\Y");
    assert_eq!(
        terminal.vt.parser.pending_kind(),
        jterm_engine::parser::PendingKind::None
    );
    assert!(terminal.vt.parser.snapshot().pending_apc.is_empty());
    assert_eq!(terminal.vt.screen.grid[0][1].character, 'Y');
}

#[test]
fn malformed_kitty_apc_reports_errors_unless_quiet_suppresses_them() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1b_Ga=p,i=54,bad\x1b\\");
    let response = std::mem::take(&mut terminal.output_buffer);
    assert!(response.starts_with(b"\x1b_Gi=54;EINVAL:"));
    assert!(response.len() < 256);

    terminal.process_input(b"\x1b_Ga=p,i=54,bad,q=2\x1b\\");
    assert!(std::mem::take(&mut terminal.output_buffer).is_empty());

    terminal.process_input(b"\x1b_Ga=p,i=54,q=0;\xff\x1b\\");
    let response = std::mem::take(&mut terminal.output_buffer);
    assert!(response.starts_with(b"\x1b_Gi=54;EINVAL:"));
    assert!(response.len() < 256);
}

#[test]
fn osc_window_title_survives_every_input_batch_boundary() {
    for terminator in ["\x07", "\x1b\\"] {
        let sequence = format!("\x1b]0;fragmented title{terminator}");
        for split_at in 1..sequence.len() {
            let mut terminal = TerminalState::new(8, 2);
            terminal.process_input(&sequence.as_bytes()[..split_at]);
            assert!(
                terminal.titles.window_title.is_empty(),
                "incomplete OSC was applied at split {split_at}"
            );
            terminal.process_input(&sequence.as_bytes()[split_at..]);
            assert_eq!(
                terminal.titles.window_title, "fragmented title",
                "OSC was lost at input split {split_at}"
            );
            assert!(terminal.vt.parser.snapshot().pending_osc.is_empty());
        }
    }
}

#[test]
fn fragmented_osc_advances_its_scan_cursor_and_stays_bounded() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1b]0;stream");
    assert_eq!(
        terminal.vt.parser.snapshot().pending_osc_scan_from,
        terminal
            .vt
            .parser
            .snapshot()
            .pending_osc
            .len()
            .saturating_sub(1)
    );

    for fragment in [b"ed-".as_slice(), b"ti".as_slice(), b"tle".as_slice()] {
        let old_len = terminal.vt.parser.snapshot().pending_osc.len();
        terminal.process_input(fragment);
        assert_eq!(
            terminal.vt.parser.snapshot().pending_osc.len(),
            old_len + fragment.len()
        );
        assert_eq!(
            terminal.vt.parser.snapshot().pending_osc_scan_from,
            terminal
                .vt
                .parser
                .snapshot()
                .pending_osc
                .len()
                .saturating_sub(1),
            "unterminated fragments must resume scanning at the previous tail"
        );
    }
    // The BEL terminator and the byte after it arrive in the same batch; the
    // trailing byte is ordinary terminal input, not OSC payload.
    terminal.process_input(b"\x07Z");
    assert!(terminal.vt.parser.snapshot().pending_osc.is_empty());
    assert_eq!(terminal.titles.window_title, "streamed-title");
    assert_eq!(terminal.vt.screen.grid[0][0].character, 'Z');
}

#[test]
fn osc_terminators_straddling_chunks_complete_the_sequence() {
    // ST split across the batch boundary: pending ends with ESC, the next
    // batch opens with `\`.
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1b]0;straddle\x1b");
    assert!(!terminal.vt.parser.snapshot().pending_osc.is_empty());
    terminal.process_input(b"\\Y");
    assert!(terminal.vt.parser.snapshot().pending_osc.is_empty());
    assert_eq!(terminal.titles.window_title, "straddle");
    assert_eq!(terminal.vt.screen.grid[0][0].character, 'Y');

    // A non-ST ESC abandons OSC and starts the next escape. Here ESC c
    // resets the terminal, then the ordinary suffix is displayed.
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1b]0;ab\x1b");
    terminal.process_input(b"cd\x07");
    assert!(terminal.titles.window_title.is_empty());
    assert_eq!(terminal.vt.screen.grid[0][0].character, 'd');

    // ESC ESC \: the first non-ST escape abandons OSC; ST cannot revive it.
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1b]0;ab\x1b");
    terminal.process_input(b"\x1b\\");
    assert!(terminal.titles.window_title.is_empty());
}

#[test]
fn oversized_osc_discards_until_terminator_without_payload_side_effects() {
    let mut terminal = TerminalState::new(8, 2);
    let mut oversized = b"\x1b]0;".to_vec();
    oversized.resize(MAX_PENDING_ESCAPE + 3, b'A');
    terminal.process_input(&oversized);
    assert_eq!(terminal.vt.parser.rejected_count(), 1);
    assert_eq!(terminal.vt.parser.retained_bytes(), 0);
    terminal.process_input(b"SECRET\x1b]52;c;aGVsbG8=\x1b[2J");
    assert!(terminal.osc52.pending_set.is_none());
    assert_eq!(terminal.vt.screen.grid[0][0].character, ' ');
    terminal.process_input(b"\x07ok\x1b]0;new\x07");
    assert_eq!(terminal.vt.screen.grid[0][0].character, 'o');
    assert_eq!(terminal.vt.screen.grid[0][1].character, 'k');
    assert_eq!(terminal.titles.window_title, "new");
}

#[test]
fn dcs_stays_opaque_across_every_input_batch_boundary() {
    let sequence = b"\x1bP1;2|a=opaque-body\x1b\\Z";
    for split_at in 1..sequence.len() {
        let mut terminal = TerminalState::new(8, 2);
        terminal.process_input(&sequence[..split_at]);
        terminal.process_input(&sequence[split_at..]);
        assert_eq!(
            terminal.vt.screen.grid[0][0].character, 'Z',
            "byte after ST was lost at input split {split_at}"
        );
        assert_eq!(
            terminal.vt.screen.grid[0][1].character, ' ',
            "opaque DCS payload leaked at input split {split_at}"
        );
        assert!(terminal.vt.parser.snapshot().pending_string.is_empty());
    }
}

#[test]
fn fragmented_dcs_advances_its_scan_cursor_and_stays_bounded() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1bP1;2|");
    assert_eq!(
        terminal.vt.parser.snapshot().pending_string_scan_from,
        terminal
            .vt
            .parser
            .snapshot()
            .pending_string
            .len()
            .saturating_sub(1)
    );

    for fragment in [b"ab".as_slice(), b"cd".as_slice()] {
        let old_len = terminal.vt.parser.snapshot().pending_string.len();
        terminal.process_input(fragment);
        assert_eq!(
            terminal.vt.parser.snapshot().pending_string.len(),
            old_len + fragment.len()
        );
        assert_eq!(
            terminal.vt.parser.snapshot().pending_string_scan_from,
            terminal
                .vt
                .parser
                .snapshot()
                .pending_string
                .len()
                .saturating_sub(1),
            "unterminated fragments must resume scanning at the previous tail"
        );
    }
    terminal.process_input(b"\x1b\\Z");
    assert!(terminal.vt.parser.snapshot().pending_string.is_empty());
    assert_eq!(terminal.vt.screen.grid[0][0].character, 'Z');

    // Oversized DCS remains opaque until its ST terminator.
    let mut oversized = b"\x1bP".to_vec();
    oversized.resize(MAX_PENDING_ESCAPE + 3, b'A');
    terminal.process_input(&oversized);
    assert!(terminal.vt.parser.snapshot().pending_string.is_empty());
    assert_eq!(terminal.vt.parser.snapshot().pending_string_scan_from, 0);
    terminal.process_input(b"\x1b\\no");
    // ST ends the discard; only the following ordinary suffix is displayed.
    assert_eq!(terminal.vt.screen.grid[0][1].character, 'n');
    assert_eq!(terminal.vt.screen.grid[0][2].character, 'o');
}

#[test]
fn ris_resets_graphics_and_parser_state_without_printing_the_final_byte() {
    let mut terminal = TerminalState::new(8, 3);
    terminal.set_max_scrollback(17);
    terminal.kitty_graphics.set_cell_size_pixels(9, 18);
    terminal.process_input(KITTY_ONE_PIXEL_RGBA_APC);
    terminal.process_input(b"\x1b_Ga=p,i=41,C=1\x1b\\");
    terminal.process_input(b"before\x1b[31m\x1b[?25l");
    assert!(terminal.kitty_graphics.get_image(41).is_some());

    terminal.process_input(b"\x1bcZ");

    assert!(terminal.kitty_graphics.get_image(41).is_none());
    assert!(terminal.kitty_graphics.get_placements().is_empty());
    assert_eq!(terminal.vt.screen.grid[0][0].character, 'Z');
    assert_eq!(
        (terminal.vt.screen.cursor_col, terminal.vt.screen.cursor_row),
        (1, 0)
    );
    assert!(terminal.is_cursor_visible());
    assert_eq!(terminal.vt.screen.current_fg, Color::Default);
    assert_eq!(terminal.max_scrollback(), 17);
    assert_eq!(terminal.kitty_graphics.cell_size_pixels(), (9, 18));
    assert!(terminal.vt.parser.snapshot().pending_escape.is_empty());
    assert!(terminal.vt.parser.snapshot().pending_apc.is_empty());
}

#[test]
fn kitty_placements_follow_text_into_and_out_of_scrollback_view() {
    let mut terminal = TerminalState::new(8, 3);
    terminal.process_input(KITTY_ONE_PIXEL_RGBA_APC);
    terminal.process_input(b"\x1b_Ga=p,i=41,c=2,r=2,C=1\x1b\\");
    terminal.process_input(b"\x1b[3;1H\n");

    let placement = &terminal.kitty_graphics.get_placements()[0];
    assert_eq!(placement.y, -1);
    assert_eq!(placement.viewport_row(0), -1);
    assert_eq!(terminal.scrollback_len(), 1);

    terminal.scroll(1);
    let placement = &terminal.kitty_graphics.get_placements()[0];
    assert_eq!(placement.viewport_row(terminal.scroll_offset), 0);
}

#[test]
fn kitty_chunked_display_uses_cursor_at_final_chunk() {
    let mut terminal = TerminalState::new(8, 3);

    terminal.process_input(b"\x1b_Ga=T,i=42,f=32,s=1,v=1,c=2,r=1,m=1;/wAA\x1b\\");
    assert!(terminal.kitty_graphics.get_placements().is_empty());

    terminal.process_input(b"\x1b[2;4H");
    terminal.process_input(b"\x1b_Gm=0;/w==\x1b\\");

    let placement = terminal
        .kitty_graphics
        .get_placements()
        .first()
        .expect("a=T should place the completed image");
    assert_eq!(placement.image_id, 42);
    assert_eq!((placement.x, placement.y), (3, 1));
    assert_eq!((placement.width, placement.height), (2, 1));
}

#[test]
fn kitty_placement_applies_explicit_cursor_policy_and_cell_offsets() {
    let mut terminal = TerminalState::new(10, 6);
    terminal.process_input(b"\x1b_Gf=32,i=50,s=1,v=1;AQIDBA==\x1b\\");
    terminal.process_input(b"\x1b_Ga=p,i=50,X=3,Y=4,c=2,r=3\x1b\\");

    assert_eq!(
        (terminal.vt.screen.cursor_col, terminal.vt.screen.cursor_row),
        (2, 3)
    );
    let placement = terminal.kitty_graphics.get_placements().last().unwrap();
    assert_eq!((placement.cell_x_offset, placement.cell_y_offset), (3, 4));

    terminal.process_input(b"\x1b[2;2H");
    terminal.process_input(b"\x1b_Ga=p,i=50,c=4,r=2,C=1\x1b\\");
    assert_eq!(
        (terminal.vt.screen.cursor_col, terminal.vt.screen.cursor_row),
        (1, 1)
    );
}

#[test]
fn text_erase_keeps_graphics_except_for_full_ed2() {
    let mut terminal = TerminalState::new(8, 4);
    terminal.process_input(b"\x1b_Gf=32,i=51,s=1,v=1;AQIDBA==\x1b\\");
    terminal.process_input(b"\x1b_Ga=p,i=51,C=1\x1b\\");

    for erase in [
        b"\x1b[K".as_slice(),
        b"\x1b[1K".as_slice(),
        b"\x1b[2K".as_slice(),
        b"\x1b[J".as_slice(),
        b"\x1b[1J".as_slice(),
    ] {
        terminal.process_input(erase);
        assert_eq!(
            terminal.kitty_graphics.get_placements().len(),
            1,
            "text erase {erase:?} must not clear graphics"
        );
    }

    terminal.process_input(b"\x1b[2J");
    assert!(terminal.kitty_graphics.get_placements().is_empty());
    assert!(terminal.kitty_graphics.get_image(51).is_some());
}

#[test]
fn kitty_graphics_does_not_route_dcs_sos_pm_or_non_g_apc() {
    let body = b"Ga=t,i=41,f=32,s=1,v=1;/wAA/w==";

    for introducer in *b"PX^" {
        let mut terminal = TerminalState::new(8, 2);
        let mut sequence = vec![0x1b, introducer];
        sequence.extend_from_slice(body);
        sequence.extend_from_slice(b"\x1b\\");

        terminal.process_input(&sequence);
        assert!(
            terminal.kitty_graphics.get_image(41).is_none(),
            "non-APC introducer {introducer:#x} was routed as Kitty graphics"
        );
    }

    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1b_a=t,i=41,f=32,s=1,v=1;/wAA/w==\x1b\\");
    assert!(terminal.kitty_graphics.get_image(41).is_none());
}

#[test]
fn resize_preserves_full_screen_scroll_region() {
    let mut terminal = TerminalState::new(4, 3);

    terminal.on_resize(4, 6);

    assert_eq!(terminal.vt.screen.scroll_region_top, 0);
    assert_eq!(terminal.vt.screen.scroll_region_bottom, 5);
}

#[test]
fn alt_screen_resize_does_not_leak_background_into_primary_screen() {
    let mut terminal = TerminalState::new(4, 2);
    terminal.process_input(b"main\x1b[?1049h\x1b[44m");

    // Vim and similar full-screen applications resize while a non-default
    // background is active. The visible alternate screen should inherit it,
    // but the saved primary screen must remain independent.
    terminal.on_resize(8, 3);
    assert_eq!(terminal.vt.screen.grid[0][4].background, Color::Blue);
    assert_eq!(terminal.vt.screen.grid[2][0].background, Color::Blue);

    terminal.process_input(b"\x1b[?1049l");

    assert!(!terminal.is_alt_buffer_active());
    assert_eq!(terminal.vt.screen.grid[0][0].character, 'm');
    assert_eq!(terminal.vt.screen.grid[0][4].background, Color::Default);
    assert_eq!(terminal.vt.screen.grid[2][0].background, Color::Default);
}

#[test]
fn application_cursor_mode_is_tracked_independently_of_alt_screen() {
    let mut terminal = TerminalState::new(4, 2);

    assert!(!terminal.is_application_cursor_keys());
    terminal.process_input(b"\x1b[?1049h");
    assert!(terminal.is_alt_buffer_active());
    assert!(!terminal.is_application_cursor_keys());

    terminal.process_input(b"\x1b[?1h");
    assert!(terminal.is_application_cursor_keys());
    terminal.process_input(b"\x1b[?1l");
    assert!(!terminal.is_application_cursor_keys());
}

#[test]
fn osc7_rejects_remote_host_paths_for_local_session_restore() {
    let terminal =
        TerminalState::new_with_host_context(24, 4, TerminalHostContext::new(None, "test"));
    assert_eq!(
        terminal.decode_osc7_cwd("file:///home/user/My%20Files"),
        Some("/home/user/My Files".to_string())
    );
    assert_eq!(
        terminal.decode_osc7_cwd("file://localhost/tmp"),
        Some("/tmp".to_string())
    );
    assert_eq!(
        terminal.decode_osc7_cwd("file://definitely-remote.invalid/etc"),
        None
    );
    assert_eq!(terminal.decode_osc7_cwd("file:///tmp/%EF%BF%B9"), None);
}

#[test]
fn sgr_mouse_coordinates_are_not_limited_to_one_byte() {
    let mut terminal = TerminalState::new(4, 2);
    terminal.process_input(b"\x1b[?1000h\x1b[?1006h");

    assert_eq!(
        terminal.get_mouse_report(0, 254, 255).as_deref(),
        Some(b"\x1b[<0;255;256M".as_slice())
    );
    assert_eq!(
        terminal.get_mouse_report(0, 255, 256).as_deref(),
        Some(b"\x1b[<0;256;257M".as_slice())
    );
    assert_eq!(
        terminal.get_mouse_release_report(0, 999, 1000).as_deref(),
        Some(b"\x1b[<0;1000;1001m".as_slice())
    );
}

#[test]
fn legacy_mouse_coordinates_clamp_before_narrowing() {
    let mut terminal = TerminalState::new(4, 2);
    terminal.process_input(b"\x1b[?1000h");

    let origin = terminal.get_mouse_report(0, 0, 0).unwrap();
    assert_eq!(origin, b"\x1b[M !!");

    let large = terminal.get_mouse_report(0, 255, usize::MAX).unwrap();
    assert_eq!(&large[..4], b"\x1b[M ");
    assert_eq!(large[4], 255);
    assert_eq!(large[5], 255);

    let larger = terminal.get_mouse_report(0, 511, 256).unwrap();
    assert_eq!(larger[4], large[4]);
    assert_eq!(larger[5], large[5]);
}

#[test]
fn mouse_motion_modes_distinguish_drag_and_all_motion() {
    let mut terminal = TerminalState::new(4, 2);
    terminal.process_input(b"\x1b[?1002h");
    assert!(!terminal.should_report_mouse_motion(false));
    assert!(terminal.should_report_mouse_motion(true));

    terminal.process_input(b"\x1b[?1002l\x1b[?1003h");
    assert!(terminal.should_report_mouse_motion(false));
    assert!(terminal.should_report_mouse_motion(true));
}

#[test]
fn decstbm_zero_bottom_defaults_to_full_screen() {
    let mut terminal = TerminalState::new(4, 4);

    terminal.process_input(b"\x1b[1;0r");

    assert_eq!(terminal.vt.screen.scroll_region_top, 0);
    assert_eq!(terminal.vt.screen.scroll_region_bottom, 3);
}

#[test]
fn codex_resume_style_output_populates_scrollback() {
    let mut terminal = TerminalState::new(8, 3);

    terminal.process_input(b"\x1b[?2026h\x1b[1;0r\x1b[1;1H");
    terminal.process_input(b"line-1\r\nline-2\r\nline-3\r\nline-4\r\nline-5\r\n");
    terminal.process_input(b"\x1b[?2026l");

    assert!(
        terminal.scrollback_len() >= 3,
        "expected resumed TUI output to enter scrollback"
    );

    terminal.scroll(2);
    let visible = terminal.get_visible_cells();
    let text: String = visible[0]
        .iter()
        .map(|cell| cell.character)
        .collect::<String>()
        .trim_end()
        .to_string();

    assert!(
        text.starts_with("line-"),
        "expected scrollback viewport to show historical output, got {text:?}"
    );
}

#[test]
fn synchronized_primary_screen_redraws_do_not_fill_scrollback() {
    let mut terminal = TerminalState::new(24, 4);

    for seconds in 1..=3 {
        terminal.process_input(b"\x1b[?2026h\x1b[1;1H\x1b[2J");
        terminal.process_input(b">_ OpenAI Codex\r\n");
        terminal.process_input(format!("Booting MCP server ({seconds}s)").as_bytes());
        terminal.process_input(b"\x1b[?2026l");
    }

    assert_eq!(
        terminal.scrollback_len(),
        0,
        "primary-screen synchronized redraws should not be recorded as history"
    );
}

#[test]
fn top_margin_scroll_region_pushes_scrolled_lines_to_scrollback() {
    let mut terminal = TerminalState::new(24, 6);

    terminal.process_input(b"\x1b[1;4r\x1b[1;1H");
    terminal.process_input(b"hist-1\r\nhist-2\r\nhist-3\r\nhist-4\r\nhist-5\r\n");
    terminal.process_input(b"\x1b[r\x1b[5;1Hprompt\r\nstatus");

    let history: Vec<String> = terminal
        .scrollback
        .iter()
        .map(|line| {
            line.decompress()
                .iter()
                .map(|cell| cell.character)
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect();

    assert_eq!(
        history,
        ["hist-1", "hist-2"],
        "expected lines scrolled off a top-anchored region to remain scrollable"
    );

    assert_eq!(terminal.vt.screen.grid[4][0].character, 'p');
    assert_eq!(terminal.vt.screen.grid[5][0].character, 's');
}

#[test]
fn synchronized_primary_screen_entry_preserves_existing_history() {
    let mut terminal = TerminalState::new(24, 4);

    terminal.process_input(b"previous log\r\nshell prompt");
    terminal.process_input(b"\x1b[?2026h\x1b[1;1H\x1b[2J");
    terminal.process_input(b">_ OpenAI Codex\r\nBooting MCP server");
    terminal.process_input(b"\x1b[?2026l");
    terminal.process_input(b"\x1b[?2026h\x1b[1;1H\x1b[2J");
    terminal.process_input(b">_ OpenAI Codex\r\nBooting MCP server");
    terminal.process_input(b"\x1b[?2026l");

    assert_eq!(terminal.scrollback_len(), 2);
    let history: Vec<String> = terminal
        .scrollback
        .iter()
        .map(|line| {
            line.decompress()
                .iter()
                .map(|cell| cell.character)
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect();

    assert_eq!(history, ["previous log", "shell prompt"]);
}

#[test]
fn synchronized_alt_screen_snapshots_can_be_scrolled() {
    let mut terminal = TerminalState::new(12, 3);

    terminal.process_input(b"\x1b[?1049h");
    assert!(terminal.is_alt_buffer_active());

    terminal.process_input(b"\x1b[?2026h\x1b[1;1H");
    terminal.process_input(b"first page\r\nalpha\r\nomega");
    terminal.process_input(b"\x1b[?2026l");
    terminal.process_input(b"\x1b[?2026h\x1b[1;1H");
    terminal.process_input(b"second page\r\nbeta\r\ndone ");
    terminal.process_input(b"\x1b[?2026l");

    assert!(
        terminal.scrollback_len() >= 6,
        "expected synchronized alt-screen snapshots in scrollback"
    );

    terminal.scroll(3);
    assert!(terminal.scroll_offset > 0);
    let visible = terminal.get_visible_cells();
    let text = visible
        .iter()
        .flat_map(|row| {
            row.iter()
                .map(|cell| cell.character)
                .chain(std::iter::once('\n'))
        })
        .collect::<String>();

    assert!(
        text.contains("first page") || text.contains("second page"),
        "expected archived synchronized screen content, got {text:?}"
    );
}

#[test]
fn synchronized_alt_screen_redraw_rebases_live_selection() {
    let mut terminal = TerminalState::new(12, 3);
    terminal.process_input(b"\x1b[?1049h");
    terminal.process_input(b"\x1b[?2026h\x1b[1;1Hfirst\r\nsecond\x1b[?2026l");

    terminal.start_selection((0, 0));
    terminal.update_selection((0, 4));
    let old_base = terminal.scrollback_len();
    assert_eq!(terminal.selection.unwrap().anchor.0, old_base);

    terminal.process_input(b"\x1b[?2026h\x1b[1;1Hfresh\r\nsecond\r\nthird\x1b[?2026l");

    let new_base = terminal.scrollback_len();
    assert!(new_base > old_base);
    assert_eq!(terminal.selection.unwrap().anchor.0, new_base);
    assert_eq!(terminal.row_selection_cols(0), Some((0, 4)));
    assert_eq!(terminal.copy_selection().as_deref(), Some("fresh"));
}

#[test]
fn linefeed_at_bottom_pushes_to_scrollback_for_full_screen_region() {
    let mut terminal = TerminalState::new(4, 2);
    terminal.vt.screen.grid[0][0].character = 'A';
    terminal.vt.screen.grid[1][0].character = 'B';
    terminal.vt.screen.cursor_row = 1;
    terminal.vt.screen.cursor_col = 0;

    terminal.process_input(b"\n");

    assert_eq!(terminal.scrollback.len(), 1);
    assert_eq!(terminal.scrollback[0].decompress()[0].character, 'A');
    assert_eq!(terminal.vt.screen.grid[0][0].character, 'B');
    assert_eq!(terminal.vt.screen.grid[1][0].character, ' ');
}

fn legacy_reflowed_visible_cells(terminal: &TerminalState) -> Vec<Vec<TerminalCell>> {
    let rows = terminal.vt.screen.grid.rows();
    let cols = terminal.vt.screen.grid.row_len();
    let blank_cell = terminal.create_blank_cell();
    let mut start_idx = terminal
        .scrollback
        .len()
        .saturating_sub(terminal.scroll_offset + rows);
    while start_idx > 0 && terminal.scrollback[start_idx - 1].is_wrapped {
        start_idx -= 1;
    }

    let copied_tail: Vec<ScrollbackLine> = terminal
        .scrollback
        .iter()
        .skip(start_idx)
        .cloned()
        .collect();
    let reflowed = TerminalState::reflow_lines(&copied_tail, cols, &blank_cell);
    let skip = reflowed.len().saturating_sub(terminal.scroll_offset + rows);
    let visible_start = skip + (reflowed.len() - skip).saturating_sub(terminal.scroll_offset);
    let mut result: Vec<Vec<TerminalCell>> = reflowed[visible_start..]
        .iter()
        .map(ScrollbackLine::decompress)
        .collect();
    result.truncate(rows);

    for row in terminal.vt.screen.grid.iter() {
        if result.len() >= rows {
            break;
        }
        result.push(terminal.normalize_line_width(row.to_vec(), cols));
    }
    while result.len() < rows {
        result.push(terminal.blank_line(cols));
    }
    result
}

fn assert_cell_grids_equal(
    actual: &[Vec<TerminalCell>],
    expected: &[Vec<TerminalCell>],
    context: &str,
) {
    assert_eq!(actual.len(), expected.len(), "{context}: row count");
    for (row_index, (actual_row, expected_row)) in actual.iter().zip(expected).enumerate() {
        assert_eq!(
            actual_row.len(),
            expected_row.len(),
            "{context}: column count at row {row_index}"
        );
        for (column_index, (actual_cell, expected_cell)) in
            actual_row.iter().zip(expected_row).enumerate()
        {
            assert_eq!(
                actual_cell.character, expected_cell.character,
                "{context}: character at ({row_index}, {column_index})"
            );
            assert_eq!(
                actual_cell.foreground, expected_cell.foreground,
                "{context}: foreground at ({row_index}, {column_index})"
            );
            assert_eq!(
                actual_cell.background, expected_cell.background,
                "{context}: background at ({row_index}, {column_index})"
            );
            assert_eq!(
                actual_cell.flags, expected_cell.flags,
                "{context}: flags at ({row_index}, {column_index})"
            );
            assert_eq!(
                actual_cell.hyperlink_id, expected_cell.hyperlink_id,
                "{context}: hyperlink at ({row_index}, {column_index})"
            );
        }
    }
}

#[test]
fn streamed_scrollback_reflow_matches_legacy_results_across_offsets_and_resize() {
    fn line(text: &str, cols: usize, wrapped: bool) -> ScrollbackLine {
        let mut cells = vec![TerminalCell::default(); cols];
        for (cell, ch) in cells.iter_mut().zip(text.chars()) {
            cell.character = ch;
        }
        ScrollbackLine::compress(&cells, wrapped)
    }

    let mut terminal = TerminalState::new(5, 3);
    terminal.push_scrollback_compressed(line("abcd", 4, true));

    // Foreground/style-only trailing spaces are intentionally discarded by
    // the established logical-line join rule. Exercise the cached length
    // against that less-obvious behavior.
    let mut styled_tail = line("ef", 4, false).decompress();
    styled_tail[3].foreground = Color::Red;
    styled_tail[3].flags.set_bold(true);
    terminal.push_scrollback_compressed(ScrollbackLine::compress(&styled_tail, false));

    terminal.push_scrollback_compressed(line("ghijklm", 7, false));
    terminal.push_scrollback_compressed(line("", 6, false));
    terminal.push_scrollback_compressed(line("nopqr", 5, true));
    terminal.push_scrollback_compressed(line("stu", 3, false));

    for offset in 1..=terminal.scrollback.len() {
        terminal.scroll_offset = offset;
        let expected = legacy_reflowed_visible_cells(&terminal);
        let actual = terminal.get_visible_cells();
        assert_cell_grids_equal(
            actual.as_ref(),
            &expected,
            &format!("streamed reflow at offset {offset}"),
        );
    }

    // A width change must use the new chunking while preserving the same raw
    // scrollback/search coordinate model.
    terminal.on_resize(6, 4);
    for offset in 1..=terminal.scrollback.len() {
        terminal.scroll_offset = offset;
        let expected = legacy_reflowed_visible_cells(&terminal);
        let actual = terminal.get_visible_cells();
        assert_cell_grids_equal(
            actual.as_ref(),
            &expected,
            &format!("streamed reflow after resize at offset {offset}"),
        );
    }
}

#[test]
fn identity_projection_reuses_visible_cells_and_versions_only_its_metadata() {
    let mut terminal = TerminalState::new(5, 2);
    terminal.process_input(b"hello");
    let legacy = terminal.get_visible_cells();

    let first = terminal.projected_viewport(HistoryProjection::identity(), true);
    assert!(std::sync::Arc::ptr_eq(&legacy, &first.cells_arc()));
    assert!(!first.key().is_bypass());
    assert_eq!(first.cells()[0][0].character, 'h');
    assert_eq!(first.cursor(), DisplayPoint::new(0, 4));

    let cached = terminal.projected_viewport(HistoryProjection::identity(), true);
    assert_eq!(cached.key(), first.key());
    assert!(std::sync::Arc::ptr_eq(
        &first.cells_arc(),
        &cached.cells_arc()
    ));

    let revised = terminal.projected_viewport(HistoryProjection::identity_at_revision(7), true);
    assert_ne!(revised.key(), first.key());
    assert_eq!(revised.key().projection_revision, 7);
    assert!(std::sync::Arc::ptr_eq(
        &first.cells_arc(),
        &revised.cells_arc()
    ));

    let bypass = terminal.projected_viewport(HistoryProjection::identity(), false);
    assert!(bypass.key().is_bypass());
    assert_cell_grids_equal(bypass.cells(), legacy.as_ref(), "block-off bypass");
}

#[test]
fn stale_identity_projection_cache_releases_cells_before_visible_rebuild() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"hello");
    let first = terminal.projected_viewport(HistoryProjection::identity(), true);
    let first_cells = first.cells_arc();
    assert_eq!(std::sync::Arc::strong_count(&first_cells), 4);
    drop(first_cells);
    drop(first);

    VISIBLE_CELLS_RECYCLE_COUNT.with(|count| count.set(0));
    terminal.process_batch(b"!");
    let rebuilt = terminal.projected_viewport(HistoryProjection::identity(), true);

    assert_eq!(rebuilt.cells()[0][5].character, '!');
    assert_eq!(VISIBLE_CELLS_RECYCLE_COUNT.with(std::cell::Cell::get), 1);
}

#[test]
fn identity_projection_live_origins_round_trip_each_physical_wide_cell() {
    let mut terminal = TerminalState::new(4, 2);
    terminal.process_input("点x".as_bytes());
    let row_id = terminal.vt.screen.grid.row_id(0);
    let viewport = terminal.projected_viewport(HistoryProjection::identity(), true);

    for column in 0..3 {
        let display = DisplayPoint::new(0, column);
        let raw = viewport
            .raw_anchor_at(display)
            .expect("live grid cell should have an origin");
        assert_eq!(raw, RawCellAnchor { row_id, column });
        assert_eq!(viewport.display_point_for(raw), Some(display));
    }
    assert!(viewport.cells()[0][1].flags.wide_continuation());
    assert_eq!(
        viewport.raw_anchor_at(DisplayPoint::new(0, 1)),
        Some(RawCellAnchor { row_id, column: 1 })
    );
}

#[test]
fn identity_projection_reflow_preserves_raw_origins_and_rejects_padding() {
    fn line(text: &str, cols: usize, wrapped: bool) -> ScrollbackLine {
        let mut cells = vec![TerminalCell::default(); cols];
        for (cell, ch) in cells.iter_mut().zip(text.chars()) {
            cell.character = ch;
        }
        ScrollbackLine::compress(&cells, wrapped)
    }

    let mut terminal = TerminalState::new(3, 3);
    terminal.push_scrollback_compressed(line("abc", 4, true));
    terminal.push_scrollback_compressed(line("de", 4, false));
    let first_id = terminal.scrollback[0].raw_row_id();
    let second_id = terminal.scrollback[1].raw_row_id();
    let live_id = terminal.vt.screen.grid.row_id(0);
    terminal.scroll_offset = 2;

    let legacy = terminal.get_visible_cells();
    let viewport = terminal.projected_viewport(HistoryProjection::identity(), true);
    assert_cell_grids_equal(viewport.cells(), legacy.as_ref(), "historical identity");
    assert_eq!(
        viewport.cells()[0]
            .iter()
            .map(|cell| cell.character)
            .collect::<String>(),
        "abc"
    );
    assert_eq!(
        viewport.cells()[1]
            .iter()
            .map(|cell| cell.character)
            .collect::<String>(),
        "de "
    );

    for column in 0..3 {
        let display = DisplayPoint::new(0, column);
        let raw = RawCellAnchor {
            row_id: first_id,
            column,
        };
        assert_eq!(viewport.raw_anchor_at(display), Some(raw));
        assert_eq!(viewport.display_point_for(raw), Some(display));
    }
    for column in 0..2 {
        let display = DisplayPoint::new(1, column);
        let raw = RawCellAnchor {
            row_id: second_id,
            column,
        };
        assert_eq!(viewport.raw_anchor_at(display), Some(raw));
        assert_eq!(viewport.display_point_for(raw), Some(display));
    }
    assert_eq!(viewport.raw_anchor_at(DisplayPoint::new(1, 2)), None);
    assert_eq!(
        viewport.display_point_for(RawCellAnchor {
            row_id: second_id,
            column: 2
        }),
        None
    );

    // The live-grid row appended after historical materialization keeps its
    // primary raw id and all of its physical blank cells are real, not padding.
    assert_eq!(
        viewport.raw_anchor_at(DisplayPoint::new(2, 2)),
        Some(RawCellAnchor {
            row_id: live_id,
            column: 2
        })
    );
}

#[test]
fn identity_projection_matches_legacy_and_round_trips_across_widths_and_offsets() {
    fn line(text: &str, cols: usize, wrapped: bool) -> ScrollbackLine {
        let mut cells = vec![TerminalCell::default(); cols];
        for (cell, ch) in cells.iter_mut().zip(text.chars()) {
            cell.character = ch;
        }
        ScrollbackLine::compress(&cells, wrapped)
    }

    for width in [2, 3, 5, 8] {
        let mut terminal = TerminalState::new(6, 4);
        terminal.push_scrollback_compressed(line("abcdef", 6, true));
        terminal.push_scrollback_compressed(line("ghi", 6, false));
        terminal.push_scrollback_compressed(line("jklmno", 6, true));
        terminal.push_scrollback_compressed(line("pq", 6, false));
        terminal.on_resize(width, 4);

        for offset in 0..=terminal.scrollback.len() {
            terminal.scroll_offset = offset;
            let legacy = terminal.get_visible_cells();
            let viewport = terminal.projected_viewport(HistoryProjection::identity(), true);
            assert_cell_grids_equal(
                viewport.cells(),
                legacy.as_ref(),
                &format!("identity width={width} offset={offset}"),
            );

            for row in 0..viewport.rows() {
                for column in 0..viewport.columns() {
                    let display = DisplayPoint::new(row, column);
                    if let Some(raw) = viewport.raw_anchor_at(display) {
                        assert_eq!(
                            viewport.display_point_for(raw),
                            Some(display),
                            "origin roundtrip width={width} offset={offset} at {row}:{column}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn identity_projection_alt_screen_bypasses_semantics_and_maps_only_active_origins() {
    let mut terminal = TerminalState::new(4, 2);
    terminal.process_input(b"primary");
    let primary_id = terminal.vt.screen.grid.row_id(0);
    // Paint the known origin explicitly; DECSET 1049 retains the cursor.
    terminal.process_input(b"\x1b[?1049h\x1b[HALT");
    let alt_id = terminal.vt.screen.grid.row_id(0);

    let viewport = terminal.projected_viewport(HistoryProjection::identity(), true);
    assert!(viewport.key().is_bypass());
    assert_eq!(viewport.cells()[0][0].character, 'A');
    assert_eq!(
        viewport.raw_anchor_at(DisplayPoint::new(0, 0)),
        Some(RawCellAnchor {
            row_id: alt_id,
            column: 0
        })
    );
    assert_eq!(
        viewport.display_point_for(RawCellAnchor {
            row_id: alt_id,
            column: 0
        }),
        Some(DisplayPoint::new(0, 0))
    );
    assert_eq!(
        viewport.display_point_for(RawCellAnchor {
            row_id: primary_id,
            column: 0
        }),
        None
    );
}

#[test]
fn projected_viewport_cache_invalidates_on_scrollback_only_mutation() {
    let mut terminal = TerminalState::new(3, 2);
    let mut row = vec![TerminalCell::default(); 3];
    row[0].character = 'A';
    terminal.push_scrollback_compressed(ScrollbackLine::compress(&row, false));
    terminal.scroll_offset = 1;
    let before = terminal.projected_viewport(HistoryProjection::identity(), true);
    let grid_version = terminal.grid_version;

    row[0].character = 'B';
    terminal.push_scrollback_compressed(ScrollbackLine::compress(&row, false));
    assert_eq!(terminal.grid_version, grid_version);
    let after = terminal.projected_viewport(HistoryProjection::identity(), true);

    assert_ne!(before.key(), after.key());
    assert!(!std::sync::Arc::ptr_eq(
        &before.cells_arc(),
        &after.cells_arc()
    ));
    // Identity projection is the default state of block mode, so it drifts with
    // the plain view and is pinned with it: 'A' holds row 0, 'B' lands below.
    assert_eq!(terminal.scroll_offset, 2);
    assert_eq!(after.cells()[0][0].character, 'A');
    assert_eq!(after.cells()[1][0].character, 'B');
}

#[test]
fn projected_selection_entrypoints_match_legacy_geometry_and_copy_bytes() {
    fn populated() -> TerminalState {
        let mut terminal = TerminalState::new(8, 3);
        terminal.process_input(b"one\r\ntwo\r\nthree\r\nfour");
        terminal.scroll(1);
        terminal
    }

    let mut legacy = populated();
    legacy.start_selection((0, 1));
    legacy.update_selection((2, 3));

    let mut projected = populated();
    let viewport = projected.projected_viewport(HistoryProjection::identity(), true);
    projected.start_selection_projected(&viewport, (0, 1));
    projected.update_selection_projected(&viewport, (2, 3));

    assert_eq!(projected.selection, legacy.selection);
    assert_eq!(projected.copy_selection(), legacy.copy_selection());
    for row in 0..viewport.rows() {
        assert_eq!(
            projected.row_selection_cols_projected(&viewport, row),
            legacy.row_selection_cols(row),
            "selection highlight row {row}"
        );
    }

    let mut legacy_word = populated();
    legacy_word.select_word_at(1, 1);
    let mut projected_word = populated();
    let word_view = projected_word.projected_viewport(HistoryProjection::identity(), true);
    projected_word.select_word_at_projected(&word_view, 1, 1);
    assert_eq!(projected_word.selection, legacy_word.selection);
    assert_eq!(
        projected_word.copy_selection(),
        legacy_word.copy_selection()
    );

    let mut legacy_line = populated();
    legacy_line.select_line_at(1);
    let mut projected_line = populated();
    let line_view = projected_line.projected_viewport(HistoryProjection::identity(), true);
    projected_line.select_line_at_projected(&line_view, 1);
    assert_eq!(projected_line.selection, legacy_line.selection);
    assert_eq!(
        projected_line.copy_selection(),
        legacy_line.copy_selection()
    );
}

#[test]
fn projected_legacy_metrics_preserve_mouse_scrollbar_cursor_and_kitty_coordinates() {
    let mut terminal = TerminalState::new(5, 3);
    terminal.process_input(b"zero\r\none\r\ntwo\r\nthree");
    terminal.scroll(1);
    let cursor = terminal.get_cursor_pos();
    let history_len = terminal.scrollback_len();
    let scroll_offset = terminal.scroll_offset;
    let viewport = terminal.projected_viewport(HistoryProjection::identity(), true);

    assert_eq!(viewport.cursor(), DisplayPoint::new(cursor.0, cursor.1));
    assert_eq!(viewport.history_len(), history_len);
    assert_eq!(viewport.scroll_offset(), scroll_offset);
    assert_eq!(viewport.total_lines(), history_len + viewport.rows());
    assert_eq!(
        viewport.application_cell(DisplayPoint::new(2, 4)),
        Some((2, 4))
    );
    assert_eq!(viewport.application_cell(DisplayPoint::new(3, 0)), None);
    assert_eq!(viewport.kitty_viewport_row(-1), -1 + scroll_offset as i64);
}

#[test]
fn raw_row_identity_follows_local_scroll_moves_and_drops_removed_rows() {
    let mut terminal = TerminalState::new(4, 4);
    let original: Vec<_> = (0..4)
        .map(|row| terminal.vt.screen.grid.row_id(row))
        .collect();

    terminal.scroll_region_up(1, 3);
    assert_eq!(terminal.vt.screen.grid.row_id(0), original[0]);
    assert_eq!(terminal.vt.screen.grid.row_id(1), original[2]);
    assert_eq!(terminal.vt.screen.grid.row_id(2), original[3]);
    let fresh_bottom = terminal.vt.screen.grid.row_id(3);
    assert!(!original.contains(&fresh_bottom));

    let viewport = terminal.projected_viewport(HistoryProjection::identity(), true);
    assert_eq!(
        viewport.display_point_for(RawCellAnchor {
            row_id: original[2],
            column: 0,
        }),
        Some(DisplayPoint::new(1, 0))
    );
    assert_eq!(
        viewport.display_point_for(RawCellAnchor {
            row_id: original[1],
            column: 0,
        }),
        None
    );

    terminal.scroll_region_down(1, 3);
    assert_eq!(terminal.vt.screen.grid.row_id(2), original[2]);
    assert_eq!(terminal.vt.screen.grid.row_id(3), original[3]);
    let fresh_top = terminal.vt.screen.grid.row_id(1);
    assert!(!original.contains(&fresh_top));
    assert_ne!(fresh_top, fresh_bottom);

    // Display order is now [old0, fresh-high-id, old2, old3], so reverse
    // lookup must use the separately raw-sorted index rather than assuming
    // monotonic allocation implies monotonic display order.
    let viewport = terminal.projected_viewport(HistoryProjection::identity(), true);
    for (row, row_id) in [original[0], fresh_top, original[2], original[3]]
        .into_iter()
        .enumerate()
    {
        let display = DisplayPoint::new(row, 0);
        let raw = RawCellAnchor { row_id, column: 0 };
        assert_eq!(viewport.raw_anchor_at(display), Some(raw));
        assert_eq!(viewport.display_point_for(raw), Some(display));
    }
}

#[test]
fn raw_row_identity_tracks_csi_insert_and_delete_lines() {
    let mut insert = TerminalState::new(4, 4);
    let original: Vec<_> = (0..4)
        .map(|row| insert.vt.screen.grid.row_id(row))
        .collect();
    insert.process_input(b"\x1b[2;1H\x1b[2L");
    assert_eq!(insert.vt.screen.grid.row_id(0), original[0]);
    assert_eq!(insert.vt.screen.grid.row_id(3), original[1]);
    assert!(!original.contains(&insert.vt.screen.grid.row_id(1)));
    assert!(!original.contains(&insert.vt.screen.grid.row_id(2)));
    assert_ne!(
        insert.vt.screen.grid.row_id(1),
        insert.vt.screen.grid.row_id(2)
    );

    let mut delete = TerminalState::new(4, 4);
    let original: Vec<_> = (0..4)
        .map(|row| delete.vt.screen.grid.row_id(row))
        .collect();
    delete.process_input(b"\x1b[2;1H\x1b[2M");
    assert_eq!(delete.vt.screen.grid.row_id(0), original[0]);
    assert_eq!(delete.vt.screen.grid.row_id(1), original[3]);
    assert!(!original.contains(&delete.vt.screen.grid.row_id(2)));
    assert!(!original.contains(&delete.vt.screen.grid.row_id(3)));
    assert_ne!(
        delete.vt.screen.grid.row_id(2),
        delete.vt.screen.grid.row_id(3)
    );
}

#[test]
fn full_scroll_transfers_identity_but_archive_snapshot_duplicates_it() {
    let mut terminal = TerminalState::new(6, 3);
    terminal.vt.screen.grid[0][0].character = 'A';
    terminal.vt.screen.grid[1][0].character = 'B';
    let first = terminal.vt.screen.grid.row_id(0);
    let second = terminal.vt.screen.grid.row_id(1);
    terminal.vt.screen.cursor_row = 2;
    terminal.scroll_region_up(0, 2);

    assert_eq!(terminal.scrollback.back().unwrap().raw_row_id(), first);
    assert_eq!(terminal.vt.screen.grid.row_id(0), second);
    assert!(
        !terminal.vt.screen.grid.row_id(2).is_tracked()
            || terminal.vt.screen.grid.row_id(2) != first
    );

    let live_source = terminal.vt.screen.grid.row_id(0);
    terminal.archive_visible_screen_to_scrollback_with_options(false, false);
    let snapshot = terminal.scrollback.back().unwrap().raw_row_id();
    assert!(snapshot.is_tracked());
    assert_ne!(snapshot, live_source);
    assert_eq!(terminal.vt.screen.grid.row_id(0), live_source);
}

#[test]
fn resize_retains_surviving_row_ids_and_allocates_only_new_rows() {
    let mut terminal = TerminalState::new(4, 2);
    let retained: Vec<_> = (0..2)
        .map(|row| terminal.vt.screen.grid.row_id(row))
        .collect();
    terminal.on_resize(7, 4);

    assert_eq!(terminal.vt.screen.grid.row_id(0), retained[0]);
    assert_eq!(terminal.vt.screen.grid.row_id(1), retained[1]);
    assert!(!retained.contains(&terminal.vt.screen.grid.row_id(2)));
    assert!(!retained.contains(&terminal.vt.screen.grid.row_id(3)));
    assert_ne!(
        terminal.vt.screen.grid.row_id(2),
        terminal.vt.screen.grid.row_id(3)
    );

    let dropped = terminal.vt.screen.grid.row_id(3);
    terminal.vt.screen.cursor_row = 0;
    terminal.on_resize(7, 3);
    let viewport = terminal.projected_viewport(HistoryProjection::identity(), true);
    assert_eq!(
        viewport.display_point_for(RawCellAnchor {
            row_id: dropped,
            column: 0,
        }),
        None
    );
}

#[test]
fn alternate_screen_swap_preserves_each_grids_row_identity() {
    let mut terminal = TerminalState::new(4, 2);
    let primary: Vec<_> = (0..2)
        .map(|row| terminal.vt.screen.grid.row_id(row))
        .collect();
    let hidden_alt: Vec<_> = (0..2)
        .map(|row| terminal.vt.screen.alt_grid.row_id(row))
        .collect();

    terminal.process_input(b"\x1b[?1049h");
    assert_eq!(terminal.vt.screen.grid.row_ids(), hidden_alt);
    terminal.process_input(b"\x1b[?1049l");
    assert_eq!(terminal.vt.screen.grid.row_ids(), primary);
}

#[test]
fn projection_key_distinguishes_primary_and_alt_even_when_both_bypass() {
    let mut terminal = TerminalState::new(4, 2);
    terminal.process_input(b"primary");
    let primary = terminal.projected_viewport(HistoryProjection::identity(), false);
    assert!(!primary.key().alt_screen);

    terminal.process_input(b"\x1b[?47hALT");
    let alternate = terminal.projected_viewport(HistoryProjection::identity(), false);
    assert!(alternate.key().alt_screen);
    assert_ne!(alternate.key(), primary.key());
    assert!(!std::sync::Arc::ptr_eq(
        &alternate.cells_arc(),
        &primary.cells_arc()
    ));

    terminal.process_input(b"\x1b[?47l");
    let restored = terminal.projected_viewport(HistoryProjection::identity(), false);
    assert!(!restored.key().alt_screen);
    assert_ne!(restored.key(), primary.key());
    assert_eq!(restored.cells()[0][0].character, 'p');
}

#[test]
fn raw_row_allocator_exhaustion_never_reuses_zero_or_a_prior_id() {
    let mut terminal = TerminalState::new(2, 2);
    terminal.next_raw_row_id = u64::MAX;

    let last = terminal.fresh_raw_row_id();
    let exhausted = terminal.fresh_raw_row_id();
    let still_exhausted = terminal.fresh_raw_row_id();

    assert_eq!(last.get(), Some(u64::MAX));
    assert_eq!(exhausted, RawRowId::UNTRACKED);
    assert_eq!(still_exhausted, RawRowId::UNTRACKED);
    assert_eq!(terminal.next_raw_row_id, 0);
}

#[test]
fn hard_reset_does_not_retarget_origins_into_replacement_rows() {
    let mut terminal = TerminalState::new(3, 2);
    let stale = terminal.vt.screen.grid.row_id(0);
    terminal.hard_reset();
    let viewport = terminal.projected_viewport(HistoryProjection::identity(), true);

    assert_ne!(terminal.vt.screen.grid.row_id(0), stale);
    assert_eq!(
        viewport.display_point_for(RawCellAnchor {
            row_id: stale,
            column: 0,
        }),
        None
    );
}

#[test]
fn appending_scrollback_invalidates_a_cached_historical_viewport() {
    fn tagged_line(tag: char) -> ScrollbackLine {
        let mut cells = vec![TerminalCell::default(); 4];
        cells[0].character = tag;
        ScrollbackLine::compress(&cells, false)
    }

    let mut terminal = TerminalState::new(4, 2);
    terminal.push_scrollback_compressed(tagged_line('A'));
    terminal.push_scrollback_compressed(tagged_line('B'));
    terminal.scroll_offset = 1;

    let before = terminal.get_visible_cells();
    assert_eq!(before[0][0].character, 'B');

    // Keep grid_version unchanged: only explicit scrollback cache invalidation
    // can make the newly appended tail visible here.
    let version = terminal.grid_version;
    terminal.push_scrollback_compressed(tagged_line('C'));
    assert_eq!(terminal.grid_version, version);
    let after = terminal.get_visible_cells();

    assert!(!std::sync::Arc::ptr_eq(&before, &after));
    // The push pins the viewport, so the row being read stays where it was and
    // the new line appears below it. Before the pin this asserted 'C' at row 0
    // — the reader's text sliding off the top is exactly the bug.
    assert_eq!(terminal.scroll_offset, 2);
    assert_eq!(after[0][0].character, 'B');
    assert_eq!(after[1][0].character, 'C');
}

#[test]
fn dec_1049_preserves_the_global_scroll_region_in_both_directions() {
    let mut terminal = TerminalState::new(20, 10);
    terminal.process_input(b"\x1b[3;7r");
    assert_eq!(
        (
            terminal.vt.screen.scroll_region_top,
            terminal.vt.screen.scroll_region_bottom
        ),
        (2, 6)
    );

    terminal.process_input(b"\x1b[?1049h");
    assert_eq!(
        (
            terminal.vt.screen.scroll_region_top,
            terminal.vt.screen.scroll_region_bottom
        ),
        (2, 6)
    );

    terminal.process_input(b"\x1b[2;4r");
    terminal.process_input(b"\x1b[?1049l");
    assert_eq!(
        (
            terminal.vt.screen.scroll_region_top,
            terminal.vt.screen.scroll_region_bottom
        ),
        (1, 3)
    );
}

#[test]
fn leaving_the_alt_screen_restores_the_shells_sgr_rather_than_clearing_it() {
    let mut terminal = TerminalState::new(20, 4);
    // The shell sets red before launching a fullscreen app.
    terminal.process_input(b"\x1b[31m");
    let shell_fg = terminal.vt.screen.current_fg;

    terminal.process_input(b"\x1b[?1049h\x1b[44m\x1b[1m");
    terminal.process_input(b"\x1b[?1049l");

    assert_eq!(terminal.vt.screen.current_fg, shell_fg);
    assert_eq!(terminal.vt.screen.current_bg, Color::Default);
    assert_eq!(terminal.vt.screen.current_flags, StyleFlags::default());
}

/// A resize is a window drag, a pane split or a font change — never a request
/// to leave the history the reader is in. The shrink path deliberately pins the
/// offset as it evicts rows; the tail of on_resize used to throw that away.
#[test]
fn resize_does_not_yank_a_scrolled_back_reader_to_the_live_bottom() {
    fn tagged_line(tag: char) -> ScrollbackLine {
        let mut cells = vec![TerminalCell::default(); 8];
        cells[0].character = tag;
        ScrollbackLine::compress(&cells, false)
    }

    let mut terminal = TerminalState::new(8, 6);
    for tag in ['A', 'B', 'C', 'D', 'E'] {
        terminal.push_scrollback_compressed(tagged_line(tag));
    }
    terminal.scroll_offset = 3;

    // A width-only change must not move the reader at all.
    terminal.on_resize(12, 6);
    assert_eq!(terminal.scroll_offset, 3);

    // Growing taller must not either.
    terminal.on_resize(12, 8);
    assert_eq!(terminal.scroll_offset, 3);
}

/// XTWINOPS was dropped entirely: `CSI 18 t` is how several TUIs and image
/// protocols size themselves when they cannot ioctl the pty, and the
/// `CSI 22 t` / `CSI 23 t` push-pop is how shells and tmux annotate the title
/// around a command. frost answers both; these pin ember to the same.
#[test]
fn xtwinops_reports_the_text_area_in_characters() {
    let mut terminal = TerminalState::new(97, 31);

    terminal.process_input(b"\x1b[18t");

    assert_eq!(terminal.output_buffer.as_slice(), b"\x1b[8;31;97t");
}

#[test]
fn xtwinops_reports_window_state_and_position() {
    let mut terminal = TerminalState::new(20, 4);

    terminal.process_input(b"\x1b[11t\x1b[13t");

    assert_eq!(terminal.output_buffer.as_slice(), b"\x1b[1t\x1b[3;0;0t");
}

#[test]
fn xtwinops_matches_frozen_ember_reply_order_at_every_split() {
    let input = b"\x1b]0;before\x07\x1b[22;1t\x1b[11t\x1b[?14t\x1b[14$t\
                  \x1b[8;40;120t\x1b[13t\x1b[14;999t\x1b[5n\x1b[16t\
                  \x1b]0;after\x07\x1b[23t\x1b[20t\x1b[18t\x1b[21t\x1b[19t";
    let expected = b"\x1b[1t\x1b[3;0;0t\x1b[4;65;72t\x1b[0n\x1b[6;13;9t\
                     \x1b]Lbefore\x1b\\\x1b[8;5;8t\x1b]lafter\x1b\\\x1b[9;5;8t";
    for split in 0..=input.len() {
        let mut terminal = TerminalState::new(8, 5);
        terminal.kitty_graphics.set_cell_size_pixels(9, 13);
        terminal.process_input(&input[..split]);
        terminal.process_input(&input[split..]);
        assert_eq!(terminal.output_buffer.as_slice(), expected, "split {split}");
        assert_eq!(terminal.titles.icon_title, "before");
        assert_eq!(terminal.titles.window_title, "after");
        assert!(terminal.titles.title_stack.is_empty());
    }
}

#[test]
fn jvide_tui_title_and_focus_survive_shell_handoff() {
    let mut terminal = TerminalState::new(40, 4);
    terminal.set_host_window_focused(true);
    // Replay Vim's paired saves and a :! command that changes OSC 2.
    terminal.process_input(b"\x1b]0;shell\x07\x1b[?1049h\x1b[22;2t\x1b[?1004h\x1b[22;2t");
    assert_eq!(terminal.get_output(), b"\x1b[I");
    for title in [
        "JVide [W] · 测试.rs",
        "JVide [E] · 测试.rs",
        "JVide [E+] · 测试.rs",
        "JVide [E*] · 测试.rs",
        "JVide [W+] · 测试.rs",
        "JVide [W*] · 测试.rs",
        "JVide [SH]",
        "JVide [SH*]",
    ] {
        for byte in format!("\x1b]2;{title}\x07").as_bytes() {
            terminal.process_input(std::slice::from_ref(byte));
        }
        assert_eq!(terminal.titles.window_title, title);
    }
    let dirty = "\x1b]2;JVide [+] · 测试.rs\x07".as_bytes();
    for byte in dirty {
        terminal.process_input(std::slice::from_ref(byte));
    }
    assert_eq!(terminal.titles.window_title, "JVide [+] · 测试.rs");
    terminal.set_host_window_focused(false);
    terminal.process_input(b"\x1b[?1004l\x1b[23;2t\x1b[?1049l");
    assert_eq!(terminal.titles.window_title, "shell");
    terminal.process_input(b"\x1b]2;child\x07\x1b[?1049h\x1b[22;2t\x1b[?1004h");
    terminal.set_host_window_focused(true);
    terminal.process_input(dirty);
    assert_eq!(terminal.get_output(), b"\x1b[O\x1b[I");
    assert_eq!(terminal.titles.window_title, "JVide [+] · 测试.rs");
    terminal.process_input(b"\x1b[23;2t\x1b[?1004l\x1b[23;2t\x1b[?1049l");
    assert_eq!(terminal.titles.window_title, "shell");
    assert_eq!(terminal.titles.icon_title, "shell");
    assert!(terminal.titles.title_stack.is_empty());
    terminal.set_host_window_focused(false);
    assert!(terminal.get_output().is_empty());
}

#[test]
fn xtwinops_pushes_and_pops_the_title() {
    let mut terminal = TerminalState::new(20, 4);
    terminal.process_input(b"\x1b]2;before\x07");

    terminal.process_input(b"\x1b[22;0t");
    terminal.process_input(b"\x1b]2;during a command\x07");
    assert_eq!(terminal.titles.window_title, "during a command");

    terminal.process_input(b"\x1b[23;0t");
    assert_eq!(terminal.titles.window_title, "before");
}

/// OSC 0 sets both titles, 1 the icon title, 2 the window title — which is what
/// makes ops 20/21 and the stack meaningful.
#[test]
fn osc_title_commands_address_the_two_titles_separately() {
    let mut terminal = TerminalState::new(20, 4);

    terminal.process_input(b"\x1b]0;both\x07");
    assert_eq!(terminal.titles.window_title, "both");
    assert_eq!(terminal.titles.icon_title, "both");

    terminal.process_input(b"\x1b]1;icon only\x07");
    assert_eq!(terminal.titles.window_title, "both");
    assert_eq!(terminal.titles.icon_title, "icon only");

    terminal.process_input(b"\x1b]2;window only\x07");
    assert_eq!(terminal.titles.window_title, "window only");
    assert_eq!(terminal.titles.icon_title, "icon only");
}

/// A title report goes back out to the PTY, so it must not carry anything that
/// could close the reply's own framing or reorder it.
#[test]
fn a_reported_title_cannot_break_its_own_framing() {
    let mut terminal = TerminalState::new(20, 4);
    terminal.process_input(b"\x1b]2;ok\x07");
    terminal.titles.window_title.push('\u{202e}');
    terminal.titles.window_title.push('\u{7}');

    terminal.process_input(b"\x1b[21t");

    assert_eq!(terminal.output_buffer.as_slice(), b"\x1b]lok\x1b\\");
}

/// The stack is depth-capped, so a program that only ever pushes cannot grow it
/// without bound.
#[test]
fn the_title_stack_is_depth_capped() {
    let mut terminal = TerminalState::new(20, 4);
    for i in 0..(MAX_TITLE_STACK_DEPTH * 3) {
        terminal.process_input(format!("\x1b]2;t{i}\x07").as_bytes());
        terminal.process_input(b"\x1b[22;0t");
    }

    // Popping more than the cap must not panic and must not restore garbage.
    for _ in 0..(MAX_TITLE_STACK_DEPTH * 3) {
        terminal.process_input(b"\x1b[23;0t");
    }
    assert!(terminal.titles.window_title.starts_with('t'));
}

/// `CSI 5 n` is the standard liveness probe. Answering nothing makes the caller
/// wait out its own timeout; frost answers it, and these two must agree.
#[test]
fn dsr_5_reports_the_terminal_as_ok() {
    let mut terminal = TerminalState::new(20, 4);

    terminal.process_input(b"\x1b[5n");

    assert_eq!(terminal.output_buffer.as_slice(), b"\x1b[0n");
}

#[test]
fn dsr_6_still_reports_the_cursor_position() {
    let mut terminal = TerminalState::new(20, 4);
    terminal.process_input(b"\x1b[2;3H");

    terminal.process_input(b"\x1b[6n");

    assert_eq!(terminal.output_buffer.as_slice(), b"\x1b[2;3R");
}

#[test]
fn cpr_counts_from_the_origin_and_reports_a_pending_wrap() {
    let mut terminal = TerminalState::new(4, 6);
    terminal.process_input(b"\x1b[3;5r\x1b[?6h\x1b[6n");
    assert_eq!(terminal.get_output(), b"\x1b[1;1R");

    let mut wrapped = TerminalState::new(4, 2);
    wrapped.process_input(b"abcd\x1b[6n");
    assert_eq!(
        wrapped.get_output(),
        b"\x1b[1;5R",
        "a wrap pending on the last column reports one past the width"
    );
    wrapped.process_input(b"\x1b[?6n");
    assert_eq!(wrapped.get_output(), b"\x1b[?1;5R");
}

/// terminfo hands every child `rep`, `cht` and `cbt` for the TERM we set, so a
/// dispatch that drops CSI b / CSI I / CSI Z renders runs, tab jumps and
/// back-tabs wrong. frost implements all three; these pin ember to the same.
#[test]
fn rep_repeats_the_last_graphic_character() {
    let mut terminal = TerminalState::new(10, 2);

    // What ncurses actually emits for a 5-wide rule: the glyph, then CSI 4 b.
    terminal.process_input(b"-\x1b[4b");

    let row: String = terminal.get_visible_cells()[0][..5]
        .iter()
        .map(|cell| cell.character)
        .collect();
    assert_eq!(row, "-----");
}

#[test]
fn rep_without_a_preceding_glyph_is_ignored() {
    let mut terminal = TerminalState::new(10, 2);

    terminal.process_input(b"\x1b[4b");

    assert_eq!(terminal.vt.screen.cursor_col, 0);
    assert_eq!(terminal.get_visible_cells()[0][0].character, ' ');
}

#[test]
fn cht_and_cbt_walk_the_tab_stops() {
    let mut terminal = TerminalState::new(40, 2);

    // Default stops every 8 columns.
    terminal.process_input(b"\x1b[3I");
    assert_eq!(terminal.vt.screen.cursor_col, 24);

    terminal.process_input(b"\x1b[2Z");
    assert_eq!(terminal.vt.screen.cursor_col, 8);

    // Back-tab saturates at column 0 rather than wrapping.
    terminal.process_input(b"\x1b[9Z");
    assert_eq!(terminal.vt.screen.cursor_col, 0);
}

/// While the user reads history, streaming output must not walk the viewport
/// back toward the live tail. `scroll_offset` is a distance from the bottom of
/// scrollback, so a stationary offset means a moving view: one row per line of
/// output. frost pinned this in 231f823; this is the same guarantee for ember.
#[test]
fn scrollback_viewport_is_pinned_when_new_output_arrives() {
    fn tagged_line(tag: char) -> ScrollbackLine {
        let mut cells = vec![TerminalCell::default(); 4];
        cells[0].character = tag;
        ScrollbackLine::compress(&cells, false)
    }

    let mut terminal = TerminalState::new(4, 2);
    for tag in ['A', 'B', 'C', 'D'] {
        terminal.push_scrollback_compressed(tagged_line(tag));
    }
    terminal.scroll_offset = 3;
    let top_before = terminal.get_visible_cells()[0][0].character;
    assert_eq!(top_before, 'B');

    for tag in ['E', 'F', 'G'] {
        terminal.push_scrollback_compressed(tagged_line(tag));
    }

    assert_eq!(terminal.scroll_offset, 6);
    assert_eq!(terminal.get_visible_cells()[0][0].character, top_before);
}

/// A reader sitting at the live tail must keep following it — the pin applies
/// only while scrolled back.
#[test]
fn a_viewport_at_the_live_tail_is_not_pinned() {
    fn tagged_line(tag: char) -> ScrollbackLine {
        let mut cells = vec![TerminalCell::default(); 4];
        cells[0].character = tag;
        ScrollbackLine::compress(&cells, false)
    }

    let mut terminal = TerminalState::new(4, 2);
    terminal.push_scrollback_compressed(tagged_line('A'));
    assert_eq!(terminal.scroll_offset, 0);

    terminal.push_scrollback_compressed(tagged_line('B'));

    assert_eq!(terminal.scroll_offset, 0);
}

#[test]
fn shrinking_scrollback_invalidates_both_historical_view_caches() {
    fn tagged_line(tag: char) -> ScrollbackLine {
        let mut cells = vec![TerminalCell::default(); 4];
        cells[0].character = tag;
        ScrollbackLine::compress(&cells, false)
    }

    let mut terminal = TerminalState::new(4, 2);
    for tag in ['A', 'B', 'C'] {
        terminal.push_scrollback_compressed(tagged_line(tag));
    }
    terminal.scroll_offset = 1;
    let before = terminal.get_visible_cells();
    let _ = terminal.viewport_buffer_mapping_is_exact();
    assert!(terminal.visible_cells_cache.is_some());
    assert!(terminal.viewport_mapping_exact_cache.get().is_some());

    terminal.set_max_scrollback(2);

    assert!(terminal.visible_cells_cache.is_none());
    assert!(terminal.viewport_mapping_exact_cache.get().is_none());
    let after = terminal.get_visible_cells();
    assert!(!std::sync::Arc::ptr_eq(&before, &after));
    assert_eq!(terminal.scrollback_len(), 2);
    assert_eq!(after[0][0].character, 'C');
}

#[test]
fn visible_cells_keep_rectangular_shape_after_resize_with_scrollback() {
    let mut terminal = TerminalState::new(4, 2);
    terminal.vt.screen.grid.get_mut(0, 0).character = 'A';
    terminal.vt.screen.grid.get_mut(1, 0).character = 'B';
    terminal.vt.screen.cursor_row = 1;

    terminal.process_input(b"\n");
    terminal.on_resize(5, 2);
    terminal.scroll(1);

    let visible = terminal.get_visible_cells();

    assert_eq!(visible.len(), 2);
    assert!(visible.iter().all(|row| row.len() == 5));
    assert_eq!(visible[0][0].character, 'A');
    assert_eq!(visible[0][4].character, ' ');
}

#[test]
fn resize_invalidates_an_already_populated_visible_cells_cache() {
    let mut terminal = TerminalState::new(4, 2);
    terminal.process_input(b"abcd");
    let cached = terminal.get_visible_cells();
    assert_eq!(cached.len(), 2);
    assert!(cached.iter().all(|row| row.len() == 4));
    let version_before = terminal.get_grid_version();

    terminal.on_resize(6, 3);
    let resized = terminal.get_visible_cells();

    assert!(terminal.get_grid_version() > version_before);
    assert_eq!(resized.len(), 3);
    assert!(resized.iter().all(|row| row.len() == 6));
    assert_eq!(resized[0][0].character, 'a');
}

#[test]
fn viewport_mapping_exactness_is_recomputed_when_height_changes() {
    let mut terminal = TerminalState::new(4, 2);
    let line = vec![TerminalCell::default(); 4];
    for index in 0..5 {
        terminal
            .scrollback
            .push_back(ScrollbackLine::compress(&line, index == 0));
    }
    terminal.total_lines_scrolled = 5;
    terminal.scroll_offset = 1;
    assert!(terminal.viewport_buffer_mapping_is_exact());

    terminal.on_resize(4, 4);
    terminal.scroll_offset = 1;
    assert!(!terminal.viewport_buffer_mapping_is_exact());
}

#[test]
fn cursor_is_hidden_while_viewing_scrollback() {
    let mut terminal = TerminalState::new(4, 2);
    terminal.vt.screen.grid.get_mut(0, 0).character = 'A';
    terminal.vt.screen.grid.get_mut(1, 0).character = 'B';
    terminal.vt.screen.cursor_row = 1;

    terminal.process_input(b"\n");

    assert!(terminal.is_cursor_visible());

    terminal.scroll(1);

    assert!(!terminal.is_cursor_visible());
}

#[test]
fn scroll_to_bottom_restores_live_cursor_visibility() {
    let mut terminal = TerminalState::new(4, 2);
    terminal.vt.screen.grid.get_mut(0, 0).character = 'A';
    terminal.vt.screen.grid.get_mut(1, 0).character = 'B';
    terminal.vt.screen.cursor_row = 1;

    terminal.process_input(b"\n");
    terminal.scroll(1);
    terminal.scroll_to_bottom();

    assert_eq!(terminal.scroll_offset, 0);
    assert!(terminal.is_cursor_visible());
}

#[test]
fn sgr_39_and_49_restore_default_colors() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"\x1b[36;44mA\x1b[39;49mB");

    let first = &terminal.vt.screen.grid[0][0];
    let second = &terminal.vt.screen.grid[0][1];

    assert_eq!(first.foreground, Color::Cyan);
    assert_eq!(first.background, Color::Blue);
    assert_eq!(second.foreground, Color::Default);
    assert_eq!(second.background, Color::Default);
}

#[test]
fn cleared_cells_keep_active_background() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"\x1b[44mAB\x1b[1;1H\x1b[K");

    assert_eq!(terminal.vt.screen.grid[0][0].background, Color::Blue);
    assert_eq!(terminal.vt.screen.grid[0][1].background, Color::Blue);
}

#[test]
fn empty_sgr_sequence_resets_attributes() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"\x1b[7;36;44mA\x1b[mB");

    let first = &terminal.vt.screen.grid[0][0];
    let second = &terminal.vt.screen.grid[0][1];

    assert!(first.flags.inverse());
    assert_eq!(first.foreground, Color::Cyan);
    assert_eq!(first.background, Color::Blue);

    assert!(!second.flags.inverse());
    assert_eq!(second.foreground, Color::Default);
    assert_eq!(second.background, Color::Default);
}

#[test]
fn split_truecolor_sequence_does_not_leak_text() {
    let mut terminal = TerminalState::new(32, 2);

    terminal.process_input(b"\x1b[38");
    terminal.process_input(b";2;81;175;239msrc");

    assert_eq!(terminal.vt.screen.grid[0][0].character, 's');
    assert_eq!(terminal.vt.screen.grid[0][1].character, 'r');
    assert_eq!(terminal.vt.screen.grid[0][2].character, 'c');
    assert_eq!(
        terminal.vt.screen.grid[0][0].foreground,
        Color::Rgb(81, 175, 239)
    );
}

#[test]
fn sgr_underline_with_semicolon_keeps_following_attr() {
    // `4;1` 是两个独立 SGR(下划线 + 粗体),分号不得被吞。
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1b[4;1mA");
    let cell = &terminal.vt.screen.grid[0][0];
    assert_eq!(cell.flags.underline(), UnderlineStyle::Single);
    assert!(cell.flags.bold(), "粗体不应被下划线吞掉");
}

#[test]
fn sgr_underline_colon_substyle_is_extended() {
    // `4:3` 冒号子参数 = curly 下划线,且不应附带粗体。
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1b[4:3mA");
    let cell = &terminal.vt.screen.grid[0][0];
    assert_eq!(cell.flags.underline(), UnderlineStyle::Curly);
    assert!(!cell.flags.bold());
}

#[test]
fn csi_empty_leading_param_defaults() {
    // `\x1b[;3H` 应定位到第 1 行第 3 列(空字段默认 1)。
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1b[;3HX");
    assert_eq!(terminal.vt.screen.grid[0][2].character, 'X');
}

#[test]
fn ed_clear_screen_does_not_move_cursor() {
    // ED(`\x1b[2J`)不得移动光标。
    let mut terminal = TerminalState::new(8, 3);
    terminal.process_input(b"\x1b[2;3H"); // row2,col3
    terminal.process_input(b"\x1b[2J");
    terminal.process_input(b"X");
    assert_eq!(terminal.vt.screen.grid[1][2].character, 'X');
}

#[test]
fn vpa_and_hpa_position_cursor() {
    let mut terminal = TerminalState::new(8, 4);
    terminal.process_input(b"\x1b[3d"); // VPA -> row 3
    terminal.process_input(b"\x1b[5`"); // HPA -> col 5
    terminal.process_input(b"Z");
    assert_eq!(terminal.vt.screen.grid[2][4].character, 'Z');
}

#[test]
fn cuu_does_not_scroll_at_top_margin() {
    // 在滚动区顶部执行 CUU 不应滚动内容。
    let mut terminal = TerminalState::new(8, 4);
    terminal.process_input(b"\x1b[2;4r"); // 滚动区 2..4
    terminal.process_input(b"\x1b[2;1HABC"); // 在区顶写入
    terminal.process_input(b"\x1b[2;1H\x1b[A"); // 回到区顶再 CUU
                                                // 内容应原地保留,不被向下滚动
    assert_eq!(terminal.vt.screen.grid[1][0].character, 'A');
    assert_eq!(terminal.vt.screen.grid[1][1].character, 'B');
}

#[test]
fn hpr_and_vpr_are_the_relative_cursor_moves() {
    let mut terminal = TerminalState::new(8, 6);
    terminal.process_input(b"\x1b[2;3H\x1b[2a\x1b[3eX");
    assert_eq!(terminal.vt.screen.cursor_row, 4);
    assert_eq!(terminal.vt.screen.cursor_col, 5);
    assert_eq!(terminal.vt.screen.grid[4][4].character, 'X');

    terminal.process_input(b"\x1b[3;5r\x1b[3;1H\x1b[20e");
    assert_eq!(
        terminal.vt.screen.cursor_row, 4,
        "VPR stops at the bottom margin the same way CUD does"
    );
}

#[test]
fn hpb_and_vpb_are_the_relative_cursor_backs() {
    let mut terminal = TerminalState::new(8, 6);
    terminal.process_input(b"\x1b[4;5H\x1b[2j\x1b[2kX");
    assert_eq!(terminal.vt.screen.cursor_row, 1);
    assert_eq!(terminal.vt.screen.cursor_col, 3);
    assert_eq!(terminal.vt.screen.grid[1][2].character, 'X');

    terminal.process_input(b"\x1b[3;5r\x1b[3;1H\x1b[20k");
    assert_eq!(
        terminal.vt.screen.cursor_row, 2,
        "VPB stops at the top margin the same way CUU does"
    );
}

fn protected_erase_fixture() -> TerminalState {
    let mut terminal = TerminalState::new(6, 3);
    for row in 1..=3 {
        terminal
            .process_input(format!("\x1b[{row};1H\x1b[1\"qAB\x1b[0\"qcd\x1b[1\"qEF").as_bytes());
    }
    terminal.process_input(b"\x1b[2;3H\x1b[44m");
    terminal
}

fn assert_erase_rows(terminal: &TerminalState, expected: [&str; 3], sequence: &str) {
    for (row, text) in terminal.vt.screen.grid.iter().zip(expected) {
        assert_eq!(
            row.iter().map(|cell| cell.character).collect::<String>(),
            text,
            "{sequence:?}"
        );
        for cell in row.iter().filter(|cell| cell.character == ' ') {
            assert_eq!(cell.background, Color::Blue, "{sequence:?}");
            assert!(!cell.flags.protected(), "erased blanks must be unprotected");
            assert_eq!(cell.hyperlink_id, HyperlinkId::NONE);
        }
    }
    assert_eq!(
        (terminal.vt.screen.cursor_row, terminal.vt.screen.cursor_col),
        (1, 2)
    );
    assert!(terminal.vt.screen.current_flags.protected());
}

#[test]
fn decsca_does_not_protect_cells_from_ordinary_ed_el_or_ech() {
    for (sequence, expected) in [
        ("\x1b[J", ["ABcdEF", "AB    ", "      "]),
        ("\x1b[1J", ["      ", "   dEF", "ABcdEF"]),
        ("\x1b[2J", ["      ", "      ", "      "]),
        ("\x1b[K", ["ABcdEF", "AB    ", "ABcdEF"]),
        ("\x1b[1K", ["ABcdEF", "   dEF", "ABcdEF"]),
        ("\x1b[2K", ["ABcdEF", "      ", "ABcdEF"]),
        ("\x1b[2X", ["ABcdEF", "AB  EF", "ABcdEF"]),
        ("\x1b[4X", ["ABcdEF", "AB    ", "ABcdEF"]),
    ] {
        let mut terminal = protected_erase_fixture();
        terminal.process_input(sequence.as_bytes());
        assert_erase_rows(&terminal, expected, sequence);
    }
}

#[test]
fn decsca_protects_cells_only_from_selective_ed_and_el() {
    for (sequence, expected) in [
        ("\x1b[?J", ["ABcdEF", "AB  EF", "AB  EF"]),
        ("\x1b[?1J", ["AB  EF", "AB dEF", "ABcdEF"]),
        ("\x1b[?2J", ["AB  EF", "AB  EF", "AB  EF"]),
        ("\x1b[?K", ["ABcdEF", "AB  EF", "ABcdEF"]),
        ("\x1b[?1K", ["ABcdEF", "AB dEF", "ABcdEF"]),
        ("\x1b[?2K", ["ABcdEF", "AB  EF", "ABcdEF"]),
    ] {
        let mut terminal = protected_erase_fixture();
        terminal.process_input(sequence.as_bytes());
        assert_erase_rows(&terminal, expected, sequence);
        assert!(terminal.scrollback.is_empty(), "{sequence:?}");
        assert_eq!(terminal.total_lines_scrolled, 0);
    }
}

#[test]
fn decsca_survives_sgr_reset_but_resets_on_decstr() {
    for sgr in ["\x1b[m", "\x1b[0m", "\x1b[0;31m"] {
        let mut terminal = TerminalState::new(8, 2);
        terminal.process_input(b"\x1b[1\"q\x1b[1;44m");
        terminal.process_input(sgr.as_bytes());
        terminal.process_input(b"A\x1bP$q\"q\x1b\\");
        assert!(terminal.vt.screen.grid[0][0].flags.protected(), "{sgr:?}");
        assert!(!terminal.vt.screen.grid[0][0].flags.bold());
        assert_eq!(terminal.vt.screen.grid[0][0].background, Color::Default);
        assert_eq!(terminal.get_output(), b"\x1bP1$r1\"q\x1b\\");
        terminal.process_input(b"\x1b[!pB");
        assert!(!terminal.vt.screen.grid[0][1].flags.protected());
        assert!(!terminal.vt.screen.current_flags.protected());
    }
}

#[test]
fn decsca_valid_parameters_and_saved_cursor_control_protection() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1b[1\"q\x1b[99\"qA\x1b7\x1b[2\"qB\x1b8C");
    assert!(
        terminal.vt.screen.grid[0][0].flags.protected(),
        "unknown Ps must be ignored"
    );
    assert!(
        terminal.vt.screen.grid[0][1].flags.protected(),
        "DECRC restores DECSCA"
    );
    terminal.process_input(b"\x1b[0\"qD\x1b[1\"qE\x1b[\"qF\x1b[1\"qG\x1b[2\"qH");
    for col in [2, 4, 6] {
        assert!(!terminal.vt.screen.grid[0][col].flags.protected());
    }
    for col in [3, 5] {
        assert!(terminal.vt.screen.grid[0][col].flags.protected());
    }
    terminal.process_input(b"\x1b[1\"q\x1bc");
    assert!(
        !terminal.vt.screen.current_flags.protected(),
        "RIS resets DECSCA"
    );
}

#[test]
fn selective_erase_keeps_protected_wide_pairs_at_both_boundaries() {
    for sequence in ["\x1b[1;2H\x1b[?K", "\x1b[1;1H\x1b[?1K", "\x1b[?2J"] {
        let mut terminal = TerminalState::new(8, 2);
        terminal.process_input("\x1b[1\"q界\x1b[0\"q文Z".as_bytes());
        assert!(terminal.vt.screen.grid[0][1].flags.protected());
        terminal.process_input(sequence.as_bytes());
        assert_eq!(
            terminal.vt.screen.grid[0][0].character, '界',
            "{sequence:?}"
        );
        assert!(terminal.vt.screen.grid[0][0].flags.wide());
        assert!(terminal.vt.screen.grid[0][1].flags.wide_continuation());
        if sequence != "\x1b[1;1H\x1b[?1K" {
            for cell in &terminal.vt.screen.grid[0][2..=4] {
                assert_eq!(cell.character, ' ');
                assert!(!cell.flags.wide());
                assert!(!cell.flags.wide_continuation());
            }
        }
        terminal.process_input(b"\x1b[1;2H\x1b[X");
        assert_eq!(terminal.vt.screen.grid[0][0].character, ' ');
        assert_eq!(terminal.vt.screen.grid[0][1].character, ' ');
        assert!(!terminal.vt.screen.grid[0][0].flags.wide());
        assert!(!terminal.vt.screen.grid[0][1].flags.wide_continuation());
    }
}

#[test]
fn selective_erase_invalidates_only_erased_finished_output() {
    let mut terminal = TerminalState::new(16, 3);
    terminal.process_input(
        b"\x1b]133;A\x07\x1b]133;C;id=protected\x07\x1b[1\"qOUT\x1b]133;D;0;id=protected\x07\x1b[0\"q\x1b]133;A\x07\x1b]133;C;id=erasable\x07TEXT\x1b]133;D;0;id=erasable\x07",
    );
    let protected = terminal.command_record("protected").unwrap().sequence;
    let erasable = terminal.command_record("erasable").unwrap().sequence;
    let range = terminal.finished_output_range(protected).unwrap();
    assert!(terminal.finished_output_range(erasable).is_some());
    terminal.process_input(b"\x1b[?2J");
    assert_eq!(terminal.finished_output_range(protected), Some(range));
    assert_eq!(terminal.finished_output_range(erasable), None);
    terminal.process_input(b"\x1b[1;1H\x1b[2K");
    assert_eq!(terminal.finished_output_range(protected), None);
}

#[test]
fn selective_erase_does_not_archive_screens_or_remove_graphics() {
    for mode in [
        b"".as_slice(),
        b"\x1b[?2026h",
        b"\x1b[?1049h",
        b"\x1b[?1049h\x1b[?2026h",
    ] {
        let mut terminal = TerminalState::new(8, 3);
        terminal.process_input(mode);
        terminal
            .process_input(b"\x1b[1\"qABC\x1b[0\"qDEF\x1b_Ga=T,i=51,f=32,s=1,v=1;/wAA/w==\x1b\\");
        let placements = terminal.kitty_graphics.get_placements().len();
        assert!(placements > 0);
        terminal.process_input(b"\x1b[?2J");
        assert!(terminal.scrollback.is_empty());
        assert_eq!(terminal.total_lines_scrolled, 0);
        assert_eq!(terminal.kitty_graphics.get_placements().len(), placements);
        assert_eq!(terminal.vt.screen.grid[0][0].character, 'A');
        assert_eq!(terminal.vt.screen.grid[0][3].character, ' ');
    }
}

#[test]
fn erase_ignores_unknown_prefixes_intermediates_and_parameters() {
    for sequence in [
        "\x1b[>2J", "\x1b[>2K", "\x1b[?2X", "\x1b[2$J", "\x1b[2$K", "\x1b[2$X", "\x1b[?9J",
        "\x1b[?9K",
    ] {
        let mut terminal = protected_erase_fixture();
        let before = terminal.vt.screen.grid.to_vec();
        terminal.process_input(sequence.as_bytes());
        assert_cell_grids_equal(&terminal.vt.screen.grid.to_vec(), &before, sequence);
        assert!(terminal.scrollback.is_empty());
    }
}

#[test]
fn selective_erase_is_invariant_under_pty_fragmentation() {
    let data = "\x1b[1\"q界AB\x1b[0\"qcd\x1b[1;2H\x1b[?K\x1b[?2J".as_bytes();
    let mut whole = TerminalState::new(8, 2);
    whole.process_input(data);
    for boundary in 0..=data.len() {
        let mut fragmented = TerminalState::new(8, 2);
        fragmented.process_input(&data[..boundary]);
        fragmented.process_input(&data[boundary..]);
        assert_cell_grids_equal(
            &fragmented.vt.screen.grid.to_vec(),
            &whole.vt.screen.grid.to_vec(),
            &format!("PTY split at {boundary}"),
        );
        assert_eq!(
            fragmented.vt.screen.current_flags,
            whole.vt.screen.current_flags
        );
        assert_eq!(
            (
                fragmented.vt.screen.cursor_row,
                fragmented.vt.screen.cursor_col
            ),
            (whole.vt.screen.cursor_row, whole.vt.screen.cursor_col)
        );
        assert!(fragmented.scrollback.is_empty());
    }
}

#[test]
fn trailing_escape_is_buffered_until_next_chunk() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"\x1b");
    terminal.process_input(b"[31mX");

    assert_eq!(terminal.vt.screen.grid[0][0].character, 'X');
    assert_eq!(terminal.vt.screen.grid[0][0].foreground, Color::Red);
}

#[test]
fn csi_executes_embedded_crlf_and_continues_parsing() {
    let mut terminal = TerminalState::new(16, 3);

    // util-linux `more` can wrap Git's colored output in the middle of an SGR
    // parameter, producing this exact ESC [ 3 CR LF 3 m shape.
    terminal.process_input(b"A\x1b[3\r\n3mB\x1b[mC");

    assert!(terminal.vt.parser.snapshot().pending_escape.is_empty());
    assert_eq!(terminal.vt.screen.cursor_row, 1);
    assert_eq!(terminal.vt.screen.grid[1][0].character, 'B');
    assert_eq!(terminal.vt.screen.grid[1][0].foreground, Color::Yellow);
    assert_eq!(terminal.vt.screen.grid[1][1].character, 'C');
    assert_eq!(terminal.vt.screen.grid[1][1].foreground, Color::Default);
}

#[test]
fn partial_csi_does_not_replay_embedded_linefeed_on_next_chunk() {
    let mut terminal = TerminalState::new(16, 4);

    terminal.process_input(b"\x1b[3\r\n");
    assert_eq!(terminal.vt.screen.cursor_row, 1);
    assert_eq!(terminal.vt.parser.snapshot().pending_escape, b"\x1b[3");

    terminal.process_input(b"3mX");

    assert!(terminal.vt.parser.snapshot().pending_escape.is_empty());
    assert_eq!(terminal.vt.screen.cursor_row, 1);
    assert_eq!(terminal.vt.screen.grid[1][0].character, 'X');
    assert_eq!(terminal.vt.screen.grid[1][0].foreground, Color::Yellow);
}

#[test]
fn dec_special_graphics_charset_maps_line_drawing() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"\x1b(0qx\x0fA");

    assert_eq!(terminal.vt.screen.grid[0][0].character, '─');
    assert_eq!(terminal.vt.screen.grid[0][1].character, '│');
    assert_eq!(terminal.vt.screen.grid[0][2].character, 'A');
}

#[test]
fn decscusr_with_intermediate_space_does_not_leak_text() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"\x1b[0 qX");

    assert_eq!(terminal.vt.screen.grid[0][0].character, 'X');
}

#[test]
fn private_csi_u_sequence_does_not_restore_cursor_or_leak() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"AB");
    terminal.process_input(b"\x1b[?4uC");

    assert_eq!(terminal.vt.screen.grid[0][0].character, 'A');
    assert_eq!(terminal.vt.screen.grid[0][1].character, 'B');
    assert_eq!(terminal.vt.screen.grid[0][2].character, 'C');
}

#[test]
fn csi_with_gt_prefix_is_consumed_without_printing_parameters() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"\x1b[>4;1mZ");

    assert_eq!(terminal.vt.screen.grid[0][0].character, 'Z');
    assert_eq!(terminal.vt.screen.grid[0][1].character, ' ');
}

#[test]
fn dcs_sequence_is_consumed_without_leaking_text() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"\x1bP$q q\x1b\\X");

    assert_eq!(terminal.vt.screen.grid[0][0].character, 'X');
    assert_eq!(terminal.vt.screen.grid[0][1].character, ' ');
}

#[test]
fn decrqss_reports_cursor_style_and_scroll_region() {
    let mut terminal = TerminalState::new(8, 6);
    terminal.process_input(b"\x1b[6 q\x1bP$q q\x1b\\");
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1bP1$r6 q\x1b\\"
    );

    terminal.process_input(b"\x1b[2;4r\x1bP$qr\x1b\\");
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1bP1$r2;4r\x1b\\"
    );

    terminal.process_input(b"\x1bP$qz\x1b\\");
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1bP0$r\x1b\\"
    );

    terminal.process_input(b"\x1bP$q");
    terminal.process_input(b" q\x1b\\");
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1bP1$r6 q\x1b\\"
    );
}

#[test]
fn decrqss_reports_decsca() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1bP$q\"q\x1b\\");
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1bP1$r0\"q\x1b\\"
    );
    terminal.process_input(b"\x1b[1\"q\x1bP$q\"q\x1b\\");
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1bP1$r1\"q\x1b\\"
    );
}

#[test]
fn decrqss_reports_sgr() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1bP$qm\x1b\\");
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1bP1$r0m\x1b\\"
    );
    terminal.process_input(b"\x1b[1;31;48;5;17m\x1bP$qm\x1b\\");
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1bP1$r1;31;48;5;17m\x1b\\"
    );
}

#[test]
fn decrqss_reports_decscl() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1bP$q\"p\x1b\\");
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1bP1$r65;1\"p\x1b\\"
    );
}

#[test]
fn device_attributes_are_reported_in_query_order() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"\x1b[7c\x1b[>123");
    assert_eq!(terminal.get_output(), b"\x1b[?65;1;9c");
    terminal.process_input(b"c\x1b[?c\x1b[=c\x1b[$c\x1b[>$c\x1b[5n");
    assert_eq!(
        terminal.get_output(),
        b"\x1b[>1;7802;0c\x1bP!|00000000\x1b\\\x1b[0n"
    );
}

#[test]
fn xtversion_query_is_reported() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"\x1b[>0q");

    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1bP>|VTE(7802)\x1b\\"
    );
}

#[test]
fn double_click_selects_full_url() {
    let mut terminal = TerminalState::new(64, 2);

    terminal.process_input(b"see https://example.com/path?a=1&b=2 now");
    terminal.select_word_at(0, 12);

    assert_eq!(
        terminal.copy_selection().as_deref(),
        Some("https://example.com/path?a=1&b=2")
    );
}

#[test]
fn double_click_selects_file_path_with_line_number() {
    let mut terminal = TerminalState::new(64, 2);

    terminal.process_input(b"open src/main.rs:1480 please");
    terminal.select_word_at(0, 8);

    assert_eq!(
        terminal.copy_selection().as_deref(),
        Some("src/main.rs:1480")
    );
}

#[test]
fn double_click_excludes_wrapping_punctuation() {
    let mut terminal = TerminalState::new(64, 2);

    terminal.process_input(b"(https://example.com/path), next");
    terminal.select_word_at(0, 10);

    assert_eq!(
        terminal.copy_selection().as_deref(),
        Some("https://example.com/path")
    );
}

#[test]
fn double_click_selects_extended_token_across_soft_wraps() {
    let mut terminal = TerminalState::new(12, 6);

    terminal.process_input(b"path=\"/home/yj/projects/jwm/submodules/dioxus_bar/target\"");
    terminal.select_word_at(2, 4);

    assert_eq!(
        terminal.copy_selection().as_deref(),
        Some("/home/yj/projects/jwm/submodules/dioxus_bar/target")
    );

    let selection = terminal.selection.expect("selection should exist");
    let (start, end) = if selection.anchor <= selection.active {
        (selection.anchor, selection.active)
    } else {
        (selection.active, selection.anchor)
    };
    assert!(end.0 > start.0, "test token must span visual rows");
    let viewport_base = terminal.scrollback_len();
    for abs_row in start.0..=end.0 {
        let viewport_row = abs_row - viewport_base;
        assert!(
            terminal.row_selection_cols(viewport_row).is_some(),
            "every selected visual row must expose highlight columns"
        );
    }
}

#[test]
fn alternate_screen_drops_primary_screen_selection() {
    let mut terminal = TerminalState::new(16, 2);
    terminal.process_input(b"selected");
    terminal.select_word_at(0, 2);
    assert!(terminal.selection.is_some());

    terminal.process_input(b"\x1b[?1049h");

    assert!(terminal.selection.is_none());
}

#[test]
fn scrolling_preserves_buffer_anchored_selection() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"one\r\ntwo\r\nthree");
    terminal.select_word_at(0, 1);
    let selection = terminal.selection.expect("selection should exist");
    assert_eq!(terminal.copy_selection().as_deref(), Some("two"));

    terminal.scroll(1);

    assert_eq!(terminal.selection, Some(selection));
    assert_eq!(terminal.copy_selection().as_deref(), Some("two"));
    assert_eq!(terminal.row_selection_cols(1), Some((0, 2)));

    terminal.scroll(-1);

    assert_eq!(terminal.selection, Some(selection));
    assert_eq!(terminal.row_selection_cols(0), Some((0, 2)));
}

#[test]
fn selection_can_extend_after_viewport_scroll() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"one\r\ntwo\r\nthree");
    terminal.start_selection((1, 4));
    assert_eq!(terminal.selection.unwrap().anchor, (2, 4));

    // Simulate holding the primary button while the wheel exposes older rows,
    // then moving the active endpoint over the newly visible top row.
    terminal.scroll(1);
    terminal.update_selection((0, 0));

    let selection = terminal
        .selection
        .expect("selection should survive scrolling");
    assert_eq!(selection.anchor, (2, 4));
    assert_eq!(selection.active, (0, 0));
    assert_eq!(terminal.row_selection_cols(0), Some((0, usize::MAX)));
    assert_eq!(terminal.row_selection_cols(1), Some((0, usize::MAX)));
    let copied = terminal.copy_selection();

    terminal.scroll(-1);

    assert_eq!(terminal.selection, Some(selection));
    assert_eq!(terminal.copy_selection(), copied);
    assert_eq!(terminal.row_selection_cols(0), Some((0, usize::MAX)));
    assert_eq!(terminal.row_selection_cols(1), Some((0, 4)));
}

#[test]
fn triple_click_selects_visual_line_without_padding() {
    let mut terminal = TerminalState::new(16, 2);

    terminal.process_input(b"hello line");
    terminal.select_line_at(0);

    assert_eq!(terminal.copy_selection().as_deref(), Some("hello line"));
}

#[test]
fn bracketed_paste_mode_is_tracked() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"\x1b[?2004h");
    assert!(terminal.is_bracketed_paste_enabled());

    terminal.process_input(b"\x1b[?2004l");
    assert!(!terminal.is_bracketed_paste_enabled());
}

#[test]
fn codex_image_paste_requires_a_live_fullscreen_hint() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1b]7501;state=idle:app=codex\x07");
    assert_eq!(terminal.codex_image_paste_flags(), None);
    terminal.process_input(b"\x1b]133;A\x07\x1b[?1049h\x1b[>7u");
    terminal.process_input(b"\x1b]7501;state=done:app=codex-notes\x07");
    assert_eq!(terminal.codex_image_paste_flags(), None);
    terminal.process_input(b"\x1b]7501;state=working:app=co");
    assert_eq!(terminal.codex_image_paste_flags(), None);
    terminal.process_input(b"dex\x1b\\");
    assert_eq!(terminal.codex_image_paste_flags(), Some(7));
    terminal.process_input(b"\x1b]7501;state=done:app=codex\x07\x1b]7501;state=idle:app=codex\x07");
    assert_eq!(terminal.codex_image_paste_flags(), Some(7));
    terminal.process_input(b"\x1b[?1049l\x1b[?1049h");
    assert_eq!(terminal.codex_image_paste_flags(), None);
    terminal.process_input(b"\x1b]7501;state=idle:app=codex\x07\x1bc\x1b[?1049h");
    assert_eq!(terminal.codex_image_paste_flags(), None);
}

#[test]
fn kitty_keyboard_flags_can_be_set_queried_and_popped() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"\x1b[=1u");
    assert_eq!(terminal.keyboard_enhancement_flags(), 1);

    terminal.process_input(b"\x1b[?u");
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1b[?1u"
    );

    terminal.process_input(b"\x1b[>5u");
    assert_eq!(terminal.keyboard_enhancement_flags(), 5);

    terminal.process_input(b"\x1b[<u");
    assert_eq!(terminal.keyboard_enhancement_flags(), 1);
}

#[test]
fn xtmodkeys_and_xtfmtkeys_state_is_tracked() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"\x1b[>4;2m\x1b[>4;1f");

    assert_eq!(terminal.xterm_modify_other_keys(), 2);
    assert_eq!(terminal.xterm_format_other_keys(), 1);
}

#[test]
fn report_all_keys_follows_the_kitty_flag_not_mode_2031() {
    let mut terminal = TerminalState::new(8, 2);

    // 2031 is tracked (DECRQM reports it) but is the theme-notification mode.
    terminal.process_input(b"\x1b[?2031h\x1b[?2031$p");
    assert_eq!(terminal.get_output(), b"\x1b[?2031;1$y");
    assert!(!terminal.is_report_all_keys_enabled());

    terminal.process_input(b"\x1b[>8u");
    assert!(terminal.is_report_all_keys_enabled());
    terminal.process_input(b"\x1b[<u");
    assert!(!terminal.is_report_all_keys_enabled());
}

#[test]
fn kitty_keyboard_flags_are_forgotten_at_the_shell_prompt() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"\x1b[>1u");
    assert_eq!(terminal.keyboard_enhancement_flags(), 1);

    terminal.process_input(b"\x1b]133;A\x1b\\");
    assert_eq!(
        terminal.keyboard_enhancement_flags(),
        0,
        "OSC 133 A must drop a client that exited without popping"
    );

    terminal.process_input(b"\x1b[?u");
    assert_eq!(terminal.get_output(), b"\x1b[?0u");
}

#[test]
fn focus_event_mode_reports_csi_i_and_o() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"\x1b[?1004h");
    assert!(terminal.get_output().is_empty());

    terminal.set_host_window_focused(true);
    assert_eq!(terminal.get_output(), b"\x1b[I");

    terminal.set_host_window_focused(true);
    assert!(
        terminal.get_output().is_empty(),
        "unchanged focus must not re-report"
    );

    terminal.set_host_window_focused(false);
    assert_eq!(terminal.get_output(), b"\x1b[O");

    terminal.process_input(b"\x1b[?1004l");
    terminal.set_host_window_focused(true);
    assert!(
        terminal.get_output().is_empty(),
        "disabled 1004 reports nothing"
    );
}

#[test]
fn enabling_focus_events_while_focused_reports_csi_i() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.set_host_window_focused(true);
    assert!(terminal.get_output().is_empty());

    terminal.process_input(b"\x1b[?1004h");
    assert_eq!(terminal.get_output(), b"\x1b[I");
    terminal.process_input(b"\x1b[?1004h");
    assert!(
        terminal.get_output().is_empty(),
        "re-enabling an already-set mode must not duplicate CSI I"
    );
}

#[test]
fn deckpam_and_deckpnm_toggle_application_keypad() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"\x1b[?66$p");
    assert_eq!(terminal.get_output(), b"\x1b[?66;2$y");

    terminal.process_input(b"\x1b=");
    assert!(terminal.is_application_keypad());
    terminal.process_input(b"\x1b[?66$p");
    assert_eq!(terminal.get_output(), b"\x1b[?66;1$y");

    terminal.process_input(b"\x1b>");
    assert!(!terminal.is_application_keypad());
    terminal.process_input(b"\x1b[?66h");
    assert!(terminal.is_application_keypad());
    terminal.process_input(b"\x1b[?66l");
    assert!(!terminal.is_application_keypad());
}

#[test]
fn alternate_scroll_mode_defaults_on_and_answers_decrqm() {
    let mut terminal = TerminalState::new(8, 2);
    assert!(terminal.is_alternate_scroll());
    terminal.process_input(b"\x1b[?1007$p");
    assert_eq!(terminal.get_output(), b"\x1b[?1007;1$y");

    terminal.process_input(b"\x1b[?1007l");
    assert!(!terminal.is_alternate_scroll());
    terminal.process_input(b"\x1b[?1007$p");
    assert_eq!(terminal.get_output(), b"\x1b[?1007;2$y");

    terminal.process_input(b"\x1b[?1007h");
    assert!(terminal.is_alternate_scroll());
    terminal.process_input(b"\x1b[?1007l\x1b[!p");
    assert!(
        terminal.is_alternate_scroll(),
        "DECSTR restores xterm's alternateScroll default"
    );
}

#[test]
fn cursor_blink_mode_answers_decrqm() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1b[?12$p");
    assert_eq!(terminal.get_output(), b"\x1b[?12;2$y");

    terminal.process_input(b"\x1b[?12h");
    terminal.process_input(b"\x1b[?12$p");
    assert_eq!(terminal.get_output(), b"\x1b[?12;1$y");

    terminal.process_input(b"\x1b[?12l");
    terminal.process_input(b"\x1b[?12$p");
    assert_eq!(terminal.get_output(), b"\x1b[?12;2$y");
}

#[test]
fn meta_sends_escape_defaults_on_and_answers_decrqm() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1b[?1036$p");
    assert_eq!(terminal.get_output(), b"\x1b[?1036;1$y");

    terminal.process_input(b"\x1b[?1036l");
    terminal.process_input(b"\x1b[?1036$p");
    assert_eq!(terminal.get_output(), b"\x1b[?1036;2$y");

    terminal.process_input(b"\x1b[?1034$p");
    assert_eq!(
        terminal.get_output(),
        b"\x1b[?1034;2$y",
        "eightBitInput stays reset; ember does not emit C1"
    );
}

fn paste_token_from_event(event: &[u8]) -> String {
    use base64::Engine as _;

    let event = std::str::from_utf8(event).expect("paste event must be UTF-8");
    let encoded = event
        .split_once(":pw=")
        .and_then(|(_, rest)| rest.split('\x1b').next())
        .expect("paste event must include pw metadata");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .expect("pw must be valid base64");
    String::from_utf8(bytes).expect("pw must be UTF-8")
}

fn osc_5522_mime_read(mime: &str, token: &str, name: &str) -> Vec<u8> {
    use base64::Engine as _;

    let engine = base64::engine::general_purpose::STANDARD;
    let encoded_mime = engine.encode(mime.as_bytes());
    let encoded_token = engine.encode(token.as_bytes());
    let encoded_name = engine.encode(name.as_bytes());
    format!("\x1b]5522;type=read:pw={encoded_token}:name={encoded_name};{encoded_mime}\x1b\\")
        .into_bytes()
}

#[test]
fn osc_5522_mime_list_request_without_user_paste_is_denied() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"\x1b]5522;type=read;Lg==\x1b\\");

    assert!(terminal.take_clipboard_read_requests().is_empty());
    assert!(terminal.osc5522.pending_paste_grant.is_none());
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1b]5522;type=read:status=EPERM\x1b\\"
    );
}

#[test]
fn osc_5522_data_read_without_user_paste_is_denied() {
    let mut terminal = TerminalState::new(8, 2);
    let request = osc_5522_mime_read("text/plain", "guessed-token", "Paste event");

    terminal.process_input(&request);

    assert!(terminal.take_clipboard_read_requests().is_empty());
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1b]5522;type=read:status=EPERM\x1b\\"
    );
}

#[test]
fn osc_5522_paste_grant_is_mode_bound_and_single_use() {
    let mut terminal = TerminalState::new(8, 2);
    assert!(terminal
        .build_paste_event(&["text/plain".to_string()])
        .is_empty());

    terminal.process_input(b"\x1b[?5522h");
    let event = terminal.build_paste_event(&["text/plain".to_string()]);
    let event_text = String::from_utf8(event.clone()).unwrap();
    assert!(event_text.contains(":pw="));
    assert!(!event_text.contains(":password="));
    let token = paste_token_from_event(&event);
    let request = osc_5522_mime_read("text/plain", &token, "Paste event");

    terminal.process_input(&request);
    assert_eq!(
        terminal.take_clipboard_read_requests(),
        vec![ClipboardReadRequest {
            kind: ClipboardReadKind::MimeData("text/plain".to_string()),
        }]
    );

    terminal.process_input(&request);
    assert!(terminal.take_clipboard_read_requests().is_empty());
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1b]5522;type=read:status=EPERM\x1b\\"
    );
}

#[test]
fn osc_5522_paste_grant_rejects_wrong_name_and_unoffered_mime() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1b[?5522h");
    let event = terminal.build_paste_event(&["text/plain".to_string()]);
    let token = paste_token_from_event(&event);

    terminal.process_input(&osc_5522_mime_read("text/plain", &token, "Other app"));
    assert!(terminal.take_clipboard_read_requests().is_empty());
    assert!(String::from_utf8(terminal.get_output())
        .unwrap()
        .contains("status=EPERM"));

    // A failed credential check does not reveal or consume the grant. Once
    // authenticated, however, even an invalid MIME consumes the one-time token.
    terminal.process_input(&osc_5522_mime_read(
        "application/octet-stream",
        &token,
        "Paste event",
    ));
    assert!(terminal.take_clipboard_read_requests().is_empty());
    assert!(terminal.osc5522.pending_paste_grant.is_none());

    terminal.process_input(&osc_5522_mime_read("text/plain", &token, "Paste event"));
    assert!(terminal.take_clipboard_read_requests().is_empty());
}

#[test]
fn osc_5522_paste_grant_expires_and_is_revoked_with_mode() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1b[?5522h");
    let event = terminal.build_paste_event(&["text/plain".to_string()]);
    let token = paste_token_from_event(&event);
    terminal
        .osc5522
        .pending_paste_grant
        .as_mut()
        .unwrap()
        .expires_at = std::time::Instant::now() - std::time::Duration::from_millis(1);

    terminal.process_input(&osc_5522_mime_read("text/plain", &token, "Paste event"));
    assert!(terminal.take_clipboard_read_requests().is_empty());
    assert!(terminal.osc5522.pending_paste_grant.is_none());

    let event = terminal.build_paste_event(&["text/plain".to_string()]);
    let token = paste_token_from_event(&event);
    terminal.process_input(b"\x1b[?5522l");
    terminal.process_input(&osc_5522_mime_read("text/plain", &token, "Paste event"));
    assert!(terminal.take_clipboard_read_requests().is_empty());
    assert!(terminal.osc5522.pending_paste_grant.is_none());
}

#[test]
fn osc_5522_new_user_paste_invalidates_the_previous_token() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1b[?5522h");
    let old_event = terminal.build_paste_event(&["text/plain".to_string()]);
    let old_token = paste_token_from_event(&old_event);
    let new_event = terminal.build_paste_event(&["image/png".to_string()]);
    let new_token = paste_token_from_event(&new_event);
    assert_ne!(old_token, new_token);

    terminal.process_input(&osc_5522_mime_read("text/plain", &old_token, "Paste event"));
    assert!(terminal.take_clipboard_read_requests().is_empty());

    terminal.process_input(&osc_5522_mime_read("image/png", &new_token, "Paste event"));
    assert_eq!(
        terminal.take_clipboard_read_requests(),
        vec![ClipboardReadRequest {
            kind: ClipboardReadKind::MimeData("image/png".to_string()),
        }]
    );
}

#[test]
fn decrqm_reports_5522_support() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"\x1b[?5522$p");

    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1b[?5522;2$y"
    );
}

#[test]
fn combining_mark_composes_onto_previous_cell() {
    let mut terminal = TerminalState::new(8, 2);

    // 'e' followed by U+0301 (combining acute) should compose to 'é'.
    terminal.process_input("e\u{0301}".as_bytes());

    assert_eq!(terminal.vt.screen.grid[0][0].character, 'é');
    // The mark consumes no column; cursor stays just past the base glyph.
    assert_eq!(terminal.vt.screen.cursor_col, 1);
    // The second column is untouched.
    assert_eq!(terminal.vt.screen.grid[0][1].character, ' ');
}

#[test]
fn combining_mark_at_line_start_is_dropped() {
    let mut terminal = TerminalState::new(8, 2);

    // A combining mark with no base character is ignored.
    terminal.process_input("\u{0301}".as_bytes());

    assert_eq!(terminal.vt.screen.grid[0][0].character, ' ');
    assert_eq!(terminal.vt.screen.cursor_col, 0);
}

#[test]
fn pending_wrap_defers_line_break_until_next_char() {
    let mut terminal = TerminalState::new(3, 3);

    // Fill the row exactly; cursor latches at the last column (no wrap yet).
    terminal.process_input(b"abc");
    assert_eq!(terminal.vt.screen.cursor_row, 0);
    assert_eq!(terminal.vt.screen.cursor_col, 2);
    assert_eq!(terminal.vt.screen.grid[0][2].character, 'c');

    // The next printable char triggers the deferred wrap.
    terminal.process_input(b"d");
    assert_eq!(terminal.vt.screen.cursor_row, 1);
    assert_eq!(terminal.vt.screen.cursor_col, 1);
    assert_eq!(terminal.vt.screen.grid[1][0].character, 'd');
}

#[test]
fn carriage_return_cancels_pending_wrap() {
    let mut terminal = TerminalState::new(3, 3);

    terminal.process_input(b"abc");
    // CR cancels the latched wrap; the next char overwrites column 0.
    terminal.process_input(b"\rd");

    assert_eq!(terminal.vt.screen.cursor_row, 0);
    assert_eq!(terminal.vt.screen.cursor_col, 1);
    assert_eq!(terminal.vt.screen.grid[0][0].character, 'd');
}

#[test]
fn right_margin_edits_cancel_pending_wrap_without_moving_the_cursor() {
    for alternate in [false, true] {
        for text in ["ABCDEFGH", "abcdef界"] {
            for sequence in [
                "\x1b[J",
                "\x1b[1J",
                "\x1b[2J",
                "\x1b[K",
                "\x1b[1K",
                "\x1b[2K",
                "\x1b[X",
                "\x1b[0X",
                "\x1b[65535X",
                "\x1b[@",
                "\x1b[0@",
                "\x1b[65535@",
                "\x1b[P",
                "\x1b[0P",
                "\x1b[65535P",
            ] {
                let mut terminal = TerminalState::new(8, 3);
                if alternate {
                    terminal.process_input(b"\x1b[?1049h");
                }
                terminal.process_input(b"\x1b[3;1H");
                terminal.process_input(text.as_bytes());
                assert!(terminal.vt.screen.pending_wrap);
                let cursor = (terminal.vt.screen.cursor_row, terminal.vt.screen.cursor_col);
                terminal.process_input(sequence.as_bytes());
                assert!(
                    !terminal.vt.screen.pending_wrap,
                    "{sequence:?} after {text:?}"
                );
                assert_eq!(
                    (terminal.vt.screen.cursor_row, terminal.vt.screen.cursor_col),
                    cursor
                );
                terminal.process_input(b"\x1b[6n");
                assert_eq!(
                    terminal.get_output(),
                    format!("\x1b[3;{}R", cursor.1 + 1).as_bytes(),
                    "CPR must no longer report a pending wrap"
                );
                let scrolled = terminal.total_lines_scrolled;
                let history = terminal.scrollback.len();
                terminal.process_input(b"x");
                assert_eq!(terminal.vt.screen.grid[cursor.0][cursor.1].character, 'x');
                assert_eq!(terminal.vt.screen.cursor_row, cursor.0);
                assert_eq!(terminal.total_lines_scrolled, scrolled);
                assert_eq!(terminal.scrollback.len(), history);
            }
        }
    }
}

#[test]
fn cursor_back_aliases_cancel_pending_wrap_like_cub_and_cuu() {
    for (alias, canonical) in [('j', 'D'), ('k', 'A')] {
        for count in [0, 1, 65535] {
            let mut expected = TerminalState::new(8, 5);
            let mut actual = TerminalState::new(8, 5);
            for terminal in [&mut expected, &mut actual] {
                terminal.process_input(b"\x1b[2;4r\x1b[2;1HABCDEFGH");
                assert!(terminal.vt.screen.pending_wrap);
            }
            expected.process_input(format!("\x1b[{count}{canonical}").as_bytes());
            actual.process_input(format!("\x1b[{count}{alias}").as_bytes());
            assert!(!actual.vt.screen.pending_wrap, "{count}{alias}");
            expected.process_input(b"x");
            actual.process_input(b"x");
            assert_cell_grids_equal(
                &actual.vt.screen.grid.to_vec(),
                &expected.vt.screen.grid.to_vec(),
                "cursor back",
            );
            assert_eq!(
                (actual.vt.screen.cursor_row, actual.vt.screen.cursor_col),
                (expected.vt.screen.cursor_row, expected.vt.screen.cursor_col)
            );
        }
    }
}

#[test]
fn selective_erase_pending_wrap_depends_on_the_erased_runs() {
    for (sequence, cancels_protected_only) in [
        ("\x1b[?K", true),
        ("\x1b[?J", true),
        ("\x1b[?1K", false),
        ("\x1b[?2K", false),
        ("\x1b[?1J", false),
        ("\x1b[?2J", false),
    ] {
        for fully_protected in [true, false] {
            let mut terminal = TerminalState::new(8, 3);
            for row in 1..=3 {
                terminal.process_input(format!("\x1b[{row};1H\x1b[1\"qABCDEFGH").as_bytes());
            }
            terminal.process_input(b"\x1b[2;1H");
            if !fully_protected {
                terminal.process_input(b"\x1b[0\"q");
            }
            terminal.process_input(b"ABCDEFGH");
            assert!(terminal.vt.screen.pending_wrap);
            terminal.process_input(sequence.as_bytes());
            assert_eq!(
                terminal.vt.screen.pending_wrap,
                fully_protected && !cancels_protected_only,
                "{sequence:?}, protected={fully_protected}"
            );
            assert_eq!(
                (terminal.vt.screen.cursor_row, terminal.vt.screen.cursor_col),
                (1, 7)
            );
            assert!(terminal.scrollback.is_empty());
            if fully_protected {
                assert_eq!(row_text(&terminal, 1), "ABCDEFGH");
            }
        }
    }
}

#[test]
fn ignored_edits_and_scrollback_clear_preserve_pending_wrap() {
    for sequence in [
        "\x1b[9J", "\x1b[9K", "\x1b[>2J", "\x1b[>2K", "\x1b[?X", "\x1b[2$J", "\x1b[2$K",
        "\x1b[2$X", "\x1b[?@", "\x1b[?P", "\x1b[1$@", "\x1b[1$P", "\x1b[3J", "\x1b[?3J",
    ] {
        let mut terminal = TerminalState::new(8, 3);
        terminal.process_input(b"ABCDEFGH");
        let before = terminal.vt.screen.grid.to_vec();
        terminal.process_input(sequence.as_bytes());
        assert!(terminal.vt.screen.pending_wrap, "{sequence:?}");
        assert_cell_grids_equal(&terminal.vt.screen.grid.to_vec(), &before, sequence);
        terminal.process_input(b"x");
        assert_eq!(terminal.vt.screen.grid[1][0].character, 'x', "{sequence:?}");
    }
}

#[test]
fn saved_pending_wrap_is_independent_of_live_erase_state() {
    let mut before_erase = TerminalState::new(8, 3);
    before_erase.process_input(b"ABCDEFGH\x1b7\x1b[K\x1b8x");
    assert_eq!(before_erase.vt.screen.grid[1][0].character, 'x');

    let mut after_erase = TerminalState::new(8, 3);
    after_erase.process_input(b"ABCDEFGH\x1b[K\x1b7\r12345678\x1b8x");
    assert_eq!(after_erase.vt.screen.grid[0][7].character, 'x');
    assert_eq!(after_erase.vt.screen.cursor_row, 0);
    assert_eq!(row_text(&after_erase, 1), "");
}

#[test]
fn pending_wrap_edits_are_invariant_under_pty_fragmentation() {
    let data = b"\x1b[3;1HABCDEFGH\x1b[2Kx\x1b[6n";
    let mut whole = TerminalState::new(8, 3);
    whole.process_input(data);
    assert_eq!(whole.vt.screen.grid[2][7].character, 'x');
    assert_eq!(whole.total_lines_scrolled, 0);
    let reply = whole.get_output();
    for boundary in 0..=data.len() {
        let mut fragmented = TerminalState::new(8, 3);
        fragmented.process_input(&data[..boundary]);
        fragmented.process_input(&data[boundary..]);
        assert_cell_grids_equal(
            &fragmented.vt.screen.grid.to_vec(),
            &whole.vt.screen.grid.to_vec(),
            &format!("PTY split at {boundary}"),
        );
        assert_eq!(
            fragmented.vt.screen.pending_wrap,
            whole.vt.screen.pending_wrap
        );
        assert_eq!(fragmented.total_lines_scrolled, whole.total_lines_scrolled);
        assert_eq!(fragmented.get_output(), reply);
    }
}

#[test]
fn osc_133_a_records_command_mark_at_cursor_row() {
    let mut terminal = TerminalState::new(8, 4);

    terminal.process_input(b"hello\n");
    terminal.process_input(b"\x1b]133;A\x07");

    assert_eq!(terminal.command_marks.len(), 1);
    let mark = terminal.command_marks[0];
    assert_eq!(mark.exit_code, None);
    // Cursor is on row 1 (after the LF) so line_id == 1.
    assert_eq!(mark.line_id, 1);
}

#[test]
fn prompt_mark_presence_distinguishes_plain_shell_output_from_shell_integration() {
    let mut plain = TerminalState::new(8, 4);
    plain.process_input(b"$ printf ok\r\nok\r\n");
    assert!(!plain.has_prompt_marks());

    let mut marked = TerminalState::new(8, 4);
    marked.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07");
    assert!(marked.has_prompt_marks());
}

#[test]
fn osc_133_d_attaches_exit_code_to_last_mark() {
    let mut terminal = TerminalState::new(8, 4);

    terminal.process_input(b"\x1b]133;A\x07");
    terminal.process_input(b"\x1b]133;D;42\x07");

    assert_eq!(terminal.command_marks.len(), 1);
    assert_eq!(terminal.command_marks[0].exit_code, Some(42));
}

#[test]
fn osc_133_d_without_exit_code_leaves_none() {
    let mut terminal = TerminalState::new(8, 4);

    terminal.process_input(b"\x1b]133;A\x07");
    terminal.process_input(b"\x1b]133;D\x07");

    assert_eq!(terminal.command_marks.len(), 1);
    assert_eq!(terminal.command_marks[0].exit_code, None);
}

#[test]
fn shell_reported_d_without_c_is_degraded_for_new_consumers_but_legacy_visible() {
    let mut terminal = TerminalState::new(24, 4);
    terminal.process_input(b"\x1b]133;A\x07\x1b]133;D;0\x07");
    let events = terminal.take_completed_command_events();
    assert_eq!(events.len(), 1);
    assert!(!events[0].start_mark_seen);
    assert_eq!(
        events[0].completion_provenance,
        crate::block_mode::CompletionProvenance::ShellReported
    );
    assert_eq!(
        events[0].lifecycle_health(),
        crate::block_mode::BlockLifecycleHealth::Degraded
    );
    assert!(!events[0].is_trusted_completion());

    let mut compatible = TerminalState::new(24, 4);
    compatible.process_input(b"\x1b]133;A\x07\x1b]133;D;0\x07");
    assert_eq!(compatible.take_completed_command_outputs().len(), 1);

    let mut editing = TerminalState::new(24, 4);
    editing.process_input(
        b"\x1b]133;A\x07$ \x1b]133;B\x07echo safe\x1b]133;D;1;cmdline_url=echo%20safe\x07",
    );
    let events = editing.take_completed_command_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].command.as_deref(), Some("echo safe"));
    assert!(!events[0].start_mark_seen);
    assert!(!events[0].is_trusted_completion());
}

#[test]
fn osc_133_records_full_lifecycle_metadata_and_completed_output() {
    let mut terminal = TerminalState::new(16, 5);

    terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B;jsh_id=exec-7\x07");
    assert!(terminal.shell_is_prompt_ready());
    terminal.process_input(b"echo hi\r\n");
    terminal.process_input(b"\x1b]133;C;jsh_id=exec-7;cmdline_url=echo%20hi;cwd=%2Ftmp\x07");
    assert!(!terminal.shell_is_prompt_ready());
    terminal.process_input(b"hello\r\n");
    terminal.process_input(b"\x1b]133;D;0;jsh_id=exec-7;duration_ms=12;cwd=%2Ftmp%2Fafter\x07");

    let records = terminal.command_records();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.id, "exec-7");
    assert_eq!(record.command.as_deref(), Some("echo hi"));
    assert!(record.command_exact);
    assert!(!record.command_truncated);
    assert_eq!(record.cwd.as_deref(), Some("/tmp"));
    assert_eq!(record.cwd_after.as_deref(), Some("/tmp/after"));
    assert_eq!(record.exit_code, Some(0));
    assert_eq!(record.duration_ms, Some(12));
    assert_eq!(record.state, CommandState::Complete);
    assert!(record.complete);
    assert!(record.start_mark_seen);
    assert_eq!(
        record.completion_provenance,
        crate::block_mode::CompletionProvenance::ShellReported
    );
    assert_eq!(terminal.current_working_dir.as_deref(), Some("/tmp/after"));
    assert_eq!(record.prompt_start.column, 0);
    assert_eq!(record.command_start.expect("B anchor").column, 2);
    assert!(record.output_start.is_some());
    assert_eq!(record.output_end, record.end);

    let output = terminal
        .command_output_text("exec-7", 1024)
        .expect("retained command output");
    assert_eq!(output.text, "hello\n");
    assert!(!output.truncated);
    assert_eq!(output.total_bytes, output.text.len());

    let completed = terminal.take_completed_command_outputs();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].id, "exec-7");
    assert_eq!(completed[0].output, "hello\n");
    assert!(completed[0].output_available);
    assert!(terminal.take_completed_command_outputs().is_empty());
}

#[test]
fn finished_output_range_is_exact_on_a_shared_raw_row() {
    let mut terminal = TerminalState::new(24, 4);
    terminal.process_input(
        b"\x1b]133;A\x07pre\x1b]133;B\x07\x1b]133;C;id=exact\x07OUT\x1b]133;D;0;id=exact\x07suffix",
    );

    let record = terminal.command_record("exact").expect("completed record");
    let range = terminal
        .finished_output_range(record.sequence)
        .expect("exact retained output range");
    assert_eq!(range.start.row, range.end.row);
    assert_eq!((range.start.col, range.end.col), (3, 6));
    assert_eq!(terminal.vt.screen.grid[0][range.start.col].character, 'O');
    assert_eq!(terminal.vt.screen.grid[0][range.end.col].character, 's');
}

#[test]
fn finished_output_range_survives_suffix_filling_and_wrapping_outside_it() {
    let mut terminal = TerminalState::new(8, 4);
    terminal.process_input(
        b"\x1b]133;A\x07\x1b]133;C;id=suffix-wrap\x07OUT\x1b]133;D;0;id=suffix-wrap\x07",
    );
    let sequence = terminal.command_record("suffix-wrap").unwrap().sequence;
    let exact = terminal.finished_output_range(sequence).unwrap();

    // Fill every remaining cell on the shared row. This sets DEC pending-wrap
    // but does not touch the protected [0, 3) output interval.
    terminal.process_input(b"abcde");
    assert!(terminal.vt.screen.pending_wrap);
    assert_eq!(terminal.finished_output_range(sequence), Some(exact));

    // Resolving that pending wrap changes topology and writes on the next raw
    // row; neither operation changes the already-finished output cells.
    terminal.process_input(b"Z");
    assert_eq!(terminal.finished_output_range(sequence), Some(exact));
}

#[test]
fn finished_output_content_mutations_fail_closed_without_stale_owners() {
    for (label, mutation) in [
        ("overwrite", "\rZ"),
        ("ech", "\r\x1b[X"),
        ("el", "\r\x1b[K"),
        ("ed", "\x1b[2J"),
    ] {
        let mut terminal = TerminalState::new(12, 4);
        let lifecycle =
            format!("\x1b]133;A\x07\x1b]133;C;id={label}\x07OUT\x1b]133;D;0;id={label}\x07");
        terminal.process_input(lifecycle.as_bytes());
        let sequence = terminal.command_record(label).unwrap().sequence;
        assert!(
            terminal.finished_output_range(sequence).is_some(),
            "{label}"
        );

        terminal.process_input(mutation.as_bytes());
        assert_eq!(terminal.finished_output_range(sequence), None, "{label}");
        assert!(
            terminal
                .finished_output_owners
                .values()
                .flatten()
                .all(|owner| owner.zone_id != sequence),
            "{label} left a stale reverse-index owner"
        );
    }
}

#[test]
fn finished_output_shift_and_wide_mutations_fail_closed() {
    for (label, mutation) in [
        ("ich", "\r\x1b[@"),
        ("dch", "\r\x1b[P"),
        ("irm", "\r\x1b[4hZ"),
    ] {
        let mut terminal = TerminalState::new(12, 4);
        let lifecycle =
            format!("\x1b]133;A\x07\x1b]133;C;id={label}\x07OUT\x1b]133;D;0;id={label}\x07");
        terminal.process_input(lifecycle.as_bytes());
        let sequence = terminal.command_record(label).unwrap().sequence;
        terminal.process_input(mutation.as_bytes());
        assert_eq!(terminal.finished_output_range(sequence), None, "{label}");
    }

    let mut wide = TerminalState::new(8, 3);
    wide.process_input("\x1b]133;A\x07\x1b]133;C;id=wide\x07界\x1b]133;D;0;id=wide\x07".as_bytes());
    let sequence = wide.command_record("wide").unwrap().sequence;
    wide.process_input(b"\x1b[1;2HX");
    assert_eq!(
        wide.finished_output_range(sequence),
        None,
        "overwriting a wide continuation must invalidate the whole glyph owner"
    );

    let mut combining = TerminalState::new(8, 3);
    combining
        .process_input(b"\x1b]133;A\x07\x1b]133;C;id=combining\x07e\x1b]133;D;0;id=combining\x07");
    let sequence = combining.command_record("combining").unwrap().sequence;
    combining.process_input("\u{301}".as_bytes());
    assert_eq!(combining.vt.screen.grid[0][0].character, 'é');
    assert_eq!(combining.finished_output_range(sequence), None);
}

#[test]
fn finished_output_reverse_index_invalidates_only_the_intersecting_same_row_zone() {
    let mut terminal = TerminalState::new(12, 4);
    terminal.process_input(
        b"\x1b]133;A\x07\x1b]133;C;id=one\x07aa\x1b]133;D;0;id=one\x07\
          \x1b]133;A\x07\x1b]133;C;id=two\x07bb\x1b]133;D;0;id=two\x07",
    );
    let one = terminal.command_record("one").unwrap().sequence;
    let two = terminal.command_record("two").unwrap().sequence;
    let second_range = terminal.finished_output_range(two).unwrap();
    assert!(terminal.finished_output_range(one).is_some());

    terminal.process_input(b"\rZ");
    assert_eq!(terminal.finished_output_range(one), None);
    assert_eq!(terminal.finished_output_range(two), Some(second_range));
}

#[test]
fn partial_region_scroll_drops_only_discarded_raw_row_provenance() {
    let mut down = TerminalState::new(8, 4);
    down.process_input(b"\x1b[3;1H\x1b]133;A\x07\x1b]133;C;id=down\x07x\x1b]133;D;0;id=down\x07");
    let sequence = down.command_record("down").unwrap().sequence;
    let dropped = down.vt.screen.grid.row_id(2);
    assert!(down.finished_output_owners.contains_key(&dropped));
    down.scroll_region_down(1, 2);
    assert_eq!(down.finished_output_range(sequence), None);
    assert!(!down.finished_output_owners.contains_key(&dropped));

    let mut up = TerminalState::new(8, 4);
    up.process_input(b"\x1b[2;1H\x1b]133;A\x07\x1b]133;C;id=up\x07x\x1b]133;D;0;id=up\x07");
    let sequence = up.command_record("up").unwrap().sequence;
    let dropped = up.vt.screen.grid.row_id(1);
    assert!(up.finished_output_owners.contains_key(&dropped));
    up.scroll_region_up(1, 2);
    assert_eq!(up.finished_output_range(sequence), None);
    assert!(!up.finished_output_owners.contains_key(&dropped));
}

#[test]
fn finished_output_range_follows_identity_preserving_partial_line_moves() {
    let mut terminal = TerminalState::new(8, 4);
    terminal.process_input(
        b"\x1b[2;1H\x1b]133;A\x07\x1b]133;C;id=moved\x07OUT\x1b]133;D;0;id=moved\x07",
    );
    let sequence = terminal.command_record("moved").unwrap().sequence;
    let exact = terminal.finished_output_range(sequence).unwrap();

    terminal.process_input(b"\x1b[1;1H\x1b[L");

    assert_eq!(terminal.finished_output_range(sequence), Some(exact));
    assert_eq!(terminal.vt.screen.grid[2][0].character, 'O');
}

/// A zero count means one (xterm), so `CSI 0 M` must leave exactly the grid
/// and finished-output provenance that `CSI M` leaves.
#[test]
fn zero_count_delete_lines_matches_a_count_of_one() {
    let run = |control: &[u8]| {
        let mut terminal = TerminalState::new(8, 4);
        terminal.process_input(
            b"\x1b]133;A\x07\x1b]133;C;id=zero-dl\x07OUT\x1b]133;D;0;id=zero-dl\x07",
        );
        let sequence = terminal.command_record("zero-dl").unwrap().sequence;
        terminal.process_input(b"\x1b[1;1H");
        terminal.process_input(control);
        (
            terminal.finished_output_range(sequence),
            row_text(&terminal, 0),
        )
    };

    assert_eq!(run(b"\x1b[0M"), run(b"\x1b[M"));
}

#[test]
fn zero_count_character_shifts_match_a_count_of_one() {
    for (label, zero, one) in [
        ("zero-ich", "\x1b[0@", "\x1b[@"),
        ("zero-dch", "\x1b[0P", "\x1b[P"),
    ] {
        let run = |control: &str| {
            let mut terminal = TerminalState::new(8, 4);
            let lifecycle =
                format!("\x1b]133;A\x07\x1b]133;C;id={label}\x07OUT\x1b]133;D;0;id={label}\x07");
            terminal.process_input(lifecycle.as_bytes());
            let sequence = terminal.command_record(label).unwrap().sequence;
            terminal.process_input(b"\r");
            terminal.process_input(control.as_bytes());
            (
                terminal.finished_output_range(sequence),
                row_text(&terminal, 0),
            )
        };

        assert_eq!(run(zero), run(one), "{label}");
    }
}

#[test]
fn cursor_positioning_without_output_never_invents_structural_rows() {
    for (label, control) in [
        ("cup-down", "\x1b[3;1H"),
        ("cud-down", "\x1b[2B"),
        ("vpa-down", "\x1b[3d"),
    ] {
        let mut terminal = TerminalState::new(8, 4);
        let lifecycle =
            format!("\x1b]133;A\x07\x1b]133;C;id={label}\x07{control}\x1b]133;D;0;id={label}\x07");
        terminal.process_input(lifecycle.as_bytes());
        let sequence = terminal.command_record(label).unwrap().sequence;
        assert_eq!(terminal.finished_output_range(sequence), None, "{label}");
    }
}

#[test]
fn repeated_output_start_keeps_one_canonical_range_and_capture() {
    let mut terminal = TerminalState::new(24, 4);
    terminal.process_input(
        b"\x1b]133;A\x07\x1b]133;C;id=repeat-c\x07first\x1b]133;C;id=repeat-c\x07second\x1b]133;D;0;id=repeat-c\x07",
    );

    let record = terminal.command_record("repeat-c").unwrap();
    let range = terminal.finished_output_range(record.sequence).unwrap();
    assert_eq!((range.start.col, range.end.col), (0, 11));
    assert_eq!(
        terminal.command_output_text("repeat-c", 1024).unwrap().text,
        "firstsecond"
    );
}

#[test]
fn pending_wrap_at_output_start_rebases_to_the_first_real_output_row() {
    let mut terminal = TerminalState::new(4, 4);
    terminal.process_input(
        b"HEAD\x1b]133;A\x07\x1b]133;C;id=start-wrap\x07X\x1b]133;D;0;id=start-wrap\x07",
    );

    let record = terminal.command_record("start-wrap").unwrap();
    let range = terminal.finished_output_range(record.sequence).unwrap();
    assert_ne!(range.start.row, terminal.vt.screen.grid.row_id(0));
    assert_eq!((range.start.col, range.end.col), (0, 1));
    assert_eq!(
        terminal
            .command_output_text("start-wrap", 1024)
            .unwrap()
            .text,
        "X"
    );
}

#[test]
fn output_write_above_c_fails_closed_without_owning_the_header() {
    let mut terminal = TerminalState::new(16, 4);
    terminal.process_input(
        b"\x1b]133;A\x07HEADER\r\n\x1b]133;C;id=cup-up\x07out\x1b[1;1HZ\x1b[2;4H\x1b]133;D;0;id=cup-up\x07",
    );
    let sequence = terminal.command_record("cup-up").unwrap().sequence;
    assert_eq!(terminal.finished_output_range(sequence), None);
}

#[test]
fn implicit_next_prompt_finalizes_the_exact_output_range() {
    let mut terminal = TerminalState::new(16, 4);
    terminal.process_input(b"\x1b]133;A\x07\x1b]133;C;id=implicit\x07hello");
    let sequence = terminal.command_record("implicit").unwrap().sequence;
    terminal.process_input(b"\x1b]133;A\x07");

    let record = terminal.command_record("implicit").unwrap();
    assert!(record.complete);
    assert!(record.start_mark_seen);
    assert_eq!(record.duration_ms, None);
    assert_eq!(record.finished_at, None);
    assert_eq!(
        record.completion_provenance,
        crate::block_mode::CompletionProvenance::BoundaryInferred
    );
    let range = terminal
        .finished_output_range(sequence)
        .expect("implicit A binds retained output");
    assert_eq!((range.start.col, range.end.col), (0, 5));
    let inferred = terminal.take_completed_command_events();
    assert_eq!(inferred.len(), 1);
    assert_eq!(inferred[0].exit_code, None);
    assert_eq!(
        inferred[0].completion_provenance,
        crate::block_mode::CompletionProvenance::BoundaryInferred
    );

    let mut compatible = TerminalState::new(16, 4);
    compatible.process_input(b"\x1b]133;A\x07\x1b]133;C;id=implicit-compat\x07hello");
    compatible.process_input(b"\x1b]133;A\x07");
    assert!(
        compatible.take_completed_command_outputs().is_empty(),
        "the legacy provenance-free drain must not expose inferred completions"
    );
}

#[test]
fn osc_133_d_identity_never_falls_back_across_named_lifecycles() {
    let mut terminal = TerminalState::new(24, 5);
    terminal.process_input(
        b"\x1b]133;A;id=run-1\x07$ \x1b]133;B;id=run-1\x07echo one\r\n\x1b]133;C;id=run-1;cmdline_url=echo%20one\x07one",
    );

    terminal.process_input(b"\x1b]133;D;0;id=other\x07");
    terminal.process_input(b"\x1b]133;D;0;id=bad%ZZ\x07");
    let live = terminal.command_record("run-1").expect("named live record");
    assert!(!live.complete);
    assert_eq!(live.state, CommandState::Running);
    assert!(terminal.take_completed_command_outputs().is_empty());

    terminal.process_input(b"\x1b]133;D;0;id=run-1\x07");
    assert!(terminal.command_record("run-1").unwrap().complete);
    assert_eq!(terminal.take_completed_command_outputs().len(), 1);

    terminal.process_input(
        b"\x1b]133;A;id=run-2\x07$ \x1b]133;B;id=run-2\x07echo two\r\n\x1b]133;C;id=run-2;cmdline_url=echo%20two\x07two",
    );
    // A duplicate/stale D for the prior completed id must not consume run-2.
    terminal.process_input(b"\x1b]133;D;0;id=run-1\x07");
    assert!(!terminal.command_record("run-2").unwrap().complete);
    assert!(terminal.take_completed_command_outputs().is_empty());

    terminal.process_input(b"\x1b]133;D;0;id=run-2\x07");
    assert!(terminal.command_record("run-2").unwrap().complete);
    assert_eq!(terminal.take_completed_command_outputs().len(), 1);
}

#[test]
fn consumed_command_id_authority_is_bounded_to_the_recent_window() {
    let mut terminal = TerminalState::new(8, 2);
    for index in 0..=super::MAX_CONSUMED_COMMAND_IDS {
        terminal.remember_consumed_command_id(Some(&format!("run-{index}")));
    }
    assert_eq!(
        terminal.consumed_command_ids.len(),
        super::MAX_CONSUMED_COMMAND_IDS
    );
    assert!(!terminal.command_id_was_consumed("run-0"));
    assert!(terminal.command_id_was_consumed(&format!("run-{}", super::MAX_CONSUMED_COMMAND_IDS)));
}

#[test]
fn finished_output_range_fails_closed_after_cursor_back() {
    for (id, cursor_move) in [("cr", "\r"), ("backspace", "\x08"), ("cup", "\x1b[1;2H")] {
        let mut terminal = TerminalState::new(16, 4);
        let lifecycle = format!(
            "\x1b]133;A\x07\x1b]133;C;id={id}\x07abcdef{cursor_move}\x1b]133;D;0;id={id}\x07"
        );
        terminal.process_input(lifecycle.as_bytes());
        let sequence = terminal.command_record(id).unwrap().sequence;
        assert_eq!(terminal.finished_output_range(sequence), None, "{id}");
    }
}

#[test]
fn finished_output_range_shrinks_start_after_a_real_leftward_write() {
    let mut terminal = TerminalState::new(16, 4);
    terminal.process_input(
        b"pre\x1b]133;A\x07\x1b]133;C;id=left-write\x07abc\rZ\x1b]133;D;0;id=left-write\x07",
    );
    let record = terminal.command_record("left-write").unwrap();
    let range = terminal
        .finished_output_range(record.sequence)
        .expect("a real write after CR expands output ownership leftward");

    assert_eq!((range.start.col, range.end.col), (0, 6));
    assert_eq!(terminal.vt.screen.grid[0][0].character, 'Z');
    assert_eq!(
        terminal
            .command_output_text("left-write", 1024)
            .expect("capture uses the same effective boundaries")
            .text,
        "Zreabc"
    );
}

#[test]
fn finished_output_range_expands_wide_boundaries_atomically() {
    let mut terminal = TerminalState::new(8, 3);
    terminal.process_input("界".as_bytes());
    let provenance = terminal
        .bind_finished_output_provenance(7, 0, 1, 0, 1)
        .expect("wide continuation boundaries expand to the complete glyph");
    assert_eq!(
        (provenance.range.start.col, provenance.range.end.col),
        (0, 2)
    );
}

#[test]
fn finished_output_range_keeps_pending_wrap_and_blank_rows() {
    let mut wrapped = TerminalState::new(4, 4);
    wrapped.process_input(b"\x1b]133;A\x07\x1b]133;C;id=wrap\x07abcd\x1b]133;D;0;id=wrap\x07");
    let record = wrapped.command_record("wrap").unwrap();
    let range = wrapped.finished_output_range(record.sequence).unwrap();
    assert_eq!((range.start.col, range.end.col), (0, 4));

    let mut blank = TerminalState::new(8, 4);
    blank.process_input(b"\x1b]133;A\x07\x1b]133;C;id=blank\x07x\r\n\r\n\x1b]133;D;0;id=blank\x07");
    let record = blank.command_record("blank").unwrap();
    let provenance = blank
        .finished_output_provenance
        .get(&record.sequence)
        .expect("blank structural row remains provenance");
    assert_eq!(provenance.rows.len(), 2);
    assert_eq!(provenance.range.end.col, 8);
}

#[test]
fn finished_output_sidecar_is_cleaned_on_row_and_record_eviction() {
    let mut row_eviction = TerminalState::new(8, 2);
    row_eviction.set_max_scrollback(1);
    row_eviction.process_input(b"\x1b]133;A\x07\x1b]133;C;id=old\x07x\x1b]133;D;0;id=old\x07");
    let old_sequence = row_eviction.command_record("old").unwrap().sequence;
    assert!(row_eviction.finished_output_range(old_sequence).is_some());
    row_eviction.process_input(b"\r\none\r\ntwo\r\nthree\r\n");
    assert_eq!(row_eviction.finished_output_range(old_sequence), None);
    assert!(!row_eviction
        .finished_output_provenance
        .contains_key(&old_sequence));

    let mut record_eviction = TerminalState::new(1024, 4);
    record_eviction
        .process_input(b"\x1b]133;A\x07\x1b]133;C;id=first\x07x\x1b]133;D;0;id=first\x07");
    let first_sequence = record_eviction.command_record("first").unwrap().sequence;
    assert!(record_eviction
        .finished_output_provenance
        .contains_key(&first_sequence));
    for index in 0..MAX_COMMAND_MARKS {
        let lifecycle = format!(
            "\x1b]133;A\x07\x1b]133;C;id=later-{index}\x07x\x1b]133;D;0;id=later-{index}\x07"
        );
        record_eviction.process_input(lifecycle.as_bytes());
    }
    assert!(!record_eviction
        .finished_output_provenance
        .contains_key(&first_sequence));
}

#[test]
fn finished_output_provenance_survives_only_same_size_resize_noops() {
    let mut completed = TerminalState::new(12, 4);
    completed.process_input(b"\x1b]133;A\x07\x1b]133;C;id=resize\x07ok\x1b]133;D;0;id=resize\x07");
    let sequence = completed.command_record("resize").unwrap().sequence;
    let exact = completed.finished_output_range(sequence).unwrap();

    completed.on_resize(12, 4);
    assert_eq!(completed.finished_output_range(sequence), Some(exact));
    completed.on_resize(13, 4);
    assert_eq!(completed.finished_output_range(sequence), None);

    let mut active = TerminalState::new(12, 4);
    active.process_input(b"\x1b]133;A\x07\x1b]133;C;id=active-resize\x07before");
    let sequence = active.command_record("active-resize").unwrap().sequence;
    active.on_resize(12, 5);
    active.process_input(b"after\x1b]133;D;0;id=active-resize\x07");
    assert_eq!(active.finished_output_range(sequence), None);
}

#[test]
fn alternate_screen_writes_do_not_contaminate_primary_output_provenance() {
    let mut terminal = TerminalState::new(12, 4);
    terminal.process_input(b"\x1b]133;A\x07\x1b]133;C;id=alt-safe\x07P");
    terminal.process_input(b"\x1b[?1049hALT\x1b[?1049lQ\x1b]133;D;0;id=alt-safe\x07");

    let record = terminal.command_record("alt-safe").unwrap();
    let range = terminal.finished_output_range(record.sequence).unwrap();
    assert_eq!((range.start.col, range.end.col), (0, 2));
    assert_eq!(terminal.vt.screen.grid[0][0].character, 'P');
    assert_eq!(terminal.vt.screen.grid[0][1].character, 'Q');
}

#[test]
fn structural_blank_output_rows_bind_but_zero_length_output_does_not() {
    let mut blank = TerminalState::new(8, 4);
    blank.process_input(
        b"\x1b]133;A\x07\x1b]133;C;id=structural\x07\r\n\r\n\x1b]133;D;0;id=structural\x07",
    );
    let record = blank.command_record("structural").unwrap();
    let provenance = blank
        .finished_output_provenance
        .get(&record.sequence)
        .expect("two structural rows are exact output");
    assert_eq!(provenance.rows.len(), 2);
    assert_eq!(
        (provenance.range.start.col, provenance.range.end.col),
        (0, 8)
    );

    let mut empty = TerminalState::new(8, 4);
    empty.process_input(b"\x1b]133;A\x07\x1b]133;C;id=empty\x07\x1b]133;D;0;id=empty\x07");
    let sequence = empty.command_record("empty").unwrap().sequence;
    assert_eq!(empty.finished_output_range(sequence), None);
}

#[test]
fn long_finished_range_front_eviction_checks_only_each_record_start() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.set_max_scrollback(128);
    terminal.process_input(b"\x1b]133;A\x07\x1b]133;C;id=long\x07");
    for _ in 0..48 {
        terminal.process_input(b"x\r\n");
    }
    terminal.process_input(b"\x1b]133;D;0;id=long\x07");
    let sequence = terminal.command_record("long").unwrap().sequence;
    assert!(terminal
        .finished_output_provenance
        .get(&sequence)
        .is_some_and(|provenance| provenance.rows.len() > 40));

    FINISHED_OUTPUT_EVICTION_ROW_CHECKS.with(|checks| checks.set(0));
    terminal.set_max_scrollback(1);
    let checks = FINISHED_OUTPUT_EVICTION_ROW_CHECKS.with(std::cell::Cell::get);
    assert_eq!(checks, 1, "eviction must never scan every row in the range");
    assert!(!terminal.finished_output_provenance.contains_key(&sequence));
}

#[test]
fn command_sequence_exhaustion_seals_records_and_output_sidecars() {
    let mut terminal = TerminalState::new(16, 4);
    terminal.next_command_sequence = u64::MAX;
    terminal.process_input(b"\x1b]133;A\x07\x1b]133;C;id=last\x07x\x1b]133;D;0;id=last\x07");
    let last = terminal
        .command_record("last")
        .expect("u64::MAX is issued once");
    assert_eq!(last.sequence, u64::MAX);
    assert!(terminal.finished_output_range(last.sequence).is_some());
    let records = terminal.command_records.len();
    let sidecars = terminal.finished_output_provenance.len();
    let marks = terminal.command_marks.len();

    terminal.process_input(b"\x1b]133;A\x07\x1b]133;C;id=reused\x07y\x1b]133;D;0;id=reused\x07");
    assert_eq!(terminal.next_command_sequence, 0);
    assert_eq!(terminal.command_records.len(), records);
    assert_eq!(terminal.finished_output_provenance.len(), sidecars);
    assert_eq!(terminal.command_marks.len(), marks);
    assert!(terminal.command_record("reused").is_none());

    terminal.process_input(b"\x1bc");
    assert_eq!(terminal.next_command_sequence, 0);
    terminal
        .process_input(b"\x1b]133;A\x07\x1b]133;C;id=after-ris\x07z\x1b]133;D;0;id=after-ris\x07");
    assert!(terminal.command_records.is_empty());
    assert!(terminal.finished_output_provenance.is_empty());
}

#[test]
fn finished_output_revision_exhaustion_stays_uncacheable() {
    let mut terminal = TerminalState::new(12, 3);
    terminal.finished_output_revision = u64::MAX;
    let _ = emit_completed_block(&mut terminal, 0);
    assert_eq!(terminal.finished_output_revision(), 0);

    terminal.process_input(b"\rZ");
    assert_eq!(terminal.finished_output_revision(), 0);
}

#[test]
fn replay_prompt_guard_treats_whitespace_as_existing_user_input() {
    let mut terminal = TerminalState::new(18, 5);
    terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B;jsh_id=live\x07");
    assert!(terminal.prompt_input_is_empty());
    terminal.note_user_input(b" ");
    terminal.process_input(b" ");
    assert!(
        !terminal.prompt_input_is_empty(),
        "reinput must not append to or overwrite a whitespace-only edit"
    );
}

#[test]
fn agent_generation_is_local_one_shot_and_requires_a_fresh_empty_prompt() {
    let mut terminal = TerminalState::new(24, 5);
    terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07");
    terminal
        .arm_agent_execution(41, "ls -la")
        .expect("fresh empty prompt can be armed");
    terminal.process_input(b"ls -la\r\n\x1b]133;C;cmdline_url=ls%20-la\x07ok\r\n");
    terminal.process_input(b"\x1b]133;D;0\x07");

    let completed = terminal.take_completed_command_events();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].command.as_deref(), Some("ls -la"));
    assert_eq!(completed[0].agent_generation, Some(41));

    // A later identical command does not inherit the consumed generation.
    terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07ls -la\r\n");
    terminal.process_input(b"\x1b]133;C;cmdline_url=ls%20-la\x07ok\r\n\x1b]133;D;0\x07");
    assert_eq!(
        terminal.take_completed_command_outputs()[0].agent_generation,
        None
    );
}

#[test]
fn ris_releases_an_active_agent_generation_and_preserves_the_event() {
    let mut terminal = TerminalState::new(24, 5);
    terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07");
    terminal
        .arm_agent_execution(51, "printf '\\ec'")
        .expect("fresh empty prompt can be armed");
    terminal.process_input(
        b"printf '\\ec'\r\n\x1b]133;C;id=ris-51;cmdline_url=printf%20%27%5Cec%27\x07",
    );

    terminal.process_input(b"\x1bc");

    assert!(
        terminal.command_records().is_empty(),
        "RIS still clears history"
    );
    let completed = terminal.take_completed_command_events();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].id, "ris-51");
    assert_eq!(completed[0].command.as_deref(), Some("printf '\\ec'"));
    assert_eq!(completed[0].agent_generation, Some(51));
    assert_eq!(completed[0].exit_code, None);
    assert!(!completed[0].output_available);
    assert_eq!(
        completed[0].completion_provenance,
        crate::block_mode::CompletionProvenance::BoundaryInferred
    );

    terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07echo next\r\n\x1b]133;C\x07next");
    terminal.process_input(b"\x1b]133;D;0;id=ris-51\x07");
    assert!(terminal.running_command().is_some());
    assert!(terminal.take_completed_command_events().is_empty());
    terminal.process_input(b"\x1b]133;D;0\x07");
    let next = terminal.take_completed_command_events();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].command.as_deref(), Some("echo next"));
}

#[test]
fn fresh_prompt_releases_an_agent_approval_that_never_reached_c() {
    let mut terminal = TerminalState::new(24, 5);
    terminal.process_input(b"\x1b]133;A;id=armed-61\x07$ \x1b]133;B;id=armed-61\x07");
    terminal
        .arm_agent_execution(61, "echo safe")
        .expect("fresh empty prompt can be armed");

    terminal.process_input(b"\x1b]133;A;id=next\x07$ ");

    let completed = terminal.take_completed_command_events();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].id, "armed-61");
    assert_eq!(completed[0].command.as_deref(), Some("echo safe"));
    assert_eq!(completed[0].agent_generation, Some(61));
    assert!(!completed[0].start_mark_seen);
    assert!(!completed[0].is_trusted_completion());
    assert_eq!(completed[0].exit_code, None);
}

#[test]
fn ris_releases_an_agent_approval_that_never_reached_c() {
    let mut terminal = TerminalState::new(24, 5);
    terminal.process_input(b"\x1b]133;A;id=armed-62\x07$ \x1b]133;B;id=armed-62\x07");
    terminal
        .arm_agent_execution(62, "echo safe")
        .expect("fresh empty prompt can be armed");

    terminal.process_input(b"\x1bc");

    let completed = terminal.take_completed_command_events();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].id, "armed-62");
    assert_eq!(completed[0].agent_generation, Some(62));
    assert!(!completed[0].start_mark_seen);
    assert!(!completed[0].is_trusted_completion());
}

#[test]
fn mismatched_c_releases_armed_agent_without_consuming_the_real_command_id() {
    let mut terminal = TerminalState::new(24, 5);
    terminal.process_input(b"\x1b]133;A;id=actual-63\x07$ \x1b]133;B;id=actual-63\x07");
    terminal
        .arm_agent_execution(63, "echo approved")
        .expect("fresh empty prompt can be armed");
    terminal
        .process_input(b"echo other\r\n\x1b]133;C;id=actual-63;cmdline_url=echo%20other\x07other");

    let abandoned = terminal.take_completed_command_events();
    assert_eq!(abandoned.len(), 1);
    assert_eq!(abandoned[0].command.as_deref(), Some("echo approved"));
    assert_eq!(abandoned[0].agent_generation, Some(63));
    assert!(!abandoned[0].start_mark_seen);

    terminal.process_input(b"\x1b]133;D;0;id=actual-63\x07");
    let actual = terminal.take_completed_command_events();
    assert_eq!(actual.len(), 1);
    assert_eq!(actual[0].command.as_deref(), Some("echo other"));
    assert_eq!(actual[0].agent_generation, None);
    assert!(actual[0].is_trusted_completion());
}

#[test]
fn agent_arm_rejects_input_before_pty_echo() {
    let mut terminal = TerminalState::new(24, 5);
    terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07");
    terminal.note_user_input(b"already queued");

    assert!(terminal.arm_agent_execution(1, "echo safe").is_err());
}

#[test]
fn agent_arm_fails_closed_when_the_prompt_anchor_is_unavailable() {
    let mut terminal = TerminalState::new(24, 5);
    terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07");
    terminal
        .command_records
        .back_mut()
        .expect("editing record")
        .command_start = None;

    assert!(terminal.arm_agent_execution(1, "echo safe").is_err());
}

#[test]
fn osc_133_truncated_command_is_never_reconstructed_as_exact() {
    let mut terminal = TerminalState::new(24, 4);
    terminal.process_input(b"\x1b]133;A\x07> \x1b]133;B\x07displayed editor text\r\n");
    terminal.process_input(
        b"\x1b]133;C;id=large;cmdline_url=unsafe-prefix;cmd_truncated=1;cwd_url=%2Ftmp\x07",
    );
    terminal.process_input(b"output\x1b]133;D;0;id=large\x07");

    let record = terminal.command_record("large").expect("semantic record");
    assert!(record.command.is_none());
    assert!(!record.command_exact);
    assert!(record.command_truncated);
    assert_eq!(record.cwd.as_deref(), Some("/tmp"));
}

#[test]
fn osc_133_truncated_flag_on_d_also_voids_the_command() {
    let mut terminal = TerminalState::new(24, 4);
    terminal.process_input(b"\x1b]133;A\x07> \x1b]133;B\x07displayed editor text\r\n");
    terminal.process_input(b"\x1b]133;C;id=late-flag;cmdline_url=unsafe-prefix\x07");
    terminal.process_input(b"output\x1b]133;D;0;id=late-flag;cmd_truncated=1\x07");

    let record = terminal
        .command_record("late-flag")
        .expect("semantic record");
    assert!(record.command.is_none());
    assert!(!record.command_exact);
    assert!(record.command_truncated);
    assert_eq!(record.exit_code, Some(0));
}

#[test]
fn osc_133_invalid_utf8_command_is_rejected_instead_of_accepting_a_prefix() {
    let mut terminal = TerminalState::new(24, 4);
    terminal.process_input(b"\x1b]133;A\x07> \x1b]133;B\x07shown command\r\n");
    terminal.process_input(b"\x1b]133;C;id=invalid-utf8;cmdline_url=echo%20safe%FFignored\x07");

    let record = terminal
        .command_record("invalid-utf8")
        .expect("semantic record");
    assert!(record.command.is_none());
    assert!(!record.command_exact);
    assert!(!record.command_truncated);
}

#[test]
fn osc_133_oversized_command_is_retained_only_as_truncated_metadata() {
    let mut terminal = TerminalState::new(24, 4);
    let oversized = "x".repeat(MAX_OSC_133_COMMAND_BYTES + 1);
    let lifecycle = format!(
        "\x1b]133;A\x07> \x1b]133;B\x07shown command\r\n\x1b]133;C;id=oversized;cmdline_url={oversized}\x07"
    );
    terminal.process_input(lifecycle.as_bytes());

    let record = terminal
        .command_record("oversized")
        .expect("semantic record");
    assert!(record.command.is_none());
    assert!(!record.command_exact);
    assert!(record.command_truncated);
}

#[test]
fn osc_133_invalid_or_oversized_ids_keep_the_terminal_local_identity() {
    let mut invalid = TerminalState::new(24, 4);
    invalid.process_input(b"\x1b]133;A\x07\x1b]133;C;id=prefix%FFsuffix\x07");
    let invalid_record = invalid.command_records().back().expect("semantic record");
    assert!(invalid_record.id.starts_with("local:"));
    assert!(invalid.command_record("prefix").is_none());

    let mut oversized = TerminalState::new(24, 4);
    let id = "i".repeat(MAX_OSC_133_ID_BYTES + 1);
    let lifecycle = format!("\x1b]133;A\x07\x1b]133;C;id={id}\x07");
    oversized.process_input(lifecycle.as_bytes());
    assert!(oversized
        .command_records()
        .back()
        .expect("semantic record")
        .id
        .starts_with("local:"));
}

#[test]
fn osc_133_decodes_kitty_command_and_percent_encoded_jsh_id() {
    let mut terminal = TerminalState::new(24, 4);
    terminal.process_input(b"\x1b]133;A\x07> \x1b]133;B\x07");
    terminal.process_input(b"shown command\r\n");
    terminal.process_input(b"\x1b]133;C;jsh_id=jsh%3A42;cmdline_url=printf%20%27a%3Bb%2Bc%27\x07");
    terminal.process_input(b"a;b+c\x1b]133;D;exit_status=3;jsh_id=jsh%3A42\x07");

    let record = terminal.command_record("jsh:42").expect("decoded id");
    assert_eq!(record.command.as_deref(), Some("printf 'a;b+c'"));
    assert_eq!(record.exit_code, Some(3));
    assert_eq!(
        terminal
            .command_output_text("jsh:42", 1024)
            .expect("output")
            .text,
        "a;b+c"
    );
}

#[test]
fn command_output_joins_soft_wraps_and_skips_wide_continuations() {
    let mut terminal = TerminalState::new(4, 4);
    terminal.process_input(b"\x1b]133;A\x07\x1b]133;C;jsh_id=wide\x07");
    terminal.process_input("ab界c".as_bytes());
    terminal.process_input(b"\x1b]133;D;0;jsh_id=wide\x07");

    let output = terminal
        .command_output_text("wide", 1024)
        .expect("wide output");
    assert_eq!(output.text, "ab界c");
    assert_eq!(output.total_bytes, "ab界c".len());
}

#[test]
fn bounded_command_output_keeps_utf8_safe_head_and_tail() {
    let mut terminal = TerminalState::new(32, 3);
    terminal.process_input(b"\x1b]133;A\x07\x1b]133;C;jsh_id=bounded\x07");
    terminal.process_input("甲乙丙丁戊己".as_bytes());
    terminal.process_input(b"\x1b]133;D;1;jsh_id=bounded\x07");

    let output = terminal
        .command_output_text("bounded", 12)
        .expect("bounded output");
    assert_eq!(output.text, "甲乙戊己");
    assert!(output.truncated);
    assert_eq!(output.total_bytes, "甲乙丙丁戊己".len());
    assert!(output.text.len() <= 12);
}

#[test]
fn command_output_preview_keeps_recent_rows_without_changing_completed_capture() {
    let mut terminal = TerminalState::new(32, 4);
    terminal.process_input(b"\x1b]133;A\x07\x1b]133;C;id=preview\x07");
    terminal.process_input("started 界".as_bytes());
    let record = terminal.command_record("preview").unwrap();
    let preview = terminal.command_output_preview(record, 8192).unwrap();
    assert_eq!(preview.text, "started 界");
    assert!(!preview.recent_rows_only);

    terminal.process_input(b"\r\n");
    for row in 0..160 {
        terminal.process_input(format!("row {row:03}\r\n").as_bytes());
    }
    terminal.process_input(b"recent progress");
    let record = terminal.command_record("preview").unwrap();
    let preview = terminal.command_output_preview(record, 8192).unwrap();
    assert_eq!(preview.text.lines().count(), 64);
    assert!(preview.text.starts_with("row 097\n"));
    assert!(preview.text.ends_with("recent progress"));
    assert!(preview.recent_rows_only);
    assert!(!preview.truncated);

    terminal.process_input(b"\x1b]133;D;0;id=preview\x07");
    let record = terminal.command_record("preview").unwrap();
    let preview = terminal.command_output_preview(record, 8192).unwrap();
    assert!(record.complete);
    assert!(preview.text.starts_with("started 界\n"));
    assert!(preview.text.ends_with("recent progress"));
    assert!(!preview.recent_rows_only);
    assert_eq!(
        preview.text,
        terminal.command_output_text("preview", 8192).unwrap().text
    );
}

#[test]
fn command_output_preview_uses_retained_live_rows_after_start_eviction() {
    let mut terminal = TerminalState::new(32, 3);
    terminal.set_max_scrollback(1);
    terminal.process_input(b"\x1b]133;A\x07\x1b]133;C;id=evicted-preview\x07");
    terminal.process_input(b"first\r\nsecond\r\nthird\r\nfourth\r\nfifth\r\nsixth");
    let record = terminal.command_record("evicted-preview").unwrap();
    let preview = terminal.command_output_preview(record, 8192).unwrap();
    assert!(preview.recent_rows_only);
    assert_eq!(preview.text, "third\nfourth\nfifth\nsixth");
    assert!(terminal
        .command_output_text("evicted-preview", 8192)
        .is_none());

    terminal.process_input(b"\x1b[?1049hOTHER SCREEN");
    let record = terminal.command_record("evicted-preview").unwrap();
    assert!(terminal.command_output_preview(record, 8192).is_none());
    terminal.process_input(b"\x1b[?1049l");
    let record = terminal.command_record("evicted-preview").unwrap();
    let preview = terminal.command_output_preview(record, 8192).unwrap();
    assert_eq!(preview.text, "third\nfourth\nfifth\nsixth");
}

#[test]
fn anchor_and_absolute_range_apis_preserve_soft_wrap_semantics() {
    let mut terminal = TerminalState::new(4, 3);
    terminal.process_input(b"abcde");

    let absolute = terminal
        .extract_absolute_text_range((0, 0), (1, 1), 1024)
        .expect("absolute range");
    assert_eq!(absolute.text, "abcde");

    let start = terminal.absolute_to_buffer_anchor((0, 0)).unwrap();
    let end = terminal.absolute_to_buffer_anchor((1, 1)).unwrap();
    assert_eq!(terminal.buffer_anchor_to_absolute(start), Some((0, 0)));
    assert_eq!(terminal.buffer_anchor_to_absolute(end), Some((1, 1)));
    assert_eq!(
        terminal
            .extract_text_range(start, end, 1024)
            .expect("line-id anchors")
            .text,
        "abcde"
    );
    assert_eq!(
        terminal
            .extract_text_by_line_ids(start.line_id, end.line_id, 1024)
            .expect("inclusive line-id range")
            .text,
        "abcde"
    );
}

#[test]
fn command_record_survives_output_eviction_but_anchors_report_unavailable() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.set_max_scrollback(1);
    terminal.process_input(b"\x1b]133;A\x07\x1b]133;C;jsh_id=evicted\x07");
    terminal.process_input(b"one\r\ntwo\r\nthree\r\nfour\r\n");
    terminal.process_input(b"\x1b]133;D;0;jsh_id=evicted\x07");

    assert!(terminal.command_record("evicted").is_some());
    assert!(terminal.command_output_text("evicted", 1024).is_none());
    assert!(!terminal.scroll_to_command("evicted"));
    let completed = terminal.take_completed_command_outputs();
    assert_eq!(completed.len(), 1);
    assert!(!completed[0].output_available);
}

#[test]
fn completed_snapshot_keeps_output_after_later_scrollback_eviction() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.set_max_scrollback(1);
    terminal.process_input(b"\x1b]133;A\x07\x1b]133;C;jsh_id=kept\x07");
    terminal.process_input(b"kept\r\n");
    terminal.process_input(b"\x1b]133;D;0;jsh_id=kept\x07");
    assert_eq!(
        terminal
            .command_output_text("kept", 1024)
            .expect("captured at D")
            .text,
        "kept\n"
    );

    terminal.process_input(b"later1\r\nlater2\r\nlater3\r\n");
    let prompt = terminal.command_record("kept").unwrap().prompt_start;
    assert!(terminal.buffer_anchor_to_absolute(prompt).is_none());
    assert_eq!(
        terminal
            .command_output_text("kept", 1024)
            .expect("snapshot survives eviction")
            .text,
        "kept\n"
    );
}

#[test]
fn clear_completed_blocks_keeps_live_records_and_monotonic_sequences() {
    let mut terminal = TerminalState::new(40, 8);
    emit_completed_block(&mut terminal, 0);
    emit_completed_block(&mut terminal, 1);
    // The still-editing prompt is PTY-owned live state; clearing must not
    // touch it. Buffer rows stay put in ember's adaptation (only the record
    // deque changes), so no anchor rebasing is needed at all.
    terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07draft");
    let live_sequence = terminal.command_records().back().unwrap().sequence;
    assert!(terminal.captured_command_output_bytes > 0);

    assert_eq!(terminal.clear_completed_blocks(), 2);

    assert_eq!(terminal.command_records().len(), 1);
    assert!(!terminal.command_records()[0].complete);
    assert_eq!(terminal.captured_command_output_bytes, 0);
    // The live lifecycle still completes normally afterwards.
    terminal.process_input(b"\r\n\x1b]133;C\x07new out\r\n\x1b]133;D;0\x07");
    let record = terminal.command_records().back().unwrap();
    assert!(record.complete);
    assert_eq!(record.sequence, live_sequence);
    assert_eq!(record.command.as_deref(), Some("draft"));
    // Sequences keep advancing, so a stale pre-clear UI id can never target a
    // record created after the clear.
    terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07next\r\n\x1b]133;C\x07\x1b]133;D;0\x07");
    assert!(terminal.command_records().back().unwrap().sequence > live_sequence);
}

#[test]
fn undo_clear_blocks_restores_records_in_order_ahead_of_newer_history() {
    let mut terminal = TerminalState::new(40, 8);
    emit_completed_block(&mut terminal, 0);
    emit_completed_block(&mut terminal, 1);
    let cleared_sequences: Vec<u64> = terminal
        .command_records()
        .iter()
        .map(|record| record.sequence)
        .collect();

    assert_eq!(terminal.clear_completed_blocks(), 2);
    assert!(terminal.command_records().is_empty());

    // Blocks completed after the clear stay newer; restored records re-enter
    // ahead of them (anvil/forge prepend semantics).
    emit_completed_block(&mut terminal, 2);

    assert_eq!(terminal.undo_clear_blocks(), 2);

    let commands: Vec<Option<&str>> = terminal
        .command_records()
        .iter()
        .map(|record| record.command.as_deref())
        .collect();
    assert_eq!(commands, vec![Some("cmd-0"), Some("cmd-1"), Some("cmd-2")]);
    let restored: Vec<u64> = terminal
        .command_records()
        .iter()
        .map(|record| record.sequence)
        .collect();
    assert_eq!(&restored[..2], &cleared_sequences[..]);
    // Captured output and exact provenance survived the round trip.
    assert!(terminal.captured_command_output_bytes > 0);
    assert_eq!(
        terminal
            .command_records()
            .iter()
            .filter(|record| record.complete)
            .count(),
        3
    );
    // The stash is single-level and consumed by the restore.
    assert_eq!(terminal.undo_clear_blocks(), 0);
}

#[test]
fn an_empty_clear_cannot_destroy_the_undo_stash() {
    let mut terminal = TerminalState::new(40, 8);
    emit_completed_block(&mut terminal, 0);

    assert_eq!(terminal.clear_completed_blocks(), 1);
    // A reflexive second clear finds nothing and must leave the stash alone
    // (anvil/forge semantics).
    assert_eq!(terminal.clear_completed_blocks(), 0);
    assert_eq!(terminal.undo_clear_blocks(), 1);
    assert_eq!(terminal.command_records().len(), 1);
    assert_eq!(terminal.undo_clear_blocks(), 0);
}

#[test]
fn undo_clear_blocks_enforces_the_record_cap_oldest_first() {
    let mut terminal = TerminalState::new(40, 8);
    for index in 0..MAX_COMMAND_MARKS {
        emit_completed_block(&mut terminal, index);
    }
    assert_eq!(terminal.command_records().len(), MAX_COMMAND_MARKS);
    let oldest_survivor = terminal.command_records()[1].sequence;
    assert_eq!(terminal.clear_completed_blocks(), MAX_COMMAND_MARKS);

    // One post-clear record pushes the restore one over the cap; the oldest
    // restored record is evicted exactly as a natural overflow would evict it.
    emit_completed_block(&mut terminal, MAX_COMMAND_MARKS);

    assert_eq!(terminal.undo_clear_blocks(), MAX_COMMAND_MARKS - 1);
    assert_eq!(terminal.command_records().len(), MAX_COMMAND_MARKS);
    assert_eq!(terminal.command_records()[0].sequence, oldest_survivor);
    let expected_newest = format!("cmd-{}", MAX_COMMAND_MARKS);
    assert_eq!(
        terminal
            .command_records()
            .back()
            .unwrap()
            .command
            .as_deref(),
        Some(expected_newest.as_str())
    );
}

#[test]
fn undo_clear_blocks_reapplies_the_captured_output_budget_oldest_first() {
    let mut terminal = TerminalState::new(8, 2);
    let per_record = MAX_COMPLETED_COMMAND_OUTPUT_BYTES;
    let records_per_budget = MAX_CAPTURED_COMMAND_OUTPUT_BYTES / per_record;
    for index in 0..records_per_budget * 2 {
        if index == records_per_budget {
            assert_eq!(terminal.clear_completed_blocks(), records_per_budget);
            assert_eq!(terminal.captured_command_output_bytes, 0);
        }
        emit_completed_block(&mut terminal, index);
        let record_index = terminal.command_records().len() - 1;
        terminal.store_captured_command_output(
            record_index,
            ExtractedText {
                text: "x".repeat(per_record),
                truncated: false,
                total_bytes: per_record,
            },
            None,
        );
        // Completion delivery is a separate bounded application queue.
        terminal.take_completed_command_events();
    }
    let live_sequence = terminal.command_records().back().unwrap().sequence;
    assert_eq!(terminal.undo_clear_blocks(), records_per_budget);
    let retained_bytes: usize = terminal
        .command_records()
        .iter()
        .filter_map(|record| record.captured_output.as_ref())
        .map(|output| output.text.len())
        .sum();
    assert_eq!(terminal.captured_command_output_bytes, retained_bytes);
    assert_eq!(retained_bytes, MAX_CAPTURED_COMMAND_OUTPUT_BYTES);
    assert_eq!(terminal.command_records().len(), records_per_budget * 2);
    assert!(terminal
        .command_records()
        .iter()
        .take(records_per_budget)
        .all(|record| record.captured_output.is_none()));
    assert!(terminal
        .command_records()
        .iter()
        .skip(records_per_budget)
        .all(|record| record.captured_output.is_some()));
    assert_eq!(
        terminal.command_records().back().unwrap().sequence,
        live_sequence
    );
    assert_eq!(terminal.undo_clear_blocks(), 0);
}

#[test]
fn local_command_identity_does_not_retarget_a_shell_named_record() {
    let mut terminal = TerminalState::new(24, 4);
    terminal.process_input(
        b"\x1b]133;A\x07\x1b]133;C;id=local:2;cmdline_url=first\x07one\x1b]133;D;0;id=local:2\x07",
    );
    let original_sequence = terminal.command_record("local:2").unwrap().sequence;
    terminal.take_completed_command_events();
    terminal.process_input(b"\x1b]133;A\x07\x1b]133;C;cmdline_url=second\x07two");
    let active_id = terminal.command_records().back().unwrap().id.clone();
    assert_ne!(active_id, "local:2");
    assert_eq!(
        terminal.command_record("local:2").unwrap().sequence,
        original_sequence
    );
    terminal.process_input(format!("\x1b]133;D;7;id={active_id}\x07").as_bytes());
    assert!(terminal.command_records().back().unwrap().complete);
    let completed = terminal.take_completed_command_events();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].id, active_id);
    assert_eq!(completed[0].exit_code, Some(7));
}

#[test]
fn hard_reset_drops_the_undo_stash_with_the_rest_of_block_history() {
    let mut terminal = TerminalState::new(40, 8);
    emit_completed_block(&mut terminal, 0);
    assert_eq!(terminal.clear_completed_blocks(), 1);

    terminal.process_input(b"\x1bc");

    assert_eq!(terminal.undo_clear_blocks(), 0);
    assert!(terminal.command_records().is_empty());
}

#[test]
fn captured_output_cache_evicts_oldest_payloads_at_session_cap() {
    let mut terminal = TerminalState::new(8, 2);
    for sequence in 0..65 {
        let lifecycle = format!(
            "\x1b]133;A\x07\x1b]133;C;jsh_id=cache-{sequence}\x07\x1b]133;D;0;jsh_id=cache-{sequence}\x07"
        );
        terminal.process_input(lifecycle.as_bytes());
        let index = terminal.command_records().len() - 1;
        terminal.store_captured_command_output(
            index,
            ExtractedText {
                text: "x".repeat(MAX_COMPLETED_COMMAND_OUTPUT_BYTES),
                truncated: false,
                total_bytes: MAX_COMPLETED_COMMAND_OUTPUT_BYTES,
            },
            None,
        );
    }

    assert!(terminal.captured_command_output_bytes <= MAX_CAPTURED_COMMAND_OUTPUT_BYTES);
    assert!(terminal
        .command_record("cache-0")
        .expect("metadata retained")
        .captured_output
        .is_none());
    assert!(terminal
        .command_record("cache-64")
        .expect("newest record")
        .captured_output
        .is_some());
}

#[test]
fn prompt_ready_requires_b_and_ends_at_c() {
    let mut terminal = TerminalState::new(8, 3);
    terminal.process_input(b"\x1b]133;A\x07");
    assert!(!terminal.shell_is_prompt_ready());
    terminal.process_input(b"$ \x1b]133;B\x07");
    assert!(terminal.shell_is_prompt_ready());
    terminal.process_input(b"cmd\r\n\x1b]133;C\x07");
    assert!(!terminal.shell_is_prompt_ready());
    assert!(terminal.running_duration_ms().is_some());
    terminal.process_input(b"\x1b]133;D;0\x07");
    assert!(!terminal.shell_is_prompt_ready());
    assert_eq!(terminal.running_duration_ms(), None);
}

#[test]
fn jump_to_prev_command_scrolls_into_history() {
    let mut terminal = TerminalState::new(8, 3);
    // Fill enough history that the first prompt rolls into scrollback.
    terminal.process_input(b"\x1b]133;A\x07$ a\n");
    terminal.process_input(b"out1\n");
    terminal.process_input(b"\x1b]133;A\x07$ b\n");
    terminal.process_input(b"out2\n");
    terminal.process_input(b"\x1b]133;A\x07$ c\n");

    // We should now have 3 marks. The latest one is on the live grid
    // (top of viewport in the live view), so jumping prev should scroll
    // up to land on the second prompt.
    assert!(terminal.command_marks.len() >= 2);
    let scroll_before = terminal.scroll_offset;
    let jumped = terminal.jump_to_prev_command();
    assert!(jumped, "expected jump_to_prev_command to succeed");
    assert!(
        terminal.scroll_offset > scroll_before,
        "scroll_offset should advance into scrollback"
    );
}

#[test]
fn semantic_command_jump_survives_a_noop_resize() {
    let mut terminal = TerminalState::new(8, 3);
    terminal.process_input(b"\x1b]133;A\x07$ first\r\n\x1b]133;C;id=first;cmdline_url=first\x07");
    terminal.process_input(b"one\r\ntwo\r\nthree\r\n\x1b]133;D;0;id=first\x07");
    terminal.process_input(b"later-1\r\nlater-2\r\nlater-3\r\n");

    let prompt = terminal
        .command_record("first")
        .expect("semantic command")
        .prompt_start;
    let target_row = terminal
        .buffer_anchor_to_absolute(prompt)
        .expect("prompt remains in scrollback")
        .0;

    assert!(terminal.scroll_to_command("first"));
    assert!(terminal.scroll_offset > 0);
    assert_eq!(terminal.viewport_row_to_absolute(0), target_row);
    let jumped_offset = terminal.scroll_offset;

    // This is the exact second half of the sidebar regression: the render
    // pass repeats unchanged dimensions after the jump.
    terminal.on_resize(8, 3);

    assert_eq!(terminal.scroll_offset, jumped_offset);
    assert_eq!(terminal.viewport_row_to_absolute(0), target_row);
}

#[test]
fn command_edge_anchor_resolves_retained_top_and_bottom_rows() {
    let mut terminal = TerminalState::new(8, 6);
    terminal.process_input(
        b"\x1b]133;A\x07$ first\r\n\x1b]133;C;id=first\x07one\r\ntwo\r\n\x1b]133;D;0;id=first\x07",
    );
    terminal.process_input(b"\x1b]133;A\x07$ second\x1b]133;C;id=second\x07");
    let first_prompt = terminal.command_record("first").unwrap().prompt_start;
    let second_prompt = terminal.command_record("second").unwrap().prompt_start;
    let normalize = |anchor: super::BufferAnchor| {
        if anchor.column >= 8 {
            anchor.line_id.saturating_add(1)
        } else {
            anchor.line_id
        }
    };

    assert_eq!(
        terminal.command_edge_anchor("first", false),
        Some(super::BufferAnchor {
            line_id: normalize(first_prompt),
            column: 0,
        })
    );
    assert_eq!(
        terminal.command_edge_anchor("first", true),
        Some(super::BufferAnchor {
            line_id: normalize(second_prompt).saturating_sub(1),
            column: 0,
        })
    );
}

#[test]
fn block_search_output_line_anchor_counts_soft_wraps_and_fails_closed_when_trimmed() {
    let mut terminal = TerminalState::new(5, 4);
    terminal.process_input(b"\x1b]133;A\x07\x1b]133;C;id=wrapped\x07");
    terminal.process_input(b"abcdefgh\r\nsecond\r\nthird");
    terminal.process_input(b"\x1b]133;D;0;id=wrapped\x07");

    let first = terminal
        .command_output_line_anchor("wrapped", 1)
        .expect("first logical output line");
    let second = terminal
        .command_output_line_anchor("wrapped", 2)
        .expect("second logical output line");
    let first_row = terminal.buffer_anchor_to_absolute(first).unwrap().0;
    let second_row = terminal.buffer_anchor_to_absolute(second).unwrap().0;
    assert_eq!(second_row, first_row + 2, "one soft wrap stays line one");
    let continuation = terminal
        .command_output_match_anchor("wrapped", 1, 5, 8)
        .expect("match begins on the soft-wrap continuation");
    assert_eq!(
        terminal.buffer_anchor_to_absolute(continuation).unwrap().0,
        first_row + 1
    );
    let crossing = terminal
        .command_output_match_anchor("wrapped", 1, 4, 6)
        .expect("cross-wrap match starts on the first physical row");
    assert_eq!(
        terminal.buffer_anchor_to_absolute(crossing).unwrap().0,
        first_row
    );
    assert!(terminal
        .command_output_match_anchor("wrapped", 1, 5, 9)
        .is_none());
    assert!(terminal
        .command_output_match_anchor("wrapped", 1, 6, 6)
        .is_none());
    assert!(terminal.command_output_line_anchor("wrapped", 0).is_none());
    assert!(terminal.command_output_line_anchor("wrapped", 4).is_none());

    terminal.set_max_scrollback(0);
    for _ in 0..12 {
        terminal.process_input(b"later\r\n");
    }
    assert!(terminal.command_output_line_anchor("wrapped", 2).is_none());
    assert!(terminal
        .command_output_match_anchor("wrapped", 1, 0, 1)
        .is_none());
}

#[test]
fn block_search_truncated_capture_does_not_reveal_synthetic_or_tail_coordinates() {
    let mut terminal = TerminalState::new(40, 24);
    terminal.process_input(b"\x1b]133;A\x07\x1b]133;C;id=capped\x07");
    for n in 0..20 {
        terminal.process_input(format!("original line {n:03}\r\n").as_bytes());
    }
    terminal.process_input(b"\x1b]133;D;0;id=capped\x07");
    let record = terminal.command_record("capped").unwrap();
    let captured = terminal
        .extract_text_range(
            record.output_start.unwrap(),
            record.output_end.unwrap(),
            100,
        )
        .unwrap();
    assert!(captured.truncated);
    assert!(captured.text.contains("019"));
    let lines = captured.text.lines().map(str::to_owned).collect::<Vec<_>>();
    terminal
        .command_records
        .iter_mut()
        .find(|record| record.id == "capped")
        .unwrap()
        .captured_output = Some(captured.clone());
    for (index, line) in lines.iter().enumerate() {
        if index == 0 || line.contains("truncated") || line.contains("019") {
            assert!(terminal
                .command_output_line_anchor("capped", index + 1)
                .is_none());
            assert!(terminal
                .command_output_match_anchor("capped", index + 1, 0, 3)
                .is_none());
        }
    }
    assert_eq!(
        terminal
            .command_record("capped")
            .unwrap()
            .captured_output
            .as_ref(),
        Some(&captured)
    );
    assert_eq!(
        terminal.command_output_text("capped", 100).unwrap(),
        captured
    );
    assert!(terminal.command_output_line_anchor("missing", 1).is_none());
}

#[test]
fn block_search_match_anchor_rejects_a_reversed_same_row_range() {
    let mut terminal = TerminalState::new(20, 4);
    terminal.process_input(b"\x1b]133;A\x07\x1b]133;C;id=corrupt\x07abc");
    terminal.process_input(b"\x1b]133;D;0;id=corrupt\x07");
    let line_id = terminal
        .command_record("corrupt")
        .and_then(|record| record.output_start)
        .expect("output anchor")
        .line_id;
    let record = terminal
        .command_records
        .iter_mut()
        .find(|record| record.id == "corrupt")
        .expect("mutable test record");
    record.output_start = Some(super::BufferAnchor { line_id, column: 4 });
    record.output_end = Some(super::BufferAnchor { line_id, column: 2 });

    assert!(terminal
        .command_output_match_anchor("corrupt", 1, 0, 1)
        .is_none());
}

#[test]
fn jump_to_next_command_returns_to_live_view() {
    let mut terminal = TerminalState::new(8, 3);
    terminal.process_input(b"\x1b]133;A\x07a\n");
    terminal.process_input(b"out\n");
    terminal.process_input(b"\x1b]133;A\x07b\n");
    terminal.process_input(b"out\n");

    // Scroll up far enough that we're definitely above the latest mark.
    terminal.scroll(10);
    assert!(terminal.scroll_offset > 0);

    // Next-command jump should bring us back to the live tail.
    let jumped = terminal.jump_to_next_command();
    assert!(jumped);
    assert_eq!(terminal.scroll_offset, 0);
}

#[test]
fn pending_wrap_not_set_when_autowrap_disabled() {
    let mut terminal = TerminalState::new(3, 3);

    // Disable autowrap (DECRST 7), then overflow the row.
    terminal.process_input(b"\x1b[?7l");
    terminal.process_input(b"abcd");

    // Without autowrap the last column is overwritten in place.
    assert_eq!(terminal.vt.screen.cursor_row, 0);
    assert_eq!(terminal.vt.screen.cursor_col, 2);
    assert_eq!(terminal.vt.screen.grid[0][2].character, 'd');
}

#[test]
fn decrc_restores_pending_wrap_so_right_prompt_does_not_drop_cursor() {
    // Repro for the starship cmd_duration / RPROMPT issue:
    // 左 prompt 后 ESC 7,移到右侧写满末列(置位 pending_wrap),
    // ESC 8 恢复光标。VT510 规范下 DECRC 必须恢复保存时的 Last Column
    // Flag(此处为 false),否则后续字符(zsh-autosuggestions ghost text)
    // 会立刻触发换行,在屏底引发滚动,看上去光标多下移一行。
    let mut terminal = TerminalState::new(6, 3); // 6 cols × 3 rows

    // 左 prompt 写到第 0 行第 2 列,保存光标(pending_wrap=false)
    terminal.process_input(b"P>");
    terminal.process_input(b"\x1b7");
    assert_eq!(terminal.vt.screen.cursor_row, 0);
    assert_eq!(terminal.vt.screen.cursor_col, 2);
    assert!(!terminal.vt.screen.pending_wrap);

    // 移到末列写入,触发 pending_wrap(末列延迟换行)
    terminal.process_input(b"\x1b[6GR");
    assert_eq!(terminal.vt.screen.cursor_row, 0);
    assert_eq!(terminal.vt.screen.cursor_col, 5);
    assert!(terminal.vt.screen.pending_wrap);

    // 恢复光标:应同时恢复 pending_wrap=false
    terminal.process_input(b"\x1b8");
    assert_eq!(terminal.vt.screen.cursor_row, 0);
    assert_eq!(terminal.vt.screen.cursor_col, 2);
    assert!(
        !terminal.vt.screen.pending_wrap,
        "DECRC must restore the Last Column Flag"
    );

    // 下一字符不应再触发换行
    terminal.process_input(b"x");
    assert_eq!(terminal.vt.screen.cursor_row, 0);
    assert_eq!(terminal.vt.screen.cursor_col, 3);
    assert_eq!(terminal.vt.screen.grid[0][2].character, 'x');
}

#[test]
fn osc_hash_color_specs_reject_non_ascii_without_changing_ascii_parsing() {
    for spec in ["#aéabc", "#abcéd", "#a💡b", "#界abc", "#éabcd"] {
        assert_eq!(spec.len(), 7, "exercise six-byte color payloads");
        assert_eq!(TerminalState::parse_color_spec(spec), None, "{spec}");
    }
    for (spec, expected) in [
        ("#0123aB", Some((1, 35, 171))),
        ("#ABCDEF", Some((171, 205, 239))),
        ("#+1+2+3", Some((1, 2, 3))),
        ("#12345", None),
        ("#1234567", None),
        ("#gg0000", None),
    ] {
        assert_eq!(TerminalState::parse_color_spec(spec), expected, "{spec}");
    }
}

#[test]
fn osc_4_sets_queries_and_resets_palette_entries() {
    let mut terminal = TerminalState::new(8, 2);

    // Set index 1 via hex spec and index 2 via rgb spec in one sequence.
    terminal.process_input(b"\x1b]4;1;#ff0000;2;rgb:00/ff/00\x1b\\");
    assert_eq!(terminal.colors.dynamic_palette[1], Some((255, 0, 0)));
    assert_eq!(terminal.colors.dynamic_palette[2], Some((0, 255, 0)));

    // Query returns the override for set slots and xterm defaults otherwise.
    std::mem::take(&mut terminal.output_buffer);
    terminal.process_input(b"\x1b]4;1;?\x1b\\");
    let response = std::mem::take(&mut terminal.output_buffer);
    assert_eq!(
        String::from_utf8_lossy(&response),
        "\x1b]4;1;rgb:ffff/0000/0000\x1b\\"
    );
    terminal.process_input(b"\x1b]4;231;?\x1b\\");
    let response = std::mem::take(&mut terminal.output_buffer);
    assert_eq!(
        String::from_utf8_lossy(&response),
        "\x1b]4;231;rgb:ffff/ffff/ffff\x1b\\"
    );

    // OSC 104 with indices resets only those; empty resets everything.
    terminal.process_input(b"\x1b]104;1\x1b\\");
    assert_eq!(terminal.colors.dynamic_palette[1], None);
    assert_eq!(terminal.colors.dynamic_palette[2], Some((0, 255, 0)));
    terminal.process_input(b"\x1b]104\x1b\\");
    assert!(terminal
        .colors
        .dynamic_palette
        .iter()
        .all(|slot| slot.is_none()));
}

#[test]
fn osc_110_to_112_reset_dynamic_colors() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1b]10;#010203\x1b\\");
    terminal.process_input(b"\x1b]11;#040506\x1b\\");
    terminal.process_input(b"\x1b]12;#070809\x1b\\");
    assert_eq!(terminal.colors.dynamic_fg, Some((1, 2, 3)));
    assert_eq!(terminal.colors.dynamic_bg, Some((4, 5, 6)));
    assert_eq!(terminal.colors.dynamic_cursor_color, Some((7, 8, 9)));

    terminal.process_input(b"\x1b]110\x1b\\");
    terminal.process_input(b"\x1b]111\x1b\\");
    terminal.process_input(b"\x1b]112\x1b\\");
    assert_eq!(terminal.colors.dynamic_fg, None);
    assert_eq!(terminal.colors.dynamic_bg, None);
    assert_eq!(terminal.colors.dynamic_cursor_color, None);
}

// --- click-to-place-cursor ------------------------------------------------
//
// The arithmetic lives in `jterm_core::click_cursor`; what these pin is the
// terminal's half of the contract — which cells count as the editable span,
// and which states refuse the click outright.

/// A prompt with `cmd` typed at it and the cursor left at the end.
fn terminal_at_prompt(cols: usize, rows: usize, cmd: &str) -> TerminalState {
    let mut terminal = TerminalState::new(cols, rows);
    terminal.process_input(b"\x1b]133;A\x1b\\$ \x1b]133;B\x1b\\");
    terminal.process_input(cmd.as_bytes());
    terminal
}

#[test]
fn a_click_left_of_the_cursor_walks_back_to_it() {
    let terminal = terminal_at_prompt(32, 4, "echo hello");
    // "$ echo hello" — cursor sits at column 12, the click lands on the `h`.
    assert_eq!(terminal.get_cursor_pos(), (0, 12));
    assert_eq!(
        terminal.click_cursor_move(0, 7, true),
        b"\x1b[D".repeat(5),
        "five characters back from the end of `hello`"
    );
}

#[test]
fn a_click_past_the_command_stops_at_its_end() {
    // The dangerous direction: in jsh a `Right` at end-of-buffer accepts the
    // inline suggestion, so clicking the empty space after a command must not
    // spend a single extra arrow.
    let terminal = terminal_at_prompt(32, 4, "echo hi");
    assert!(
        terminal.click_cursor_move(0, 30, true).is_empty(),
        "the cursor is already at the end of the input"
    );

    // With the cursor moved back inside the command, the same click may only
    // travel as far as its last character.
    let mut terminal = terminal;
    terminal.process_input(b"\x1b[D\x1b[D\x1b[D");
    assert_eq!(terminal.get_cursor_pos(), (0, 6));
    assert_eq!(terminal.click_cursor_move(0, 30, true), b"\x1b[C".repeat(3));
}

/// A prompt with `typed` at it and `ghost` painted past the cursor the way a
/// fish-style shell previews a completion.
///
/// The byte shape is jsh's own, captured from the running shell: the
/// suggestion in ANSI colour 8, then the cursor parked back at the end of the
/// typed text with CHA.
fn terminal_with_suggestion(cols: usize, rows: usize, typed: &str, ghost: &str) -> TerminalState {
    let mut terminal = terminal_at_prompt(cols, rows, typed);
    let (_, col) = terminal.get_cursor_pos();
    terminal.process_input(format!("\x1b[38;5;8m{ghost}\x1b[0m\x1b[{}G", col + 1).as_bytes());
    terminal
}

#[test]
fn an_inline_suggestion_is_not_part_of_the_input() {
    // The whole reason the span has to end where the *buffer* ends: those grey
    // cells are a preview, and every `Right` spent on them is jsh accepting a
    // command the user never typed.
    let terminal = terminal_with_suggestion(32, 4, "echo he", "llo world");
    assert_eq!(terminal.get_cursor_pos(), (0, 9));

    assert!(
        terminal.click_cursor_move(0, 30, true).is_empty(),
        "clicking the empty space past the suggestion must not accept it"
    );
    assert!(
        terminal.click_cursor_move(0, 12, true).is_empty(),
        "nor may clicking the suggestion itself, which is not a place to edit"
    );
    assert_eq!(
        terminal.click_cursor_move(0, 5, true),
        b"\x1b[D".repeat(4),
        "moving back into what was really typed still works"
    );
}

/// A prompt with `typed` at it, a right-aligned decoration painted flush with
/// the terminal's right edge (the way jsh and fish show the previous command's
/// duration), and the cursor back at the end of the typed text.
fn terminal_with_rprompt(cols: usize, rows: usize, typed: &str, rprompt: &str) -> TerminalState {
    let mut terminal = terminal_at_prompt(cols, rows, typed);
    let (_, col) = terminal.get_cursor_pos();
    terminal.process_input(
        format!(
            "\x1b[{}G\x1b[33m{rprompt}\x1b[0m\x1b[{}G",
            cols - rprompt.chars().count() + 1,
            col + 1
        )
        .as_bytes(),
    );
    terminal
}

#[test]
fn a_right_aligned_duration_is_not_part_of_the_input() {
    // jsh keeps its last suggestion even while the cursor sits mid-buffer —
    // it just stops drawing it. Arrows sent past the buffer end would accept
    // that invisible text, so the span must stop at the typed command, not at
    // the duration display parked against the right edge.
    let mut terminal = terminal_with_rprompt(32, 4, "echo hello", "2.3s");
    terminal.process_input(b"\x1b[D\x1b[D\x1b[D\x1b[D\x1b[D");
    assert_eq!(terminal.get_cursor_pos(), (0, 7));

    assert_eq!(
        terminal.click_cursor_move(0, 30, true),
        b"\x1b[C".repeat(5),
        "a click on the duration walks to the end of the command and stops"
    );
    assert_eq!(
        terminal.click_cursor_move(0, 20, true),
        b"\x1b[C".repeat(5),
        "so does a click in the gap before it"
    );
}

#[test]
fn an_interior_gap_away_from_the_edge_stays_reachable() {
    // The decoration rule must not eat genuine input: a wide run of spaces
    // inside a command whose tail stops short of the right edge is buffer.
    let mut terminal = terminal_at_prompt(40, 4, "echo 'a          b'");
    terminal.process_input(b"\x1b[D".repeat(15).as_slice());
    assert_eq!(terminal.get_cursor_pos(), (0, 6));
    assert_eq!(
        terminal.click_cursor_move(0, 38, true),
        b"\x1b[C".repeat(15),
        "clicking past the command still reaches its real end"
    );
}

#[test]
fn ordinary_text_past_the_cursor_is_still_reachable() {
    // The mirror image: text right of the cursor that is *not* suggestion-
    // styled belongs to the buffer, so a click must still travel to it.
    let mut terminal = terminal_at_prompt(32, 4, "echo hello");
    terminal.process_input(b"\x1b[D\x1b[D\x1b[D\x1b[D\x1b[D");
    assert_eq!(terminal.get_cursor_pos(), (0, 7));
    assert_eq!(terminal.click_cursor_move(0, 30, true), b"\x1b[C".repeat(5));
}

#[test]
fn a_click_on_the_prompt_goes_to_the_start_of_the_line() {
    let terminal = terminal_at_prompt(32, 4, "ls");
    // Column 0 is the prompt itself. Clamping to the line start is what a
    // line editor does with the surplus `Left`s anyway.
    assert_eq!(terminal.click_cursor_move(0, 0, true), b"\x1b[D".repeat(4));
}

#[test]
fn a_click_in_a_completed_block_preserves_the_live_cursor() {
    let mut terminal = TerminalState::new(32, 4);
    terminal.process_input(b"completed output\r\n");
    terminal.process_input(b"\x1b]133;A\x1b\\$ \x1b]133;B\x1b\\echo hello");
    assert_eq!(terminal.get_cursor_pos(), (1, 12));
    assert!(
        terminal.click_cursor_move(0, 7, true).is_empty(),
        "history interaction must not synthesize Left/Home for the live editor"
    );
    assert_eq!(
        terminal.click_cursor_move(1, 7, true),
        b"\x1b[D".repeat(5),
        "click-to-place remains active on the current input row"
    );
}

#[test]
fn a_click_follows_a_soft_wrap_onto_the_previous_row() {
    // 10 columns: "$ " plus 12 characters wraps onto a second row.
    let terminal = terminal_at_prompt(10, 4, "abcdefghijkl");
    assert_eq!(terminal.get_cursor_pos(), (1, 4));
    // Click the `c` on the first row: 4 back to the row start, then the 6
    // remaining cells of row 0.
    assert_eq!(terminal.click_cursor_move(0, 4, true), b"\x1b[D".repeat(10));
}

#[test]
fn wide_characters_cost_one_arrow_each() {
    let terminal = terminal_at_prompt(32, 4, "echo 你好世界");
    // "$ echo " is 7 cells, then four CJK characters occupy 8 cells.
    assert_eq!(terminal.get_cursor_pos(), (0, 15));
    assert_eq!(
        terminal.click_cursor_move(0, 7, true),
        b"\x1b[D".repeat(4),
        "four characters, not the eight cells they cover"
    );
}

#[test]
fn a_disabled_config_sends_nothing() {
    let terminal = terminal_at_prompt(32, 4, "echo hello");
    assert!(terminal.click_cursor_move(0, 7, false).is_empty());
}

#[test]
fn a_running_command_keeps_the_click() {
    // OSC 133 C means a foreground program owns the PTY. Its arrows are its
    // own business — a pager would read them as scrolling.
    let mut terminal = terminal_at_prompt(32, 4, "less big.log");
    terminal.process_input(b"\x1b]133;C\x1b\\");
    assert!(terminal.click_cursor_move(0, 7, true).is_empty());
}

#[test]
fn mouse_reporting_and_the_alternate_screen_keep_the_click() {
    let mut terminal = terminal_at_prompt(32, 4, "echo hello");
    terminal.process_input(b"\x1b[?1000h");
    assert!(terminal.click_cursor_move(0, 7, true).is_empty());
    terminal.process_input(b"\x1b[?1000l");
    assert!(!terminal.click_cursor_move(0, 7, true).is_empty());

    terminal.process_input(b"\x1b[?1049h");
    assert!(terminal.click_cursor_move(0, 7, true).is_empty());
}

#[test]
fn scrolled_back_clicks_are_history_not_input() {
    let mut terminal = terminal_at_prompt(20, 3, "echo hello");
    // Fill the scrollback so there is something to scroll into, then walk up.
    terminal.process_input(b"\r\nfiller\r\nfiller\r\nfiller\r\n");
    terminal.scroll_offset = 1;
    assert!(
        terminal.click_cursor_move(0, 3, true).is_empty(),
        "viewport rows no longer line up with grid rows"
    );
}

#[test]
fn application_cursor_keys_switch_the_arrow_encoding() {
    let mut terminal = terminal_at_prompt(32, 4, "echo hello");
    terminal.process_input(b"\x1b[?1h");
    assert_eq!(terminal.click_cursor_move(0, 11, true), b"\x1bOD".to_vec());
}

#[test]
fn a_terminal_inside_its_mutex_is_not_at_the_mutex_address() {
    // Click-to-place-cursor tags its bytes with the address of the
    // `&mut TerminalState` the renderer holds, and the router finds the owning
    // session by that tag. Matching it against `Arc::as_ptr` — the address of
    // the `Mutex` — silently dropped every move, because the payload does not
    // start at the lock. `data_ptr()` is the one that lines up.
    let terminal = std::sync::Arc::new(parking_lot::Mutex::new(TerminalState::new(8, 2)));
    let mutex_address = std::sync::Arc::as_ptr(&terminal) as usize;
    let payload_address = terminal.data_ptr() as usize;
    assert_ne!(mutex_address, payload_address);

    let guard = terminal.lock();
    assert_eq!(&*guard as *const TerminalState as usize, payload_address);
}

/// What the grid renderer actually paints for a row: `build_row_instances`
/// skips continuation cells, so they show as bare background regardless of
/// what the cell holds.
fn rendered_row(terminal: &TerminalState, row: usize) -> String {
    terminal.vt.screen.grid[row]
        .iter()
        .map(|cell| {
            if cell.flags.wide_continuation() {
                ' '
            } else {
                cell.character
            }
        })
        .collect::<String>()
        .trim_end()
        .to_string()
}

/// Every half of a double-width character must have its partner: the renderer
/// skips continuation cells and paints `wide()` cells two columns wide, so a
/// stranded half either hides the character in its cell or overpaints the
/// neighbouring one — and the next write there blanks a good cell while
/// repairing the pair.
fn wide_pairing_violation(terminal: &TerminalState) -> Option<String> {
    let (rows, cols) = (
        terminal.vt.screen.grid.rows(),
        terminal.vt.screen.grid.row_len(),
    );
    for row in 0..rows {
        for col in 0..cols {
            let cell = terminal.vt.screen.grid[row][col];
            if cell.flags.wide()
                && (col + 1 >= cols
                    || !terminal.vt.screen.grid[row][col + 1]
                        .flags
                        .wide_continuation())
            {
                return Some(format!(
                    "row {row} col {col}: wide {:?} alone",
                    cell.character
                ));
            }
            if cell.flags.wide_continuation()
                && (col == 0 || !terminal.vt.screen.grid[row][col - 1].flags.wide())
            {
                return Some(format!(
                    "row {row} col {col}: continuation alone, holding {:?}",
                    cell.character
                ));
            }
        }
    }
    None
}

#[test]
fn ascii_typed_over_a_wide_character_is_not_erased_by_the_next_write() {
    // The reported bug: typing ASCII into a TUI line that already holds CJK
    // made characters render as bare background. The fast ASCII path cleared
    // the flags of the cells it wrote but not the continuation half it
    // stranded one column further right, and the very next `put_char` there
    // blanked its left neighbour while repairing that pair.
    let mut terminal = TerminalState::new(8, 1);
    terminal.process_input("好".as_bytes());
    terminal.process_input("\x1b[1Ga好".as_bytes());

    assert_eq!(rendered_row(&terminal, 0), "a好");
    assert_eq!(wide_pairing_violation(&terminal), None);
}

#[test]
fn ascii_typed_over_a_continuation_cell_clears_the_stranded_lead() {
    // Overwriting the right half of a wide character used to leave its lead
    // behind, still flagged `wide()`, painting a double-width glyph across the
    // ASCII that replaced it.
    let mut terminal = TerminalState::new(8, 1);
    terminal.process_input("好".as_bytes());
    terminal.process_input(b"\x1b[2Gab");

    assert!(!terminal.vt.screen.grid[0][0].flags.wide());
    assert_eq!(rendered_row(&terminal, 0), " ab");
    assert_eq!(wide_pairing_violation(&terminal), None);
}

#[test]
fn a_wide_character_landing_on_a_wide_lead_clears_the_stranded_continuation() {
    // `put_char` repaired the cell it wrote but not the one it claims as its
    // own continuation: landing that continuation on somebody else's lead
    // stranded *their* continuation one column further right.
    let mut terminal = TerminalState::new(8, 1);
    terminal.process_input(b"\x1b[4G");
    terminal.process_input("好".as_bytes());
    terminal.process_input(b"\x1b[3G");
    terminal.process_input("的".as_bytes());

    assert!(!terminal.vt.screen.grid[0][4].flags.wide_continuation());
    assert_eq!(wide_pairing_violation(&terminal), None);
}

#[test]
fn deleting_half_a_wide_character_takes_the_other_half() {
    // DCH shifted the surviving continuation half left into the deleted
    // column, where the next write blanked the character before it.
    let mut terminal = TerminalState::new(8, 1);
    terminal.process_input("ab好cd".as_bytes());
    terminal.process_input(b"\x1b[3G\x1b[1P");
    assert_eq!(wide_pairing_violation(&terminal), None);

    terminal.process_input("\x1b[3G好".as_bytes());
    assert_eq!(rendered_row(&terminal, 0), "ab好 d");
    assert_eq!(wide_pairing_violation(&terminal), None);
}

#[test]
fn inserting_inside_a_wide_character_clears_both_halves() {
    // ICH cannot keep a character whose halves the shift would separate.
    let mut terminal = TerminalState::new(8, 1);
    terminal.process_input("a好b".as_bytes());
    terminal.process_input(b"\x1b[3G\x1b[1@");

    assert!(!terminal.vt.screen.grid[0][1].flags.wide());
    assert_eq!(rendered_row(&terminal, 0), "a   b");
    assert_eq!(wide_pairing_violation(&terminal), None);
}

#[test]
fn narrowing_past_a_wide_character_clears_its_lead_half() {
    let mut terminal = TerminalState::new(6, 1);
    terminal.process_input("a好".as_bytes());
    assert!(terminal.vt.screen.grid[0][1].flags.wide());

    terminal.on_resize(2, 1);

    assert!(!terminal.vt.screen.grid[0][1].flags.wide());
    assert_eq!(wide_pairing_violation(&terminal), None);
}

#[test]
fn wide_pairing_survives_random_in_place_redraws() {
    // TUIs redraw a line in place over whatever the row held before, so every
    // combination of narrow and wide writes, erases, shifts and resizes has to
    // leave the grid's double-width pairing intact. This sweep is what found
    // the cases above; keeping it guards the paths that share the repair.
    const COLS: usize = 10;
    const ROWS: usize = 3;
    let cjk = ['的', '好', '起'];
    let ascii = ["a", "bc", "rep", "x"];

    for seed in 1..3000u64 {
        let mut rng = seed | 1;
        let mut next = move |n: u64| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng % n
        };
        let mut terminal = TerminalState::new(COLS, ROWS);
        let mut log = Vec::new();
        for _ in 0..14 {
            let op = match next(12) {
                0 | 1 => cjk[next(3) as usize].to_string(),
                2 | 3 => ascii[next(4) as usize].to_string(),
                4 => format!("\x1b[{}G", next(COLS as u64) + 1),
                5 => format!("\x1b[{}K", next(3)),
                6 => format!("\x1b[{}X", next(3) + 1),
                7 => format!("\x1b[{}@", next(3) + 1),
                8 => format!("\x1b[{}P", next(3) + 1),
                9 => ["\x1b[4h", "\x1b[4l", "\r\n", "\x1b[H"][next(4) as usize].to_string(),
                10 => format!("resize:{}x{}", next(6) + 4, next(3) + 1),
                _ => format!("\x1b[{}C", next(3) + 1),
            };
            log.push(op.clone());
            match op.strip_prefix("resize:") {
                Some(dims) => {
                    let (cols, rows) = dims.split_once('x').expect("resize op shape");
                    terminal.on_resize(cols.parse().expect("cols"), rows.parse().expect("rows"));
                }
                None => terminal.process_input(op.as_bytes()),
            }
            if let Some(violation) = wide_pairing_violation(&terminal) {
                panic!("{violation} after {log:?}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// OSC 133 decoder parity with `jterm_core::parser::CommandMeta::from_fields`.
//
// Ember owns its decoder, and the shared parser's own doc says its key aliases
// follow this one. Where the two disagree about the same packet, one of them is
// wrong — and ember's half now also decides whether a durable journal
// lifecycle token exists, so a divergence here is not cosmetic.
// ---------------------------------------------------------------------------

/// One live jsh `C` packet, byte-shaped like the ones jsh emits today.
fn jsh_start_packet(id: &str) -> Vec<u8> {
    format!(
        "\x1b]133;C;id={id};session_id=probe-session-1;seq=7;\
         started_at_ms=1788571993465;cmdline_url=echo%20hello-journal;\
         cwd_url=%2Fhome%2Fyj%2Fprojects%2Fjsh\x07"
    )
    .into_bytes()
}

#[test]
fn osc_133_start_identity_is_read_only_from_the_c_mark() {
    // jsh sends `session_id`, `seq` and `started_at_ms` on `C` and none of
    // them on `D`. Reading them at `D` too would let a completion packet mint
    // an `ExecutionLifecycle` for a Start generation this terminal never
    // observed — and that token is the capability that authorizes writing the
    // captured output into the shell's own journal.
    let mut terminal = TerminalState::new(40, 6);
    terminal.process_input(b"\x1b]133;A\x07$ ");
    terminal.process_input(&jsh_start_packet("jsh-b8c6f0d1-1"));
    terminal.process_input(b"hello-journal\r\n");
    terminal.process_input(
        b"\x1b]133;D;0;id=jsh-b8c6f0d1-1;session_id=attacker;seq=99;\
          started_at_ms=1;duration_ms=0;cwd_url=%2Fhome%2Fyj%2Fprojects%2Fjsh\x07",
    );

    let record = terminal
        .command_record("jsh-b8c6f0d1-1")
        .expect("shell-named record");
    assert_eq!(record.session_id.as_deref(), Some("probe-session-1"));
    assert_eq!(record.seq, Some(7));
    assert_eq!(record.started_at_ms, Some(1_788_571_993_465));

    let events = terminal.take_completed_command_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].session_id.as_deref(), Some("probe-session-1"));
    assert_eq!(events[0].seq, Some(7));
    assert_eq!(events[0].started_at_ms, Some(1_788_571_993_465));

    // The same three slots on a `D` whose `C` carried none of them stay
    // absent: there is nothing for them to have come from.
    let mut d_only = TerminalState::new(40, 6);
    d_only.process_input(b"\x1b]133;A\x07$ \x1b]133;C;id=jsh-d-only-1\x07");
    d_only.process_input(
        b"\x1b]133;D;0;id=jsh-d-only-1;session_id=probe-session-1;seq=7;\
          started_at_ms=1788571993465\x07",
    );
    let record = d_only
        .command_record("jsh-d-only-1")
        .expect("shell-named record");
    assert_eq!(record.session_id, None);
    assert_eq!(record.seq, None);
    assert_eq!(record.started_at_ms, None);
}

#[test]
fn a_repeated_c_mark_cannot_rebind_an_observed_start_identity() {
    // jsh emits exactly one `C` per execution. A second one carrying a
    // different identity would otherwise re-point the durable capability at a
    // Start generation the already-running output does not belong to.
    let mut terminal = TerminalState::new(40, 6);
    terminal.process_input(b"\x1b]133;A\x07$ ");
    terminal.process_input(&jsh_start_packet("jsh-b8c6f0d1-1"));
    terminal.process_input(
        b"\x1b]133;C;id=jsh-b8c6f0d1-1;session_id=other-session;seq=99;\
          started_at_ms=2\x07",
    );

    let record = terminal
        .command_record("jsh-b8c6f0d1-1")
        .expect("shell-named record");
    assert_eq!(record.session_id.as_deref(), Some("probe-session-1"));
    assert_eq!(record.seq, Some(7));
    assert_eq!(record.started_at_ms, Some(1_788_571_993_465));
}

#[test]
fn a_repeated_truncation_disclosure_cannot_re_enable_replay() {
    // `command_truncated` is ember's re-run gate. Last-wins let a second
    // `cmd_truncated=0` clear a disclosure the honest first one had set, and
    // the block-card menu then offered to re-run a command it only has a
    // prefix of.
    for payload in [
        &b"\x1b]133;C;id=trunc;cmd_truncated=1;cmd_truncated=0\x07"[..],
        &b"\x1b]133;C;id=trunc;cmd_truncated=1;command_truncated=0\x07"[..],
        // Aliases in the other order are equally ambiguous.
        &b"\x1b]133;C;id=trunc;command_truncated=0;cmd_truncated=1\x07"[..],
    ] {
        let mut terminal = TerminalState::new(24, 4);
        terminal.process_input(b"\x1b]133;A\x07$ ");
        terminal.process_input(payload);
        let record = terminal.command_record("trunc").expect("record");
        assert!(record.command_truncated, "{payload:?}");
        assert!(record.command.is_none(), "{payload:?}");
        assert!(!record.command_exact, "{payload:?}");
        assert_eq!(
            crate::block_mode::rerun_disabled_reason(
                record.command_exact,
                record.command_truncated,
                false,
            ),
            Some("The recorded command was shortened and cannot be re-run"),
            "{payload:?}"
        );
    }
}

#[test]
fn an_unknown_truncation_value_fails_closed_and_a_and_b_honour_the_disclosure() {
    // "The producer sent the disclosure but did not encode its state" is not
    // the same as "the command is complete". And the flag used to be parsed on
    // every mark and applied on none but `C`/`D`, so a shell that disclosed the
    // shortening at `A` or `B` left an ordinary-looking exact command behind.
    let mut unknown = TerminalState::new(24, 4);
    unknown.process_input(b"\x1b]133;A\x07$ \x1b]133;C;id=u;cmd_truncated=maybe\x07");
    let record = unknown.command_record("u").expect("record");
    assert!(record.command_truncated);
    assert!(!record.command_exact);

    for mark in ["A", "B"] {
        let mut terminal = TerminalState::new(24, 4);
        terminal.process_input(format!("\x1b]133;{mark};cmd_truncated=1\x07").as_bytes());
        terminal.process_input(b"\x1b]133;C;id=late\x07");
        let record = terminal.command_record("late").expect("record");
        assert!(record.command_truncated, "mark {mark}");
        assert!(record.command.is_none(), "mark {mark}");
        assert!(!record.command_exact, "mark {mark}");
    }

    // An explicit, unrepeated `0` still means "complete".
    let mut complete = TerminalState::new(24, 4);
    complete.process_input(
        b"\x1b]133;A\x07$ \x1b]133;C;id=ok;cmd_truncated=0;cmdline_url=echo%20hi\x07",
    );
    let record = complete.command_record("ok").expect("record");
    assert!(!record.command_truncated);
    assert!(record.command_exact);
    assert_eq!(record.command.as_deref(), Some("echo hi"));
}

#[test]
fn a_repeated_osc_133_slot_degrades_to_absent_instead_of_last_wins() {
    // Aliases name one semantic slot. The payload is untrusted PTY output, so
    // a second spelling must not overwrite the first: that is how a journal
    // correlation id, a command, a cwd or a duration gets replaced after the
    // honest value has already been read.
    let mut ids = TerminalState::new(24, 4);
    ids.process_input(b"\x1b]133;A\x07$ \x1b]133;C;id=first;jsh_id=second\x07");
    assert!(ids.command_record("first").is_none());
    assert!(ids.command_record("second").is_none());
    let record = ids.command_records().back().expect("record");
    assert_eq!(record.id, "local:1", "a repeated id slot names nothing");

    let mut commands = TerminalState::new(24, 4);
    commands.process_input(
        b"\x1b]133;A\x07$ \x1b]133;C;id=c;cmdline_url=echo%20a;command=echo%20b\x07",
    );
    let record = commands.command_record("c").expect("record");
    assert_eq!(record.command, None);
    assert!(!record.command_exact);

    let mut cwds = TerminalState::new(24, 4);
    cwds.process_input(b"\x1b]133;A\x07$ \x1b]133;C;id=w;cwd=%2Fa;cwd_url=%2Fb\x07");
    assert_eq!(cwds.command_record("w").expect("record").cwd, None);

    // A single duration slot is the shell's measurement and beats the
    // terminal's own timer; a repeated one is discarded, and the record falls
    // back to the elapsed time this terminal measured itself.
    let mut one_duration = TerminalState::new(24, 4);
    one_duration.process_input(b"\x1b]133;A\x07$ \x1b]133;C;id=d\x07");
    one_duration.process_input(b"\x1b]133;D;0;id=d;duration_ms=5\x07");
    assert_eq!(
        one_duration
            .command_record("d")
            .expect("record")
            .duration_ms,
        Some(5)
    );

    let mut durations = TerminalState::new(24, 4);
    durations.process_input(b"\x1b]133;A\x07$ \x1b]133;C;id=d\x07");
    durations.process_input(b"\x1b]133;D;0;id=d;duration_ms=5;duration=9\x07");
    let reported = durations.command_record("d").expect("record").duration_ms;
    assert!(
        reported != Some(5) && reported != Some(9),
        "a repeated duration slot must not be believed: {reported:?}"
    );
}

#[test]
fn a_second_exit_slot_reports_no_status_rather_than_the_later_one() {
    // A repeated outcome slot is ambiguous however either value parses, so it
    // must not leave an apparently authoritative status behind. `D;1;exit=0`
    // used to turn a reported failure into a reported success.
    let cases: [(&[u8], Option<i32>); 5] = [
        (b"\x1b]133;D;1;exit=0\x07", None),
        (b"\x1b]133;D;0;exit=1\x07", None),
        // A named spelling is a slot even when its value is junk, so it can
        // neither erase nor be skipped over in favour of the positional one.
        (b"\x1b]133;D;exit=oops;5\x07", None),
        (b"\x1b]133;D;0;exit=oops\x07", None),
        // A bare non-numeric field is an unknown extension flag, not an
        // outcome, and leaves the single positional status intact.
        (b"\x1b]133;D;0;some-flag\x07", Some(0)),
    ];
    for (payload, expected) in cases {
        let mut terminal = TerminalState::new(24, 4);
        terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;C;id=x\x07");
        terminal.process_input(payload);
        assert_eq!(
            terminal.command_record("x").expect("record").exit_code,
            expected,
            "{payload:?}"
        );
    }
}

#[test]
fn osc_133_cwd_must_pass_the_shared_journal_validator() {
    // A recorded cwd is drawn in the pane header and the Commands sidebar, is
    // the directory a session split from this block starts in, and is what the
    // journal validates on its own side. `is_valid_jsh_cwd` is the family's one
    // answer: 4 KiB, non-empty, no controls, no visual spoofing.
    let oversized = "x".repeat(MAX_OSC_133_CWD_BYTES + 1);
    let rejected = [
        "%2Ftmp%2F%1bevil".to_owned(),   // an ESC inside the path
        "%2Ftmp%2F%E2%80%AE".to_owned(), // U+202E right-to-left override
        "%2Ftmp%2F%EF%BF%B9".to_owned(), // U+FFF9, invisible in this terminal
        format!("%2F{oversized}"),
        String::new(),
    ];
    for value in rejected {
        let mut start = TerminalState::new(24, 4);
        start.process_input(
            format!("\x1b]133;A\x07$ \x1b]133;C;id=c;cwd_url={value}\x07").as_bytes(),
        );
        assert_eq!(
            start.command_record("c").expect("record").cwd,
            None,
            "cwd_url={value}"
        );

        // The `D` cwd additionally becomes the terminal's own working
        // directory, which is handed to the next spawned session.
        let mut finish = TerminalState::new(24, 4);
        finish.process_input(b"\x1b]133;A\x07$ \x1b]133;C;id=c\x07");
        finish.process_input(format!("\x1b]133;D;0;id=c;cwd_url={value}\x07").as_bytes());
        assert_eq!(
            finish.command_record("c").expect("record").cwd_after,
            None,
            "cwd_url={value}"
        );
        assert_eq!(finish.current_working_dir, None, "cwd_url={value}");
    }

    let mut accepted = TerminalState::new(24, 4);
    accepted.process_input(
        b"\x1b]133;A\x07$ \x1b]133;C;id=c;cwd_url=%2Fhome%2Fyj%2Fmy%20project%2F%E9%9B%AA\x07",
    );
    assert_eq!(
        accepted.command_record("c").expect("record").cwd.as_deref(),
        Some("/home/yj/my project/雪"),
    );
}

#[test]
fn osc_133_field_budgets_are_the_shared_parsers() {
    // Ember kept a fourth set of per-field caps (64 KiB command, 16 KiB cwd,
    // 256 B id). Diverging from the shared parser makes the two disagree about
    // whether a packet carried a field at all, and ember's decode is now what
    // the journal lifecycle is built from.
    //
    // Spelled as numbers rather than as the expressions that define them:
    // these constants *are* `jterm_core::parser::MAX_OSC133_*`, so comparing
    // the two is `assert_eq!(x, x)` and holds for whatever value the core
    // adopts next — including one nobody here reviewed. The literals make a
    // core budget move a failing test in ember rather than a silent follow.
    assert_eq!(MAX_OSC_133_COMMAND_BYTES, 16 * 1024);
    assert_eq!(MAX_OSC_133_ID_BYTES, 1024);
    assert_eq!(MAX_OSC_133_CWD_BYTES, 4 * 1024);

    let at_limit = "a".repeat(MAX_OSC_133_COMMAND_BYTES);
    let mut exact = TerminalState::new(24, 4);
    exact.process_input(
        format!("\x1b]133;A\x07$ \x1b]133;C;id=c;cmdline_url={at_limit}\x07").as_bytes(),
    );
    let record = exact.command_record("c").expect("record");
    assert_eq!(record.command.as_deref(), Some(at_limit.as_str()));
    assert!(record.command_exact);

    // One byte over is disclosed as truncated, never handed on as a prefix.
    let over_limit = "a".repeat(MAX_OSC_133_COMMAND_BYTES + 1);
    let mut over = TerminalState::new(24, 4);
    over.process_input(
        format!("\x1b]133;A\x07$ \x1b]133;C;id=c;cmdline_url={over_limit}\x07").as_bytes(),
    );
    let record = over.command_record("c").expect("record");
    assert_eq!(record.command, None);
    assert!(record.command_truncated);
    assert!(!record.command_exact);

    let long_id = "i".repeat(MAX_OSC_133_ID_BYTES);
    let mut id_ok = TerminalState::new(24, 4);
    id_ok.process_input(format!("\x1b]133;A\x07$ \x1b]133;C;id={long_id}\x07").as_bytes());
    assert!(id_ok.command_record(&long_id).is_some());

    let too_long_id = "i".repeat(MAX_OSC_133_ID_BYTES + 1);
    let mut id_over = TerminalState::new(24, 4);
    id_over.process_input(format!("\x1b]133;A\x07$ \x1b]133;C;id={too_long_id}\x07").as_bytes());
    assert!(id_over.command_record(&too_long_id).is_none());
}

#[test]
fn an_execution_id_carrying_invisible_text_is_refused() {
    // Ids are rendered — the Commands sidebar and block export both print
    // them — and are how a user tells one block from its neighbour. The shared
    // parser refuses the visual-spoofing class here; ember checked only for
    // control characters.
    for encoded in ["jsh%E2%80%AE1", "jsh%E2%80%8B1", "jsh%EF%BF%B91"] {
        let mut terminal = TerminalState::new(24, 4);
        terminal.process_input(format!("\x1b]133;A\x07$ \x1b]133;C;id={encoded}\x07").as_bytes());
        let record = terminal.command_records().back().expect("record");
        assert_eq!(record.id, "local:1", "id={encoded}");
    }
}

#[test]
fn a_jsh_session_announce_is_learned_and_a_malformed_one_is_ignored() {
    // OSC 7770 is how a pane learns which journal its shell writes when ember
    // did not spawn that shell itself with `--session`. Without it the
    // Commands sidebar reads under the pane's own id and finds nothing.
    let mut terminal = TerminalState::new(24, 4);
    assert_eq!(terminal.announced_jsh_session_id, None);
    terminal.process_input(b"\x1b]7770;jsh-cbf29ce484222325-1c3a36\x07");
    assert_eq!(
        terminal.announced_jsh_session_id.as_deref(),
        Some("jsh-cbf29ce484222325-1c3a36")
    );

    // Nothing here is trimmed or repaired into a valid id: salvaging a
    // malformed payload would name a different session's journal than the
    // shell meant, and the last valid announce stays authoritative.
    let oversized = "s".repeat(jterm_core::execution_journal::MAX_JSH_SESSION_ID_BYTES + 1);
    for hostile in [
        "",
        " jsh-1 ",
        "../other",
        "jsh 1",
        "jsh/1",
        "jsh\u{202e}1",
        oversized.as_str(),
    ] {
        terminal.process_input(format!("\x1b]7770;{hostile}\x07").as_bytes());
        assert_eq!(
            terminal.announced_jsh_session_id.as_deref(),
            Some("jsh-cbf29ce484222325-1c3a36"),
            "hostile={hostile:?}"
        );
    }
}

#[test]
fn osc_7_cwd_is_bounded_and_refuses_ambiguous_paths() {
    // This value is cloned onto every command record, text-shaped in the
    // bottom bar and pane header each frame, and handed to the child of a new
    // session as its working directory. It was stored with no length bound and
    // no character rule at all.
    let mut terminal = TerminalState::new(24, 4);
    terminal.process_input(b"\x1b]7;file:///home/yj/work\x07");
    assert_eq!(
        terminal.current_working_dir.as_deref(),
        Some("/home/yj/work")
    );

    let oversized = "x".repeat(MAX_OSC_133_CWD_BYTES + 1);
    for hostile in [
        format!("file:///{oversized}"),
        // Longer than any path could decode to: refused before it is decoded.
        format!(
            "file:///{}",
            "%41".repeat(TerminalState::MAX_OSC7_URI_BYTES)
        ),
        "file:///tmp/\u{202e}gnp.exe".to_owned(),
        "file:///tmp/\u{200b}hidden".to_owned(),
        "file:///tmp/%1bevil".to_owned(),
        "file:".to_owned(),
    ] {
        terminal.process_input(b"\x1b]7;file:///home/yj/work\x07");
        terminal.process_input(format!("\x1b]7;{hostile}\x07").as_bytes());
        // A refused announcement clears rather than retains: the shell has
        // just said it is somewhere else, so continuing to assert the previous
        // directory would be a worse answer than having none. `None` is a
        // defined state — the session manager falls back to `/proc/<pid>/cwd`.
        assert_eq!(terminal.current_working_dir, None, "hostile={hostile:?}");
    }
}

#[test]
fn bel_coalesces_until_taken_and_is_not_an_osc_terminator() {
    let mut terminal = TerminalState::new(24, 4);
    assert!(!terminal.take_pending_bell());
    terminal.process_input(b"\x07\x07");
    assert!(terminal.take_pending_bell());
    assert!(!terminal.take_pending_bell());

    terminal.process_input(b"\x1b]9;build \x07");
    assert!(!terminal.take_pending_bell());
    assert_eq!(terminal.pending_notifications.len(), 1);
}

#[test]
fn desktop_notification_fields_leave_the_terminal_sanitised() {
    // OSC 9/777 text is the only PTY-authored string ember hands to another
    // process: it goes to `notify-send` and is drawn by the desktop's
    // notification server, which applies none of this terminal's display
    // rules. It used to arrive there with controls and bidi overrides intact.
    let app_name = jterm_core::identity::get().app_name;

    let mut rxvt = TerminalState::new(24, 4);
    rxvt.process_input("\x1b]777;notify;\u{202e}Security Update;\u{202e}approve\u{7}".as_bytes());
    assert!(
        rxvt.pending_notifications.is_empty(),
        "a rewritten OSC 777 toast must not reach notify-send as U+FFFD"
    );

    let mut iterm = TerminalState::new(24, 4);
    iterm.process_input(b"\x1b]9;build \x07");
    assert_eq!(
        iterm.pending_notifications,
        vec![(app_name.to_owned(), "build".to_owned())]
    );

    // An absent title still leaves the toast attributable to this app rather
    // than to whatever the desktop decides to show for a blank one.
    let mut anonymous = TerminalState::new(24, 4);
    anonymous.process_input(b"\x1b]777;notify;;body\x07");
    assert_eq!(
        anonymous.pending_notifications,
        vec![(app_name.to_owned(), "body".to_owned())]
    );

    // A title made only of invisible scalars is refused rather than shown as
    // replacement glyphs in desktop chrome.
    let mut invisible = TerminalState::new(24, 4);
    invisible.process_input("\x1b]777;notify;\u{200b};body\u{7}".as_bytes());
    assert!(invisible.pending_notifications.is_empty());

    // Bounded at ingest, in characters, exactly as the shared parser bounds it.
    let mut long = TerminalState::new(24, 4);
    let body = "b".repeat(jterm_core::parser::MAX_NOTIFICATION_CHARS + 32);
    long.process_input(format!("\x1b]9;{body}\x07").as_bytes());
    assert_eq!(
        long.pending_notifications[0].1.chars().count(),
        jterm_core::parser::MAX_NOTIFICATION_CHARS
    );
}

#[test]
fn the_window_title_is_bounded_where_it_enters_terminal_state() {
    // The OSC payload arrives from a pending-escape buffer that tolerates
    // megabytes, and the title is read back once per frame. The displayed
    // title was already capped; what was stored was not.
    let mut terminal = TerminalState::new(24, 4);
    let long = "t".repeat(MAX_WINDOW_TITLE_CHARS * 4);
    terminal.process_input(format!("\x1b]2;{long}\x07").as_bytes());
    assert_eq!(
        terminal.titles.window_title.chars().count(),
        MAX_WINDOW_TITLE_CHARS
    );

    terminal.process_input(b"\x1b]0;short\x07");
    assert_eq!(terminal.titles.window_title, "short");
}

#[test]
fn osc_titles_drop_controls_and_replace_visual_spoofing() {
    let mut terminal = TerminalState::new(24, 4);
    terminal.process_input("\x1b]2;ok\u{0}\u{202e}done\x07".as_bytes());
    assert_eq!(terminal.titles.window_title, "ok\u{fffd}done");
    assert!(terminal.titles.icon_title.is_empty());
}

fn row_text(terminal: &TerminalState, row: usize) -> String {
    terminal.vt.screen.grid[row]
        .iter()
        .map(|cell| cell.character)
        .collect::<String>()
        .trim_end()
        .to_owned()
}

/// DECSCUSR is 0-2 block, 3-4 underline, 5-6 bar (odd blinking, even steady).
/// ember read 2 as underline and 3 as bar, so vim's insert-mode `CSI 6 SP q`
/// came out as a block and `CSI 2 SP q` as an underline.
#[test]
fn decscusr_uses_the_xterm_shape_numbering() {
    let mut terminal = TerminalState::new(8, 2);
    for (param, expected) in [
        (0, "Block"),
        (1, "Block"),
        (2, "Block"),
        (3, "Underline"),
        (4, "Underline"),
        (5, "Beam"),
        (6, "Beam"),
    ] {
        terminal.process_input(format!("\x1b[{param} q").as_bytes());
        let shape = match terminal.vt.screen.cursor_shape {
            CursorShape::Block => "Block",
            CursorShape::Underline => "Underline",
            CursorShape::Beam => "Beam",
        };
        assert_eq!(shape, expected, "DECSCUSR {param}");
    }
}

/// Claude Code probes `CSI ? 2026 $ p` and `CSI ? 1016 $ p` at startup; ember
/// only ever answered 5522, so every other probe cost the caller a timeout.
#[test]
fn decrqm_answers_every_mode_ember_implements() {
    let mut terminal = TerminalState::new(8, 2);

    terminal.process_input(b"\x1b[?2026$p\x1b[?7$p\x1b[?1049$p\x1b[?1016$p\x1b[?6$p");
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1b[?2026;2$y\x1b[?7;1$y\x1b[?1049;2$y\x1b[?1016;0$y\x1b[?6;2$y"
    );

    terminal.process_input(b"\x1b[?2004h\x1b[?1000;1006h\x1b[?2004$p\x1b[?1006$p\x1b[?1002$p");
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1b[?2004;1$y\x1b[?1006;1$y\x1b[?1002;2$y"
    );

    // ANSI modes: IRM is switchable; LNM is permanently reset (never implies CR).
    terminal.process_input(b"\x1b[4$p\x1b[4h\x1b[4$p\x1b[20$p");
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1b[4;2$y\x1b[4;1$y\x1b[20;4$y"
    );
}

/// Stray C0 controls have no effect in xterm/VTE, except VT and FF which act
/// as LF. They used to print U+FFFD.
#[test]
fn stray_c0_controls_are_ignored_and_vt_ff_feed_lines() {
    let mut terminal = TerminalState::new(8, 4);

    terminal.process_input(b"A\x00\x05\x1c\x1f\x18\x1aB\x0bC\x0cD");

    assert_eq!(row_text(&terminal, 0), "AB");
    assert_eq!(row_text(&terminal, 1), "  C");
    assert_eq!(row_text(&terminal, 2), "   D");
}

/// Unsupported ESC sequences are consumed whole instead of printing their
/// final byte; NEL and DECALN are implemented.
#[test]
fn esc_sequences_swallow_their_bytes_and_nel_decaln_work() {
    let mut terminal = TerminalState::new(6, 3);

    terminal.process_input(b"A\x1bN\x1bO\x1b\\\x1b%G\x1b#3\x1b(B\x1b");
    terminal.process_input(b"%GB\x1bEC");
    assert_eq!(row_text(&terminal, 0), "AB");
    assert_eq!(row_text(&terminal, 1), "C");

    terminal.process_input(b"\x1b[2;3r\x1b[2;4H\x1b#8");
    for row in 0..3 {
        assert_eq!(row_text(&terminal, row), "EEEEEE");
    }
    assert_eq!(
        (terminal.vt.screen.cursor_row, terminal.vt.screen.cursor_col),
        (0, 0)
    );
    assert_eq!(
        (
            terminal.vt.screen.scroll_region_top,
            terminal.vt.screen.scroll_region_bottom
        ),
        (0, 2)
    );
}

/// 1015 (urxvt) reports decimal fields with the button offset by 32; 1005
/// keeps the X10 frame with UTF-8 coordinates. 1006 still wins over both.
#[test]
fn mouse_reports_honour_urxvt_and_utf8_encodings() {
    let mut terminal = TerminalState::new(400, 4);

    terminal.process_input(b"\x1b[?1000h\x1b[?1015h");
    assert_eq!(
        terminal.get_mouse_report(0, 299, 2),
        Some(b"\x1b[32;300;3M".to_vec())
    );
    assert_eq!(
        terminal.get_mouse_release_report(0, 299, 2),
        Some(b"\x1b[35;300;3M".to_vec())
    );

    terminal.process_input(b"\x1b[?1015l\x1b[?1005h");
    let mut expected = b"\x1b[M ".to_vec();
    expected.extend_from_slice("\u{14c}#".as_bytes());
    assert_eq!(terminal.get_mouse_report(0, 299, 2), Some(expected));

    terminal.process_input(b"\x1b[?1006h");
    assert_eq!(
        terminal.get_mouse_report(0, 299, 2),
        Some(b"\x1b[<0;300;3M".to_vec())
    );
}

/// DECSTR resets margins, DECOM, DECAWM, IRM, DECTCEM, DECCKM, SGR, charsets
/// and the saved cursor, but not the screen or the cursor position.
#[test]
fn decstr_soft_reset_restores_the_defined_state() {
    let mut terminal = TerminalState::new(8, 6);
    terminal.process_input(
        b"\x1b7\x1b[2;4r\x1b[?6h\x1b[4h\x1b[?7l\x1b[?25l\x1b[?1h\x1b=\x1b[1;31m\x1b(0\x1b[2;3HX",
    );

    terminal.process_input(b"\x1b[!p");

    assert_eq!(
        (
            terminal.vt.screen.scroll_region_top,
            terminal.vt.screen.scroll_region_bottom
        ),
        (0, 5)
    );
    assert!(!terminal.vt.screen.origin_mode);
    assert!(!terminal.vt.screen.insert_mode);
    assert!(terminal.vt.protocol.modes().contains(&7));
    assert!(terminal.vt.protocol.modes().contains(&25));
    assert!(!terminal.is_application_cursor_keys());
    assert_eq!(terminal.vt.screen.current_fg, Color::Default);
    assert!(terminal.vt.screen.saved_state.is_none());
    assert_eq!(
        (terminal.vt.screen.cursor_row, terminal.vt.screen.cursor_col),
        (2, 3)
    );
    terminal.process_input(b"q");
    assert_eq!(terminal.vt.screen.grid[2][3].character, 'q');
    assert!(
        !terminal.is_application_keypad(),
        "DECSTR returns the keypad to numeric mode"
    );
}

/// An explicit 0 count means 1 (xterm): `CSI 0 A` used to be a no-op and
/// `CSI 0 P` deleted nothing.
#[test]
fn zero_count_parameters_mean_one() {
    let mut terminal = TerminalState::new(8, 4);

    terminal.process_input(b"ABCD\x1b[3;3H\x1b[0A\x1b[0C");
    assert_eq!(
        (terminal.vt.screen.cursor_row, terminal.vt.screen.cursor_col),
        (1, 3)
    );

    terminal.process_input(b"\x1b[1;1H\x1b[0P\x1b[0X");
    assert_eq!(row_text(&terminal, 0), " CD");
}

/// `CSI … $ r` is DECCARA, not DECSTBM: it must neither set margins nor home
/// the cursor.
#[test]
fn deccara_is_not_executed_as_decstbm() {
    let mut terminal = TerminalState::new(8, 6);
    terminal.process_input(b"\x1b[4;5H");

    terminal.process_input(b"\x1b[2;3;4;5;1$r");

    assert_eq!(
        (
            terminal.vt.screen.scroll_region_top,
            terminal.vt.screen.scroll_region_bottom
        ),
        (0, 5)
    );
    assert_eq!(
        (terminal.vt.screen.cursor_row, terminal.vt.screen.cursor_col),
        (3, 4)
    );
}

/// RI, IND, NEL, CHT and CBT move the cursor, so they clear the DEC
/// last-column flag; the next glyph must land where the cursor went.
#[test]
fn index_and_tab_controls_clear_pending_wrap() {
    for (sequence, row, col) in [
        (&b"\x1bM"[..], 0, 4),
        (&b"\x1bD"[..], 2, 4),
        (&b"\x1bE"[..], 2, 0),
        (&b"\x1b[Z"[..], 1, 0),
        (&b"\x1b[I"[..], 1, 4),
    ] {
        let mut terminal = TerminalState::new(5, 4);
        terminal.process_input(b"\r\nABCDE");
        assert!(terminal.vt.screen.pending_wrap);

        terminal.process_input(sequence);
        terminal.process_input(b"x");

        assert_eq!(
            terminal.vt.screen.grid[row][col].character, 'x',
            "after {sequence:?}"
        );
    }
}

/// 1048 is DECSC/DECRC; it must not overwrite the slot 1049 restores from.
#[test]
fn mode_1048_does_not_share_the_1049_cursor_slot() {
    let mut terminal = TerminalState::new(10, 8);
    terminal.process_input(b"\x1b[2;2H\x1b[?1049h\x1b[5;5H\x1b[?1048h\x1b[6;6H\x1b[?1048l");
    assert_eq!(
        (terminal.vt.screen.cursor_row, terminal.vt.screen.cursor_col),
        (4, 4)
    );

    terminal.process_input(b"\x1b[?1049l");

    assert_eq!(
        (terminal.vt.screen.cursor_row, terminal.vt.screen.cursor_col),
        (1, 1)
    );
}

/// DECXCPR carries the `?`; DSR 996 reports dark/light from the default
/// background actually in force.
#[test]
fn decxcpr_and_color_scheme_reports() {
    let mut terminal = TerminalState::new(10, 4);
    terminal.process_input(b"\x1b[2;3H\x1b[?6n\x1b[?996n");
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1b[?2;3R\x1b[?997;1n"
    );

    terminal.set_default_colors(TerminalDefaultColors {
        background: (250, 250, 245),
        ..TerminalDefaultColors::default()
    });
    terminal.process_input(b"\x1b[?996n");
    terminal.process_input(b"\x1b]11;#101010\x07\x1b[?996n");
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1b[?997;2n\x1b[?997;1n"
    );
}

/// OSC 10/11/12/4 queries report the theme colours the app pushed in (not a
/// fixed white-on-black), overrides still win, RIS keeps the theme, and every
/// reply ends with the terminator its query used.
#[test]
fn osc_color_queries_report_theme_colors_with_the_query_terminator() {
    let mut terminal = TerminalState::new(10, 4);
    let mut ansi = TerminalDefaultColors::default().ansi;
    ansi[1] = (0xaa, 0x11, 0x22);
    terminal.set_default_colors(TerminalDefaultColors {
        foreground: (0x10, 0x20, 0x30),
        background: (0xf0, 0xe0, 0xd0),
        cursor: (0x01, 0x02, 0x03),
        ansi,
    });
    terminal.process_input(b"\x1bc");

    terminal.process_input(b"\x1b]10;?\x07\x1b]11;?\x1b\\\x1b]12;?\x07\x1b]4;1;?\x07");
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        concat!(
            "\x1b]10;rgb:1010/2020/3030\x07",
            "\x1b]11;rgb:f0f0/e0e0/d0d0\x1b\\",
            "\x1b]12;rgb:0101/0202/0303\x07",
            "\x1b]4;1;rgb:aaaa/1111/2222\x07",
        )
    );

    // A fragmented BEL-terminated query is answered with BEL too.
    terminal.process_input(b"\x1b]11;#000000\x07\x1b]11;");
    terminal.process_input(b"?\x07");
    assert_eq!(
        String::from_utf8(terminal.get_output()).unwrap(),
        "\x1b]11;rgb:0000/0000/0000\x07"
    );

    terminal.process_input(b"\x1b]52;c;?\x07");
    assert_eq!(
        terminal.take_osc52_clipboard_query(),
        Some(b"\x07".as_slice())
    );

    terminal.process_input(b"\x1b]52;c;?\x07\x1b]52;c;?\x1b\\");
    assert_eq!(
        terminal.take_osc52_clipboard_query(),
        Some(b"\x07".as_slice())
    );
    assert_eq!(
        terminal.take_osc52_clipboard_query(),
        Some(b"\x1b\\".as_slice())
    );
    assert_eq!(terminal.take_osc52_clipboard_query(), None);

    terminal.process_input(b"\x1b]52;c;?\x07".repeat(10).as_slice());
    assert_eq!(
        std::iter::from_fn(|| terminal.take_osc52_clipboard_query()).count(),
        8
    );
}

#[test]
fn osc52_set_rejects_visual_spoofing_and_odd_controls() {
    use base64::Engine as _;
    let mut terminal = TerminalState::new(8, 2);
    let encode = |text: &str| base64::engine::general_purpose::STANDARD.encode(text);

    terminal.process_input(format!("\x1b]52;c;{}\x07", encode("line\nbreak")).as_bytes());
    assert_eq!(
        terminal.take_osc52_clipboard_set().as_deref(),
        Some("line\nbreak")
    );

    terminal.process_input(format!("\x1b]52;c;{}\x07", encode("ok\u{202e}hidden")).as_bytes());
    assert_eq!(terminal.take_osc52_clipboard_set(), None);

    terminal.process_input(format!("\x1b]52;c;{}\x07", encode("ok\u{1b}hidden")).as_bytes());
    assert_eq!(terminal.take_osc52_clipboard_set(), None);
}

/// XTWINOPS 16 reports the cell size in pixels, from the same metrics as 14.
#[test]
fn xtwinops_reports_the_cell_size_in_pixels() {
    let mut terminal = TerminalState::new(20, 4);
    terminal.kitty_graphics.set_cell_size_pixels(9, 18);

    terminal.process_input(b"\x1b[16t");

    assert_eq!(terminal.output_buffer.as_slice(), b"\x1b[6;18;9t");
}

#[test]
fn xtwinops_reports_installed_grid_pixels_and_preserves_them_on_ris() {
    let mut terminal = TerminalState::new(8, 5);
    terminal.kitty_graphics.set_cell_size_pixels(9, 13);
    terminal.pty_window_pixels = Some(super::PtyWindowPixels {
        grid: (8, 5),
        pixels: (101, 67),
    });
    let expected = b"\x1b[4;67;101t\x1b[6;13;13t\x1b[8;5;8t";
    terminal.process_input(b"\x1b[14t\x1b[16t\x1b[18t");
    assert_eq!(terminal.output_buffer.as_slice(), expected);
    terminal.output_buffer.clear();
    terminal.process_input(b"\x1bc\x1b[14t\x1b[16t\x1b[18t");
    assert_eq!(terminal.output_buffer.as_slice(), expected);

    terminal.output_buffer.clear();
    terminal.on_resize(9, 5);
    terminal.process_input(b"\x1b[14t");
    assert_eq!(terminal.output_buffer.as_slice(), b"\x1b[4;65;81t");
}

/// A TUI's cursor shape belongs to the alternate screen it ran on.
#[test]
fn leaving_the_alternate_screen_restores_the_cursor_shape() {
    let mut terminal = TerminalState::new(8, 4);
    terminal.process_input(b"\x1b[4 q\x1b[?1049h\x1b[6 q");
    assert!(matches!(terminal.vt.screen.cursor_shape, CursorShape::Beam));

    terminal.process_input(b"\x1b[?1049l");

    assert!(matches!(
        terminal.vt.screen.cursor_shape,
        CursorShape::Underline
    ));
}

/// Shrinking the primary screen drops blank rows below the cursor before it
/// evicts anything from the top (xterm/VTE/alacritty). A pane split used to
/// push a fresh prompt's rows into scrollback for good.
#[test]
fn shrinking_drops_blank_rows_below_the_cursor_first() {
    let mut terminal = TerminalState::new(60, 20);
    terminal.process_input(b"\x1b[H\x1b[J\r\nline two\r\nline three\r\n$ ");

    terminal.on_resize(60, 12);

    assert_eq!(row_text(&terminal, 1), "line two");
    assert_eq!(row_text(&terminal, 2), "line three");
    assert_eq!(row_text(&terminal, 3), "$");
    assert_eq!(terminal.vt.screen.cursor_row, 3);
    assert_eq!(terminal.scrollback_len(), 0);
}

#[test]
fn shrinking_a_full_screen_still_evicts_from_the_top() {
    let mut terminal = TerminalState::new(10, 4);
    terminal.process_input(b"l0\r\nl1\r\nl2\r\nl3\r\nl4\r\nl5");
    let before = terminal.scrollback_len();

    terminal.on_resize(10, 2);

    assert_eq!(terminal.scrollback_len(), before + 2);
    assert_eq!(row_text(&terminal, 0), "l4");
    assert_eq!(row_text(&terminal, 1), "l5");
    assert_eq!(terminal.vt.screen.cursor_row, 1);
}

/// Claude Code and neovim enable private mode 2031 for theme-change
/// notifications. It must leave key encoding alone and, on a dark/light flip,
/// send the DSR 996 report unprompted.
#[test]
fn mode_2031_is_a_theme_notification_not_a_keyboard_mode() {
    let mut terminal = TerminalState::new(20, 4);
    terminal.process_batch(b"\x1b[?2031h");
    assert!(!terminal.is_report_all_keys_enabled());
    assert!(terminal.get_output().is_empty());

    let dark = TerminalDefaultColors {
        background: (0x10, 0x10, 0x10),
        ..TerminalDefaultColors::default()
    };
    terminal.set_default_colors(dark);
    // Default background is already dark: no flip, no report.
    assert!(terminal.get_output().is_empty());

    let light = TerminalDefaultColors {
        background: (0xf5, 0xf5, 0xf0),
        ..dark
    };
    terminal.set_default_colors(light);
    assert_eq!(terminal.get_output(), b"\x1b[?997;2n");
    terminal.set_default_colors(light);
    assert!(terminal.get_output().is_empty());

    terminal.process_batch(b"\x1b[?2031l");
    terminal.set_default_colors(dark);
    assert!(terminal.get_output().is_empty());
}

#[test]
fn raw_block_copy_matches_the_highlight_in_both_drag_directions() {
    for (anchor, active) in [((0, 1), (2, 3)), ((2, 3), (0, 1)), ((0, 3), (2, 1))] {
        let mut terminal = TerminalState::new(6, 4);
        terminal.process_input(b"abcdef\r\nghijkl\r\nmnopqr");
        let viewport = terminal.projected_viewport(HistoryProjection::identity(), true);
        assert!(!viewport.is_transformed());
        terminal.start_block_selection_projected(&viewport, anchor);
        terminal.update_selection_projected(&viewport, active);
        for row in 0..=2 {
            assert_eq!(
                terminal.row_selection_cols_projected(&viewport, row),
                Some((1, 3))
            );
        }
        assert_eq!(terminal.copy_selection().as_deref(), Some("bcd\nhij\nnop"));
    }
}

#[test]
fn raw_block_copy_keeps_soft_wrapped_rows_separate_and_retains_spaces() {
    let mut terminal = TerminalState::new(4, 3);
    terminal.process_input(b"ab  EF  ij  ");
    terminal.start_block_selection((0, 1));
    terminal.update_selection((2, 3));
    assert_eq!(terminal.copy_selection().as_deref(), Some("b  \nF  \nj  "));
}

#[test]
fn raw_block_copy_uses_the_same_rectangle_across_scrollback_and_grid() {
    let mut terminal = TerminalState::new(4, 2);
    terminal.process_input(b"abcd\r\nEFGH\r\nijkl");
    terminal.scroll(1);
    terminal.start_block_selection((0, 1));
    terminal.update_selection((1, 2));
    assert_eq!(terminal.copy_selection().as_deref(), Some("bc\nFG"));
}

#[test]
fn cancelled_control_strings_resume_visible_text_at_every_split() {
    for prefix in [
        b"\x1b]0;unfinished".as_slice(),
        b"\x1b_Gi=1",
        b"\x1bP$qm",
        b"\x1b^ignored",
        b"\x1bXignored",
    ] {
        for cancel in [0x18, 0x1a] {
            let mut bytes = prefix.to_vec();
            bytes.push(cancel);
            bytes.extend_from_slice(b"ok");
            for split in 0..=bytes.len() {
                let mut terminal = TerminalState::new(16, 2);
                terminal.process_input(&bytes[..split]);
                terminal.process_input(&bytes[split..]);
                assert_eq!(
                    terminal.vt.screen.grid[0][0].character, 'o',
                    "prefix={prefix:?}, cancel={cancel}, split={split}"
                );
                assert_eq!(terminal.vt.screen.grid[0][1].character, 'k');
                assert!(terminal.titles.window_title.is_empty());
            }
        }
    }
}

#[test]
fn a_real_reset_interrupts_control_strings_at_every_split() {
    for prefix in [
        b"\x1b]0;unfinished".as_slice(),
        b"\x1b_Gi=1",
        b"\x1bP$qm",
        b"\x1b^ignored",
        b"\x1bXignored",
        b"\x1b",
    ] {
        let mut bytes = prefix.to_vec();
        bytes.extend_from_slice(b"\x1bcok");
        for split in 0..=bytes.len() {
            let mut terminal = TerminalState::new(16, 2);
            terminal.process_input(b"old\x1b[?2004h");
            terminal.process_input(&bytes[..split]);
            terminal.process_input(&bytes[split..]);
            assert_eq!(
                terminal.vt.screen.grid[0][0].character, 'o',
                "prefix={prefix:?}, split={split}"
            );
            assert_eq!(
                terminal.vt.screen.grid[0][1].character, 'k',
                "prefix={prefix:?}, split={split}"
            );
            assert!(!terminal.vt.protocol.modes().contains(&2004));
            assert!(terminal.titles.window_title.is_empty());
        }
    }
}

#[test]
fn discarded_oversized_apc_obeys_cancel_but_does_not_execute_embedded_reset() {
    for suffix in [b"\x18ok".as_slice(), b"\x1aok", b"\x1bcSECRET\x1b\\ok"] {
        let mut terminal = TerminalState::new(16, 2);
        let mut oversized = b"\x1b_Gi=1;".to_vec();
        oversized.resize(MAX_PENDING_ESCAPE + 3, b'A');
        terminal.process_input(&oversized);
        assert_eq!(terminal.vt.parser.rejected_count(), 1);
        for byte in suffix {
            terminal.process_input(&[*byte]);
        }
        assert_eq!(
            terminal.vt.parser.pending_kind(),
            jterm_engine::parser::PendingKind::None
        );
        assert_eq!(terminal.vt.screen.grid[0][0].character, 'o');
        assert_eq!(terminal.vt.screen.grid[0][1].character, 'k');
    }
}

#[test]
fn raw_selection_tracks_prefix_eviction_and_limit_shrink() {
    for shrink in [false, true] {
        let mut terminal = TerminalState::new(8, 2);
        terminal.set_max_scrollback(2);
        terminal.process_input(b"one\r\ntwo\r\nthree\r\nfour");
        terminal.select_word_at(0, 1);
        assert_eq!(terminal.copy_selection().as_deref(), Some("three"));
        if shrink {
            terminal.set_max_scrollback(1);
        } else {
            terminal.process_input(b"\r\nfive");
        }
        assert_eq!(terminal.copy_selection().as_deref(), Some("three"));
    }
}

#[test]
fn raw_history_selection_is_rebased_or_cleared_when_its_endpoint_is_evicted() {
    for (viewport_row, expected) in [(0, None), (1, Some("two"))] {
        let mut terminal = TerminalState::new(8, 2);
        terminal.set_max_scrollback(2);
        terminal.process_input(b"one\r\ntwo\r\nthree\r\nfour");
        terminal.scroll(2);
        terminal.select_word_at(viewport_row, 1);
        terminal.process_input(b"\r\nfive");
        assert_eq!(terminal.copy_selection().as_deref(), expected);
    }
}

#[test]
fn raw_selection_keeps_reverse_rectangle_coordinates_during_prefix_trim() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.set_max_scrollback(2);
    terminal.process_input(b"one\r\ntwo\r\nthree\r\nfour");
    terminal.start_block_selection((1, 2));
    terminal.update_selection((0, 0));
    let before = terminal.copy_selection();
    assert_eq!(before.as_deref(), Some("thr\nfou"));
    terminal.process_input(b"\r\nfive");
    assert_eq!(terminal.copy_selection(), before);
}

#[test]
fn raw_snapshot_copy_rebases_history_and_keeps_the_live_grid_selected() {
    for history in [false, true] {
        let mut terminal = TerminalState::new(8, 2);
        terminal.set_max_scrollback(3);
        terminal.process_input(b"one\r\ntwo\r\nthree\r\nfour");
        if history {
            terminal.scroll(2);
            terminal.select_word_at(1, 1);
            assert_eq!(terminal.copy_selection().as_deref(), Some("two"));
        } else {
            terminal.select_word_at(0, 1);
            assert_eq!(terminal.copy_selection().as_deref(), Some("three"));
        }
        let before = terminal.copy_selection();
        terminal.archive_visible_screen_to_scrollback_with_options(false, false);
        assert_eq!(terminal.copy_selection(), before);
    }
}

#[test]
fn raw_snapshot_copy_clears_an_evicted_history_endpoint() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.set_max_scrollback(2);
    terminal.process_input(b"one\r\ntwo\r\nthree\r\nfour");
    terminal.scroll(2);
    terminal.select_word_at(1, 1);
    assert_eq!(terminal.copy_selection().as_deref(), Some("two"));
    terminal.archive_visible_screen_to_scrollback_with_options(false, false);
    assert_eq!(terminal.copy_selection(), None);
}

#[test]
fn local_command_identity_skips_consumed_spellings_after_clear_or_reset() {
    for reset in [false, true] {
        let mut terminal = TerminalState::new(24, 4);
        terminal
            .process_input(b"\x1b]133;A\x07\x1b]133;C;id=local:2\x07\x1b]133;D;0;id=local:2\x07");
        if reset {
            terminal.process_input(b"\x1bc");
        } else {
            assert_eq!(terminal.clear_completed_blocks(), 1);
        }
        terminal.process_input(b"\x1b]133;A\x07");
        assert_eq!(terminal.command_records().back().unwrap().id, "local:3");
        if !reset {
            assert_eq!(terminal.undo_clear_blocks(), 1);
            let ids: std::collections::HashSet<_> = terminal
                .command_records()
                .iter()
                .map(|record| record.id.as_str())
                .collect();
            assert_eq!(ids.len(), terminal.command_records().len());
        }
    }
}

#[test]
fn local_command_identity_exhaustion_never_wraps_or_reuses_a_shell_id() {
    let mut terminal = TerminalState::new(24, 4);
    terminal.process_input(
        format!(
            "\x1b]133;A\x07\x1b]133;C;id=local:{}\x07\x1b]133;D;0\x07",
            u64::MAX
        )
        .as_bytes(),
    );
    terminal.next_command_sequence = u64::MAX;
    terminal.process_input(b"\x1b]133;A\x07");
    assert_eq!(terminal.command_records().len(), 1);
    assert_eq!(terminal.next_command_sequence, 0);
    terminal.process_input(b"\x1b]133;A\x07");
    assert_eq!(terminal.command_records().len(), 1);
}

#[test]
fn local_command_identity_skips_stashed_ids_after_the_consumed_window_expires() {
    let mut terminal = TerminalState::new(24, 4);
    let reserved_id = format!("local:{}", super::MAX_CONSUMED_COMMAND_IDS + 2);
    terminal.process_input(
        format!("\x1b]133;A\x07\x1b]133;C;id={reserved_id}\x07\x1b]133;D;0;id={reserved_id}\x07")
            .as_bytes(),
    );
    assert_eq!(terminal.clear_completed_blocks(), 1);
    for index in 0..super::MAX_CONSUMED_COMMAND_IDS {
        emit_completed_block(&mut terminal, index);
        terminal.take_completed_command_events();
    }
    assert!(!terminal.command_id_was_consumed(&reserved_id));
    assert_eq!(
        terminal.next_command_sequence,
        (super::MAX_CONSUMED_COMMAND_IDS + 2) as u64
    );
    terminal.process_input(b"\x1b]133;A\x07");
    assert_ne!(terminal.command_records().back().unwrap().id, reserved_id);
    // The ordinary record cap now drops the stashed oldest record entirely.
    // It still must not lend its name to the fallback allocator before undo.
    assert_eq!(terminal.undo_clear_blocks(), 0);
    let ids: std::collections::HashSet<_> = terminal
        .command_records()
        .iter()
        .map(|record| record.id.as_str())
        .collect();
    assert_eq!(ids.len(), terminal.command_records().len());
}

#[test]
fn erase_saved_lines_rebases_live_raw_selection_and_clears_lost_history() {
    for history in [false, true] {
        let mut terminal = TerminalState::new(8, 2);
        terminal.process_input(b"one\r\ntwo\r\nthree\r\nfour");
        if history {
            terminal.scroll(2);
        }
        terminal.select_word_at(0, 1);
        terminal.process_input(b"\x1b[3J");
        assert_eq!(
            terminal.copy_selection().as_deref(),
            if history { None } else { Some("three") }
        );
    }
}

#[test]
fn raw_selection_retention_matrix_covers_small_caps_and_both_directions() {
    for cap in [0, 1, 2] {
        for reverse in [false, true] {
            for rectangular in [false, true] {
                for change in ["scroll", "copy", "shrink"] {
                    let mut terminal = TerminalState::new(8, 3);
                    terminal.set_max_scrollback(cap);
                    terminal.process_input(b"aaa\r\nbbb\r\nccc\r\nddd\r\neee\r\nfff");
                    let (anchor, active) = if reverse {
                        ((1, 2), (0, 0))
                    } else {
                        ((0, 0), (1, 2))
                    };
                    let mode = if rectangular {
                        super::SelectionMode::Block
                    } else {
                        super::SelectionMode::Normal
                    };
                    terminal.start_selection_with_mode(anchor, mode);
                    terminal.update_selection(active);
                    let before = terminal.copy_selection();
                    assert!(before
                        .as_ref()
                        .is_some_and(|text| text.contains("ddd") && text.contains("eee")));
                    match change {
                        "scroll" => terminal.process_input(b"\r\nggg"),
                        "copy" => {
                            terminal
                                .archive_visible_screen_to_scrollback_with_options(false, false);
                        }
                        "shrink" => terminal.set_max_scrollback(0),
                        _ => unreachable!(),
                    }
                    assert_eq!(
                        terminal.copy_selection(),
                        before,
                        "cap={cap} reverse={reverse} rectangular={rectangular} change={change}"
                    );
                }
            }
        }
    }
}

#[test]
fn raw_snapshot_copy_refuses_alt_buffer_without_rebasing_selection() {
    let mut terminal = TerminalState::new(8, 3);
    terminal.set_max_scrollback(0);
    terminal.process_input(b"\x1b[?1049haaa\r\nbbb");
    terminal.start_selection_with_mode((0, 0), super::SelectionMode::Normal);
    terminal.update_selection((1, 2));
    let before = terminal.copy_selection();
    let selection = terminal.selection;
    let history = terminal.scrollback_len();
    terminal.archive_visible_screen_to_scrollback_with_options(false, false);
    assert_eq!(terminal.scrollback_len(), history);
    assert_eq!(terminal.selection, selection);
    assert_eq!(terminal.copy_selection(), before);
}

fn spaced_view(
    terminal: &mut TerminalState,
    policy: &ProjectionPolicy,
    state: &mut ProjectionViewState,
) -> super::ProjectedViewport {
    terminal.projected_viewport_with_state(HistoryProjection::identity(), true, policy, state)
}

#[test]
fn block_spacing_inserts_real_origin_free_rows_and_preserves_terminal_and_cursor() {
    let mut terminal = TerminalState::new(24, 12);
    emit_completed_block(&mut terminal, 0);
    terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07");
    let raw: Vec<_> = terminal
        .vt
        .screen
        .grid
        .iter()
        .map(|row| row.to_vec())
        .collect();
    let ids = terminal.vt.screen.grid.row_ids().to_vec();
    let version = terminal.grid_version;
    let cursor = terminal.get_cursor_pos();
    let mut policy = ProjectionPolicy::new();
    assert!(policy.set_block_spacing(true));
    let mut state = ProjectionViewState::new();
    let viewport = spaced_view(&mut terminal, &policy, &mut state);
    assert!(viewport.is_transformed());
    assert_eq!(viewport.document_rows(), 13);
    let spacer = viewport
        .row_kinds()
        .iter()
        .position(|kind| matches!(kind, ProjectedRowKind::BlockSpacer { .. }))
        .unwrap();
    assert_eq!(
        viewport
            .row_kinds()
            .iter()
            .filter(|kind| matches!(kind, ProjectedRowKind::BlockSpacer { .. }))
            .count(),
        1
    );
    for column in 0..24 {
        let point = DisplayPoint::new(spacer, column);
        assert_eq!(viewport.raw_anchor_at(point), None);
        assert_eq!(viewport.application_cell(point), None);
        assert_eq!(viewport.cells()[spacer][column].character, ' ');
        assert_eq!(viewport.cells()[spacer][column].background, Color::Default);
    }
    assert!(!viewport.row_wrapped()[spacer]);
    assert_eq!(viewport.view_row_absolute(spacer), None);
    assert_eq!(viewport.application_cell(viewport.cursor()), Some(cursor));
    assert_cell_grids_equal(
        &raw,
        &terminal
            .vt
            .screen
            .grid
            .iter()
            .map(|row| row.to_vec())
            .collect::<Vec<_>>(),
        "spaced raw grid",
    );
    assert_eq!(terminal.vt.screen.grid.row_ids(), ids);
    assert_eq!(terminal.grid_version, version);
    terminal.start_selection_projected(&viewport, (spacer, 0));
    assert!(!terminal.has_text_selection());
}

#[test]
fn block_spacing_copy_omits_separator_and_density_returns_identity() {
    let mut terminal = TerminalState::new(24, 8);
    terminal.process_input(b"\x1b]133;A\x07one\x1b]133;C\x07\x1b]133;D;0\x07\r\n\x1b]133;A\x07two");
    let mut policy = ProjectionPolicy::new();
    policy.set_block_spacing(true);
    let mut state = ProjectionViewState::new();
    let bottom = spaced_view(&mut terminal, &policy, &mut state);
    state.set_offset(bottom.max_scroll_offset(), &bottom);
    let viewport = spaced_view(&mut terminal, &policy, &mut state);
    let first = viewport
        .cells()
        .iter()
        .position(|row| row[0].character == 'o')
        .unwrap();
    let second = viewport
        .cells()
        .iter()
        .position(|row| row[0].character == 't')
        .unwrap();
    assert_eq!(second - first, 2);
    terminal.start_selection_projected(&viewport, (first, 0));
    terminal.update_selection_projected(&viewport, (second, 2));
    assert_eq!(
        terminal.copy_selection().as_deref(),
        Some("one                     \ntwo")
    );
    assert!(policy.set_block_spacing(false));
    assert!(!policy.set_block_spacing(false));
    let compact = spaced_view(&mut terminal, &policy, &mut state);
    assert!(!compact.is_transformed());
    assert!(compact
        .row_kinds()
        .iter()
        .all(|kind| *kind == ProjectedRowKind::Raw));
    assert!(std::sync::Arc::ptr_eq(
        &compact.cells_arc(),
        &terminal.get_visible_cells()
    ));
}

#[test]
fn block_spacing_new_prompt_invalidates_cached_plan_before_output_completes() {
    let mut terminal = TerminalState::new(24, 12);
    emit_completed_block(&mut terminal, 0);
    let mut policy = ProjectionPolicy::new();
    policy.set_block_spacing(true);
    let mut state = ProjectionViewState::new();
    assert!(!spaced_view(&mut terminal, &policy, &mut state).is_transformed());
    terminal.process_input(b"\x1b]133;A\x07$ ");
    let second = spaced_view(&mut terminal, &policy, &mut state);
    assert!(second.is_transformed());
    let cached = spaced_view(&mut terminal, &policy, &mut state);
    assert!(std::sync::Arc::ptr_eq(
        &second.cells_arc(),
        &cached.cells_arc()
    ));
    terminal.process_input(b"\x1b]133;A\x07");
    let repeated = spaced_view(&mut terminal, &policy, &mut state);
    // A new A after "$ " is a second, mid-row prompt on the same raw row.
    // That makes the former boundary ambiguous: drop its separator rather
    // than retaining a stale gap or inserting a second one.
    assert_eq!(repeated.document_rows() + 1, second.document_rows());
    assert!(!repeated.is_transformed());
}

#[test]
fn block_spacing_same_row_prompts_and_alternate_screen_fail_closed() {
    let mut terminal = TerminalState::new(24, 8);
    terminal.process_input(b"\x1b]133;A\x07one\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;A\x07two");
    let mut policy = ProjectionPolicy::new();
    policy.set_block_spacing(true);
    let mut state = ProjectionViewState::new();
    assert!(!spaced_view(&mut terminal, &policy, &mut state).is_transformed());
    terminal.process_input(b"\r\n\x1b]133;C\x07\x1b]133;D;0\x07\r\n\x1b]133;A\x07three");
    assert!(spaced_view(&mut terminal, &policy, &mut state).is_transformed());
    terminal.process_input(b"\x1b[?1049hALT");
    let alternate = spaced_view(&mut terminal, &policy, &mut state);
    assert!(!alternate.is_transformed());
    assert!(alternate
        .row_kinds()
        .iter()
        .all(|kind| *kind == ProjectedRowKind::Raw));
    terminal.process_input(b"\x1b[?1049l");
    assert!(spaced_view(&mut terminal, &policy, &mut state).is_transformed());
    let bypass = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        false,
        &policy,
        &mut state,
    );
    assert!(!bypass.is_transformed());
}

#[test]
fn block_spacing_collapsed_cards_keep_exactly_one_separator_per_boundary() {
    let mut terminal = TerminalState::new(24, 12);
    let first = emit_completed_block(&mut terminal, 0);
    let second = emit_completed_block(&mut terminal, 1);
    terminal.process_input(b"\x1b]133;A\x07$ ");
    let mut policy = ProjectionPolicy::new();
    policy.set_block_spacing(true);
    policy.collapse(first);
    policy.collapse(second);
    let mut state = ProjectionViewState::new();
    let bottom = spaced_view(&mut terminal, &policy, &mut state);
    state.set_offset(bottom.max_scroll_offset(), &bottom);
    let viewport = spaced_view(&mut terminal, &policy, &mut state);
    assert_eq!(
        viewport
            .row_kinds()
            .iter()
            .filter(|kind| matches!(kind, ProjectedRowKind::CollapsedSummary { .. }))
            .count(),
        2
    );
    assert_eq!(
        viewport
            .row_kinds()
            .iter()
            .filter(|kind| matches!(kind, ProjectedRowKind::BlockSpacer { .. }))
            .count(),
        2
    );
    let before = viewport.document_rows();
    policy.set_block_spacing(false);
    let compact = spaced_view(&mut terminal, &policy, &mut state);
    assert_eq!(compact.document_rows(), before - 2);
    assert_eq!(compact.effective_collapsed().len(), 2);
}

#[test]
fn block_spacing_top_anchor_survives_streaming_and_density_changes() {
    let mut terminal = TerminalState::new(24, 6);
    for index in 0..8 {
        emit_completed_block(&mut terminal, index);
    }
    terminal.process_input(b"\x1b]133;A\x07$ ");
    let mut policy = ProjectionPolicy::new();
    policy.set_block_spacing(true);
    let mut state = ProjectionViewState::new();
    let bottom = spaced_view(&mut terminal, &policy, &mut state);
    let max = bottom.max_scroll_offset();
    let mut spacer_view = None;
    for offset in 1..=max {
        state.set_offset(offset, &bottom);
        let viewport = spaced_view(&mut terminal, &policy, &mut state);
        if matches!(
            viewport.row_kind(0),
            Some(ProjectedRowKind::BlockSpacer { .. })
        ) {
            spacer_view = Some(viewport);
            break;
        }
    }
    let before = spacer_view.expect("one spacer can anchor the top");
    let Some(ProjectedRowKind::BlockSpacer { before: prompt }) = before.row_kind(0) else {
        unreachable!()
    };
    terminal.process_input(b"\r\nstream\r\n");
    let after = spaced_view(&mut terminal, &policy, &mut state);
    assert_eq!(after.row_kind(0), before.row_kind(0));
    policy.set_block_spacing(false);
    let compact = spaced_view(&mut terminal, &policy, &mut state);
    assert_eq!(compact.raw_anchor_at(DisplayPoint::new(0, 0)), Some(prompt));
}

#[test]
fn block_spacing_clear_and_undo_refresh_boundaries_and_marker_positions() {
    let mut terminal = TerminalState::new(24, 8);
    for index in 0..3 {
        emit_completed_block(&mut terminal, index);
    }
    terminal.process_input(b"\x1b]133;A\x07$ ");
    let mut policy = ProjectionPolicy::new();
    policy.set_block_spacing(true);
    let mut state = ProjectionViewState::new();
    let viewport = spaced_view(&mut terminal, &policy, &mut state);
    let anchor = terminal.command_records()[1].prompt_start;
    assert_eq!(terminal.projected_document_row(&viewport, anchor), Some(3));
    assert_eq!(terminal.clear_completed_blocks(), 3);
    assert!(!spaced_view(&mut terminal, &policy, &mut state).is_transformed());
    assert_eq!(terminal.undo_clear_blocks(), 3);
    assert_eq!(
        spaced_view(&mut terminal, &policy, &mut state).document_rows(),
        viewport.document_rows()
    );
}

#[test]
fn block_spacing_streaming_keeps_historical_spacers_on_incremental_path() {
    let mut terminal = TerminalState::new(24, 4);
    emit_completed_block(&mut terminal, 0);
    emit_completed_block(&mut terminal, 1);
    terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;C\x07");
    let mut policy = ProjectionPolicy::new();
    policy.set_block_spacing(true);
    let mut state = ProjectionViewState::new();
    for _ in 0..8 {
        terminal.process_input(b"line\r\n");
    }
    let before = spaced_view(&mut terminal, &policy, &mut state);
    drop(before);
    PROJECTION_PLAN_BUILD_COUNT.with(|count| count.set(0));
    PROJECTION_PLAN_HISTORY_LAYOUT_VISITS.with(|count| count.set(0));
    for _ in 0..20 {
        terminal.process_input(b"line\r\n");
        let viewport = spaced_view(&mut terminal, &policy, &mut state);
        assert!(viewport.is_transformed());
        assert_eq!(
            viewport.application_cell(viewport.cursor()),
            Some(terminal.get_cursor_pos())
        );
    }
    assert_eq!(PROJECTION_PLAN_BUILD_COUNT.with(|count| count.get()), 0);
    assert_eq!(
        PROJECTION_PLAN_HISTORY_LAYOUT_VISITS.with(|count| count.get()),
        20
    );
}

#[test]
fn block_spacing_incremental_matches_cold_plan_through_history_eviction() {
    let mut terminal = TerminalState::new(24, 4);
    terminal.set_max_scrollback(10);
    for index in 0..4 {
        emit_completed_block(&mut terminal, index);
    }
    terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;C\x07");
    let mut policy = ProjectionPolicy::new();
    policy.set_block_spacing(true);
    let mut state = ProjectionViewState::new();
    for tick in 0..20 {
        terminal.process_input(b"line\r\n");
        let incremental = spaced_view(&mut terminal, &policy, &mut state);
        let prior_plan = terminal
            .projection_plan_cache
            .as_ref()
            .map(|(_, plan)| plan.clone());
        terminal.projection_plan_cache = None;
        terminal.transformed_viewport_cache = None;
        let cold = spaced_view(&mut terminal, &policy, &mut state);
        assert_eq!(
            incremental.document_rows(),
            cold.document_rows(),
            "tick {tick}"
        );
        assert_eq!(incremental.row_kinds(), cold.row_kinds(), "tick {tick}");
        assert_cell_grids_equal(incremental.cells(), cold.cells(), "incremental spacing");
        if let (Some(before), Some((_, after))) = (prior_plan, &terminal.projection_plan_cache) {
            assert_eq!(before.rows, after.rows, "tick {tick}: full projected rows");
        }
    }
}

#[test]
fn block_spacing_reflow_never_splits_joined_or_mid_row_prompt() {
    let mut terminal = TerminalState::new(8, 4);
    terminal.process_input(
        b"\x1b]133;A\x07abcdefgh\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;A\x07IJKL\r\n",
    );
    for _ in 0..8 {
        terminal.process_input(b"tail\r\n");
    }
    terminal.on_resize(16, 4);
    let mut policy = ProjectionPolicy::new();
    policy.set_block_spacing(true);
    let mut state = ProjectionViewState::new();
    let viewport = spaced_view(&mut terminal, &policy, &mut state);
    // An old-width pending-wrap sentinel is ambiguous after widening. Its
    // apparent mid-row boundary cannot produce a synthetic separator.
    assert!(!viewport.is_transformed());
}

#[test]
fn ineffective_block_spacing_keeps_raw_reveal_and_history_state() {
    let mut terminal = TerminalState::new(24, 4);
    terminal.process_input(b"\x1b]133;A\x07one\r\n");
    for _ in 0..8 {
        terminal.process_input(b"tail\r\n");
    }
    let anchor = terminal.command_records()[0].prompt_start;
    let mut policy = ProjectionPolicy::new();
    policy.set_block_spacing(true);
    let mut state = ProjectionViewState::new();
    terminal.scroll_offset = 2;
    let viewport = spaced_view(&mut terminal, &policy, &mut state);
    assert!(!viewport.is_transformed());
    assert!(!state.is_transformed());
    assert_eq!(terminal.scroll_offset, 2);
    assert_eq!(
        terminal.reveal_buffer_anchor_in_projection(&policy, &mut state, anchor),
        ProjectedBufferAnchorLocation::Identity
    );
}

#[test]
fn block_spacing_narrowing_does_not_turn_midrow_prompt_into_false_boundary() {
    let mut terminal = TerminalState::new(8, 4);
    terminal.process_input(b"\x1b]133;A\x07abc\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;A\x07DEF\r\n");
    for _ in 0..8 {
        terminal.process_input(b"tail\r\n");
    }
    assert_eq!(terminal.command_records()[1].prompt_start.column, 3);
    terminal.on_resize(2, 4);
    let mut policy = ProjectionPolicy::new();
    policy.set_block_spacing(true);
    let mut state = ProjectionViewState::new();
    let viewport = spaced_view(&mut terminal, &policy, &mut state);
    assert!(!viewport.is_transformed());
    assert!(!state.is_transformed());
}

#[test]
fn block_spacing_zero_width_commands_sharing_first_prompt_do_not_gain_leading_gap() {
    let mut terminal = TerminalState::new(24, 8);
    terminal.process_input(
        b"banner\r\n\x1b]133;A\x07\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;A\x07prompt",
    );
    assert_eq!(terminal.command_records().len(), 2);
    assert_eq!(
        terminal.command_records()[0].prompt_start,
        terminal.command_records()[1].prompt_start
    );
    let mut policy = ProjectionPolicy::new();
    policy.set_block_spacing(true);
    let mut state = ProjectionViewState::new();
    assert!(!spaced_view(&mut terminal, &policy, &mut state).is_transformed());
}

#[test]
fn native_block_chrome_first_prompt_keeps_status_and_six_row_input_visible() {
    let mut terminal = TerminalState::new(40, 20);
    let mut policy = ProjectionPolicy::new();
    policy.set_block_chrome(true, 4);
    let mut state = ProjectionViewState::new();
    assert!(!spaced_view(&mut terminal, &policy, &mut state).is_transformed());
    terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07");
    let original = terminal.get_visible_cells();
    let cursor = terminal.get_cursor_pos();
    let viewport = spaced_view(&mut terminal, &policy, &mut state);
    assert_eq!(viewport.document_rows(), 20);
    assert_eq!(viewport.cursor().row, 4);
    assert_eq!(viewport.application_cell(viewport.cursor()), Some(cursor));
    for row in 0..4 {
        assert!(
            matches!(viewport.row_kind(row), Some(ProjectedRowKind::CompanionStatus { index, total: 4, .. }) if index == row)
        );
        assert_eq!(viewport.view_row_absolute(row), None);
        for column in 0..viewport.columns() {
            let point = DisplayPoint::new(row, column);
            assert_eq!(viewport.raw_anchor_at(point), None);
            assert_eq!(viewport.application_cell(point), None);
        }
        terminal.start_selection_projected(&viewport, (row, 0));
        assert!(!terminal.has_text_selection());
    }
    assert!((4..10).all(|row| viewport
        .application_cell(DisplayPoint::new(row, 0))
        .is_some()));
    assert_eq!(
        (
            terminal.vt.screen.grid.row_len(),
            terminal.vt.screen.grid.rows()
        ),
        (40, 20)
    );
    assert_cell_grids_equal(
        original.as_ref(),
        terminal.get_visible_cells().as_ref(),
        "native chrome leaves raw cells untouched",
    );
}

#[test]
fn native_block_chrome_metadata_spacer_status_order_and_copy_are_exact() {
    let mut terminal = TerminalState::new(24, 20);
    terminal.process_input(b"\x1b]133;A\x07one\x1b]133;C\x07\x1b]133;D;0\x07\r\n\x1b]133;A\x07two");
    let mut policy = ProjectionPolicy::new();
    policy.set_block_spacing(true);
    policy.set_block_chrome(true, 4);
    let mut state = ProjectionViewState::new();
    let viewport = spaced_view(&mut terminal, &policy, &mut state);
    assert!(matches!(
        viewport.row_kind(0),
        Some(ProjectedRowKind::BlockHeader { .. })
    ));
    assert_eq!(viewport.cells()[1][0].character, 'o');
    assert!(matches!(
        viewport.row_kind(2),
        Some(ProjectedRowKind::BlockSpacer { .. })
    ));
    assert!((3..7).all(|row| matches!(
        viewport.row_kind(row),
        Some(ProjectedRowKind::CompanionStatus { .. })
    )));
    assert_eq!(viewport.cells()[7][0].character, 't');
    terminal.start_selection_projected(&viewport, (1, 0));
    terminal.update_selection_projected(&viewport, (7, 2));
    assert_eq!(
        terminal.copy_selection().as_deref(),
        Some("one                     \ntwo")
    );
    assert_eq!(viewport.application_cell(DisplayPoint::new(0, 0)), None);
    assert_eq!(viewport.raw_anchor_at(DisplayPoint::new(0, 0)), None);
    terminal.clear_text_selection();
    terminal.start_selection_projected(&viewport, (0, 0));
    assert!(!terminal.has_text_selection());
}

#[test]
fn native_block_chrome_collapse_resize_modes_and_status_toggle_preserve_anchors() {
    let mut terminal = TerminalState::new(24, 20);
    let sequence = emit_completed_block(&mut terminal, 0);
    terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07");
    let prompt = terminal.command_records().back().unwrap().prompt_start;
    let mut policy = ProjectionPolicy::new();
    policy.set_block_spacing(true);
    policy.set_block_chrome(true, 4);
    policy.collapse(sequence);
    let mut state = ProjectionViewState::new();
    for width in [24, 8, 1, 40] {
        terminal.on_resize(width, 20);
        let viewport = spaced_view(&mut terminal, &policy, &mut state);
        assert_eq!(
            viewport.effective_collapsed().contains(&sequence),
            terminal.finished_output_range(sequence).is_some(),
            "width={width}"
        );
        assert!(viewport.row_kinds().iter().any(|kind| matches!(kind, ProjectedRowKind::BlockHeader { sequence: candidate, .. } if *candidate == sequence)));
        let cursor = viewport.cursor();
        assert_eq!(
            viewport.application_cell(cursor),
            Some(terminal.get_cursor_pos())
        );
        let buffer = terminal
            .buffer_anchor_to_projected(&viewport, prompt)
            .unwrap();
        assert_eq!(
            viewport.application_cell(buffer).unwrap().0,
            terminal.buffer_anchor_to_absolute(prompt).unwrap().0 - terminal.scrollback.len()
        );
    }
    policy.set_block_chrome(true, 0);
    assert!(!spaced_view(&mut terminal, &policy, &mut state)
        .row_kinds()
        .iter()
        .any(|kind| matches!(kind, ProjectedRowKind::CompanionStatus { .. })));
    policy.set_block_chrome(true, 2);
    assert_eq!(
        spaced_view(&mut terminal, &policy, &mut state)
            .row_kinds()
            .iter()
            .filter(|kind| matches!(kind, ProjectedRowKind::CompanionStatus { .. }))
            .count(),
        2
    );
    let bypass = terminal.projected_viewport_with_state(
        HistoryProjection::identity(),
        false,
        &policy,
        &mut state,
    );
    assert!(!bypass.is_transformed());
    terminal.process_input(b"\x1b[?1049h");
    assert!(!spaced_view(&mut terminal, &policy, &mut state).is_transformed());
    terminal.process_input(b"\x1b[?1049l");
    assert!(spaced_view(&mut terminal, &policy, &mut state).is_transformed());
}

#[test]
fn native_block_chrome_rejects_shared_prompts_and_preserves_lower_grid_content() {
    let mut terminal = TerminalState::new(24, 20);
    terminal.process_input(b"\x1b]133;A\x07\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;A\x07prompt");
    let mut policy = ProjectionPolicy::new();
    policy.set_block_chrome(true, 4);
    let mut state = ProjectionViewState::new();
    assert!(!spaced_view(&mut terminal, &policy, &mut state).is_transformed());
    let mut terminal = TerminalState::new(24, 20);
    terminal.process_input(b"\x1b]133;A\x07$ \x1b[20;1Hbottom\x1b[1;3H");
    let viewport = spaced_view(&mut terminal, &policy, &mut ProjectionViewState::new());
    assert_eq!(viewport.document_rows(), 24);
    assert!(viewport.cells().iter().any(|row| row
        .iter()
        .map(|cell| cell.character)
        .collect::<String>()
        .starts_with("bottom")));
}

#[test]
fn native_block_chrome_status_top_anchor_survives_stream_and_row_count_change() {
    let mut terminal = TerminalState::new(24, 8);
    for index in 0..4 {
        emit_completed_block(&mut terminal, index);
    }
    terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;C\x07");
    terminal.process_input(b"\r\nline\r\nline\r\nline\r\nline\r\n");
    let mut policy = ProjectionPolicy::new();
    policy.set_block_chrome(true, 4);
    let mut state = ProjectionViewState::new();
    let bottom = spaced_view(&mut terminal, &policy, &mut state);
    let mut anchored = None;
    for offset in 1..=bottom.max_scroll_offset() {
        state.set_offset(offset, &bottom);
        let viewport = spaced_view(&mut terminal, &policy, &mut state);
        if matches!(
            viewport.row_kind(0),
            Some(ProjectedRowKind::CompanionStatus { index: 0, .. })
        ) {
            anchored = Some(viewport);
            break;
        }
    }
    let before = anchored.expect("status can anchor a scrolled viewport");
    terminal.process_input(b"\r\noutput\r\n");
    let after = spaced_view(&mut terminal, &policy, &mut state);
    assert_eq!(after.row_kind(0), before.row_kind(0));
    let Some(ProjectedRowKind::CompanionStatus { before: prompt, .. }) = before.row_kind(0) else {
        unreachable!()
    };
    policy.set_block_chrome(true, 0);
    let hidden = spaced_view(&mut terminal, &policy, &mut state);
    assert_eq!(hidden.raw_anchor_at(DisplayPoint::new(0, 0)), Some(prompt));
}

#[test]
fn native_block_chrome_never_trims_rendition_or_hyperlink_blank_tail() {
    for rendition in [
        "\x1b[41m",
        "\x1b[31m",
        "\x1b[1m",
        "\x1b]8;;https://example.com\x07",
    ] {
        let mut terminal = TerminalState::new(24, 20);
        terminal.process_input(b"\x1b]133;A\x07$ ");
        terminal.process_input(format!("\x1b[20;1H{rendition} \x1b[1;3H").as_bytes());
        let tail = terminal.vt.screen.grid[19].to_vec();
        let mut policy = ProjectionPolicy::new();
        policy.set_block_chrome(true, 4);
        let viewport = spaced_view(&mut terminal, &policy, &mut ProjectionViewState::new());
        assert_eq!(viewport.document_rows(), 24, "rendition {rendition:?}");
        assert_cell_grids_equal(
            &[tail],
            &[viewport.cells().last().unwrap().clone()],
            "decorated tail retained",
        );
    }
}

#[test]
fn native_block_chrome_streaming_keeps_incremental_history_and_matches_cold_eviction() {
    let mut terminal = TerminalState::new(24, 4);
    terminal.set_max_scrollback(16);
    emit_completed_block(&mut terminal, 0);
    emit_completed_block(&mut terminal, 1);
    terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;C\x07");
    let mut policy = ProjectionPolicy::new();
    policy.set_block_spacing(true);
    policy.set_block_chrome(true, 4);
    let mut state = ProjectionViewState::new();
    for _ in 0..8 {
        terminal.process_input(b"line\r\n");
    }
    drop(spaced_view(&mut terminal, &policy, &mut state));
    PROJECTION_PLAN_BUILD_COUNT.with(|count| count.set(0));
    PROJECTION_PLAN_HISTORY_LAYOUT_VISITS.with(|count| count.set(0));
    for _ in 0..4 {
        terminal.process_input(b"line\r\n");
        let viewport = spaced_view(&mut terminal, &policy, &mut state);
        assert_eq!(
            viewport.application_cell(viewport.cursor()),
            Some(terminal.get_cursor_pos())
        );
    }
    assert_eq!(PROJECTION_PLAN_BUILD_COUNT.with(|count| count.get()), 0);
    assert_eq!(
        PROJECTION_PLAN_HISTORY_LAYOUT_VISITS.with(|count| count.get()),
        4
    );
    for tick in 0..20 {
        terminal.process_input(b"line\r\n");
        let incremental = spaced_view(&mut terminal, &policy, &mut state);
        terminal.projection_plan_cache = None;
        terminal.transformed_viewport_cache = None;
        let cold = spaced_view(&mut terminal, &policy, &mut state);
        assert_eq!(
            incremental.document_rows(),
            cold.document_rows(),
            "tick {tick}"
        );
        assert_eq!(incremental.row_kinds(), cold.row_kinds(), "tick {tick}");
        assert_cell_grids_equal(incremental.cells(), cold.cells(), "native chrome streaming");
    }
}

#[test]
fn native_block_chrome_search_reveal_keeps_exact_raw_anchor_across_status_changes() {
    let mut terminal = TerminalState::new(24, 8);
    for index in 0..6 {
        emit_completed_block(&mut terminal, index);
    }
    terminal.process_input(b"\x1b]133;A\x07$ ");
    let anchor = terminal.command_records()[1].output_start.unwrap();
    let mut policy = ProjectionPolicy::new();
    policy.set_block_spacing(true);
    policy.set_block_chrome(true, 4);
    let mut state = ProjectionViewState::new();
    drop(spaced_view(&mut terminal, &policy, &mut state));
    assert!(matches!(
        terminal.reveal_buffer_anchor_in_projection(&policy, &mut state, anchor),
        ProjectedBufferAnchorLocation::Visible { .. }
    ));
    let before = spaced_view(&mut terminal, &policy, &mut state);
    let first = terminal
        .buffer_anchor_to_projected(&before, anchor)
        .unwrap();
    assert_eq!(first.row, 0);
    let raw = before.raw_anchor_at(first).unwrap();
    policy.set_block_chrome(true, 2);
    let after = spaced_view(&mut terminal, &policy, &mut state);
    assert_eq!(
        after.raw_anchor_at(terminal.buffer_anchor_to_projected(&after, anchor).unwrap()),
        Some(raw)
    );
    policy.set_block_chrome(false, 0);
    let hidden = spaced_view(&mut terminal, &policy, &mut state);
    assert_eq!(
        hidden.raw_anchor_at(
            terminal
                .buffer_anchor_to_projected(&hidden, anchor)
                .unwrap()
        ),
        Some(raw)
    );
}

#[test]
fn native_block_chrome_never_trims_blank_rows_owned_by_kitty_images() {
    let mut terminal = TerminalState::new(24, 20);
    terminal.process_input(b"\x1b]133;A\x07$ \x1b[20;1H");
    terminal.process_input(KITTY_ONE_PIXEL_RGBA_APC);
    terminal.process_input(b"\x1b_Ga=p,i=41,c=1,r=1,C=1\x1b\\\x1b[1;3H");
    assert_eq!(terminal.kitty_graphics.get_placements().len(), 1);
    let mut policy = ProjectionPolicy::new();
    policy.set_block_chrome(true, 4);
    let viewport = spaced_view(&mut terminal, &policy, &mut ProjectionViewState::new());
    assert_eq!(viewport.document_rows(), 24);
    assert_eq!(
        viewport.application_cell(DisplayPoint::new(19, 0)),
        Some((19, 0))
    );
    assert_eq!(terminal.kitty_graphics.get_placements()[0].y, 19);
}

#[test]
fn native_block_chrome_never_trims_wrapped_default_spaces_or_their_continuation() {
    let mut terminal = TerminalState::new(24, 20);
    terminal.process_input(b"\x1b]133;A\x07$ \x1b[19;1H");
    terminal.process_input(&[b' '; 25]);
    terminal.process_input(b"\x1b[1;3H");
    assert!(terminal.vt.screen.grid.row_wrapped[18]);
    assert!(terminal.vt.screen.grid[18]
        .iter()
        .chain(terminal.vt.screen.grid[19].iter())
        .all(|cell| cell.character == ' ' && cell.background == Color::Default));
    let mut policy = ProjectionPolicy::new();
    policy.set_block_chrome(true, 4);
    let viewport = spaced_view(&mut terminal, &policy, &mut ProjectionViewState::new());
    assert_eq!(viewport.document_rows(), 24);
    assert!(viewport.row_wrapped()[18]);
    assert_eq!(
        viewport.application_cell(DisplayPoint::new(18, 0)),
        Some((18, 0))
    );
    assert_eq!(
        viewport.application_cell(DisplayPoint::new(19, 0)),
        Some((19, 0))
    );
}

#[test]
fn native_block_chrome_keeps_header_when_background_output_is_fully_collapsed() {
    let mut terminal = TerminalState::new(24, 20);
    terminal.process_input(b"\x1b]133;A\x07\x1b]133;C;id=background\x07background\r\n\x1b]133;D;0;id=background\x07\x1b]133;A\x07$ ");
    let record = &terminal.command_records()[0];
    assert_eq!(record.prompt_start, record.output_start.unwrap());
    let sequence = record.sequence;
    let mut policy = ProjectionPolicy::new();
    policy.set_block_chrome(true, 4);
    policy.collapse(sequence);
    let viewport = spaced_view(&mut terminal, &policy, &mut ProjectionViewState::new());
    let header = viewport.row_kinds().iter().position(|kind| matches!(kind, ProjectedRowKind::BlockHeader { sequence: owner, .. } if *owner == sequence)).expect("completed background card retains metadata");
    assert!(
        matches!(viewport.row_kind(header + 1), Some(ProjectedRowKind::CollapsedSummary { key, .. }) if key.zone_id == sequence)
    );
    assert_eq!(
        viewport.application_cell(DisplayPoint::new(header, 0)),
        None
    );
    assert_eq!(viewport.raw_anchor_at(DisplayPoint::new(header, 0)), None);
    assert_eq!(viewport.row_kinds().iter().filter(|kind| matches!(kind, ProjectedRowKind::BlockHeader { sequence: owner, .. } if *owner == sequence)).count(), 1);
}

fn chat_policy() -> ProjectionPolicy {
    let mut policy = ProjectionPolicy::new();
    policy.set_chat_mode(true);
    policy.set_block_spacing(true);
    policy.set_block_chrome(true, 0);
    policy
}

fn chat_pair(terminal: &mut TerminalState, command: &str, output: &str) {
    terminal.process_input(
        format!(
            "\x1b]133;A\x07$ \x1b]133;B\x07{command}\r\n\x1b]133;C\x07{output}\r\n\x1b]133;D;0\x07"
        )
        .as_bytes(),
    );
}

fn chat_prompt(terminal: &mut TerminalState, input: &str) {
    terminal.process_input(format!("\x1b]133;A\x07$ \x1b]133;B\x07{input}").as_bytes());
}

#[test]
fn chat_shared_composer_changes_history_alignment_without_moving_native_input() {
    let mut terminal = TerminalState::new(80, 24);
    chat_pair(&mut terminal, "printf retained", "retained output");
    chat_prompt(&mut terminal, "printf 'unfinished café'");
    let records = format!("{:?}", terminal.command_records());
    let grid = terminal.get_visible_cells();
    let mut state = ProjectionViewState::new();
    let mut policy = chat_policy();
    policy.set_chat_command_bubbles(false);
    let block = spaced_view(&mut terminal, &policy, &mut state);
    let block_command = block
        .chat_command_spans()
        .first()
        .expect("real completed command");
    assert_eq!(
        block_command.column, 0,
        "Block keeps traditional left-aligned cells"
    );
    let block_anchor = block.raw_anchor_at(DisplayPoint::new(block_command.rows.start, 0));
    assert!(block_anchor.is_some());
    let block_dock = block.chat_composer_rows().expect("one native composer");
    let block_cursor = block.cursor();
    let cursor_origin = block.raw_anchor_at(block_cursor);
    assert!(cursor_origin.is_some());
    policy.set_chat_command_bubbles(true);
    let chat = spaced_view(&mut terminal, &policy, &mut state);
    let chat_command = chat
        .chat_command_spans()
        .first()
        .expect("same completed command");
    assert_eq!(chat_command.column, 1, "Chat uses one stable left inset");
    assert_eq!(
        chat.raw_anchor_at(DisplayPoint::new(
            chat_command.rows.start,
            chat_command.column
        )),
        block_anchor
    );
    assert_eq!(chat.chat_composer_rows(), Some(block_dock));
    assert_eq!(chat.raw_anchor_at(chat.cursor()), cursor_origin);
    assert_eq!(
        format!("{:?}", terminal.get_visible_cells()),
        format!("{:?}", grid),
        "presentation never rewrites any PTY cell or its attributes"
    );
    assert_eq!(format!("{:?}", terminal.command_records()), records);
}

#[test]
fn chat_history_redraw_and_mode_switch_preserve_draft_and_command_identity() {
    let mut terminal = TerminalState::new(80, 24);
    chat_pair(&mut terminal, "printf first", "first");
    chat_pair(&mut terminal, "printf second", "second");
    let draft = "printf 'unfinished draft café'";
    chat_prompt(&mut terminal, draft);
    let records = format!("{:?}", terminal.command_records());
    let prompt = terminal.command_records().back().unwrap().clone();
    let mut state = ProjectionViewState::new();
    let mut policy = ProjectionPolicy::new();

    // Shell history owns the draft. Model its actual terminal redraws for
    // Up, Up, Down, Down, including shorter and Unicode replacements. No C
    // marker or Enter is emitted: browsing must remain the same editing block.
    for input in [
        draft,
        "printf second",
        "printf first",
        "printf second",
        draft,
    ] {
        terminal.process_input(format!("\r\x1b[2K$ {input}").as_bytes());
        let raw_cursor = terminal.get_cursor_pos();
        let raw_rows: Vec<String> = terminal
            .vt
            .screen
            .grid
            .iter()
            .map(|row| row.iter().map(|cell| cell.character).collect())
            .collect();
        assert_eq!(raw_rows[raw_cursor.0].trim_end(), format!("$ {input}"));
        for mode in [2, 0, 1, 2, 1, 0, 2] {
            policy.set_block_spacing(mode != 0);
            policy.set_block_chrome(mode != 0, 0);
            policy.set_chat_mode(mode == 2);
            let view = terminal.projected_viewport_with_state(
                HistoryProjection::identity(),
                mode != 0,
                &policy,
                &mut state,
            );
            assert_eq!(view.application_cell(view.cursor()), Some(raw_cursor));
            assert_eq!(view.chat_composer_rows().is_some(), mode == 2);
            assert_eq!(format!("{:?}", terminal.command_records()), records);
            assert!(terminal.shell_is_prompt_ready());
            assert!(!terminal.prompt_input_is_empty());
            assert!(ChatInputAction::Submit {
                sequence: prompt.sequence
            }
            .is_current(&terminal));
            for (row, expected) in raw_rows.iter().enumerate() {
                let actual: String = terminal.vt.screen.grid[row]
                    .iter()
                    .map(|cell| cell.character)
                    .collect();
                assert_eq!(&actual, expected, "mode {mode} changed shell-owned text");
            }
        }
    }
    assert_eq!(terminal.command_records().len(), 3);
    assert_eq!(
        terminal.command_records().back().unwrap().state,
        CommandState::Editing
    );
}

#[test]
fn chat_projection_pins_real_prompt_and_left_aligns_command_without_fake_cells() {
    let mut terminal = TerminalState::new(80, 24);
    chat_pair(&mut terminal, "printf hello", "hello");
    chat_prompt(&mut terminal, "draft");
    let raw_before = terminal.vt.screen.grid.clone();
    let raw_cursor = terminal.get_cursor_pos();
    let viewport = spaced_view(
        &mut terminal,
        &chat_policy(),
        &mut ProjectionViewState::new(),
    );
    let composer = viewport.chat_composer_rows().expect("ready prompt docks");
    assert_eq!(composer.end, 24);
    assert!(composer.start > 12);
    let command = &viewport.chat_command_spans()[0];
    assert_eq!(
        command.column, 1,
        "short commands share a left reading edge"
    );
    assert_eq!(command.columns, "$ printf hello".len());
    assert_eq!(
        viewport.raw_anchor_at(DisplayPoint::new(command.rows.start, command.column - 1)),
        None
    );
    assert_eq!(
        viewport.application_cell(DisplayPoint::new(command.rows.start, command.column - 1)),
        None
    );
    let mapped = viewport.application_cell(viewport.cursor()).unwrap();
    assert_eq!(mapped, raw_cursor);
    assert!(composer.contains(&viewport.cursor().row));
    assert_eq!(terminal.vt.screen.grid.rows(), raw_before.rows());
    assert_eq!(terminal.vt.screen.grid.row_len(), raw_before.row_len());
    for row in 0..raw_before.rows() {
        assert_eq!(
            terminal.vt.screen.grid[row]
                .iter()
                .map(|cell| cell.character)
                .collect::<String>(),
            raw_before[row]
                .iter()
                .map(|cell| cell.character)
                .collect::<String>()
        );
    }
    let start = command.rows.start;
    let left = command.column;
    terminal.start_selection_projected(&viewport, (start, left));
    terminal.update_selection_projected(&viewport, (start, left + "$ printf hello".len() - 1));
    assert_eq!(terminal.copy_selection().as_deref(), Some("$ printf hello"));
    terminal.start_selection_projected(&viewport, (start, left - 1));
    assert!(
        !terminal.has_text_selection(),
        "capsule padding cannot become terminal text"
    );
}

#[test]
fn chat_multiline_prompt_stays_with_wrapped_input_after_shell_redraw() {
    for bubbles in [false, true] {
        let mut terminal = TerminalState::new(100, 40);
        let mut policy = chat_policy();
        policy.set_chat_command_bubbles(bubbles);
        let mut state = ProjectionViewState::new();
        let prompt = "user@host ~/repo/project (main)\r\n❯ ";
        terminal.process_input(b"older output\r\n");
        terminal.process_input(format!("\x1b]133;A\x07{prompt}\x1b]133;B\x07").as_bytes());
        // Shell redraws at an exact 100-column boundary, immediately after
        // it, across several rows, then back to a short draft. CRLF realizes
        // the pending wrap before the shell positions its caret at column 0.
        for (up, input, caret) in [
            (0, String::new(), ""),
            (1, "l".repeat(98), "\r\n\x1b[1G"),
            (2, "l".repeat(99), "\x1b[2G"),
            (2, "l".repeat(650), "\x1b[53G"),
            (7, "draft".to_string(), "\x1b[8G"),
        ] {
            if !input.is_empty() {
                terminal.process_input(
                    format!("\x1b[1G\x1b[{up}A\x1b[J{prompt}{input}{caret}").as_bytes(),
                );
            }
            let view = spaced_view(&mut terminal, &policy, &mut state);
            let dock = view.chat_composer_rows().unwrap();
            assert_eq!(
                view.cells()[dock.start]
                    .iter()
                    .map(|cell| cell.character)
                    .collect::<String>()
                    .trim_end(),
                "user@host ~/repo/project (main)",
                "the path is the first row inside the dock"
            );
            assert!(
                view.cells()[..dock.start].iter().all(|row| !row
                    .iter()
                    .map(|cell| cell.character)
                    .collect::<String>()
                    .contains("user@host")),
                "the prompt must not appear in history"
            );
            assert_eq!(
                view.application_cell(view.cursor()),
                Some(terminal.get_cursor_pos())
            );
        }
    }
}

#[test]
fn chat_docked_input_places_footer_directly_after_native_rows() {
    for bubbles in [false, true] {
        for input in [
            "",
            "one\r\ntwo",
            "one\r\ntwo\r\nthree",
            "one\r\ntwo\r\nthree\r\nfour",
        ] {
            let mut terminal = TerminalState::new(80, 24);
            chat_pair(&mut terminal, "printf retained", "retained output");
            chat_prompt(&mut terminal, input);
            let native_rows = terminal.native_prompt_input_rows().unwrap();
            let native_cursor = terminal.get_cursor_pos();
            let native_cells = format!("{:?}", terminal.get_visible_cells());
            let mut policy = chat_policy();
            policy.set_chat_command_bubbles(bubbles);
            let view = spaced_view(&mut terminal, &policy, &mut ProjectionViewState::new());
            let dock = view.chat_composer_rows().expect("short real prompt docks");
            let footer = dock
                .clone()
                .find(|&row| {
                    matches!(
                        view.row_kind(row),
                        Some(ProjectedRowKind::CompanionStatus { .. })
                    )
                })
                .expect("toolbar remains below the editor");
            assert_eq!(
                footer - view.cursor().row,
                1,
                "the footer follows the last real input row without extra blank lines"
            );
            assert_eq!(view.application_cell(view.cursor()), Some(native_cursor));
            assert_eq!(dock.start + native_rows, footer);
            for row in footer..dock.end {
                assert!(view.cells()[row].iter().all(|cell| cell.character == ' '));
                for column in 0..view.columns() {
                    assert_eq!(view.raw_anchor_at(DisplayPoint::new(row, column)), None);
                    assert_eq!(view.application_cell(DisplayPoint::new(row, column)), None);
                }
            }
            assert_eq!(format!("{:?}", terminal.get_visible_cells()), native_cells);
            assert_eq!(terminal.get_cursor_pos(), native_cursor);
        }
    }
}

#[test]
fn chat_command_capsules_keep_one_left_edge_when_the_window_widens() {
    let mut terminal = TerminalState::new(40, 24);
    chat_pair(&mut terminal, "echo hi", "hi");
    chat_pair(&mut terminal, "printf retained", "retained");
    chat_prompt(&mut terminal, "draft");
    let policy = chat_policy();
    for columns in [40, 80, 120, 40] {
        terminal.on_resize(columns, 24);
        let view = spaced_view(&mut terminal, &policy, &mut ProjectionViewState::new());
        assert_eq!(view.chat_command_spans().len(), 2);
        for command in view.chat_command_spans() {
            assert_eq!(command.column, 1, "resizing keeps the reading edge stable");
            let (left, right) = view.real_column_bounds(command.rows.start).unwrap();
            assert_eq!(left, command.column);
            assert_eq!(right - left + 1, command.columns);
        }
    }
}

#[test]
fn chat_history_scroll_keeps_prompt_raw_origins_and_document_rows_independent() {
    let mut terminal = TerminalState::new(80, 20);
    for index in 0..40 {
        chat_pair(
            &mut terminal,
            &format!("echo line{index}"),
            &format!("line{index}"),
        );
    }
    chat_prompt(&mut terminal, "pending");
    let policy = chat_policy();
    let mut state = ProjectionViewState::new();
    let bottom = spaced_view(&mut terminal, &policy, &mut state);
    let dock = bottom.chat_composer_rows().unwrap();
    let cursor = bottom.cursor();
    let origin = bottom.raw_anchor_at(cursor).unwrap();
    state.set_offset(70, &bottom);
    let history = spaced_view(&mut terminal, &policy, &mut state);
    assert!(history.scroll_offset() > 0);
    assert_eq!(history.chat_composer_rows(), Some(dock.clone()));
    assert_eq!(history.cursor(), cursor);
    assert_eq!(history.raw_anchor_at(cursor), Some(origin));
    assert_eq!(
        history.view_document_row(dock.start),
        bottom.view_document_row(dock.start)
    );
    assert!(
        history.view_document_row(dock.start - 1).unwrap() + 1
            < history.view_document_row(dock.start).unwrap()
    );
    let command = history.chat_command_spans().first().unwrap();
    terminal.start_selection_projected(&history, (command.rows.start, command.column));
    let before = terminal.copy_selection();
    terminal.update_selection_projected(&history, (cursor.row, cursor.column));
    assert_eq!(
        terminal.copy_selection(),
        before,
        "dragging into the separate composer never selects hidden history"
    );
}

#[test]
fn chat_running_password_and_alternate_screen_keep_native_input_ownership() {
    use jterm_core::chat_mode::ChatSurface;
    let mut terminal = TerminalState::new(80, 24);
    chat_prompt(&mut terminal, "read secret");
    let sequence = terminal.command_records().back().unwrap().sequence;
    let submit = ChatInputAction::Submit { sequence };
    assert!(submit.is_current(&terminal));
    terminal.process_input(b"\r\n\x1b]133;C\x07Password: ");
    assert_eq!(terminal.chat_surface(), ChatSurface::Running);
    assert!(!submit.is_current(&terminal));
    assert!(ChatInputAction::Interrupt { sequence }.is_current(&terminal));
    let policy = chat_policy();
    let mut state = ProjectionViewState::new();
    let running = spaced_view(&mut terminal, &policy, &mut state);
    assert_eq!(running.chat_composer_rows(), None);
    assert_eq!(
        running.application_cell(running.cursor()),
        Some(terminal.get_cursor_pos())
    );
    terminal.process_input(b"\x1b[?1049h\x1b[?1000hFULLSCREEN");
    let full = spaced_view(&mut terminal, &policy, &mut state);
    assert!(full.key().is_bypass());
    assert_eq!(terminal.chat_surface(), ChatSurface::Fullscreen);
    assert!(full.chat_command_spans().is_empty());
    assert_eq!(full.chat_composer_rows(), None);
    assert!(!ChatInputAction::Interrupt { sequence }.is_current(&terminal));
    terminal.process_input(b"\x1b[?1000l\x1b[?1049l\r\n\x1b]133;D;0\x07");
    assert_eq!(terminal.chat_surface(), ChatSurface::Passthrough);
    chat_prompt(&mut terminal, "");
    let ready = spaced_view(&mut terminal, &policy, &mut state);
    assert_eq!(terminal.chat_surface(), ChatSurface::Prompt);
    assert!(ready.chat_composer_rows().is_some());
    assert!(
        !submit.is_current(&terminal),
        "old prompt buttons cannot target a new command"
    );
}

#[test]
fn chat_unknown_boundaries_are_exact_native_passthrough() {
    let mut terminal = TerminalState::new(40, 12);
    terminal.process_input(b"login: user\r\nPassword: ");
    let native = terminal.projected_viewport(HistoryProjection::identity(), false);
    let chat = spaced_view(
        &mut terminal,
        &chat_policy(),
        &mut ProjectionViewState::new(),
    );
    assert!(chat.key().is_bypass());
    assert!(std::sync::Arc::ptr_eq(
        &native.cells_arc(),
        &chat.cells_arc()
    ));
    assert_eq!(chat.cursor(), native.cursor());
    assert!(chat.chat_composer_rows().is_none());
}

#[test]
fn chat_submit_waits_for_shell_acknowledgment_and_interrupt_never_marks_complete() {
    let mut terminal = TerminalState::new(80, 24);
    chat_prompt(&mut terminal, "echo hello");
    let sequence = terminal.command_records().back().unwrap().sequence;
    let submit = ChatInputAction::Submit { sequence };
    terminal.note_chat_input_accepted(submit);
    assert!(
        !submit.is_current(&terminal),
        "repeated button clicks cannot append another Enter"
    );
    terminal.process_input(b"unrelated output");
    assert!(
        !submit.is_current(&terminal),
        "arbitrary output is not a prompt acknowledgment"
    );
    terminal.process_input(b"\x1b]133;B\x07");
    assert!(submit.is_current(&terminal));
    terminal.process_input(b"\r\n\x1b]133;C\x07waiting");
    let interrupt = ChatInputAction::Interrupt { sequence };
    terminal.note_chat_input_accepted(interrupt);
    assert_eq!(
        terminal.chat_surface(),
        jterm_core::chat_mode::ChatSurface::Running
    );
    assert!(!terminal.command_records().back().unwrap().complete);
}

#[test]
fn chat_multiline_wide_commands_and_resizes_preserve_raw_search_and_copy() {
    for cols in [20, 40, 80] {
        let mut terminal = TerminalState::new(80, 24);
        chat_pair(&mut terminal, "echo 你好\r\nsecond line", "结果");
        chat_prompt(&mut terminal, "");
        terminal.on_resize(cols, 24);
        let viewport = spaced_view(
            &mut terminal,
            &chat_policy(),
            &mut ProjectionViewState::new(),
        );
        let command_anchor = terminal.command_records()[0].command_start.unwrap();
        let point = terminal
            .buffer_anchor_to_projected(&viewport, command_anchor)
            .unwrap();
        let raw = viewport.raw_anchor_at(point).unwrap();
        assert_eq!(raw.column, command_anchor.column);
        assert_eq!(viewport.cells()[point.row][point.column].character, 'e');
        terminal.select_word_at_projected(&viewport, point.row, point.column);
        assert_eq!(terminal.copy_selection().as_deref(), Some("echo"));
        assert_eq!(
            viewport.application_cell(viewport.cursor()),
            Some(terminal.get_cursor_pos())
        );
    }
}

#[test]
fn chat_preserves_styled_tail_and_oversized_multiline_prompt_without_docking_crop() {
    let mut terminal = TerminalState::new(40, 12);
    chat_prompt(&mut terminal, "");
    terminal.process_input(b"\x1b[12;1H\x1b[41m \x1b[0m\x1b[1;3H");
    let viewport = spaced_view(
        &mut terminal,
        &chat_policy(),
        &mut ProjectionViewState::new(),
    );
    assert_eq!(viewport.chat_composer_rows(), None);
    assert_eq!(viewport.cells()[11][0].background, Color::Red);
    terminal.process_input(b"\x1b[0m\r\ncontinued\r\ncontinued\r\ncontinued\r\ncontinued\r\ncontinued\r\ncontinued\r\ncontinued\r\ncontinued\r\ncontinued\r\ncontinued\r\ncontinued\r\nend");
    let viewport = spaced_view(
        &mut terminal,
        &chat_policy(),
        &mut ProjectionViewState::new(),
    );
    assert_eq!(viewport.chat_composer_rows(), None);
    assert_eq!(
        viewport.application_cell(viewport.cursor()),
        Some(terminal.get_cursor_pos())
    );
}

#[test]
fn chat_large_stream_keeps_the_incremental_history_plan() {
    let mut terminal = TerminalState::new(80, 24);
    chat_prompt(&mut terminal, "stream logs");
    terminal.process_input(b"\r\n\x1b]133;C\x07");
    let policy = chat_policy();
    let mut state = ProjectionViewState::new();
    for _ in 0..200 {
        terminal.process_input(b"streamed output\r\n");
        let _ = spaced_view(&mut terminal, &policy, &mut state);
    }
    PROJECTION_PLAN_BUILD_COUNT.with(|count| count.set(0));
    PROJECTION_PLAN_HISTORY_LAYOUT_VISITS.with(|count| count.set(0));
    for _ in 0..100 {
        terminal.process_input(b"more streamed output\r\n");
        let viewport = spaced_view(&mut terminal, &policy, &mut state);
        assert_eq!(
            viewport.application_cell(viewport.cursor()),
            Some(terminal.get_cursor_pos())
        );
    }
    assert_eq!(PROJECTION_PLAN_BUILD_COUNT.with(std::cell::Cell::get), 0);
    assert!(PROJECTION_PLAN_HISTORY_LAYOUT_VISITS.with(std::cell::Cell::get) <= 200);
}

#[test]
fn chat_main_screen_mouse_and_cursor_takeover_restore_native_geometry() {
    let mut terminal = TerminalState::new(80, 24);
    chat_pair(&mut terminal, "echo before", "before");
    chat_prompt(&mut terminal, "interactive");
    terminal.process_input(b"\r\n\x1b]133;C\x07live\x1b[?1000h");
    let policy = chat_policy();
    let mut state = ProjectionViewState::new();
    let mouse = spaced_view(&mut terminal, &policy, &mut state);
    assert!(mouse.key().is_bypass());
    assert_eq!(
        mouse.application_cell(DisplayPoint::new(0, 0)),
        Some((0, 0))
    );
    terminal.process_input(b"\x1b[?1000l\x1b[1;1H");
    let addressed = spaced_view(&mut terminal, &policy, &mut state);
    assert!(addressed.key().is_bypass());
    assert_eq!(addressed.application_cell(addressed.cursor()), Some((0, 0)));
    terminal.process_input(b"\x1b[10;1Hback inside output");
    let still_native = spaced_view(&mut terminal, &policy, &mut state);
    assert!(
        still_native.key().is_bypass(),
        "takeover remains owned by the same command even after mouse reset or cursor return"
    );
    terminal.process_input(b"\x1b[10;1H\x1b]133;D;0\x07");
    chat_prompt(&mut terminal, "");
    let restored = spaced_view(&mut terminal, &policy, &mut state);
    assert!(restored.chat_composer_rows().is_some());
}

#[test]
fn native_projection_cursor_only_motion_does_not_reuse_a_stale_snapshot() {
    for block_mode in [false, true] {
        let mut terminal = TerminalState::new(80, 24);
        terminal.process_input(b"first\r\nsecond");
        let before = terminal.projected_viewport(HistoryProjection::identity(), block_mode);
        assert_eq!(before.application_cell(before.cursor()), Some((1, 6)));
        terminal.process_input(b"\x1b[1;1H");
        let after = terminal.projected_viewport(HistoryProjection::identity(), block_mode);
        assert_eq!(after.application_cell(after.cursor()), Some((0, 0)));
    }
}

#[test]
fn chat_kitty_placement_uses_exact_native_geometry_until_removed() {
    let mut terminal = TerminalState::new(80, 24);
    chat_prompt(&mut terminal, "show image");
    terminal.process_input(b"\r\n\x1b]133;C\x07\x1b[20;1H");
    terminal.process_input(KITTY_ONE_PIXEL_RGBA_APC);
    terminal.process_input(b"\x1b_Ga=p,i=41,c=1,r=1,C=1\x1b\\");
    assert_eq!(terminal.kitty_graphics.get_placements().len(), 1);
    let policy = chat_policy();
    let mut state = ProjectionViewState::new();
    let image = spaced_view(&mut terminal, &policy, &mut state);
    assert!(image.key().is_bypass());
    assert_eq!(
        image.application_cell(DisplayPoint::new(19, 0)),
        Some((19, 0))
    );
    assert_eq!(terminal.kitty_graphics.get_placements()[0].y, 19);
    terminal.process_input(b"\x1b_Ga=d,d=A\x1b\\\r\n\x1b]133;D;0\x07");
    chat_prompt(&mut terminal, "");
    assert!(terminal.kitty_graphics.get_placements().is_empty());
    let ready = spaced_view(&mut terminal, &policy, &mut state);
    assert!(ready.chat_composer_rows().is_some());
}

#[test]
fn chat_stream_eviction_drops_old_capsules_without_losing_output_or_prompt() {
    let mut terminal = TerminalState::new(80, 24);
    terminal.set_max_scrollback(32);
    chat_pair(&mut terminal, "echo previous", "previous");
    chat_prompt(&mut terminal, "stream logs");
    terminal.process_input(b"\r\n\x1b]133;C\x07");
    let policy = chat_policy();
    let mut state = ProjectionViewState::new();
    for index in 0..500 {
        terminal.process_input(format!("line{index}\r\n").as_bytes());
        let view = spaced_view(&mut terminal, &policy, &mut state);
        assert_eq!(
            view.application_cell(view.cursor()),
            Some(terminal.get_cursor_pos())
        );
        if index > 100 {
            assert!(view.chat_command_spans().is_empty());
        }
    }
    terminal.process_input(b"\x1b]133;D;0\x07");
    chat_prompt(&mut terminal, "next");
    let view = spaced_view(&mut terminal, &policy, &mut state);
    assert!(view.chat_composer_rows().is_some());
    assert!(view.cells().iter().any(|row| row
        .iter()
        .map(|cell| cell.character)
        .collect::<String>()
        .contains("line499")));
    assert_eq!(
        view.application_cell(view.cursor()),
        Some(terminal.get_cursor_pos())
    );
}

#[test]
fn chat_review_batched_takeover_latches_without_a_render() {
    for fragments in [false, true] {
        let mut terminal = TerminalState::new(80, 24);
        chat_pair(&mut terminal, "echo before", "before");
        chat_prompt(&mut terminal, "interactive");
        terminal.process_input(b"\r\n\x1b]133;C\x07live");
        let takeover = b"\x1b[?1000h\x1b[1;1HREPAINTED\x1b[?1000l\x1b[10;1H";
        if fragments {
            for byte in takeover {
                terminal.process_input(&[*byte]);
            }
        } else {
            terminal.process_input(takeover);
        }
        let policy = chat_policy();
        let mut state = ProjectionViewState::new();
        assert!(spaced_view(&mut terminal, &policy, &mut state)
            .key()
            .is_bypass());
        // A/B without a real D cannot silently end a latched native owner.
        chat_prompt(&mut terminal, "unproven prompt");
        assert!(spaced_view(&mut terminal, &policy, &mut state)
            .key()
            .is_bypass());
        terminal.process_input(b"\r\n\x1b]133;D;0\x07");
        chat_prompt(&mut terminal, "safe prompt");
        assert!(spaced_view(&mut terminal, &policy, &mut state)
            .chat_composer_rows()
            .is_some());
    }
}

#[test]
fn chat_review_all_selection_modes_stop_at_both_dock_boundaries() {
    for direction in [false, true] {
        for mode in [0, 1, 2] {
            let mut terminal = TerminalState::new(80, 20);
            for index in 0..40 {
                chat_pair(
                    &mut terminal,
                    &format!("echo line{index}"),
                    &format!("line{index}"),
                );
            }
            chat_prompt(&mut terminal, "pending text");
            let policy = chat_policy();
            let mut state = ProjectionViewState::new();
            let bottom = spaced_view(&mut terminal, &policy, &mut state);
            state.set_offset(70, &bottom);
            let view = spaced_view(&mut terminal, &policy, &mut state);
            let command = &view.chat_command_spans()[0];
            let history = (command.rows.start, command.column + 2);
            let composer = (view.cursor().row, 2);
            let (start, end) = if direction {
                (composer, history)
            } else {
                (history, composer)
            };
            match mode {
                0 => terminal.start_selection_projected(&view, start),
                1 => terminal.select_word_at_projected(&view, start.0, start.1),
                _ => terminal.select_line_at_projected(&view, start.0),
            }
            let before = terminal.copy_selection();
            terminal.update_selection_projected(&view, end);
            assert_eq!(
                terminal.copy_selection(),
                before,
                "direction={direction} mode={mode}"
            );
        }
    }
}

#[test]
fn chat_review_word_and_links_do_not_wrap_from_history_into_the_dock() {
    let mut terminal = TerminalState::new(20, 12);
    for index in 0..20 {
        chat_pair(
            &mut terminal,
            &format!("echo {index}"),
            &format!("https://history.example/{index}/{}", "long/path/".repeat(8)),
        );
    }
    terminal.process_input(b"\x1b]133;A\x07\x1b]133;B\x07/current/path");
    let policy = chat_policy();
    let mut state = ProjectionViewState::new();
    let bottom = spaced_view(&mut terminal, &policy, &mut state);
    let mut checked = 0;
    for offset in 5..50 {
        state.set_offset(offset, &bottom);
        let view = spaced_view(&mut terminal, &policy, &mut state);
        let composer = view.chat_composer_rows().unwrap();
        let last_history = composer.start - 1;
        if view.real_column_bounds(last_history).is_none() {
            continue;
        }
        if view.cells()[last_history][0].character == ' ' {
            continue;
        }
        checked += 1;
        terminal.select_word_at_projected(&view, last_history, 10);
        assert!(!terminal.copy_selection().unwrap_or_default().contains("/current/path"), "a double click cannot join an independently docked prompt into a history URL, offset={offset}");
        terminal.select_word_at_projected(&view, composer.start, 5);
        assert_eq!(terminal.copy_selection().as_deref(), Some("/current/path"));
        assert!(
            !view.row_wrapped()[last_history],
            "link and word detection must stop at the independent dock boundary, offset={offset}"
        );
    }
    assert!(checked > 0);
}

#[derive(Debug, PartialEq, Eq)]
struct SessionParityIdentityMismatch {
    fixture: String,
    chunking: String,
    checkpoint: usize,
    field: String,
    expected: String,
    observed: String,
}

fn replay_shared_session_parity_corpus(
    fixtures: Vec<jterm_core::session_parity::Fixture>,
    chunkings: &[jterm_core::session_parity::Chunking],
) -> Result<(), Box<SessionParityIdentityMismatch>> {
    use jterm_core::session_parity::{chunks, Completion, Expected};
    for fixture in fixtures {
        for &chunking in chunkings {
            let mut terminal = TerminalState::new(80, 24);
            let mut completed = Vec::new();
            let mut identities = std::collections::HashMap::new();
            let mut view_state = ProjectionViewState::new();
            for (step_index, step) in fixture.steps.iter().enumerate() {
                let context = format!("{} {chunking:?} checkpoint {step_index}", fixture.id);
                for bytes in chunks(step.pty.as_bytes(), chunking) {
                    terminal.process_input(bytes);
                }
                completed.extend(terminal.take_completed_command_events().into_iter().map(
                    |event| {
                        Completion {
                            id: event.id.clone(),
                            command: event
                                .command
                                .clone()
                                .expect("fixture supplies exact command"),
                            exit_code: event.exit_code,
                        }
                    },
                ));
                let running_id = terminal
                    .command_records()
                    .back()
                    .filter(|record| !record.complete && record.state == CommandState::Running)
                    .map(|record| record.id.clone());
                let draft_text = step.expected.draft_text.as_ref().map(|draft| {
                    let row: String = terminal.vt.screen.grid[terminal.get_cursor_pos().0]
                        .iter()
                        .filter(|cell| !cell.flags.wide_continuation())
                        .map(|cell| cell.character)
                        .collect();
                    // Ignore only native grid padding; the corpus retains the prompt space.
                    assert_eq!(
                        terminal.get_cursor_pos().1,
                        draft
                            .chars()
                            .map(crate::char_width::cached_char_width)
                            .sum::<usize>(),
                        "{context}: draft cursor"
                    );
                    row.trim_end().to_owned()
                });
                let mut expected = step.expected.clone();
                expected.draft_text = expected.draft_text.map(|text| text.trim_end().to_owned());
                let observed = Expected {
                    draft_text,
                    surface: format!("{:?}", terminal.chat_surface()).to_lowercase(),
                    completed: completed.clone(),
                    running_id,
                };
                // Keep all non-identity checks strict: an unrelated setup/state
                // failure must never satisfy the negative golden test.
                let mut non_identity = observed.clone();
                for (actual, wanted) in non_identity.completed.iter_mut().zip(&expected.completed) {
                    actual.id.clone_from(&wanted.id);
                }
                assert_eq!(non_identity, expected, "{context}: non-identity fields");
                for (index, (actual, wanted)) in observed
                    .completed
                    .iter()
                    .zip(&expected.completed)
                    .enumerate()
                {
                    if actual.id != wanted.id {
                        return Err(Box::new(SessionParityIdentityMismatch {
                            fixture: fixture.id.clone(),
                            chunking: format!("{chunking:?}"),
                            checkpoint: step_index,
                            field: format!("completed[{index}].id"),
                            expected: wanted.id.clone(),
                            observed: actual.id.clone(),
                        }));
                    }
                }
                assert_eq!(observed, expected, "{context}");
                for record in terminal.command_records() {
                    if let Some(previous) = identities.insert(record.id.clone(), record.sequence) {
                        assert_eq!(
                            previous, record.sequence,
                            "{context}: local identity changed"
                        );
                    }
                }
                // Real presentation switches must not edit shell-owned draft cells,
                // completion records, cursor, or local command identity.
                let grid = format!("{:?}", terminal.vt.screen.grid.to_vec());
                let cursor = terminal.get_cursor_pos();
                let records = format!("{:?}", terminal.command_records());
                for mode in [2, 0, 1, 2] {
                    let mut policy = ProjectionPolicy::new();
                    policy.set_block_spacing(mode != 0);
                    policy.set_block_chrome(mode != 0, 0);
                    policy.set_chat_mode(mode == 2);
                    let _view = terminal.projected_viewport_with_state(
                        HistoryProjection::identity(),
                        mode != 0,
                        &policy,
                        &mut view_state,
                    );
                    assert_eq!(
                        format!("{:?}", terminal.vt.screen.grid.to_vec()),
                        grid,
                        "{context}: mode {mode} changed cells"
                    );
                    assert_eq!(terminal.get_cursor_pos(), cursor, "{context}");
                    assert_eq!(
                        format!("{:?}", terminal.command_records()),
                        records,
                        "{context}"
                    );
                    assert!(
                        terminal.take_completed_command_events().is_empty(),
                        "{context}"
                    );
                }
            }
        }
    }
    Ok(())
}

#[test]
fn shared_session_parity_corpus_uses_native_owner_and_projection() {
    use jterm_core::session_parity::{fixtures, CHUNKINGS};
    replay_shared_session_parity_corpus(fixtures(), &CHUNKINGS)
        .expect("production replay must match the unmodified shared corpus");
}

#[test]
fn shared_session_parity_rejects_wrong_completion_identity_golden() {
    use jterm_core::session_parity::{fixtures, CHUNKINGS};
    let original = fixtures()
        .into_iter()
        .find(|fixture| fixture.id == "identity_dedup")
        .expect("shared corpus must contain identity_dedup");
    assert_eq!(original.steps[3].expected.completed.len(), 1);
    assert_eq!(original.steps[3].expected.completed[0].id, "identity_dedup");
    for chunking in CHUNKINGS {
        // A passing control also exercises all later duplicate-D checkpoints.
        replay_shared_session_parity_corpus(vec![original.clone()], &[chunking])
            .expect("unmodified identity fixture must pass");
        let mut mutated = original.clone();
        mutated.steps[3].expected.completed[0].id = "unrelated".to_owned();
        // Only a structured mismatch from the actual production replay counts.
        // Panics, setup failures, and unrelated fields fail this test normally.
        let mismatch = replay_shared_session_parity_corpus(vec![mutated], &[chunking])
            .expect_err("the real replay must consume the mutated completion identity");
        assert_eq!(
            *mismatch,
            SessionParityIdentityMismatch {
                fixture: "identity_dedup".to_owned(),
                chunking: format!("{chunking:?}"),
                checkpoint: 3,
                field: "completed[0].id".to_owned(),
                expected: "unrelated".to_owned(),
                observed: "identity_dedup".to_owned(),
            }
        );
    }
    // This proves same-owner execution identity sensitivity, not cross-session routing.
}

#[test]
fn chat_docked_cursor_visibility_ignores_retained_vte_history_offset() {
    let mut terminal = TerminalState::new(80, 20);
    for index in 0..40 {
        chat_pair(
            &mut terminal,
            &format!("echo line{index}"),
            &format!("line{index}"),
        );
    }
    chat_prompt(&mut terminal, "pending");
    terminal.scroll(5);
    assert!(!terminal.is_cursor_visible());
    let policy = chat_policy();
    let mut state = ProjectionViewState::new();
    let view = spaced_view(&mut terminal, &policy, &mut state);
    assert!(view.chat_composer_rows().is_some());
    assert!(view.raw_anchor_at(view.cursor()).is_some());
    assert!(terminal.is_projected_cursor_visible(&view));
    state.set_offset(70, &view);
    let history = spaced_view(&mut terminal, &policy, &mut state);
    assert!(history.scroll_offset() > 0);
    assert!(terminal.is_projected_cursor_visible(&history));
    terminal.process_input(b"\x1b[?25l");
    let hidden = spaced_view(&mut terminal, &policy, &mut state);
    assert!(!terminal.is_projected_cursor_visible(&hidden));
}

#[test]
fn cursor_visibility_keeps_vte_and_undocked_block_history_hidden() {
    let mut terminal = TerminalState::new(80, 20);
    for index in 0..40 {
        chat_pair(
            &mut terminal,
            &format!("echo line{index}"),
            &format!("line{index}"),
        );
    }
    chat_prompt(&mut terminal, "pending");
    terminal.scroll(5);
    let identity = terminal.projected_viewport(HistoryProjection::identity(), false);
    assert!(!terminal.is_projected_cursor_visible(&identity));
    terminal.scroll_to_bottom();
    let mut policy = ProjectionPolicy::new();
    policy.set_block_chrome(true, 0);
    let mut state = ProjectionViewState::new();
    let live = spaced_view(&mut terminal, &policy, &mut state);
    assert!(terminal.is_projected_cursor_visible(&live));
    state.set_offset(live.max_scroll_offset(), &live);
    let history = spaced_view(&mut terminal, &policy, &mut state);
    assert!(history.is_transformed());
    assert!(history.raw_anchor_at(history.cursor()).is_none());
    assert!(!terminal.is_projected_cursor_visible(&history));
    state.scroll_to_bottom();
    let restored = spaced_view(&mut terminal, &policy, &mut state);
    assert!(terminal.is_projected_cursor_visible(&restored));
}

#[test]
fn finalized_preview_cache_is_replaced_and_evicted_with_its_capture() {
    let mut terminal = TerminalState::new(80, 8);
    emit_completed_block(&mut terminal, 0);
    let index = terminal.command_records().len() - 1;
    for text in ["old line\nlast result", "", "updated"] {
        terminal.store_captured_command_output(
            index,
            ExtractedText {
                text: text.to_owned(),
                truncated: false,
                total_bytes: text.len(),
            },
            None,
        );
        assert_eq!(
            terminal.command_records()[index].output_preview,
            crate::fold_preview::from_plain(text)
        );
    }
    // Rejecting a replacement larger than the capture budget must also
    // retire the former preview, never leave stale successful output visible.
    terminal.store_captured_command_output(
        index,
        ExtractedText {
            text: "x".repeat(MAX_CAPTURED_COMMAND_OUTPUT_BYTES + 1),
            truncated: false,
            total_bytes: MAX_CAPTURED_COMMAND_OUTPUT_BYTES + 1,
        },
        None,
    );
    assert!(terminal.command_records()[index].captured_output.is_none());
    assert!(terminal.command_records()[index].output_preview.is_empty());
}

#[test]
fn chat_presentation_rows_do_not_resize_native_cells_or_duplicate_prompt_origins() {
    let mut terminal = TerminalState::new(80, 12);
    chat_pair(&mut terminal, "echo retained", "retained output");
    chat_prompt(&mut terminal, "pending café");
    let policy = chat_policy();
    let native_version = terminal.grid_version;
    let records = format!("{:?}", terminal.command_records());
    let mut state = ProjectionViewState::new();
    let expanded = terminal.projected_viewport_with_rows(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
        Some(18),
    );
    assert!(expanded.is_transformed());
    assert_eq!(expanded.visible_rows(), 18);
    assert_eq!(terminal.vt.screen.grid.rows(), 12);
    assert_eq!(terminal.grid_version, native_version);
    let cursor_anchor = expanded.raw_anchor_at(expanded.cursor()).unwrap();
    let again = terminal.projected_viewport_with_rows(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
        Some(18),
    );
    assert!(std::sync::Arc::ptr_eq(
        &expanded.cells_arc(),
        &again.cells_arc()
    ));
    let reduced = terminal.projected_viewport_with_rows(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
        Some(12),
    );
    assert_eq!(reduced.visible_rows(), 12);
    assert_eq!(reduced.raw_anchor_at(reduced.cursor()), Some(cursor_anchor));
    assert_eq!(terminal.vt.screen.grid.rows(), 12);
    assert_eq!(terminal.grid_version, native_version);
    assert_eq!(format!("{:?}", terminal.command_records()), records);
    terminal.process_input(b"\x1b[?1049h");
    let alternate = terminal.projected_viewport_with_rows(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
        Some(18),
    );
    assert!(alternate.key().is_bypass());
    assert_eq!(
        alternate.visible_rows(),
        12,
        "TUI rows stay native, without clipping"
    );
}

#[test]
fn chat_presentation_row_changes_preserve_history_anchor_and_follow_intent() {
    let mut terminal = TerminalState::new(80, 12);
    for index in 0..50 {
        chat_pair(
            &mut terminal,
            &format!("echo line{index}"),
            &format!("line{index}"),
        );
    }
    chat_prompt(&mut terminal, "pending");
    let policy = chat_policy();
    let mut state = ProjectionViewState::new();
    let initial = terminal.projected_viewport_with_rows(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
        Some(18),
    );
    state.set_offset(50, &initial);
    let history = terminal.projected_viewport_with_rows(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
        Some(18),
    );
    let first_raw = |viewport: &super::ProjectedViewport| {
        (0..viewport.visible_rows())
            .find_map(|row| viewport.raw_anchor_at(DisplayPoint::new(row, 0)))
    };
    let anchor = first_raw(&history).unwrap();
    for rows in [12, 18, 14, 18] {
        let changed = terminal.projected_viewport_with_rows(
            HistoryProjection::identity(),
            true,
            &policy,
            &mut state,
            Some(rows),
        );
        assert_eq!(first_raw(&changed), Some(anchor));
        assert!(!state.follows_bottom(), "reading intent must not be stolen");
        assert_eq!(terminal.vt.screen.grid.rows(), 12);
    }
    state.scroll_to_bottom();
    let latest = terminal.projected_viewport_with_rows(
        HistoryProjection::identity(),
        true,
        &policy,
        &mut state,
        Some(18),
    );
    assert!(state.follows_bottom());
    assert_eq!(latest.scroll_offset(), 0);
}

#[test]
fn terminal_host_contexts_are_independent_and_survive_ris() {
    let mut alpha = TerminalState::new_with_host_context(
        24,
        4,
        TerminalHostContext::new(Some("alpha.invalid".into()), "Alpha Terminal"),
    );
    let mut beta = TerminalState::new_with_host_context(
        24,
        4,
        TerminalHostContext::new(Some("beta.invalid".into()), "Beta Terminal"),
    );
    for reset in [false, true] {
        if reset {
            // RIS must not fall back to the process identity or hostname.
            alpha.process_input(b"\x1bc");
            beta.process_input(b"\x1bc");
        }
        for (host, alpha_cwd, beta_cwd) in [
            ("ALPHA.INVALID", Some("/work dir"), None),
            ("beta.invalid", None, Some("/work dir")),
            ("remote.invalid", None, None),
            ("LOCALHOST", Some("/work dir"), Some("/work dir")),
            ("", Some("/work dir"), Some("/work dir")),
        ] {
            let input = format!("\x1b]7;file://{host}/work%20dir\x07");
            alpha.process_input(input.as_bytes());
            beta.process_input(input.as_bytes());
            assert_eq!(alpha.current_working_dir.as_deref(), alpha_cwd);
            assert_eq!(beta.current_working_dir.as_deref(), beta_cwd);
        }
        for (terminal, app_name) in [(&mut alpha, "Alpha Terminal"), (&mut beta, "Beta Terminal")] {
            terminal.process_input(
                b"\x1b]9; build \x07\x1b]777;notify;;body\x07\x1b]777;notify; Explicit title ; done \x07",
            );
            assert_eq!(
                terminal.pending_notifications,
                vec![
                    (app_name.to_owned(), "build".to_owned()),
                    (app_name.to_owned(), "body".to_owned()),
                    ("Explicit title".to_owned(), "done".to_owned()),
                ]
            );
        }
    }
}

#[test]
fn explicit_host_context_preserves_notification_sanitization_and_caps() {
    let mut terminal = TerminalState::new_with_host_context(
        24,
        4,
        TerminalHostContext::new(None, "Embedded Terminal"),
    );
    terminal.process_input("\x1b]777;notify;\u{202e}spoof;body\x07".as_bytes());
    terminal.process_input("\x1b]9;\u{200b}body\x07".as_bytes());
    assert!(terminal.pending_notifications.is_empty());
    let long = "x".repeat(jterm_core::parser::MAX_NOTIFICATION_CHARS + 32);
    for _ in 0..10 {
        terminal.process_input(format!("\x1b]777;notify;{long};{long}\x07").as_bytes());
    }
    assert_eq!(terminal.pending_notifications.len(), 8);
    for (title, body) in &terminal.pending_notifications {
        assert_eq!(
            title.chars().count(),
            jterm_core::parser::MAX_NOTIFICATION_CHARS
        );
        assert_eq!(
            body.chars().count(),
            jterm_core::parser::MAX_NOTIFICATION_CHARS
        );
    }
}

/// Mutable time belongs to the test, not to the terminal's immutable clock handle.
fn watchdog_test_terminal() -> (
    TerminalState,
    std::sync::Arc<std::sync::Mutex<std::time::Instant>>,
) {
    let now = std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
    let source = now.clone();
    let terminal = TerminalState::new_with_host_context_and_sync_output_clock(
        12,
        3,
        TerminalHostContext::new(None, "watchdog test"),
        super::SyncOutputClock::new(move || *source.lock().unwrap()),
    );
    (terminal, now)
}

#[test]
fn sync_watchdog_strict_boundary_and_idle_checks() {
    let (mut terminal, now) = watchdog_test_terminal();
    terminal.dirty_region.clear();
    terminal.check_sync_output_timeout();
    assert!(terminal.dirty_region.rows.is_empty());
    assert_eq!(terminal.sync_output_timeout_delay(), None);
    terminal.process_input(b"\x1b[?2026hhello");
    assert_eq!(
        terminal.sync_output_timeout_delay(),
        Some(std::time::Duration::from_secs(1))
    );
    terminal.dirty_region.clear();
    *now.lock().unwrap() += std::time::Duration::from_secs(1);
    terminal.check_sync_output_timeout();
    assert_eq!(
        terminal.sync_output_timeout_delay(),
        Some(std::time::Duration::ZERO)
    );
    assert!(terminal.vt.sync_output.active);
    assert!(terminal.vt.protocol.modes().contains(&2026));
    assert!(terminal.dirty_region.rows.is_empty());
    assert!(terminal.last_synced_primary_screen_snapshot.is_empty());
    *now.lock().unwrap() += std::time::Duration::from_nanos(1);
    terminal.check_sync_output_timeout();
    assert_eq!(terminal.sync_output_timeout_delay(), None);
    assert!(!terminal.vt.sync_output.active);
    assert!(!terminal.vt.protocol.modes().contains(&2026));
    assert!(terminal.vt.sync_output.started.is_none());
    assert_eq!(terminal.dirty_region.rows, vec![(0, 2)]);
    assert!(terminal
        .row_versions
        .iter()
        .all(|v| *v == terminal.grid_version));
    assert_eq!(
        terminal.last_synced_primary_screen_snapshot,
        terminal.visible_screen_snapshot().unwrap()
    );
    assert_eq!(terminal.scrollback_len(), 0);
    terminal.dirty_region.clear();
    terminal.check_sync_output_timeout();
    assert!(terminal.dirty_region.rows.is_empty());
}

#[test]
fn sync_watchdog_repeated_set_restarts_and_explicit_reset_cancels() {
    let (mut terminal, now) = watchdog_test_terminal();
    terminal.process_input(b"\x1b[?2026h");
    *now.lock().unwrap() += std::time::Duration::from_millis(900);
    terminal.process_input(b"\x1b[?2026h");
    let restarted = *now.lock().unwrap();
    assert_eq!(terminal.vt.sync_output.started, Some(restarted));
    *now.lock().unwrap() += std::time::Duration::from_millis(200);
    terminal.check_sync_output_timeout();
    assert!(terminal.vt.sync_output.active);
    terminal.process_input(b"\x1b[?2026l");
    assert!(!terminal.vt.sync_output.active);
    assert!(!terminal.vt.protocol.modes().contains(&2026));
    assert!(terminal.vt.sync_output.started.is_none());
    terminal.dirty_region.clear();
    *now.lock().unwrap() += std::time::Duration::from_secs(2);
    terminal.check_sync_output_timeout();
    assert!(terminal.dirty_region.rows.is_empty());
}

#[test]
fn sync_watchdog_resize_soft_reset_and_ris_lifecycle() {
    let (mut terminal, now) = watchdog_test_terminal();
    terminal.process_input(b"\x1b[?2026h");
    let start = terminal.vt.sync_output.started;
    *now.lock().unwrap() += std::time::Duration::from_secs(1);
    terminal.on_resize(14, 4);
    terminal.process_input(b"\x1b[!p");
    assert!(terminal.vt.sync_output.active);
    assert!(terminal.vt.protocol.modes().contains(&2026));
    assert_eq!(terminal.vt.sync_output.started, start);
    *now.lock().unwrap() += std::time::Duration::from_nanos(1);
    terminal.check_sync_output_timeout();
    assert!(!terminal.vt.sync_output.active);
    terminal.process_input(b"\x1b[?2026h\x1bc");
    assert!(!terminal.vt.sync_output.active);
    assert!(!terminal.vt.protocol.modes().contains(&2026));
    assert!(terminal.vt.sync_output.started.is_none());
    *now.lock().unwrap() += std::time::Duration::from_secs(50);
    terminal.process_input(b"\x1b[?2026h");
    assert_eq!(terminal.vt.sync_output.started, Some(*now.lock().unwrap()));
    *now.lock().unwrap() += std::time::Duration::from_secs(2);
    terminal.check_sync_output_timeout();
    assert!(!terminal.vt.sync_output.active);
}

#[test]
fn sync_watchdog_fragmented_sequences_and_independent_instances() {
    let (mut first, now) = watchdog_test_terminal();
    let (mut second, other_now) = watchdog_test_terminal();
    first.process_input(b"\x1b[?202");
    *now.lock().unwrap() += std::time::Duration::from_secs(5);
    first.check_sync_output_timeout();
    assert!(!first.vt.sync_output.active);
    first.process_input(b"6h");
    assert_eq!(first.vt.sync_output.started, Some(*now.lock().unwrap()));
    second.process_input(b"\x1b[?2026h");
    *now.lock().unwrap() += std::time::Duration::from_secs(2);
    first.check_sync_output_timeout();
    second.check_sync_output_timeout();
    assert!(!first.vt.sync_output.active);
    assert!(second.vt.sync_output.active);
    second.process_input(b"\x1b[?2026");
    assert!(second.vt.sync_output.active);
    second.process_input(b"l");
    assert!(!second.vt.sync_output.active);
    assert_eq!(second.vt.sync_output.started, None);
    assert_ne!(*now.lock().unwrap(), *other_now.lock().unwrap());
}

#[test]
fn sync_watchdog_alt_timeout_matches_explicit_end_snapshot_and_dirty_rows() {
    let (mut timed, now) = watchdog_test_terminal();
    let (mut explicit, _) = watchdog_test_terminal();
    for terminal in [&mut timed, &mut explicit] {
        terminal.process_input(b"\x1b[?1049h\x1b[?2026hfirst\r\nsecond\r\nthird");
        terminal.dirty_region.clear();
    }
    *now.lock().unwrap() += std::time::Duration::from_secs(2);
    timed.check_sync_output_timeout();
    explicit.process_input(b"\x1b[?2026l");
    assert!(!timed.vt.sync_output.active);
    assert_eq!(timed.dirty_region.rows, vec![(0, 2)]);
    assert!(timed.row_versions.iter().all(|v| *v == timed.grid_version));
    assert_eq!(timed.scrollback_len(), 3);
    assert_eq!(timed.scrollback_len(), explicit.scrollback_len());
    let history = |terminal: &TerminalState| {
        terminal
            .scrollback
            .iter()
            .map(|row| {
                row.decompress()
                    .iter()
                    .map(|cell| cell.character)
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(history(&timed), history(&explicit));
    assert_eq!(
        timed.visible_screen_snapshot(),
        explicit.visible_screen_snapshot()
    );
    timed.check_sync_output_timeout();
    assert_eq!(timed.scrollback_len(), 3);
}

#[test]
fn sync_watchdog_clock_cannot_control_clipboard_capability_expiration() {
    let (mut terminal, now) = watchdog_test_terminal();
    terminal.process_input(b"\x1b[?5522h");
    let real_before = std::time::Instant::now();
    *now.lock().unwrap() += std::time::Duration::from_secs(3600);
    let event = terminal.build_paste_event(&["text/plain".to_string()]);
    let token = paste_token_from_event(&event);
    let expiry = terminal
        .osc5522
        .pending_paste_grant
        .as_ref()
        .unwrap()
        .expires_at;
    assert!(expiry >= real_before + super::OSC_5522_PASTE_GRANT_TTL);
    assert!(expiry <= std::time::Instant::now() + super::OSC_5522_PASTE_GRANT_TTL);
    // An expired grant stays expired even when the VT clock is frozen in the past.
    *now.lock().unwrap() = real_before - std::time::Duration::from_secs(3600);
    terminal
        .osc5522
        .pending_paste_grant
        .as_mut()
        .unwrap()
        .expires_at = real_before;
    terminal.process_input(&osc_5522_mime_read("text/plain", &token, "Paste event"));
    assert!(terminal.take_clipboard_read_requests().is_empty());
    assert!(terminal.osc5522.pending_paste_grant.is_none());
    assert!(String::from_utf8(terminal.get_output())
        .unwrap()
        .contains("status=EPERM"));
}

#[test]
fn engine_protocol_parser_transitions_preserve_screen_stacks_and_global_xterm() {
    let mut terminal = TerminalState::new(8, 2);
    terminal.process_input(b"\x1b[=17u\x1b[>31u\x1b[>4;2m\x1b[>4;1f\x1b[?1049h");
    assert_eq!(terminal.keyboard_enhancement_flags(), 0);
    assert_eq!(
        terminal.vt.protocol.inactive_keyboard_enhancement_stack(),
        &[17]
    );
    terminal.process_input(b"\x1b[>8u\x1b[>16u\x1b[?u");
    assert_eq!(terminal.get_output(), b"\x1b[?16u");
    terminal.process_input(b"\x1b[?1049h"); // Repeated entry does not swap again.
    assert_eq!(terminal.keyboard_enhancement_flags(), 16);
    terminal.process_input(b"\x1b[?1049l");
    assert_eq!(terminal.keyboard_enhancement_flags(), 31);
    assert_eq!(terminal.vt.protocol.keyboard_enhancement_stack(), &[17]);
    assert_eq!(
        terminal.vt.protocol.inactive_keyboard_enhancement_stack(),
        &[0, 8]
    );
    terminal.process_input(b"\x1b]133;A\x1b\\");
    assert_eq!(terminal.keyboard_enhancement_flags(), 0);
    assert!(terminal.vt.protocol.keyboard_enhancement_stack().is_empty());
    assert_eq!(
        terminal.vt.protocol.inactive_keyboard_enhancement_flags(),
        16
    );
    assert_eq!(terminal.xterm_modify_other_keys(), 2);
    assert_eq!(terminal.xterm_format_other_keys(), 1);
    terminal.process_input(b"\x1b[?1049h\x1b[<0u\x1b[?u");
    assert_eq!(terminal.get_output(), b"\x1b[?8u");
    terminal.process_input(b"\x1b[<99u");
    assert_eq!(terminal.keyboard_enhancement_flags(), 0);
}

#[test]
fn engine_protocol_parser_stack_bound_reset_and_input_getters() {
    let mut terminal = TerminalState::new(8, 2);
    for flags in 1..=40 {
        terminal.process_input(format!("\x1b[>{flags}u").as_bytes());
    }
    assert_eq!(
        terminal.vt.protocol.keyboard_enhancement_stack(),
        &(8..40).collect::<Vec<_>>()
    );
    terminal.process_input(b"\x1b[=31u\x1b[=32768;2u\x1b[=4;3u\x1b[=0;9u\x1b[?u");
    assert_eq!(terminal.get_output(), b"\x1b[?32795u");
    assert!(terminal.is_report_all_keys_enabled());
    terminal.process_input(b"\x1b[?1;66;2004;5522;1003h\x1b[>4;2m\x1b[>4;1f");
    assert!(terminal.is_application_cursor_keys());
    assert!(terminal.is_application_keypad());
    assert!(terminal.is_bracketed_paste_enabled());
    assert!(terminal.is_paste_events_enabled());
    assert!(terminal.is_mouse_enabled());
    assert!(terminal.should_report_mouse_motion(false));
    terminal.process_input(b"\x1b[!p");
    assert!(!terminal.is_application_cursor_keys());
    assert!(!terminal.is_application_keypad());
    assert_eq!(terminal.keyboard_enhancement_flags(), 32795);
    assert_eq!(terminal.xterm_modify_other_keys(), 2);
    assert_eq!(terminal.xterm_format_other_keys(), 1);
    terminal.process_input(b"\x1bc");
    assert_eq!(terminal.keyboard_enhancement_flags(), 0);
    assert_eq!(
        terminal.vt.protocol.inactive_keyboard_enhancement_flags(),
        0
    );
    assert!(terminal.vt.protocol.keyboard_enhancement_stack().is_empty());
    assert!(terminal
        .vt
        .protocol
        .inactive_keyboard_enhancement_stack()
        .is_empty());
    assert_eq!(terminal.xterm_modify_other_keys(), 0);
    assert_eq!(terminal.xterm_format_other_keys(), 0);
    assert!(!terminal.is_mouse_enabled());
    assert!(!terminal.is_bracketed_paste_enabled());
}

#[test]
fn engine_row_effects_invalidate_collateral_without_claiming_it_as_output() {
    for replacement in ["X", "文"] {
        let mut terminal = TerminalState::new(12, 3);
        terminal.process_input(
            "\x1b]133;A\x07\x1b]133;C;id=old-wide\x07界\x1b]133;D;0;id=old-wide\x07".as_bytes(),
        );
        let old = terminal.command_record("old-wide").unwrap().sequence;
        let row_id = terminal.vt.screen.grid.row_id(0);
        terminal.process_input(b"\x1b[1;2H\x1b]133;A\x07\x1b]133;C;id=new-output\x07");
        let revision = terminal.finished_output_revision();
        terminal.process_input(replacement.as_bytes());
        // Effects are consumed before the next OSC completion arrives.
        assert_eq!(terminal.finished_output_range(old), None);
        assert!(terminal.finished_output_revision() > revision);
        assert_eq!(terminal.vt.screen.grid[0][0].character, ' ');
        assert_eq!(terminal.vt.screen.grid.row_id(0), row_id);
        terminal.process_input(b"\x1b]133;D;0;id=new-output\x07");
        let current = terminal.command_record("new-output").unwrap().sequence;
        let range = terminal.finished_output_range(current).unwrap();
        assert_eq!(
            range.start.col, 1,
            "the erased left half is not printed output"
        );
        assert_eq!(range.end.col, if replacement == "X" { 2 } else { 3 });
        assert_eq!(wide_pairing_violation(&terminal), None);
    }
}

#[test]
fn engine_irm_continuation_effects_keep_preexisting_shift_and_repair_semantics() {
    for inserted in ["x", "文"] {
        let mut terminal = TerminalState::new(8, 3);
        terminal.process_input(
            "\x1b]133;A\x07\x1b]133;C;id=old-irm\x07a界b\x1b]133;D;0;id=old-irm\x07".as_bytes(),
        );
        let old = terminal.command_record("old-irm").unwrap().sequence;
        terminal.process_input(b"\x1b[1;3H\x1b]133;A\x07\x1b]133;C;id=insert-output\x07\x1b[4h");
        terminal.process_input(inserted.as_bytes());
        assert_eq!(wide_pairing_violation(&terminal), None);
        assert_eq!(terminal.finished_output_range(old), None);
        terminal.process_input(b"\x1b[4l\x1b]133;D;0;id=insert-output\x07");
        let current = terminal.command_record("insert-output").unwrap().sequence;
        let range = terminal.finished_output_range(current).unwrap();
        assert_eq!(range.start.col, 2);
        assert_eq!(range.end.col, if inserted == "x" { 3 } else { 4 });
        assert_eq!(terminal.vt.screen.grid[0][1].character, ' ');
    }
}

#[test]
fn engine_row_edits_dirty_host_versions_before_later_commands() {
    for edit in [b"\x1b[@".as_slice(), b"\x1b[P", b"\x1b[X"] {
        let mut terminal = TerminalState::new(8, 3);
        terminal.process_input(b"ABCDEFGH\x1b[1;3H");
        let prior = terminal.grid_version;
        terminal.process_batch(edit);
        let mut dirty = Vec::new();
        terminal.get_dirty_rows(prior, &mut dirty);
        assert_eq!(dirty, vec![0]);
        assert!(!terminal.vt.screen.pending_wrap);
    }
}

#[test]
fn bounded_parser_oversized_osc8_clears_active_link_without_reflecting_payload() {
    let mut terminal = TerminalState::new(16, 2);
    terminal.process_input(b"\x1b]8;;https://safe.test\x1b\\A");
    assert!(!terminal.vt.screen.grid[0][0].hyperlink_id.is_none());
    let mut attack = b"\x1b]8;;https://oversized.test/".to_vec();
    attack.resize(MAX_PENDING_ESCAPE + 3, b'x');
    terminal.process_input(&attack);
    assert_eq!(terminal.vt.parser.rejected_count(), 1);
    assert!(terminal.vt.screen.current_hyperlink.is_none());
    terminal.process_input(b"\x1b\\B");
    assert_eq!(terminal.vt.screen.grid[0][1].character, 'B');
    assert!(terminal.vt.screen.grid[0][1].hyperlink_id.is_none());
    assert!(!terminal.vt.screen.grid[0][0].hyperlink_id.is_none());
    assert!(terminal.output_buffer.is_empty());
}

#[test]
fn bounded_parser_all_strings_reject_complete_and_split_oversize_without_effects() {
    for intro in *b"]P_X^" {
        let mut bytes = vec![27, intro];
        bytes.resize(MAX_PENDING_ESCAPE + 3, b'x');
        bytes.extend(b"\x1b[2J\x1bc\x1b[6n\x1b]52;c;SECRET\x1b\\Z");
        for cut in [
            0,
            2,
            MAX_PENDING_ESCAPE - 1,
            MAX_PENDING_ESCAPE + 2,
            bytes.len() - 2,
            bytes.len(),
        ] {
            let mut t = TerminalState::new(16, 2);
            t.process_input(b"A\x1b[31m");
            t.process_input(&bytes[..cut]);
            t.process_input(&bytes[cut..]);
            assert_eq!(t.vt.parser.rejected_count(), 1, "intro={intro} cut={cut}");
            assert_eq!(t.vt.parser.retained_bytes(), 0);
            assert_eq!(t.vt.screen.grid[0][0].character, 'A');
            assert_eq!(t.vt.screen.grid[0][1].character, 'Z');
            assert_eq!(t.vt.screen.grid[0][1].foreground, Color::Red);
            assert!(t.titles.window_title.is_empty());
            assert!(t.output_buffer.is_empty());
            assert!(t.osc52.pending_set.is_none());
            assert!(!t.vt.screen.use_alt_buffer);
        }
    }
}

#[test]
fn bounded_parser_normal_stream_matches_legacy_dispatch_at_every_split() {
    // Independent old scanner mode feeds the same production host dispatch;
    // normal behavior must stay unchanged, not merely match a new golden.
    let bytes = b"hello\x1b[31mX\x1b[0m\x1b]0;title\x07\x1b]8;;https://safe.test\x1b\\L\x1b]8;;\x1b\\\r\n\xe4\xb8\xad\x1b[?1049hALT\x1b[?1049l\x1b[6n";
    for cut in 0..=bytes.len() {
        let mut strict = TerminalState::new(24, 6);
        let mut legacy = TerminalState::new(24, 6);
        legacy.vt.parser = jterm_engine::parser::Parser::new(jterm_engine::parser::ParserLimits {
            pending_bytes: MAX_PENDING_ESCAPE,
            kitty_recovery_bytes: jterm_core::kitty_graphics::MAX_CONTROL_BYTES + 1,
        });
        for part in [&bytes[..cut], &bytes[cut..]] {
            strict.process_input(part);
            legacy.process_input(part);
        }
        for row in 0..6 {
            assert_eq!(strict.vt.screen.grid[row], legacy.vt.screen.grid[row]);
        }
        assert_eq!(strict.vt.screen.cursor_row, legacy.vt.screen.cursor_row);
        assert_eq!(strict.vt.screen.cursor_col, legacy.vt.screen.cursor_col);
        assert_eq!(strict.titles.window_title, legacy.titles.window_title);
        assert_eq!(strict.output_buffer, legacy.output_buffer);
        assert_eq!(strict.vt.parser.rejected_count(), 0);
    }
}

#[test]
fn bounded_apc_abandonment_never_completes_an_old_kitty_transfer() {
    let mut overflow = b"\x1b_Gm=1;".to_vec();
    overflow.resize(MAX_PENDING_ESCAPE + 3, b'A');
    overflow.extend_from_slice(b"\x1b\\");
    let aborted = [
        b"\x1b_Gm=1;SECRET\x18".to_vec(),
        b"\x1b_Gm=1;SECRET\x1a".to_vec(),
        b"\x1b_Gm=1;SECRET\x1b[0m".to_vec(),
        overflow,
    ];
    for (case, packet) in aborted.iter().enumerate() {
        for cut in [0, 2, packet.len() / 2, packet.len() - 1, packet.len()] {
            let mut terminal = TerminalState::new(20, 4);
            terminal.process_input(b"\x1b_Ga=T,f=32,i=900,s=1,v=1,q=2;AQIDBA==\x1b\\");
            assert!(terminal.kitty_graphics.get_image(900).is_some());
            let placements = terminal.kitty_graphics.get_placements().len();
            assert!(placements > 0);
            terminal.process_input(b"\x1b_Gf=32,i=901,s=1,v=1,m=1,q=2;AQIDBA==\x1b\\");
            assert!(terminal.kitty_graphics.get_image(901).is_none());
            let _ = terminal.get_output();
            terminal.process_input(&packet[..cut]);
            terminal.process_input(&packet[cut..]);
            assert!(terminal.get_output().is_empty(), "abort reflected input");
            terminal.process_input(b"\x1b_Gm=0,q=2;\x1b\\");
            assert!(
                terminal.kitty_graphics.get_image(901).is_none(),
                "abandoned transfer revived: case={case} cut={cut}"
            );
            assert!(terminal.kitty_graphics.get_image(900).is_some());
            assert_eq!(terminal.kitty_graphics.get_placements().len(), placements);
            terminal.process_input(
                b"\x1b_Gf=32,i=902,s=1,v=1,m=1,q=2;AQIDBA==\x1b\\\x1b_Gm=0,q=2;\x1b\\",
            );
            assert!(
                terminal.kitty_graphics.get_image(902).is_some(),
                "fresh transfer failed"
            );
        }
    }
}

#[test]
fn bounded_non_apc_boundaries_preserve_pending_kitty_transfer() {
    let mut terminal = TerminalState::new(20, 4);
    terminal.process_input(b"\x1b_Gf=32,i=903,s=1,v=1,m=1,q=2;AQIDBA==\x1b\\");
    terminal.process_input(b"\x1bPignored\x18\x1b]0;safe\x07");
    terminal.process_input(b"\x1b_Gm=0,q=2;\x1b\\");
    assert!(terminal.kitty_graphics.get_image(903).is_some());
}

// Independent literal Cb oracle at Ember's production protocol facade.
#[test]
fn mouse_modifier_release_bytes_and_live_encoding_switches() {
    for (bits, legacy_cb) in [
        (0, 35),
        (4, 39),
        (8, 43),
        (12, 47),
        (16, 51),
        (20, 55),
        (24, 59),
        (28, 63),
    ] {
        for button in 0..3 {
            let mut terminal = TerminalState::new(80, 24);
            terminal.process_input(b"\x1b[?1002h");
            assert_eq!(
                terminal.get_mouse_report(button | bits, 1, 2),
                Some(vec![27, 91, 77, 32 + button + bits, 34, 35])
            );
            assert_eq!(
                terminal.get_mouse_report(button | bits | 32, 1, 2),
                Some(vec![27, 91, 77, 64 + button + bits, 34, 35])
            );
            assert_eq!(
                terminal.get_mouse_release_report(button | bits, 1, 2),
                Some(vec![27, 91, 77, legacy_cb, 34, 35])
            );
            terminal.process_input(b"\x1b[?1005h");
            assert_eq!(
                terminal.get_mouse_release_report(button | bits, 1, 2),
                Some(vec![27, 91, 77, legacy_cb, 34, 35])
            );
            terminal.process_input(b"\x1b[?1015h");
            assert_eq!(
                terminal.get_mouse_release_report(button | bits, 1, 2),
                Some(format!("\x1b[{};2;3M", legacy_cb).into_bytes())
            );
            terminal.process_input(b"\x1b[?1006h");
            assert_eq!(
                terminal.get_mouse_release_report(button | bits, 1, 2),
                Some(format!("\x1b[<{};2;3m", button + bits).into_bytes())
            );
            terminal.process_input(b"\x1b[?1006l\x1b[?1015l\x1b[?1005l");
            assert_eq!(
                terminal.get_mouse_release_report(button | bits, 1, 2),
                Some(vec![27, 91, 77, legacy_cb, 34, 35])
            );
            terminal.process_input(b"\x1b[?1002l");
            assert_eq!(terminal.get_mouse_release_report(button | bits, 1, 2), None);
        }
    }
}

// Candidate: production host state regressions, not native GUI acceptance.
#[test]
fn unicode_023_halfwidth_marks_occupy_independent_cells() {
    for input in ["\u{ff9e}\u{ff9f}", "ﾊﾟｸﾞ"] {
        let bytes = input.as_bytes();
        for split in 0..=bytes.len() {
            let mut terminal = TerminalState::new(8, 3);
            terminal.process_input(&bytes[..split]);
            terminal.process_input(&bytes[split..]);
            assert_eq!(
                (terminal.vt.screen.cursor_row, terminal.vt.screen.cursor_col),
                (0, input.chars().count())
            );
            for (col, ch) in input.chars().enumerate() {
                let cell = &terminal.vt.screen.grid[0][col];
                assert_eq!(cell.character, ch, "split {split} col {col}");
                assert!(!cell.flags.wide() && !cell.flags.wide_continuation());
            }
        }
    }
}

#[test]
fn unicode_023_halfwidth_marks_wrap_and_backspace_by_cell() {
    let input = "ab\u{ff9e}\u{ff9f}Z";
    for split in 0..=input.len() {
        let mut terminal = TerminalState::new(4, 3);
        terminal.process_input(&input.as_bytes()[..split]);
        terminal.process_input(&input.as_bytes()[split..]);
        assert_eq!(terminal.vt.screen.grid[0][2].character, '\u{ff9e}');
        assert_eq!(terminal.vt.screen.grid[0][3].character, '\u{ff9f}');
        assert_eq!(terminal.vt.screen.grid[1][0].character, 'Z');
        assert_eq!(
            (terminal.vt.screen.cursor_row, terminal.vt.screen.cursor_col),
            (1, 1)
        );
        terminal.process_input(b"\x08Q");
        assert_eq!(terminal.vt.screen.grid[1][0].character, 'Q');
        assert_eq!(
            (terminal.vt.screen.cursor_row, terminal.vt.screen.cursor_col),
            (1, 1)
        );
    }
}

#[test]
fn alternate_scroll_generation_tracks_eligible_aba_and_lifecycle_without_output_resets() {
    let mut terminal = TerminalState::new(12, 4);
    terminal.process_input(b"\x1b[?1049h");
    let before = terminal.alternate_scroll_generation();
    terminal.process_input(b"paint\x1b[?1$p\x1b[?1007h");
    assert_eq!(terminal.alternate_scroll_generation(), before);
    for sequence in [
        b"\x1b[?1h\x1b[?1l".as_slice(),
        b"\x1b[=8u\x1b[=0u",
        b"\x1b[?1007l\x1b[?1007h",
        b"\x1b[?1049l\x1b[?1049h",
    ] {
        let before = terminal.alternate_scroll_generation();
        terminal.process_input(sequence);
        assert_ne!(
            terminal.alternate_scroll_generation(),
            before,
            "{sequence:?}"
        );
    }
    terminal.process_input(b"\x1b[?1000h");
    let before = terminal.alternate_scroll_generation();
    terminal.process_input(b"\x1b[?1000;1007l");
    assert_ne!(
        terminal.alternate_scroll_generation(),
        before,
        "same-CSI inactive→eligible→inactive retires"
    );
    let before = terminal.alternate_scroll_generation();
    terminal.hard_reset();
    assert_ne!(terminal.alternate_scroll_generation(), before);
    let before = terminal.alternate_scroll_generation();
    terminal.on_resize(12, 4);
    assert_eq!(terminal.alternate_scroll_generation(), before);
    terminal.on_resize(13, 4);
    assert_ne!(terminal.alternate_scroll_generation(), before);
}

#[test]
fn dec_1047_entry_preserves_the_retained_alternate_grid() {
    let mut terminal = TerminalState::new(8, 3);
    for byte in b"\x1b[?47h\x1b[HA\x1b[?47l\x1b[?1047h" {
        terminal.process_input(std::slice::from_ref(byte));
    }
    assert_eq!(terminal.vt.screen.grid[0][0].character, 'A');
    terminal.process_input(b"\x1b[?47$p\x1b[?1047$p\x1b[?1049$p");
    assert_eq!(
        terminal.output_buffer.as_slice(),
        b"\x1b[?47;1$y\x1b[?1047;1$y\x1b[?1049;1$y"
    );
}

#[test]
fn dec_1047_reset_clears_the_alternate_grid_before_restoring_primary() {
    let mut terminal = TerminalState::new(8, 3);
    terminal.process_input(b"P\x1b[?47h\x1b[HB\x1b[?1047l");
    assert_eq!(terminal.vt.screen.grid[0][0].character, 'P');
    terminal.process_input(b"\x1b[?47h");
    assert_eq!(terminal.vt.screen.grid[0][0].character, ' ');
}

#[test]
fn repeated_dec_1049_clears_stale_selection_without_archiving_or_losing_primary_cursor() {
    let mut terminal = TerminalState::new(8, 3);
    terminal.process_input(b"main\x1b[2;3H\x1b[?1049h\x1b[Habc");
    terminal.start_selection((0, 0));
    terminal.update_selection((0, 2));
    assert!(terminal.has_text_selection());
    let history = terminal.scrollback_len();
    terminal.process_input(b"\x1b[?1049h");
    assert!(terminal.is_alt_buffer_active());
    assert!(!terminal.has_text_selection());
    assert_eq!(terminal.vt.screen.grid[0][0].character, ' ');
    assert_eq!(terminal.scrollback_len(), history);
    terminal.process_input(b"\x1b[3;6H\x1b[?1048h\x1b[?1049l\x1b[6n");
    assert_eq!(terminal.output_buffer.as_slice(), b"\x1b[2;3R");
}

#[test]
fn kitty_published_frame_budget_survives_ris_until_last_owner_release() {
    let mut terminal = TerminalState::new(80, 24);
    for id in 1..=100 {
        terminal
            .kitty_graphics
            .parse_graphics_payload(&format!("Ga=t,f=32,s=1,v=1,i={id};AQIDBA=="))
            .unwrap();
    }
    let frame = terminal.kitty_graphics.snapshot();
    terminal.process_input(b"\x1bc");
    assert_eq!(terminal.kitty_graphics.image_count(), 0);
    assert!(terminal
        .kitty_graphics
        .parse_graphics_payload("Ga=t,f=32,s=1,v=1,i=101;BQYHCA==")
        .unwrap_err()
        .contains("ENOSPC"));
    assert_eq!(frame.get_image(1).unwrap().data.as_slice(), [1, 2, 3, 4]);
    drop(frame);
    terminal
        .kitty_graphics
        .parse_graphics_payload("Ga=t,f=32,s=1,v=1,i=101;BQYHCA==")
        .unwrap();
}

#[test]
fn double_click_word_drag_shrinks_and_reverses_from_original_word() {
    let mut terminal = TerminalState::new(48, 4);
    terminal.process_input(b"zero one two three");
    let view = terminal.projected_viewport(HistoryProjection::identity(), true);
    terminal.select_word_at_projected(&view, 0, 6);
    assert_eq!(terminal.copy_selection().as_deref(), Some("one"));
    terminal.extend_word_selection_projected(&view, 0, 15);
    assert_eq!(terminal.copy_selection().as_deref(), Some("one two three"));
    terminal.extend_word_selection_projected(&view, 0, 10);
    assert_eq!(terminal.copy_selection().as_deref(), Some("one two"));
    terminal.extend_word_selection_projected(&view, 0, 1);
    assert_eq!(terminal.copy_selection().as_deref(), Some("zero one"));
    terminal.extend_word_selection_projected(&view, 0, 6);
    assert_eq!(terminal.copy_selection().as_deref(), Some("one"));
}

#[test]
fn double_click_wide_cjk_punctuation_and_wrapped_url() {
    let mut terminal = TerminalState::new(48, 4);
    terminal.process_input("😀abc 中文测试 !!!???".as_bytes());
    let view = terminal.projected_viewport(HistoryProjection::identity(), true);
    for (column, expected) in [(3, "abc"), (7, "中文测试"), (16, "!!!"), (19, "???")] {
        terminal.select_word_at_projected(&view, 0, column);
        assert_eq!(
            terminal.copy_selection().as_deref(),
            Some(expected),
            "column={column}"
        );
    }
    let mut terminal = TerminalState::new(12, 7);
    terminal.process_input(b"see https://example.com/path?a=1&b=2 now");
    let view = terminal.projected_viewport(HistoryProjection::identity(), true);
    terminal.select_word_at_projected(&view, 2, 3);
    assert_eq!(
        terminal.copy_selection().as_deref(),
        Some("https://example.com/path?a=1&b=2")
    );
}

#[test]
fn double_click_projected_word_omits_only_the_synthetic_wide_gap() {
    for written in [false, true] {
        for projected in [false, true] {
            let mut terminal = TerminalState::new(20, 5);
            let seam = if written { " " } else { "" };
            terminal.process_input(format!("{}src/{seam}目录/文件.rs", " ".repeat(15)).as_bytes());
            let mut policy = ProjectionPolicy::new();
            policy.set_retain_identity_canvas(projected);
            let view = terminal.projected_viewport_with_state(
                HistoryProjection::identity(),
                true,
                &policy,
                &mut ProjectionViewState::new(),
            );
            assert_eq!(view.is_transformed(), projected);
            assert!(view.row_wrapped()[0]);
            // The same blank-looking last column is either a word separator
            // printed by the program or a cell skipped to fit the next glyph.
            for (point, separate) in [((0, 17), "src/"), ((1, 1), "目录/文件.rs")] {
                terminal.select_word_at_projected(&view, point.0, point.1);
                assert_eq!(
                    terminal.copy_selection().as_deref(),
                    Some(if written {
                        separate
                    } else {
                        "src/目录/文件.rs"
                    }),
                    "written={written}, point={point:?}"
                );
            }
            terminal.select_word_at_projected(&view, 0, 17);
            terminal.extend_word_selection_projected(&view, 1, 1);
            assert_eq!(
                terminal.copy_selection(),
                Some(format!("src/{seam}目录/文件.rs"))
            );
        }
    }
}

#[test]
fn double_click_word_drag_rejects_changed_grid() {
    let mut terminal = TerminalState::new(48, 4);
    terminal.process_input(b"one two three");
    let view = terminal.projected_viewport(HistoryProjection::identity(), true);
    terminal.select_word_at_projected(&view, 0, 1);
    terminal.process_batch(b" changed");
    terminal.extend_word_selection_projected(&view, 0, 10);
    assert!(terminal.copy_selection().is_none());
}
