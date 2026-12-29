use std::fmt;

const MATCH_LIMIT: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Occurrence {
    /// One-based source line and UTF-8 byte offsets within that line.
    pub line: usize,
    pub start: usize,
    pub end: usize,
}

#[derive(Default)]
pub(crate) struct SourceMatches {
    hits: Vec<Occurrence>,
    current: Option<usize>,
    truncated: bool,
}

fn is_word_char(c: char) -> bool {
    // Include superscript numbers in addition to the Unicode regex word class.
    c.is_alphanumeric() || c == '_' || (!c.is_ascii() && regex_syntax::is_word_character(c))
}

impl SourceMatches {
    #[allow(dead_code)]
    pub fn update(&mut self, source: &str, query: &str, match_case: bool) {
        self.update_with_options(source, query, match_case, false);
    }

    pub fn update_with_options(
        &mut self,
        source: &str,
        query: &str,
        match_case: bool,
        whole_word: bool,
    ) {
        let previous = self.active();
        self.hits.clear();
        self.clear_active();
        self.truncated = false;
        if query.is_empty() || query.contains('\n') {
            return;
        }
        let check_left = whole_word && query.chars().next().is_some_and(is_word_char);
        let check_right = whole_word && query.chars().next_back().is_some_and(is_word_char);
        let blocked = |text: &str, start: usize, end: usize| {
            check_left && text[..start].chars().next_back().is_some_and(is_word_char)
                || check_right && text[end..].chars().next().is_some_and(is_word_char)
        };
        let can_overlap = (check_left || check_right) && !query.chars().all(is_word_char);
        // Unbroken words cannot contain another valid start. Search ordinary
        // literals across the buffer and only count lines up to retained hits.
        if !can_overlap {
            let Ok(pattern) = regex::RegexBuilder::new(&regex::escape(query))
                .case_insensitive(!match_case)
                .build()
            else {
                return;
            };
            let (mut line, mut base, mut cursor) = (1, 0, 0);
            for hit in pattern.find_iter(source) {
                // As with str::lines, a CR in CRLF is not source content.
                if (query.ends_with('\r') && source[hit.end()..].starts_with('\n'))
                    || blocked(source, hit.start(), hit.end())
                {
                    continue;
                }
                for (offset, _) in source[cursor..hit.start()].match_indices('\n') {
                    line += 1;
                    base = cursor + offset + 1;
                }
                if !self.record(line, hit.start() - base, hit.end() - base) {
                    break;
                }
                cursor = hit.end();
            }
        } else {
            self.scan_phrase(source, query, match_case, blocked);
        }
        self.current = previous.and_then(|hit| self.hits.binary_search(&hit).ok());
    }

    fn scan_phrase(
        &mut self,
        source: &str,
        query: &str,
        match_case: bool,
        blocked: impl Fn(&str, usize, usize) -> bool,
    ) {
        // A Unicode word-boundary regex can rescan a long phrase at every
        // possible start. Build a KMP prefix table to visit each scalar once,
        // including overlapping candidates after a failed boundary test.
        let chars: Vec<_> = query.chars().collect();
        let mut folded = Vec::new();
        if !match_case {
            use regex_syntax::hir::{ClassUnicode, ClassUnicodeRange};
            for &c in &chars {
                let mut class = ClassUnicode::new([ClassUnicodeRange::new(c, c)]);
                class.case_fold_simple();
                folded.push(class);
            }
        }
        let matches = |n: usize, ch: char| {
            let expected = chars[n];
            if match_case {
                ch == expected
            } else if expected.is_ascii() && ch.is_ascii() {
                expected.eq_ignore_ascii_case(&ch)
            } else {
                ch == expected || folded[n].iter().any(|r| r.start() <= ch && ch <= r.end())
            }
        };
        let advance = |prefix: &[usize], mut n: usize, ch: char| loop {
            if matches(n, ch) {
                return n + 1;
            }
            if n == 0 {
                return 0;
            }
            n = prefix[n - 1];
        };
        let mut prefix = vec![0; chars.len()];
        for i in 1..chars.len() {
            prefix[i] = advance(&prefix, prefix[i - 1], chars[i]);
        }

        // Simple folding preserves scalar counts, but K and k have
        // different UTF-8 lengths. Retain the last needle's worth of
        // source offsets so even a rejected hit needs no backwards scan.
        let min_bytes = if match_case { query.len() } else { chars.len() };
        let mut offsets = vec![0; chars.len()];
        'source: for (row, line) in source.lines().enumerate() {
            if line.len() < min_bytes {
                continue;
            }
            let (mut n, mut slot) = (0, 0);
            for (byte, ch) in line.char_indices() {
                offsets[slot] = byte;
                slot += 1;
                if slot == chars.len() {
                    slot = 0;
                }
                n = advance(&prefix, n, ch);
                if n < chars.len() {
                    continue;
                }
                let start = offsets[slot];
                let end = byte + ch.len_utf8();
                if blocked(line, start, end) {
                    n = prefix[n - 1];
                    continue;
                }
                if !self.record(row + 1, start, end) {
                    break 'source;
                }
                n = 0;
            }
        }
    }

    fn record(&mut self, line: usize, start: usize, end: usize) -> bool {
        if self.hits.len() == MATCH_LIMIT {
            self.truncated = true;
            return false;
        }
        self.hits.push(Occurrence { line, start, end });
        true
    }

    pub fn hits(&self, line: Option<usize>) -> &[Occurrence] {
        let Some(line) = line else {
            return &self.hits;
        };
        let start = self.hits.partition_point(|hit| hit.line < line);
        let end = self.hits.partition_point(|hit| hit.line <= line);
        &self.hits[start..end]
    }

    pub fn active(&self) -> Option<Occurrence> {
        self.current.map(|index| self.hits[index])
    }

    pub fn clear_active(&mut self) {
        self.current = None;
    }

    pub fn is_empty(&self) -> bool {
        self.hits.is_empty()
    }

    pub fn step(&mut self, line: Option<usize>, previous: bool) -> Option<Occurrence> {
        let count = self.hits.len();
        if count == 0 {
            return None;
        }
        let index = match (self.current, previous) {
            (Some(index), true) => index.checked_sub(1).unwrap_or(count - 1),
            (Some(index), false) => (index + 1) % count,
            (None, true) => line
                .map_or(count, |line| {
                    self.hits.partition_point(|hit| hit.line <= line)
                })
                .checked_sub(1)
                .unwrap_or(count - 1),
            (None, false) => {
                line.map_or(0, |line| self.hits.partition_point(|hit| hit.line < line)) % count
            }
        };
        self.current = Some(index);
        self.active()
    }

    /// Anchor the first step at the selected line, then apply the
    /// remaining signed movement in one wrap, even for mixed directions.
    pub fn step_by(
        &mut self,
        line: Option<usize>,
        previous: bool,
        offset: isize,
    ) -> Option<Occurrence> {
        self.step(line, previous)?;
        let count = self.hits.len();
        let delta = offset.rem_euclid(count as isize) as usize;
        self.current = self.current.map(|index| (index + delta) % count);
        self.active()
    }

    pub fn status(&self) -> String {
        let count = self.hits.len();
        let suffix = if self.truncated { "+" } else { "" };
        match (self.current, count) {
            (_, 0) => "No matches".into(),
            (Some(index), _) => format!("Match {} of {count}{suffix}", index + 1),
            (None, 1) => "1 match".into(),
            (None, _) => format!("{count}{suffix} matches"),
        }
    }
}

#[allow(dead_code)]
pub(crate) fn match_background(active: bool) -> [u8; 3] {
    match_background_themed(active, false)
}

#[allow(dead_code)]
pub(crate) fn match_background_themed(active: bool, light: bool) -> [u8; 3] {
    match (active, light) {
        (true, false) => [248, 169, 47],
        (false, false) => [246, 216, 126],
        (true, true) => [245, 158, 11],
        (false, true) => [253, 224, 130],
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum ImageZoom {
    #[default]
    Fit,
    Percent(u16),
}

impl ImageZoom {
    pub const OPTIONS: [Self; 9] = [
        Self::Fit,
        Self::Percent(25),
        Self::Percent(50),
        Self::Percent(75),
        Self::Percent(100),
        Self::Percent(125),
        Self::Percent(150),
        Self::Percent(200),
        Self::Percent(400),
    ];

    pub fn scale(self) -> Option<f32> {
        match self {
            Self::Fit => None,
            Self::Percent(percent) => Some(f32::from(percent) / 100.0),
        }
    }

    #[allow(dead_code)]
    pub fn index(self) -> usize {
        Self::OPTIONS
            .iter()
            .position(|option| *option == self)
            .unwrap_or(0)
    }

    pub fn zoom_in(self) -> Self {
        match self {
            Self::Fit => Self::Percent(100),
            Self::Percent(current) => Self::OPTIONS
                .iter()
                .copied()
                .find(|opt| matches!(opt, Self::Percent(p) if *p > current))
                .unwrap_or(Self::Percent(400)),
        }
    }

    pub fn zoom_out(self) -> Self {
        match self {
            Self::Fit => Self::Percent(75),
            Self::Percent(current) => Self::OPTIONS
                .iter()
                .rev()
                .copied()
                .find(|opt| matches!(opt, Self::Percent(p) if *p < current))
                .unwrap_or(Self::Fit),
        }
    }

    #[allow(dead_code)]
    pub fn toggle_fit_actual(self) -> Self {
        match self {
            Self::Fit => Self::Percent(100),
            Self::Percent(_) => Self::Fit,
        }
    }

    #[allow(dead_code)]
    pub fn is_pixelated(self) -> bool {
        matches!(self, Self::Percent(p) if p >= 200)
    }
}

impl fmt::Display for ImageZoom {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fit => out.write_str("Fit image"),
            Self::Percent(100) => out.write_str("100% (actual size)"),
            Self::Percent(percent) => write!(out, "{percent}%"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_search_indexes_literal_unicode_occurrences_by_byte_range() {
        let mut matches = SourceMatches::default();
        let source = "Σ [word] σ [WORD]\r\n雪 [Word]\r\n";
        matches.update(source, "[word]", true);
        assert_eq!(matches.status(), "1 match");
        matches.update(source, "[word]", false);
        let first = Occurrence {
            line: 1,
            start: 3,
            end: 9,
        };
        let second = Occurrence {
            line: 1,
            start: 13,
            end: 19,
        };
        let third = Occurrence {
            line: 2,
            start: 4,
            end: 10,
        };
        assert_eq!(matches.hits(Some(1)), &[first, second]);
        assert_eq!(matches.step(None, false), Some(first));
        assert_eq!(matches.step(Some(1), false), Some(second));
        assert_eq!(matches.step(None, false), Some(third));
        assert_eq!(matches.step(None, false), Some(first));
        assert_eq!(matches.step(None, true), Some(third));
        matches.update(source, "[word]", false);
        assert_eq!(matches.active(), Some(third));
        assert_eq!(matches.status(), "Match 3 of 3");
        matches.clear_active();
        assert_eq!(matches.step(Some(1), true), Some(second));
        matches.update(source, "σ", false);
        assert_eq!(matches.hits(None).len(), 2);
        assert_eq!(matches.active(), None);
    }

    #[test]
    fn whole_word_search_respects_identifier_boundaries() {
        let mut matches = SourceMatches::default();
        let source = "cat catalog _cat cat-1";
        matches.update_with_options(source, "cat", true, false);
        assert_eq!(matches.hits(None).len(), 4);
        matches.update_with_options(source, "cat", true, true);
        assert_eq!(matches.hits(None).len(), 2);
        assert_eq!(matches.hits(None)[0].start, 0);
        assert_eq!(matches.hits(None)[1].start, 17);
    }

    #[test]
    fn whole_word_rejection_does_not_hide_an_overlapping_phrase() {
        let source = "first\r\n超测试 测试 测试\r\nxFOO foo Foo\n";
        let mut matches = SourceMatches::default();
        for (query, line, start, end) in [("测试 测试", 2, 10, 23), ("foo foo", 3, 5, 12)] {
            matches.update_with_options(source, query, false, true);
            let hit = Occurrence { line, start, end };
            assert_eq!(matches.hits(None), &[hit]);
            assert_eq!(matches.step(None, false), Some(hit));
            assert_eq!(matches.step(None, true), Some(hit));
        }
    }

    fn positions(matches: &SourceMatches) -> Vec<(usize, usize, usize)> {
        matches
            .hits(None)
            .iter()
            .map(|hit| (hit.line, hit.start, hit.end))
            .collect()
    }

    #[test]
    fn unicode_whole_words_respect_combining_marks_and_literal_punctuation() {
        let mut matches = SourceMatches::default();
        let source = "cafe\u{301} cafe cafe\u{203f}name cafe\u{301}ine\nmain.rs main.rsx data.rs";
        matches.update_with_options(source, "cafe", true, true);
        assert_eq!(positions(&matches), [(1, 7, 11)]);
        matches.update_with_options(source, "cafe\u{301}", true, true);
        assert_eq!(positions(&matches), [(1, 0, 6)]);
        matches.update_with_options(source, ".rs", true, true);
        assert_eq!(positions(&matches), [(2, 4, 7), (2, 21, 24)]);
    }

    #[test]
    fn repeated_phrase_rejections_preserve_the_last_whole_word() {
        let mut matches = SourceMatches::default();
        let query = "x a".repeat(32);
        let prefix = "x a".repeat(4096);
        let source = format!("{prefix} {query}");
        matches.update_with_options(&source, &query, true, true);
        assert_eq!(positions(&matches), [(1, prefix.len() + 1, source.len())]);
    }

    #[test]
    fn whole_words_still_treat_superscript_numbers_as_identifier_characters() {
        let mut matches = SourceMatches::default();
        matches.update_with_options("²foo.foo.foo", "foo.foo", true, true);
        assert_eq!(positions(&matches), [(1, 6, 13)]);
        matches.update_with_options("e² e ½e", "e", true, true);
        assert_eq!(positions(&matches), [(1, 4, 5)]);
        matches.update_with_options("e² e ½e", "²", true, true);
        assert!(matches.is_empty());
    }

    #[test]
    fn source_scan_preserves_short_folded_hits_utf8_offsets_and_crlf_boundaries() {
        let mut matches = SourceMatches::default();
        let text = "Ω\r\n🌳x\rx\r\n\r\nx\r";
        matches.update(text, "x", true);
        assert_eq!(positions(&matches), [(2, 4, 5), (2, 6, 7), (4, 0, 1)]);
        matches.update(text, "\r", true);
        assert_eq!(positions(&matches), [(2, 5, 6), (4, 1, 2)]);
        matches.update(text, "x\r", true);
        assert_eq!(positions(&matches), [(2, 4, 6), (4, 0, 2)]);
        matches.update(text, "x\r\n", true);
        assert!(matches.is_empty());
        matches.update_with_options("k\r\nK\nK", "K", false, true);
        assert_eq!(positions(&matches), [(1, 0, 1), (2, 0, 1), (3, 0, 3)]);
        let long = format!("{}雪 Needle", "junk\r\n".repeat(100_000));
        matches.update(&long, "needle", false);
        assert_eq!(positions(&matches), [(100_001, 4, 10)]);
    }

    #[test]
    fn source_phrase_reuses_unicode_prefixes_and_keeps_the_original_byte_range() {
        let mut matches = SourceMatches::default();
        for match_case in [false, true] {
            let query = "字。".repeat(125) + "Z";
            let line = "字。".repeat(10_000) + &query;
            matches.update_with_options(&line, &query, match_case, true);
            assert_eq!(positions(&matches), [(1, 60_000, line.len())]);
        }
        // The first candidate fails the left boundary test. Folding the
        // Kelvin sign changes the length of the overlapping prefixes.
        let text = "xk.K.k.Ky K.k.K\r\n²k.K.k";
        matches.update_with_options(text, "k.k", false, true);
        assert_eq!(positions(&matches), [(1, 3, 8), (1, 12, 17), (2, 4, 9)]);
        matches.update_with_options("Σςσſ\r\nİIıi", "σs", false, false);
        assert_eq!(positions(&matches), [(1, 4, 8)]);
        matches.update_with_options("İIıi", "i", false, true);
        assert!(matches.is_empty());
        matches.update("İIıi", "i", false);
        assert_eq!(positions(&matches), [(1, 2, 3), (1, 5, 6)]);
    }

    #[test]
    fn batched_navigation_anchors_once_and_wraps_signed_offsets() {
        let mut matches = SourceMatches::default();
        assert!(matches.step_by(None, false, 1).is_none());
        matches.update("x\nnone\nx x\nx", "x", true);
        assert_eq!(matches.step_by(Some(2), false, 1).unwrap().start, 2);
        assert_eq!(matches.step_by(None, true, -2).unwrap().line, 4);
        matches.clear_active();
        assert_eq!(matches.step_by(Some(3), true, 1).unwrap().line, 4);
        matches.clear_active();
        assert_eq!(matches.step_by(None, true, isize::MIN).unwrap().line, 4);
        assert_eq!(matches.step_by(None, false, isize::MAX).unwrap().line, 4);
    }

    #[test]
    fn broad_search_reports_the_retained_match_limit() {
        let mut matches = SourceMatches::default();
        matches.update(&"a".repeat(MATCH_LIMIT + 1), "a", true);
        assert_eq!(matches.hits(None).len(), MATCH_LIMIT);
        assert_eq!(matches.status(), format!("{MATCH_LIMIT}+ matches"));
        assert_eq!(matches.step(None, true).unwrap().end, MATCH_LIMIT);
        matches.update("a", "", true);
        assert!(matches.is_empty());
        assert_eq!(matches.step(None, false), None);
    }

    #[test]
    fn image_zoom_steps_and_toggles_cleanly() {
        assert_eq!(ImageZoom::Fit.zoom_in(), ImageZoom::Percent(100));
        assert_eq!(ImageZoom::Fit.zoom_out(), ImageZoom::Percent(75));
        assert_eq!(ImageZoom::Percent(25).zoom_out(), ImageZoom::Fit);
        assert_eq!(ImageZoom::Percent(400).zoom_in(), ImageZoom::Percent(400));
        assert_eq!(ImageZoom::Fit.toggle_fit_actual(), ImageZoom::Percent(100));
        assert_eq!(ImageZoom::Percent(150).toggle_fit_actual(), ImageZoom::Fit);
        assert!(!ImageZoom::Percent(150).is_pixelated());
        assert!(ImageZoom::Percent(200).is_pixelated());
    }
}
