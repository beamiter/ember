use serde::{Deserialize, Serialize};

/// 高级搜索配置
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct SearchConfig {
    pub use_regex: bool,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub multi_line: bool,
}

/// 替换选项
#[derive(Clone, Debug, Default)]
pub struct ReplaceOptions {
    pub replace_all: bool,
}

/// 搜索和替换引擎
pub struct SearchAndReplaceEngine;

impl SearchAndReplaceEngine {
    /// 执行搜索和替换
    pub fn search_and_replace(
        text: &str,
        search_pattern: &str,
        replacement: &str,
        config: &SearchConfig,
        options: &ReplaceOptions,
    ) -> Result<(String, usize), String> {
        // An empty Find field is a no-op in both literal and regex modes.
        if search_pattern.is_empty() {
            return Ok((text.to_string(), 0));
        }
        if config.use_regex {
            Self::regex_replace(text, search_pattern, replacement, config, options)
        } else {
            Self::literal_replace(text, search_pattern, replacement, config, options)
        }
    }

    /// Match the original selection once, without searching inserted text.
    fn literal_replace(
        text: &str,
        pattern: &str,
        replacement: &str,
        config: &SearchConfig,
        options: &ReplaceOptions,
    ) -> Result<(String, usize), String> {
        if pattern.is_empty() {
            return Ok((text.to_string(), 0));
        }

        let mut result = String::with_capacity(text.len());
        let mut count = 0;
        let needle = LiteralPattern::new(pattern, config.case_sensitive);
        let mut consumed = 0;
        for (start, end) in needle.matches(text, config.whole_word) {
            result.push_str(&text[consumed..start]);
            result.push_str(replacement);
            count += 1;
            consumed = end;
            if !options.replace_all {
                break;
            }
        }
        result.push_str(&text[consumed..]);
        Ok((result, count))
    }

    /// 正则表达式替换
    fn regex_replace(
        text: &str,
        pattern: &str,
        replacement: &str,
        config: &SearchConfig,
        options: &ReplaceOptions,
    ) -> Result<(String, usize), String> {
        use regex::RegexBuilder;

        let effective = if config.whole_word {
            format!(r"\b(?:{pattern})\b")
        } else {
            pattern.to_string()
        };

        let regex = RegexBuilder::new(&effective)
            .case_insensitive(!config.case_sensitive)
            .multi_line(config.multi_line)
            .build()
            .map_err(crate::search::safe_regex_error)?;

        let mut result = String::with_capacity(text.len());
        let mut consumed = 0;
        let mut count = 0;
        if replacement.contains('$') {
            for captures in regex.captures_iter(text) {
                let hit = captures.get(0).expect("the full match is always present");
                result.push_str(&text[consumed..hit.start()]);
                captures.expand(replacement, &mut result);
                consumed = hit.end();
                count += 1;
                if !options.replace_all {
                    break;
                }
            }
        } else {
            // Literal replacement text never needs capture groups or a
            // template preflight. Count while writing the original matches.
            for hit in regex.find_iter(text) {
                result.push_str(&text[consumed..hit.start()]);
                result.push_str(replacement);
                consumed = hit.end();
                count += 1;
                if !options.replace_all {
                    break;
                }
            }
        }
        result.push_str(&text[consumed..]);
        Ok((result, count))
    }
}

fn is_word_char(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_alphanumeric() || c == '_';
    }
    // Share the regex mode's Unicode word boundary: combining marks,
    // connector punctuation and non-Latin letters all belong to words.
    static WORD_CHAR: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\A\w\z").expect("valid word class"));
    WORD_CHAR.is_match(c.encode_utf8(&mut [0; 4]))
}

/// True when `text[start..end]` is bounded by non-word characters (or the ends
/// of the string), i.e. it forms a whole word.
fn is_whole_word(text: &str, start: usize, end: usize) -> bool {
    let before_ok = text[..start]
        .chars()
        .next_back()
        .is_none_or(|c| !is_word_char(c));
    let after_ok = text[end..].chars().next().is_none_or(|c| !is_word_char(c));
    before_ok && after_ok
}

/// KMP prefix lengths are measured in original Unicode scalars. Folding
/// each pair independently preserves the existing semantics for expansions
/// such as İ, even when the matched UTF-8 byte lengths differ (K and K).
struct LiteralPattern {
    chars: Vec<char>,
    prefix: Vec<usize>,
    case_sensitive: bool,
}

impl LiteralPattern {
    fn new(pattern: &str, case_sensitive: bool) -> Self {
        let chars: Vec<_> = pattern.chars().collect();
        let mut needle = Self {
            prefix: vec![0; chars.len()],
            chars,
            case_sensitive,
        };
        for i in 1..needle.chars.len() {
            needle.prefix[i] = needle.advance(needle.prefix[i - 1], needle.chars[i]);
        }
        needle
    }

    fn advance(&self, mut matched: usize, ch: char) -> usize {
        loop {
            let expected = self.chars[matched];
            if ch == expected
                || (!self.case_sensitive && ch.to_lowercase().eq(expected.to_lowercase()))
            {
                return matched + 1;
            }
            if matched == 0 {
                return 0;
            }
            matched = self.prefix[matched - 1];
        }
    }

    fn matches<'a>(
        &'a self,
        text: &'a str,
        whole_word: bool,
    ) -> impl Iterator<Item = (usize, usize)> + 'a {
        // A second cursor trails by the pattern's scalar length. It yields
        // exact byte starts without storing an offset for every input scalar.
        let mut starts = text.char_indices();
        let mut matched = 0;
        text.char_indices()
            .enumerate()
            .filter_map(move |(i, (byte, ch))| {
                matched = self.advance(matched, ch);
                if i + 1 < self.chars.len() {
                    return None;
                }
                let (start, _) = starts.next()?;
                if matched < self.chars.len() {
                    return None;
                }
                let end = byte + ch.len_utf8();
                if whole_word && !is_whole_word(text, start, end) {
                    // A rejected candidate can overlap a valid later one.
                    matched = self.prefix[matched - 1];
                    return None;
                }
                matched = 0;
                Some((start, end))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_prefix_fallback_preserves_utf8_whole_words_and_nonoverlap() {
        for (text, pattern, whole_word, expected, count) in [
            ("x---", "--", true, "x-X", 1),
            ("KKk界Kk界", "KK界", false, "KXX", 2),
            ("İ i i\u{307}", "i", false, "İ X X\u{307}", 2),
            ("界界界界界", "界界", false, "XX界", 2),
            ("aaaaaaa", "aaa", false, "XXa", 2),
            ("AaAaB", "aab", false, "AaX", 1),
            ("abc", "ABCDEFG", false, "abc", 0),
        ] {
            let result = SearchAndReplaceEngine::search_and_replace(
                text,
                pattern,
                "X",
                &SearchConfig {
                    whole_word,
                    ..Default::default()
                },
                &ReplaceOptions { replace_all: true },
            )
            .unwrap();
            assert_eq!(
                result,
                (expected.to_owned(), count),
                "{text:?} / {pattern:?}"
            );
        }
    }

    #[test]
    fn long_repeated_prefix_selects_first_or_all_without_rescanning_insertions() {
        let prefix = "界".repeat(128);
        let pattern = format!("{prefix}!");
        let run = "界".repeat(16_384);
        let text = format!("{run}{pattern}\n{pattern}");
        for replace_all in [false, true] {
            let (actual, count) = SearchAndReplaceEngine::search_and_replace(
                &text,
                &pattern,
                "界!",
                &SearchConfig::default(),
                &ReplaceOptions { replace_all },
            )
            .unwrap();
            let last = if replace_all { "界!" } else { &pattern };
            assert_eq!(actual, format!("{run}界!\n{last}"));
            assert_eq!(count, if replace_all { 2 } else { 1 });
        }
    }

    #[test]
    fn whole_word_literal_uses_unicode_regex_boundaries() {
        for (text, pattern, expected, count) in [
            ("cafe\u{301} cafe", "cafe", "cafe\u{301} X", 1),
            ("a\u{301}\u{327} a", "a", "a\u{301}\u{327} X", 1),
            (
                "\u{301} \u{301}a a\u{301} \u{301}",
                "\u{301}",
                "X \u{301}a a\u{301} X",
                2,
            ),
            ("界2 界٢ 界 界_ _界", "界", "界2 界٢ X 界_ _界", 1),
            ("٣a ٣ ٣_ _٣", "٣", "٣a X ٣_ _٣", 1),
            ("a_ _ _٣ _界", "_", "a_ X _٣ _界", 1),
            ("a\u{203f} a \u{203f}a", "a", "a\u{203f} X \u{203f}a", 1),
        ] {
            for use_regex in [false, true] {
                let config = SearchConfig {
                    use_regex,
                    whole_word: true,
                    case_sensitive: true,
                    ..Default::default()
                };
                let actual = SearchAndReplaceEngine::search_and_replace(
                    text,
                    pattern,
                    "X",
                    &config,
                    &ReplaceOptions { replace_all: true },
                )
                .unwrap();
                assert_eq!(
                    actual,
                    (expected.to_owned(), count),
                    "text={text:?}, regex={use_regex}"
                );
            }
        }
    }

    #[test]
    fn single_pass_regex_keeps_zero_width_captures_and_original_match_counts() {
        let text = "é界\n🙂";
        for pattern in ["^", "$", "a*", "(?P<letter>.)", "(é)?", "z"] {
            let regex = regex::Regex::new(pattern).unwrap();
            for replacement in ["", "X", "$0$0", "${letter}$$", "${1}", "$unknown", "界"] {
                for replace_all in [false, true] {
                    let expected = regex.replacen(text, usize::from(!replace_all), replacement);
                    let count = regex.find_iter(text).count();
                    let actual = SearchAndReplaceEngine::search_and_replace(
                        text,
                        pattern,
                        replacement,
                        &SearchConfig {
                            use_regex: true,
                            case_sensitive: true,
                            ..Default::default()
                        },
                        &ReplaceOptions { replace_all },
                    )
                    .unwrap();
                    assert_eq!(actual.0, expected);
                    assert_eq!(actual.1, if replace_all { count } else { count.min(1) });
                }
            }
        }
    }

    #[test]
    fn empty_find_is_noop_in_every_mode() {
        for use_regex in [false, true] {
            for whole_word in [false, true] {
                for replace_all in [false, true] {
                    let config = SearchConfig {
                        use_regex,
                        whole_word,
                        ..Default::default()
                    };
                    let actual = SearchAndReplaceEngine::search_and_replace(
                        "abc",
                        "",
                        "x",
                        &config,
                        &ReplaceOptions { replace_all },
                    )
                    .unwrap();
                    assert_eq!(actual, ("abc".to_owned(), 0));
                }
            }
        }
    }

    #[test]
    fn replacement_does_not_rescan_inserted_text_and_regex_expands_captures() {
        let options = ReplaceOptions { replace_all: true };
        let actual = SearchAndReplaceEngine::search_and_replace(
            "aa",
            "a",
            "aa",
            &SearchConfig::default(),
            &options,
        )
        .unwrap();
        assert_eq!(actual, ("aaaa".to_owned(), 2));
        let config = SearchConfig {
            use_regex: true,
            multi_line: true,
            ..Default::default()
        };
        let actual = SearchAndReplaceEngine::search_and_replace(
            "one\ntwo", r"^(\w+)$", "$1!", &config, &options,
        )
        .unwrap();
        assert_eq!(actual, ("one!\ntwo!".to_owned(), 2));
    }

    #[test]
    fn test_literal_replace() {
        let config = SearchConfig::default();
        let options = ReplaceOptions::default();

        let (result, count) = SearchAndReplaceEngine::search_and_replace(
            "hello world hello",
            "hello",
            "hi",
            &config,
            &options,
        )
        .unwrap();

        assert_eq!(count, 1);
        assert_eq!(result, "hi world hello");
    }

    #[test]
    fn test_replace_all() {
        let config = SearchConfig::default();
        let options = ReplaceOptions { replace_all: true };

        let (result, count) = SearchAndReplaceEngine::search_and_replace(
            "hello world hello",
            "hello",
            "hi",
            &config,
            &options,
        )
        .unwrap();

        assert_eq!(count, 2);
        assert_eq!(result, "hi world hi");
    }

    #[test]
    fn test_whole_word_literal() {
        let config = SearchConfig {
            whole_word: true,
            ..Default::default()
        };
        let options = ReplaceOptions { replace_all: true };

        let (result, count) = SearchAndReplaceEngine::search_and_replace(
            "cat category cat",
            "cat",
            "dog",
            &config,
            &options,
        )
        .unwrap();

        assert_eq!(count, 2);
        assert_eq!(result, "dog category dog");
    }

    #[test]
    fn test_case_insensitive_literal() {
        let config = SearchConfig {
            case_sensitive: false,
            ..Default::default()
        };
        let options = ReplaceOptions { replace_all: true };

        let (result, count) = SearchAndReplaceEngine::search_and_replace(
            "Foo FOO foo",
            "foo",
            "bar",
            &config,
            &options,
        )
        .unwrap();

        assert_eq!(count, 3);
        assert_eq!(result, "bar bar bar");
    }

    #[test]
    fn test_regex_case_insensitive_and_whole_word() {
        let config = SearchConfig {
            use_regex: true,
            case_sensitive: false,
            whole_word: true,
            ..Default::default()
        };
        let options = ReplaceOptions { replace_all: true };

        let (result, count) = SearchAndReplaceEngine::search_and_replace(
            "Err error ERRORS",
            "err",
            "X",
            &config,
            &options,
        )
        .unwrap();

        // "Err" matches (whole word, case-insensitive); "error" and "ERRORS"
        // do not because of the word boundary.
        assert_eq!(count, 1);
        assert_eq!(result, "X error ERRORS");
    }
}
