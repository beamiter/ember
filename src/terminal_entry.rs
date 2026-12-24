//! Startup welcome overlay in the unused portion of a live Block terminal.
//!
//! Wallpapers share the history clip and animation clock. Only the picker and
//! welcome card own input, so the live shell remains usable.
use crate::{
    config::{welcome_scene, WelcomeTheme},
    keybindings::KeyBindings,
    session::EntryPhase,
};
use eframe::egui::{
    self, pos2, vec2, Align2, Color32, FontId, Pos2, Rect, RichText, Stroke, StrokeKind,
};
use std::time::Duration;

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
}

fn expanded(area: Rect, phase: EntryPhase, scale: f32) -> bool {
    phase == EntryPhase::Welcome && area.width() >= 500.0 * scale && area.height() >= 300.0 * scale
}

fn paint_radial_orb(
    painter: &egui::Painter,
    center: Pos2,
    rx: f32,
    ry: f32,
    rgb: (u8, u8, u8),
    peak_alpha: u8,
) {
    if peak_alpha == 0 || rx <= 1.0 || ry <= 1.0 {
        return;
    }
    let segments = 48usize;
    let mut mesh = egui::Mesh::default();
    let mid_alpha = ((peak_alpha as f32) * 0.42).round() as u8;
    mesh.colored_vertex(
        center,
        Color32::from_rgba_unmultiplied(rgb.0, rgb.1, rgb.2, peak_alpha),
    );
    // Inner ring (at 46% radius) for soft Gaussian-like falloff.
    for i in 0..segments {
        let angle = std::f32::consts::TAU * (i as f32) / (segments as f32);
        let p = pos2(
            center.x + angle.cos() * rx * 0.46,
            center.y + angle.sin() * ry * 0.46,
        );
        mesh.colored_vertex(
            p,
            Color32::from_rgba_unmultiplied(rgb.0, rgb.1, rgb.2, mid_alpha),
        );
    }
    // Outer ring (100% radius, transparent).
    for i in 0..segments {
        let angle = std::f32::consts::TAU * (i as f32) / (segments as f32);
        let p = pos2(center.x + angle.cos() * rx, center.y + angle.sin() * ry);
        mesh.colored_vertex(p, Color32::TRANSPARENT);
    }
    for i in 0..segments {
        let next = (i + 1) % segments;
        let inner_a = (1 + i) as u32;
        let inner_b = (1 + next) as u32;
        let outer_a = (1 + segments + i) as u32;
        let outer_b = (1 + segments + next) as u32;
        mesh.add_triangle(0, inner_a, inner_b);
        mesh.add_triangle(inner_a, outer_a, outer_b);
        mesh.add_triangle(inner_a, outer_b, inner_b);
    }
    painter.add(mesh);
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

fn paint_gemini_aura(painter: &egui::Painter, area: Rect, phase: f32, scale: f32) {
    let center = area.center() + vec2(0.0, -8.0 * scale);
    let breath = 0.5 + 0.5 * (phase * 0.85).sin();
    let span = (area.width().min(area.height()) / 520.0).clamp(0.6, 1.4) * scale;

    // 1. Gemini Sapphire Blue orb
    let orb1 = center
        + vec2(
            -104.0 * (phase * 0.62).cos() - 26.0,
            -54.0 * (phase * 0.48).sin() - 18.0,
        ) * span;
    let r1 = (210.0 + 36.0 * (phase * 0.72).sin()) * span;
    paint_radial_orb(
        painter,
        orb1,
        r1 * 1.15,
        r1 * 0.92,
        (66, 133, 244),
        ((0.24 + 0.10 * breath) * 255.0) as u8,
    );

    // 2. Nebula Violet / Amethyst orb
    let orb2 = center
        + vec2(
            110.0 * (phase * 0.53 + 1.8).cos() + 22.0,
            -38.0 * (phase * 0.67 + 0.9).sin() - 8.0,
        ) * span;
    let r2 = (204.0 + 34.0 * (phase * 0.64 + 1.5).sin()) * span;
    paint_radial_orb(
        painter,
        orb2,
        r2 * 1.12,
        r2 * 0.94,
        (155, 114, 203),
        ((0.23 + 0.09 * (1.0 - breath)) * 255.0) as u8,
    );

    // 3. Warm Gemini Rose orb
    let orb3 = center
        + vec2(
            72.0 * (phase * 0.46 + 3.4).sin(),
            66.0 + 24.0 * (phase * 0.74 + 2.2).cos(),
        ) * span;
    let r3 = (172.0 + 28.0 * (phase * 0.81 + 2.6).sin()) * span;
    paint_radial_orb(
        painter,
        orb3,
        r3 * 1.16,
        r3 * 0.86,
        (217, 101, 112),
        ((0.16 + 0.07 * breath) * 255.0) as u8,
    );

    // 4. Luminous Cyan central core bloom
    let core_r = (156.0 + 32.0 * breath) * span;
    paint_radial_orb(
        painter,
        center + vec2(0.0, -24.0 * span),
        core_r * 1.1,
        core_r,
        (56, 189, 248),
        ((0.15 + 0.09 * breath) * 255.0) as u8,
    );

    // 5. Sweeping iridescent Gemini breathing halo ring
    let ring_r = (212.0 + 12.0 * breath) * span;
    let segments = 64usize;
    let base_angle = phase * 0.38;
    let palette = [
        (66.0_f32, 133.0, 244.0),
        (56.0, 189.0, 248.0),
        (155.0, 114.0, 203.0),
        (217.0, 101.0, 112.0),
    ];
    for i in 0..segments {
        let f0 = i as f32 / segments as f32;
        let f1 = (i + 1) as f32 / segments as f32;
        let a0 = base_angle + f0 * std::f32::consts::TAU;
        let a1 = base_angle + f1 * std::f32::consts::TAU;
        let p0 = center + vec2(a0.cos(), a0.sin()) * ring_r;
        let p1 = center + vec2(a1.cos(), a1.sin()) * ring_r;
        let t = f0 * palette.len() as f32;
        let idx = (t.floor() as usize) % palette.len();
        let next = (idx + 1) % palette.len();
        let frac = t - t.floor();
        let r = (palette[idx].0 * (1.0 - frac) + palette[next].0 * frac) as u8;
        let g = (palette[idx].1 * (1.0 - frac) + palette[next].1 * frac) as u8;
        let b = (palette[idx].2 * (1.0 - frac) + palette[next].2 * frac) as u8;
        let shimmer = 0.5 + 0.5 * (f0 * std::f32::consts::TAU * 2.0 + phase * 1.1).sin();
        let alpha = ((0.08 + 0.16 * shimmer) * (0.75 + 0.25 * breath) * 255.0) as u8;
        painter.line_segment(
            [p0, p1],
            Stroke::new(1.5 * scale, Color32::from_rgba_unmultiplied(r, g, b, alpha)),
        );
    }

    // 6. Delicate twinkling 4-point starlight sparkles
    let sparkles = [
        (
            -242.0_f32,
            -124.0_f32,
            6.0_f32,
            0.0_f32,
            (168u8, 199u8, 250u8),
        ),
        (246.0, -108.0, 6.8, 1.7, (196, 181, 253)),
        (-258.0, 88.0, 4.8, 3.1, (125, 211, 252)),
        (252.0, 96.0, 5.4, 4.5, (245, 184, 194)),
        (16.0, -182.0, 4.4, 2.3, (232, 240, 254)),
    ];
    for (dx, dy, size, offset, (r, g, b)) in sparkles {
        let twinkle = 0.5 + 0.5 * (phase * 1.55 + offset).sin();
        let pos = center + vec2(dx, dy) * span;
        let sr = size * span * (0.78 + 0.34 * twinkle);
        let alpha = ((0.22 + 0.62 * twinkle) * 255.0) as u8;
        paint_sparkle(
            painter,
            pos,
            sr,
            Color32::from_rgba_unmultiplied(r, g, b, alpha),
        );
    }
}

fn paint_wallpaper(
    painter: &egui::Painter,
    area: Rect,
    theme: WelcomeTheme,
    phase: f32,
    scale: f32,
) {
    use welcome_scene::Shape;
    if theme == WelcomeTheme::Aura {
        paint_gemini_aura(painter, area, phase, scale);
        return;
    }
    let pos = |[x, y]: [f32; 2]| area.min + vec2(x, y);
    let color = |[r, g, b, a]: [u8; 4]| Color32::from_rgba_unmultiplied(r, g, b, a);
    welcome_scene::draw(
        theme,
        area.width(),
        area.height(),
        phase,
        |shape| match shape {
            Shape::Circle(p, radius, rgba) => {
                painter.circle_filled(pos(p), radius, color(rgba));
            }
            Shape::Glow(p, radius, [r, g, b, a]) => {
                paint_radial_orb(painter, pos(p), radius, radius, (r, g, b), a);
            }
            Shape::Triangle(points, rgba) => {
                painter.add(egui::Shape::convex_polygon(
                    points.map(pos).to_vec(),
                    color(rgba),
                    Stroke::NONE,
                ));
            }
            Shape::Line(points, width, rgba) => {
                let ends = points.map(pos);
                painter.line_segment(ends, Stroke::new(width, color(rgba)));
                // The reindeer's body and joints use round caps. Leave
                // translucent snowflake strokes alone to avoid bright seams.
                if rgba[3] == 255 {
                    for end in ends {
                        painter.circle_filled(end, width * 0.5, color(rgba));
                    }
                }
            }
        },
    );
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
    }
}

fn theme_picker(
    ui: &mut egui::Ui,
    area: Rect,
    current: WelcomeTheme,
    scale: f32,
) -> Option<Action> {
    let size = vec2(84.0, 26.0) * scale;
    let width = (size.x + 2.0 * scale) * WelcomeTheme::ALL.len() as f32 + 6.0 * scale;
    let strip = Rect::from_min_size(
        area.right_top() + vec2(-width - 14.0 * scale, 12.0 * scale),
        vec2(width, size.y + 8.0 * scale),
    );
    ui.painter().rect(
        strip,
        12.0 * scale,
        Color32::from_rgba_unmultiplied(14, 24, 41, 238),
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(164, 202, 245, 68)),
        StrokeKind::Inside,
    );
    let mut selection = None;
    for (index, theme) in WelcomeTheme::ALL.into_iter().enumerate() {
        let x = index as f32 * (size.x + 2.0 * scale);
        let rect = Rect::from_min_size(strip.min + vec2(x, 0.0) + vec2(4.0, 4.0) * scale, size);
        let selected = current == theme;
        let (tint, background) = theme_colors(theme);
        let button = egui::Button::new(
            RichText::new(theme.label())
                .size(12.0 * scale)
                .color(if selected { tint } else { MUTED }),
        )
        .min_size(size)
        .selected(selected)
        .fill(if selected {
            background
        } else if ui.rect_contains_pointer(rect) {
            Color32::from_rgb(34, 49, 72)
        } else {
            Color32::TRANSPARENT
        })
        .stroke(if selected {
            Stroke::new(1.0, tint.gamma_multiply(0.5))
        } else {
            Stroke::NONE
        })
        .corner_radius(8.0 * scale);
        let response = ui.put(rect, button).on_hover_text("Welcome theme");
        if response.clicked() {
            response.surrender_focus();
            selection = (!selected).then_some(Action::SetWelcomeTheme(theme));
        }
    }
    selection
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
    reduced_motion: bool,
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

    let anim_phase = if reduced_motion {
        0.85_f32
    } else {
        let interval = if theme == WelcomeTheme::Aura { 16 } else { 33 };
        ui.ctx()
            .request_repaint_after(Duration::from_millis(interval));
        (ui.ctx().input(|i| i.time) as f32) + 0.85
    };
    let breath = 0.5 + 0.5 * (anim_phase * 0.85).sin();

    paint_wallpaper(&painter, area, theme, anim_phase, scale);

    entry.spacing_mut().interact_size.y = 24.0 * scale;
    entry.spacing_mut().button_padding = vec2(5.0, 2.0) * scale;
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
    let (tint, background) = theme_colors(theme);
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

    // Live-persisted "Show welcome page on startup" toggle pill
    let toggle_pill = Rect::from_center_size(at(0.0, below - 27.0), vec2(236.0, 28.0) * scale);
    painter.rect(
        toggle_pill,
        14.0 * scale,
        Color32::from_rgba_unmultiplied(17, 27, 45, 180),
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(138, 180, 248, 56)),
        StrokeKind::Inside,
    );
    let mut show_default = show_welcome_on_startup;
    let checkbox = egui::Checkbox::new(
        &mut show_default,
        RichText::new("Show welcome page on startup")
            .size(12.0 * scale)
            .color(MUTED),
    );
    if entry
        .put(toggle_pill.shrink2(vec2(10.0, 2.0) * scale), checkbox)
        .changed()
    {
        return Some(Action::ToggleWelcomeOnStartup(show_default));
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
        let christmas = area.right_top() + vec2(-60.0, 29.0);
        assert_eq!(click(christmas, false), None);
        assert_eq!(
            click(christmas, true),
            Some(Action::SetWelcomeTheme(WelcomeTheme::Christmas))
        );
        assert_eq!(
            click(area.center_bottom() - vec2(0.0, 79.0), true),
            Some(Action::ToggleWelcomeOnStartup(false))
        );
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
