//! One clipped, non-interactive layer beneath both terminal rendering backends.
use crate::config::{welcome_scene, WelcomeTheme};
use egui::{vec2, Color32, Pos2, Rect, Stroke};
use std::time::Duration;

#[derive(Clone, Copy)]
pub(crate) struct Wallpaper {
    pub theme: WelcomeTheme,
    pub keep: bool,
    /// Only the initial single-pane session can display the full card.
    pub welcome_scale: Option<f32>,
}

pub(crate) fn fits_welcome(area: Rect, scale: f32) -> bool {
    area.width() >= 500.0 * scale && area.height() >= 300.0 * scale
}

fn reduced_motion(ctx: &egui::Context) -> bool {
    ctx.data(|data| {
        data.get_temp::<bool>(egui::Id::new("organism_system_reduced_motion"))
            .unwrap_or(false)
    })
}

pub(crate) fn phase(ctx: &egui::Context) -> f32 {
    if reduced_motion(ctx) {
        0.85
    } else {
        ctx.input(|i| i.time as f32) + 0.85
    }
}

impl Wallpaper {
    pub(super) fn paint(self, painter: &egui::Painter, area: Rect, entry: bool, bg: Color32) {
        let welcome = entry
            && self
                .welcome_scale
                .is_some_and(|scale| fits_welcome(area, scale));
        let clip = painter.clip_rect().intersect(area.shrink(1.0));
        if !clip.is_positive() || (!welcome && (!self.keep || bg.a() == 0)) {
            return;
        }
        let painter = painter.with_clip_rect(clip);
        let ctx = painter.ctx();
        if !reduced_motion(ctx)
            && ctx.input(|i| i.focused && !i.viewport().minimized.unwrap_or(false))
        {
            ctx.request_repaint_after(Duration::from_millis(if welcome { 33 } else { 66 }));
        }
        paint_scene(
            &painter,
            area,
            self.theme,
            phase(ctx),
            (!welcome).then_some(bg),
        );
    }
}

// Blend each color toward the active terminal palette. This leaves the
// whole scene subdued even where snowflakes, stars and tree lights overlap.
fn scene_tint(theme: WelcomeTheme, bg: Option<Color32>) -> impl Fn([u8; 4]) -> [u8; 4] {
    let [r, g, b, alpha] = bg.unwrap_or(Color32::WHITE).to_srgba_unmultiplied();
    let light = u32::from(r) * 3 + u32::from(g) * 6 + u32::from(b) > 1400;
    let weight = match (theme, light) {
        (WelcomeTheme::Aura, false) => 0.40,
        (WelcomeTheme::Aura, true) => 0.24,
        (_, false) => 0.23,
        (_, true) => 0.14,
    };
    move |rgba| {
        if bg.is_none() {
            return rgba;
        }
        let mix = |base: u8, c: u8| (base as f32 + (c as f32 - base as f32) * weight).round() as u8;
        [
            mix(r, rgba[0]),
            mix(g, rgba[1]),
            mix(b, rgba[2]),
            (rgba[3] as u16 * alpha as u16 / 255) as u8,
        ]
    }
}

pub(crate) fn paint_radial_orb(
    painter: &egui::Painter,
    center: Pos2,
    radius: f32,
    rgb: (u8, u8, u8),
    peak_alpha: u8,
) {
    if peak_alpha == 0 || radius <= 1.0 {
        return;
    }
    // Interpolate alpha in one mesh. The radial falloff is flat at both ends
    // so even the broad, moving highlights fade into the pane without a rim.
    const SIDES: u32 = 48;
    let rings = if radius > 120.0 { 10 } else { 4 };
    let color = |alpha| Color32::from_rgba_unmultiplied(rgb.0, rgb.1, rgb.2, alpha);
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(center, color(peak_alpha));
    for side in 0..SIDES {
        let angle = std::f32::consts::TAU * side as f32 / SIDES as f32;
        let ray = vec2(angle.cos(), angle.sin()) * radius;
        let a = 1 + side * rings;
        let b = 1 + (side + 1) % SIDES * rings;
        mesh.add_triangle(0, a, b);
        for ring in 0..rings {
            let t = (ring + 1) as f32 / rings as f32;
            let alpha = (peak_alpha as f32 * (1.0 - t * t).powi(3)).round() as u8;
            mesh.colored_vertex(center + ray * t, color(alpha));
            if ring > 0 {
                let (i, j) = (a + ring, b + ring);
                mesh.add_triangle(i - 1, i, j);
                mesh.add_triangle(i - 1, j, j - 1);
            }
        }
    }
    painter.add(mesh);
}

fn paint_scene(
    painter: &egui::Painter,
    area: Rect,
    theme: WelcomeTheme,
    phase: f32,
    bg: Option<Color32>,
) {
    use welcome_scene::Shape;
    let tint = scene_tint(theme, bg);
    let pos = |[x, y]: [f32; 2]| area.min + vec2(x, y);
    let color = |rgba| {
        let [r, g, b, a] = tint(rgba);
        Color32::from_rgba_unmultiplied(r, g, b, a)
    };
    let paint = |shape| match shape {
        Shape::Circle(p, radius, rgba) => {
            painter.circle_filled(pos(p), radius, color(rgba));
        }
        Shape::Glow(p, radius, rgba) => {
            let [r, g, b, a] = tint(rgba);
            paint_radial_orb(painter, pos(p), radius, (r, g, b), a);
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
    };
    if bg.is_some() {
        welcome_scene::draw_workspace(theme, area.width(), area.height(), phase, paint);
    } else if theme == WelcomeTheme::Aura {
        welcome_scene::draw_aura(area.width(), area.height(), phase, paint);
    } else {
        welcome_scene::draw(theme, area.width(), area.height(), phase, paint);
    }
}
