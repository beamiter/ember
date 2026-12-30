//! One clipped, non-interactive layer beneath both terminal rendering backends.
use crate::config::{welcome_scene, WelcomeTheme};
use egui::{vec2, Color32, Pos2, Rect, Stroke};
use std::time::Duration;

#[derive(Clone, Copy)]
pub(crate) struct Wallpaper {
    pub theme: WelcomeTheme,
    pub keep: bool,
    /// Host preference plus modal eligibility; focus and system motion are checked locally.
    pub animate: bool,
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

fn welcome_phase_id() -> egui::Id {
    egui::Id::new("terminal-welcome-phase")
}

// The single welcome card pulses on the same clock as the wallpaper.
#[allow(
    dead_code,
    reason = "The native binary reads the phase for its welcome card"
)]
pub(crate) fn phase(ctx: &egui::Context) -> f64 {
    ctx.data(|d| d.get_temp(welcome_phase_id())).unwrap_or(0.85)
}

/// Each visible pane keeps two immutable meshes. Terminal repaints during
/// bursts of output reuse both, even when the terminal itself runs at 120 Hz.
#[derive(Default)]
pub(super) struct Animation {
    key: Option<LayerKey>,
    backdrop: Option<egui::Shape>,
    baked: Option<egui_wgpu::CachedLayer>,
    changed_at: f64,
    motion: Option<egui::Shape>,
    sampled: f64,
    elapsed: f64,
    due: Option<f64>,
    revision: Option<u64>,
    busy_until: f64,
    pub(super) software_adapter: Option<bool>,
    resume_at: Option<f64>,
    pointer: Option<Pos2>,
}

#[derive(Clone, PartialEq)]
struct LayerKey {
    area: Rect,
    theme: WelcomeTheme,
    tint: Option<Color32>,
    minute: u16,
    density: f32,
    reduced: bool,
}

impl Animation {
    /// Glow has no adapter type. Recognize explicit software driver names,
    /// including a backend named inside an ANGLE or Zink renderer string.
    /// Mesa, LLVM and OpenGL alone are also common on hardware drivers.
    pub(super) fn observe_glow_renderer(&mut self, renderer: &str) {
        let software = renderer.trim().eq_ignore_ascii_case("software rasterizer")
            || renderer
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| {
                    ["llvmpipe", "softpipe", "swrast", "swiftshader"]
                        .iter()
                        .any(|name| word.eq_ignore_ascii_case(name))
                });
        if software {
            self.software_adapter = Some(true);
        }
    }

    fn interval(
        &mut self,
        now: f64,
        revision: u64,
        input: bool,
        welcome: bool,
        hover: bool,
    ) -> f64 {
        let output = self
            .revision
            .replace(revision)
            .is_some_and(|old| old != revision);
        let late = self.due.is_some_and(|deadline| now - deadline > 0.035);
        if input || output || late {
            self.busy_until = now + 0.48;
        }
        // A late presentation can lower the animation rate, but only real
        // activity may postpone the next wallpaper wake on a CPU adapter.
        // Otherwise an overloaded surface could keep itself paused forever.
        if self.software_adapter == Some(true) && !welcome {
            if input || output {
                self.resume_at = Some(self.busy_until);
            } else if self.resume_at.is_some_and(|due| now >= due) {
                self.resume_at = None;
            }
        } else {
            self.resume_at = None;
        }
        1.0 / if now < self.busy_until {
            10.
        } else if welcome || hover {
            30.
        } else {
            24.
        }
    }
}

impl Wallpaper {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint(
        self,
        painter: &egui::Painter,
        area: Rect,
        entry: bool,
        bg: Color32,
        state: &mut Animation,
        revision: u64,
        render: Option<&egui_wgpu::RenderState>,
    ) {
        let welcome = entry
            && self
                .welcome_scale
                .is_some_and(|scale| fits_welcome(area, scale));
        let clip = painter.clip_rect().intersect(area.shrink(1.0));
        if !clip.is_positive() || (!welcome && (!self.keep || bg.a() == 0)) {
            *state = Animation {
                software_adapter: state.software_adapter,
                ..Animation::default()
            };
            return;
        }
        let painter = painter.with_clip_rect(clip);
        let ctx = painter.ctx();
        let reduced = reduced_motion(ctx);
        let (now, active, target, input) = ctx.input(|i| {
            let active = i.focused && !i.viewport().minimized.unwrap_or(false);
            let hover = i.pointer.hover_pos().filter(|pos| clip.contains(*pos));
            let busy = i.events.iter().any(|event| {
                matches!(
                    event,
                    egui::Event::Key { pressed: true, .. }
                        | egui::Event::Text(_)
                        | egui::Event::Paste(_)
                        | egui::Event::MouseWheel { .. }
                )
            });
            (i.time, active, hover, busy)
        });
        let animate = active && self.animate && !reduced;
        let running = state.due.is_some();
        let interval = state.interval(now, revision, input, welcome, target.is_some());
        let elapsed = now - state.sampled;
        let mut scene = welcome_scene::Scene::new(self.theme, 0.85, !welcome, None);
        let key = LayerKey {
            area,
            theme: self.theme,
            tint: (!welcome).then_some(bg),
            minute: scene.minute,
            density: ctx.pixels_per_point(),
            reduced,
        };
        let changed = state.key.as_ref() != Some(&key);
        // Terminal input, output and resize still paint the cached meshes.
        // Avoid rebuilding motion or requesting intermediate decorative frames.
        let advance =
            animate && state.resume_at.is_none() && (elapsed >= interval || elapsed < 0.0);
        if changed || running != animate || advance {
            if changed {
                state.pointer = None;
                state.baked = None;
                state.changed_at = now;
                state.backdrop = Some(layer(&key, 1.0, |emit| {
                    scene.background(area.width(), area.height(), emit)
                }));
            }
            if !animate {
                state.pointer = None;
            } else {
                // Ignore time spent off screen or asleep. Advancing the
                // foreground is independent of terminal repaint frequency.
                if running {
                    state.elapsed += elapsed.clamp(0., 0.15);
                }
                state.pointer = target.map(|point| {
                    state.pointer.map_or(point, |from| {
                        from.lerp(point, 1. - (-14. * elapsed.max(0.) as f32).exp())
                    })
                });
                scene.pointer = state.pointer.map(|p| (p - area.min).into());
            }
            if !reduced {
                scene.seconds += state.elapsed;
            }
            if welcome {
                ctx.data_mut(|d| d.insert_temp(welcome_phase_id(), scene.seconds));
            }
            state.motion = Some(layer(&key, 1.0, |emit| {
                scene.foreground(area.width(), area.height(), emit)
            }));
            state.sampled = now;
            state.key = Some(key);
        }
        // Do not upload a full-size surface for every step of a resize.
        // The foreground clock stays independent of the static landscape.
        if !welcome
            && active
            && !input
            && state.resume_at.is_none()
            && bg.a() == 255
            && state.software_adapter == Some(true)
            && state.baked.is_none()
            && now - state.changed_at >= 0.10
            && !ctx.will_discard()
        {
            if let (Some(render), Some(egui::Shape::Mesh(mesh))) = (render, &state.backdrop) {
                state.baked = egui_wgpu::CachedLayer::from_vertex_colors(
                    render,
                    mesh,
                    area,
                    ctx.pixels_per_point(),
                );
            }
        }
        if let Some(image) = &state.baked {
            painter.add(image.image());
        } else {
            painter.extend(state.backdrop.iter().cloned());
        }
        painter.extend(state.motion.iter().cloned());
        state.due = animate.then_some(state.resume_at.unwrap_or(state.sampled + interval));
        if let Some(due) = state.due {
            let delay = (due - now).max(0.001);
            // egui subtracts predicted_dt. An early wakeup with a cached
            // frame would otherwise request another immediate repaint.
            let predicted =
                ctx.input(|i| Duration::try_from_secs_f32(i.predicted_dt).unwrap_or_default());
            ctx.request_repaint_after(Duration::from_secs_f64(delay).saturating_add(predicted));
        } else if active && self.theme == WelcomeTheme::Daylight {
            ctx.request_repaint_after(Duration::from_secs(60));
        }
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

#[allow(dead_code, reason = "The native binary paints the welcome card glow")]
pub(crate) fn paint_radial_orb(
    painter: &egui::Painter,
    center: Pos2,
    radius: f32,
    rgb: (u8, u8, u8),
    peak_alpha: u8,
) {
    let mut mesh = egui::Mesh::default();
    radial_orb(&mut mesh, center, radius, rgb, peak_alpha);
    painter.add(mesh);
}

fn radial_orb(mesh: &mut egui::Mesh, center: Pos2, radius: f32, rgb: (u8, u8, u8), peak_alpha: u8) {
    if peak_alpha == 0 || radius <= 1.0 {
        return;
    }
    // Interpolate alpha in one mesh. The radial falloff is flat at both ends
    // so even the broad, moving highlights fade into the pane without a rim.
    let sides = if radius > 45. { 48 } else { 16 };
    let rings = if radius > 120.0 { 10 } else { 4 };
    let color = |alpha| Color32::from_rgba_unmultiplied(rgb.0, rgb.1, rgb.2, alpha);
    let origin = mesh.vertices.len() as u32;
    mesh.colored_vertex(center, color(peak_alpha));
    for side in 0..sides {
        let angle = std::f32::consts::TAU * side as f32 / sides as f32;
        let ray = vec2(angle.cos(), angle.sin()) * radius;
        let a = origin + 1 + side * rings;
        let b = origin + 1 + (side + 1) % sides * rings;
        mesh.add_triangle(origin, a, b);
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
}

// Pre-tessellate paths and batch quads directly. The mesh contains no text
// or atlas-specific discs, so it survives font atlas changes.
fn layer(
    key: &LayerKey,
    scale: f32,
    draw: impl FnOnce(&mut dyn FnMut(welcome_scene::Shape)),
) -> egui::Shape {
    use welcome_scene::Shape;
    let tint = scene_tint(key.theme, key.tint);
    let pos = |[x, y]: [f32; 2]| key.area.min + vec2(x, y) * scale;
    let color = |rgba| {
        let [r, g, b, a] = tint(rgba);
        Color32::from_rgba_unmultiplied(r, g, b, a)
    };
    let mut mesh = egui::Mesh::default();
    let mut tess = egui::epaint::Tessellator::new(key.density, Default::default(), [1, 1], vec![]);
    tess.set_clip_rect(key.area);
    draw(&mut |shape| match shape {
        Shape::Circle(p, radius, rgba) => {
            tess.tessellate_shape(
                egui::Shape::circle_filled(pos(p), radius * scale, color(rgba)),
                &mut mesh,
            );
        }
        Shape::Glow(p, radius, rgba) => {
            let [r, g, b, a] = tint(rgba);
            radial_orb(&mut mesh, pos(p), radius * scale, (r, g, b), a);
        }
        Shape::Quad(points, [start, end]) => {
            let i = mesh.vertices.len() as u32;
            for (j, p) in points.into_iter().enumerate() {
                mesh.colored_vertex(pos(p), color(if j < 2 { start } else { end }));
            }
            mesh.add_triangle(i, i + 1, i + 2);
            mesh.add_triangle(i, i + 2, i + 3);
        }
        Shape::Triangle(points, rgba) => {
            tess.tessellate_shape(
                egui::Shape::convex_polygon(points.map(pos).to_vec(), color(rgba), Stroke::NONE),
                &mut mesh,
            );
        }
        Shape::Line(points, width, rgba) => {
            let ends = points.map(pos);
            let line = egui::Shape::line_segment(ends, Stroke::new(width * scale, color(rgba)));
            tess.tessellate_shape(line, &mut mesh);
            if rgba[3] == 255 && width * scale > 2. {
                for end in ends {
                    tess.tessellate_shape(
                        egui::Shape::circle_filled(end, width * scale * 0.5, color(rgba)),
                        &mut mesh,
                    );
                }
            }
        }
    });
    if mesh.is_empty() {
        egui::Shape::Noop
    } else {
        egui::Shape::mesh(mesh)
    }
}

#[allow(
    dead_code,
    reason = "The native binary paints the wallpaper picker previews"
)]
pub(crate) fn thumbnail(painter: &egui::Painter, area: Rect, theme: WelcomeTheme) {
    let scene = welcome_scene::Scene::new(theme, 2.5, false, None);
    let key = LayerKey {
        area,
        theme,
        tint: None,
        minute: scene.minute,
        density: painter.ctx().pixels_per_point(),
        reduced: true,
    };
    let scale = area.width() / 720.;
    let id = egui::Id::new(("theme-preview", theme.as_str()));
    let cached = painter
        .ctx()
        .data(|d| d.get_temp::<(LayerKey, egui::Shape)>(id));
    let preview = if let Some((_, shape)) = cached.filter(|(k, _)| k == &key) {
        shape
    } else {
        let shape = layer(&key, scale, |emit| {
            scene.draw(720., area.height() / scale, emit)
        });
        painter
            .ctx()
            .data_mut(|d| d.insert_temp(id, (key, shape.clone())));
        shape
    };
    painter.with_clip_rect(area).add(preview);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glow_pauses_only_recognized_software_drivers_during_terminal_activity() {
        for renderer in [
            "llvmpipe (LLVM 19.1.7, 256 bits)",
            "softpipe",
            "Mesa swrast",
            "Software Rasterizer",
            "ANGLE (Google, Vulkan 1.3.0 (SwiftShader Device (Subzero)))",
            "zink Vulkan 1.3 (LLVMpipe (LLVM 18.1.8, 256 bits))",
        ] {
            let mut state = Animation::default();
            state.observe_glow_renderer(renderer);
            state.interval(0., 1, true, false, false);
            assert_eq!(state.resume_at, Some(0.48), "{renderer}");
            state.interval(0.2, 2, false, false, false);
            assert_eq!(state.resume_at, Some(0.2 + 0.48), "{renderer}");
            state.interval(0.7, 2, false, false, false);
            assert_eq!(state.resume_at, None, "{renderer}");
            state.interval(0.8, 2, true, true, false);
            assert_eq!(state.resume_at, None, "welcome: {renderer}");
        }
        for renderer in [
            "Mesa Intel(R) UHD Graphics 620 (KBL GT2)",
            "AMD Radeon RX 6800 (radeonsi, navi21, LLVM 18.1.8)",
            "NVIDIA GeForce RTX 3080/PCIe/SSE2",
            "UnknownSoftpipeDevice",
            "",
        ] {
            let mut state = Animation::default();
            state.observe_glow_renderer(renderer);
            state.interval(0., 1, true, false, false);
            assert_eq!(state.software_adapter, None, "{renderer}");
            assert_eq!(state.resume_at, None, "{renderer}");
        }
    }

    #[test]
    fn busy_panes_throttle_then_recover() {
        let mut state = Animation::default();
        let idle = state.interval(0., 10, false, false, false);
        let interactive = state.interval(0.1, 10, false, false, true);
        let busy = state.interval(0.2, 11, false, false, true);
        assert!(interactive < idle && busy > idle * 2.);
        assert_eq!(state.interval(0.6, 11, false, false, false), busy);
        assert_eq!(state.interval(0.8, 11, false, false, false), idle);
        assert_eq!(state.interval(0.9, 11, true, false, false), busy);
        assert_eq!(state.interval(1.6, 11, false, true, false), interactive);
    }

    #[test]
    fn only_active_cpu_terminal_defers_decorative_frames() {
        for (software, welcome) in [(false, false), (true, true)] {
            let mut state = Animation {
                software_adapter: Some(software),
                ..Animation::default()
            };
            assert_eq!(state.interval(1., 1, true, welcome, false), 0.1);
            assert!(state.resume_at.is_none());
        }
        let mut state = Animation {
            software_adapter: Some(true),
            ..Animation::default()
        };
        let ctx = egui::Context::default();
        let area = Rect::from_min_size(Pos2::ZERO, vec2(800., 480.));
        let wallpaper = Wallpaper {
            theme: WelcomeTheme::Rain,
            keep: true,
            animate: true,
            welcome_scale: None,
        };
        let mut frame = |time, revision, typing| {
            let input = egui::RawInput {
                time: Some(time),
                focused: true,
                screen_rect: Some(area),
                events: if typing {
                    vec![egui::Event::Text("a".into())]
                } else {
                    vec![]
                },
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                wallpaper.paint(
                    ui.painter(),
                    area,
                    false,
                    Color32::BLACK,
                    &mut state,
                    revision,
                    None,
                );
            });
            output.textures_delta.clear();
            let Some(egui::Shape::Mesh(mesh)) = &state.motion else {
                panic!("expected the cached wallpaper to remain visible");
            };
            (state.due.unwrap(), mesh.clone())
        };
        let (_, initial) = frame(0., 1, false);
        let (after_key, held) = frame(0.01, 1, true);
        assert_eq!(after_key, 0.01 + 0.48);
        assert!(std::sync::Arc::ptr_eq(&initial, &held));
        let (after_output, held) = frame(0.2, 2, false);
        assert_eq!(after_output, 0.2 + 0.48);
        assert!(std::sync::Arc::ptr_eq(&initial, &held));
        let (unchanged, held) = frame(0.6, 2, false);
        assert_eq!(unchanged, after_output);
        assert!(std::sync::Arc::ptr_eq(&initial, &held));
        // A late wake must advance the animation, not restart the 480 ms pause.
        let (next, resumed) = frame(0.8, 2, false);
        assert!(next > 0.8 && next < 1.0);
        assert!(!std::sync::Arc::ptr_eq(&initial, &resumed));
    }

    #[test]
    fn late_frames_back_off_and_pauses_freeze_motion() {
        let mut animation = Animation::default();
        let ctx = egui::Context::default();
        let area = Rect::from_min_size(Pos2::ZERO, vec2(800., 480.));
        let mut wallpaper = Wallpaper {
            theme: WelcomeTheme::Rain,
            keep: true,
            animate: true,
            welcome_scale: Some(1.),
        };
        let mut frame = |time, focused, reduced, animate| {
            wallpaper.animate = animate;
            ctx.data_mut(|d| {
                d.insert_temp(egui::Id::new("organism_system_reduced_motion"), reduced)
            });
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    focused,
                    screen_rect: Some(area),
                    events: vec![egui::Event::PointerMoved(area.center())],
                    ..Default::default()
                },
                |ui| {
                    wallpaper.paint(
                        ui.painter(),
                        area,
                        true,
                        Color32::BLACK,
                        &mut animation,
                        1,
                        None,
                    )
                },
            );
            output.textures_delta.clear();
            let mesh = |shape: &Option<egui::Shape>| match shape {
                Some(egui::Shape::Mesh(m)) => m.clone(),
                _ => panic!("expected a batched wallpaper layer"),
            };
            (
                phase(&ctx),
                animation.due,
                animation.pointer,
                mesh(&animation.backdrop),
                mesh(&animation.motion),
            )
        };
        let initial = frame(0., true, false, true);
        assert!(initial.2.is_some());
        let early = frame(0.01, true, false, true);
        assert!(std::sync::Arc::ptr_eq(&initial.4, &early.4));
        let late = frame(0.11, true, false, true);
        assert!(late.1.unwrap() > 0.20);
        assert!(std::sync::Arc::ptr_eq(&late.3, &initial.3));
        assert!(!std::sync::Arc::ptr_eq(&late.4, &initial.4));
        let paused = frame(0.13, false, false, true);
        assert!(paused.1.is_none() && paused.2.is_none());
        assert_eq!(paused.0, late.0);
        let resumed = frame(1000., true, false, true);
        assert_eq!(resumed.0, late.0);
        let static_frame = frame(1000.1, true, false, false);
        assert!(static_frame.1.is_none() && static_frame.2.is_none());
        assert_eq!(static_frame.0, resumed.0);
        assert!(std::sync::Arc::ptr_eq(&static_frame.3, &resumed.3));
        let static_again = frame(1100., true, false, false);
        assert_eq!(static_again.0, static_frame.0);
        assert!(static_again.1.is_none());
        assert!(std::sync::Arc::ptr_eq(&static_frame.4, &static_again.4));
        let motion_resumed = frame(1200., true, false, true);
        assert_eq!(motion_resumed.0, static_frame.0);
        assert!(motion_resumed.1.is_some());
        let still = frame(1200.2, true, true, true);
        assert!(still.1.is_none() && still.2.is_none());
        assert_eq!(still.0, 0.85);
    }
}
