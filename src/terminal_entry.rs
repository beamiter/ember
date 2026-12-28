//! Startup welcome overlay in the unused portion of a live Block terminal.
//!
//! Wallpapers share the history clip and animation clock. Only the picker and
//! welcome card own input, so the live shell remains usable.
use crate::ui::wallpaper::{self, paint_radial_orb};
use crate::{
    config::{welcome_scene, WelcomeTheme},
    keybindings::KeyBindings,
    session::EntryPhase,
};
use eframe::egui::{
    self, pos2, vec2, Align2, Color32, FontId, Pos2, Rect, RichText, Stroke, StrokeKind,
};

const TEXT: Color32 = Color32::from_rgb(241, 245, 255);
const MUTED: Color32 = Color32::from_rgb(168, 185, 210);
const ACCENT: Color32 = Color32::from_rgb(168, 199, 250);
const VIOLET: Color32 = Color32::from_rgb(196, 181, 253);
const BORDER: Color32 = Color32::from_rgb(43, 60, 85);
const PANEL: Color32 = Color32::from_rgb(20, 31, 48);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Focus,
    Remote,
    New,
    ToggleWelcomeOnStartup(bool),
    SetWelcomeTheme(WelcomeTheme),
    KeepBackground(bool),
}

fn expanded(area: Rect, phase: EntryPhase, scale: f32) -> bool {
    phase == EntryPhase::Welcome && wallpaper::fits_welcome(area, scale)
}

fn paint_sparkle(painter: &egui::Painter, center: Pos2, radius: f32, color: Color32) {
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(center, color);
    let inner = radius * 0.24;
    let pts = [
        pos2(center.x, center.y - radius),
        pos2(center.x + inner, center.y - inner),
        pos2(center.x + radius, center.y),
        pos2(center.x + inner, center.y + inner),
        pos2(center.x, center.y + radius),
        pos2(center.x - inner, center.y + inner),
        pos2(center.x - radius, center.y),
        pos2(center.x - inner, center.y - inner),
    ];
    for p in pts {
        mesh.colored_vertex(p, color);
    }
    for i in 0..8u32 {
        mesh.add_triangle(0, 1 + i, 1 + ((i + 1) % 8));
    }
    painter.add(mesh);
}

fn theme_colors(theme: WelcomeTheme) -> (Color32, Color32) {
    match theme {
        WelcomeTheme::Aura => (VIOLET, Color32::from_rgb(51, 44, 88)),
        WelcomeTheme::Winter => (
            Color32::from_rgb(175, 231, 255),
            Color32::from_rgb(27, 66, 96),
        ),
        WelcomeTheme::Christmas => (
            Color32::from_rgb(255, 222, 156),
            Color32::from_rgb(84, 48, 52),
        ),
        WelcomeTheme::Rain => (
            Color32::from_rgb(171, 192, 255),
            Color32::from_rgb(45, 49, 84),
        ),
        WelcomeTheme::Aurora => (
            Color32::from_rgb(122, 249, 219),
            Color32::from_rgb(24, 67, 72),
        ),
        WelcomeTheme::Sakura => (
            Color32::from_rgb(255, 190, 218),
            Color32::from_rgb(82, 40, 70),
        ),
        WelcomeTheme::Ocean => (
            Color32::from_rgb(128, 224, 253),
            Color32::from_rgb(18, 62, 86),
        ),
        WelcomeTheme::Meteors => (
            Color32::from_rgb(215, 187, 255),
            Color32::from_rgb(56, 40, 100),
        ),
        WelcomeTheme::Daylight => (
            Color32::from_rgb(255, 217, 166),
            Color32::from_rgb(77, 51, 46),
        ),
        WelcomeTheme::Dunes => (
            Color32::from_rgb(255, 186, 134),
            Color32::from_rgb(83, 44, 38),
        ),
        WelcomeTheme::Fireflies => (
            Color32::from_rgb(181, 246, 156),
            Color32::from_rgb(27, 65, 49),
        ),
        WelcomeTheme::Orbit => (
            Color32::from_rgb(186, 196, 255),
            Color32::from_rgb(42, 42, 83),
        ),
    }
}

// Share keyboard ownership with the Block toolbar so arrow keys, Return
// and Escape in the gallery never reach the underlying interactive shell.
fn picker_id() -> egui::Id {
    egui::Id::new("terminal-entry-theme-picker")
}

pub(crate) fn picker_owns_keyboard(ctx: &egui::Context) -> bool {
    let Some((trigger, next, popup)) =
        ctx.data(|d| d.get_temp::<(egui::Id, egui::Id, egui::Id)>(picker_id()))
    else {
        return false;
    };
    egui::Popup::is_id_open(ctx, popup) || ctx.memory(|m| m.has_focus(trigger) || m.has_focus(next))
}

// The preview lives with the popup and never changes persisted preferences.
pub(crate) fn preview_theme(
    ctx: &egui::Context,
    current: WelcomeTheme,
    session: &str,
) -> WelcomeTheme {
    let Some((_, _, popup)) =
        ctx.data(|d| d.get_temp::<(egui::Id, egui::Id, egui::Id)>(picker_id()))
    else {
        return current;
    };
    if !egui::Popup::is_id_open(ctx, popup) {
        return current;
    }
    let owner = ctx.data(|d| d.get_temp::<egui::Id>(picker_id().with("session")));
    if owner != Some(egui::Id::new(session)) {
        egui::Popup::close_id(ctx, popup);
        return current;
    }
    ctx.data(|d| d.get_temp::<WelcomeTheme>(picker_id().with("preview")))
        .unwrap_or(current)
}

fn move_theme(theme: WelcomeTheme, step: isize) -> WelcomeTheme {
    let themes = WelcomeTheme::ALL;
    let index = themes
        .iter()
        .position(|item| *item == theme)
        .unwrap_or_default();
    themes[(index as isize + step).rem_euclid(themes.len() as isize) as usize]
}

fn theme_picker(
    ui: &mut egui::Ui,
    area: Rect,
    current: WelcomeTheme,
    scale: f32,
) -> Option<Action> {
    let strip = Rect::from_min_size(
        area.right_top() + vec2(-190., 12.) * scale,
        vec2(176., 34.) * scale,
    );
    let (tint, background) = theme_colors(current);
    ui.painter().rect(
        strip,
        12. * scale,
        PANEL,
        Stroke::new(1., BORDER),
        StrokeKind::Inside,
    );
    let label = Rect::from_min_size(strip.min + vec2(4., 4.) * scale, vec2(136., 26.) * scale);
    let button = egui::Button::new(RichText::new(current.label()).size(12. * scale).color(tint))
        .min_size(label.size())
        .fill(background)
        .stroke(Stroke::new(1., tint.gamma_multiply(0.5)))
        .corner_radius(8. * scale);
    let response = ui.put(label, button).on_hover_text("Choose wallpaper");
    let next = Rect::from_min_size(strip.min + vec2(143., 4.) * scale, vec2(28., 26.) * scale);
    let arrow = ui
        .put(
            next,
            egui::Button::new("").min_size(next.size()).frame(false),
        )
        .on_hover_text("Next wallpaper");
    // Draw both chevrons directly. The terminal font may lack arrow glyphs.
    let stroke = Stroke::new(1.5 * scale, tint);
    let center = label.right_center() - vec2(14., 0.) * scale;
    for side in [-1., 1.] {
        ui.painter().line_segment(
            [
                center + vec2(side * 4., -2.) * scale,
                center + vec2(0., 2.) * scale,
            ],
            stroke,
        );
        ui.painter().line_segment(
            [
                next.center() + vec2(-2., side * 4.) * scale,
                next.center() + vec2(2., 0.) * scale,
            ],
            stroke,
        );
    }
    arrow.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), "Next wallpaper")
    });
    let popup = egui::Popup::default_response_id(&response);
    ui.ctx()
        .data_mut(|data| data.insert_temp(picker_id(), (response.id, arrow.id, popup)));
    let items = WelcomeTheme::ALL;
    let index = items
        .iter()
        .position(|theme| *theme == current)
        .unwrap_or_default();
    if arrow.clicked() {
        arrow.surrender_focus();
        return Some(Action::SetWelcomeTheme(items[(index + 1) % items.len()]));
    }
    if !ui.is_enabled() {
        return None;
    }
    let mut selected = None;
    let cell = vec2(102., 68.) * scale;
    let grid = vec2(426., 216.) * scale;
    egui::Popup::menu(&response)
        .align(egui::RectAlign::BOTTOM_END)
        .width(grid.x)
        .gap(6. * scale)
        .frame(
            egui::Frame::popup(ui.style())
                .fill(PANEL)
                .stroke(Stroke::new(1., BORDER))
                .inner_margin(7. * scale),
        )
        .show(|ui| {
            let preview_id = picker_id().with("preview");
            let mut preview = ui
                .ctx()
                .data(|d| d.get_temp::<WelcomeTheme>(preview_id))
                .unwrap_or(current);
            if response.clicked() {
                preview = current;
            }
            // egui queues spatial focus changes before the popup is painted.
            // Cancel that second navigation step or a key can select a
            // different tile (or even a button on the card underneath).
            let mut moved = false;
            let mut apply = false;
            ui.input_mut(|input| {
                input.events.retain(|event| {
                    use egui::Key;
                    let egui::Event::Key {
                        key,
                        pressed: true,
                        repeat,
                        modifiers,
                        ..
                    } = event
                    else {
                        return true;
                    };
                    if modifiers.any() {
                        return true;
                    }
                    if apply {
                        return false;
                    }
                    preview = match key {
                        Key::ArrowLeft => move_theme(preview, -1),
                        Key::ArrowRight => move_theme(preview, 1),
                        Key::ArrowUp => move_theme(preview, -4),
                        Key::ArrowDown => move_theme(preview, 4),
                        Key::Home => items[0],
                        Key::End => items[items.len() - 1],
                        Key::Enter => {
                            apply = !repeat && !response.clicked();
                            return false;
                        }
                        _ => return true,
                    };
                    moved = true;
                    false
                })
            });
            if moved {
                ui.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
            }
            if apply {
                ui.memory_mut(|m| {
                    if let Some(id) = m.focused() {
                        m.surrender_focus(id);
                    }
                });
                selected = (preview != current).then_some(Action::SetWelcomeTheme(preview));
                ui.close();
                return;
            }
            let pointer_moved = ui.input(|i| i.pointer.delta() != egui::Vec2::ZERO);
            let (body, _) = ui.allocate_exact_size(grid, egui::Sense::hover());
            for (i, theme) in items.into_iter().enumerate() {
                let origin = body.min + vec2((i % 4) as f32 * 108., (i / 4) as f32 * 74.) * scale;
                let tile = Rect::from_min_size(origin, cell);
                let hit = ui.interact(tile, ui.id().with(theme.as_str()), egui::Sense::click());
                if ((response.clicked() || moved) && theme == preview)
                    || (hit.hovered() && pointer_moved)
                {
                    preview = theme;
                    hit.request_focus();
                }
                hit.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::Button,
                        true,
                        theme == current,
                        theme.label(),
                    )
                });
                let (color, fill) = theme_colors(theme);
                let highlighted = theme == preview;
                let active = theme == current;
                let outline = if highlighted || active { color } else { BORDER };
                let label = if active || highlighted { color } else { TEXT };
                let painter = ui.painter();
                painter.rect(
                    tile,
                    6. * scale,
                    if highlighted || active {
                        fill
                    } else {
                        Color32::from_rgb(13, 21, 39)
                    },
                    Stroke::new(if active { 2. } else { 1. }, outline),
                    StrokeKind::Inside,
                );
                let picture =
                    Rect::from_min_size(origin + vec2(4., 4.) * scale, vec2(94., 44.) * scale);
                wallpaper::thumbnail(painter, picture, theme);
                painter.text(
                    tile.center_bottom() - vec2(0., 10.5) * scale,
                    Align2::CENTER_CENTER,
                    theme.label(),
                    FontId::proportional(11.5 * scale),
                    label,
                );
                if hit.clicked() {
                    hit.surrender_focus();
                    selected = (!active).then_some(Action::SetWelcomeTheme(theme));
                    ui.close();
                }
            }
            ui.ctx().data_mut(|d| d.insert_temp(preview_id, preview));
            ui.label(
                RichText::new("Arrow keys preview · Enter applies · Esc cancels")
                    .size(11. * scale)
                    .color(MUTED),
            );
            if moved || pointer_moved || response.clicked() {
                ui.ctx().request_repaint();
            }
        });
    selected
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn show(
    ui: &mut egui::Ui,
    area: Rect,
    session: &str,
    phase: EntryPhase,
    keys: &KeyBindings,
    scale: f32,
    enabled: bool,
    show_welcome_on_startup: bool,
    theme: WelcomeTheme,
    keep_background: bool,
) -> Option<Action> {
    if phase == EntryPhase::Dismissed {
        return None;
    }
    let mut entry = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("terminal-entry", session))
            .max_rect(area),
    );
    entry.shrink_clip_rect(area);
    if !enabled {
        entry.disable();
    }
    let painter = entry.painter().clone();
    let x = area.center().x;
    if !expanded(area, phase, scale) {
        let details = area.width() >= 420.0 * scale && area.height() >= 104.0 * scale;
        if area.width() >= 244.0 * scale && area.height() >= 68.0 * scale {
            let pos = pos2(x, area.top() + 40.0 * scale);
            let rect = Rect::from_center_size(
                pos + vec2(0.0, if details { 10.0 } else { 0.0 }) * scale,
                if details {
                    vec2(400.0, 60.0)
                } else {
                    vec2(232.0, 40.0)
                } * scale,
            );
            painter.rect(
                rect,
                9.0,
                PANEL,
                Stroke::new(1.0, BORDER),
                StrokeKind::Inside,
            );
            painter.text(
                pos,
                Align2::CENTER_CENTER,
                "Run a command to get started",
                FontId::proportional(14.0 * scale),
                ACCENT,
            );
            if details {
                painter.text(
                    pos + vec2(0.0, 20.0 * scale),
                    Align2::CENTER_CENTER,
                    "Select a finished command to reuse it. Right-click for actions.",
                    FontId::proportional(12.0 * scale),
                    MUTED,
                );
            }
        }
        return None;
    }

    let displayed_theme = preview_theme(ui.ctx(), theme, session);
    let anim_phase = wallpaper::phase(ui.ctx());
    let breath = if displayed_theme == WelcomeTheme::Aura {
        welcome_scene::breath(anim_phase.rem_euclid(6.4) as f32)
    } else {
        0.5 + 0.5 * (anim_phase * 0.85).sin() as f32
    };

    entry.spacing_mut().interact_size.y = 24.0 * scale;
    entry.spacing_mut().button_padding = vec2(5.0, 2.0) * scale;
    entry
        .ctx()
        .data_mut(|d| d.insert_temp(picker_id().with("session"), egui::Id::new(session)));
    let selection = theme_picker(&mut entry, area, theme, scale);

    let bold = egui::FontFamily::Name("reference-chrome-bold".into());

    // Reserve the top strip for the theme picker. Short panes shed decorative
    // rows before they would clip the startup toggle or block the walking path.
    let height = area.height() / scale;
    let emblem = height >= 475.0;
    let shortcuts = height >= 395.0;
    let kicker = height >= 338.0;
    let above = if emblem {
        171.0
    } else if kicker {
        100.0
    } else {
        66.0
    };
    let below = if shortcuts { 171.0 } else { 124.0 };
    let lift = if theme == WelcomeTheme::Christmas {
        28.0
    } else {
        0.0
    };
    let card_h = (above + below) * scale;
    let top = (area.center().y - card_h * 0.5 - lift * scale).max(area.top() + 58.0 * scale);
    let at = |dx, dy| pos2(x + dx * scale, top + (above + dy) * scale);
    let card_w = (540.0 * scale).min((area.width() - 28.0 * scale).max(440.0 * scale));
    let (tint, background) = theme_colors(displayed_theme);
    let card_rect = Rect::from_min_size(pos2(x - card_w * 0.5, top), vec2(card_w, card_h));
    painter.rect(
        card_rect.expand(1.5 * scale),
        23.0 * scale,
        Color32::TRANSPARENT,
        Stroke::new(
            1.5 * scale,
            Color32::from_rgba_unmultiplied(138, 180, 248, ((0.12 + 0.14 * breath) * 255.0) as u8),
        ),
        StrokeKind::Outside,
    );
    painter.rect(
        card_rect,
        22.0 * scale,
        Color32::from_rgba_unmultiplied(16, 24, 41, 224),
        Stroke::new(1.0, tint.gamma_multiply(0.22 + 0.12 * breath)),
        StrokeKind::Inside,
    );

    // Emblem badge with breathing halo bloom + corner sparkle
    if emblem {
        let symbol = Rect::from_center_size(at(0.0, -118.0), egui::Vec2::splat(62.0 * scale));
        paint_radial_orb(
            &painter,
            symbol.center(),
            52.0 * scale * (0.94 + 0.12 * breath),
            (100, 150, 250),
            ((0.24 + 0.12 * breath) * 255.0) as u8,
        );
        painter.rect(
            symbol,
            17.0 * scale,
            Color32::from_rgb(31, 46, 82),
            Stroke::new(
                1.2,
                Color32::from_rgba_unmultiplied(
                    168,
                    199,
                    250,
                    ((0.45 + 0.25 * breath) * 255.0) as u8,
                ),
            ),
            StrokeKind::Inside,
        );
        painter.text(
            symbol.center(),
            Align2::CENTER_CENTER,
            ">_",
            FontId::monospace(22.0 * scale),
            ACCENT,
        );
        paint_sparkle(
            &painter,
            pos2(symbol.right() - 10.0 * scale, symbol.top() + 10.0 * scale),
            4.6 * scale * (0.85 + 0.25 * breath),
            tint.gamma_multiply(0.65 + 0.35 * breath),
        );
    }

    // Kicker pill
    if kicker {
        let kicker_rect = Rect::from_center_size(at(0.0, -72.0), vec2(150.0, 20.0) * scale);
        painter.rect(
            kicker_rect,
            10.0 * scale,
            background.gamma_multiply(0.60),
            Stroke::new(1.0, tint.gamma_multiply(0.28)),
            StrokeKind::Inside,
        );
        let label = painter.text(
            kicker_rect.center() + vec2(6.0 * scale, 0.0),
            Align2::CENTER_CENTER,
            "EMBER TERMINAL",
            FontId::new(10.0 * scale, bold.clone()),
            tint,
        );
        paint_sparkle(
            &painter,
            label.left_center() - vec2(9.0 * scale, 0.0),
            4.3 * scale,
            tint,
        );
    }

    // Title & subtitle
    painter.text(
        at(0.0, -44.0),
        Align2::CENTER_CENTER,
        "Start a terminal session",
        FontId::new(22.0 * scale, bold.clone()),
        TEXT,
    );
    for (dy, line) in [
        (
            -13.0,
            "Type below to use the current shell, open a new one,",
        ),
        (6.0, "or connect to an SSH host."),
    ] {
        painter.text(
            at(0.0, dy),
            Align2::CENTER_CENTER,
            line,
            FontId::proportional(13.5 * scale),
            MUTED,
        );
    }

    // Action buttons
    for (action, caption, dx, width) in [
        (Action::Focus, "Use this shell", -142.0, 132.0),
        (Action::Remote, "Connect over SSH", 12.0, 160.0),
        (Action::New, "New shell", 154.0, 108.0),
    ] {
        let rect = Rect::from_center_size(at(dx, 48.0), vec2(width, 36.0) * scale);
        let primary = matches!(action, Action::Focus);
        let hover = enabled && entry.rect_contains_pointer(rect);
        let fill = if primary && hover {
            Color32::from_rgba_unmultiplied(88, 128, 224, 148)
        } else if primary {
            Color32::from_rgba_unmultiplied(74, 114, 210, 110)
        } else if hover {
            Color32::from_rgba_unmultiplied(54, 74, 108, 232)
        } else {
            Color32::from_rgba_unmultiplied(36, 49, 73, 214)
        };
        let stroke_color = if primary && hover {
            Color32::from_rgba_unmultiplied(196, 181, 253, 210)
        } else if primary {
            Color32::from_rgba_unmultiplied(138, 180, 248, 168)
        } else if hover {
            Color32::from_rgba_unmultiplied(138, 180, 248, 148)
        } else {
            Color32::from_rgba_unmultiplied(138, 180, 248, 64)
        };
        let button = egui::Button::new(
            RichText::new(caption)
                .family(bold.clone())
                .size(13.0 * scale)
                .color(if primary { TEXT } else { ACCENT }),
        )
        .fill(fill)
        .stroke(Stroke::new(1.0, stroke_color))
        .corner_radius(11.0 * scale);
        if entry.put(rect, button).clicked() {
            return Some(action);
        }
    }

    // Shortcut strip
    let mut hints = Vec::new();
    let mut total = 0.0;
    for (id, label) in [
        ("session:new", "New shell"),
        ("command_palette:toggle", "Command palette"),
        ("terminal:split_vertical", "Split pane"),
    ] {
        let Some(key) = keys.pretty_bindings_for(id).into_iter().next() else {
            continue;
        };
        let key = painter.layout_no_wrap(key, FontId::monospace(11.0 * scale), MUTED);
        let text = painter.layout_no_wrap(label.into(), FontId::proportional(12.0 * scale), MUTED);
        let width = key.size().x + text.size().x + 18.0 * scale;
        total += width;
        hints.push((key, text, width));
    }
    let gap = 16.0 * scale;
    total += gap * hints.len().saturating_sub(1) as f32;
    if shortcuts && !hints.is_empty() && total + 24.0 <= card_rect.width() {
        let mut left = x - total / 2.0;
        painter.hline(
            left..=left + total,
            at(0.0, 84.0).y,
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(138, 180, 248, 52)),
        );
        for (key, text, width) in hints {
            let key_width = key.size().x + 12.0 * scale;
            let y = at(0.0, 108.0).y;
            let rect = Rect::from_center_size(
                pos2(left + key_width / 2.0, y),
                vec2(key_width, 18.0 * scale),
            );
            painter.rect(
                rect,
                5.0 * scale,
                Color32::from_rgba_unmultiplied(16, 26, 44, 220),
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(138, 180, 248, 62)),
                StrokeKind::Inside,
            );
            painter.galley(rect.center() - key.size() / 2.0, key, MUTED);
            painter.galley(
                pos2(left + key_width + 6.0 * scale, y - text.size().y / 2.0),
                text,
                MUTED,
            );
            left += width + gap;
        }
    }

    // The two preferences are independent, including when startup is skipped.
    for (dx, width, label, mut checked, action) in [
        (
            -85.,
            236.,
            "Show welcome page on startup",
            show_welcome_on_startup,
            Action::ToggleWelcomeOnStartup as fn(bool) -> Action,
        ),
        (
            124.,
            158.,
            "Keep background",
            keep_background,
            Action::KeepBackground,
        ),
    ] {
        let pill = Rect::from_center_size(at(dx, below - 27.0), vec2(width, 28.0) * scale);
        painter.rect(
            pill,
            14.0 * scale,
            Color32::from_rgba_unmultiplied(17, 27, 45, 180),
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(138, 180, 248, 56)),
            StrokeKind::Inside,
        );
        let checkbox = egui::Checkbox::new(
            &mut checked,
            RichText::new(label).size(12.0 * scale).color(MUTED),
        );
        let response = entry.put(pill.shrink2(vec2(10.0, 2.0) * scale), checkbox);
        if response.changed() {
            response.surrender_focus();
            return Some(action(checked));
        }
    }
    selection
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_switch_is_available_at_minimum_size_and_respects_disabled_input() {
        let ctx = egui::Context::default();
        let mut fonts = egui::FontDefinitions::default();
        fonts.families.insert(
            egui::FontFamily::Name("reference-chrome-bold".into()),
            fonts.families[&egui::FontFamily::Proportional].clone(),
        );
        ctx.set_fonts(fonts);
        let area = Rect::from_min_size(pos2(60.0, 40.0), vec2(500.0, 300.0));
        let keys = KeyBindings::default();
        let frame = |events, enabled| {
            let mut action = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    action = show(
                        ui,
                        area,
                        "test",
                        EntryPhase::Welcome,
                        &keys,
                        1.0,
                        enabled,
                        true,
                        WelcomeTheme::Winter,
                        true,
                    );
                },
            );
            output.textures_delta.clear();
            action
        };
        let click = |pos, enabled| {
            frame(vec![], enabled);
            let pointer = |pressed| {
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]
            };
            frame(pointer(true), enabled);
            frame(pointer(false), enabled)
        };
        let gallery = area.right_top() + vec2(-120.0, 29.0);
        assert_eq!(click(gallery, false), None);
        assert!(!picker_owns_keyboard(&ctx));
        assert_eq!(click(gallery, true), None);
        frame(vec![], true);
        assert!(picker_owns_keyboard(&ctx));
        let key = |key| {
            vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]
        };
        assert_eq!(frame(key(egui::Key::ArrowDown), true), None);
        assert_eq!(
            preview_theme(&ctx, WelcomeTheme::Winter, "test"),
            WelcomeTheme::Sakura
        );
        assert_eq!(frame(key(egui::Key::Escape), true), None);
        assert_eq!(
            preview_theme(&ctx, WelcomeTheme::Winter, "test"),
            WelcomeTheme::Winter
        );
        assert_eq!(click(gallery, true), None);
        frame(vec![], true);
        assert_eq!(frame(key(egui::Key::End), true), None);
        assert_eq!(frame(key(egui::Key::ArrowLeft), true), None);
        frame(vec![], true);
        assert_eq!(
            frame(key(egui::Key::Enter), true),
            Some(Action::SetWelcomeTheme(WelcomeTheme::Fireflies))
        );
        assert!(!picker_owns_keyboard(&ctx));
        assert_eq!(click(gallery, true), None);
        frame(vec![], true);
        // Second tile of the middle row beneath the trigger.
        assert_eq!(
            click(area.right_top() + vec2(-323., 164.), true),
            Some(Action::SetWelcomeTheme(WelcomeTheme::Sakura))
        );
        assert!(!picker_owns_keyboard(&ctx));
        let christmas = area.right_top() + vec2(-33.0, 29.0);
        assert_eq!(click(christmas, false), None);
        assert_eq!(
            click(christmas, true),
            Some(Action::SetWelcomeTheme(WelcomeTheme::Christmas))
        );
        assert_eq!(
            click(area.center_bottom() - vec2(85.0, 79.0), true),
            Some(Action::ToggleWelcomeOnStartup(false))
        );
        let keep = area.center_bottom() + vec2(124.0, -79.0);
        assert_eq!(click(keep, false), None);
        assert_eq!(click(keep, true), Some(Action::KeepBackground(false)));
    }

    #[test]
    fn welcome_respects_pane_size_ui_zoom_and_explicit_collapse() {
        let area = Rect::from_min_size(egui::Pos2::ZERO, vec2(760.0, 420.0));
        assert!(expanded(area, EntryPhase::Welcome, 1.0));
        assert!(!expanded(area, EntryPhase::Welcome, 2.0));
        assert!(!expanded(area, EntryPhase::Compact, 1.0));
        assert!(!expanded(area, EntryPhase::Dismissed, 1.0));
    }
}
