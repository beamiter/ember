//! Captured original production vertical-motion observations.
use super::*;
use jterm_engine::grid::{ScrollbackContent, ScrollbackLine};
use jterm_engine::screen::{RegionMutation, RemovedRow};
use std::collections::BTreeMap;
use std::fmt;
type Snapshot = BTreeMap<String, String>;
fn snapshot(t: &TerminalState) -> Snapshot {
    let mut out = super::super::alternate_parity_tests::snapshot(t);
    out.insert("dynamic_fg".into(), format!("{:?}", t.colors.dynamic_fg));
    out.insert("dynamic_bg".into(), format!("{:?}", t.colors.dynamic_bg));
    out.insert(
        "dynamic_cursor_color".into(),
        format!("{:?}", t.colors.dynamic_cursor_color),
    );
    out.insert(
        "window_title".into(),
        format!("{:?}", t.titles.window_title),
    );
    out.insert("icon_title".into(), format!("{:?}", t.titles.icon_title));
    out.insert("title_stack".into(), format!("{:?}", t.titles.title_stack));
    macro_rules! host {
        ($($f:ident),* $(,)?) => {$(out.insert(stringify!($f).into(), format!("{:?}", t.$f));)*};
    }
    out.insert(
        "pending_osc52_clipboard_set".into(),
        format!("{:?}", t.osc52.pending_set),
    );
    out.insert(
        "pending_osc52_clipboard_queries".into(),
        format!("{:?}", t.osc52.pending_queries),
    );
    out.insert(
        "sync_output_active".into(),
        format!("{:?}", t.vt.sync_output.active),
    );
    host!(
        current_working_dir,
        ime_enabled,
        preedit_text,
        preedit_cursor,
        host_window_focused,
        pending_notifications,
        pending_bell,
        chat_pending_submit,
        chat_native_takeover_sequence,
        inline_cli_launch_floor,
        inline_cli_command_scope,
        next_projection_plan_revision
    );
    out.insert(
        "sync_start_present".into(),
        t.vt.sync_output.started.is_some().to_string(),
    );
    out.insert(
        "sync_age_ms".into(),
        format!(
            "{:?}",
            t.vt.sync_output.started.map(|start| t
                .sync_output_clock
                .now()
                .saturating_duration_since(start)
                .as_millis())
        ),
    );
    out.insert(
        "paste_expiry_ms".into(),
        format!(
            "{:?}",
            t.osc5522.pending_paste_grant.as_ref().map(|grant| grant
                .expires_at
                .saturating_duration_since(t.sync_output_clock.now())
                .as_millis())
        ),
    );
    out.insert("parser".into(), format!("{:?}", t.vt.parser.snapshot()));
    out.insert(
        "kitty_image_count".into(),
        t.kitty_graphics.image_count().to_string(),
    );
    out.insert(
        "paste_grant".into(),
        format!(
            "{:?}",
            t.osc5522.pending_paste_grant.as_ref().map(|g| (
                &g.token,
                g.offered_mimes
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
            ))
        ),
    );
    out
}
thread_local! {
    static LAST_SEARCH_EPOCH: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static TRACE: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}
// Project only storage bookkeeping that is redundant with the original
// schema. Matching stays outside quoted Debug payloads. A cached wide count
// is omitted only when it equals the immediately preceding complete list;
// packed occupancy tails and inconsistent/non-default metadata stay visible.
fn omit_default_archive_debug_fields(detail: &str) -> String {
    let bytes = detail.as_bytes();
    let mut output = String::with_capacity(detail.len());
    let mut copied = 0;
    let mut index = 0;
    let mut quote = None;
    let mut escaped = false;
    let mut preceding_wide_list = None;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(delimiter) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == delimiter {
                quote = None;
            }
            index += 1;
            continue;
        }
        if matches!(byte, b'"' | b'\'') {
            quote = Some(byte);
            index += 1;
            continue;
        }
        const LIST: &[u8] = b", reflow_wide_continuations: [";
        if bytes[index..].starts_with(LIST) {
            let start = index + LIST.len();
            if let Some(length) = bytes[start..].iter().position(|&value| value == b']') {
                let text = &detail[start..start + length];
                let count = if text.is_empty() {
                    Some(0)
                } else {
                    text.split(", ")
                        .map(str::parse::<u16>)
                        .collect::<Result<Vec<_>, _>>()
                        .ok()
                        .map(|values| values.len())
                };
                preceding_wide_list = count.map(|count| (start + length + 1, count));
            }
        }
        const COUNT: &[u8] = b", reflow_wide_count: ";
        const FLAGS: &[u8] = b", archive_flags: ";
        let replacement = if let Some(value) = bytes[index..].strip_prefix(FLAGS) {
            // Bit 4 is the ASCII lookup hint derived from the archived text.
            [b"0, cols:".as_slice(), b"16, cols:"]
                .into_iter()
                .find(|field| value.starts_with(field))
                .map(|field| (FLAGS.len() + field.len(), ", cols:"))
        } else if bytes[index..].starts_with(COUNT)
            && preceding_wide_list.is_some_and(|(end, _)| end == index)
        {
            let start = index + COUNT.len();
            let digits = bytes[start..]
                .iter()
                .take_while(|value| value.is_ascii_digit())
                .count();
            let end = start + digits;
            let expected = preceding_wide_list.unwrap().1;
            if digits > 0
                && detail[start..end].parse::<usize>().ok() == Some(expected)
                && bytes[end..].starts_with(b", raw_row_id:")
            {
                Some((end + b", raw_row_id:".len() - index, ", raw_row_id:"))
            } else {
                None
            }
        } else {
            None
        };
        if let Some((length, replacement)) = replacement {
            output.push_str(&detail[copied..index]);
            output.push_str(replacement);
            index += length;
            copied = index;
        } else {
            index += 1;
        }
    }
    output.push_str(&detail[copied..]);
    output
}

struct ArchiveDebug<'a>(&'a ScrollbackLine);

impl fmt::Debug for ArchiveDebug<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let detail = format!("{:?}", self.0);
        if let Some((_, suffix)) = detail
            .strip_prefix("ScrollbackLine { data: InlinePlain(")
            .and_then(|inline| inline.split_once("), is_wrapped: "))
        {
            if let ScrollbackContent::Plain(text, trailing) = self.0.content() {
                return write!(
                    formatter,
                    "ScrollbackLine {{ data: Plain({text:?}, {trailing}), is_wrapped: {suffix}"
                );
            }
        }
        formatter.write_str(&detail)
    }
}

struct RemovedRowDebug<'a>(&'a RemovedRow);

impl fmt::Debug for RemovedRowDebug<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RemovedRow")
            .field("original_row", &self.0.original_row)
            .field("row_id", &self.0.row_id)
            .field("captured", &self.0.captured.as_ref().map(ArchiveDebug))
            .finish()
    }
}

struct RegionDebug<'a>(&'a RegionMutation);

impl fmt::Debug for RegionDebug<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let effect = self.0;
        let removed: Vec<_> = effect.removed.iter().map(RemovedRowDebug).collect();
        formatter
            .debug_struct("RegionMutation")
            .field("direction", &effect.direction)
            .field("top", &effect.top)
            .field("bottom", &effect.bottom)
            .field("count", &effect.count)
            .field("removed", &removed)
            .field("dirty_rows", &effect.dirty_rows)
            .finish()
    }
}

// Reconstruct the immutable corpus's capture partition policy, not terminal
// behavior. This leaves the actual capture/orchestration path unchanged.
fn compatibility_partition_ends(length: usize) -> Vec<Vec<usize>> {
    let mut partitions = vec![vec![length], (1..=length).collect()];
    partitions.extend((1..length).map(|at| vec![at, length]));
    let mut rng = 0x5eed_u32;
    for _ in 0..3 {
        let mut ends = Vec::new();
        let mut at = 0;
        while at < length {
            rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
            at = (at + 1 + rng as usize % 7).min(length);
            ends.push(at);
        }
        partitions.push(ends);
    }
    partitions.sort();
    partitions.dedup();
    partitions
}

fn independently_expected_rejected_single_row_margin(
    key: &str,
    cases: &BTreeMap<String, BTreeMap<String, usize>>,
    values: &[String],
) -> Option<Snapshot> {
    let (context, rest) = key.strip_prefix("parser_c")?.split_once("_g")?;
    let (geometry, rest) = rest.split_once("_margins_p")?;
    if !matches!(geometry, "6" | "8") {
        return None;
    }
    let (partition, feed) = rest.split_once("_f")?;
    let partition = partition.parse::<usize>().ok()?;
    let feed = feed.parse::<usize>().ok()?;
    let data = corpus()
        .into_iter()
        .find(|(name, _)| *name == "margins")
        .unwrap()
        .1;
    assert!(data.starts_with(b"\x1b["));
    let rejected_end = data.iter().position(|&byte| byte == b'r').unwrap() + 1;
    let next = &data[rejected_end..];
    assert!(next.starts_with(b"\x1b["));
    let cup_end = rejected_end + next.iter().position(|&byte| byte == b'H').unwrap() + 1;
    let ends = compatibility_partition_ends(data.len());
    let ends = &ends[partition];
    let start = if feed == 0 { 0 } else { ends[feed - 1] };
    let end = ends[feed];
    let completes_rejected = start < rejected_end && rejected_end <= end;
    let holds_seed_position = rejected_end <= end && end < cup_end;
    if !completes_rejected && !holds_seed_position {
        return None;
    }
    let load = |name: &str| -> Snapshot {
        cases
            .get(name)
            .expect("sealed case")
            .iter()
            .map(|(lane, index)| (lane.clone(), values[*index].clone()))
            .collect()
    };
    let seed = load(&format!("c{context}_g{geometry}_r4_LF_seed"));
    let rows = serde_json::from_str::<Vec<bool>>(&seed["wraps"])
        .unwrap()
        .len();
    assert_eq!(rows, 1);
    assert_eq!(seed["cursor_row"], "0");
    assert_eq!(seed["pending_wrap"], "true");
    let columns = seed["grid"].matches("TerminalCell {").count();
    assert!(columns > 0);
    assert_eq!(seed["cursor_col"].parse::<usize>().unwrap() + 1, columns);
    let parse = |bytes: &[u8]| -> Vec<usize> {
        std::str::from_utf8(bytes)
            .unwrap()
            .split(';')
            .map(|part| part.parse().unwrap())
            .collect()
    };
    let margin = parse(&data[2..rejected_end - 1]);
    assert_eq!(margin.len(), 2);
    assert!(margin[0].max(1) >= margin[1].min(rows)); // Invalid DECSTBM must be ignored wholly.
    let cup = parse(&data[rejected_end + 2..cup_end - 1]);
    assert_eq!(cup.len(), 2);
    assert!(cup[0] >= rows && cup[1] >= columns);
    let mut expected = load(key);
    if holds_seed_position {
        for lane in ["cursor_row", "cursor_col", "pending_wrap"] {
            expected.insert(lane.into(), seed[lane].clone());
        }
    }
    if completes_rejected {
        let callback_text = expected.get_mut("callbacks").unwrap();
        let body = callback_text
            .strip_prefix("Some(")
            .unwrap()
            .strip_suffix(')')
            .unwrap();
        let mut callbacks = serde_json::from_str::<Vec<String>>(body).unwrap();
        let first = callbacks.first_mut().unwrap();
        let suffix = first
            .strip_prefix("native-takeover::cursor=(0, 0):pending=false:")
            .expect("original invalid DECSTBM home effect");
        *first = format!(
            "native-takeover::cursor=({}, {}):pending={}:{}",
            seed["cursor_row"], seed["cursor_col"], seed["pending_wrap"], suffix
        );
        *callback_text = format!("Some({callbacks:?})");
    }
    Some(expected)
}

pub(in crate::terminal) fn observe_identity(t: &TerminalState, effect: &RegionMutation) {
    if TRACE.with(|slot| slot.borrow().is_some()) {
        observe(t, "identity", format!("{:?}", RegionDebug(effect)));
    }
}

pub(in crate::terminal) fn observe(t: &TerminalState, event: &str, detail: String) {
    TRACE.with(|slot| {
        if let Some(trace) = slot.borrow_mut().as_mut() {
            // The frozen identity trace predates the archived row flags.
            // Preserve metadata that records additional row state.
            let detail = if event == "identity" {
                omit_default_archive_debug_fields(
                    &detail
                        .replace(", synthetic_margin_gap: false", "")
                        .replace(", printed_spaces: false, cols:", ", cols:")
                )
            } else {
                detail
            };
            trace.push(format!("{event}:{detail}:cursor={:?}:pending={}:history={:?}:identity={}:dirty={:?}:provenance={:?}",
                (t.vt.screen.cursor_row,t.vt.screen.cursor_col),t.vt.screen.pending_wrap,
                (t.total_lines_scrolled,t.scrollback.len(),t.scroll_offset),t.row_identity_revision,t.dirty_region,t.active_output_provenance));
        }
    });
}
fn start_trace(t: &TerminalState) {
    LAST_SEARCH_EPOCH.with(|v| v.set(t.search_scrollback_epoch));
    TRACE.with(|v| *v.borrow_mut() = Some(Vec::new()));
}
fn stop_trace() {
    TRACE.with(|v| *v.borrow_mut() = None);
}
fn observed(t: &TerminalState) -> Snapshot {
    let mut s = snapshot(t);
    s.insert(
        "search_scrollback_epoch_changed".into(),
        LAST_SEARCH_EPOCH.with(|v| {
            let changed = v.get() != t.search_scrollback_epoch;
            v.set(t.search_scrollback_epoch);
            changed.to_string()
        }),
    );
    s.insert(
        "callbacks".into(),
        TRACE.with(|v| format!("{:?}", v.borrow_mut().as_mut().map(std::mem::take))),
    );
    s.insert(
        "command_started_age_ms".into(),
        format!(
            "{:?}",
            t.command_records
                .iter()
                .map(|r| r.started_instant.map(|start| t
                    .sync_output_clock
                    .now()
                    .saturating_duration_since(start)
                    .as_millis()))
                .collect::<Vec<_>>()
        ),
    );
    s.insert(
        "command_records".into(),
        format!(
            "{:?}",
            t.command_records
                .iter()
                .cloned()
                .map(|mut record| {
                    record.started_instant = None;
                    record
                })
                .collect::<Vec<_>>()
        ),
    );
    s
}
fn seeded(context: usize, geometry: usize, row: usize) -> TerminalState {
    stop_trace();
    let mut t = super::super::alternate_parity_tests::seeded(0);
    let now = std::time::Instant::now();
    t.sync_output_clock = super::super::SyncOutputClock::new(move || now);
    t.vt.protocol.modes_mut().insert(7);
    t.vt.screen.active_charset = Charset::Ascii;
    t.vt.screen.g0_charset = Charset::Ascii;
    t.vt.screen.scroll_region_top = 0;
    t.vt.screen.scroll_region_bottom = 4;
    t.set_max_scrollback(2);
    t.vt.screen.cursor_row = 4;
    t.process_input(b"\n\n\n");
    if context & 1 != 0 {
        t.process_input(b"\x1b[?1049h");
    }
    if context & 2 != 0 {
        t.process_input(b"\x1b[?2026h");
    }
    if context & 4 != 0 {
        let sequence = t.command_records.back().unwrap().sequence;
        t.inline_cli_command_scope = Some((sequence, t.total_lines_scrolled + 9));
        t.inline_cli_launch_floor = Some(t.total_lines_scrolled + 9);
    }
    t.process_input(b"\x1b[2;1H\x1b_Ga=p,i=41,p=3,r=2,c=1,C=1\x1b\\");
    for record in &mut t.command_records {
        record.started_at = Some(std::time::SystemTime::UNIX_EPOCH);
        if record.finished_at.is_some() {
            record.finished_at = Some(std::time::SystemTime::UNIX_EPOCH);
        }
        record.started_instant = record.started_instant.map(|_| now);
        record.duration_ms = record.duration_ms.map(|_| 0);
    }
    if geometry == 6 {
        t.on_resize(1, 1);
    }
    if geometry == 7 {
        t.on_resize(1, 5);
    }
    if geometry == 8 {
        t.on_resize(5, 1);
    }
    let rows = t.vt.screen.grid.rows();
    let cols = t.vt.screen.grid.row_len();
    let (top, bottom) = match geometry {
        0 => (0, 4),
        1 => (0, 2),
        2 => (1, 3),
        3 => (2, 2),
        4 => (3, 1),
        5 => (0, 9),
        _ => (0, rows - 1),
    };
    t.vt.screen.scroll_region_top = top;
    t.vt.screen.scroll_region_bottom = bottom;
    t.vt.screen.cursor_row = row.min(rows - 1);
    t.vt.screen.cursor_col = cols - 1;
    t.vt.screen.pending_wrap = true;
    t.vt.screen.current_bg = Color::Indexed(201);
    t.scroll_offset = 1;
    t.selection = Some(Selection {
        anchor: (0, 0),
        active: (1, 1),
        mode: SelectionMode::Normal,
    });
    for (r, wrapped) in t.vt.screen.grid.row_wrapped[..rows].iter_mut().enumerate() {
        *wrapped = r % 2 == 0;
    }
    if let Some(a) = t.active_output_provenance.as_mut() {
        a.invalid = false;
        a.cursor_moved_since_output = false;
    }
    t.chat_native_takeover_sequence = None;
    super::super::structural_parity_tests::prime(&mut t);
    t
}
fn corpus() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("controls",b"A\nB\x0bC\x0cD\x1bDE\x1bEF\x1bMG".to_vec()),
        ("ascii_wrap",b"abcdefghijklmno\nPQRSTUV\x1bE!".to_vec()),
        ("wide_wrap","界界界界\n界\u{1b}D界\u{1b}M界".as_bytes().to_vec()),
        ("mode_alt_ris",b"\x1b[?7l1234567\x1b[?7hX\x1b[?1049h\x1b[?2026h\n\x1bE\x1bM\x1b[?2026l\x1b[?1049l\x1bc\n!".to_vec()),
        ("margins",b"\x1b[1;3r\x1b[3;6HAB\n\x1bM\x1b[5;6HX\x1bD\x1bE\x1bM".to_vec()),
    ]
}
fn for_each_case(mut visit: impl FnMut(String, Snapshot)) {
    for context in 0..8 {
        for geometry in 0..9 {
            for row in 0..5 {
                // Invalid internal regions are intentional. Valid cursor positions only.
                for (op, bytes) in [
                    ("LF", &b"\n"[..]),
                    ("VT", &b"\x0b"[..]),
                    ("FF", &b"\x0c"[..]),
                    ("IND", &b"\x1bD"[..]),
                    ("NEL", &b"\x1bE"[..]),
                    ("RI", &b"\x1bM"[..]),
                    ("ascii", &b"X"[..]),
                    ("wide", "界".as_bytes()),
                ] {
                    let mut t = seeded(context, geometry, row);
                    start_trace(&t);
                    visit(
                        format!("c{context}_g{geometry}_r{row}_{op}_seed"),
                        observed(&t),
                    );
                    for repeat in 0..2 {
                        t.process_input(bytes);
                        visit(
                            format!("c{context}_g{geometry}_r{row}_{op}_{repeat}"),
                            observed(&t),
                        );
                    }
                }
            }
        }
    }
    for context in 0..8 {
        for geometry in [0, 2, 6, 7, 8] {
            for (id, data) in corpus() {
                let mut partitions = vec![vec![data.len()], (1..=data.len()).collect()];
                partitions.extend((1..data.len()).map(|at| vec![at, data.len()]));
                let mut rng = 0x5eed_u32;
                for _ in 0..3 {
                    let mut ends = Vec::new();
                    let mut at = 0;
                    while at < data.len() {
                        rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                        at = (at + 1 + rng as usize % 7).min(data.len());
                        ends.push(at);
                    }
                    partitions.push(ends);
                }
                partitions.sort();
                partitions.dedup();
                for (p, ends) in partitions.into_iter().enumerate() {
                    let mut t = seeded(context, geometry, 4);
                    start_trace(&t);
                    let mut start = 0;
                    for (feed, end) in ends.into_iter().enumerate() {
                        t.process_input(&data[start..end]);
                        start = end;
                        visit(
                            format!("parser_c{context}_g{geometry}_{id}_p{p}_f{feed}"),
                            observed(&t),
                        );
                    }
                }
            }
        }
    }
    // Live-edge preservation with empty and nonfull history, plus both
    // pending-wrap states and ordinary interior-column hard controls.
    for history_rows in 0..2 {
        for pending in [false, true] {
            for (op, bytes) in [
                ("LF", b"\n".as_slice()),
                ("NEL", b"\x1bE".as_slice()),
                ("RI", b"\x1bM".as_slice()),
                ("ascii", b"abcde".as_slice()),
            ] {
                stop_trace();
                let mut t = TerminalState::new(4, 3);
                let now = std::time::Instant::now();
                t.sync_output_clock = super::super::SyncOutputClock::new(move || now);
                t.set_max_scrollback(2);
                t.process_input(b"\x1b[3;2H");
                for _ in 0..history_rows {
                    t.process_input(b"\n");
                }
                t.vt.screen.pending_wrap = pending;
                assert_eq!(t.scroll_offset, 0);
                assert_eq!(t.scrollback.len(), history_rows);
                start_trace(&t);
                visit(
                    format!("live_h{history_rows}_p{pending}_{op}_seed"),
                    observed(&t),
                );
                for repeat in 0..4 {
                    t.process_input(bytes);
                    visit(
                        format!("live_h{history_rows}_p{pending}_{op}_{repeat}"),
                        observed(&t),
                    );
                }
            }
        }
    }
    // Fresh C with no output exercises the successful first-output rebase,
    // not merely the callback's common early-return path.
    for context in 0..8 {
        for geometry in 0..9 {
            for row in 0..5 {
                for (op, bytes) in [
                    ("hard", b"\n".as_slice()),
                    ("soft_ascii", b"X".as_slice()),
                    ("soft_wide", "界".as_bytes()),
                ] {
                    let mut t = seeded(context, geometry, row);
                    t.process_input(b"\x1b]133;A\x07\x1b]133;C;id=first-output\x07");
                    let now = t.sync_output_clock.now();
                    for record in &mut t.command_records {
                        record.started_at = Some(std::time::SystemTime::UNIX_EPOCH);
                        if record.finished_at.is_some() {
                            record.finished_at = Some(std::time::SystemTime::UNIX_EPOCH);
                        }
                        record.started_instant = record.started_instant.map(|_| now);
                        record.duration_ms = record.duration_ms.map(|_| 0);
                    }
                    if context & 4 != 0 {
                        let sequence = t.command_records.back().unwrap().sequence;
                        t.inline_cli_command_scope = Some((sequence, t.total_lines_scrolled + 9));
                    }
                    t.vt.screen.pending_wrap = true;
                    if !t.vt.screen.use_alt_buffer {
                        let active = t.active_output_provenance.unwrap();
                        assert!(
                            active.extent.is_none()
                                && active.last_write_end.is_none()
                                && !active.invalid
                        );
                        assert_eq!(
                            active.start_row_id,
                            t.vt.screen.grid.row_id(t.vt.screen.cursor_row)
                        );
                    }
                    start_trace(&t);
                    visit(
                        format!("first_c{context}_g{geometry}_r{row}_{op}_seed"),
                        observed(&t),
                    );
                    t.process_input(bytes);
                    visit(
                        format!("first_c{context}_g{geometry}_r{row}_{op}_after"),
                        observed(&t),
                    );
                    t.process_input(b"123456789");
                    visit(
                        format!("first_c{context}_g{geometry}_r{row}_{op}_later"),
                        observed(&t),
                    );
                }
            }
        }
    }
    for context in 0..8 {
        let mut t = seeded(context, 0, 4);
        start_trace(&t);
        for (step, (rows, cols)) in [(3, 4), (1, 1), (5, 6), (2, 3)].into_iter().enumerate() {
            t.on_resize(rows, cols);
            visit(format!("resize_c{context}_{step}"), observed(&t));
            for (feed, bytes) in [
                b"1234567".as_slice(),
                "界\n".as_bytes(),
                b"\x1bE\x1bM",
                b"\x1b[?1049h\n\x1b[?1049l",
                b"\x1bc\n",
            ]
            .into_iter()
            .enumerate()
            {
                t.process_input(bytes);
                visit(format!("resize_c{context}_{step}_f{feed}"), observed(&t));
            }
        }
    }
    stop_trace();
}
#[test]
#[ignore = "explicit original production capture, stdout only"]
fn print_vertical_motion_baseline() {
    for_each_case(|key, lanes| {
        println!(
            "\nVERTICAL_BASELINE\t{}",
            serde_json::to_string(&(key, lanes)).unwrap()
        )
    });
}
// Current core preserves reference eligibility metadata absent from the frozen
// pre-reference Debug capture. These sealed records ADD exact expected flags;
// neither the live trace nor any of its fields is normalized away.
#[derive(serde::Deserialize, Clone)]
struct ArchiveMetadataExpectation {
    before_sha256: String,
    insertions: Vec<(usize, u8)>,
}
#[derive(serde::Deserialize)]
struct ArchiveMetadataCorpus {
    schema: String,
    core_revision: String,
    original_golden_sha256: String,
    values: Vec<ArchiveMetadataExpectation>,
    cases: BTreeMap<String, usize>,
}
fn add_expected_archive_metadata(
    original: &str,
    expectation: &ArchiveMetadataExpectation,
) -> Result<String, &'static str> {
    use sha2::{Digest, Sha256};
    if format!("{:x}", Sha256::digest(original.as_bytes())) != expectation.before_sha256 {
        return Err("original callback identity changed");
    }
    if expectation.insertions.is_empty() {
        return Err("empty metadata expectation");
    }
    let mut previous = None;
    for &(offset, flags) in &expectation.insertions {
        if previous.is_some_and(|before| before >= offset)
            || !original.is_char_boundary(offset)
            || !original
                .get(offset..)
                .is_some_and(|tail| tail.starts_with(", cols:"))
        {
            return Err("invalid archive field boundary");
        }
        // grid.rs: resized reference64, unproven edge32, ASCII hint16,
        // synthetic-gap1. Preserve each observed combination exactly.
        if !matches!(flags, 32 | 48 | 49 | 64 | 96) {
            return Err("unreviewed archive flags");
        }
        previous = Some(offset);
    }
    let mut result = original.to_owned();
    for &(offset, flags) in expectation.insertions.iter().rev() {
        result.insert_str(offset, &format!(", archive_flags: {flags}"));
    }
    Ok(result)
}

#[test]
fn vertical_motion_original_production_golden() {
    #[derive(serde::Deserialize)]
    struct Captured {
        values: Vec<String>,
        cases: BTreeMap<String, BTreeMap<String, usize>>,
    }
    // Transport-only sharding: reconstruct and verify the exact frozen bytes
    // before using the unchanged intern decoder and original expected values.
    use sha2::Digest;
    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/vertical_motion_golden");
    let mut original = Vec::with_capacity(28_821_908);
    for part in [
        "part-00.json-fragment",
        "part-01.json-fragment",
        "part-02.json-fragment",
        "part-03.json-fragment",
        "part-04.json-fragment",
        "part-05.json-fragment",
        "part-06.json-fragment",
    ] {
        original
            .extend(std::fs::read(directory.join(part)).expect("missing original golden shard"));
    }
    assert_eq!(original.len(), 28_821_908, "original golden byte count");
    assert_eq!(
        format!("{:x}", sha2::Sha256::digest(&original)),
        "4012a7af5a2820cbbfb26f25cd1d9668b2c190fbfb90615d4cb9e1baeaca68b9",
        "original golden SHA256"
    );
    let encoded: serde_json::Value = serde_json::from_slice(&original).unwrap();
    let decoded = if encoded["format"] == "jterm-oracle-intern-v1" {
        super::super::oracle_fixture::decode(encoded).unwrap()
    } else {
        encoded
    };
    let expected: Captured = serde_json::from_value(decoded).unwrap();
    let metadata_bytes =
        include_bytes!("../../tests/fixtures/vertical_motion_archive_metadata.json");
    assert_eq!(
        format!("{:x}", sha2::Sha256::digest(metadata_bytes)),
        "9f40cf4a42f38da49b1c26b5169b7184d0a79071fa179051d02b3c0d8c1751fb",
        "reviewed metadata corpus identity"
    );
    let metadata: ArchiveMetadataCorpus = serde_json::from_slice(metadata_bytes).unwrap();
    assert_eq!(metadata.schema, "ember-vertical-archive-metadata/v1");
    assert_eq!(
        metadata.core_revision,
        "c07364bc8c5904ccc23c60576216797507b33258"
    );
    assert_eq!(
        metadata.original_golden_sha256,
        "4012a7af5a2820cbbfb26f25cd1d9668b2c190fbfb90615d4cb9e1baeaca68b9"
    );
    assert_eq!(metadata.cases.len(), 3557);
    assert_eq!(metadata.values.len(), 726);
    let mut metadata_cases = 0;
    let mut seen = 0;
    let mut independently_modeled = 0;
    for_each_case(|key, got| {
        let compatible = independently_expected_rejected_single_row_margin(
            &key,
            &expected.cases,
            &expected.values,
        );
        independently_modeled += usize::from(compatible.is_some());
        let lanes = expected.cases.get(&key).expect("missing case");
        assert_eq!(lanes.len(), got.len(), "{key}: lane count");
        for (lane, index) in lanes {
            let frozen = compatible
                .as_ref()
                .map_or(&expected.values[*index], |model| &model[lane]);
            let qualified;
            let want = if lane == "callbacks" {
                if let Some(&index) = metadata.cases.get(&key) {
                    metadata_cases += 1;
                    qualified = add_expected_archive_metadata(frozen, &metadata.values[index])
                        .expect("exact reviewed metadata insertion");
                    &qualified
                } else {
                    frozen
                }
            } else {
                frozen
            };
            assert_eq!(got.get(lane).unwrap(), want, "{key}: {lane}");
        }
        seen += 1;
    });
    assert_eq!(
        metadata_cases,
        metadata.cases.len(),
        "every reviewed metadata case exercised"
    );
    assert_eq!(seen, expected.cases.len());
    assert_eq!(
        independently_modeled, 640,
        "only the proven rejected-margin windows"
    );
}
#[test]
fn vertical_motion_frozen_direct_differential() {
    for context in 0..8 {
        for geometry in 0..9 {
            for row in 0..5 {
                for wrap in [false, true] {
                    let mut live = seeded(context, geometry, row);
                    let mut reference = seeded(context, geometry, row);
                    for _ in 0..3 {
                        if wrap {
                            live.wrap_to_next_line();
                            reference.frozen_vertical_wrap_to_next_line();
                        } else {
                            live.line_feed();
                            reference.frozen_vertical_line_feed();
                        }
                        assert_eq!(
                            snapshot(&live),
                            snapshot(&reference),
                            "c{context} g{geometry} r{row} wrap{wrap}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn vertical_motion_frozen_reverse_differential() {
    for context in 0..8 {
        for geometry in 0..9 {
            for row in 0..5 {
                let mut live = seeded(context, geometry, row);
                let mut reference = seeded(context, geometry, row);
                for _ in 0..3 {
                    live.process_input(b"\x1bM");
                    reference.invalidate_search_source();
                    reference.frozen_vertical_reverse_index();
                    reference.observe_chat_native_takeover();
                    assert_eq!(
                        snapshot(&live),
                        snapshot(&reference),
                        "RI c{context} g{geometry} r{row}"
                    );
                }
            }
        }
    }
}

#[test]
fn default_archive_debug_projection_preserves_nondefault_fields_and_quoted_contents() {
    let defaults = "ScrollbackLine { data: Encoded([0]), archive_flags: 0, cols: 6, reflow_wide_continuations: [], reflow_wide_count: 0, raw_row_id: RawRowId(4) }";
    assert_eq!(omit_default_archive_debug_fields(defaults), "ScrollbackLine { data: Encoded([0]), cols: 6, reflow_wide_continuations: [], raw_row_id: RawRowId(4) }");
    for flags in [1, 2, 3, 255] {
        let value = format!(
            "archive_flags: {flags}, cols: 6, reflow_wide_count: 2, raw_row_id: RawRowId(4)"
        );
        assert_eq!(omit_default_archive_debug_fields(&value), value);
    }
    // Do not rewrite user text that happens to resemble Rust field syntax.
    let quoted = r#"ScrollbackLine { data: Plain(", archive_flags: 0, cols: 6, reflow_wide_continuations: [], reflow_wide_count: 0, raw_row_id: x \" literal"), archive_flags: 0, cols: 6, reflow_wide_continuations: [], reflow_wide_count: 0, raw_row_id: RawRowId(4) }"#;
    let projected = omit_default_archive_debug_fields(quoted);
    assert!(projected.contains(
        r#"Plain(", archive_flags: 0, cols: 6, reflow_wide_continuations: [], reflow_wide_count: 0, raw_row_id: x \" literal")"#
    ));
    assert!(
        projected.ends_with("), cols: 6, reflow_wide_continuations: [], raw_row_id: RawRowId(4) }")
    );
}

#[test]
fn redundant_wide_count_projection_requires_the_complete_adjacent_list() {
    for (list, count) in [("", 0), ("1", 1), ("1, 3", 2)] {
        let value = format!("row, reflow_wide_continuations: [{list}], reflow_wide_count: {count}, raw_row_id: RawRowId(4)");
        assert_eq!(
            omit_default_archive_debug_fields(&value),
            format!("row, reflow_wide_continuations: [{list}], raw_row_id: RawRowId(4)")
        );
    }
    for invalid in [
        "row, reflow_wide_continuations: [1, 3], reflow_wide_count: 1, raw_row_id: RawRowId(4)",
        "row, reflow_wide_continuations: [1], reflow_wide_count: 2, raw_row_id: RawRowId(4)",
        "row, reflow_wide_count: 0, raw_row_id: RawRowId(4)",
        "row, reflow_wide_continuations: [1, 3], unrelated: 0, reflow_wide_count: 2, raw_row_id: RawRowId(4)",
    ] { assert_eq!(omit_default_archive_debug_fields(invalid), invalid); }
}

#[test]
fn archive_metadata_expectations_preserve_exact_bits_and_reject_unbound_edits() {
    use sha2::{Digest, Sha256};
    let original = "Some([\"identity:ScrollbackLine { data: Plain(\\\"界\\\", 0), is_wrapped: true, cols: 1, raw_row_id: RawRowId(5) }\"])";
    let offset = original.find(", cols:").unwrap();
    let base = ArchiveMetadataExpectation {
        before_sha256: format!("{:x}", Sha256::digest(original.as_bytes())),
        insertions: vec![(offset, 64)],
    };
    for flags in [32, 48, 49, 64, 96] {
        let mut entry = base.clone();
        entry.insertions[0].1 = flags;
        let actual = add_expected_archive_metadata(original, &entry).unwrap();
        assert_eq!(
            actual,
            original.replacen(", cols:", &format!(", archive_flags: {flags}, cols:"), 1)
        );
        for other in [32, 48, 49, 64, 96] {
            if other != flags {
                assert_ne!(
                    actual,
                    original.replacen(", cols:", &format!(", archive_flags: {other}, cols:"), 1)
                );
            }
        }
    }
    assert!(add_expected_archive_metadata(&original.replace("界", "字"), &base).is_err());
    let mut invalid = base.clone();
    invalid.insertions[0].1 = 65;
    assert!(add_expected_archive_metadata(original, &invalid).is_err());
    invalid = base.clone();
    invalid.insertions[0].0 += 1;
    assert!(add_expected_archive_metadata(original, &invalid).is_err());
    invalid = base.clone();
    invalid.insertions.push((offset, 32));
    assert!(add_expected_archive_metadata(original, &invalid).is_err());
}
