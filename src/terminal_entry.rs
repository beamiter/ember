//! Session choices in the unused portion of a live Block terminal.
use crate::{keybindings::KeyBindings, session::EntryPhase};
use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Rect, RichText, Stroke, StrokeKind};

const TEXT: Color32 = Color32::from_rgb(230, 237, 247);
const MUTED: Color32 = Color32::from_rgb(164, 181, 205);
const ACCENT: Color32 = Color32::from_rgb(133, 175, 255);
const BORDER: Color32 = Color32::from_rgb(43, 60, 85);
const PANEL: Color32 = Color32::from_rgb(20, 31, 48);

#[derive(Clone, Copy)]
pub(crate) enum Action {
    Focus,
    Remote,
    New,
}

fn expanded(area: Rect, phase: EntryPhase, scale: f32) -> bool {
    phase == EntryPhase::Welcome && area.width() >= 500.0 * scale && area.height() >= 280.0 * scale
}

pub(crate) fn show(
    ui: &mut egui::Ui,
    area: Rect,
    session: &str,
    phase: EntryPhase,
    keys: &KeyBindings,
    scale: f32,
    enabled: bool,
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

    let bold = egui::FontFamily::Name("reference-chrome-bold".into());
    let center = area.center();
    let at = |dx, dy| center + vec2(dx, dy) * scale;
    // A single translucent mesh fades to the history background at the edges.
    let mut glow = egui::Mesh::default();
    glow.colored_vertex(center, Color32::from_rgba_unmultiplied(112, 165, 244, 28));
    let radius = area.size() * 0.5;
    for i in 0..48 {
        let dir = egui::Vec2::angled(std::f32::consts::TAU * i as f32 / 48.0);
        glow.colored_vertex(center + dir * radius, Color32::TRANSPARENT);
        glow.add_triangle(0, i + 1, (i + 1) % 48 + 1);
    }
    painter.add(glow);
    let symbol = Rect::from_center_size(at(0.0, -99.0), egui::Vec2::splat(56.0 * scale));
    painter.rect(
        symbol,
        15.0,
        Color32::from_rgb(30, 46, 70),
        Stroke::new(1.0, Color32::from_rgb(87, 121, 176)),
        StrokeKind::Inside,
    );
    painter.text(
        symbol.center(),
        Align2::CENTER_CENTER,
        ">_",
        FontId::monospace(22.0 * scale),
        ACCENT,
    );
    painter.text(
        at(0.0, -43.0),
        Align2::CENTER_CENTER,
        "Start a terminal session",
        FontId::new(21.0 * scale, bold.clone()),
        TEXT,
    );
    for (dy, line) in [
        (
            -10.0,
            "Type below to use the current shell, open a new one,",
        ),
        (9.0, "or connect to an SSH host."),
    ] {
        painter.text(
            at(0.0, dy),
            Align2::CENTER_CENTER,
            line,
            FontId::proportional(14.0 * scale),
            MUTED,
        );
    }

    for (action, caption, dx, width) in [
        (Action::Focus, "Use this shell", -139.0, 128.0),
        (Action::Remote, "Connect over SSH", 12.0, 158.0),
        (Action::New, "New shell", 151.0, 104.0),
    ] {
        let rect = Rect::from_center_size(at(dx, 54.0), vec2(width, 34.0) * scale);
        let primary = matches!(action, Action::Focus);
        let hover = enabled && entry.rect_contains_pointer(rect);
        let fill = if hover {
            Color32::from_rgb(53, 76, 112)
        } else if primary {
            Color32::from_rgb(30, 48, 75)
        } else {
            Color32::from_rgb(44, 57, 78)
        };
        let button = egui::Button::new(
            RichText::new(caption)
                .family(bold.clone())
                .size(13.0 * scale)
                .color(if primary { ACCENT } else { TEXT }),
        )
        .fill(fill)
        .stroke(Stroke::new(
            1.0,
            if primary || hover {
                Color32::from_rgb(87, 121, 176)
            } else {
                BORDER
            },
        ))
        .corner_radius(9.0);
        if entry.put(rect, button).clicked() {
            return Some(action);
        }
    }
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
    let gap = 18.0 * scale;
    total += gap * hints.len().saturating_sub(1) as f32;
    if !hints.is_empty() && total + 24.0 <= area.width() {
        let mut left = x - total / 2.0;
        painter.hline(
            left..=left + total,
            at(0.0, 93.0).y,
            Stroke::new(1.0, BORDER),
        );
        for (key, text, width) in hints {
            let key_width = key.size().x + 12.0 * scale;
            let y = at(0.0, 119.0).y;
            let rect = Rect::from_center_size(
                pos2(left + key_width / 2.0, y),
                vec2(key_width, 18.0 * scale),
            );
            painter.rect(
                rect,
                4.0,
                PANEL,
                Stroke::new(1.0, BORDER),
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
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn welcome_respects_pane_size_ui_zoom_and_explicit_collapse() {
        let area = Rect::from_min_size(egui::Pos2::ZERO, vec2(760.0, 420.0));
        assert!(expanded(area, EntryPhase::Welcome, 1.0));
        assert!(!expanded(area, EntryPhase::Welcome, 2.0));
        assert!(!expanded(area, EntryPhase::Compact, 1.0));
        assert!(!expanded(area, EntryPhase::Dismissed, 1.0));
    }
}
