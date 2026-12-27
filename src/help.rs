//! 快捷键帮助面板模块

use std::borrow::Cow;

use crate::theme::ThemeExt as _;

use egui::{Color32, RichText, Window};

use crate::command_palette::{chinese_aliases, CommandCategory, CommandPalette};
use crate::keybindings::{Command, KeyBindings};
use crate::theme::Theme;

use crate::review_text::{bounded_picker_filter, contains_spoofing_or_replacement};

const FIND_KEYS: &[(&str, &str)] = &[
    ("F3", "Go to the next match"),
    ("Shift+F3", "Go to the previous match"),
    ("Alt+G", "Go to a match by number"),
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

type ContextHint = (&'static str, &'static str, &'static [&'static str]);

const HISTORY_KEYS: &[ContextHint] = &[
    (
        "F2",
        "Toggle Failed to show commands with a nonzero exit status",
        &["切换失败筛选，只显示退出码非零的记录"],
    ),
    (
        "F3",
        "Toggle Unique to see match counts per command and folder.",
        &["切换去重，按命令和目录统计匹配次数"],
    ),
    (
        "F4",
        "Toggle Folder for this exact directory. Use under:/path to include subdirectories.",
        &["切换当前目录筛选。用 under:/path 包含子目录"],
    ),
    (
        "F5",
        "Refresh history and keep the current filters",
        &["刷新命令历史并保留筛选条件"],
    ),
    (
        "F6",
        "Toggle Frequent to rank by matching runs per folder. Use runs:3+ for at least three.",
        &["切换高频排序，按每个目录内的匹配次数排名。次数：3+ 表示至少三次"],
    ),
    (
        "F7",
        "Toggle Mixed to show commands that both succeeded and failed in one folder after filtering. Turning it off keeps groups.",
        &["切换混合结果，仅显示筛选后在同一目录内既成功又失败过的命令。关闭后保留分组", "结果：混合", "outcome:mixed"],
    ),
    (
        "Alt+Home / Alt+End",
        "Jump to the first or last result",
        &["跳到首条或末条结果"],
    ),
    (
        "Alt+PageUp / Alt+PageDown",
        "Go to the previous or next page",
        &["跳到上一页或下一页"],
    ),
    (
        "Enter",
        "Fill the prompt for review without running the command",
        &["将命令回填到提示符供检查，不执行"],
    ),
    (
        "Ctrl+Enter",
        "Copy the full command and leave the prompt unchanged",
        &["复制完整命令，保留提示符内容"],
    ),
];

const QUICK_SELECT_KEYS: &[ContextHint] = &[
    (
        "Alt+M",
        "Mark or unmark the highlighted match",
        &["勾选或取消勾选当前项"],
    ),
    (
        "Alt+Shift+M",
        "Mark or unmark the range from the last toggled match to the highlighted match. With no starting point, toggle this match.",
        &["范围勾选。将上次勾选或取消的状态应用到当前项，未设起点时切换当前项"],
    ),
    (
        "Alt+Enter",
        "Copy only marked matches in the current filter",
        &["复制可见勾选项"],
    ),
    ("Enter", "Copy the highlighted match", &["复制当前项"]),
    (
        "Ctrl+Enter",
        "Copy all filtered matches, one per line",
        &["逐行复制全部匹配项"],
    ),
    (
        "Shift+Enter",
        "Copy all filtered matches as JSON",
        &["复制全部匹配项为 JSON"],
    ),
    (
        "Alt+1..9",
        "Copy one of the first nine matches by number",
        &[
            "按编号复制前九项中的一项",
            "Alt+2 Alt+3 Alt+4 Alt+5 Alt+6 Alt+7 Alt+8 Alt+9",
        ],
    ),
    ("↑ / Ctrl+P", "Move to the previous match", &["上一项"]),
    ("↓ / Ctrl+N", "Move to the next match", &["下一项"]),
    (
        "PageUp / PageDown",
        "Move up or down one page",
        &["向上或向下翻页"],
    ),
    (
        "Ctrl+Home / Ctrl+End",
        "Jump to the first or last match",
        &["跳到首项或末项"],
    ),
    (
        "F5",
        "Refresh the snapshot, keep the filter and clear all marks",
        &["刷新终端快照，保留筛选条件并清空勾选"],
    ),
    (
        "Esc",
        "Close Quick Select without copying",
        &["取消快速提取"],
    ),
];

#[derive(Debug, Clone)]
struct Shortcut {
    category: CommandCategory,
    context: Option<&'static str>,
    name: String,
    aliases: &'static [&'static str],
    id: String,
    keys: String,
    search: String,
}

impl Shortcut {
    fn context_rows(
        category: CommandCategory,
        title: &'static str,
        group_aliases: &'static str,
        hints: impl Iterator<Item = ContextHint>,
    ) -> impl Iterator<Item = Self> {
        hints.map(move |(keys, description, aliases)| Self {
            category,
            context: Some(title),
            name: description.to_owned(),
            aliases,
            id: String::new(),
            keys: keys.to_owned(),
            search: format!(
                "{title}\n{group_aliases}\n{keys}\n{description}\n{}",
                aliases.join("\n")
            )
            .to_ascii_lowercase(),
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
        let range_binding = bindings.bindings.get("shift+alt+m");
        let mut rows: Vec<_> = palette
            .all_commands()
            .iter()
            .map(|command| {
                let id = command.command.to_string();
                let keys = labels.remove(&id).unwrap_or_default();
                let aliases = chinese_aliases(&command.command);
                let mut search = format!("{}\n{id}\n{keys}", command.name).to_ascii_lowercase();
                if range_binding == Some(&id) {
                    search.push_str("\nalt+shift+m");
                }
                for alias in aliases {
                    search.push('\n');
                    search.push_str(alias);
                }
                Shortcut {
                    category: command.category,
                    context: None,
                    name: command.name.clone(),
                    aliases,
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
        // The Find fallbacks and Quick Select mark gestures yield to
        // configured bindings. Other context keys belong to their picker.
        let english =
            |&(keys, name): &(&'static str, &'static str)| -> ContextHint { (keys, name, &[]) };
        rows.extend(Shortcut::context_rows(
            CommandCategory::Terminal,
            "Command block selection (context keys)",
            "命令块选择",
            crate::block_mode::BLOCK_MODE_KEY_HINTS.iter().map(english),
        ));
        rows.extend(Shortcut::context_rows(
            CommandCategory::Edit,
            "Quick Select (context keys)",
            "快速选择 快速提取",
            QUICK_SELECT_KEYS
                .iter()
                .copied()
                .filter(|(keys, _, _)| match *keys {
                    "Alt+M" => !bindings.bindings.contains_key("alt+m"),
                    "Alt+Shift+M" => range_binding.is_none(),
                    // The binding router normalizes Enter to "return".
                    "Alt+Enter" => !bindings.bindings.contains_key("alt+return"),
                    _ => true,
                }),
        ));
        rows.extend(Shortcut::context_rows(
            CommandCategory::Search,
            "Find query field (context keys)",
            "查找 搜索",
            FIND_KEYS
                .iter()
                .filter(|(keys, _)| !bindings.bindings.contains_key(&keys.to_ascii_lowercase()))
                .map(english),
        ));
        rows.extend(Shortcut::context_rows(
            CommandCategory::Search,
            "Command history (context keys)",
            "命令历史 历史命令",
            HISTORY_KEYS.iter().copied(),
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
                // Match the human-facing order without indexing Shift+Alt+M
                // as context text, which would also match a search for Alt+M.
                None if word == "shift+alt+m" => filter.words.push("alt+shift+m"),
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

    fn display_name<'b>(&self, row: &'b Shortcut, localized: bool) -> Cow<'b, str> {
        let Some(title) = row.aliases.first().filter(|_| localized) else {
            return row.name.as_str().into();
        };
        if row.context.is_some() {
            return (*title).into();
        }
        let mut name = format!("{title} · {}", row.name);
        // Keep the canonical palette label, but show why an alias matched.
        for word in &self.words {
            if !word.is_ascii() && !name.contains(word) {
                if let Some(alias) = row.aliases.iter().find(|alias| alias.contains(word)) {
                    name.push_str(" · ");
                    name.push_str(alias);
                }
            }
        }
        name.into()
    }
}

// A category can appear anywhere in a help query, including after an ID or
// a chord. Keep every other term, even if the remaining filter is invalid.
fn without_category(query: &str) -> String {
    query
        .split_whitespace()
        .filter(|word| {
            !word
                .split_once([':', '：'])
                .is_some_and(|(key, _)| key.eq_ignore_ascii_case("cat") || key == "分类")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn filter_controls(ui: &mut egui::Ui, query: &mut String, focus: bool, compact: bool) -> bool {
    // Resizing can change the optional widgets around the filter. Keep its focus ID stable.
    let id = ui.make_persistent_id("shortcut-help-filter");
    let mut replacement = None;
    let response = ui
        .horizontal(|ui| {
            let clear = egui::WidgetText::from("Clear").into_galley(
                ui,
                None,
                f32::INFINITY,
                egui::TextStyle::Button,
            );
            let width = (ui.available_width()
                - clear.size().x
                - ui.spacing().button_padding.x * 2.0
                - ui.spacing().item_spacing.x)
                .max(1.0);
            let hint = if compact {
                "Filter shortcuts"
            } else {
                "Filter by command, shortcut or ID"
            };
            let response = ui.add(
                egui::TextEdit::singleline(query)
                    .id(id)
                    .hint_text(hint)
                    .desired_width(width),
            );
            if ui
                .add_enabled(!query.is_empty(), egui::Button::new(clear))
                .on_hover_text("Clear all shortcut filters")
                .clicked()
            {
                replacement = Some(String::new());
            }
            response
        })
        .inner;
    if response.changed() || focus {
        *query = bounded_picker_filter(query);
    }

    let font = crate::theme::workspace_font_size(ui);
    if ui.available_width() >= 16.0 * font && ui.available_height() >= 13.0 * font {
        let lower = query.to_ascii_lowercase();
        let selected = ShortcutFilter::parse(&lower).map(|f| f.category);
        let localized = !query.is_ascii();
        let rest = without_category(query);
        let safe = !contains_spoofing_or_replacement(query);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for category in std::iter::once(None).chain(CommandCategory::ALL.map(Some)) {
                let active = selected == Some(category);
                let title = match category {
                    Some(cat) if localized => cat.chinese_name(),
                    Some(cat) => cat.name(),
                    None if localized => "全部",
                    None => "All",
                };
                let prefix = match category.filter(|_| !active) {
                    None => String::new(),
                    Some(cat) if localized => format!("分类：{} ", cat.chinese_name()),
                    Some(cat) => format!("cat:{} ", cat.name().to_ascii_lowercase()),
                };
                let fits =
                    prefix.len() + rest.len() <= jterm_core::workflows::MAX_PICKER_QUERY_BYTES;
                let button = ui.add_enabled(safe && fits, egui::Button::selectable(active, title));
                if button.clicked() {
                    replacement = Some(prefix + &rest);
                }
                button.on_hover_ui(|ui| {
                    if let Some(cat) = category {
                        ui.label(format!("cat:{} · 分类：{}", cat.name(), cat.chinese_name()));
                    } else {
                        ui.label("Remove the category filter");
                    }
                });
            }
        });
    }
    if let Some(updated) = replacement {
        *query = updated;
        if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), id) {
            let end = egui::text::CCursor::new(query.chars().count());
            state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::one(end)));
            state.store(ui.ctx(), id);
        }
        response.request_focus();
        return true;
    }
    if focus {
        response.request_focus();
    }
    response.changed() || focus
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

        let keycap = egui::Frame::NONE
            .fill(Color32::from_rgba_unmultiplied(255, 255, 255, 16))
            .stroke(egui::Stroke::new(1.0, border_color))
            .corner_radius(egui::CornerRadius::same(4))
            .inner_margin(egui::Margin::symmetric(6, 2));
        let shortcut_row =
            |ui: &mut egui::Ui, keys: &str, name: &str, key_color, name_color, bound: bool| {
                let available = ui.available_width().max(1.0);
                let font_size = crate::theme::workspace_font_size(ui);
                let key_width = (available * 0.42).min(16.0 * font_size);
                let font = egui::FontId::monospace((font_size - 0.5).max(9.0));
                let padding = keycap.total_margin().sum();
                let mono_width = ui.fonts_mut(|fonts| fonts.glyph_width(&font, 'M'));
                // Keep each alternative intact whenever it fits a whole row.
                // Only the spaced separator is special: Ctrl+/ is one chord.
                let stacked = available < 14.0 * font_size
                    || keys.split(" / ").any(|chord| {
                        chord.chars().count() as f32 * mono_width + padding.x > key_width
                    });
                let width = if stacked { available } else { key_width };
                let description = || egui::Label::new(RichText::new(name).color(name_color)).wrap();
                let draw_keys = |ui: &mut egui::Ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(width, 0.0),
                        egui::Layout::left_to_right(egui::Align::Min).with_main_wrap(bound),
                        |ui| {
                            ui.set_width(width);
                            if !bound {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(keys).font(font).color(dim_color),
                                    )
                                    .wrap(),
                                );
                                return;
                            }
                            ui.spacing_mut().item_spacing.x = 4.0;
                            for chord in keys.split(" / ") {
                                let label = egui::WidgetText::from(
                                    RichText::new(chord).font(font.clone()).color(key_color),
                                )
                                .into_galley(
                                    ui,
                                    Some(egui::TextWrapMode::Wrap),
                                    (width - padding.x).max(1.0),
                                    egui::TextStyle::Monospace,
                                );
                                ui.allocate_ui_with_layout(
                                    label.size() + padding,
                                    egui::Layout::top_down(egui::Align::Min),
                                    |ui| keycap.show(ui, |ui| ui.label(label)),
                                );
                            }
                        },
                    );
                };
                if stacked {
                    ui.add(description());
                    draw_keys(ui);
                    ui.add_space(4.0);
                } else {
                    ui.horizontal_top(|ui| {
                        draw_keys(ui);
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
                if !compact_body {
                    ui.label(
                        RichText::new("Combine filters like cat:terminal bound:no id:block: or 分类：搜索 查找")
                            .size(11.5)
                            .color(dim_color),
                    );
                }
                let changed = filter_controls(
                    ui, &mut self.query, std::mem::take(&mut self.needs_focus), compact_body,
                );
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
                        ui.label("Invalid filter");
                        ui.weak(if contains_spoofing_or_replacement(&needle) {
                            "Remove hidden characters or shorten the filter."
                        } else {
                            "Try cat:terminal, bound:yes, bound:no or id:block:"
                        });
                        return;
                    };
                    if needle.is_empty() && !compact_body {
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
                        if !compact_body {
                            ui.add_space(6.0);
                        }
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
                        if !compact_body {
                            ui.add_space(4.0);
                        }

                        for row in rows {
                            total_shown += 1;
                            let name = filter.display_name(row, localized);
                            if row.keys.is_empty() {
                                shortcut_row(ui, &row.id, &name, dim_color, dim_color, false);
                            } else {
                                shortcut_row(ui, &row.keys, &name, cat_color, text_color, true);
                            }
                        }
                    }

                    if total_shown == 0 {
                        ui.add_space(if compact_body { 6.0 } else { 28.0 });
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new("No shortcuts match your filter").color(text_color),
                            );
                            ui.weak(if filter.category.is_some() {
                                "Remove the category to search all shortcuts."
                            } else if filter.bound.is_some() || !filter.ids.is_empty() {
                                "Remove bound: and id: to include context keys."
                            } else {
                                "Try a shorter name or key, e.g. split or Ctrl."
                            });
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
            ("cat:search Find by number", "Alt+G"),
            ("history runs:3+", "F6"),
            ("命令历史 次数：3+", "F6"),
            ("命令历史 Frequent", "F6"),
            ("history Mixed", "F7"),
            ("history outcome:mixed", "F7"),
            ("命令历史 混合", "F7"),
            ("历史命令 结果：混合", "F7"),
            ("分类：搜索 命令历史 成功 失败", "F7"),
            ("history under:", "F4"),
            ("cat:edit quick select F5", "F5"),
            ("快速提取 ↑", "↑ / Ctrl+P"),
            ("快速提取 ↓", "↓ / Ctrl+N"),
            ("快速提取 翻页", "PageUp / PageDown"),
            ("quick select copy highlighted", "Enter"),
            ("快速选择 复制 Ctrl+Enter", "Ctrl+Enter"),
            ("快速提取 复制 JSON", "Shift+Enter"),
            ("quick select alt+9", "Alt+1..9"),
            ("分类：编辑 快速提取 勾选 Alt+M", "Alt+M"),
            ("快速提取 范围勾选", "Alt+Shift+M"),
            ("quick select mark range", "Alt+Shift+M"),
            ("quick select Shift+Alt+M", "Alt+Shift+M"),
            ("快速提取 勾选 复制", "Alt+Enter"),
        ] {
            let rows = matches(&index, query);
            assert_eq!(rows.len(), 1, "{query}");
            assert!(rows[0].context.is_some());
            assert_eq!(rows[0].keys, keys);
        }
        assert!(matches(&index, "cat:terminal find alt+home").is_empty());
        assert!(matches(&index, "cat:search 快速提取 复制").is_empty());
        for query in ["bound:yes", "bound:no", "id:block:"] {
            assert!(matches(&index, query)
                .iter()
                .all(|row| row.context.is_none()));
        }
    }

    #[test]
    fn local_history_f7_hint_coexists_with_a_global_binding() {
        let mut bindings = KeyBindings::new();
        bindings.bindings.insert("f7".into(), "block:clear".into());
        let index = ShortcutIndex::new(&CommandPalette::new(), &bindings);
        assert_eq!(matching_ids(&index, "F7 bound:yes"), ["block:clear"]);
        let rows = matches(&index, "命令历史 F7");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].aliases[0].contains("混合"));
    }

    #[test]
    fn quick_select_respects_remapped_opener_and_only_defers_mark_shortcuts() {
        let catalog = CommandPalette::new();
        let mut bindings = KeyBindings::default_bindings();
        let index = ShortcutIndex::new(&catalog, &bindings);
        let quick = |index: &ShortcutIndex| matches(index, "quick select context").len();
        assert_eq!(quick(&index), QUICK_SELECT_KEYS.len());
        assert_eq!(
            matching_ids(&index, "快速提取 bound:yes Ctrl+Shift+Space"),
            ["edit:quick_select"]
        );

        let opener = bindings.bindings.remove("ctrl+shift+space").unwrap();
        bindings.bindings.insert("ctrl+alt+q".into(), opener);
        for (i, key) in ["Alt+M", "Alt+Shift+M", "Alt+Enter"].iter().enumerate() {
            let canonical = jterm_core::keybindings::parse(key).unwrap().canonical();
            bindings.bindings.insert(canonical, "block:clear".into());
            let index = ShortcutIndex::new(&catalog, &bindings);
            assert_eq!(quick(&index), QUICK_SELECT_KEYS.len() - i - 1);
            assert!(matches(&index, &format!("快速提取 {key}")).is_empty());
            assert_eq!(
                matching_ids(&index, &format!("bound:yes {key} id:block:clear")),
                ["block:clear"]
            );
        }
        bindings.bindings.insert("f5".into(), "block:clear".into());
        let index = ShortcutIndex::new(&catalog, &bindings);
        assert_eq!(
            matching_ids(&index, "bound:yes Shift+Alt+M"),
            ["block:clear"]
        );
        assert_eq!(matches(&index, "快速提取 刷新 F5").len(), 1);
        assert!(matches(&index, "快速提取 Ctrl+Shift+Space").is_empty());
        assert_eq!(
            matching_ids(&index, "id:edit:quick_select Ctrl+Alt+Q"),
            ["edit:quick_select"]
        );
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
            "alt+g",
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
    fn category_buttons_keep_other_terms_and_clear_restores_filter_focus() {
        let ctx = egui::Context::default();
        let frame = |query: &mut String, focus, events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(640.0, 420.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    filter_controls(ui, query, focus, false);
                },
            );
            output.textures_delta.clear();
            output.shapes
        };
        let click = |query: &mut String, label: &str| {
            let pos = frame(query, false, vec![])
                .into_iter()
                .find_map(|shape| match shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == label => {
                        Some(text.pos + text.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .unwrap();
            for pressed in [true, false] {
                frame(
                    query,
                    false,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
        };
        let mut query = "id:block: CAT:edit bound:yes".to_owned();
        frame(&mut query, true, vec![]);
        let focus = ctx.memory(|m| m.focused()).unwrap();
        click(&mut query, "Terminal");
        assert_eq!(query, "cat:terminal id:block: bound:yes");
        assert_eq!(ctx.memory(|m| m.focused()), Some(focus));
        frame(
            &mut query,
            false,
            vec![egui::Event::Text(" 查找".to_owned())],
        );
        assert_eq!(query, "cat:terminal id:block: bound:yes 查找");
        click(&mut query, "编辑");
        assert_eq!(query, "分类：编辑 id:block: bound:yes 查找");
        click(&mut query, "全部");
        assert_eq!(query, "id:block: bound:yes 查找");
        query = "a".repeat(jterm_core::workflows::MAX_PICKER_QUERY_BYTES);
        click(&mut query, "Terminal");
        assert_eq!(query.len(), jterm_core::workflows::MAX_PICKER_QUERY_BYTES);
        query = bounded_picker_filter("cat:\u{202e}edit");
        click(&mut query, "全部");
        assert!(contains_spoofing_or_replacement(&query));
        click(&mut query, "Clear");
        assert!(query.is_empty());
        assert_eq!(ctx.memory(|m| m.focused()), Some(focus));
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
            "快速选择 · Quick Select · 复制路径",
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
        assert!(labels.iter().any(|label| label == "0 shortcuts"));
        help.query = "id:block:clear".into();
        for key in ["ctrl+/", "ctrl+shift+alt+end", "ctrl+shift+pageup"] {
            bindings.bindings.insert(key.into(), "block:clear".into());
        }
        let narrow = egui::vec2(260.0, 340.0);
        let labels = frame(&mut help, &bindings, narrow);
        for key in bindings.pretty_bindings_for("block:clear") {
            assert!(labels.contains(&key), "{key} missing in {labels:?}");
        }
        assert!(labels.iter().any(|label| label == "1 shortcut"));
        help.query = "快速提取 勾选 复制".into();
        let labels = frame(&mut help, &bindings, egui::vec2(280.0, 200.0));
        for expected in [
            "Quick Select (context keys)",
            "Alt+Enter",
            "复制可见勾选项",
            "1 shortcut",
        ] {
            assert!(labels.iter().any(|label| label == expected), "{labels:?}");
        }
        bindings
            .bindings
            .insert("alt+return".into(), "block:clear".into());
        let labels = frame(&mut help, &bindings, narrow);
        assert!(labels.iter().any(|label| label == "0 shortcuts"));
        assert!(!labels.iter().any(|label| label == "Alt+Enter"));
        assert_eq!(ctx.memory(|m| m.focused()), Some(focus));
    }
}
