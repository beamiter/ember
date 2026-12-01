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
