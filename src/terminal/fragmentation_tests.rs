//! Metamorphic tests of the production parser, not a second parser oracle.
use super::*;
use std::collections::BTreeMap;

const CASES: &[(&str, &[u8])] = &[
    (
        "osc8",
        include_bytes!("../../tests/fixtures/parser/osc8.bin"),
    ),
    (
        "osc52",
        include_bytes!("../../tests/fixtures/parser/osc52.bin"),
    ),
    (
        "osc133",
        include_bytes!("../../tests/fixtures/parser/osc133.bin"),
    ),
    ("dcs", include_bytes!("../../tests/fixtures/parser/dcs.bin")),
    (
        "kitty",
        include_bytes!("../../tests/fixtures/parser/kitty.bin"),
    ),
    (
        "utf8",
        include_bytes!("../../tests/fixtures/parser/utf8.bin"),
    ),
    (
        "cancel",
        include_bytes!("../../tests/fixtures/parser/cancel.bin"),
    ),
    (
        "modes",
        include_bytes!("../../tests/fixtures/parser/modes.bin"),
    ),
    (
        "aborted",
        include_bytes!("../../tests/fixtures/parser/aborted.bin"),
    ),
    ("screen_operations", "\x1b[2;5r\x1b[?6h\x1b[1;2Ha界b\x1b7\x1b[4hX\x1b[4l\x1b8\x1b[@\x1b[P\x1b[X\x1b[1\"qSAFE\x1b[0\"qfree\x1b[?2K\x1b[?6l\x1b[1;1H\x1b]133;A\x07\x1b]133;C;id=screen\x07界\x1b[2GX\x1b]133;D;0;id=screen\x07".as_bytes()),
    ("keyboard_screens", b"\x1b[=17u\x1b[>31u\x1b[>4;2m\x1b[>4;1f\x1b[?1049h\x1b[>8u\x1b[>16u\x1b[?u\x1b[?1049l\x1b[=32768;2u\x1b[?u"),
];

// Debug formatting retains every cell attribute, including link IDs. Keep the
// fields separately named so a failed comparison identifies the semantic lane.
// Exclude batch-count versions/caches, wall clocks, and global image revisions:
// these legitimately vary between equivalent runs. This is not serialization.
fn snapshot(t: &TerminalState) -> BTreeMap<&'static str, String> {
    let mut result = BTreeMap::new();
    result.insert("dynamic_fg", format!("{:?}", t.colors.dynamic_fg));
    result.insert("dynamic_bg", format!("{:?}", t.colors.dynamic_bg));
    result.insert(
        "dynamic_cursor_color",
        format!("{:?}", t.colors.dynamic_cursor_color),
    );
    result.insert("dynamic_palette", format!("{:?}", t.colors.dynamic_palette));
    result.insert("window_title", format!("{:?}", t.titles.window_title));
    result.insert("icon_title", format!("{:?}", t.titles.icon_title));
    result.insert("title_stack", format!("{:?}", t.titles.title_stack));
    macro_rules! fields {
        ($($field:ident),* $(,)?) => {$(result.insert(stringify!($field), format!("{:?}", t.$field));)*};
    }
    result.insert(
        "pending_osc52_clipboard_set",
        format!("{:?}", t.osc52.pending_set),
    );
    result.insert(
        "pending_osc52_clipboard_queries",
        format!("{:?}", t.osc52.pending_queries),
    );
    result.insert(
        "pending_clipboard_requests",
        format!("{:?}", t.osc5522.pending_clipboard_requests),
    );
    result.insert(
        "sync_output_active",
        format!("{:?}", t.vt.sync_output.active),
    );
    fields!(
        announced_jsh_session_id,
        current_working_dir,
        global_bg,
        output_buffer,
        pending_notifications,
        pending_bell,
        command_marks,
        next_command_sequence,
        consumed_command_ids,
        total_lines_scrolled,
    );
    let parser = t.vt.parser.snapshot();
    result.insert("pending_escape", format!("{:?}", parser.pending_escape));
    result.insert("pending_apc", format!("{:?}", parser.pending_apc));
    result.insert("pending_osc", format!("{:?}", parser.pending_osc));
    result.insert("pending_string", format!("{:?}", parser.pending_string));
    result.insert(
        "discarding_oversized_apc",
        format!("{:?}", parser.discarding_oversized_apc),
    );
    result.insert(
        "discarding_apc_prev_escape",
        format!("{:?}", parser.discarding_apc_prev_escape),
    );
    macro_rules! screen_fields {
        ($($field:ident),* $(,)?) => {$(result.insert(stringify!($field), format!("{:?}", t.vt.screen.$field));)*};
    }
    screen_fields!(
        cursor_row,
        cursor_col,
        cursor_shape,
        saved_cursor_row,
        saved_cursor_col,
        alt_cursor_row,
        alt_cursor_col,
        use_alt_buffer,
        insert_mode,
        origin_mode,
        pending_wrap,
        current_fg,
        current_bg,
        current_flags,
        current_hyperlink,
        scroll_region_top,
        scroll_region_bottom,
        g0_charset,
        g1_charset,
        active_charset,
        tab_stops,
        last_printed_char,
    );
    // Keep protocol lanes separately named, including the inactive screen.
    for (name, value) in [
        ("modes", format!("{:?}", t.vt.protocol.modes())),
        (
            "keyboard_enhancement_flags",
            format!("{:?}", t.vt.protocol.keyboard_enhancement_flags()),
        ),
        (
            "keyboard_enhancement_stack",
            format!("{:?}", t.vt.protocol.keyboard_enhancement_stack()),
        ),
        (
            "alt_keyboard_enhancement_flags",
            format!("{:?}", t.vt.protocol.inactive_keyboard_enhancement_flags()),
        ),
        (
            "alt_keyboard_enhancement_stack",
            format!("{:?}", t.vt.protocol.inactive_keyboard_enhancement_stack()),
        ),
        (
            "xterm_modify_other_keys",
            format!("{:?}", t.vt.protocol.xterm_modify_other_keys()),
        ),
        (
            "xterm_format_other_keys",
            format!("{:?}", t.vt.protocol.xterm_format_other_keys()),
        ),
    ] {
        result.insert(name, value);
    }
    for (name, saved) in [
        ("saved_cursor", &t.vt.screen.saved_state),
        ("saved_primary", &t.vt.screen.saved_primary_screen_state),
    ] {
        result.insert(
            name,
            format!(
                "{:?}",
                saved.as_ref().map(|s| (
                    (s.row, s.col, s.fg, s.bg, s.flags, s.g0, s.g1, s.active),
                    (s.origin_mode, s.autowrap, s.pending_wrap)
                ))
            ),
        );
    }
    result.insert("grid", format!("{:?}", t.vt.screen.grid.to_vec()));
    result.insert("alt_grid", format!("{:?}", t.vt.screen.alt_grid.to_vec()));
    result.insert(
        "wraps",
        format!(
            "{:?}",
            (
                &t.vt.screen.grid.row_wrapped,
                &t.vt.screen.alt_grid.row_wrapped
            )
        ),
    );
    result.insert(
        "history",
        format!(
            "{:?}",
            t.scrollback
                .iter()
                .map(|r| (r.decompress(), r.is_wrapped))
                .collect::<Vec<_>>()
        ),
    );
    result.insert(
        "links",
        format!(
            "{:?}",
            t.vt.screen
                .grid
                .iter()
                .flatten()
                .map(|c| t.hyperlink_uri(c.hyperlink_id))
                .collect::<Vec<_>>()
        ),
    );
    result.insert(
        "utf8",
        format!(
            "{:?}",
            (
                &t.vt.parser.snapshot().utf8_buf[..t.vt.parser.snapshot().utf8_len as usize],
                t.vt.parser.snapshot().utf8_len
            )
        ),
    );
    let records = t
        .command_records
        .iter()
        .cloned()
        .map(|mut r| {
            r.started_at = None;
            r.finished_at = None;
            r.started_instant = None;
            // A producer-supplied duration is deterministic; local elapsed time isn't.
            r.duration_ms = None;
            r
        })
        .collect::<Vec<_>>();
    result.insert("commands", format!("{records:?}"));
    let completed = t
        .pending_completed_command_outputs
        .iter()
        .cloned()
        .map(|mut e| {
            e.completed.duration_ms = None;
            e
        })
        .collect::<Vec<_>>();
    result.insert("completed", format!("{completed:?}"));
    result.insert("image_count", format!("{}", t.kitty_graphics.image_count()));
    result.insert(
        "placements",
        format!("{:?}", t.kitty_graphics.get_placements()),
    );
    // Corpus IDs are explicitly bounded, and pixels are compared, not revisions.
    result.insert(
        "images",
        format!(
            "{:?}",
            [41, 42, 99].map(|id| t.kitty_graphics.get_image(id).map(|i| (
                i.id,
                i.protocol_id,
                i.image_number,
                i.width,
                i.height,
                &i.data
            )))
        ),
    );
    result
}

fn run(bytes: &[u8], ends: impl IntoIterator<Item = usize>) -> TerminalState {
    let mut terminal = TerminalState::new(24, 6);
    let mut start = 0;
    for end in ends {
        assert!(end >= start && end <= bytes.len());
        terminal.process_input(&bytes[start..end]);
        for pending in [
            &terminal.vt.parser.snapshot().pending_escape,
            &terminal.vt.parser.snapshot().pending_apc,
            &terminal.vt.parser.snapshot().pending_osc,
            &terminal.vt.parser.snapshot().pending_string,
        ] {
            // Payload cap plus introducer and possible split-ST ESC.
            assert!(pending.len() <= MAX_PENDING_ESCAPE + 3);
        }
        assert!(terminal.command_records.len() <= MAX_COMMAND_MARKS);
        start = end;
    }
    assert_eq!(
        start,
        bytes.len(),
        "partition must consume the entire fixture"
    );
    terminal
}

fn assert_partition(name: &str, bytes: &[u8], expected: &BTreeMap<&str, String>, ends: &[usize]) {
    let actual = snapshot(&run(bytes, ends.iter().copied()));
    for (field, expected) in expected {
        assert_eq!(
            &actual[field], expected,
            "case={name}, field={field}, cuts={ends:?}"
        );
    }
}

// Specified PRNG, seed, and bounded partition size make failures replayable
// without a fuzz dependency or a platform-dependent random distribution.
fn random_ends(len: usize, seed: u64, max_chunk: usize) -> Vec<usize> {
    let mut state = seed + 1;
    let mut end = 0;
    let mut ends = Vec::new();
    while end < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        end = (end + 1 + state as usize % max_chunk).min(len);
        ends.push(end);
    }
    ends
}

#[test]
fn osc_non_ascii_hash_colors_preserve_values_and_recover_across_partitions() {
    for command in ["10", "11", "12", "4;1"] {
        for terminator in ["\x07", "\x1b\\"] {
            // The first two put a two-byte scalar across either slicing
            // boundary; the third crosses both with a four-byte scalar.
            for malformed in ["#aéabc", "#abcéd", "#a💡b"] {
                let input = format!(
                    "\x1b]{command};#123456{terminator}\x1b]{command};{malformed}{terminator}\x1b]{command};?{terminator}\x1b]{command};#abcdef{terminator}\x1b]{command};?{terminator}OK"
                );
                let bytes = input.as_bytes();
                let terminal = run(bytes, [bytes.len()]);
                // Explicit expected effects prevent partition equivalence
                // alone from accepting a parser that drops every color OSC.
                assert_eq!(
                    terminal.output_buffer,
                    format!(
                        "\x1b]{command};rgb:1212/3434/5656{terminator}\x1b]{command};rgb:abab/cdcd/efef{terminator}"
                    )
                    .as_bytes(),
                );
                let expected_color = (0xab, 0xcd, 0xef);
                assert_eq!(
                    terminal.colors.dynamic_fg,
                    (command == "10").then_some(expected_color)
                );
                assert_eq!(
                    terminal.colors.dynamic_bg,
                    (command == "11").then_some(expected_color)
                );
                assert_eq!(
                    terminal.colors.dynamic_cursor_color,
                    (command == "12").then_some(expected_color)
                );
                for (index, color) in terminal.colors.dynamic_palette.iter().enumerate() {
                    assert_eq!(
                        *color,
                        (command == "4;1" && index == 1).then_some(expected_color)
                    );
                }
                assert_eq!(terminal.vt.screen.grid[0][0].character, 'O');
                assert_eq!(terminal.vt.screen.grid[0][1].character, 'K');
                let expected = snapshot(&terminal);
                for cut in 0..=bytes.len() {
                    assert_partition(&input, bytes, &expected, &[cut, bytes.len()]);
                }
                assert_partition(
                    &input,
                    bytes,
                    &expected,
                    &(1..=bytes.len()).collect::<Vec<_>>(),
                );
                for seed in 0..16 {
                    assert_partition(
                        &input,
                        bytes,
                        &expected,
                        &random_ends(bytes.len(), seed, 11),
                    );
                }
            }
        }
    }
}

#[test]
fn corpus_every_two_way_cut_and_one_byte_reads() {
    for &(name, bytes) in CASES {
        let expected = snapshot(&run(bytes, [bytes.len()]));
        for cut in 0..=bytes.len() {
            assert_partition(name, bytes, &expected, &[cut, bytes.len()]);
        }
        assert_partition(
            name,
            bytes,
            &expected,
            &(1..=bytes.len()).collect::<Vec<_>>(),
        );
    }
}

#[test]
fn corpus_one_hundred_seeded_partitions() {
    for &(name, bytes) in CASES {
        let expected = snapshot(&run(bytes, [bytes.len()]));
        for seed in 0..100 {
            assert_partition(name, bytes, &expected, &random_ends(bytes.len(), seed, 23));
        }
    }
    // Composition catches carry-over between unlike protocols, not just reset cases.
    let bytes = CASES[..CASES.len() - 1]
        .iter()
        .flat_map(|(_, b)| b.iter().copied())
        .collect::<Vec<_>>();
    let expected = snapshot(&run(&bytes, [bytes.len()]));
    for seed in 0..100 {
        assert_partition(
            "combined",
            &bytes,
            &expected,
            &random_ends(bytes.len(), seed, 31),
        );
    }
}

#[test]
fn corpus_oracle_negative_controls() {
    let bytes = CASES[2].1;
    let terminal = run(bytes, [bytes.len()]);
    assert!(
        !terminal.command_records.is_empty(),
        "identity lane must be exercised"
    );
    let expected = snapshot(&terminal);
    let mut changed = run(bytes, [bytes.len()]);
    changed.vt.screen.grid[0][0].character = '!';
    assert_ne!(snapshot(&changed)["grid"], expected["grid"]);
    let mut changed = run(bytes, [bytes.len()]);
    changed.vt.protocol.modes_mut().insert(2004);
    assert_ne!(snapshot(&changed)["modes"], expected["modes"]);
    let mut changed = run(bytes, [bytes.len()]);
    changed.output_buffer.push(0);
    assert_ne!(
        snapshot(&changed)["output_buffer"],
        expected["output_buffer"]
    );
    let mut changed = run(bytes, [bytes.len()]);
    changed.command_records.front_mut().unwrap().id.push('!');
    assert_ne!(snapshot(&changed)["commands"], expected["commands"]);
}

#[test]
fn corpus_known_effects_and_abnormal_reset_recovery() {
    let t = run(CASES[1].1, [CASES[1].1.len()]);
    assert_eq!(t.osc52.pending_set.as_deref(), Some("hello"));
    assert_eq!(t.osc52.pending_queries.len(), 2);
    let t = run(CASES[4].1, [CASES[4].1.len()]);
    assert_eq!(
        t.kitty_graphics.get_image(41).unwrap().data,
        [255, 0, 0, 255]
    );
    assert!(!t.output_buffer.is_empty());
    let t = run(CASES[8].1, [CASES[8].1.len()]);
    assert!(!t.vt.screen.use_alt_buffer);
    assert!(!t.vt.protocol.modes().contains(&2004));
    assert!(t.command_records.is_empty());
    assert!(t.vt.parser.snapshot().pending_osc.is_empty());
    assert_eq!(t.vt.screen.grid[0][0].character, 'R');
    assert!(!t.output_buffer.is_empty());
}

#[test]
fn oversized_kitty_packet_partition_invariance() {
    let mut bytes = b"\x1b_Ga=p,i=99,q=0;".to_vec();
    bytes.resize(MAX_PENDING_ESCAPE + 3, b'A');
    bytes.extend_from_slice(b"\x1b\\Z\x1b[6n");
    let expected = snapshot(&run(&bytes, [bytes.len()]));
    // All cuts would be quadratic on a 4 MiB input. Exercise introducer,
    // cap +/- 1, split ST, and 100 fixed seeds with large bounded chunks.
    for cut in [
        0,
        1,
        2,
        3,
        MAX_PENDING_ESCAPE - 1,
        MAX_PENDING_ESCAPE,
        MAX_PENDING_ESCAPE + 1,
        MAX_PENDING_ESCAPE + 2,
        bytes.len(),
    ] {
        assert_partition("oversized-kitty", &bytes, &expected, &[cut, bytes.len()]);
    }
    for seed in 0..100 {
        assert_partition(
            "oversized-kitty",
            &bytes,
            &expected,
            &random_ends(bytes.len(), seed, 128 * 1024),
        );
    }
}

#[test]
fn oversized_osc_and_dcs_are_partition_invariant_and_recover_after_st() {
    for prefix in [b"\x1b]0;".as_slice(), b"\x1bP".as_slice()] {
        let mut bytes = prefix.to_vec();
        bytes.resize(MAX_PENDING_ESCAPE + 33, b'A');
        bytes.extend_from_slice(b"\x1b[2JSECRET\x1b\\Z");
        let whole = run(&bytes, [bytes.len()]);
        let split = run(&bytes, [MAX_PENDING_ESCAPE + 3, bytes.len()]);
        assert_eq!(whole.vt.parser.rejected_count(), 1);
        assert_eq!(split.vt.parser.rejected_count(), 1);
        assert_eq!(snapshot(&whole), snapshot(&split));
        assert_eq!(whole.vt.screen.grid[0][0].character, 'Z');
    }
}

#[test]
fn minimal_interrupted_utf8_prefix_has_one_replacement() {
    let bytes = b"\xe2\x82X";
    for ends in [vec![3], vec![1, 3], vec![2, 3], vec![1, 2, 3]] {
        let t = run(bytes, ends);
        assert_eq!(t.vt.screen.cursor_col, 2);
        assert_eq!(t.vt.screen.grid[0][0].character, '\u{fffd}');
        assert_eq!(t.vt.screen.grid[0][1].character, 'X');
    }
}

#[test]
fn minimal_kitty_cancel_after_introducer_is_opaque_without_reply() {
    let bytes = b"\x1b_Gi=99;\x18Z";
    let whole = run(bytes, [bytes.len()]);
    assert!(whole.output_buffer.is_empty());
    assert_partition(
        "early-kitty-cancel",
        bytes,
        &snapshot(&whole),
        &[2, bytes.len()],
    );
}

#[test]
fn utf8_replacement_matches_standard_library_for_all_partitions() {
    let cases: &[&[u8]] = &[
        b"\xe2\x82X",
        b"\xe0\x80\x80",
        b"\xed\xa0\x80",
        b"\xf4\x90\x80\x80",
        b"\xc0\xaf",
        b"\xc1\xbf",
        b"\xf5\x80\x80\x80",
        b"\xff\xfe",
        b"\xe0\x9f",
        b"\xed\xbf",
        b"\xf0\x8f",
        b"\xf4\x90",
        b"\xc2",
        b"\xe2\x82",
        b"\xf0\x90\x80",
        b"\x80\xbf",
        "é界🙂".as_bytes(),
        b"\xf0\x90X\x80",
        b"\xe2\xc2\xa2",
    ];
    for bytes in cases {
        // An unfinished prefix stays buffered at a read boundary, not replaced
        // merely because read() ended. ASCII X then makes EOF lossiness explicit.
        let mut terminated = bytes.to_vec();
        terminated.push(b'X');
        let expected = String::from_utf8_lossy(&terminated);
        for cut in 0..=terminated.len() {
            let t = run(&terminated, [cut, terminated.len()]);
            let rendered: String = t.vt.screen.grid[0][..t.vt.screen.cursor_col]
                .iter()
                .filter(|c| !c.flags.wide_continuation())
                .map(|c| c.character)
                .collect();
            assert_eq!(rendered, expected, "bytes={bytes:?}, cut={cut}");
        }
        let t = run(&terminated, 1..=terminated.len());
        let rendered: String = t.vt.screen.grid[0][..t.vt.screen.cursor_col]
            .iter()
            .filter(|c| !c.flags.wide_continuation())
            .map(|c| c.character)
            .collect();
        assert_eq!(rendered, expected, "byte reads: {bytes:?}");
    }
    for bytes in [
        b"\xc2".as_slice(),
        b"\xe2\x82".as_slice(),
        b"\xf0\x90\x80".as_slice(),
    ] {
        let t = run(bytes, 1..=bytes.len());
        assert_eq!(
            t.vt.screen.cursor_col, 0,
            "unfinished scalar is pending, not EOF"
        );
        assert_eq!(
            &t.vt.parser.snapshot().utf8_buf[..t.vt.parser.snapshot().utf8_len as usize],
            bytes
        );
    }
}

#[test]
fn cancelled_kitty_controls_at_cap_remain_opaque_for_all_quiet_modes() {
    for quiet in [0, 2] {
        let suffix = format!(",i=99,q={quiet}");
        let mut bytes = b"\x1b_G".to_vec();
        bytes.resize(
            3 + jterm_core::kitty_graphics::MAX_CONTROL_BYTES - suffix.len(),
            b'x',
        );
        bytes.extend_from_slice(suffix.as_bytes());
        bytes.extend_from_slice(b";\x18Z");
        let whole = run(&bytes, [bytes.len()]);
        assert!(whole.output_buffer.is_empty());
        for cut in [1, 2, 3, bytes.len() - 4, bytes.len() - 2] {
            assert_partition(
                "control-cap",
                &bytes,
                &snapshot(&whole),
                &[cut, bytes.len()],
            );
        }
    }
}

#[test]
fn oversized_kitty_discard_is_bounded_and_does_not_amplify_replies() {
    for quiet in [0, 2] {
        for terminator in [b"\x1b\\".as_slice(), b"\x18".as_slice(), b"\x1a".as_slice()] {
            let mut t = TerminalState::new(24, 6);
            t.process_input(format!("\x1b_Gi=99,q={quiet};").as_bytes());
            t.process_input(&vec![b'A'; MAX_PENDING_ESCAPE]);
            assert!(t.vt.parser.snapshot().pending_apc.is_empty());
            assert_eq!(t.vt.parser.rejected_count(), 1);
            let reply = t.get_output();
            assert!(reply.is_empty());
            assert!(reply.len() < 256);
            for _ in 0..8 {
                t.process_input(&[b'A'; 1024]);
                assert!(t.vt.parser.snapshot().pending_apc.is_empty());
                assert!(t.get_output().is_empty(), "one rejection per packet");
            }
            t.process_input(terminator);
            t.process_input(b"RECOVERED");
            assert_eq!(
                t.vt.parser.pending_kind(),
                jterm_engine::parser::PendingKind::None
            );
            assert_eq!(t.vt.screen.grid[0][0].character, 'R');
            assert!(t.command_records.is_empty());
            assert!(t.pending_completed_command_outputs.is_empty());
        }
    }
}

// Stable non-security fingerprints keep the independent golden compact.
// Compare both byte length and FNV-1a; original full snapshots were captured
// before integration and retained with their SHA-256 in the fixture README.
fn migration_fingerprints(
    snapshot: BTreeMap<&'static str, String>,
) -> BTreeMap<&'static str, (usize, String)> {
    snapshot
        .into_iter()
        .map(|(key, value)| {
            let hash = value
                .as_bytes()
                .iter()
                .fold(14695981039346656037u64, |h, b| {
                    (h ^ u64::from(*b)).wrapping_mul(1099511628211)
                });
            (key, (value.len(), format!("{hash:016x}")))
        })
        .collect()
}

/// Independent pre-extraction snapshots. Capture is explicit and must run on
/// the original scanner before the production adapter is replaced.
#[test]
fn historical_legacy_parser_migration_recorded_oracle() {
    let mut cases: Vec<(String, Vec<u8>)> = CASES
        .iter()
        .map(|(n, b)| ((*n).to_owned(), b.to_vec()))
        .collect();
    for (name, bytes) in [
        (
            "malformed_csi",
            b"\x1b[12\r\n;3mX\x1b[999999:;mQ\x1b[12\xfftail\x1b[0mY".as_slice(),
        ),
        (
            "esc_intermediates",
            b"\x1b%Gx\x1b#8\x1b#\x18A\x1b#\x1b[0mZ\x1b(\x1bcEND",
        ),
        (
            "invalid_utf8",
            b"\xe0\x80\x80\xed\xa0\x80\xf4\x90\x80\x80\xe2A\xf0\x9f\x1bcZ",
        ),
        ("incomplete", b"A\x1b[38:2::1\r\n:2:3m\x1b]0;unfinished"),
    ] {
        cases.push((name.to_owned(), bytes.to_vec()));
    }
    let mut records = Vec::new();
    for (name, bytes) in cases {
        for cut in 0..=bytes.len() {
            let mut terminal = TerminalState::new(24, 6);
            terminal.replay_legacy_alternate = true;
            // Frozen pre-extraction evidence includes legacy overflow/cancel
            // behavior. Keep that scanner explicit, never regenerate the oracle.
            // Production bounded behavior has separate security and ordinary
            // stream differential tests; other host oracles stay production.
            terminal.vt.parser =
                jterm_engine::parser::Parser::new(jterm_engine::parser::ParserLimits {
                    pending_bytes: MAX_PENDING_ESCAPE,
                    kitty_recovery_bytes: jterm_core::kitty_graphics::MAX_CONTROL_BYTES + 1,
                });
            terminal.process_input(&bytes[..cut]);
            let prefix = migration_fingerprints(snapshot(&terminal));
            terminal.process_input(&bytes[cut..]);
            records.push((
                name.clone(),
                cut,
                prefix,
                migration_fingerprints(snapshot(&terminal)),
            ));
        }
    }
    for (name, prefix) in [
        ("oversize_osc", b"\x1b]0;".as_slice()),
        ("oversize_dcs", b"\x1bP"),
        ("oversize_apc", b"\x1b_Gi=9,q=1;"),
    ] {
        let mut bytes = prefix.to_vec();
        bytes.resize(MAX_PENDING_ESCAPE + 33, b'A');
        bytes.extend_from_slice(b"\x1b\\Z");
        for cut in [
            0,
            1,
            2,
            3,
            MAX_PENDING_ESCAPE - 1,
            MAX_PENDING_ESCAPE + 1,
            bytes.len() - 2,
            bytes.len(),
        ] {
            let mut terminal = TerminalState::new(24, 6);
            terminal.replay_legacy_alternate = true;
            // Frozen pre-extraction evidence includes legacy overflow/cancel
            // behavior. Keep that scanner explicit, never regenerate the oracle.
            // Production bounded behavior has separate security and ordinary
            // stream differential tests; other host oracles stay production.
            terminal.vt.parser =
                jterm_engine::parser::Parser::new(jterm_engine::parser::ParserLimits {
                    pending_bytes: MAX_PENDING_ESCAPE,
                    kitty_recovery_bytes: jterm_core::kitty_graphics::MAX_CONTROL_BYTES + 1,
                });
            terminal.process_input(&bytes[..cut]);
            // Record semantic lanes, not multi-megabyte parser carry debug text.
            let mut prefix = migration_fingerprints(snapshot(&terminal));
            prefix.retain(|key, _| !key.starts_with("pending_"));
            terminal.process_input(&bytes[cut..]);
            let mut final_state = migration_fingerprints(snapshot(&terminal));
            final_state.retain(|key, _| !key.starts_with("pending_"));
            records.push((name.to_owned(), cut, prefix, final_state));
        }
    }
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/parser/pre-extraction-oracle.json");
    let actual = serde_json::to_value(records).unwrap();
    if std::env::var_os("EMBER_CAPTURE_PARSER_ORACLE").is_some() {
        use std::io::Write;
        // Explicit capture can create a new baseline but never overwrite one.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .unwrap();
        file.write_all(&serde_json::to_vec(&actual).unwrap())
            .unwrap();
    } else {
        let expected: serde_json::Value = super::oracle_fixture::decode(
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap(),
        )
        .unwrap();
        let a = actual.as_array().unwrap();
        let b = expected.as_array().unwrap();
        assert_eq!(a.len(), b.len());
        for (actual, expected) in a.iter().zip(b) {
            assert_eq!(actual, expected, "case {} cut {}", actual[0], actual[1]);
        }
    }
}

#[derive(Clone, Copy)]
enum SemanticExpectation {
    Captured,
    Inert,
    RestoreInitialPen,
}

fn semantic_csi_expectation(command: u8, prefix: &str, params: &str) -> SemanticExpectation {
    use SemanticExpectation::*;
    match (prefix, command, params) {
        ("", b'u', _) => RestoreInitialPen,
        // The captured setup has six rows. These DECSTBM commands leave
        // the existing margins intact after clipping or reversing the bounds.
        ("", b'r', "4;1" | "38:2::255:256:65535" | "41;44;49;0") => Inert,
        // The colon group owns an invalid RGB triplet and is ignored whole.
        ("", b'm', "38:2::255:256:65535") => Inert,
        ("=", b'm', _) => Inert,
        ("?", b'm', params) if params != "4" => Inert,
        // XTFMTKEYS claims this namespace independently from HVP.
        (">", b'f', _) => Captured,
        (prefix, command, _)
            if !prefix.is_empty() && b"ABCDEFGHIZadefjk\x60".contains(&command) =>
        {
            Inert
        }
        _ => Captured,
    }
}

/// Independent original semantic-dispatch oracle, with explicit expectations
/// for the protocol behaviors added since the original capture.
#[test]
fn semantic_migration_recorded_oracle() {
    let mut cases = Vec::new();
    let setup =
        b"\x1b[2;5r\x1b[?6h\x1b[2;4H\x1b[41m\x1b[1\"q\x1b]133;A\x07\x1b]133;C;id=semantic\x07";
    let suffix = b"\x1b[6n\x1b[?6n\x1b]133;D;0;id=semantic\x07";
    for final_byte in b"ABCDEFGHIZadefgjk`msuK@PXrqn" {
        for params in [
            "",
            "0",
            "1",
            "2;3",
            "4;1",
            "38:2::255:256:65535",
            "41;44;49;0",
        ] {
            for prefix in ["", ">", "?", "="] {
                let mut bytes = setup.to_vec();
                bytes.extend(format!("\x1b[{prefix}{params}{}", *final_byte as char).as_bytes());
                let command_end = bytes.len();
                bytes.extend_from_slice(suffix);
                cases.push((
                    format!("csi-{final_byte}-{prefix}-{params}"),
                    bytes,
                    command_end,
                    semantic_csi_expectation(*final_byte, prefix, params),
                ));
            }
        }
    }
    for (name, bytes) in [
        (
            "mixed_modes",
            b"\x1b[?7;1004;2026;47h\x1b[?7;5522;2026;47l".as_slice(),
        ),
        (
            "selective",
            b"\x1b[1\"qPROTECTED\x1b[0\"qfree\x1b[?0K\x1b[2K\x1b[3X",
        ),
        (
            "cursor_save",
            b"\x1b[?7h\x1b7\x1b[1;1H\x1b8\x1b[s\x1b[3G\x1b[u",
        ),
        (
            "styles",
            b"\x1b[3 q\x1b[1\"q\x1b[4:3;58:2::1:2:3;0m\x1b[?6n",
        ),
        (
            "controls",
            b"abc\x08\t\r\x0e\x0f\x07\x1b(0q\x1b(B\x1bH\x1b=\x1b>\x1b<",
        ),
        (
            "reply_order",
            b"\x1b[5n\x1b[6n\x1b[?6n\x1b[=17u\x1b[?u\x1b]10;?\x07\x1b[>q",
        ),
    ] {
        let mut combined = setup.to_vec();
        combined.extend_from_slice(bytes);
        combined.extend_from_slice(suffix);
        cases.push((name.to_owned(), combined, 0, SemanticExpectation::Captured));
    }
    let mut records = Vec::new();
    let mut expectations = Vec::new();
    for (name, bytes, command_end, expectation) in cases {
        for cut in [0, setup.len(), bytes.len() / 2, bytes.len()] {
            let mut terminal = TerminalState::new(24, 6);
            terminal.process_input(&bytes[..cut]);
            let prefix = migration_fingerprints(snapshot(&terminal));
            terminal.process_input(&bytes[cut..]);
            records.push((
                name.clone(),
                cut,
                prefix,
                migration_fingerprints(snapshot(&terminal)),
            ));
            // For this matrix, observed prefixes are either before the
            // complete command or include its entire reply and suffix.
            if !matches!(expectation, SemanticExpectation::Captured) && cut >= command_end {
                assert_eq!(cut, bytes.len());
            }
            expectations.push((expectation, cut >= command_end));
        }
    }
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/parser/pre-semantic-oracle.json");
    let actual = serde_json::to_value(records).unwrap();
    if std::env::var_os("EMBER_CAPTURE_SEMANTIC_ORACLE").is_some() {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .unwrap();
        file.write_all(&serde_json::to_vec(&actual).unwrap())
            .unwrap();
    } else {
        use sha2::Digest;
        let sealed = std::fs::read(path).unwrap();
        assert_eq!(
            format!("{:x}", sha2::Sha256::digest(&sealed)),
            "0be27ed935112769bf1c632217c66274363634de08f2d5f7b81e8a79ca3f5b1b"
        );
        let expected =
            super::oracle_fixture::decode(serde_json::from_slice(&sealed).unwrap()).unwrap();
        let a = actual.as_array().unwrap();
        let b = expected.as_array().unwrap();
        assert_eq!(a.len(), b.len());
        assert_eq!(a.len(), expectations.len());
        // The sealed empty CSI q provides an inert command between exactly
        // the same setup and suffix, and its empty first feed is initial state.
        let control = b
            .iter()
            .find(|record| record[0] == "csi-113--" && record[1] == 0)
            .expect("sealed inert CSI q control");
        for ((actual, captured), (intent, after_command)) in a.iter().zip(b).zip(expectations) {
            assert_eq!((&actual[0], &actual[1]), (&captured[0], &captured[1]));
            for (slot, intent) in [
                (
                    2,
                    if after_command {
                        intent
                    } else {
                        SemanticExpectation::Captured
                    },
                ),
                (3, intent),
            ] {
                let expected = match intent {
                    SemanticExpectation::Captured => std::borrow::Cow::Borrowed(&captured[slot]),
                    SemanticExpectation::Inert => std::borrow::Cow::Borrowed(&control[3]),
                    SemanticExpectation::RestoreInitialPen => {
                        let mut restored = captured[slot].clone();
                        for lane in ["current_bg", "current_flags", "origin_mode"] {
                            restored[lane] = control[2][lane].clone();
                        }
                        std::borrow::Cow::Owned(restored)
                    }
                };
                // Core 7d02d969 made DECSCUSR share mode 12's blink state.
                // The sealed old scanner witness predates that policy. Derive
                // only its intentional mode change from the published command
                // contract, never from current output or a recaptured golden.
                let expected = if actual[0] == "styles"
                    && (slot == 3
                        || actual[1].as_u64().unwrap() as usize
                            >= setup.len() + b"\x1b[3 q".len())
                {
                    let mut modes = jterm_engine::protocol_state::TerminalModes::default();
                    for mode in [7, 25, 1007, 1036] {
                        modes.insert(mode);
                    }
                    let fingerprint = |modes: &jterm_engine::protocol_state::TerminalModes| {
                        let lanes = BTreeMap::from([("modes", format!("{modes:?}"))]);
                        serde_json::to_value(&migration_fingerprints(lanes)["modes"]).unwrap()
                    };
                    assert_eq!(expected["modes"], fingerprint(&modes));
                    // CSI 3 SP q independently specifies blinking underline.
                    modes.insert(12);
                    let mut updated = expected.into_owned();
                    updated["modes"] = fingerprint(&modes);
                    std::borrow::Cow::Owned(updated)
                } else {
                    expected
                };
                assert_eq!(
                    &actual[slot],
                    expected.as_ref(),
                    "case {} cut {} snapshot {slot}",
                    actual[0],
                    actual[1]
                );
            }
        }
    }
}
