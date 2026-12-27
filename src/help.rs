//! 快捷键帮助面板模块

use crate::theme::ThemeExt as _;

use egui::{Color32, RichText, Window};

use crate::command_palette::{chinese_aliases, CommandCategory, CommandPalette};
use crate::keybindings::{Command, KeyBindings};
use crate::theme::Theme;

use crate::review_text::{bounded_picker_filter, contains_spoofing_or_replacement};

const FIND_KEYS: &[(&str, &str)] = &[
    ("F3", "Go to the next match"),
    ("Shift+F3", "Go to the previous match"),
    ("Alt+Home", "Go to the first match"),
    ("Alt+End", "Go to the last match"),
    (
        "Alt+PageUp",
        "Go to the last match on the previous matching row",
    ),
    (
        "Alt+PageDown",
        "Go to the first match on the next matching row",
    ),
];

const HISTORY_KEYS: &[(&str, &str)] = &[
    (
        "F2",
        "Toggle Failed to show commands with a nonzero exit status",
    ),
    (
        "F3",
        "Toggle Unique to see match counts per command and folder.",
    ),
    (
        "F4",
        "Toggle Folder for this exact directory. Use under:/path to include subdirectories.",
    ),
    ("F5", "Refresh history and keep the current filters"),
    (
        "F6",
        "Toggle Frequent to rank commands by matching runs per folder",
    ),
    ("Alt+Home / Alt+End", "Jump to the first or last result"),
    (
        "Alt+PageUp / Alt+PageDown",
        "Go to the previous or next page",
    ),
    (
        "Enter",
        "Fill the prompt for review without running the command",
    ),
    (
        "Ctrl+Enter",
        "Copy the full command and leave the prompt unchanged",
    ),
];

#[derive(Debug, Clone)]
struct Shortcut {
    category: CommandCategory,
    context: Option<&'static str>,
    name: String,
    localized_name: Option<String>,
    id: String,
    keys: String,
    search: String,
}

impl Shortcut {
    fn context_rows(
        category: CommandCategory,
        title: &'static str,
        aliases: &'static str,
        hints: impl Iterator<Item = &'static (&'static str, &'static str)>,
    ) -> impl Iterator<Item = Self> {
        hints.map(move |&(keys, description)| Self {
            category,
            context: Some(title),
            name: description.to_owned(),
            localized_name: None,
            id: String::new(),
            keys: keys.to_owned(),
            search: format!("{title}\n{aliases}\n{keys}\n{description}").to_ascii_lowercase(),
        })
    }
}

#[derive(Debug, Clone)]
struct ShortcutIndex {
    bindings: KeyBindings,
    rows: Vec<Shortcut>,
    palette_keys: String,
    help_keys: String,
}

impl ShortcutIndex {
    fn new(palette: &CommandPalette, bindings: &KeyBindings) -> Self {
        let mut labels = bindings.pretty_binding_labels();
        let palette_keys = labels
            .get(&Command::CommandPaletteToggle.to_string())
            .cloned()
            .unwrap_or_default();
        let help_keys = labels
            .get(&Command::HelpToggle.to_string())
            .cloned()
            .unwrap_or_default();
        let mut rows: Vec<_> = palette
            .all_commands()
            .iter()
            .map(|command| {
                let id = command.command.to_string();
                let keys = labels.remove(&id).unwrap_or_default();
                let aliases = chinese_aliases(&command.command);
                let mut search = format!("{}\n{id}\n{keys}", command.name).to_ascii_lowercase();
                for alias in aliases {
                    search.push('\n');
                    search.push_str(alias);
                }
                Shortcut {
                    category: command.category,
                    context: None,
                    name: command.name.clone(),
                    localized_name: aliases
                        .first()
                        .map(|title| format!("{title} · {}", command.name)),
                    id,
                    keys,
                    search,
                }
            })
            .collect();
        rows.sort_by(|a, b| {
            (a.category, a.keys.is_empty(), &a.name, &a.keys, &a.id).cmp(&(
                b.category,
                b.keys.is_empty(),
                &b.name,
                &b.keys,
                &b.id,
            ))
        });
        // Index fixed gestures once alongside the catalog. Only Find's
        // fallback keys yield to a binding while its query has focus.
        rows.extend(Shortcut::context_rows(
            CommandCategory::Terminal,
            "Command block selection (context keys)",
            "命令块选择",
            crate::block_mode::BLOCK_MODE_KEY_HINTS.iter(),
        ));
        rows.extend(Shortcut::context_rows(
            CommandCategory::Search,
            "Find query field (context keys)",
            "查找 搜索",
            FIND_KEYS
                .iter()
                .filter(|(keys, _)| !bindings.bindings.contains_key(&keys.to_ascii_lowercase())),
        ));
        rows.extend(Shortcut::context_rows(
            CommandCategory::Search,
            "Command history (context keys)",
            "命令历史 历史命令",
            HISTORY_KEYS.iter(),
        ));
        Self {
            bindings: bindings.clone(),
            rows,
            palette_keys,
            help_keys,
        }
    }
}

#[derive(Default)]
struct ShortcutFilter<'a> {
    category: Option<CommandCategory>,
    bound: Option<bool>,
    ids: Vec<&'a str>,
    words: Vec<&'a str>,
}

impl<'a> ShortcutFilter<'a> {
    fn parse(query: &'a str) -> Option<Self> {
        if contains_spoofing_or_replacement(query) {
            return None;
        }
        let mut filter = Self::default();
        for word in query.split_whitespace() {
            match word.split_once([':', '：']) {
                Some(("cat" | "分类", value)) => {
                    let category = CommandCategory::parse(value)?;
                    if filter
                        .category
                        .replace(category)
                        .is_some_and(|old| old != category)
                    {
                        return None;
                    }
                }
                Some(("bound" | "绑定", value)) => {
                    let bound = match value {
                        "yes" | "有" => true,
                        "no" | "无" => false,
                        _ => return None,
                    };
                    if filter.bound.replace(bound).is_some_and(|old| old != bound) {
                        return None;
                    }
                }
                Some(("id" | "标识", value)) => {
                    if value.is_empty()
                        || value.starts_with(':')
                        || value.contains("::")
                        || !value
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':'))
                    {
                        return None;
                    }
                    filter.ids.push(value);
                }
                _ => filter.words.push(word),
            }
        }
        Some(filter)
    }

    fn matches(&self, row: &Shortcut) -> bool {
        // Contextual gestures have no configurable command or binding state.
        if row.context.is_some() && (self.bound.is_some() || !self.ids.is_empty()) {
            return false;
        }
        self.category
            .is_none_or(|category| row.category == category)
            && self.bound.is_none_or(|bound| bound != row.keys.is_empty())
            && self.ids.iter().all(|id| row.id.contains(id))
            && self.words.iter().all(|word| row.search.contains(word))
    }
}

/// 帮助面板状态
#[derive(Debug, Clone)]
pub struct HelpPanel {
    pub is_open: bool,
    pub query: String,
    needs_focus: bool,
    index: Option<ShortcutIndex>,
}

impl HelpPanel {
    pub fn new() -> Self {
        HelpPanel {
            is_open: false,
            query: String::new(),
            needs_focus: false,
            index: None,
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
        // Commands are immutable. In-place key edits and complete reloads
        // both invalidate the reverse lookup, even with the same key count.
        if self
            .index
            .as_ref()
            .is_none_or(|index| index.bindings.bindings != keybindings.bindings)
        {
            self.index = Some(ShortcutIndex::new(palette, keybindings));
        }
        let index = self.index.as_ref().expect("shortcut index initialized");
        let palette_binding = index.palette_keys.as_str();
        let help_binding = index.help_keys.as_str();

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

        let draw_keycap = |ui: &mut egui::Ui, text: &str, fg: Color32, is_bound: bool, width| {
            ui.allocate_ui_with_layout(
                egui::vec2(width, 0.0),
                egui::Layout::left_to_right(egui::Align::Min),
                |ui| {
                    ui.set_width(width);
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
                                    .wrap(),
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
                            .wrap(),
                        );
                    }
                },
            );
        };
        let shortcut_row =
            |ui: &mut egui::Ui, keys: &str, name: &str, key_color, name_color, bound| {
                let available = ui.available_width().max(1.0);
                let compact = available < 18.0 * crate::theme::workspace_font_size(ui);
                let description = || egui::Label::new(RichText::new(name).color(name_color)).wrap();
                if compact {
                    draw_keycap(ui, keys, key_color, bound, available);
                    ui.add(description());
                    ui.add_space(4.0);
                } else {
                    ui.horizontal_top(|ui| {
                        draw_keycap(ui, keys, key_color, bound, (available * 0.42).min(216.0));
                        ui.add(description());
                    });
                }
            };

        let bounds = screen.shrink(8.0_f32.min(screen.size().min_elem() / 4.0));
        let compact_window = bounds.width() < 420.0 || bounds.height() < 360.0;
        let default_width =
            (bounds.width() - if compact_window { 0.0 } else { 32.0 }).clamp(1.0, 700.0);
        let default_height =
            (bounds.height() - if compact_window { 0.0 } else { 64.0 }).clamp(1.0, 560.0);
        let top = if compact_window {
            bounds.top()
        } else {
            (screen.top() + (screen.height() * 0.10).max(24.0))
                .min(bounds.bottom() - default_height)
        };
        let mut close_requested = false;
        let title = if compact_window {
            "Shortcuts"
        } else {
            "⌨  Keybindings"
        };
        let margin = if compact_window { 6 } else { 12 };

        Window::new(title)
            .id(egui::Id::new("⌨  Keybindings"))
            .order(egui::Order::Foreground)
            .open(open)
            .default_size([default_width, default_height])
            .default_pos(egui::pos2(screen.center().x - default_width * 0.5, top))
            .max_size(bounds.size())
            .constrain_to(bounds)
            .resizable(true)
            .collapsible(false)
            .frame(crate::theme::workspace_frame(margin))
            .show(ctx, |ui| {
                if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    close_requested = true;
                }
                let compact_body = ui.available_width() < 380.0 || ui.available_height() < 260.0;
                // Resizing can change the optional widgets around the filter. Keep its focus ID stable.
                let filter_id = ui.make_persistent_id("shortcut-help-filter");
                if !compact_body {
                    ui.label(
                        RichText::new("Ember keyboard shortcuts")
                            .size(16.0)
                            .strong()
                            .color(text_color),
                    );
                    ui.label(
                        RichText::new(
                            "Combine filters like cat:terminal bound:no id:block: or 分类：搜索 查找",
                        )
                        .size(11.5)
                        .color(dim_color),
                    );
                    ui.add_space(6.0);
                }

                let filter = egui::TextEdit::singleline(&mut self.query).id(filter_id);
                let filter_resp = if compact_body {
                    ui.add(
                        filter
                            .hint_text("Filter shortcuts")
                            .desired_width(f32::INFINITY),
                    )
                } else {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("🔍").color(accent));
                        ui.add_sized(
                            [ui.available_width(), ui.spacing().interact_size.y],
                            filter.hint_text("Filter shortcuts, commands, or key chords…"),
                        )
                    })
                    .inner
                };
                let changed = filter_resp.changed() || self.needs_focus;
                if changed {
                    self.query = bounded_picker_filter(&self.query);
                }
                if self.needs_focus {
                    filter_resp.request_focus();
                    self.needs_focus = false;
                }
                ui.add_space(4.0);
                ui.separator();

                let needle = self.query.trim().to_ascii_lowercase();
                let filter = ShortcutFilter::parse(&needle);
                let localized = !needle.is_ascii();

                let mut total_shown = 0usize;
                let scroll_height = (ui.available_height() - 22.0).max(1.0);
                let mut scroll = egui::ScrollArea::vertical()
                    .id_salt("shortcut-help-results")
                    .max_height(scroll_height)
                    .min_scrolled_height(0.0)
                    .auto_shrink([false, false]);
                if changed {
                    scroll = scroll.vertical_scroll_offset(0.0);
                }
                scroll.show(ui, |ui| {
                    let Some(filter) = filter else {
                        ui.label("Invalid filter. Try cat:terminal, bound:yes, bound:no or id:block:");
                        return;
                    };
                    if needle.is_empty() {
                        if !palette_binding.is_empty() {
                            shortcut_row(
                                ui,
                                palette_binding,
                                "Open the command palette and search every command",
                                accent,
                                text_color,
                                true,
                            );
                        }
                        if !help_binding.is_empty() {
                            shortcut_row(
                                ui,
                                help_binding,
                                "Open or close this shortcut help",
                                accent,
                                text_color,
                                true,
                            );
                        }
                        ui.separator();
                    }

                    for group in index.rows.chunk_by(|a, b| {
                        a.category == b.category && a.context == b.context
                    }) {
                        let mut rows = group.iter().filter(|row| filter.matches(row)).peekable();
                        let Some(first) = rows.peek() else {
                            continue;
                        };
                        let category = first.category;
                        let title = first.context.unwrap_or_else(|| {
                            if localized { category.chinese_name() } else { category.name() }
                        });
                        let cat_color = Self::category_color(category, theme);
                        ui.add_space(6.0);
                        egui::Frame::NONE
                            .fill(cat_color.gamma_multiply(0.14))
                            .stroke(egui::Stroke::new(1.0, cat_color.gamma_multiply(0.32)))
                            .corner_radius(egui::CornerRadius::same(6))
                            .inner_margin(egui::Margin::symmetric(8, 2))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(title)
                                        .size(11.5)
                                        .strong()
                                        .color(cat_color),
                                );
                            });
                        ui.add_space(4.0);

                        for row in rows {
                            total_shown += 1;
                            let name = if localized {
                                row.localized_name.as_deref().unwrap_or(&row.name)
                            } else {
                                &row.name
                            };
                            if row.keys.is_empty() {
                                shortcut_row(ui, &row.id, name, dim_color, dim_color, false);
                            } else {
                                shortcut_row(ui, &row.keys, name, cat_color, text_color, true);
                            }
                        }
                    }

                    if total_shown == 0 {
                        ui.add_space(if compact_body { 6.0 } else { 28.0 });
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new("No shortcuts match your filter").color(dim_color),
                            );
                        });
                    }
                });

                ui.separator();
                let footer = if compact_body || palette_binding.is_empty() {
                    "Esc Close".to_owned()
                } else {
                    format!("More commands in palette ({palette_binding}) · Esc Close")
                };
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), 0.0),
                    egui::Layout::right_to_left(egui::Align::Min),
                    |ui| {
                        let count_label = if total_shown == 1 {
                            "1 shortcut".to_owned()
                        } else {
                            format!("{total_shown} shortcuts")
                        };
                        ui.label(RichText::new(count_label).size(10.0).color(dim_color));
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), |ui| {
                            ui.add(
                                egui::Label::new(RichText::new(footer).size(10.5).color(dim_color))
                                    .truncate(),
                            );
                        });
                    },
                );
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

#[cfg(test)]
mod tests {
    use super::*;

    fn matches<'a>(index: &'a ShortcutIndex, query: &str) -> Vec<&'a Shortcut> {
        let query = bounded_picker_filter(query).to_ascii_lowercase();
        let filter = ShortcutFilter::parse(&query).unwrap();
        index
            .rows
            .iter()
            .filter(|row| filter.matches(row))
            .collect()
    }

    fn matching_ids<'a>(index: &'a ShortcutIndex, query: &str) -> Vec<&'a str> {
        matches(index, query)
            .into_iter()
            .filter(|row| row.context.is_none())
            .map(|row| row.id.as_str())
            .collect()
    }

    #[test]
    fn category_filters_share_palette_labels_and_combine_with_chords() {
        let catalog = CommandPalette::new();
        let index = ShortcutIndex::new(&catalog, &KeyBindings::default_bindings());
        for category in CommandCategory::ALL {
            let english = matching_ids(&index, &format!("CAT:{}", category.name()));
            let chinese = matching_ids(&index, &format!("分类：{}", category.chinese_name()));
            assert_eq!(english, chinese);
            assert_eq!(
                english.len(),
                catalog
                    .all_commands()
                    .iter()
                    .filter(|cmd| cmd.category == category)
                    .count()
            );
        }
        assert_eq!(
            matching_ids(
                &index,
                "分类：终端 绑定：有 标识：block: 查找命令块 Ctrl+Shift+G"
            ),
            ["block:search"]
        );
        assert_eq!(
            matching_ids(&index, "cat:edit 复制路径"),
            ["edit:quick_select"]
        );
        assert!(matches(&index, "cat:search 复制路径").is_empty());
    }

    #[test]
    fn shortcut_filters_combine_binding_status_ids_and_words() {
        let catalog = CommandPalette::new();
        let mut bindings = KeyBindings::new();
        bindings
            .bindings
            .insert("ctrl+shift+k".into(), "block:clear".into());
        let index = ShortcutIndex::new(&catalog, &bindings);
        for query in [
            "bound:yes",
            "BOUND:YES id:block: Ctrl+Shift+K",
            "绑定：有 标识：BLOCK: clear",
            "blocks clear ctrl+shift+k",
        ] {
            assert_eq!(matching_ids(&index, query), ["block:clear"], "{query}");
        }
        assert_eq!(
            matching_ids(&index, "绑定：无 id:toggle_collapse"),
            ["block:toggle_collapse"]
        );
        assert!(matching_ids(&index, "bound:no id:block:clear").is_empty());
        assert_eq!(
            matching_ids(&index, "bound:no").len() + 1,
            catalog.all_commands().len()
        );
        assert_eq!(matching_ids(&index, "").len(), catalog.all_commands().len());
    }

    #[test]
    fn contextual_shortcuts_are_searchable_but_not_configurable() {
        let index = ShortcutIndex::new(&CommandPalette::new(), &KeyBindings::new());
        for (query, keys) in [
            ("cat:terminal newest ctrl", "Ctrl+↑"),
            ("分类：搜索 查找 Alt+Home", "Alt+Home"),
            ("cat:search Find previous row", "Alt+PageUp"),
            ("命令历史 Frequent", "F6"),
            ("history under:", "F4"),
        ] {
            let rows = matches(&index, query);
            assert_eq!(rows.len(), 1, "{query}");
            assert!(rows[0].context.is_some());
            assert_eq!(rows[0].keys, keys);
        }
        assert!(matches(&index, "cat:terminal find alt+home").is_empty());
        for query in ["bound:yes", "bound:no", "id:block:"] {
            assert!(matches(&index, query)
                .iter()
                .all(|row| row.context.is_none()));
        }
    }

    #[test]
    fn custom_chords_hide_only_the_corresponding_find_fallbacks() {
        let catalog = CommandPalette::new();
        let mut bindings = KeyBindings::new();
        let find_count = |index: &ShortcutIndex| matches(index, "find context").len();
        assert_eq!(
            find_count(&ShortcutIndex::new(&catalog, &bindings)),
            FIND_KEYS.len()
        );
        for (i, key) in [
            "f3",
            "shift+f3",
            "alt+home",
            "alt+end",
            "alt+pageup",
            "alt+pagedown",
        ]
        .iter()
        .enumerate()
        {
            bindings
                .bindings
                .insert((*key).into(), "block:clear".into());
            let index = ShortcutIndex::new(&catalog, &bindings);
            assert_eq!(find_count(&index), FIND_KEYS.len() - i - 1);
            assert_eq!(matches(&index, "history context").len(), HISTORY_KEYS.len());
            assert_eq!(
                matching_ids(&index, "id:block:clear bound:yes"),
                ["block:clear"]
            );
        }
    }

    #[test]
    fn invalid_and_truncated_filters_never_show_an_unfiltered_catalog() {
        let long = format!(
            "bound:no {}未知",
            " ".repeat(jterm_core::workflows::MAX_PICKER_QUERY_BYTES)
        );
        for query in [
            "cat:",
            "分类：未知",
            "cat:terminal 分类：搜索",
            "id:",
            "标识：",
            "id::",
            "bound:",
            "bound:maybe",
            "绑定：有 bound:no",
            "bound:y\nes",
            "\u{202e}id:block",
            &long,
        ] {
            let bounded = bounded_picker_filter(query);
            assert!(bounded.len() <= jterm_core::workflows::MAX_PICKER_QUERY_BYTES);
            assert!(ShortcutFilter::parse(&bounded).is_none(), "{query:?}");
        }
    }

    #[test]
    fn shortcut_window_refreshes_edited_bindings_and_keeps_filter_focus_across_resize() {
        let ctx = egui::Context::default();
        let palette = CommandPalette::new();
        let theme = Theme::default();
        let mut help = HelpPanel::new();
        help.toggle();
        help.query = "bound:yes".into();
        let frame = |help: &mut HelpPanel, bindings: &KeyBindings, size| {
            let mut open = true;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                    ..Default::default()
                },
                |_| help.show(&ctx, &mut open, &palette, bindings, &theme),
            );
            output.textures_delta.clear();
            assert!(open);
            output
                .shapes
                .into_iter()
                .filter_map(|shape| match shape.shape {
                    egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let mut bindings = KeyBindings::new();
        bindings
            .bindings
            .insert("ctrl+k".into(), "block:clear".into());
        let narrow = egui::vec2(280.0, 200.0);
        for _ in 0..3 {
            frame(&mut help, &bindings, narrow);
        }
        let focus = ctx.memory(|m| m.focused()).unwrap();
        let index = help.index.as_ref().unwrap();
        let cached_rows = index.rows.as_ptr();
        assert_eq!(matching_ids(index, &help.query), ["block:clear"]);
        frame(&mut help, &bindings, egui::vec2(860.0, 600.0));
        assert_eq!(help.index.as_ref().unwrap().rows.as_ptr(), cached_rows);
        bindings
            .bindings
            .insert("ctrl+k".into(), "block:toggle_collapse".into());
        frame(&mut help, &bindings, narrow);
        assert_eq!(ctx.memory(|m| m.focused()), Some(focus));
        assert_eq!(
            matching_ids(help.index.as_ref().unwrap(), &help.query),
            ["block:toggle_collapse"]
        );
        let wide = egui::vec2(860.0, 600.0);
        help.query = "分类：编辑 复制路径".into();
        let labels = frame(&mut help, &bindings, wide);
        for expected in [
            "编辑",
            "快速选择 · Quick Select",
            "edit:quick_select",
            "1 shortcut",
        ] {
            assert!(labels.iter().any(|label| label == expected), "{labels:?}");
        }
        help.query = "cat:search find alt+end".into();
        let labels = frame(&mut help, &bindings, wide);
        assert!(labels.iter().any(|label| label == "Alt+End"));
        bindings
            .bindings
            .insert("alt+end".into(), "block:clear".into());
        let labels = frame(&mut help, &bindings, wide);
        assert!(labels
            .iter()
            .any(|label| label == "No shortcuts match your filter"));
        assert_eq!(ctx.memory(|m| m.focused()), Some(focus));
    }
}
