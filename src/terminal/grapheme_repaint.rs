//! A glyph can grow or shrink as its following code points arrive.
//! Let the engine checkpoint the actual destination: finish a deferred
//! wrap first, then retire only the wide pair this write will displace.
use super::{NativeRichState, TerminalState};
use jterm_engine::{
    native_graphemes::{Admission, FeedReport},
    native_terminal::{NativeEffect, NativeTerminal, NativeTerminalHost},
    parser::{PendingKind, StringKind},
};
use unicode_width::UnicodeWidthChar;

impl TerminalState {
    pub(super) fn feed_rich_text(
        &mut self,
        bytes: &[u8],
        start: Option<u64>,
        rich: &mut NativeRichState,
    ) -> FeedReport {
        // A one-byte read can only finish a scalar at the current cursor.
        // Leave ASCII following interrupted UTF-8 to the normal path: its
        // replacement glyph may move the cursor before a keycap base.
        if let [byte] = bytes {
            let screen = &self.vt.screen;
            let candidate = matches!(byte, 0x80..=0xbf) || keycap_base(char::from(*byte));
            if !candidate
                || (!screen.pending_wrap
                    && !screen
                        .grid
                        .get(screen.cursor_row, screen.cursor_col)
                        .flags
                        .wide()
                    && (!byte.is_ascii() || self.vt.parser.retained_bytes() == 0))
            {
                return NativeTerminal::feed_ember_graphemes(
                    self,
                    bytes,
                    start,
                    &mut rich.input,
                    &mut rich.scope,
                );
            }
        }
        let mut total = FeedReport::default();
        let mut from = 0;
        let mut feed = |term: &mut Self, rich: &mut NativeRichState, end: usize| {
            if end == from {
                return false;
            }
            let report = NativeTerminal::feed_ember_graphemes(
                term,
                &bytes[from..end],
                start.map(|base| base + from as u64),
                &mut rich.input,
                &mut rich.scope,
            );
            from = end;
            total.unsupported += report.unsupported;
            total.needs_placement += report.needs_placement;
            total.scope_exhausted = report.scope_exhausted;
            report.scope_exhausted
        };

        // Only the scanner can certify a printable head. Stop immediately
        // before its last byte so any preceding controls, invalid UTF-8 and
        // cursor motion have already taken effect. No input byte is replayed.
        let mut skip = 0;
        if !bytes.is_ascii() {
            if self.vt.parser.pending_kind() == PendingKind::None
                && self.vt.parser.retained_bytes() == 0
            {
                if bytes.starts_with(b"\x1b") {
                    skip = control_string_prefix(bytes, None);
                } else if self.forward_text_on_clear_cells(bytes) {
                    feed(self, rich, bytes.len());
                    return total;
                }
            } else if let Some((end, ch)) = self.pending_head(bytes) {
                if may_change_width(rich, ch, &bytes[end + 1..]) {
                    if end > 0 && feed(self, rich, end) {
                        return total;
                    }
                    self.prepare_wide_repaint(rich, ch);
                }
            }
            let mut offset = skip;
            'scan: for chunk in bytes[skip..].utf8_chunks() {
                for (i, ch) in chunk.valid().char_indices() {
                    let at = offset + i;
                    if at < skip {
                        continue;
                    }
                    if ch.is_ascii() {
                        // A keycap grows only with VS16 (EF B8 8F). Avoid
                        // splitting runs of ordinary numbers or CSI parameters.
                        if keycap_base(ch)
                            && bytes.get(at + 1) == Some(&0xef)
                            && self.prepare_keycap(rich, &bytes[..at], ch, &mut feed)
                        {
                            return total;
                        }
                        continue;
                    }
                    if !may_change_width(rich, ch, &bytes[at + ch.len_utf8()..]) {
                        continue;
                    }
                    let end = at + ch.len_utf8() - 1;
                    if end > 0 && feed(self, rich, end) {
                        return total;
                    }
                    if let PendingKind::String(kind) = self.vt.parser.pending_kind() {
                        // The prefix ends in a UTF-8 byte, so a preceding
                        // split ESC can no longer affect this payload.
                        skip = end + control_string_prefix(&bytes[end..], Some(kind));
                        if skip == bytes.len() {
                            break 'scan;
                        }
                    } else {
                        self.prepare_wide_repaint(rich, ch);
                    }
                }
                offset += chunk.valid().len() + chunk.invalid().len();
            }
        }
        // VS16 can start in the next read. For pure ASCII only the last
        // byte needs consideration, even for a screen full of numbers.
        if let Some((&last, prefix)) = bytes.split_last() {
            let ch = char::from(last);
            if skip < bytes.len()
                && keycap_base(ch)
                && self.prepare_keycap(rich, prefix, ch, &mut feed)
            {
                return total;
            }
        }
        feed(self, rich, bytes.len());
        total
    }

    /// Straight-line output cannot revisit a cell it has just written.
    /// Check the remaining grid only for large reads and cap that work
    /// in proportion to the input, even on a very large terminal.
    fn forward_text_on_clear_cells(&self, bytes: &[u8]) -> bool {
        let screen = &self.vt.screen;
        let grid = &screen.grid;
        if bytes.len() < 128
            || screen.insert_mode
            || screen.pending_wrap
            || screen.scroll_region_top != 0
            || screen.scroll_region_bottom + 1 != grid.rows()
            || !self.vt.protocol.modes().contains(&7)
            || self.vt.protocol.modes().contains(&69)
            || (grid.rows() - screen.cursor_row) * grid.cols() > bytes.len().saturating_mul(2)
        {
            return false;
        }
        let Ok(text) = std::str::from_utf8(bytes) else {
            return false;
        };
        // A soft wrap would need a checkpoint on the next row. Byte
        // length bounds display width even for a growing cluster.
        let mut room = grid.cols() - screen.cursor_col;
        for line in text.split("\r\n") {
            if line.len() > room || line.contains(char::is_control) {
                return false;
            }
            room = grid.cols();
        }
        let mut start = screen.cursor_col;
        for row in screen.cursor_row..grid.rows() {
            let Some(cells) = grid.row_slice(row) else {
                return false;
            };
            if cells[start..]
                .iter()
                .any(|c| c.flags.wide() || c.flags.wide_continuation())
            {
                return false;
            }
            start = 0;
        }
        true
    }

    /// The engine observes Chat takeover once per printable ASCII run.
    /// Splitting one just before a digit can expose a transient cursor
    /// after scrolling. Leave runs that cannot hit a wide cell intact.
    fn prepare_keycap(
        &mut self,
        rich: &mut NativeRichState,
        prefix: &[u8],
        ch: char,
        feed: &mut impl FnMut(&mut Self, &mut NativeRichState, usize) -> bool,
    ) -> bool {
        let mut run = prefix
            .iter()
            .rposition(|b| !matches!(b, 0x20..=0x7e))
            .map_or(0, |at| at + 1);
        if feed(self, rich, run) {
            return true;
        }
        // A preceding ESC can start a control inside that ASCII suffix.
        // Let the VT parser consume it. After a printable byte inside a
        // string, the remaining printable bytes cannot end the string.
        while run < prefix.len() {
            // Within this printable suffix, parameters and intermediates
            // cannot end a CSI or ESC sequence. Feed them in one batch,
            // including when the parser is discarding an oversized control.
            let first_final = match self.vt.parser.pending_kind() {
                PendingKind::None => break,
                PendingKind::Csi => 0x40,
                PendingKind::Escape => 0x30,
                _ => 0x20,
            };
            let Some(offset) = prefix[run..].iter().position(|&b| b >= first_final) else {
                return false;
            };
            run += offset + 1;
            if feed(self, rich, run) {
                return true;
            }
            if matches!(
                self.vt.parser.pending_kind(),
                PendingKind::String(_) | PendingKind::DiscardApc
            ) {
                return false;
            }
        }
        let screen = &self.vt.screen;
        let (row, col) = (screen.cursor_row, screen.cursor_col);
        let count = prefix.len() - run;
        if self.vt.parser.retained_bytes() == 0 && !screen.pending_wrap {
            if count < screen.grid.cols() - col {
                if !screen.grid.get(row, col + count).flags.wide() {
                    return false;
                }
            } else if row == screen.scroll_region_bottom
                && !(col + count).is_multiple_of(screen.grid.cols())
            {
                // A freshly scrolled row has no pair to displace. At an
                // exact boundary the keycap itself will trigger the wrap.
                return false;
            }
        }
        if feed(self, rich, prefix.len()) {
            return true;
        }
        self.prepare_wide_repaint(rich, ch);
        false
    }

    /// Complete a UTF-8 prefix retained across PTY reads. Never snapshot a
    /// pending control string, which may own megabytes of opaque data.
    fn pending_head(&self, bytes: &[u8]) -> Option<(usize, char)> {
        let parser = &self.vt.parser;
        if parser.pending_kind() != PendingKind::None || parser.retained_bytes() == 0 {
            return None;
        }
        let carry = parser.snapshot();
        let len = usize::from(carry.utf8_len);
        let expected = usize::from(carry.utf8_expected);
        if len == 0 || len >= expected {
            return None;
        }
        let mut buf = carry.utf8_buf;
        buf[len..expected].copy_from_slice(bytes.get(..expected - len)?);
        let ch = std::str::from_utf8(&buf[..expected]).ok()?.chars().next()?;
        Some((expected - len - 1, ch))
    }

    fn wide_pair_at_cursor(&self) -> bool {
        let screen = &self.vt.screen;
        let (row, col) = (screen.cursor_row, screen.cursor_col);
        if col + 1 >= screen.grid.cols() {
            return false;
        }
        let left = screen.grid.get(row, col).flags;
        let right = screen.grid.get(row, col + 1).flags;
        left.wide() && !left.wide_continuation() && right.wide_continuation() && !right.wide()
    }

    fn prepare_wide_repaint(&mut self, rich: &mut NativeRichState, ch: char) {
        let screen = &self.vt.screen;
        let wrap = screen.pending_wrap;
        if screen.insert_mode
            || screen.grid.cols() < 2
            || (wrap && !self.vt.protocol.modes().contains(&7))
            || (!wrap && !self.wide_pair_at_cursor())
        {
            return;
        }
        let parser = &self.vt.parser;
        if parser.pending_kind() != PendingKind::None
            || parser.retained_bytes() != ch.len_utf8() - 1
        {
            return;
        }
        let carry = parser.snapshot();
        let mut buf = [0; 4];
        let bytes = ch.encode_utf8(&mut buf).as_bytes();
        let n = bytes.len() - 1;
        if usize::from(carry.utf8_len) != n
            || (n != 0 && usize::from(carry.utf8_expected) != bytes.len())
            || carry.utf8_buf[..n] != bytes[..n]
            || screen.translate_char(ch) != ch
            || ch.width()
                != Some(<Self as jterm_engine::ember_csi::EmberCsiHost>::graphic_width(ch))
            || !matches!(rich.input.admit(rich.scope, screen, ch), Admission::Scalar)
        {
            return;
        }
        // A combining suffix belongs on the previous row. Only an admitted
        // new scalar may consume this latch. Use the native wrap effect so
        // scrollback, command anchors and dirty rows follow the usual path.
        if wrap && self.vt.screen.take_pending_wrap(true) {
            self.native_effect(NativeEffect::Graphic(
                jterm_engine::graphic_write::GraphicStep::Wrap,
            ));
            if !self.wide_pair_at_cursor() {
                return;
            }
        }
        let screen = &mut self.vt.screen;
        let (row, col) = (screen.cursor_row, screen.cursor_col);
        let id = screen.grid.row_id(row);
        let blank = screen.create_blank_cell();
        // erase_cells expands the head to its own continuation. The actual
        // print still owns cursor, wrap, redraw and OSC 133 output effects.
        screen.grid.erase_cells(row, col..col + 1, blank);
        self.invalidate_finished_output_spans(&[(id, col, col + 2)]);
    }
}

/// Count only payloads that cannot print. Start at a known ground state
/// or inside a string just confirmed by the parser. Any other control
/// (including cancellation and ESC restart) ends this shortcut. The
/// original bytes, terminators and all, still go to the native scanner.
fn control_string_prefix(input: &[u8], carried: Option<StringKind>) -> usize {
    let mut rest = input;
    let mut active = carried;
    loop {
        let osc = match active.take() {
            Some(kind) => kind == StringKind::Osc,
            None => {
                let [0x1b, kind @ (b']' | b'P' | b'X' | b'^' | b'_'), tail @ ..] = rest else {
                    break;
                };
                rest = tail;
                *kind == b']'
            }
        };
        let Some(end) = rest.iter().position(|b| *b < 0x20) else {
            return input.len();
        };
        rest = &rest[end..];
        rest = match rest {
            [7, tail @ ..] if osc => tail,
            [0x1b, b'\\', tail @ ..] => tail,
            _ => break,
        };
    }
    input.len() - rest.len()
}

fn may_change_width(rich: &mut NativeRichState, ch: char, after: &[u8]) -> bool {
    match ch.width() {
        Some(1) => rich.input.presentation_can_change(ch, 1),
        // Only VS15 can narrow an initially wide character. Its first
        // byte may arrive in the following read.
        Some(2) if matches!(after.first(), None | Some(0xef)) => {
            rich.input.presentation_can_change(ch, 2)
        }
        _ => false,
    }
}

fn keycap_base(ch: char) -> bool {
    matches!(ch, '#' | '*' | '0'..='9')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terminal(text: &str) -> TerminalState {
        let mut term = TerminalState::new_native_session(32, 4);
        assert!(term.enable_native_grapheme_model());
        term.process_input(text.as_bytes());
        term
    }

    fn line(term: &TerminalState) -> String {
        term.extract_absolute_text_range((0, 0), (0, 31), 1024)
            .unwrap()
            .text
    }

    #[test]
    fn control_strings_stop_at_the_first_possible_print_or_restart() {
        let headers = concat!(
            "\x1b]2;🇨🇳✈️\x07",
            "\x1bP✈️\x1b\\",
            "\x1bX✈️\x1b\\",
            "\x1b^✈️\x1b\\",
            "\x1b_✈️\x1b\\",
            "\x1b]2;changed\x1b\\",
        );
        let batch = format!("{headers}*️⃣");
        assert_eq!(control_string_prefix(batch.as_bytes(), None), headers.len());
        for split in 0..=batch.len() {
            let mut term = terminal("界!\r");
            let (first, second) = batch.as_bytes().split_at(split);
            term.process_input(first);
            term.process_input(second);
            assert_eq!(term.titles.window_title, "changed", "split {split}");
            assert_eq!(line(&term), "*️⃣!", "split {split}");
            assert_eq!(term.native_grapheme_report(), Some((0, 0)));
        }
        for end in ["\x18", "\x1a", "\x1b[1G"] {
            let mut term = terminal("界!\r");
            term.process_input(format!("\x1b]2;✈️{end}🇨🇳").as_bytes());
            assert_eq!(line(&term), "🇨🇳!");
            assert_eq!(term.native_grapheme_report(), Some((0, 0)));
        }
    }

    #[test]
    fn streaming_text_keeps_scrollback_and_a_following_redraw_exact() {
        let input = "🇨🇳/✈️/1️⃣/中文\r\n".repeat(12);
        let mut batch = terminal("");
        let mut split = terminal("");
        assert!(batch.forward_text_on_clear_cells(input.as_bytes()));
        batch.process_input(input.as_bytes());
        for byte in input.as_bytes() {
            split.process_input(std::slice::from_ref(byte));
        }
        for term in [&mut batch, &mut split] {
            term.process_input("界:47\r✈️:58".as_bytes());
            assert_eq!(term.native_grapheme_report(), Some((0, 0)));
        }
        assert_eq!(batch.scrollback_len(), split.scrollback_len());
        assert_eq!(batch.get_cursor_pos(), split.get_cursor_pos());
        let last = batch.scrollback_len() + 3;
        let extract = |term: &TerminalState| {
            term.extract_absolute_text_range((0, 0), (last, 31), 4096)
                .unwrap()
                .text
        };
        assert_eq!(extract(&batch), extract(&split));
        assert!(extract(&batch).ends_with("✈️:58"));
    }

    #[test]
    fn streaming_shortcut_rejects_motion_and_preexisting_wide_cells() {
        let filler = "✈️\r\n".repeat(16);
        for prefix in ["\r", "\n", "\x08", "\x1b[H", "\u{9b}", "\x7f"] {
            let input = format!("{prefix}{filler}");
            assert!(!terminal("").forward_text_on_clear_cells(input.as_bytes()));
        }
        for setup in [
            "界\r",
            "\x1b[2;1H界\x1b[H",
            "\x1b[4h",
            "\x1b[2;4r",
            "\x1b[?7l",
        ] {
            assert!(
                !terminal(setup).forward_text_on_clear_cells(filler.as_bytes()),
                "{setup:?}"
            );
        }
        let mut term = terminal("\x1b[2;1H界:47\x1b[H");
        let planes = "✈️".repeat(32);
        term.process_input(format!("next\r\n🇨🇳:58\r\n{planes}").as_bytes());
        assert_eq!(
            term.extract_absolute_text_range((1, 0), (1, 31), 256)
                .unwrap()
                .text,
            "🇨🇳:58"
        );
        assert_eq!(
            term.extract_absolute_text_range((2, 0), (3, 31), 512)
                .unwrap()
                .text,
            planes
        );
        assert_eq!(term.native_grapheme_report(), Some((0, 0)));
    }

    #[test]
    fn first_cluster_after_a_deferred_wrap_can_grow_or_shrink() {
        for (glyph, width) in [
            ("✈️", 2),
            ("🇨🇳", 2),
            ("1️⃣", 2),
            ("☝🏽", 2),
            ("क्ष", 2),
            ("☕\u{fe0e}", 1),
        ] {
            let text = format!("ABCD{glyph}!");
            for split in 0..=text.len() {
                let mut term = TerminalState::new_native_session(4, 2);
                assert!(term.enable_native_grapheme_model());
                let (a, b) = text.as_bytes().split_at(split);
                term.process_input(a);
                term.process_input(b);
                assert_eq!(
                    term.native_grapheme_report(),
                    Some((0, 0)),
                    "{glyph} at {split}"
                );
                assert_eq!(term.get_cursor_pos(), (1, width + 1));
                assert_eq!(
                    term.extract_absolute_text_range((0, 0), (1, 3), 128)
                        .unwrap()
                        .text,
                    text
                );
            }
        }
    }

    #[test]
    fn wrap_at_the_bottom_scrolls_once_and_never_splits_a_suffix() {
        let mut term = TerminalState::new_native_session(4, 2);
        assert!(term.enable_native_grapheme_model());
        term.process_input("top\r\nABCD\u{301}1️⃣!".as_bytes());
        assert_eq!(term.scrollback_len(), 1);
        assert_eq!(term.get_cursor_pos(), (1, 3));
        assert_eq!(term.native_grapheme_report(), Some((0, 0)));
        assert_eq!(
            term.extract_absolute_text_range((1, 0), (2, 3), 128)
                .unwrap()
                .text,
            "ABCD\u{301}1️⃣!"
        );
    }

    #[test]
    fn string_payloads_cannot_erase_a_wide_glyph_or_hide_the_following_print() {
        let controls = concat!(
            "\x1b]2;✈️🇨🇳\x07",
            "\x1bP✈️🇨🇳\x1b\\",
            "\x1b_✈️🇨🇳\x1b\\",
            "\x1b^✈️🇨🇳\x1b\\",
        );
        for size in [1, 3, controls.len()] {
            let mut term = terminal("界!\r");
            for chunk in controls.as_bytes().chunks(size) {
                term.process_input(chunk);
                assert_eq!(term.get_cursor_pos(), (0, 0));
                assert_eq!(line(&term), "界!");
            }
            term.process_input("\x1b]2;✈️🇨🇳\x07🇨🇳".as_bytes());
            assert_eq!(line(&term), "🇨🇳!");
            assert_eq!(term.get_cursor_pos(), (0, 2));
            assert_eq!(term.native_grapheme_report(), Some((0, 0)));
        }
    }

    #[test]
    fn a_number_wrapping_at_the_scroll_margin_does_not_trigger_chat_takeover() {
        for prefix in ["", "\x1b[0m", "\x1b]2;title\x07", "\x1b]2;title\x1b\\"] {
            let mut term = TerminalState::new_native_session(10, 3);
            assert!(term.enable_native_grapheme_model());
            term.process_batch(
                b"\x1b[2;3r\x1b]133;A\x07$ \x1b]133;B\x07echo\x1b[3;5H\x1b]133;C\x07",
            );
            term.process_batch(format!("{prefix}xxxxxxxxx1").as_bytes());
            assert_eq!(term.get_cursor_pos(), (2, 4));
            assert!(!term.chat_native_takeover(), "{prefix:?}");
        }
    }

    #[test]
    fn long_parameters_are_not_printable_keycaps() {
        for intro in ["\x1b[", "\x1b[1;?"] {
            let mut term = terminal("界!\r");
            let params = format!("{intro}{}", "1".repeat(4096));
            term.process_input(params.as_bytes());
            assert_eq!(line(&term), "界!");
            assert_eq!(term.get_cursor_pos(), (0, 0));
            term.process_input("m1️⃣".as_bytes());
            assert_eq!(line(&term), "1️⃣!");
            assert_eq!(term.native_grapheme_report(), Some((0, 0)));
        }
    }

    #[test]
    fn keycaps_repaint_an_existing_pair_even_when_split_after_ascii() {
        for glyph in ["1️⃣", "#️⃣", "*️⃣"] {
            let input = format!("\r{glyph}:58");
            for split in 0..=input.len() {
                let mut term = terminal("界:47");
                let (first, second) = input.as_bytes().split_at(split);
                term.process_input(first);
                term.process_input(second);
                assert_eq!(line(&term), format!("{glyph}:58"), "split {split}");
                assert_eq!(term.get_cursor_pos(), (0, 5));
                assert_eq!(term.native_grapheme_report(), Some((0, 0)));
            }
        }
    }

    #[test]
    fn flag_extension_must_not_displace_a_separate_wide_neighbor() {
        let term = terminal(" 界!\r🇨🇳");
        assert_eq!(line(&term), "🇨界!");
        assert_eq!(term.native_grapheme_report(), Some((0, 1)));
    }

    #[test]
    fn repaint_preserves_command_offsets_styles_and_unrelated_text_at_every_cut() {
        let bytes = concat!(
            "\x1b]133;A\x07\x1b]133;C;id=paint\x07",
            "\x1b[1m✈️🇨🇳\x1b[0m\x1b]133;D;0;id=paint\x07",
        )
        .as_bytes();
        for split in 0..=bytes.len() {
            let mut term = terminal("界界!\r");
            term.process_input(&bytes[..split]);
            term.process_input(&bytes[split..]);
            assert_eq!(line(&term), "✈️🇨🇳!", "split {split}");
            assert_eq!(term.get_cursor_pos(), (0, 4));
            assert_eq!(term.native_grapheme_report(), Some((0, 0)));
            let record = term.command_record("paint").unwrap();
            let captured = record.captured_output.as_ref().unwrap();
            assert_eq!(captured.text, "✈️🇨🇳");
            let styles = record.captured_annotations.as_ref().unwrap();
            assert!(styles.valid_for(&captured.text));
            assert_eq!(styles.spans[0].bytes, 0..captured.text.len());
            assert!(styles.spans[0].style.flags.bold());
        }
    }
}
