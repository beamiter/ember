//! The native engine checkpoints a narrow head that may grow into its
//! neighbour. When that head replaces a wide glyph, the old continuation
//! belongs to the displaced glyph and will be blanked by the first write.
//! Retire just that pair before the engine checks for a free neighbour.
use super::{NativeRichState, TerminalState};
use jterm_engine::{
    native_graphemes::{Admission, FeedReport},
    native_terminal::NativeTerminal,
    parser::PendingKind,
};
use unicode_width::UnicodeWidthChar;

impl TerminalState {
    pub(super) fn feed_rich_text(
        &mut self,
        bytes: &[u8],
        start: Option<u64>,
        rich: &mut NativeRichState,
    ) -> FeedReport {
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
        if !bytes.is_ascii() {
            if let Some((end, ch)) = self.pending_head(bytes) {
                if may_grow(rich, ch) {
                    if end > 0 && feed(self, rich, end) {
                        return total;
                    }
                    self.prepare_wide_repaint(rich, ch);
                }
            }
            let mut offset = 0;
            let mut in_string = false;
            for chunk in bytes.utf8_chunks() {
                for (i, ch) in chunk.valid().char_indices() {
                    // Once the scanner has consumed a non-ASCII prefix as
                    // string data, printable bytes cannot leave that string.
                    // Resume checking at the first possible control boundary.
                    if in_string {
                        in_string = !ch.is_ascii_control();
                        continue;
                    }
                    let at = offset + i;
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
                    if !may_grow(rich, ch) {
                        continue;
                    }
                    let end = at + ch.len_utf8() - 1;
                    if end > 0 && feed(self, rich, end) {
                        return total;
                    }
                    in_string = matches!(self.vt.parser.pending_kind(), PendingKind::String(_));
                    if !in_string {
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
            if keycap_base(ch) && self.prepare_keycap(rich, prefix, ch, &mut feed) {
                return total;
            }
        }
        feed(self, rich, bytes.len());
        total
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
            } else if row == screen.scroll_region_bottom {
                // The next glyph reaches a fresh row, or stays at the last
                // column if autowrap is disabled. Neither can hold a pair.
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

    fn prepare_wide_repaint(&mut self, rich: &mut NativeRichState, ch: char) {
        let screen = &mut self.vt.screen;
        let (row, col) = (screen.cursor_row, screen.cursor_col);
        if screen.insert_mode || screen.pending_wrap || col + 1 >= screen.grid.cols() {
            return;
        }
        let left = screen.grid.get(row, col).flags;
        let right = screen.grid.get(row, col + 1).flags;
        if !left.wide() || left.wide_continuation() || !right.wide_continuation() || right.wide() {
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
            || !matches!(rich.input.admit(rich.scope, screen, ch), Admission::Scalar)
        {
            return;
        }
        let id = screen.grid.row_id(row);
        let blank = screen.create_blank_cell();
        // erase_cells expands the head to its own continuation. The actual
        // print still owns cursor, wrap, redraw and OSC 133 output effects.
        screen.grid.erase_cells(row, col..col + 1, blank);
        self.invalidate_finished_output_spans(&[(id, col, col + 2)]);
    }
}

fn may_grow(rich: &mut NativeRichState, ch: char) -> bool {
    ch.width() == Some(1) && rich.input.presentation_can_change(ch, 1)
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
