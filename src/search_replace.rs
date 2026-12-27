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

/// A clipboard or prompt replacement must fit the prompt insertion budget.
/// Return an error if the complete result would exceed that limit.
pub(crate) const MAX_REPLACEMENT_RESULT_BYTES: usize = crate::review_text::MAX_PROMPT_INSERT_BYTES;

fn replacement_limit_error(limit: usize) -> String {
    format!("replacement result exceeds the {limit}-byte limit")
}

fn replacement_growth(current: usize, additional: usize, limit: usize) -> Result<usize, String> {
    current
        .checked_add(additional)
        .filter(|size| *size <= limit)
        .ok_or_else(|| replacement_limit_error(limit))
}

fn append_replacement(result: &mut String, part: &str, limit: usize) -> Result<(), String> {
    replacement_growth(result.len(), part.len(), limit)?;
    result.push_str(part);
    Ok(())
}

/// Parse regex replacement syntax once per action. References to the same
/// capture share a list of (template order, literal byte offset) positions.
/// Missing and empty captures emit nothing, even when repeated thousands of
/// times. Keep only the nonempty insertions for the current match.
#[derive(Default)]
struct CaptureTemplate {
    literal: String,
    references: std::collections::BTreeMap<usize, Vec<(usize, usize)>>,
    insertions: Vec<(usize, usize, usize)>,
}

impl CaptureTemplate {
    fn parse(regex: &regex::Regex, mut template: &str) -> Self {
        let names: std::collections::HashMap<_, _> = regex
            .capture_names()
            .enumerate()
            .filter_map(|(index, name)| Some((name?, index)))
            .collect();
        let mut plan = Self::default();
        let mut order = 0;
        let mut may_close_brace = true;
        while let Some(dollar) = template.find('$') {
            plan.literal.push_str(&template[..dollar]);
            template = &template[dollar + 1..];
            if let Some(rest) = template.strip_prefix('$') {
                plan.literal.push('$');
                template = rest;
                continue;
            }

            // In Captures::expand, braced names may contain Unicode and
            // unbraced names consume the longest ASCII identifier.
            let reference = if template.starts_with('{') && may_close_brace {
                let close = template.find('}');
                // No remaining brace can close a later reference either.
                may_close_brace = close.is_some();
                close.map(|end| (&template[1..end], end + 1))
            } else {
                let end = template
                    .bytes()
                    .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
                    .count();
                (end != 0).then(|| (&template[..end], end))
            };
            let Some((name, end)) = reference else {
                plan.literal.push('$');
                continue;
            };
            template = &template[end..];
            let index = name
                .parse::<usize>()
                .ok()
                .or_else(|| names.get(name).copied());
            if let Some(index) = index.filter(|&index| index < regex.captures_len()) {
                plan.references
                    .entry(index)
                    .or_default()
                    .push((order, plan.literal.len()));
                order += 1;
            }
        }
        plan.literal.push_str(template);
        plan
    }

    fn append(
        &mut self,
        captures: &regex::Captures<'_>,
        result: &mut String,
        limit: usize,
    ) -> Result<(), String> {
        let mut size = replacement_growth(result.len(), self.literal.len(), limit)?;
        self.insertions.clear();
        for (&index, positions) in &self.references {
            let Some(value) = captures.get(index).filter(|m| !m.is_empty()) else {
                continue;
            };
            let bytes = value
                .len()
                .checked_mul(positions.len())
                .ok_or_else(|| replacement_limit_error(limit))?;
            size = replacement_growth(size, bytes, limit)?;
            self.insertions.extend(
                positions
                    .iter()
                    .map(|&(order, offset)| (order, offset, index)),
            );
        }
        // Every queued insertion contributes at least one result byte.
        // Restore template order after grouping by source capture.
        self.insertions.sort_unstable_by_key(|item| item.0);
        let mut start = 0;
        for &(_, offset, index) in &self.insertions {
            result.push_str(&self.literal[start..offset]);
            result.push_str(&captures[index]);
            start = offset;
        }
        result.push_str(&self.literal[start..]);
        debug_assert_eq!(result.len(), size);
        Ok(())
    }
}

/// 搜索和替换引擎
pub struct SearchAndReplaceEngine;

impl SearchAndReplaceEngine {
    /// 执行搜索和替换。结果超过回填的字节上限时返回错误，保留原始选区。
    pub fn search_and_replace(
        text: &str,
        search_pattern: &str,
        replacement: &str,
        config: &SearchConfig,
        options: &ReplaceOptions,
    ) -> Result<(String, usize), String> {
        Self::search_and_replace_with_limit(
            text,
            search_pattern,
            replacement,
            config,
            options,
            true,
            MAX_REPLACEMENT_RESULT_BYTES,
        )
    }

    /// Keep the pattern's regex semantics while treating every replacement
    /// byte literally. This avoids creating a second, dollar-escaped input.
    pub(crate) fn replace_with_literal(
        text: &str,
        search_pattern: &str,
        replacement: &str,
        config: &SearchConfig,
        options: &ReplaceOptions,
    ) -> Result<(String, usize), String> {
        Self::search_and_replace_with_limit(
            text,
            search_pattern,
            replacement,
            config,
            options,
            false,
            MAX_REPLACEMENT_RESULT_BYTES,
        )
    }

    fn search_and_replace_with_limit(
        text: &str,
        search_pattern: &str,
        replacement: &str,
        config: &SearchConfig,
        options: &ReplaceOptions,
        expand_captures: bool,
        limit: usize,
    ) -> Result<(String, usize), String> {
        // No-match/empty-pattern outputs must obey the same envelope too.
        if search_pattern.is_empty() {
            replacement_growth(0, text.len(), limit)?;
            return Ok((text.to_string(), 0));
        }
        if config.use_regex {
            Self::regex_replace(
                text,
                search_pattern,
                replacement,
                config,
                options,
                expand_captures,
                limit,
            )
        } else {
            Self::literal_replace(text, search_pattern, replacement, config, options, limit)
        }
    }

    /// Match the original selection once, without searching inserted text.
    fn literal_replace(
        text: &str,
        pattern: &str,
        replacement: &str,
        config: &SearchConfig,
        options: &ReplaceOptions,
        limit: usize,
    ) -> Result<(String, usize), String> {
        let mut result = String::with_capacity(text.len().min(limit));
        let mut count = 0;
        let needle = LiteralPattern::new(pattern, config.case_sensitive);
        let mut consumed = 0;
        // The trailing cursor points at the earliest possible start of a
        // future match. Only bytes before it are certain to reach the output.
        let mut pending = text.char_indices();
        let mut matched = 0;
        for (byte, ch) in text.char_indices() {
            #[cfg(test)]
            SCANNED_LITERAL_SCALARS.with(|count| count.set(count.get() + 1));
            let mut next = needle.advance(matched, ch);
            if next == needle.chars.len() {
                let start = pending.offset();
                let end = byte + ch.len_utf8();
                if !config.whole_word || is_whole_word(text, start, end) {
                    append_replacement(&mut result, &text[consumed..start], limit)?;
                    append_replacement(&mut result, replacement, limit)?;
                    count += 1;
                    consumed = end;
                    if !options.replace_all {
                        break;
                    }
                    next = 0;
                } else {
                    // A rejected whole word can overlap a later candidate.
                    next = needle.prefix[next - 1];
                }
            }
            let released = matched + 1 - next;
            if released != 0 {
                pending.nth(released - 1);
                replacement_growth(result.len(), pending.offset() - consumed, limit)?;
            }
            matched = next;
        }
        append_replacement(&mut result, &text[consumed..], limit)?;
        Ok((result, count))
    }

    /// 正则表达式替换
    fn regex_replace(
        text: &str,
        pattern: &str,
        replacement: &str,
        config: &SearchConfig,
        options: &ReplaceOptions,
        expand_captures: bool,
        limit: usize,
    ) -> Result<(String, usize), String> {
        let regex = compile_regex(
            pattern,
            config.case_sensitive,
            config.whole_word,
            config.multi_line,
        )?;

        let mut result = String::with_capacity(text.len().min(limit));
        let mut count = 0;
        let mut consumed = 0;
        if expand_captures && replacement.contains('$') {
            // Defer parsing until the first hit. A missed query needs no template.
            let mut template = None;
            for captures in regex.captures_iter(text) {
                let matched = captures
                    .get(0)
                    .expect("regex captures include the full match");
                append_replacement(&mut result, &text[consumed..matched.start()], limit)?;
                template
                    .get_or_insert_with(|| CaptureTemplate::parse(&regex, replacement))
                    .append(&captures, &mut result, limit)?;
                consumed = matched.end();
                count += 1;
                if !options.replace_all {
                    break;
                }
            }
        } else {
            // Literal replacement text never needs capture groups or a
            // template preflight. Count while writing the original matches.
            for hit in regex.find_iter(text) {
                append_replacement(&mut result, &text[consumed..hit.start()], limit)?;
                append_replacement(&mut result, replacement, limit)?;
                consumed = hit.end();
                count += 1;
                if !options.replace_all {
                    break;
                }
            }
        }
        append_replacement(&mut result, &text[consumed..], limit)?;

        Ok((result, count))
    }
}

/// Find and Replace share the same boundaries. Test the text outside the
/// match so terms such as --help or C++ can start or end with punctuation.
pub(crate) fn whole_word_pattern(pattern: &str) -> Result<String, String> {
    // Check the original grouping first. Wrapping an invalid expression
    // such as "a)|(?:z" would otherwise accidentally make it valid.
    let parsed = regex_syntax::ast::parse::Parser::new()
        .parse_with_comments(pattern)
        .map_err(crate::search::safe_regex_error)?;
    // A trailing comment under (?x) must end before the closing group.
    let separator = if parsed
        .comments
        .last()
        .is_some_and(|c| c.span.end.offset == pattern.len())
    {
        "\n"
    } else {
        ""
    };
    Ok(format!(
        r"\b{{start-half}}(?:{pattern}{separator})\b{{end-half}}"
    ))
}

fn compile_regex(
    pattern: &str,
    case_sensitive: bool,
    whole_word: bool,
    multi_line: bool,
) -> Result<regex::Regex, String> {
    let bounded;
    let effective = if whole_word {
        bounded = whole_word_pattern(pattern)?;
        &bounded
    } else {
        pattern
    };
    regex::RegexBuilder::new(effective)
        .case_insensitive(!case_sensitive)
        .multi_line(multi_line)
        .build()
        .map_err(crate::search::safe_regex_error)
}

pub(crate) fn is_word_char(c: char) -> bool {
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
pub(crate) fn is_whole_word(text: &str, start: usize, end: usize) -> bool {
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
            let same = if self.case_sensitive {
                ch == expected
            } else if ch.is_ascii() && expected.is_ascii() {
                ch.eq_ignore_ascii_case(&expected)
            } else {
                // Mixed pairs such as K and K still require Unicode folding.
                ch == expected || ch.to_lowercase().eq(expected.to_lowercase())
            };
            if same {
                return matched + 1;
            }
            if matched == 0 {
                return 0;
            }
            matched = self.prefix[matched - 1];
        }
    }
}

#[cfg(test)]
thread_local! {
    static SCANNED_LITERAL_SCALARS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_literals_stop_on_the_first_certain_overflow() {
        let config = SearchConfig::default();
        let all = ReplaceOptions { replace_all: true };
        for (unit, pattern, expected) in [("a", "z", 9), ("界", "z", 3), ("界", "界界z", 5)] {
            SCANNED_LITERAL_SCALARS.set(0);
            let text = unit.repeat(10_000);
            assert!(SearchAndReplaceEngine::search_and_replace_with_limit(
                &text, pattern, "X", &config, &all, true, 8
            )
            .is_err());
            assert_eq!(SCANNED_LITERAL_SCALARS.get(), expected);
        }
    }

    #[test]
    fn shrinking_literals_may_cross_the_remaining_byte_budget() {
        let all = ReplaceOptions { replace_all: true };
        for (text, key, expected) in [
            ("界界界z", "界界z", "界X"),
            ("KKKK", "kk", "XX"),
            ("界---", "--", "界-X"),
        ] {
            let config = SearchConfig {
                whole_word: key == "--",
                ..SearchConfig::default()
            };
            let replace = |limit| {
                SearchAndReplaceEngine::search_and_replace_with_limit(
                    text, key, "X", &config, &all, true, limit,
                )
            };
            assert_eq!(replace(expected.len()).unwrap().0, expected);
            assert!(replace(expected.len() - 1).is_err());
        }
    }

    #[test]
    fn exact_capture_plan_matches_pinned_regex_interpolation() {
        let regex = regex::Regex::new(r"(?P<word>é+)(x)?(?P<字>界)?").unwrap();
        for template in [
            "",
            "$",
            "$$",
            "$$$1",
            "$0",
            "$1$1",
            "$2",
            "$missing",
            "$1a",
            "${1}a",
            "${word}",
            "$word",
            "${}",
            "${missing name}",
            "${word",
            "${word}}",
            "$999999999999999999999999999999",
            "${+1}",
            "界$word🙂",
            "$é",
            "${é}",
            "${1}${2}$$",
            "${字}($2)$1${字}$2$1$0",
            "${a${b${c$2$$${",
        ] {
            let mut plan = CaptureTemplate::parse(&regex, template);
            for text in ["éé", "éx界", "é界", "éx", "é"] {
                let captures = regex.captures(text).unwrap();
                let mut expected = String::from("前");
                captures.expand(template, &mut expected);
                let mut result = String::from("前");
                plan.append(&captures, &mut result, expected.len()).unwrap();
                assert_eq!(result, expected, "{template:?} on {text:?}");
                let mut short = String::from("前");
                assert!(plan
                    .append(&captures, &mut short, expected.len() - 1)
                    .is_err());
                assert_eq!(short, "前");
            }
        }
    }

    #[test]
    fn repeated_empty_captures_need_no_insertions_and_large_expansions_fail_before_copy() {
        let regex = regex::Regex::new(r"界(a)?(b*)").unwrap();
        let captures = regex.captures("界").unwrap();
        let mut plan =
            CaptureTemplate::parse(&regex, &format!("{}字", "$1$2$missing".repeat(4096)));
        assert_eq!(plan.references.len(), 2);
        let mut result = String::new();
        for _ in 0..1024 {
            plan.append(&captures, &mut result, MAX_REPLACEMENT_RESULT_BYTES)
                .unwrap();
        }
        assert_eq!(result, "字".repeat(1024));
        assert_eq!(plan.insertions.capacity(), 0);

        let regex = regex::Regex::new(r"(.+)").unwrap();
        let text = "界".repeat(1024);
        let captures = regex.captures(&text).unwrap();
        let mut plan = CaptureTemplate::parse(&regex, &"$1".repeat(4096));
        let mut result = String::new();
        assert!(plan
            .append(&captures, &mut result, MAX_REPLACEMENT_RESULT_BYTES)
            .is_err());
        assert_eq!(result.capacity(), 0);
        assert_eq!(plan.insertions.capacity(), 0);
    }

    #[test]
    fn exact_limits_include_untouched_bytes_and_first_only_suffixes() {
        for use_regex in [false, true] {
            let config = SearchConfig {
                use_regex,
                ..Default::default()
            };
            for (pattern, all, expected, count) in [
                ("a", false, "前界a", 1),
                ("a", true, "前界界", 2),
                ("z", true, "前aa", 0),
                ("", true, "前aa", 0),
            ] {
                let replace = |limit| {
                    SearchAndReplaceEngine::search_and_replace_with_limit(
                        "前aa",
                        pattern,
                        "界",
                        &config,
                        &ReplaceOptions { replace_all: all },
                        true,
                        limit,
                    )
                };
                assert_eq!(replace(expected.len()).unwrap(), (expected.into(), count));
                assert!(replace(expected.len() - 1).is_err());
            }
        }
        assert!(replacement_growth(usize::MAX, 1, usize::MAX).is_err());
    }

    #[test]
    fn literal_prefix_fallback_preserves_utf8_whole_words_and_nonoverlap() {
        for (text, pattern, whole_word, expected, count) in [
            ("x---", "--", true, "x-X", 1),
            ("KKk界Kk界", "KK界", false, "KXX", 2),
            ("İ i i\u{307}", "i", false, "İ X X\u{307}", 2),
            ("界界界界界", "界界", false, "XX界", 2),
            ("aaaaaaa", "aaa", false, "XXa", 2),
            ("AaAaB", "aab", false, "AaX", 1),
            ("kKKAkKa", "KkA", false, "kXX", 2),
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
    fn whole_word_modes_agree_on_unicode_and_punctuation() {
        for (text, pattern, expected, count) in [
            (
                "--help x--help --help2 --help",
                "--help",
                "X x--help --help2 X",
                2,
            ),
            ("C++ C++v C++", "C++", "X C++v X", 2),
            (
                "#标签 文#标签 #标签2 #标签",
                "#标签",
                "X 文#标签 #标签2 X",
                2,
            ),
            ("x--- -- !--!", "--", "x-X X !X!", 3),
            ("[中文] a[中文] [中文]b", "[中文]", "X a[中文] [中文]b", 1),
            ("🎉 🎉版 x🎉x", "🎉", "X 🎉版 x🎉x", 1),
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
            let escaped = regex::escape(pattern);
            for use_regex in [false, true] {
                let config = SearchConfig {
                    use_regex,
                    whole_word: true,
                    case_sensitive: true,
                    ..Default::default()
                };
                let actual = SearchAndReplaceEngine::search_and_replace(
                    text,
                    if use_regex { &escaped } else { pattern },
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
    fn word_regex_respects_grouping_comments_and_capture_numbers() {
        assert!(compile_regex("a)|(?:z", true, true, false).is_err());
        let re =
            compile_regex(r"(?x)(C\+\+|--help) # language or flag", true, true, false).unwrap();
        let text = "C++17 --help-me NotC++ C++ --help2";
        assert_eq!(
            re.replace_all(text, "<$1>"),
            "C++17 <--help>-me NotC++ <C++> --help2"
        );
        let hash = compile_regex(r"C#", true, true, false).unwrap();
        assert!(hash.is_match("C#"));
        assert!(!hash.is_match("C#code"));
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
