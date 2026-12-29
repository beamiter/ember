//! Ember-specific review-text helpers layered on the shared
//! `jterm_core::review_input` boundary.
//!
//! The visual-spoofing character class itself lives in core; this module keeps
//! Ember's display search keys, per-surface byte budgets, strict validator,
//! and the prompt/history sanitizers whose multiline semantics are
//! app-specific.

use std::{borrow::Cow, fmt};

use jterm_core::review_input::{contains_visual_spoofing, is_visual_spoofing_character};
use unicode_normalization::{is_nfc, UnicodeNormalization};

/// Pinned jagent's existing command budget; the compatibility layer may only
/// tighten validation, never enlarge its accepted protocol surface.
pub(crate) const MAX_AGENT_COMMAND_BYTES: usize = 16 * 1024;
/// Existing OSC 133 / execution-journal command budget.
#[allow(dead_code)] // consumed by the binary-only command timeline module
pub(crate) const MAX_HISTORY_COMMAND_BYTES: usize = 64 * 1024;
pub(crate) const MAX_PROMPT_INSERT_BYTES: usize = 256 * 1024;

#[allow(dead_code)] // consumed by binary-only prompt insertion paths
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VisualSpoofDisposition {
    Reject,
    PreserveForConfirmation,
}

#[allow(dead_code)] // consumed by binary-only prompt insertion paths
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SanitizedPromptPayload {
    pub(crate) text: String,
    pub(crate) had_visual_spoofing: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReviewTextError {
    Empty,
    TooLarge { limit: usize },
    ControlCharacter,
    VisualSpoof,
}

impl fmt::Display for ReviewTextError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("the command is empty"),
            Self::TooLarge { limit } => {
                write!(formatter, "the command exceeds the {limit}-byte limit")
            }
            Self::ControlCharacter => {
                formatter.write_str("the command contains a terminal control character")
            }
            Self::VisualSpoof => formatter
                .write_str("the command contains invisible or bidirectional formatting characters"),
        }
    }
}

/// Normalize lookup keys only. Preserve the original spelling for display,
/// grouping, identity checks and clipboard operations.
pub(crate) fn canonical_text(text: &str) -> Cow<'_, str> {
    if text.is_ascii() || is_nfc(text) {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(text.nfc().collect())
    }
}

/// Skim already matches ASCII case. Also fold non-ASCII letters and both
/// spellings of Greek sigma without relying on their position in the text.
pub(crate) fn lowercase_key(text: &str) -> Cow<'_, str> {
    if text.is_ascii()
        || !text
            .chars()
            .any(|c| !c.is_ascii() && (c == 'ς' || c.to_lowercase().next() != Some(c)))
    {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.chars()
            .flat_map(char::to_lowercase)
            .map(|ch| if ch == 'ς' { 'σ' } else { ch })
            .collect(),
    )
}

/// Filter editable text before it enters the UI. Charge the UTF-8 bytes
/// of the displayed character, including any replacement glyph. Stop at
/// the first character that won't fit, preserving the exact visible prefix.
pub(crate) fn bound_input_line(text: &str, max_bytes: usize) -> String {
    let display = |ch: char| {
        if ch.is_control() {
            None
        } else if !ch.is_ascii() && is_visual_spoofing_character(ch) {
            Some('\u{fffd}')
        } else {
            Some(ch)
        }
    };
    // Copy an unchanged line in one pass. Otherwise grow only for visible
    // characters so a paste of filtered controls retains no allocation.
    if text.len() <= max_bytes && text.chars().all(|ch| display(ch) == Some(ch)) {
        return text.to_owned();
    }
    let mut bounded = String::new();
    for ch in text.chars().filter_map(display) {
        if ch.len_utf8() > max_bytes - bounded.len() {
            break;
        }
        bounded.push(ch);
    }
    bounded
}

/// Truncating a structured filter or joining lines can silently change an
/// exclusion into a different, valid filter. Keep the invalid marker in the
/// editable text so a refresh cannot re-enable the rewritten query.
pub(crate) fn bounded_picker_filter(text: &str) -> String {
    use jterm_core::workflows::MAX_PICKER_QUERY_BYTES;
    let bounded = bound_input_line(text, MAX_PICKER_QUERY_BYTES);
    if bounded == text {
        bounded
    } else {
        bound_input_line(&format!("\u{fffd}{bounded}"), MAX_PICKER_QUERY_BYTES)
    }
}

/// A replacement glyph may have come from sanitizing an invisible character.
pub(crate) fn contains_spoofing_or_replacement(text: &str) -> bool {
    text.contains('\u{fffd}') || contains_visual_spoofing(text)
}

/// Strict single-line Agent/review validator. Tabs and every non-ASCII-space
/// whitespace character are intentionally rejected along with C0/C1.
pub(crate) fn validate_single_line(text: &str, max_bytes: usize) -> Result<&str, ReviewTextError> {
    if text.len() > max_bytes {
        return Err(ReviewTextError::TooLarge { limit: max_bytes });
    }
    if text.trim().is_empty() {
        return Err(ReviewTextError::Empty);
    }
    if text.chars().any(char::is_control) {
        return Err(ReviewTextError::ControlCharacter);
    }
    if contains_spoofing_or_replacement(text) {
        return Err(ReviewTextError::VisualSpoof);
    }
    Ok(text)
}

/// Prepare text that will enter the shell's editable prompt.
///
/// LF/tab retain ember's structural paste semantics and CR/CRLF normalize to
/// LF. Other C0/C1 characters are stripped. Search/sidebar insertions reject
/// non-control visual spoofing; a real clipboard may retain it only when the
/// caller routes the result through a mandatory, explicit confirmation.
#[allow(dead_code)] // consumed by binary-only prompt insertion paths
pub(crate) fn sanitize_prompt_payload(
    text: &str,
    max_bytes: usize,
    visual_spoofing: VisualSpoofDisposition,
) -> Result<SanitizedPromptPayload, ReviewTextError> {
    if text.len() > max_bytes {
        return Err(ReviewTextError::TooLarge { limit: max_bytes });
    }
    let mut sanitized = String::with_capacity(text.len());
    let mut characters = text.chars().peekable();
    let mut had_visual_spoofing = false;
    while let Some(character) = characters.next() {
        match character {
            '\r' => {
                if characters.peek() == Some(&'\n') {
                    characters.next();
                }
                sanitized.push('\n');
            }
            '\n' | '\t' => sanitized.push(character),
            control if control.is_control() => {}
            visual if is_visual_spoofing_character(visual) => {
                had_visual_spoofing = true;
                if visual_spoofing == VisualSpoofDisposition::Reject {
                    return Err(ReviewTextError::VisualSpoof);
                }
                sanitized.push(visual);
            }
            visible => sanitized.push(visible),
        }
    }
    Ok(SanitizedPromptPayload {
        text: sanitized,
        had_visual_spoofing,
    })
}

/// Prepare an OSC-133/journal command for Fill/Run.
///
/// History Fill deliberately supports multiline commands and literal tabs, so
/// those two ASCII controls retain their product semantics. CR/CRLF normalize
/// to LF; every other C0/C1 byte is removed. All other non-space whitespace
/// and default-ignorable formatting characters fail closed.
#[allow(dead_code)] // consumed by the binary-only command timeline module
pub(crate) fn sanitize_history_replay(
    text: &str,
    max_bytes: usize,
) -> Result<String, ReviewTextError> {
    // One implementation, in the crate that owns the replay channel. The
    // wrapper survives only to keep this module's error vocabulary.
    jterm_core::agent_task::replay_text::sanitize_history_replay(text, max_bytes).map_err(|error| {
        match error {
            jterm_core::agent_task::replay_text::ReplayTextError::Empty => ReviewTextError::Empty,
            jterm_core::agent_task::replay_text::ReplayTextError::TooLarge { limit } => {
                ReviewTextError::TooLarge { limit }
            }
            jterm_core::agent_task::replay_text::ReplayTextError::ControlCharacter => {
                ReviewTextError::ControlCharacter
            }
            jterm_core::agent_task::replay_text::ReplayTextError::VisualSpoof => {
                ReviewTextError::VisualSpoof
            }
        }
    })
}

/// Make dangerous-to-display code points explicit without retaining their
/// formatting effect. Output is byte-bounded even when each scalar expands to
/// an ASCII `\\u{...}` spelling.
#[allow(dead_code)] // consumed by binary-only UI modules
pub(crate) fn visible_bounded(text: &str, max_bytes: usize) -> String {
    visible_bounded_chars(text, max_bytes, usize::MAX)
}

/// Bound the displayed line as it is escaped. Clipping the resulting string
/// in a second pass could split a generated escape across the ellipsis.
pub(crate) fn visible_bounded_chars(text: &str, max_bytes: usize, max_chars: usize) -> String {
    visible_bounded_with_lines(text, max_bytes, max_chars, false)
}

/// Preserve paragraph breaks in a read-only document while retaining the
/// same control-character escaping and output byte limit as metadata labels.
#[allow(dead_code)] // consumed by binary-only workspace views
pub(crate) fn visible_multiline_bounded(text: &str, max_bytes: usize) -> String {
    visible_bounded_with_lines(text, max_bytes, usize::MAX, true)
}

fn visible_bounded_with_lines(
    text: &str,
    max_bytes: usize,
    max_chars: usize,
    multiline: bool,
) -> String {
    let capacity = text.len().min(max_bytes).min(max_chars.saturating_mul(4));
    let mut visible = String::with_capacity(capacity);
    let mut remaining = max_chars;
    let mut truncated = false;
    // Roll back to a complete input character, including its whole escape.
    let prefix_limit = max_bytes.saturating_sub('…'.len_utf8());
    let mut ellipsis_at = 0;
    for character in text.chars() {
        if remaining == 0 {
            truncated = true;
            break;
        }
        if visible.len() <= prefix_limit {
            ellipsis_at = visible.len();
        }
        if (multiline && character == '\n')
            || (!character.is_control() && !is_visual_spoofing_character(character))
        {
            if character.len_utf8() > max_bytes.saturating_sub(visible.len()) {
                truncated = true;
                break;
            }
            visible.push(character);
            remaining -= 1;
            continue;
        }
        let replacement = match character {
            '\n' => "\\n",
            '\r' => "\\r",
            '\t' => "\\t",
            unsafe_character => &format!("\\u{{{:X}}}", unsafe_character as u32),
        };
        // Generated escapes are ASCII, so their byte and character counts agree.
        if replacement.len() > remaining.min(max_bytes.saturating_sub(visible.len())) {
            truncated = true;
            break;
        }
        visible.push_str(replacement);
        remaining -= replacement.len();
    }
    if truncated && max_chars != 0 && max_bytes >= '…'.len_utf8() {
        visible.truncate(ellipsis_at);
        visible.push('…');
    }
    visible
}

#[allow(dead_code)] // consumed by the binary-only status toast path
pub(crate) const MAX_TOAST_BYTES: usize = 256;

/// Transient status chrome: interpolated paths and errors must not restyle
/// the overlay or grow without bound.
#[allow(dead_code)] // consumed by the binary-only status toast path
pub(crate) fn bound_toast_text(text: impl Into<String>) -> String {
    jterm_core::review_input::safe_inline_display(&text.into(), MAX_TOAST_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_keys_borrow_unchanged_text_and_preserve_accents() {
        for original in ["git status", "東京", "café", "한글", "i\u{307}"] {
            assert!(matches!(canonical_text(original), Cow::Borrowed(_)));
            assert!(matches!(lowercase_key(original), Cow::Borrowed(_)));
        }
        assert_eq!(canonical_text("cafe\u{301}"), "café");
        assert_ne!(canonical_text("café"), "cafe");
        assert_eq!(lowercase_key("ΣΟΣ"), "σοσ");
        assert_eq!(lowercase_key("σος"), "σοσ");
        assert_eq!(lowercase_key("İ"), "i\u{307}");
    }

    #[test]
    fn truncation_keeps_escapes_and_multibyte_characters_whole() {
        let input = "界\u{202e}\t\r\n\u{1b}🙂end";
        let pieces = [
            "界",
            "\\u{202E}",
            "\\t",
            "\\r",
            "\\n",
            "\\u{1B}",
            "🙂",
            "e",
            "n",
            "d",
        ];
        let full = pieces.concat();
        assert_eq!(visible_bounded(input, full.len()), full);
        assert_eq!(visible_bounded("\t界", 2), "\\t");
        for limit in '…'.len_utf8()..full.len() {
            let mut expected = String::new();
            for piece in pieces {
                if expected.len() + piece.len() + '…'.len_utf8() > limit {
                    break;
                }
                expected.push_str(piece);
            }
            expected.push('…');
            assert_eq!(visible_bounded(input, limit), expected, "limit {limit}");
        }
        assert_eq!(visible_multiline_bounded("文\n\u{202e}尾", 12), "文\n…");
    }

    #[test]
    fn input_limits_count_visible_utf8_bytes_and_keep_a_prefix() {
        assert_eq!(bound_input_line("abc", 0), "");
        assert_eq!(bound_input_line("\r\n\t", 4096).capacity(), 0);
        assert_eq!(bound_input_line("a\r\n\t\u{1b}\u{85}b", 2), "ab");
        assert_eq!(bound_input_line("a界b", 3), "a");
        assert_eq!(bound_input_line("a界b", 4), "a界");
        // U+00AD expands from two bytes to three.
        assert_eq!(bound_input_line("a\u{ad}b", 3), "a");
        assert_eq!(bound_input_line("a\u{ad}b", 4), "a\u{fffd}");
        assert!(contains_spoofing_or_replacement("a\u{fffd}"));
        assert!(contains_spoofing_or_replacement("a\u{202e}"));
        assert!(!contains_spoofing_or_replacement("a界b"));
    }

    #[test]
    fn strict_validator_delegates_spoofing_to_core_and_keeps_ember_budgets() {
        // The full character class is covered by jterm_core::review_input;
        // here only the wiring and ember's parameterized budget are checked.
        for spoofed in [
            "echo safe\u{202e}txt",
            "echo\u{00a0}not-a-space",
            "printf ok\u{fffd}",
        ] {
            assert_eq!(
                validate_single_line(spoofed, 64 * 1024),
                Err(ReviewTextError::VisualSpoof),
                "{spoofed:?}"
            );
        }
        assert!(validate_single_line("printf '编译🙂'", 64 * 1024).is_ok());
        assert_eq!(
            validate_single_line("echo\tsecret", 64 * 1024),
            Err(ReviewTextError::ControlCharacter)
        );
        assert_eq!(
            validate_single_line(&"x".repeat(64 * 1024 + 1), 64 * 1024),
            Err(ReviewTextError::TooLarge { limit: 64 * 1024 })
        );
        assert_eq!(
            validate_single_line("  ", 64 * 1024),
            Err(ReviewTextError::Empty)
        );
    }

    #[test]
    fn history_replay_keeps_only_product_controls_and_rejects_spoofing() {
        assert_eq!(
            sanitize_history_replay("one\r\ntwo\tthree\u{7}", 64 * 1024).unwrap(),
            "one\ntwo\tthree"
        );
        assert_eq!(
            sanitize_history_replay("echo safe\u{202e}txt", 64 * 1024),
            Err(ReviewTextError::VisualSpoof)
        );
    }

    #[test]
    fn prompt_payload_rejects_spoofing_unless_confirmation_will_make_it_visible() {
        let safe = sanitize_prompt_payload(
            "one\r\ntwo\tthree\u{1b}[31m雪🙂",
            4096,
            VisualSpoofDisposition::Reject,
        )
        .unwrap();
        assert_eq!(safe.text, "one\ntwo\tthree[31m雪🙂");
        assert!(!safe.had_visual_spoofing);

        assert_eq!(
            sanitize_prompt_payload(
                "echo safe\u{202e}hidden",
                4096,
                VisualSpoofDisposition::Reject,
            ),
            Err(ReviewTextError::VisualSpoof)
        );
        let pending = sanitize_prompt_payload(
            "echo safe\u{202e}hidden",
            4096,
            VisualSpoofDisposition::PreserveForConfirmation,
        )
        .unwrap();
        assert!(pending.had_visual_spoofing);
        assert_eq!(pending.text, "echo safe\u{202e}hidden");
    }

    #[test]
    fn multiline_evidence_preserves_paragraphs_without_hiding_controls() {
        let shown = visible_multiline_bounded("第一行\nsafe\u{202e}\ttext", 64);
        assert!(shown.starts_with("第一行\nsafe"));
        assert!(shown.contains("\\u{202E}\\ttext"));
        assert!(visible_multiline_bounded("第一行\n第二行", 8).len() <= 8);
        assert_eq!(visible_bounded("first\nsecond", 32), "first\\nsecond");
    }

    #[test]
    fn visible_text_escapes_formatting_and_stays_bounded() {
        let shown = visible_bounded("safe\u{202e}\ttext", 64);
        assert_eq!(shown, "safe\\u{202E}\\ttext");
        assert!(visible_bounded(&"\u{202e}".repeat(100), 32).len() <= 32);
    }

    #[test]
    fn toast_text_is_bounded_and_rewrites_spoofing() {
        let shown = bound_toast_text("ok\n\u{1b}done\u{202e}");
        assert!(!shown.contains('\u{1b}'));
        assert!(!shown.contains('\u{202e}'));
        assert!(!shown.contains('\n'));
        let overflow = format!("{}z", "x".repeat(MAX_TOAST_BYTES));
        assert!(bound_toast_text(overflow).len() <= MAX_TOAST_BYTES);
    }
}
