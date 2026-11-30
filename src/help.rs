//! 快捷键帮助面板模块

use crate::theme::ThemeExt as _;

use egui::{Color32, RichText, Window};

use crate::command_palette::{CommandCategory, CommandPalette};
use crate::keybindings::{Command, KeyBindings};
use crate::theme::Theme;

/// 帮助面板状态
#[derive(Debug, Clone)]
pub struct HelpPanel {
    pub is_open: bool,
    pub query: String,
    needs_focus: bool,
}

impl HelpPanel {
    pub fn new() -> Self {
        HelpPanel {
            is_open: false,
            query: String::new(),
            needs_focus: false,
        }
    }

    pub fn toggle(&mut self) {
        self.is_open = !self.is_open;
        if self.is_open {
            self.query.clear();
            self.needs_focus = true;
        }
    }

    /// 渲染帮助面板：实时从命令列表 + 当前快捷键绑定生成，跟随主题配色，支持即时搜索与键帽显示
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        open: &mut bool,
        palette: &CommandPalette,
        keybindings: &KeyBindings,
        theme: &Theme,
    ) {
        if !*open {
            return;
        }

        let text_color = crate::glass_shell::rgba(crate::glass_shell::token::TEXT);
        let dim_color = crate::glass_shell::rgba(crate::glass_shell::token::MUTED_TEXT);
        let border_color = crate::glass_shell::rgba(crate::glass_shell::token::BORDER);
        let accent = crate::glass_shell::paint_color(crate::glass_shell::color::ACCENT);
        let palette_binding = keybindings
            .pretty_bindings_for(&Command::CommandPaletteToggle.to_string())
            .join(" / ");
        let help_binding = keybindings
            .pretty_bindings_for(&Command::HelpToggle.to_string())
            .join(" / ");

        let categories = [
            CommandCategory::Session,
            CommandCategory::Edit,
            CommandCategory::Search,
            CommandCategory::Terminal,
            CommandCategory::Window,
            CommandCategory::Config,
        ];

        let screen = ctx.content_rect();
        let scrim = egui::Area::new(egui::Id::new("help_panel_scrim"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .movable(false)
            .show(ctx, |ui| {
                ui.set_min_size(screen.size());
                ui.set_max_size(screen.size());
                ui.painter().rect_filled(
                    screen,
                    0.0,
                    Color32::from_rgba_unmultiplied(4, 9, 18, 108),
                );
                ui.allocate_rect(screen, egui::Sense::click())
            });
        if scrim.inner.clicked() {
            *open = false;
            return;
        }

        let draw_keycap = |ui: &mut egui::Ui, text: &str, fg: Color32, is_bound: bool| {
            let cell_width = 216.0;
            ui.allocate_ui_with_layout(
                egui::vec2(cell_width, 20.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    if is_bound {
                        egui::Frame::NONE
                            .fill(Color32::from_rgba_unmultiplied(255, 255, 255, 16))
                            .stroke(egui::Stroke::new(1.0, border_color))
                            .corner_radius(egui::CornerRadius::same(4))
                            .inner_margin(egui::Margin::symmetric(6, 2))
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(text)
                                            .monospace()
                                            .size(
                                                (crate::theme::workspace_font_size(ui) - 0.5)
                                                    .max(9.0),
                                            )
                                            .color(fg),
                                    )
                                    .truncate(),
                                );
                            });
                    } else {
                        ui.add(
                            egui::Label::new(
                                RichText::new(text)
                                    .monospace()
                                    .size((crate::theme::workspace_font_size(ui) - 0.5).max(9.0))
                                    .color(dim_color),
                            )
                            .truncate(),
                        );
                    }
                },
            );
        };

        let width = (screen.width() - 48.0).clamp(380.0, 700.0);
        let height = (screen.height() - 80.0).clamp(300.0, 560.0);
        let mut close_requested = false;

        Window::new("⌨  Keybindings")
            .order(egui::Order::Foreground)
            .open(open)
            .default_size([width, height])
            .default_pos(egui::pos2(
                screen.center().x - width * 0.5,
                screen.top() + (screen.height() * 0.10).max(24.0),
            ))
            .resizable(true)
            .collapsible(false)
            .frame(crate::theme::workspace_frame(12))
            .show(ctx, |ui| {
                if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    close_requested = true;
                }
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Ember keyboard shortcuts")
                            .size(16.0)
                            .strong()
                            .color(text_color),
                    );
                });
                ui.label(
                    RichText::new(
                        "Start here: discover commands in the palette, or filter shortcuts below.",
                    )
                    .size(11.5)
                    .color(dim_color),
                );
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.label(RichText::new("🔍").color(accent));
                    let filter_resp = ui.add_sized(
                        [ui.available_width(), ui.spacing().interact_size.y],
                        egui::TextEdit::singleline(&mut self.query)
                            .hint_text("Filter shortcuts, commands, or key chords…"),
                    );
                    if self.needs_focus {
                        filter_resp.request_focus();
                        self.needs_focus = false;
                    }
                });
                ui.add_space(4.0);
                ui.separator();

                let needle = self.query.trim().to_ascii_lowercase();
                let matches_query = |a: &str, b: &str| {
                    needle.is_empty()
                        || a.to_ascii_lowercase().contains(&needle)
                        || b.to_ascii_lowercase().contains(&needle)
                };

                let mut total_shown = 0usize;
                let scroll_height = (ui.available_height() - 32.0).max(120.0);
                egui::ScrollArea::vertical()
                    .max_height(scroll_height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if needle.is_empty() {
                            ui.horizontal(|ui| {
                                draw_keycap(ui, &palette_binding, accent, true);
                                ui.label(
                                    RichText::new(
                                        "Open the command palette and search every command",
                                    )
                                    .color(text_color),
                                );
                            });
                            ui.horizontal(|ui| {
                                draw_keycap(ui, &help_binding, accent, true);
                                ui.label(
                                    RichText::new("Open or close this shortcut help")
                                        .color(text_color),
                                );
                            });
                            ui.separator();
                        }

                        for category in categories {
                            let cat_color = Self::category_color(category, theme);

                            let mut bound: Vec<(String, String)> = Vec::new();
                            let mut unbound: Vec<(String, String)> = Vec::new();
                            for c in palette
                                .all_commands()
                                .iter()
                                .filter(|c| c.category == category)
                            {
                                let id = c.command.to_string();
                                let binds = keybindings.pretty_bindings_for(&id);
                                if binds.is_empty() {
                                    if matches_query(&c.name, &id) {
                                        unbound.push((c.name.clone(), id));
                                    }
                                } else {
                                    let joined = binds.join(" / ");
                                    if matches_query(&c.name, &joined)
                                        || matches_query(&id, &joined)
                                    {
                                        bound.push((c.name.clone(), joined));
                                    }
                                }
                            }
                            bound.sort();
                            unbound.sort();

                            if bound.is_empty() && unbound.is_empty() {
                                continue;
                            }
                            total_shown += bound.len() + unbound.len();

                            ui.add_space(6.0);
                            egui::Frame::NONE
                                .fill(cat_color.gamma_multiply(0.14))
                                .stroke(egui::Stroke::new(1.0, cat_color.gamma_multiply(0.32)))
                                .corner_radius(egui::CornerRadius::same(6))
                                .inner_margin(egui::Margin::symmetric(8, 2))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(category.to_string())
                                            .size(11.5)
                                            .strong()
                                            .color(cat_color),
                                    );
                                });
                            ui.add_space(4.0);

                            for (name, keys) in bound {
                                ui.horizontal(|ui| {
                                    draw_keycap(ui, &keys, cat_color, true);
                                    ui.label(RichText::new(name).color(text_color));
                                });
                            }
                            for (name, id) in unbound {
                                ui.horizontal(|ui| {
                                    draw_keycap(ui, &id, dim_color, false);
                                    ui.label(RichText::new(name).color(dim_color));
                                });
                            }
                        }

                        // 块选择的上下文键不是 `Command`,不会出现在上面的分类表里
                        let block_hints: Vec<_> = crate::block_mode::BLOCK_MODE_KEY_HINTS
                            .iter()
                            .copied()
                            .filter(|(keys, desc)| matches_query(keys, desc))
                            .collect();
                        if !block_hints.is_empty() {
                            total_shown += block_hints.len();
                            let block_color =
                                Self::category_color(CommandCategory::Terminal, theme);
                            ui.add_space(8.0);
                            egui::Frame::NONE
                                .fill(block_color.gamma_multiply(0.14))
                                .stroke(egui::Stroke::new(1.0, block_color.gamma_multiply(0.32)))
                                .corner_radius(egui::CornerRadius::same(6))
                                .inner_margin(egui::Margin::symmetric(8, 2))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new("Command block selection (context keys)")
                                            .size(11.5)
                                            .strong()
                                            .color(block_color),
                                    );
                                });
                            ui.add_space(4.0);
                            for (keys, description) in block_hints {
                                ui.horizontal(|ui| {
                                    draw_keycap(ui, keys, block_color, true);
                                    ui.label(RichText::new(description).color(text_color));
                                });
                            }
                        }

                        if total_shown == 0 {
                            ui.add_space(28.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    RichText::new("No shortcuts match your filter")
                                        .color(dim_color),
                                );
                            });
                        }
                    });

                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "More commands in palette ({palette_binding}) · Esc Close"
                        ))
                        .size(10.5)
                        .color(dim_color),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let count_label = if total_shown == 1 {
                            "1 shortcut".to_owned()
                        } else {
                            format!("{total_shown} shortcuts")
                        };
                        ui.label(RichText::new(count_label).size(10.0).color(dim_color));
                    });
                });
            });

        if close_requested {
            *open = false;
        }
    }

    fn category_color(category: CommandCategory, theme: &Theme) -> Color32 {
        let p = &theme.palette;
        let rgb = match category {
            CommandCategory::Session => p.session_color,
            CommandCategory::Edit => p.edit_color,
            CommandCategory::Search => p.search_color,
            CommandCategory::Terminal => p.terminal_color,
            CommandCategory::Window => p.window_color,
            CommandCategory::Config => p.window_color,
        };
        Theme::rgb_to_color32(rgb)
    }
}

impl Default for HelpPanel {
    fn default() -> Self {
        Self::new()
    }
}
