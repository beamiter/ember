//! Native glyph shaping and overlay painting, independent of transport and layout.
use companion_host::expressions::BodyGrid;
use egui::{Color32, FontId, Galley, Rect, Ui};
use jterm_core::companion_host::atlas;
use std::sync::Arc;

pub(crate) fn protected_region(
    region: Option<Rect>,
    input_or_ime_or_approval: bool,
    selecting: bool,
) -> Option<Rect> {
    if input_or_ime_or_approval || selecting {
        None
    } else {
        region.filter(|r| r.is_finite() && r.is_positive())
    }
}
const GLYPH_SIZE: f32 = 11.;

fn glyph_style(color: Color32) -> egui::TextFormat {
    egui::TextFormat {
        font_id: FontId::monospace(GLYPH_SIZE),
        color,
        line_height: Some(GLYPH_SIZE),
        ..Default::default()
    }
}

#[derive(Default)]
pub(crate) struct GridMetrics {
    key: Option<(u32, u32)>,
    sizes: [egui::Vec2; 3],
}

impl GridMetrics {
    /// Measure the same monospace rows the actual galley will use. The
    /// fractional advance can be more than 6.6 points, especially at a
    /// non-integral display scale. Never add rows to the document.
    pub(crate) fn refresh(&mut self, ui: &Ui) -> bool {
        let scale = ui.ctx().pixels_per_point();
        ui.fonts_mut(|fonts| {
            let advance = fonts.glyph_width(&FontId::monospace(GLYPH_SIZE), 'M');
            let key = (scale.to_bits(), advance.to_bits());
            if self.key == Some(key) {
                return false;
            }
            self.key = Some(key);
            self.sizes = BodyGrid::ALL.map(|grid| {
                let (cols, rows) = grid.dimensions();
                let mut job = egui::text::LayoutJob::default();
                job.append(
                    &vec!["M".repeat(cols); rows].join("\n"),
                    0.,
                    glyph_style(Color32::WHITE),
                );
                let size = fonts.layout_job(job).size();
                egui::vec2(size.x.ceil(), size.y.ceil())
            });
            true
        })
    }

    pub(crate) fn grid_for(&self, region: Rect) -> Option<BodyGrid> {
        if !region.is_finite() || !region.is_positive() || self.key.is_none() {
            return None;
        }
        BodyGrid::ALL
            .into_iter()
            .zip(self.sizes)
            .find(|(_, size)| region.width() >= size.x && region.height() >= size.y)
            .map(|(grid, _)| grid)
    }
}

pub(crate) fn label_fits(region: Rect) -> bool {
    region.is_finite() && region.width() >= 100. && region.height() >= 18.
}

pub(crate) fn shape(
    ui: &mut Ui,
    frame: &atlas::Frame,
    skin: atlas::Skin,
    high_contrast: bool,
) -> Arc<Galley> {
    let palette = skin.palette(false);
    let mut job = egui::text::LayoutJob::default();
    let mut text = String::with_capacity(frame.width);
    for (y, row) in frame.cells.chunks(frame.width).enumerate() {
        for run in row.chunk_by(|a, b| high_contrast || a.ink == b.ink) {
            text.clear();
            text.extend(run.iter().map(|cell| cell.glyph));
            let c = palette.color(run[0].ink);
            let color = if high_contrast {
                ui.visuals().text_color()
            } else if ui.visuals().dark_mode {
                Color32::from_rgb(c[0], c[1], c[2])
            } else {
                Color32::from_rgb(c[0] / 2, c[1] / 2, c[2] / 2)
            };
            job.append(&text, 0., glyph_style(color));
        }
        if y + 1 < frame.height {
            job.append("\n", 0., glyph_style(Color32::WHITE));
        }
    }
    ui.fonts_mut(|f| f.layout_job(job))
}
/// Paint-only: does not allocate document space or request animation frames.
pub(crate) fn paint(ui: &Ui, safe: Rect, galley: Arc<Galley>) -> Option<Rect> {
    let rect = Rect::from_min_size(safe.right_bottom() - galley.size(), galley.size());
    if !safe.is_finite() || !safe.contains_rect(rect) {
        return None;
    }
    ui.ctx()
        .layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            "eva-companion-overlay".into(),
        ))
        .with_clip_rect(safe)
        .galley(rect.min, galley, Color32::WHITE);
    Some(rect)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn actual_egui_glyphs_all_skins_and_poses_keep_bounds_colors_and_document_height() {
        for skin in atlas::Skin::ALL {
            let samples = atlas::Pose::ALL
                .into_iter()
                .map(|pose| (pose, None))
                .chain([
                    (
                        atlas::Pose::LookAt,
                        Some(companion_host::TaskStatus::Running),
                    ),
                    (
                        atlas::Pose::LookAt,
                        Some(companion_host::TaskStatus::NeedsReview),
                    ),
                    (
                        atlas::Pose::CelebrateBriefly,
                        Some(companion_host::TaskStatus::Succeeded),
                    ),
                    (
                        atlas::Pose::GuardFailure,
                        Some(companion_host::TaskStatus::Failed),
                    ),
                ]);
            let samples = samples.collect::<Vec<_>>();
            for (pose, work_pose, grid) in samples.iter().flat_map(|&(pose, status)| {
                BodyGrid::ALL
                    .into_iter()
                    .map(move |grid| (pose, status, grid))
            }) {
                let ctx = egui::Context::default();
                ctx.set_visuals(egui::Visuals::dark());
                let mut request = atlas::Request::new(skin, pose);
                request.motion = atlas::Motion::Static;
                let mut body = companion_host::expressions::LiveBody::default();
                body.update_grid(request, work_pose, grid, true);
                let frame = body.frame().unwrap();
                if let Some(status) = work_pose {
                    assert!(frame
                        .accessible_label
                        .contains(companion_host::expressions::work_label(status)));
                }
                assert!(frame.next_frame_in_ms.is_none());
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(600.0, 500.0),
                        )),
                        ..Default::default()
                    },
                    |ui| {
                        let before = ui.available_rect_before_wrap();
                        let galley = shape(ui, frame, skin, false);
                        assert_eq!(galley.text(), frame.lines().join("\n"));
                        assert!(galley.job.sections.len() < frame.cells.len() / 2);
                        let safe = Rect::from_min_size(
                            egui::pos2(10.0, 10.0),
                            match grid {
                                BodyGrid::Mini => egui::vec2(68., 50.),
                                BodyGrid::Compact => egui::vec2(110., 70.),
                                BodyGrid::Full => egui::vec2(400., 350.),
                            },
                        );
                        let composer =
                            Rect::from_min_size(egui::pos2(0.0, 400.0), egui::vec2(600.0, 100.0));
                        let mut metrics = GridMetrics::default();
                        assert!(metrics.refresh(ui));
                        assert_eq!(metrics.grid_for(safe), Some(grid));
                        assert!(!metrics.refresh(ui));
                        let painted = paint(ui, safe, galley).expect("native monospace frame fits");
                        assert!(!painted.intersects(composer));
                        assert_eq!(before, ui.available_rect_before_wrap());
                    },
                );
                // CPU shaping test deliberately does not upload textures to a GPU.
                output.textures_delta.clear();
                let primitives = ctx.tessellate(output.shapes, output.pixels_per_point);
                let mut colors = std::collections::HashSet::new();
                let mut vertices = 0;
                for primitive in primitives {
                    if let egui::epaint::Primitive::Mesh(mesh) = primitive.primitive {
                        vertices += mesh.vertices.len();
                        for v in mesh.vertices {
                            colors.insert(v.color.to_array());
                        }
                    }
                }
                assert!(vertices > 20, "{skin:?}/{pose:?}");
                assert!(colors.len() > 2, "native atlas colors retained");
            }
        }
    }
    #[test]
    fn resident_size_transitions_invalidate_native_glyph_cache_without_replaying_time() {
        let ctx = egui::Context::default();
        let mut body = companion_host::expressions::LiveBody::default();
        let mut request = atlas::Request::new(atlas::Skin::Cat, atlas::Pose::LookAt);
        request.motion = atlas::Motion::Full;
        request.elapsed_ms = 1_700;
        let status = Some(companion_host::TaskStatus::Running);
        let mut output = ctx.run_ui(Default::default(), |ui| {
            assert!(body.update_resident(request, status));
            let full = shape(ui, body.frame().unwrap(), atlas::Skin::Cat, false);
            assert!(body.update_compact(request, status));
            let compact = shape(ui, body.frame().unwrap(), atlas::Skin::Cat, false);
            assert!(compact.size().x < full.size().x);
            assert!(compact.size().y < full.size().y);
            assert!(body.update_resident(request, status));
            let restored = shape(ui, body.frame().unwrap(), atlas::Skin::Cat, false);
            assert_eq!(restored.text(), full.text());
            assert_eq!(restored.size(), full.size());
            request.visible = false;
            body.update_compact(request, status);
            assert!(body.frame().is_none());
        });
        output.textures_delta.clear();
    }

    #[test]
    fn miniature_needs_safe_bounds_and_a_readable_label_needs_its_own_room() {
        let metrics = GridMetrics {
            key: Some((1, 1)),
            sizes: [
                egui::vec2(265., 242.),
                egui::vec2(106., 66.),
                egui::vec2(60., 44.),
            ],
        };
        let area = |w, h| Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h));
        for (w, h, grid) in [
            (60., 44., Some(BodyGrid::Mini)),
            (100., 64., Some(BodyGrid::Mini)),
            (106., 66., Some(BodyGrid::Compact)),
            (264., 242., Some(BodyGrid::Compact)),
            (265., 242., Some(BodyGrid::Full)),
            (300., 43., None),
            (59., 90., None),
            (f32::NAN, 88., None),
            (110., f32::INFINITY, None),
        ] {
            assert_eq!(metrics.grid_for(area(w, h)), grid);
        }
        assert!(label_fits(area(100., 18.)));
        assert!(!label_fits(area(85., 20.)));
        assert!(!label_fits(area(110., 17.)));
    }
    #[test]
    fn input_ime_approval_and_selection_remove_region() {
        let r = Some(Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(300.0, 300.0),
        ));
        assert!(protected_region(r, true, false).is_none());
        assert!(protected_region(r, false, true).is_none());
        assert_eq!(protected_region(r, false, false), r);
    }
    #[test]
    fn hidden_static_and_reduced_motion_have_no_animation_wake() {
        for skin in atlas::Skin::ALL {
            let mut request = atlas::Request::new(skin, atlas::Pose::Idle);
            request.visible = false;
            assert!(atlas::sample(request).is_none());
            request.visible = true;
            request.motion = atlas::Motion::Static;
            assert!(atlas::sample(request).unwrap().next_frame_in_ms.is_none());
            request.motion = atlas::Motion::Full;
            request.reduced_motion = true;
            assert!(atlas::sample(request).unwrap().next_frame_in_ms.is_none());
        }
    }
    #[test]
    fn too_small_native_surface_does_not_paint() {
        let ctx = egui::Context::default();
        let frame =
            atlas::sample(atlas::Request::new(atlas::Skin::Cat, atlas::Pose::Idle)).unwrap();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            let galley = shape(ui, &frame, atlas::Skin::Cat, false);
            assert!(paint(
                ui,
                Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1.0, 1.0)),
                galley
            )
            .is_none());
        });
        output.textures_delta.clear();
    }
}

#[cfg(test)]
mod fitting_tests {
    use super::*;

    #[test]
    fn native_metrics_fit_all_owner_markers_at_fractional_scales() {
        use companion_host::TaskStatus::{Failed, NeedsReview, Running, Succeeded};
        let mut metrics = GridMetrics::default();
        for ppp in [1., 1.25, 1.5, 2.] {
            let ctx = egui::Context::default();
            let mut raw = egui::RawInput::default();
            raw.viewports
                .get_mut(&egui::ViewportId::ROOT)
                .unwrap()
                .native_pixels_per_point = Some(ppp);
            let mut output = ctx.run_ui(raw, |ui| {
                assert_eq!(ui.ctx().pixels_per_point(), ppp);
                metrics.refresh(ui);
                assert!(!metrics.refresh(ui));
                for (grid, extent) in BodyGrid::ALL.into_iter().zip(metrics.sizes) {
                    let region = Rect::from_min_size(egui::pos2(30., 30.), extent);
                    assert_eq!(metrics.grid_for(region), Some(grid));
                    let narrower = Rect::from_min_size(region.min, extent - egui::vec2(1., 0.));
                    assert_ne!(metrics.grid_for(narrower), Some(grid));
                    for skin in atlas::Skin::ALL {
                        for (pose, status) in [
                            (atlas::Pose::LookAt, NeedsReview),
                            (atlas::Pose::LookAt, Running),
                            (atlas::Pose::CelebrateBriefly, Succeeded),
                            (atlas::Pose::GuardFailure, Failed),
                        ] {
                            let request = atlas::Request::new(skin, pose);
                            let frame = companion_host::expressions::sample_grid(
                                request,
                                Some(status),
                                grid,
                                true,
                            )
                            .unwrap();
                            for contrast in [false, true] {
                                let galley = shape(ui, &frame, skin, contrast);
                                let size = galley.size();
                                let rect = paint(ui, region, galley).unwrap_or_else(|| {
                                    panic!(
                                        "host={ppp} grid={grid:?} need={size:?} region={region:?}"
                                    )
                                });
                                assert!(region.contains_rect(rect));
                            }
                        }
                    }
                }
            });
            // The CPU test checks glyph bounds without submitting a texture.
            output.textures_delta.clear();
        }
    }
}
