//! Read the original text of a Find hit without changing the selection,
//! scroll position, prompt or query. A physical row remains one line even
//! when the presentation wraps or collapses its contents.

use super::{Literal, SearchEngine, SearchRow, SearchState, TerminalState, WordEdges};
use jterm_core::terminal_find::{
    FindCopy, SourceCursor, CAPPED, MAX_SEARCH_MATCHES, PARTIAL, STALE,
};
use std::ops::Range;

impl SearchState {
    /// Check the exact source before decoding. A live overwrite can reuse
    /// both an absolute row and its row ID.
    pub fn can_copy_find(
        &self,
        terminal: &TerminalState,
        session_idx: usize,
        session_id: &str,
    ) -> bool {
        self.is_open
            && !self.copy_needs_edit
            && self.number_draft.is_none()
            && terminal.projection_unavailable().is_none()
            && self.results_alternate == terminal.is_alt_buffer()
            && self.results_current(terminal, session_idx, session_id)
            && self.current_match_anchor.is_some_and(|(id, hit)| {
                self.current_match() == Some(hit)
                    && terminal
                        .buffer_anchor_to_absolute(hit.anchor())
                        .and_then(|(absolute, _)| terminal.raw_row_id_at_absolute(absolute))
                        == Some(id)
            })
    }

    /// Changing the query, source or selection must retire any button
    /// pressed on an earlier frame. Scrolling alone preserves its identity.
    pub fn copy_control_identity(&self) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut identity = DefaultHasher::new();
        (
            "terminal-find-copy",
            self.results_session_id.as_deref(),
            self.results_session_idx,
            self.results_grid_version,
            self.results_source.map(|v| (v.epoch, v.revision)),
            self.results_alternate,
            self.query.as_str(),
            (self.use_regex, self.case_sensitive, self.whole_word),
            self.current_match(),
        )
            .hash(&mut identity);
        identity.finish()
    }

    pub fn copy_edit_error(&self) -> Option<&'static str> {
        self.copy_needs_edit
            .then_some("Query was shortened or filtered. Edit it before copying.")
    }

    pub fn batch_copy_error(&self) -> Option<&'static str> {
        if self.matches.len() >= MAX_SEARCH_MATCHES {
            Some(CAPPED)
        } else if self.results_truncated {
            Some(PARTIAL)
        } else {
            None
        }
    }

    /// Return a complete clipboard payload or fail without exposing a
    /// prefix. Group hits by physical row, verify the original occurrences
    /// with the same matcher and reuse decoding storage across groups.
    pub fn copy_find_text(
        &self,
        terminal: &TerminalState,
        session_idx: usize,
        session_id: &str,
        part: FindCopy,
    ) -> Result<String, &'static str> {
        if let Some(reason) = self.copy_edit_error() {
            return Err(reason);
        }
        if !self.can_copy_find(terminal, session_idx, session_id) {
            return Err(STALE);
        }
        let selected = self.current_match().ok_or(STALE)?;
        let hits = if part.batch() {
            if let Some(reason) = self.batch_copy_error() {
                return Err(reason);
            }
            self.matches.as_slice()
        } else {
            std::slice::from_ref(&selected)
        };
        let regex = if self.use_regex || !self.case_sensitive {
            let cache = self
                .regex_cache
                .as_ref()
                .filter(|c| c.query == self.query && c.mode == self.mode())
                .ok_or(STALE)?;
            Some(cache.compiled.as_ref().map_err(|_| STALE)?)
        } else {
            None
        };
        let literal = (!self.use_regex).then(|| Literal::new(&self.query, regex, self.whole_word));
        let mut output = String::new();
        let mut verified = Vec::new();
        let mut scratch = SearchRow::default();
        let mut adjacent = SearchRow::default();
        for group in hits.chunk_by(|a, b| a.line_id == b.line_id) {
            let hit = group[0];
            let (absolute, _) = terminal
                .buffer_anchor_to_absolute(hit.anchor())
                .ok_or(STALE)?;
            let width = scratch.load_source(terminal, absolute).ok_or(STALE)?;
            let edges = if self.whole_word {
                WordEdges::for_copy(terminal, absolute, width, &mut adjacent)
            } else {
                WordEdges::default()
            };
            verified.clear();
            let columns = Some(scratch.columns.as_slice());
            if let Some(literal) = &literal {
                SearchEngine::append_literal_matches(
                    &mut verified,
                    hit.line_id,
                    &scratch.text,
                    columns,
                    width,
                    literal,
                    edges,
                );
            } else {
                SearchEngine::append_regex_matches(
                    &mut verified,
                    hit.line_id,
                    &scratch.text,
                    columns,
                    width,
                    regex.ok_or(STALE)?,
                    edges,
                );
            }
            if (part.batch() && verified != group) || (!part.batch() && !verified.contains(&hit)) {
                return Err(STALE);
            }
            let mut cursor = SourceCursor::new(&scratch.text);
            let fragments = if part == FindCopy::Matches {
                group
            } else {
                &group[..1]
            };
            for found in fragments {
                let (start, text) = if matches!(part, FindCopy::Match | FindCopy::Matches) {
                    let span = scratch
                        .scalar_span(found.col_start..found.col_end, width)
                        .ok_or(STALE)?;
                    (span.start, cursor.fragment(span).ok_or(STALE)?)
                } else {
                    (0, scratch.text.as_str())
                };
                part.append(&mut output, text, || {
                    scratch.certified_glyphs(terminal, absolute, width, start, text)
                })?;
            }
        }
        Ok(output)
    }
}

impl<'a> WordEdges<'a> {
    /// Ordinary Find already knows the first scalar on the next row from
    /// its backwards scan. Copy checks just the groups containing hits.
    fn for_copy(
        terminal: &'a TerminalState,
        row: usize,
        width: usize,
        next: &mut SearchRow,
    ) -> Self {
        let next_is_word = Self::wrap_width(terminal, row) == Some(width)
            && next.load_source(terminal, row + 1).is_some()
            && next
                .text
                .chars()
                .next()
                .is_some_and(crate::search_replace::is_word_char);
        let previous = row
            .checked_sub(1)
            .filter(|&r| r >= terminal.scrollback.len() || !terminal.is_alt_buffer())
            .map(|r| (terminal, r));
        Self {
            previous,
            next_is_word,
        }
    }
}

impl SearchRow {
    fn load_source(&mut self, terminal: &TerminalState, absolute: usize) -> Option<usize> {
        if let Some(line) = terminal.scrollback.get(absolute) {
            return (!terminal.is_alt_buffer())
                .then(|| self.load_history(line, terminal.native_grapheme_model_enabled()));
        }
        let row = absolute.checked_sub(terminal.scrollback.len())?;
        let cells = terminal.vt.screen.grid.row_slice(row)?;
        Some(self.load_live(terminal, row, cells))
    }

    fn scalar_span(&self, columns: Range<usize>, width: usize) -> Option<Range<usize>> {
        let start = self.columns.partition_point(|&c| c < columns.start);
        let end = self.columns.partition_point(|&c| c < columns.end);
        (start < end
            && self.columns.get(start) == Some(&columns.start)
            && self.columns.get(end).copied().unwrap_or(width) == columns.end)
            .then_some(start..end)
    }

    /// The copied scalar range always begins and ends on cell boundaries.
    /// Only annotations on those cells can authorize invisible glyph parts.
    fn certified_glyphs(
        &self,
        terminal: &TerminalState,
        absolute: usize,
        width: usize,
        start: usize,
        text: &str,
    ) -> bool {
        let mut previous = None;
        let mut cursor = SourceCursor::new(text);
        for (index, ch) in text.chars().enumerate() {
            if !matches!(ch, '\u{200d}' | '\u{fe0e}' | '\u{fe0f}') {
                continue;
            }
            let Some(&head) = self.columns.get(start + index) else {
                return false;
            };
            if previous == Some(head) {
                continue;
            }
            let Some(cluster) = terminal.native_cluster_at(absolute, head) else {
                return false;
            };
            let first = self.columns.partition_point(|&c| c < head);
            let next = self.columns.partition_point(|&c| c <= head);
            if first < start || cursor.fragment(first - start..next - start) != Some(cluster) {
                return false;
            }
            let cells = self
                .columns
                .get(next)
                .copied()
                .unwrap_or(width)
                .saturating_sub(head);
            if !certified_cluster(cluster, cells) {
                return false;
            }
            previous = Some(head);
        }
        true
    }
}

fn certified_cluster(cluster: &str, cells: usize) -> bool {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

    if cluster.len() > 64 || cluster.graphemes(true).count() != 1 || cluster.width() != cells {
        return false;
    }
    let mut chars = cluster.chars();
    let Some(base) = chars.next() else {
        return false;
    };
    if cluster.contains('\u{200d}') {
        return cells == 2
            && base != '\u{200d}'
            && !cluster.ends_with('\u{200d}')
            && !cluster.contains(['\u{fe0e}', '\u{fe0f}'])
            && cluster.replace('\u{200d}', "").width() > 2;
    }
    match (chars.next(), chars.next(), chars.next()) {
        (Some('\u{fe0f}'), None, None) => cells == 2 && base.width() == Some(1),
        (Some('\u{fe0e}'), None, None) => cells == 1 && base.width() == Some(2),
        (Some('\u{fe0f}'), Some('\u{20e3}'), None) => {
            cells == 2 && matches!(base, '0'..='9' | '#' | '*')
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::FindStep;
    use jterm_core::terminal_find::{FindCopy::*, UNSAFE};

    fn find(terminal: &TerminalState, query: &str) -> SearchState {
        let mut state = SearchState::new();
        state.open();
        state.set_query(query);
        state.refresh_for_terminal(terminal, 2, "pane", 0);
        state
    }

    #[test]
    fn find_copy_keeps_original_case_order_and_overlaps_across_scrollback() {
        let mut terminal = TerminalState::new(32, 2);
        terminal.process_batch("aaA\r\n跳 aa\r\nAaA\r\nother".as_bytes());
        let mut state = find(&terminal, "aa");
        assert_eq!(state.matches.len(), 5);
        assert!(state
            .navigate_to(&terminal, 2, "pane", 0, FindStep::Number(4))
            .is_some());
        for (part, expected) in [
            (Match, "Aa"),
            (Line, "AaA"),
            (Rows, "aaA\n跳 aa\nAaA"),
            (Matches, "aa\naA\naa\nAa\naA"),
        ] {
            assert_eq!(
                state.copy_find_text(&terminal, 2, "pane", part).unwrap(),
                expected
            );
        }
        assert_eq!(state.current_match_index, 3);
    }

    #[test]
    fn find_copy_uses_the_complete_annotated_glyph_and_printed_width() {
        let mut terminal = TerminalState::new(36, 1);
        assert!(terminal.enable_native_grapheme_model());
        let text = "e\u{301}👩🏽‍💻❤\u{fe0f}1\u{fe0f}\u{20e3}界";
        terminal.process_batch(text.as_bytes());
        for archived in [false, true] {
            if archived {
                terminal.process_batch(b"\r\n");
            }
            for (query, expected) in [
                ("\u{301}", "e\u{301}"),
                ("🏽", "👩🏽‍💻"),
                ("❤", "❤\u{fe0f}"),
                ("1", "1\u{fe0f}\u{20e3}"),
                ("界", "界"),
            ] {
                let state = find(&terminal, query);
                assert_eq!(
                    state.copy_find_text(&terminal, 2, "pane", Match).as_deref(),
                    Ok(expected),
                    "{query} archived {archived}"
                );
                assert_eq!(
                    state.copy_find_text(&terminal, 2, "pane", Line).as_deref(),
                    Ok(text)
                );
            }
            let mut state = find(&terminal, ".");
            state.use_regex = true;
            state.refresh_for_terminal(&terminal, 2, "pane", 0);
            assert_eq!(
                state
                    .copy_find_text(&terminal, 2, "pane", Matches)
                    .as_deref(),
                Ok("e\u{301}\n👩🏽‍💻\n❤\u{fe0f}\n1\u{fe0f}\u{20e3}\n界")
            );
        }
    }

    #[test]
    fn find_copy_rechecks_session_mode_row_and_grid_source() {
        let mut terminal = TerminalState::new(16, 3);
        terminal.process_batch(b"hit\r\nhit");
        let mut state = find(&terminal, "hit");
        assert_eq!(state.copy_find_text(&terminal, 3, "pane", Line), Err(STALE));
        assert_eq!(
            state.copy_find_text(&terminal, 2, "other", Match),
            Err(STALE)
        );
        state.number_draft = Some("1".to_string());
        assert_eq!(
            state.copy_find_text(&terminal, 2, "pane", Matches),
            Err(STALE)
        );
        state.number_draft = None;
        state.case_sensitive = true;
        assert_eq!(state.copy_find_text(&terminal, 2, "pane", Rows), Err(STALE));
        state.case_sensitive = false;
        terminal.process_batch(b"\x1b[Hnew");
        assert_eq!(
            state.copy_find_text(&terminal, 2, "pane", Match),
            Err(STALE)
        );
        // Even a forged matching revision cannot make the unrelated
        // replacement text pass the original matcher.
        state.results_grid_version = Some(terminal.get_grid_version());
        state.results_source = Some(terminal.search_source_version());
        assert_eq!(
            state.copy_find_text(&terminal, 2, "pane", Match),
            Err(STALE)
        );
        terminal.process_batch(b"\x1b[?1049h\x1b[Hhit");
        assert_eq!(
            state.copy_find_text(&terminal, 2, "pane", Match),
            Err(STALE)
        );
    }

    #[test]
    fn find_copy_rejects_partial_or_unsafe_batches_without_losing_a_safe_hit() {
        let mut terminal = TerminalState::new(16, 3);
        terminal.process_batch("hit\r\nhit\u{fffd}".as_bytes());
        let mut state = find(&terminal, "hit");
        assert_eq!(
            state.copy_find_text(&terminal, 2, "pane", Rows),
            Err(UNSAFE)
        );
        assert_eq!(
            state
                .copy_find_text(&terminal, 2, "pane", Matches)
                .as_deref(),
            Ok("hit\nhit")
        );
        state.results_truncated = true;
        assert_eq!(
            state.copy_find_text(&terminal, 2, "pane", Matches),
            Err(PARTIAL)
        );
        assert_eq!(
            state.copy_find_text(&terminal, 2, "pane", Match).as_deref(),
            Ok("hit")
        );
        state.matches.resize(MAX_SEARCH_MATCHES, state.matches[1]);
        assert_eq!(
            state.copy_find_text(&terminal, 2, "pane", Rows),
            Err(CAPPED)
        );
        state.close();
        assert_eq!(state.copy_find_text(&terminal, 2, "pane", Line), Err(STALE));
    }

    #[test]
    fn find_copy_requires_an_explicit_edit_after_the_draft_is_filtered() {
        let mut terminal = TerminalState::new(16, 3);
        terminal.process_batch(b"hit\r\nword");
        let mut state = find(&terminal, "word");
        state.close();
        state.open();
        state.set_query("hi\nt");
        assert_eq!(state.query, "hit");
        state.refresh_for_terminal(&terminal, 2, "pane", 0);
        let reason = state.copy_edit_error().unwrap();
        assert_eq!(
            state.copy_find_text(&terminal, 2, "pane", Match),
            Err(reason)
        );
        state.history_prev();
        state.refresh_for_terminal(&terminal, 2, "pane", 0);
        assert_eq!(
            state.copy_find_text(&terminal, 2, "pane", Match).as_deref(),
            Ok("word")
        );
        state.history_next();
        state.refresh_for_terminal(&terminal, 2, "pane", 0);
        assert_eq!(
            state.copy_find_text(&terminal, 2, "pane", Match),
            Err(reason)
        );
        state.set_query("hi");
        state.refresh_for_terminal(&terminal, 2, "pane", 0);
        assert_eq!(
            state.copy_find_text(&terminal, 2, "pane", Match).as_deref(),
            Ok("hi")
        );
    }

    #[test]
    fn find_copy_checks_neighbors_across_wraps_without_joining_physical_rows() {
        for regex in [false, true] {
            let mut terminal = TerminalState::new(4, 3);
            terminal.process_batch(b"wordX\r\nword");
            let mut state = find(&terminal, "word");
            assert_eq!(
                state.copy_find_text(&terminal, 2, "pane", Rows).as_deref(),
                Ok("word\nword")
            );
            state.whole_word = true;
            state.use_regex = regex;
            state.refresh_for_terminal(&terminal, 2, "pane", 0);
            assert_eq!(
                state.copy_find_text(&terminal, 2, "pane", Rows).as_deref(),
                Ok("word")
            );
        }
    }
}
