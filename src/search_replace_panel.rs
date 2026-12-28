// 查找替换面板 UI（引擎逻辑见 search_replace.rs）
//
// 语义：终端 scrollback 是只读程序输出，原地替换无意义。
// 本面板对「当前选中文本」做查找替换，默认把结果复制到剪贴板；
// 也可显式发送到 PTY（不带回车，避免误执行）。

use crate::review_text::bound_input_line;
use crate::search::MAX_SEARCH_QUERY_BYTES;
use crate::search_replace::{ReplaceOptions, SearchAndReplaceEngine, SearchConfig};
use crate::theme::Theme;
use eframe::egui;
use sha2::{Digest, Sha256};

fn replacement_output_is_unsafe(text: &str) -> bool {
    text.chars().any(|character| {
        if matches!(character, '\n' | '\t' | '\r') {
            false
        } else {
            character.is_control()
                || character == '\u{fffd}'
                || jterm_core::review_input::is_visual_spoofing_character(character)
        }
    })
}

/// 调用方需要执行的动作（面板本身不持有终端/剪贴板）
pub enum SearchReplaceAction {
    /// Review a bounded sample without touching the clipboard or terminal.
    Preview,
    /// 对选中文本替换后复制到剪贴板
    ReplaceToClipboard,
    /// 对选中文本替换后发送到 PTY（不带换行）
    TypeIntoTerminal,
}

// Keep the two sides within the original 512-scalar preview budget.
const PREVIEW_CHARS: usize = 256;
const PREVIEW_CONTEXT: usize = 24;

struct PreviewChange {
    start: usize,
    line: usize,
    column: usize,
}

/// Compare the final texts since an early capture can replace itself. Count
/// Unicode scalars on each LF-delimited line while locating their shared
/// UTF-8 prefix. The end of either string is also a valid edit location.
fn preview_change(before: &str, after: &str) -> PreviewChange {
    let (mut line, mut column) = (1, 1);
    let mut difference = 0;
    for (a, b) in before.chars().zip(after.chars()) {
        if a != b {
            break;
        }
        difference += a.len_utf8();
        if a == '\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    let start = if before.chars().nth(PREVIEW_CHARS).is_none()
        && after.chars().nth(PREVIEW_CHARS).is_none()
    {
        0
    } else {
        before[..difference]
            .char_indices()
            .rev()
            .nth(PREVIEW_CONTEXT - 1)
            .map_or(0, |(index, _)| index)
    };
    PreviewChange {
        start,
        line,
        column,
    }
}

/// A regex can remove controls that were present in the selection. Escape
/// those in Before even when After passed output validation. Ellipses outside
/// the quotes cannot be confused with literal text.
fn preview_sample(text: &str, start: usize) -> (String, bool) {
    let mut sample = String::from(if start == 0 { "\"" } else { "…\"" });
    let mut chars = text[start..].chars();
    for ch in chars.by_ref().take(PREVIEW_CHARS) {
        match ch {
            '\r' | '\n' | '\t' | '\\' | '"' => sample.extend(ch.escape_debug()),
            '\u{fffd}' | '\u{2028}' | '\u{2029}' => sample.extend(ch.escape_unicode()),
            ch if ch.is_control()
                || jterm_core::review_input::is_terminal_visual_spoofing_character(ch) =>
            {
                sample.extend(ch.escape_unicode());
            }
            _ => sample.push(ch),
        }
    }
    sample.push('"');
    let more = chars.next().is_some();
    if more {
        sample.push('…');
    }
    (sample, start != 0 || more)
}

enum Preview {
    Idle,
    Ready {
        source: [u8; 32],
        details: String,
        before: Option<String>,
        sample: String,
    },
    // Editing the operation clears its sample, not its selection guard.
    Edited {
        source: [u8; 32],
    },
    // A repeated click must not bypass a changed-selection warning.
    Stale,
}

pub struct SearchReplacePanel {
    pub is_open: bool,
    pub search_input: String,
    pub replace_input: String,
    pub config: SearchConfig,
    pub options: ReplaceOptions,
    pub status: String,
    pub needs_focus: bool,
    literal_replacement: bool,
    preview: Preview,
}

impl Default for SearchReplacePanel {
    fn default() -> Self {
        Self::new()
    }
}

impl SearchReplacePanel {
    pub fn new() -> Self {
        Self {
            is_open: false,
            search_input: String::new(),
            replace_input: String::new(),
            config: SearchConfig::default(),
            options: ReplaceOptions::default(),
            status: String::new(),
            needs_focus: false,
            literal_replacement: false,
            preview: Preview::Idle,
        }
    }

    pub fn toggle(&mut self) {
        self.clear_preview();
        self.is_open = !self.is_open;
        if self.is_open {
            self.needs_focus = true;
        }
    }

    /// 渲染面板。返回调用方需要执行的动作（若用户点击了某个按钮）。
    pub fn show(&mut self, ctx: &egui::Context, _theme: &Theme) -> Option<SearchReplaceAction> {
        if !self.is_open {
            return None;
        }

        let screen = ctx.content_rect();
        let bounds = screen.shrink(8.0_f32.min(screen.size().min_elem() * 0.25));
        let frame = crate::theme::workspace_frame(8);
        let body = bounds.size() - frame.total_margin().sum();
        let id = egui::Id::new("find_replace_modal");
        let modal = egui::Modal::new(id)
            .area(egui::Modal::default_area(id).constrain_to(bounds))
            .frame(frame)
            .show(ctx, |ui| {
                ui.set_width(body.x.clamp(1.0, 370.0));
                if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
                    self.is_open = false;
                }
                let mut scroll = egui::ScrollArea::vertical()
                    .auto_shrink([false, true])
                    .min_scrolled_height(1.0)
                    .max_height(body.y.max(1.0));
                if self.needs_focus {
                    scroll = scroll.vertical_scroll_offset(0.0);
                }
                scroll.show(ui, |ui| self.show_form(ui)).inner
            });
        if modal.should_close() {
            self.is_open = false;
        }
        // A button click and Escape can arrive in the same frame.
        // Closing the modal must also cancel any pending copy or paste.
        if self.is_open {
            modal.inner
        } else {
            self.clear_preview();
            None
        }
    }

    fn show_form(&mut self, ui: &mut egui::Ui) -> Option<SearchReplaceAction> {
        let accent = crate::glass_shell::paint_color(crate::glass_shell::color::ACCENT);
        let text_color = crate::glass_shell::rgba(crate::glass_shell::token::TEXT);
        let dim_color = crate::glass_shell::rgba(crate::glass_shell::token::MUTED_TEXT);
        let font_size = crate::theme::workspace_font_size(ui);
        let stack_fields = ui.available_width() < 12.0 * font_size;
        let stack_actions = ui.available_width() < 23.0 * font_size;

        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), ui.spacing().interact_size.y),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                if ui
                    .button("✕")
                    .on_hover_text("Close Find & Replace (Esc)")
                    .clicked()
                {
                    self.is_open = false;
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new("Find & Replace")
                                .strong()
                                .color(text_color),
                        )
                        .wrap(),
                    );
                });
            },
        );
        ui.add_space(4.0);

        let focus_find = std::mem::take(&mut self.needs_focus);
        let mut changed = false;
        let mut draft = None;
        for (name, label, hint, value, max_bytes, focus) in [
            (
                "find",
                "Find:",
                "Pattern to match…",
                &mut self.search_input,
                MAX_SEARCH_QUERY_BYTES,
                focus_find,
            ),
            (
                "replace",
                "Replace:",
                "Replacement text…",
                &mut self.replace_input,
                crate::review_text::MAX_PROMPT_INSERT_BYTES,
                false,
            ),
        ] {
            let id = ui.make_persistent_id(name);
            let label = egui::Label::new(egui::RichText::new(label).color(dim_color)).wrap();
            let bounded = bound_input_line(value, max_bytes);
            if *value != bounded {
                changed = true;
                *value = bounded;
            }
            let edit = egui::TextEdit::singleline(value)
                .id(id)
                .hint_text(hint)
                .desired_width(f32::INFINITY);

            // Check each field even after Tab moves focus. The IME guard
            // must see exactly the editor's events, excluding late pastes.
            let draw = |ui: &mut egui::Ui| {
                let (response, composing) = crate::edit_guard::field(ui, |ui| {
                    ui.add(crate::edit_guard::query_widget(edit))
                });
                if composing {
                    draft = Some(name);
                }
                response
            };
            let response = if stack_fields {
                ui.add(label);
                draw(ui)
            } else {
                ui.horizontal(|ui| {
                    ui.add_sized([4.8 * font_size, ui.spacing().interact_size.y], label);
                    draw(ui)
                })
                .inner
            };
            if response.changed() {
                changed = true;
                *value = bound_input_line(value, max_bytes);
            }
            if focus {
                response.request_focus();
            }
        }

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            changed |= ui.checkbox(&mut self.config.use_regex, "Regex").changed();
            changed |= ui
                .checkbox(&mut self.config.case_sensitive, "Case")
                .changed();
            changed |= ui
                .checkbox(&mut self.config.whole_word, "Word")
                .on_hover_text("Match whole words (Unicode)")
                .changed();
            changed |= ui.checkbox(&mut self.options.replace_all, "All").changed();
        });
        if self.config.use_regex {
            ui.horizontal_wrapped(|ui| {
                changed |= ui
                    .checkbox(&mut self.config.multi_line, "Line anchors")
                    .on_hover_text("Match ^ and $ at the start and end of each line")
                    .changed();
                changed |= ui
                    .checkbox(&mut self.literal_replacement, "Literal $")
                    .on_hover_text("Keep $1, $name and $$ as typed in the replacement")
                    .changed();
            });
        }
        if changed {
            if let Preview::Ready { source, .. } = self.preview {
                self.preview = Preview::Edited { source };
            }
            self.status.clear();
        }
        ui.separator();

        let can_apply = !self.search_input.is_empty()
            && draft.is_none()
            && crate::edit_guard::window_focused(ui.ctx());
        // Edits and a focused button's activation can share an input batch.
        // Show the new settings before accepting a copy or terminal write.
        let can_write = can_apply && !changed;
        let mut action = None;
        let mut show_actions = |ui: &mut egui::Ui| {
            if ui
                .add_enabled(can_apply, egui::Button::new("Preview").wrap())
                .on_hover_text("Review the result without copying or typing")
                .clicked()
            {
                action = Some(SearchReplaceAction::Preview);
            }
            // A click on Preview must also win over keyboard activation of
            // a focused write action delivered in the same frame.
            let copy = if can_write {
                egui::Button::new(
                    egui::RichText::new("Replace → Clipboard")
                        .strong()
                        .color(egui::Color32::WHITE),
                )
                .fill(accent)
                .stroke(egui::Stroke::new(1.0, accent))
            } else {
                egui::Button::new("Replace → Clipboard")
            };
            if ui
                .add_enabled(can_write, copy.wrap())
                .on_hover_text(
                    "Replace within the current selection and copy the result to clipboard",
                )
                .clicked()
                && action.is_none()
            {
                action = Some(SearchReplaceAction::ReplaceToClipboard);
            }
            if ui
                .add_enabled(can_write, egui::Button::new("Type into terminal").wrap())
                .on_hover_text("Insert replaced text at the prompt for review (no newline)")
                .clicked()
                && action.is_none()
            {
                action = Some(SearchReplaceAction::TypeIntoTerminal);
            }
        };
        if stack_actions {
            show_actions(ui);
        } else {
            ui.horizontal_wrapped(show_actions);
        }

        if let Some(name) = draft {
            let message = if name == "find" {
                "Finish or edit the draft in Find"
            } else {
                "Finish or edit the draft in Replace"
            };
            ui.add(egui::Label::new(egui::RichText::new(message).color(dim_color)).wrap());
        } else if !self.status.is_empty() {
            ui.add_space(2.0);
            let status_color = match self.status.as_str() {
                "Typed into terminal" => egui::Color32::from_rgb(132, 232, 168),
                "No selection"
                | "Paste canceled"
                | "Awaiting paste confirmation"
                | "Nothing to type" => egui::Color32::from_rgb(245, 198, 108),
                status if status.ends_with("replacement(s)") => {
                    egui::Color32::from_rgb(132, 232, 168)
                }
                _ => egui::Color32::from_rgb(252, 148, 148),
            };
            ui.add(egui::Label::new(egui::RichText::new(&self.status).color(status_color)).wrap());
        }

        if let Preview::Ready {
            details,
            before,
            sample,
            ..
        } = &self.preview
        {
            ui.add(egui::Label::new(egui::RichText::new(details).color(dim_color)).wrap());
            if let Some(original) = before {
                ui.label(egui::RichText::new("Before").color(dim_color));
                ui.add(
                    egui::Label::new(egui::RichText::new(original).monospace())
                        .selectable(false)
                        .wrap(),
                );
                ui.label(egui::RichText::new("After").color(dim_color));
            }
            ui.add(
                egui::Label::new(egui::RichText::new(sample).monospace())
                    .selectable(false)
                    .wrap(),
            );
        }

        ui.add_space(2.0);
        ui.add(
            egui::Label::new(
                egui::RichText::new("Runs on current selection · Esc close")
                    .size((font_size - 0.5).max(9.0))
                    .color(dim_color),
            )
            .wrap(),
        );
        action
    }

    fn clear_preview(&mut self) {
        self.preview = Preview::Idle;
        self.status.clear();
    }

    /// Discard the sample and require a fresh preview if one was active.
    pub fn selection_missing(&mut self) {
        // Losing the selection must not silently authorize a different one.
        if !matches!(self.preview, Preview::Idle) {
            self.preview = Preview::Stale;
        }
        self.status = "No selection".into();
    }

    /// Run the same validation and size checks as Copy and Type. Keep only
    /// bounded, quoted samples around the first actual difference.
    pub fn preview(&mut self, text: &str) {
        let was_bound = !matches!(self.preview, Preview::Idle);
        self.clear_preview();
        let Some(result) = self.apply(text) else {
            if was_bound {
                self.preview = Preview::Stale;
            }
            return;
        };
        let changed = text != result;
        let (start, details) = if changed {
            let PreviewChange {
                start,
                line,
                column,
            } = preview_change(text, &result);
            (
                start,
                format!(
                    "First change at line {line}, column {column} · {} → {} bytes",
                    text.len(),
                    result.len()
                ),
            )
        } else {
            (0, format!("{} bytes", text.len()))
        };
        let (sample, mut truncated) = preview_sample(&result, start);
        let before = changed.then(|| {
            let (original, clipped) = preview_sample(text, start);
            truncated |= clipped;
            original
        });
        let label = if result.is_empty() {
            "Preview (empty)"
        } else if !changed {
            "Preview (unchanged)"
        } else if truncated {
            "Preview (truncated)"
        } else {
            "Preview"
        };
        self.status = format!("{label} · {}", self.status);
        self.preview = Preview::Ready {
            source: Sha256::digest(text).into(),
            details,
            before,
            sample,
        };
    }

    /// 对给定文本执行替换，更新状态，返回替换后的文本（失败返回 None）。
    pub fn apply(&mut self, text: &str) -> Option<String> {
        let stale = match &self.preview {
            Preview::Idle => false,
            Preview::Ready { source, .. } | Preview::Edited { source } => {
                Sha256::digest(text).as_slice() != source
            }
            Preview::Stale => true,
        };
        if stale {
            self.preview = Preview::Stale;
            self.status = "Selection changed. Preview again.".into();
            return None;
        }
        // Application only computes the result. A subsequent clipboard
        // failure or canceled paste must not authorize a different selection.
        self.status.clear();
        if replacement_output_is_unsafe(&self.search_input)
            || replacement_output_is_unsafe(&self.replace_input)
        {
            self.status =
                "find or replace contains control or visual-spoofing characters".to_string();
            return None;
        }
        let replace = if self.config.use_regex && self.literal_replacement {
            SearchAndReplaceEngine::replace_with_literal
        } else {
            SearchAndReplaceEngine::search_and_replace
        };
        match replace(
            text,
            &self.search_input,
            &self.replace_input,
            &self.config,
            &self.options,
        ) {
            Ok((result, count)) => {
                if replacement_output_is_unsafe(&result) {
                    self.status =
                        "replacement contains control or visual-spoofing characters".to_string();
                    return None;
                }
                self.status = format!("{} replacement(s)", count);
                Some(result)
            }
            Err(e) => {
                self.status = e;
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_replacement_removes_literal_spaces_and_regex_tabs() {
        let mut panel = SearchReplacePanel::new();
        panel.search_input = "  ".into();
        assert_eq!(panel.apply("甲  乙 丙").as_deref(), Some("甲乙 丙"));
        panel.config.use_regex = true;
        panel.search_input = r"\t".into();
        assert_eq!(panel.apply("甲\t乙").as_deref(), Some("甲乙"));
    }

    fn click_label(
        panel: &mut SearchReplacePanel,
        size: egui::Vec2,
        label: &str,
        escape: bool,
    ) -> Option<SearchReplaceAction> {
        let mut events = Vec::new();
        if escape {
            events.push(egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            });
        }
        click_with_events(panel, size, label, events)
    }

    fn click_with_events(
        panel: &mut SearchReplacePanel,
        size: egui::Vec2,
        label: &str,
        mut events: Vec<egui::Event>,
    ) -> Option<SearchReplaceAction> {
        let ctx = egui::Context::default();
        let theme = Theme::default();
        if !panel.is_open {
            panel.toggle();
        }
        let mut frame = |events| {
            let mut action = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                    events,
                    ..Default::default()
                },
                |root| action = panel.show(root.ctx(), &theme),
            );
            output.textures_delta.clear();
            (output, action)
        };
        // Let the modal measure and center itself before clicking.
        let _ = frame(vec![]);
        let _ = frame(vec![]);
        let (output, _) = frame(vec![]);
        events.extend(click_events(&output, label));
        frame(events).1
    }

    fn click_events(output: &egui::FullOutput, label: &str) -> [egui::Event; 3] {
        let pos = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.job.text == label => {
                    Some(text.pos + egui::vec2(3.0, 3.0))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("{label} should be visible"));
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        [egui::Event::PointerMoved(pos), button(true), button(false)]
    }

    #[test]
    fn both_fields_preserve_input_across_late_paste_and_focus_return() {
        for field in ["find", "replace"] {
            let ctx = egui::Context::default();
            let mut panel = SearchReplacePanel::new();
            let mut initial_focus = true;
            let mut draw = |focused, events| {
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        focused,
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        let id = ui.make_persistent_id(field);
                        if std::mem::take(&mut initial_focus) {
                            ui.memory_mut(|m| m.request_focus(id));
                        }
                        panel.show_form(ui);
                    },
                );
                output.textures_delta.clear();
            };
            draw(true, vec![]);
            draw(true, vec![egui::Event::Text("甲".into())]);
            draw(
                false,
                vec![
                    egui::Event::WindowFocused(false),
                    egui::Event::Paste("迟".into()),
                ],
            );
            draw(false, vec![egui::Event::Paste("迟".into())]);
            draw(
                true,
                vec![
                    egui::Event::WindowFocused(true),
                    egui::Event::Text("乙".into()),
                ],
            );
            if field == "find" {
                assert_eq!(panel.search_input, "甲乙");
                assert!(panel.replace_input.is_empty());
            } else {
                assert_eq!(panel.replace_input, "甲乙");
                assert!(panel.search_input.is_empty());
            }
        }
    }

    #[test]
    fn preedit_blocks_actions_after_blur_or_focus_change_until_edited() {
        use egui::{Event, ImeEvent};
        for field in ["find", "replace"] {
            let ctx = egui::Context::default();
            let mut panel = SearchReplacePanel::new();
            panel.search_input = "cat".into();
            panel.replace_input = "dog".into();
            panel.preview("cat");
            let mut frame = |focus, events| {
                let mut action = None;
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        if focus {
                            let id = ui.make_persistent_id(field);
                            ui.memory_mut(|m| m.request_focus(id));
                        }
                        action = panel.show_form(ui);
                    },
                );
                output.textures_delta.clear();
                (output, action)
            };
            frame(true, vec![]);
            let preedit = Event::Ime(ImeEvent::Preedit {
                text: "draft".into(),
                active_range_chars: None,
            });
            // A late paste cannot clear an earlier uncommitted draft.
            frame(
                true,
                vec![
                    preedit,
                    Event::WindowFocused(false),
                    Event::Paste("late".into()),
                    Event::WindowFocused(true),
                ],
            );
            #[allow(deprecated)]
            let disabled = Event::Ime(ImeEvent::Disabled);
            let tab = Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            };
            let (output, _) = frame(false, vec![disabled, tab]);
            let buttons = ["Preview", "Replace → Clipboard", "Type into terminal"];
            for label in buttons {
                assert!(
                    frame(false, click_events(&output, label).into())
                        .1
                        .is_none(),
                    "{field} · {label}"
                );
            }
            frame(true, vec![]);
            let (output, _) = frame(true, vec![Event::Paste("edited".into())]);
            for label in buttons {
                assert!(
                    frame(false, click_events(&output, label).into())
                        .1
                        .is_some(),
                    "{field} · {label}"
                );
            }
            assert!(matches!(panel.preview, Preview::Edited { .. }));
            assert!(!panel.search_input.contains("late") && !panel.replace_input.contains("late"));
            assert!(panel.apply("another selection").is_none());
        }
    }

    #[test]
    fn closing_the_modal_cancels_same_frame_actions() {
        for width in [220.0, 460.0] {
            for label in ["Preview", "Replace → Clipboard", "Type into terminal"] {
                for escape in [false, true] {
                    let mut panel = SearchReplacePanel::new();
                    panel.search_input = "needle".into();
                    let action = click_label(&mut panel, egui::vec2(width, 420.0), label, escape);
                    assert_eq!(panel.is_open, !escape);
                    assert_eq!(action.is_some(), !escape, "{label}");
                }
            }
        }
    }

    #[test]
    fn a_field_edit_cancels_copy_and_type_in_the_same_frame() {
        for label in ["Replace → Clipboard", "Type into terminal"] {
            let mut panel = SearchReplacePanel::new();
            panel.toggle();
            panel.search_input = "cat".into();
            panel.config.use_regex = true;
            panel.preview("cat");
            assert!(click_with_events(
                &mut panel,
                egui::vec2(220.0, 360.0),
                label,
                vec![egui::Event::Paste("s".into())],
            )
            .is_none());
            assert_eq!(panel.search_input, "cats");
            assert!(matches!(panel.preview, Preview::Edited { .. }));
        }
    }

    #[test]
    fn preview_is_read_only_bounded_and_invalidated_by_mode_changes() {
        let mut panel = SearchReplacePanel::new();
        panel.search_input = "a".into();
        panel.replace_input = "界".into();
        panel.options.replace_all = true;
        let size = egui::vec2(260.0, 470.0);
        assert!(matches!(
            click_label(&mut panel, size, "Preview", false),
            Some(SearchReplaceAction::Preview)
        ));
        let selection = "a".repeat(PREVIEW_CHARS + 1);
        panel.preview(&selection);
        let Preview::Ready { sample, .. } = &panel.preview else {
            panic!("missing preview")
        };
        assert_eq!(sample, &format!("\"{}\"…", "界".repeat(PREVIEW_CHARS)));
        assert_eq!(panel.status, "Preview (truncated) · 257 replacement(s)");
        assert_eq!(
            panel.apply(&selection),
            Some("界".repeat(PREVIEW_CHARS + 1))
        );
        assert!(matches!(panel.preview, Preview::Ready { .. }));
        panel.preview("a\r\n\t\\n");
        assert!(
            matches!(&panel.preview, Preview::Ready { sample, .. } if sample == r#""界\r\n\t\\n""#)
        );
        assert!(click_label(&mut panel, size, "Word", false).is_none());
        assert!(panel.status.is_empty() && matches!(panel.preview, Preview::Edited { .. }));
        assert!(panel.apply("different selection").is_none());
    }

    #[test]
    fn regex_options_only_appear_in_regex_mode() {
        let mut panel = SearchReplacePanel::new();
        let ctx = egui::Context::default();
        for regex in [false, true, false] {
            panel.config.use_regex = regex;
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                assert!(panel.show_form(ui).is_none());
            });
            output.textures_delta.clear();
            for label in ["Line anchors", "Literal $"] {
                let visible = output.shapes.iter().any(|shape| {
                    matches!(&shape.shape, egui::Shape::Text(text) if text.galley.job.text == label)
                });
                assert_eq!(visible, regex, "{label}");
            }
        }
    }

    #[test]
    fn regex_options_change_the_preview_and_guard_its_selection_on_narrow_screens() {
        let mut panel = SearchReplacePanel::new();
        panel.toggle();
        panel.search_input = "^(猫)$".into();
        panel.replace_input = "$HOME/$1/$$".into();
        panel.options.replace_all = true;
        let selection = "猫\n犬\n猫";
        let size = egui::vec2(220.0, 360.0);
        assert!(click_label(&mut panel, size, "Regex", false).is_none());
        assert_eq!(panel.apply(selection).as_deref(), Some(selection));
        panel.preview(selection);
        assert!(click_label(&mut panel, size, "Line anchors", false).is_none());
        assert!(panel.status.is_empty() && matches!(panel.preview, Preview::Edited { .. }));
        assert_eq!(panel.apply(selection).as_deref(), Some("/猫/$\n犬\n/猫/$"));
        panel.preview(selection);
        assert!(click_label(&mut panel, size, "Literal $", false).is_none());
        assert!(panel.status.is_empty() && matches!(panel.preview, Preview::Edited { .. }));
        assert!(panel.apply("犬").is_none());
        // Even a second mode change must not clear the warning's guard.
        assert!(click_label(&mut panel, size, "Case", false).is_none());
        assert!(panel.apply(selection).is_none());
        panel.preview(selection);
        assert_eq!(panel.status, "Preview · 2 replacement(s)");
        assert!(matches!(&panel.preview, Preview::Ready { sample, .. }
            if sample == r#""$HOME/$1/$$\n犬\n$HOME/$1/$$""#));
        for label in ["Replace → Clipboard", "Type into terminal"] {
            assert!(click_label(&mut panel, size, label, false).is_some());
            assert_eq!(
                panel.apply(selection).as_deref(),
                Some("$HOME/$1/$$\n犬\n$HOME/$1/$$")
            );
        }
        assert!(click_label(&mut panel, size, "Regex", false).is_none());
        assert_eq!(panel.apply(selection).as_deref(), Some(selection));
        assert_eq!(panel.replace_input, "$HOME/$1/$$");
    }

    #[test]
    fn literal_regex_replacements_obey_byte_limits_and_safety_checks() {
        let mut panel = SearchReplacePanel::new();
        panel.config.use_regex = true;
        panel.literal_replacement = true;
        panel.search_input = "(猫)".into();
        let limit = crate::review_text::MAX_PROMPT_INSERT_BYTES;
        panel.replace_input = "$猫".repeat(limit / 4);
        assert!(panel.apply("猫猫").is_none());
        assert!(panel.status.contains("limit"));
        assert_eq!(panel.replace_input.len(), limit);
        assert_eq!(
            panel.apply("猫").as_deref(),
            Some(panel.replace_input.as_str())
        );
        panel.replace_input = "$1".into();
        assert_eq!(panel.apply("猫猫").as_deref(), Some("$1猫"));
        assert!(panel.apply("猫\u{202e}").is_none());
        assert!(panel.status.contains("visual-spoofing"));
        panel.replace_input = "$1\u{202e}".into();
        assert!(panel.apply("猫").is_none());
    }

    #[test]
    fn preview_follows_the_first_real_change_past_identical_captures() {
        let mut panel = SearchReplacePanel::new();
        panel.toggle();
        panel.config.use_regex = true;
        panel.options.replace_all = true;
        panel.search_input = "(猫)|狗".into();
        panel.replace_input = "$1".into();
        let prefix = "🌱".repeat(800);
        let selection = format!("猫{prefix}狗尾");
        panel.preview(&selection);
        let Preview::Ready {
            before: Some(before),
            sample,
            ..
        } = &panel.preview
        else {
            panic!("expected both sides")
        };
        assert!(matches!(&panel.preview, Preview::Ready { details, .. }
            if details == "First change at line 1, column 802 · 3209 → 3206 bytes"));
        let context = "🌱".repeat(PREVIEW_CONTEXT);
        assert_eq!(before, &format!("…\"{context}狗尾\""));
        assert_eq!(sample, &format!("…\"{context}尾\""));
        assert_eq!(panel.status, "Preview (truncated) · 2 replacement(s)");
        // The full source fingerprint still covers text outside the excerpt.
        assert!(panel.apply(&format!("狗{prefix}狗尾")).is_none());
    }

    #[test]
    fn preview_handles_tail_edits_and_clips_both_ends_even_with_multibyte_text() {
        let prefix = "中".repeat(600);
        let added = format!("{prefix}猫");
        for (a, b) in [(&prefix, &added), (&added, &prefix)] {
            let start = preview_change(a, b).start;
            assert_eq!(start, prefix.len() - PREVIEW_CONTEXT * '中'.len_utf8());
            assert_eq!(
                preview_sample(&prefix, start).0,
                format!("…\"{}\"", "中".repeat(PREVIEW_CONTEXT))
            );
            assert!(preview_sample(&added, start).0.ends_with("猫\""));
        }
        let original = format!("{prefix}猫{prefix}");
        let modified = format!("{prefix}狗{prefix}");
        let start = preview_change(&original, &modified).start;
        for (text, changed) in [(original, '猫'), (modified, '狗')] {
            let (quoted, clipped) = preview_sample(&text, start);
            assert!(clipped && quoted.starts_with("…\"") && quoted.ends_with("\"…"));
            assert_eq!(quoted.chars().nth(PREVIEW_CONTEXT + 2), Some(changed));
            assert_eq!(quoted.chars().count(), PREVIEW_CHARS + 4);
        }
    }

    #[test]
    fn preview_reports_scalar_coordinates_and_full_utf8_sizes() {
        for (pattern, replacement, text, expected) in [
            (
                "狗",
                "cat",
                "猫\r\n🌱e\u{301}狗",
                "First change at line 2, column 4 · 15 → 15 bytes",
            ),
            (
                "狗",
                "",
                "犬\n狗",
                "First change at line 2, column 1 · 7 → 4 bytes",
            ),
            (
                r"\z",
                "雪",
                "犬\n",
                "First change at line 2, column 1 · 4 → 7 bytes",
            ),
            (
                "(猫)|狗",
                "$1",
                "猫\n猫狗",
                "First change at line 2, column 2 · 10 → 7 bytes",
            ),
            (
                "犬",
                "",
                "犬",
                "First change at line 1, column 1 · 3 → 0 bytes",
            ),
            (
                "猫",
                "猫尾",
                "猫",
                "First change at line 1, column 2 · 3 → 6 bytes",
            ),
            ("猫", "猫", "猫", "3 bytes"),
            ("雪", "犬", "猫", "3 bytes"),
        ] {
            let mut panel = SearchReplacePanel::new();
            panel.config.use_regex = true;
            panel.options.replace_all = true;
            panel.search_input = pattern.into();
            panel.replace_input = replacement.into();
            panel.preview(text);
            let Preview::Ready { details, .. } = &panel.preview else {
                panic!("expected details for {pattern}, got {}", panel.status);
            };
            assert_eq!(details, expected, "{pattern} in {text:?}");
        }
    }

    #[test]
    fn unchanged_preview_shows_one_sample_and_preserves_match_count() {
        let mut panel = SearchReplacePanel::new();
        panel.search_input = "word".into();
        panel.replace_input = "word".into();
        for (text, count) in [("word", 1), ("other", 0)] {
            panel.preview(text);
            let Preview::Ready { before, sample, .. } = &panel.preview else {
                panic!("expected unchanged sample")
            };
            assert!(before.is_none());
            assert_eq!(sample, &format!("\"{text}\""));
            assert_eq!(
                panel.status,
                format!("Preview (unchanged) · {count} replacement(s)")
            );
        }
    }

    #[test]
    fn controls_removed_by_regex_are_visible_only_as_escapes_in_before() {
        let mut panel = SearchReplacePanel::new();
        panel.config.use_regex = true;
        panel.search_input = "(?s).+".into();
        panel.preview("\n\t\"\u{1b}\u{85}\u{202e}\u{2028}");
        let Preview::Ready {
            before: Some(before),
            sample,
            ..
        } = &panel.preview
        else {
            panic!("expected empty result and escaped source")
        };
        assert_eq!(before, r#""\n\t\"\u{1b}\u{85}\u{202e}\u{2028}""#);
        assert_eq!(sample, "\"\"");
        assert_eq!(panel.status, "Preview (empty) · 1 replacement(s)");
    }

    #[test]
    fn preview_keeps_write_buttons_reachable_on_narrow_screens() {
        let mut panel = SearchReplacePanel::new();
        panel.toggle();
        panel.search_input = "a".into();
        panel.replace_input = "界".into();
        panel.options.replace_all = true;
        panel.preview(&"a".repeat(1024));
        let size = egui::vec2(220.0, 360.0);
        assert!(matches!(
            click_label(&mut panel, size, "Replace → Clipboard", false),
            Some(SearchReplaceAction::ReplaceToClipboard)
        ));
        assert!(matches!(
            click_label(&mut panel, size, "Type into terminal", false),
            Some(SearchReplaceAction::TypeIntoTerminal)
        ));
    }

    #[test]
    fn editing_either_field_removes_the_displayed_preview() {
        for field in ["find", "replace"] {
            let mut panel = SearchReplacePanel::new();
            panel.search_input = "cat".into();
            panel.replace_input = "dog".into();
            panel.preview("one cat");
            let ctx = egui::Context::default();
            for edited in [false, true] {
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        events: if edited {
                            vec![egui::Event::Text("s".into())]
                        } else {
                            vec![]
                        },
                        ..Default::default()
                    },
                    |ui| {
                        let id = ui.make_persistent_id(field);
                        ui.memory_mut(|memory| memory.request_focus(id));
                        assert!(panel.show_form(ui).is_none());
                    },
                );
                output.textures_delta.clear();
                let visible = output.shapes.iter().any(|shape| {
                    matches!(&shape.shape, egui::Shape::Text(text) if text.galley.job.text == r#""one dog""#)
                });
                assert_eq!(visible, !edited);
                assert_eq!(panel.status.is_empty(), edited);
            }
            assert!(panel.apply("changed selection").is_none());
        }
    }

    #[test]
    fn preview_rejects_a_changed_selection_until_reviewed_again() {
        let mut panel = SearchReplacePanel::new();
        panel.search_input = "x".into();
        let prefix = "a".repeat(PREVIEW_CHARS + 1);
        panel.preview(&format!("{prefix}x"));
        assert_eq!(panel.apply(&format!("{prefix}y")), None);
        assert!(panel.status.contains("Selection changed"));
        assert!(matches!(panel.preview, Preview::Stale));
        assert_eq!(panel.apply("x"), None);
        panel.preview("x");
        assert_eq!(panel.status, "Preview (empty) · 1 replacement(s)");
        assert_eq!(panel.apply("x").as_deref(), Some(""));
    }

    #[test]
    fn failed_copy_and_canceled_paste_retries_still_require_the_previewed_source() {
        for outcome in ["Clipboard is unavailable", "Paste canceled"] {
            let mut panel = SearchReplacePanel::new();
            panel.search_input = "cat".into();
            panel.replace_input = "dog".into();
            panel.preview("cat");
            assert_eq!(panel.apply("cat").as_deref(), Some("dog"));
            panel.status = outcome.into();
            assert_eq!(panel.apply("other cat"), None);
            assert_eq!(panel.apply("other cat"), None);
            panel.preview("other cat");
            assert_eq!(panel.apply("other cat").as_deref(), Some("other dog"));
        }
    }

    #[test]
    fn preview_errors_clear_samples_and_reopening_forgets_results() {
        let mut panel = SearchReplacePanel::new();
        panel.toggle();
        panel.config.use_regex = true;
        panel.search_input = "(cat)".into();
        panel.replace_input = "$1!".into();
        panel.preview("cat");
        assert!(matches!(&panel.preview, Preview::Ready { sample, .. } if sample == r#""cat!""#));
        panel.preview("cat\u{202e}");
        assert!(matches!(panel.preview, Preview::Stale));
        assert!(panel.status.contains("visual-spoofing"));
        assert!(panel.apply("other cat").is_none());
        panel.search_input = "[".into();
        panel.preview("cat");
        assert!(panel.status.starts_with("Invalid regex"));
        panel.search_input = "cat".into();
        panel.preview("cat");
        panel.toggle();
        panel.toggle();
        assert!(panel.status.is_empty() && matches!(panel.preview, Preview::Idle));
    }

    #[test]
    fn word_checkbox_excludes_longer_identifiers_and_combining_marks() {
        let mut panel = SearchReplacePanel::new();
        panel.options.replace_all = true;
        panel.search_input = "测试".into();
        panel.replace_input = "X".into();
        let text = "测试 测试用 _测试 测试\u{301}";
        assert_eq!(panel.apply(text).as_deref(), Some("X X用 _X X\u{301}"));
        assert!(click_label(&mut panel, egui::vec2(260.0, 420.0), "Word", false).is_none());
        assert!(panel.config.whole_word);
        assert_eq!(
            panel.apply(text).as_deref(),
            Some("X 测试用 _测试 测试\u{301}")
        );
        assert_eq!(panel.status, "1 replacement(s)");
    }

    #[test]
    fn oversized_results_preserve_both_fields_and_allow_a_smaller_retry() {
        let mut panel = SearchReplacePanel::new();
        panel.options.replace_all = true;
        panel.search_input = "中".into();
        panel.replace_input = "x".repeat(crate::review_text::MAX_PROMPT_INSERT_BYTES / 2 + 1);
        for use_regex in [false, true] {
            panel.config.use_regex = use_regex;
            let before = panel.replace_input.clone();
            assert!(panel.apply("中中").is_none());
            assert!(panel.status.contains("limit"));
            assert_eq!(panel.search_input, "中");
            assert_eq!(panel.replace_input, before);
            assert_eq!(panel.apply("中"), Some(before));
            assert_eq!(panel.status, "1 replacement(s)");
        }
    }

    #[test]
    fn empty_regex_find_does_not_insert_at_every_boundary() {
        let mut panel = SearchReplacePanel::new();
        panel.config.use_regex = true;
        panel.options.replace_all = true;
        panel.replace_input = "x".to_string();
        assert_eq!(panel.apply("abc").as_deref(), Some("abc"));
        assert_eq!(panel.status, "0 replacement(s)");
    }

    #[test]
    fn invalid_regex_status_is_bounded_and_recovers_after_edit() {
        let mut panel = SearchReplacePanel::new();
        panel.config.use_regex = true;
        panel.search_input = format!("{}(", "a".repeat(MAX_SEARCH_QUERY_BYTES - 1));
        assert!(panel.apply("abc").is_none());
        assert!(panel.status.starts_with("Invalid regex:"));
        assert!(panel.status.len() <= 160);
        assert!(!panel.status.chars().any(char::is_control));
        panel.search_input = "a".to_string();
        panel.replace_input = "x".to_string();
        assert_eq!(panel.apply("abc").as_deref(), Some("xbc"));
        assert_eq!(panel.status, "1 replacement(s)");
    }

    #[test]
    fn find_replace_fields_bound_and_apply_refuses_spoofing() {
        assert_eq!(bound_input_line("ok\n\u{1b}needle", 64), "okneedle");
        assert_eq!(bound_input_line("ok\u{202e}", 64), "ok\u{fffd}");
        assert!(replacement_output_is_unsafe("ok\u{fffd}"));
        let mut panel = SearchReplacePanel::new();
        panel.search_input = "ok\u{fffd}".to_string();
        panel.replace_input = "safe".to_string();
        assert!(panel.apply("okhidden").is_none());
        panel.search_input = "ok".to_string();
        panel.replace_input = "\u{202e}".to_string();
        assert!(panel.apply("ok").is_none());
        panel.replace_input = "yes".to_string();
        assert_eq!(panel.apply("ok").as_deref(), Some("yes"));
    }
}
