// 查找替换面板 UI（引擎逻辑见 search_replace.rs）
//
// 语义：终端 scrollback 是只读程序输出，原地替换无意义。
// 本面板对「当前选中文本」做查找替换，默认把结果复制到剪贴板；
// 也可显式发送到 PTY（不带回车，避免误执行）。

use crate::search::MAX_SEARCH_QUERY_BYTES;
use crate::search_replace::{ReplaceOptions, SearchAndReplaceEngine, SearchConfig};
use crate::theme::Theme;
use eframe::egui;

fn bound_field(text: impl Into<String>, max_bytes: usize) -> String {
    let mut text: String = text
        .into()
        .chars()
        .filter_map(|character| {
            if character.is_control() {
                None
            } else if jterm_core::review_input::is_visual_spoofing_character(character) {
                Some('\u{fffd}')
            } else {
                Some(character)
            }
        })
        .collect();
    if text.len() > max_bytes {
        let mut end = max_bytes;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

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
    /// 对选中文本替换后复制到剪贴板
    ReplaceToClipboard,
    /// 对选中文本替换后发送到 PTY（不带换行）
    TypeIntoTerminal,
}

pub struct SearchReplacePanel {
    pub is_open: bool,
    pub search_input: String,
    pub replace_input: String,
    pub config: SearchConfig,
    pub options: ReplaceOptions,
    pub status: String,
    pub needs_focus: bool,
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
        }
    }

    pub fn toggle(&mut self) {
        self.is_open = !self.is_open;
        if self.is_open {
            self.needs_focus = true;
        }
    }

    /// 渲染面板。返回调用方需要执行的动作（若用户点击了某个按钮）。
    #[allow(deprecated)]
    pub fn show(&mut self, ctx: &egui::Context, _theme: &Theme) -> Option<SearchReplaceAction> {
        if !self.is_open {
            return None;
        }

        let mut action = None;

        let accent = crate::glass_shell::paint_color(crate::glass_shell::color::ACCENT);
        let text_color = crate::glass_shell::rgba(crate::glass_shell::token::TEXT);
        let dim_color = crate::glass_shell::rgba(crate::glass_shell::token::MUTED_TEXT);

        let modal_response = egui::Modal::new(egui::Id::new("find_replace_modal"))
            .frame(crate::theme::workspace_frame(12))
            .show(ctx, |ui| {
                ui.set_width(370.0_f32.min((ctx.viewport_rect().width() - 32.0).max(240.0)));
                if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
                    self.is_open = false;
                }
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("⇄").color(accent));
                    ui.label(
                        egui::RichText::new("Find & Replace")
                            .strong()
                            .color(text_color),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .button("✕")
                            .on_hover_text("Close Find & Replace (Esc)")
                            .clicked()
                        {
                            self.is_open = false;
                        }
                    });
                });
                ui.add_space(4.0);

                egui::Grid::new("find_replace_grid")
                    .num_columns(2)
                    .spacing([8.0, 6.0])
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new("Find:").color(dim_color));
                        self.search_input = bound_field(
                            std::mem::take(&mut self.search_input),
                            MAX_SEARCH_QUERY_BYTES,
                        );
                        let find_resp = ui.add(
                            egui::TextEdit::singleline(&mut self.search_input)
                                .hint_text("Pattern to match…")
                                .desired_width(f32::INFINITY),
                        );
                        if find_resp.changed() {
                            self.search_input = bound_field(
                                std::mem::take(&mut self.search_input),
                                MAX_SEARCH_QUERY_BYTES,
                            );
                        }
                        if self.needs_focus {
                            ui.memory_mut(|m| m.request_focus(find_resp.id));
                            self.needs_focus = false;
                        }
                        ui.end_row();

                        ui.label(egui::RichText::new("Replace:").color(dim_color));
                        self.replace_input = bound_field(
                            std::mem::take(&mut self.replace_input),
                            crate::review_text::MAX_PROMPT_INSERT_BYTES,
                        );
                        let replace_resp = ui.add(
                            egui::TextEdit::singleline(&mut self.replace_input)
                                .hint_text("Replacement text…")
                                .desired_width(f32::INFINITY),
                        );
                        if replace_resp.changed() {
                            self.replace_input = bound_field(
                                std::mem::take(&mut self.replace_input),
                                crate::review_text::MAX_PROMPT_INSERT_BYTES,
                            );
                        }
                        ui.end_row();
                    });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.config.use_regex, "Regex");
                    ui.checkbox(&mut self.config.case_sensitive, "Case");
                    ui.checkbox(&mut self.options.replace_all, "All");
                });

                ui.separator();

                let can_apply = !self.search_input.is_empty();
                ui.horizontal(|ui| {
                    let clip_btn = if can_apply {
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
                        .add_enabled(can_apply, clip_btn)
                        .on_hover_text(
                            "Replace within the current selection and copy the result to clipboard",
                        )
                        .clicked()
                    {
                        action = Some(SearchReplaceAction::ReplaceToClipboard);
                    }
                    if ui
                        .add_enabled(can_apply, egui::Button::new("Type into terminal"))
                        .on_hover_text("Insert replaced text at the prompt for review (no newline)")
                        .clicked()
                    {
                        action = Some(SearchReplaceAction::TypeIntoTerminal);
                    }
                });

                if !self.status.is_empty() {
                    ui.add_space(2.0);
                    let status_color = if self.status.ends_with("replacement(s)") {
                        egui::Color32::from_rgb(132, 232, 168)
                    } else if self.status == "No selection" {
                        egui::Color32::from_rgb(245, 198, 108)
                    } else {
                        egui::Color32::from_rgb(252, 148, 148)
                    };
                    ui.label(
                        egui::RichText::new(&self.status)
                            .size(crate::theme::workspace_font_size(ui))
                            .color(status_color),
                    );
                }

                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new("Runs on current selection · Esc close")
                        .size((crate::theme::workspace_font_size(ui) - 0.5).max(9.0))
                        .color(dim_color),
                );
            });
        if modal_response.should_close() {
            self.is_open = false;
        }

        action
    }

    /// 对给定文本执行替换，更新状态，返回替换后的文本（失败返回 None）。
    pub fn apply(&mut self, text: &str) -> Option<String> {
        if replacement_output_is_unsafe(&self.search_input)
            || replacement_output_is_unsafe(&self.replace_input)
        {
            self.status =
                "find or replace contains control or visual-spoofing characters".to_string();
            return None;
        }
        match SearchAndReplaceEngine::search_and_replace(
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
        assert_eq!(bound_field("ok\n\u{1b}needle", 64), "okneedle");
        assert_eq!(bound_field("ok\u{202e}", 64), "ok\u{fffd}");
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
