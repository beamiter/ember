use super::*;
fn terminal() -> TerminalState {
    TerminalState::new_with_host_context(
        32,
        4,
        TerminalHostContext::new(None, "private model gate"),
    )
}
fn copy(t: &mut TerminalState, row: usize, last: usize) -> String {
    t.selection = Some(Selection {
        anchor: (row, 0),
        active: (row, last),
        mode: SelectionMode::Normal,
    });
    t.copy_selection().unwrap()
}
#[test]
fn explicit_rich_product_parser_host_archive_and_copy_all_six() {
    for text in [
        "e\u{301}",
        "👩\u{200d}💻",
        "👍🏽",
        "🇨🇳",
        "👩🏽\u{200d}💻",
        "✈\u{fe0f}",
    ] {
        for partition in 0..3 {
            let mut t = terminal();
            assert!(t.enable_native_grapheme_model());
            let bytes = format!("{text}X\r\n\r\n\r\n\r\n").into_bytes();
            let parts: Vec<&[u8]> = match partition {
                0 => vec![&bytes],
                1 => std::str::from_utf8(&bytes)
                    .unwrap()
                    .char_indices()
                    .map(|(i, c)| &bytes[i..i + c.len_utf8()])
                    .collect(),
                _ => bytes.chunks(1).collect(),
            };
            for part in parts {
                t.process_input(part);
            }
            let cells = t.scrollback[0].decompress();
            let marker = cells.iter().position(|c| c.character == 'X').unwrap();
            let width = if text.starts_with('e') { 1 } else { 2 };
            assert_eq!(marker, width);
            assert_eq!(copy(&mut t, 0, width - 1), text);
            assert_eq!(t.native_grapheme_report(), Some((0, 0)));
        }
    }
}

#[test]
fn rich_screen_clear_copies_original_text_rendition_and_physical_cells() {
    let mut t = terminal();
    assert!(t.enable_native_grapheme_model());
    let text = "e\u{301}👍🏽";
    // Both the input and ED 2 are dispatched while the parser owns the
    // native grapheme state. The retained text must survive later writes.
    t.process_input(format!("\x1b[1m{text}\x1b[0m\x1b[2J\rnew").as_bytes());
    assert_eq!(t.scrollback_len(), 1);
    assert_eq!(copy(&mut t, 0, 2), text);
    assert_eq!(t.native_cluster_at(0, 0), Some("e\u{301}"));
    assert_eq!(t.native_cluster_at(0, 1), Some("👍🏽"));
    let cells = t.scrollback[0].decompress();
    assert!(cells[0].flags.bold() && cells[1].flags.bold());
    assert!(cells[2].flags.wide_continuation());
    t.scroll(1);
    let view = t.projected_viewport(HistoryProjection::identity(), false);
    assert_eq!(t.native_grapheme_paint_text(&view, 0, 1), Ok(Some("👍🏽")));
}

#[test]
fn rich_sync_alt_snapshot_deduplicates_original_text_and_keeps_separate_identity() {
    let mut t = terminal();
    assert!(t.enable_native_grapheme_model());
    t.set_max_scrollback(2);
    t.process_input(b"\x1b[?1049h");
    let frame = |t: &mut TerminalState, text: &str| {
        t.process_input(format!("\x1b[?2026h\r{text}\x1b[?2026l").as_bytes());
    };
    frame(&mut t, "e\u{301}");
    assert_eq!(t.scrollback_len(), 1);
    let original = t.scrollback[0].raw_row_id();
    assert_ne!(original, t.vt.screen.grid.row_id(0));
    frame(&mut t, "e\u{301}");
    assert_eq!(t.scrollback_len(), 1);
    frame(&mut t, "e\u{300}");
    assert_eq!(t.scrollback_len(), 2);
    assert_eq!(copy(&mut t, 0, 0), "e\u{301}");
    assert_eq!(copy(&mut t, 1, 0), "e\u{300}");
    frame(&mut t, "e\u{302}");
    assert_eq!(t.scrollback_len(), 2);
    assert_eq!(copy(&mut t, 0, 0), "e\u{300}");
    assert_eq!(copy(&mut t, 1, 0), "e\u{302}");
}

#[test]
fn rich_sync_primary_distinguishes_combining_marks_even_on_a_space() {
    let mut t = terminal();
    assert!(t.enable_native_grapheme_model());
    t.process_input("\x1b[?2026h \u{301}\x1b[?2026l".as_bytes());
    t.process_input("\x1b[?2026h\r\x1b[2J \u{301}\x1b[?2026l".as_bytes());
    assert_eq!(t.scrollback_len(), 0);
    t.process_input("\r \u{300}\x1b[?2026h\r\x1b[2J\x1b[?2026l".as_bytes());
    assert_eq!(t.scrollback_len(), 1);
    assert_eq!(copy(&mut t, 0, 0), " \u{300}");
}

#[test]
fn rich_command_capture_preserves_source_bytes_and_style_across_history() {
    let mut t = terminal();
    assert!(t.enable_native_grapheme_model());
    let rich = "e\u{301}👩🏽\u{200d}💻🇨🇳✈\u{fe0f}";
    let expected = format!("{rich}\n2\n3\n4\n👍🏽");
    t.process_input(b"\x1b]133;A\x07\x1b]133;C;id=rich\x07\x1b[1m");
    for byte in rich.as_bytes() {
        t.process_input(std::slice::from_ref(byte));
    }
    assert_eq!(t.command_output_text("rich", 1024).unwrap().text, rich);
    // Complete the command in the same parser feed as the final cluster.
    t.process_input("\x1b[0m\r\n2\r\n3\r\n4\r\n👍🏽\x1b]133;D;0;id=rich\x07".as_bytes());
    assert!(t.scrollback_len() > 0);
    let record = t.command_record("rich").unwrap();
    let captured = record.captured_output.as_ref().unwrap();
    assert_eq!(captured.text, expected);
    assert_eq!(captured.total_bytes, expected.len());
    assert!(!captured.truncated);
    let styles = record.captured_annotations.as_ref().unwrap();
    assert_eq!(styles.spans[0].bytes, 0..rich.len());
    assert!(styles.spans[0].style.flags.bold());
    assert!(styles.valid_for(&expected));
    let first = record.output_start.unwrap().line_id;
    let last = record.output_end.unwrap().line_id;
    assert_eq!(
        t.extract_text_by_line_ids(first, last, 1024).unwrap().text,
        expected
    );
    for limit in 0..expected.len() {
        let capped = t.command_output_text("rich", limit).unwrap();
        assert_eq!(capped.total_bytes, expected.len());
        assert!(capped.truncated && capped.text.len() <= limit);
    }
}

#[test]
fn rich_command_output_match_uses_scalar_offsets_across_soft_wraps() {
    let mut t =
        TerminalState::new_with_host_context(4, 2, TerminalHostContext::new(None, "rich match"));
    assert!(t.enable_native_grapheme_model());
    t.process_input(
        ">\x1b]133;A\x07\x1b]133;C;id=rich\x07e\u{301}👩\u{200d}💻Z\r\nx \u{301}  \x1b]133;D;0;id=rich\x07"
            .as_bytes(),
    );
    let expected = "e\u{301}👩\u{200d}💻Z\nx \u{301}";
    assert_eq!(t.command_output_text("rich", 1024).unwrap().text, expected);
    let anchor = |start, end| t.command_output_match_anchor("rich", 1, start, end);
    let first = t.command_output_line_anchor("rich", 1).unwrap();
    assert_eq!(first.column, 1);
    assert_eq!(anchor(1, 2), Some(first));
    assert_eq!(anchor(4, 6), Some(BufferAnchor { column: 2, ..first }));
    assert_eq!(anchor(5, 6).unwrap().line_id, first.line_id + 1);
    assert!(anchor(5, 7).is_none());
    let second = t.command_output_line_anchor("rich", 2).unwrap();
    assert_eq!(
        t.command_output_match_anchor("rich", 2, 2, 3),
        Some(BufferAnchor {
            column: 1,
            ..second
        })
    );
}

#[test]
fn rich_command_limits_never_split_a_cluster_in_live_or_captured_text() {
    for (text, limit, expected) in [
        ("👍🏽", 4, ""),
        ("👍🏽", 8, "👍🏽"),
        ("👍🏽xyz", 8, "xyz"),
        ("a👍🏽xyz", 10, "axyz"),
        ("abce\u{301}", 5, "abe\u{301}"),
        ("abcde\u{301}", 4, "ab"),
        ("ae\u{301}xxxxz", 5, "axxxz"),
        ("x👩\u{200d}💻z", 10, "xz"),
        ("🇨🇳abcdefghij", 10, "abcdefghij"),
    ] {
        let mut t = terminal();
        assert!(t.enable_native_grapheme_model());
        t.process_input(b"\x1b]133;A\x07\x1b]133;C;id=rich\x07");
        t.process_input(text.as_bytes());
        let live = t.command_output_text("rich", limit).unwrap();
        assert_eq!(live.text, expected, "{text:?} at {limit}");
        assert_eq!(live.total_bytes, text.len());
        assert_eq!(live.truncated, text.len() > limit);
        t.process_input(b"\x1b]133;D;0;id=rich\x07");
        assert_eq!(t.command_output_text("rich", limit).unwrap(), live);
    }
}

#[test]
fn explicit_rich_lifetimes_handle_noop_resize_real_resize_and_ris() {
    let mut t = terminal();
    assert!(t.enable_native_grapheme_model());
    t.process_input(b"e");
    t.on_resize(32, 4);
    t.process_input("\u{301}".as_bytes());
    assert_eq!(copy(&mut t, 0, 0), "e\u{301}");
    t.process_input(b"\rY");
    t.on_resize(31, 4);
    t.process_input("\u{301}".as_bytes());
    assert_eq!(copy(&mut t, 0, 0), "Y");
    assert_eq!(t.native_grapheme_report(), Some((1, 0)));
    let prior = t.native_rich.as_ref().unwrap().scope;
    t.process_input(b"\x1bc");
    assert_ne!(prior, t.native_rich.as_ref().unwrap().scope);
    t.process_input("🇨🇳X".as_bytes());
    assert_eq!(copy(&mut t, 0, 1), "🇨🇳");
}
#[test]
fn explicit_rich_wraps_at_the_margin_and_refuses_growth_into_a_wide_neighbor() {
    let mut t = TerminalState::new_with_host_context(
        4,
        2,
        TerminalHostContext::new(None, "private margin gate"),
    );
    assert!(t.enable_native_grapheme_model());
    t.process_input("ABC✈\u{fe0f}".as_bytes());
    assert_eq!(t.native_grapheme_report(), Some((0, 0)));
    assert_eq!(copy(&mut t, 0, 2), "ABC");
    assert_eq!(copy(&mut t, 1, 1), "✈\u{fe0f}");

    let mut blocked = terminal();
    assert!(blocked.enable_native_grapheme_model());
    blocked.process_input("\x1b[1;2H中\r✈\u{fe0f}".as_bytes());
    assert_eq!(blocked.native_grapheme_report(), Some((0, 1)));
    assert_eq!(copy(&mut blocked, 0, 2), "✈中");

    let mut scalar = terminal();
    scalar.process_input("e\u{301}".as_bytes());
    assert!(scalar.native_grapheme_report().is_none());
    assert_eq!(copy(&mut scalar, 0, 0), "é");
    assert!(
        !scalar.enable_native_grapheme_model(),
        "cannot recover preexisting scalar text"
    );
}

#[test]
fn rich_snapshot_pins_inline_copy_across_later_live_output() {
    let mut t = terminal();
    assert!(t.enable_native_grapheme_model());
    t.process_input("Ae\u{301}Z".as_bytes());
    let view = t.projected_viewport(HistoryProjection::identity(), false);
    assert!(view.native_rich_ready());
    assert!(t.start_inline_text_selection(&view, (0, 0), SelectionMode::Normal));
    t.update_inline_text_selection((0, 2));
    assert_eq!(t.copy_selection().as_deref(), Some("Ae\u{301}Z"));
    assert!(!t.inline_drag_holds_frame());
    t.process_input(b"\rUVW");
    assert!(t.inline_drag_holds_frame());
    assert_eq!(t.copy_selection().as_deref(), Some("Ae\u{301}Z"));
}
#[test]
fn rich_snapshot_lease_is_shared_and_frame_budget_fails_closed() {
    use jterm_engine::retained_bytes::RetainedBytesBudget;
    let budget = Arc::new(RetainedBytesBudget::new(1024));
    let mut t = terminal();
    let frame = t
        .projected_viewport(HistoryProjection::identity(), false)
        .with_native_rich_snapshot(
            (1, 1),
            super::projection::NativeRichSnapshot {
                heads: Default::default(),
                _lease: budget.reserve(128).unwrap(),
            },
        );
    let clone = frame.clone();
    assert_eq!(budget.usage().retained_bytes, 128);
    drop(frame);
    assert_eq!(budget.usage().retained_bytes, 128);
    drop(clone);
    assert_eq!(budget.usage().retained_bytes, 0);
    let mut large = TerminalState::new_with_host_context(
        256,
        16,
        TerminalHostContext::new(None, "private snapshot budget"),
    );
    assert!(large.enable_native_grapheme_model());
    for row in 1..=16 {
        large.process_input(format!("\x1b[{row};1H{}", "e\u{301}".repeat(256)).as_bytes());
    }
    assert!(!large
        .projected_viewport(HistoryProjection::identity(), false)
        .is_available());
}

#[test]
fn native_span_scan_matches_point_lookups_across_scrollback_and_reflow() {
    let mut t = terminal();
    assert!(t.enable_native_grapheme_model());
    t.process_input(
        "row e\u{301} 中 👩‍💻 abcdefghijklmnopqrstuvwxyz\r\n"
            .repeat(512)
            .as_bytes(),
    );
    t.process_input("last e\u{301} 👩‍💻".as_bytes());
    assert!(t.scrollback_len() >= 512);
    for (width, offset) in [(32, 0), (32, 12), (48, 12), (15, 6), (15, 0)] {
        t.on_resize(width, 4);
        t.scroll_offset = offset;
        let view = t.projected_viewport(HistoryProjection::identity(), false);
        assert!(view.native_rich_ready());
        let source = view.native_rich_source().unwrap();
        let mut mapped = 0;
        for (span, cells) in view.native_cluster_spans(source) {
            for offset in 0..cells.len() {
                let row = span.display_start.row;
                let col = span.display_start.column + offset;
                let anchor = view.raw_anchor_at(DisplayPoint::new(row, col)).unwrap();
                assert_eq!(anchor.row_id, span.raw_start.row_id);
                assert_eq!(anchor.column, span.raw_start.column + offset);
                mapped += 1;
            }
        }
        let mut expected_mapped = 0;
        for (row, cells) in view.cells().iter().enumerate() {
            let mut paint = t.native_grapheme_paint_row(&view, row, 0).unwrap();
            for (col, cell) in cells.iter().enumerate() {
                let anchor = view.raw_anchor_at(DisplayPoint::new(row, col));
                expected_mapped += usize::from(anchor.is_some());
                let expected = anchor
                    .filter(|_| !cell.flags.wide_continuation())
                    .and_then(|a| {
                        let absolute = (0..t.scrollback_len() + 4)
                            .find(|&i| t.raw_row_id_at_absolute(i) == Some(a.row_id))?;
                        t.native_cluster_at(absolute, a.column)
                    });
                assert_eq!(view.native_rich_cluster(row, col), expected);
                assert_eq!(paint(col), expected);
            }
        }
        assert_eq!(mapped, expected_mapped);
    }
}

#[test]
fn native_paint_row_matches_point_lookups_across_clips_and_skipped_heads() {
    let mut t = terminal();
    assert!(t.enable_native_grapheme_model());
    t.process_input("e\u{301}👍🏽 \u{301}A👩‍💻中Z\r\n \u{308}e\u{301}".as_bytes());
    let view = t.projected_viewport(HistoryProjection::identity(), false);
    assert_eq!(view.native_rich_cluster(0, 3), Some(" \u{301}"));
    for (row, cells) in view.cells().iter().enumerate() {
        for start in 0..cells.len() {
            for step in 1..=4 {
                let mut paint = t.native_grapheme_paint_row(&view, row, start).unwrap();
                for col in (start..cells.len()).step_by(step) {
                    assert_eq!(
                        paint(col),
                        t.native_grapheme_paint_text(&view, row, col).unwrap()
                    );
                }
            }
        }
    }
}

#[test]
fn native_paint_row_preserves_scalar_mode_and_rejects_foreign_or_unavailable_frames() {
    let mut t = terminal();
    assert!(t.enable_native_grapheme_model());
    t.process_input(b"ordinary output");
    let scalar = t.projected_viewport(HistoryProjection::identity(), false);
    assert!(scalar.scalar_only_frame());
    let mut paint = t.native_grapheme_paint_row(&scalar, 0, 0).unwrap();
    assert!((0..32).all(|col| paint(col).is_none()));

    t.process_input("\re\u{301}".as_bytes());
    let rich = t.projected_viewport(HistoryProjection::identity(), false);
    assert_eq!(rich.native_rich_cluster(0, 0), Some("e\u{301}"));
    let mut other = terminal();
    assert!(other.native_grapheme_paint_row(&rich, 0, 0).unwrap()(0).is_none());
    assert!(other.enable_native_grapheme_model());
    assert!(other.native_grapheme_paint_row(&rich, 0, 0).is_err());
    let unavailable = rich.native_rich_unavailable();
    assert!(t.native_grapheme_paint_row(&unavailable, 0, 0).is_err());
}

#[test]
fn native_scalar_repaints_reuse_only_the_exact_projection() {
    for canvas in [false, true] {
        let mut t = terminal();
        assert!(t.enable_native_grapheme_model());
        let mut policy = ProjectionPolicy::new();
        policy.set_retain_identity_canvas(canvas);
        let mut state = ProjectionViewState::new();
        let mut project = |t: &mut TerminalState| {
            t.projected_viewport_with_rows(
                HistoryProjection::identity(),
                true,
                &policy,
                &mut state,
                None,
            )
        };

        t.process_input(b"playing");
        let first = project(&mut t);
        let repaint = project(&mut t);
        let source = first.native_rich_source().unwrap();
        assert!(first.scalar_only_frame() && repaint.scalar_only_frame());
        assert!(repaint.native_cluster_candidates(source).is_empty());
        assert_eq!(first.cells(), repaint.cells());
        assert_eq!(first.cursor(), repaint.cursor());
        assert_eq!(first.row_wrapped(), repaint.row_wrapped());
        for (row, cells) in first.cells().iter().enumerate() {
            for col in 0..cells.len() {
                let point = DisplayPoint::new(row, col);
                assert_eq!(first.raw_anchor_at(point), repaint.raw_anchor_at(point));
                assert_eq!(
                    first.native_rich_cluster(row, col),
                    repaint.native_rich_cluster(row, col)
                );
            }
        }

        // Palette updates can leave the geometry unchanged but advance the source.
        t.process_input(b"\x1b]11;#123456\x07");
        let palette = project(&mut t);
        assert_ne!(palette.native_rich_source(), Some(source));
        assert!(!palette
            .native_cluster_candidates(palette.native_rich_source().unwrap())
            .is_empty());

        t.on_resize(24, 3);
        let resized = project(&mut t);
        assert_eq!(resized.cells()[0].len(), 24);
        assert!(!resized
            .native_cluster_candidates(resized.native_rich_source().unwrap())
            .is_empty());
        t.process_input("\re\u{301}".as_bytes());
        for _ in 0..2 {
            let rich = project(&mut t);
            assert!(!rich.scalar_only_frame());
            assert!(
                (0..rich.cells().len()).any(|r| rich.native_rich_cluster(r, 0) == Some("e\u{301}"))
            );
        }
        t.process_input(b"\x1b[?1049h\x1b[2J");
        assert!(project(&mut t).scalar_only_frame());
        assert!(project(&mut t).scalar_only_frame());
        t.process_input(b"\x1b[?1049l");
        assert!(!project(&mut t).scalar_only_frame());
        t.process_input(b"\x1b[2J");
        assert!(project(&mut t).scalar_only_frame());
    }
}

#[test]
fn native_scalar_scan_cannot_be_skipped_at_revision_exhaustion() {
    let mut t = terminal();
    assert!(t.enable_native_grapheme_model());
    t.search_source_revision = u64::MAX;
    t.process_input(b"playing");
    for _ in 0..2 {
        let frame = t.projected_viewport(HistoryProjection::identity(), false);
        let source = frame.native_rich_source().unwrap();
        assert_eq!(source.1, 0);
        assert!(!frame.native_cluster_candidates(source).is_empty());
    }
}
