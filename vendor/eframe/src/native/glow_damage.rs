//! Retain one bounded egui frame for software GL. Always present a complete
//! back buffer, including on expose and on identical follow-up passes.
use egui::{
    ClippedPrimitive, Rect, TexturesDelta,
    epaint::{Mesh, Primitive},
};
use egui_glow::{
    Painter,
    glow::{self, HasContext as _},
};

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Frame {
    pub size: [u32; 2],
    pub pixels_per_point: f32,
    pub clear_color: [f32; 4],
}

fn eligible(size: [u32; 2], jobs: &[ClippedPrimitive]) -> bool {
    let [w, h] = size;
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > 4096 * 2160 || jobs.len() > 8192 {
        return false;
    }
    let mut budget = 16 * 1024 * 1024_usize;
    for job in jobs {
        let Primitive::Mesh(mesh) = &job.primitive else {
            return false;
        };
        if !matches!(mesh.texture_id, egui::TextureId::Managed(_)) {
            return false;
        }
        let bytes = mesh.vertices.capacity() * size_of::<egui::epaint::Vertex>()
            + mesh.indices.capacity() * size_of::<u32>();
        let Some(left) = budget.checked_sub(bytes) else {
            return false;
        };
        budget = left;
    }
    true
}

// Triangle order matters for blending. A change in only one vertex or its UV
// affects the whole triangle. Include both its previous and current extent.
fn changes(old: &[ClippedPrimitive], new: &[ClippedPrimitive]) -> Rect {
    if old.len() != new.len() {
        return Rect::EVERYTHING;
    }
    let mut dirty = Rect::NOTHING;
    for (before, after) in old.iter().zip(new) {
        let (Primitive::Mesh(a), Primitive::Mesh(b)) = (&before.primitive, &after.primitive) else {
            return Rect::EVERYTHING;
        };
        if before.clip_rect != after.clip_rect || a.texture_id != b.texture_id {
            dirty = dirty.union(before.clip_rect).union(after.clip_rect);
        } else if a != b {
            // Don't spend a frame scanning every triangle of a changing
            // landscape. Its clip already covers most of the pane.
            if a.indices.len().max(b.indices.len()) > 48 * 1024 {
                dirty = dirty.union(after.clip_rect);
                continue;
            }
            let Some(bounds) = changed_triangles(a, b) else {
                return Rect::EVERYTHING;
            };
            // Intersect only when applying the expanded scissor. A rounded
            // clip can admit a pixel right on the shape's floating edge.
            dirty = dirty.union(bounds);
        }
    }
    dirty
}

// Check indices as we use them instead of scanning both meshes up front.
// A dense text mesh has two triangles per glyph. Borrow the vertices so
// comparison can stop at the first difference without copying either triangle.
fn changed_triangles(old: &Mesh, new: &Mesh) -> Option<Rect> {
    // Keep Mesh::is_valid's vertex count bound even for unreferenced vertices.
    u32::try_from(old.vertices.len()).ok()?;
    u32::try_from(new.vertices.len()).ok()?;
    let (left, left_tail) = old.indices.as_chunks::<3>();
    let (right, right_tail) = new.indices.as_chunks::<3>();
    if !left_tail.is_empty() || !right_tail.is_empty() {
        return None;
    }
    let mut bounds = Rect::NOTHING;
    for (&[i, j, k], &[x, y, z]) in left.iter().zip(right) {
        let old_a = old.vertices.get(i as usize)?;
        let old_b = old.vertices.get(j as usize)?;
        let old_c = old.vertices.get(k as usize)?;
        let new_a = new.vertices.get(x as usize)?;
        let new_b = new.vertices.get(y as usize)?;
        let new_c = new.vertices.get(z as usize)?;
        if old_a != new_a || old_b != new_b || old_c != new_c {
            bounds.extend_with(old_a.pos);
            bounds.extend_with(old_b.pos);
            bounds.extend_with(old_c.pos);
            bounds.extend_with(new_a.pos);
            bounds.extend_with(new_b.pos);
            bounds.extend_with(new_c.pos);
        }
    }
    // An appended or removed glyph does not invalidate the preceding text.
    let common = old.indices.len().min(new.indices.len());
    let longer = if old.indices.len() > common { old } else { new };
    for &index in &longer.indices[common..] {
        bounds.extend_with(longer.vertices.get(index as usize)?.pos);
    }
    Some(bounds)
}

// Use egui_glow's round-to-nearest scissor convention. The extra pixel covers
// fractional clip boundaries and subpixel rasterizer rounding.
fn scissor(frame: Frame, dirty: Rect) -> [i32; 4] {
    let scale = frame.pixels_per_point;
    let [w, h] = frame.size.map(|n| n as i32);
    let clip = dirty.expand(1.0 / scale);
    let x = ((clip.min.x * scale).round() as i32).clamp(0, w);
    let y = ((clip.min.y * scale).round() as i32).clamp(0, h);
    let right = ((clip.max.x * scale).round() as i32).clamp(x, w);
    let bottom = ((clip.max.y * scale).round() as i32).clamp(y, h);
    [x, h - bottom, right - x, bottom - y]
}

struct Surface {
    size: [u32; 2],
    fbo: glow::Framebuffer,
    color: glow::Renderbuffer,
}

impl Surface {
    fn create(gl: &glow::Context, size: [u32; 2]) -> Option<Self> {
        if gl.version().is_embedded || gl.version().major < 3 {
            return None;
        }
        // SAFETY: called on the current window's GL thread. Only operate on
        // our own names and restore both bindings on all allocation paths.
        #[expect(unsafe_code)]
        unsafe {
            let [w, h] = size.map(|n| n as i32);
            if gl.get_parameter_i32(glow::SAMPLES) != 0
                || w.max(h) > gl.get_parameter_i32(glow::MAX_RENDERBUFFER_SIZE)
                || gl
                    .get_parameter_framebuffer(glow::DRAW_FRAMEBUFFER_BINDING)
                    .is_some()
                || gl
                    .get_parameter_framebuffer(glow::READ_FRAMEBUFFER_BINDING)
                    .is_some()
            {
                return None;
            }
            let bits = |channel| {
                gl.get_framebuffer_attachment_parameter_i32(
                    glow::FRAMEBUFFER,
                    glow::BACK_LEFT,
                    channel,
                )
            };
            if gl.get_parameter_i32(glow::DOUBLEBUFFER) == 0
                || !matches!(
                    gl.get_parameter_i32(glow::READ_BUFFER) as u32,
                    glow::BACK | glow::BACK_LEFT
                )
                || !matches!(
                    gl.get_parameter_i32(glow::DRAW_BUFFER) as u32,
                    glow::BACK | glow::BACK_LEFT
                )
                || bits(glow::FRAMEBUFFER_ATTACHMENT_RED_SIZE) != 8
                || bits(glow::FRAMEBUFFER_ATTACHMENT_GREEN_SIZE) != 8
                || bits(glow::FRAMEBUFFER_ATTACHMENT_BLUE_SIZE) != 8
                || !matches!(bits(glow::FRAMEBUFFER_ATTACHMENT_ALPHA_SIZE), 0 | 8)
            {
                return None;
            }
            let prior = gl.get_parameter_renderbuffer(glow::RENDERBUFFER_BINDING);
            let fbo = gl.create_framebuffer().ok()?;
            let Ok(color) = gl.create_renderbuffer() else {
                gl.delete_framebuffer(fbo);
                return None;
            };
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            gl.bind_renderbuffer(glow::RENDERBUFFER, Some(color));
            gl.renderbuffer_storage(glow::RENDERBUFFER, glow::RGBA8, w, h);
            gl.framebuffer_renderbuffer(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::RENDERBUFFER,
                Some(color),
            );
            let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
            gl.bind_renderbuffer(glow::RENDERBUFFER, prior);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            if gl.get_error() != glow::NO_ERROR || status != glow::FRAMEBUFFER_COMPLETE {
                gl.delete_renderbuffer(color);
                gl.delete_framebuffer(fbo);
                return None;
            }
            Some(Self { size, fbo, color })
        }
    }
}

#[derive(Default)]
pub(super) struct Cache {
    surface: Option<Surface>,
    last: Option<(Frame, Vec<ClippedPrimitive>)>,
    failed: bool,
}

impl Cache {
    pub fn invalidate(&mut self) {
        self.last = None;
    }

    pub fn destroy(&mut self, gl: &glow::Context) {
        self.invalidate();
        if let Some(surface) = self.surface.take() {
            // SAFETY: same current context as create, and the names are owned once.
            #[expect(unsafe_code)]
            unsafe {
                gl.delete_renderbuffer(surface.color);
                gl.delete_framebuffer(surface.fbo);
            }
        }
    }

    pub fn paint(
        &mut self,
        painter: &mut Painter,
        enabled: bool,
        frame: Frame,
        mut jobs: Vec<ClippedPrimitive>,
        delta: &mut TexturesDelta,
    ) {
        let gl = painter.gl().clone();
        if !enabled || self.surface.as_ref().is_some_and(|s| s.size != frame.size) {
            self.destroy(&gl);
        }
        if enabled && !self.failed && delta.is_empty() && eligible(frame.size, &jobs) {
            if self.surface.is_none() {
                self.surface = Surface::create(&gl, frame.size);
            }
            if let Some(surface) = &self.surface {
                let dirty = match &self.last {
                    Some((last, prior)) if *last == frame => changes(prior, &jobs),
                    _ => Rect::EVERYTHING,
                };
                if paint_cached(painter, surface, frame, dirty, &mut jobs) {
                    self.last = Some((frame, jobs));
                    return;
                }
                painter.clear(frame.size, frame.clear_color);
            }
            self.destroy(&gl);
            self.failed = true;
            log::debug!("Using full Glow redraws after framebuffer fallback");
        }
        self.invalidate();
        painter.paint_and_update_textures(frame.size, frame.pixels_per_point, &jobs, delta);
    }
}

fn paint_cached(
    painter: &mut Painter,
    surface: &Surface,
    frame: Frame,
    dirty: Rect,
    jobs: &mut [ClippedPrimitive],
) -> bool {
    let gl = painter.gl().clone();
    let [w, h] = frame.size.map(|n| n as i32);
    let [x, y, width, height] = scissor(frame, dirty);
    log::trace!(target: "ember_glow_damage", "update {width}x{height} of {w}x{h}");
    // SAFETY: the current desktop context owns this complete, single-sample
    // framebuffer. Managed meshes only, so no callbacks can change the target.
    #[expect(unsafe_code)]
    unsafe {
        // Always rasterize on the original back buffer. On llvmpipe an
        // RGBA8 renderbuffer can round interpolated colors differently.
        // Restore our private copy only when preserving unchanged pixels.
        if width != w || height != h {
            gl.disable(glow::SCISSOR_TEST);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(surface.fbo));
            gl.blit_framebuffer(
                0,
                0,
                w,
                h,
                0,
                0,
                w,
                h,
                glow::COLOR_BUFFER_BIT,
                glow::NEAREST,
            );
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
            if gl.get_error() != glow::NO_ERROR {
                return false;
            }
        }
        if width > 0 && height > 0 {
            gl.enable(glow::SCISSOR_TEST);
            gl.scissor(x, y, width, height);
            let [r, g, b, a] = frame.clear_color;
            gl.clear_color(r, g, b, a);
            gl.clear(glow::COLOR_BUFFER_BIT);
            let clip = dirty.expand(1.0 / frame.pixels_per_point);
            let original: Vec<_> = jobs
                .iter_mut()
                .map(|job| {
                    let old = job.clip_rect;
                    job.clip_rect = old.intersect(clip);
                    old
                })
                .collect();
            painter.paint_primitives(frame.size, frame.pixels_per_point, jobs);
            for (job, old) in jobs.iter_mut().zip(original) {
                job.clip_rect = old;
            }
            // Copy only pixels just drawn by egui, before swap. No front
            // buffer or desktop capture, and no round trip to the CPU.
            gl.disable(glow::SCISSOR_TEST);
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(surface.fbo));
            gl.blit_framebuffer(
                x,
                y,
                x + width,
                y + height,
                x,
                y,
                x + width,
                y + height,
                glow::COLOR_BUFFER_BIT,
                glow::NEAREST,
            );
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, None);
        }
        gl.get_error() == glow::NO_ERROR
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Color32, TextureId, pos2};

    fn frame(density: f32) -> Frame {
        Frame {
            size: [100, 80],
            pixels_per_point: density,
            clear_color: [0.0; 4],
        }
    }
    fn quad(x: f32) -> ClippedPrimitive {
        let mut mesh = Mesh::default();
        mesh.add_colored_rect(
            Rect::from_min_max(pos2(x, 6.), pos2(x + 8., 14.)),
            Color32::WHITE,
        );
        ClippedPrimitive {
            clip_rect: Rect::from_min_max(pos2(0., 0.), pos2(50., 40.)),
            primitive: Primitive::Mesh(mesh),
        }
    }

    #[test]
    fn identical_draws_need_only_a_blit() {
        assert_eq!(changes(&[quad(2.)], &[quad(2.)]), Rect::NOTHING);
        let [_, _, w, h] = scissor(frame(1.25), Rect::NOTHING);
        assert_eq!((w, h), (0, 0));
    }

    #[test]
    fn movement_includes_old_and_new_pixels_at_fractional_scale() {
        let dirty = changes(&[quad(2.)], &[quad(12.)]);
        assert_eq!(dirty, Rect::from_min_max(pos2(2., 6.), pos2(20., 14.)));
        assert_eq!(scissor(frame(1.5), dirty), [2, 58, 29, 14]);
    }

    #[test]
    fn changed_uv_repaints_the_triangle_even_at_a_rounded_clip_edge() {
        for scale in [1., 1.25, 1.5] {
            let start = 10.5 / scale;
            let mut old = quad(start);
            old.clip_rect.max.x = start;
            let mut new = old.clone();
            let Primitive::Mesh(ref mut mesh) = new.primitive else {
                unreachable!()
            };
            mesh.vertices[0].uv.x = 0.5;
            let dirty = changes(&[old], &[new]);
            let [x, _, width, _] = scissor(frame(scale), dirty);
            assert!(x <= 10 && x + width > 10);
        }
    }

    #[test]
    fn changes_to_order_clip_texture_and_count_are_conservative() {
        let original = quad(3.);
        let mut moved = original.clone();
        moved.clip_rect.min.x = 5.;
        assert_eq!(changes(&[original.clone()], &[moved]), original.clip_rect);
        for mesh_change in [true, false] {
            let mut new = original.clone();
            let Primitive::Mesh(ref mut mesh) = new.primitive else {
                unreachable!()
            };
            if mesh_change {
                mesh.indices.swap(0, 3);
            } else {
                mesh.texture_id = TextureId::Managed(77);
            }
            let dirty = changes(std::slice::from_ref(&original), &[new]);
            assert!(dirty.contains_rect(Rect::from_min_max(pos2(3., 6.), pos2(11., 14.))));
        }
        assert_eq!(changes(&[original], &[]), Rect::EVERYTHING);
        assert_eq!(scissor(frame(1.5), Rect::EVERYTHING), [0, 0, 100, 80]);
    }

    #[test]
    fn adding_and_removing_a_suffix_preserves_the_text_prefix() {
        let original = quad(4.);
        let mut longer = original.clone();
        let Primitive::Mesh(ref mut mesh) = longer.primitive else {
            unreachable!()
        };
        let extra = Rect::from_min_max(pos2(15., 8.), pos2(22., 17.));
        mesh.add_colored_rect(extra, Color32::BLACK);
        let short = std::slice::from_ref(&original);
        let long = std::slice::from_ref(&longer);
        assert_eq!(changes(short, long), extra);
        assert_eq!(changes(long, short), extra);
    }

    #[test]
    fn dense_text_and_cursor_edits_keep_exact_triangle_bounds() {
        let glyph = |i: usize| {
            Rect::from_min_size(
                pos2((i % 100) as f32 * 8., (i / 100) as f32 * 16.),
                egui::vec2(8., 16.),
            )
        };
        let mut text = Mesh::default();
        for i in 0..3200 {
            text.add_colored_rect(glyph(i), Color32::WHITE);
        }
        let mut edited = text.clone();
        // Only the last vertex of the second triangle in this glyph changes.
        edited.vertices[4 * 1742 + 3].color = Color32::BLACK;
        assert_eq!(changed_triangles(&text, &edited), Some(glyph(1742)));
        for vertex in &mut edited.vertices {
            vertex.uv.y = 0.75;
        }
        let all = glyph(0).union(glyph(3199));
        assert_eq!(changed_triangles(&text, &edited), Some(all));
        assert_eq!(changed_triangles(&edited, &text), Some(all));
    }

    #[test]
    fn invalid_triangles_in_the_common_part_or_suffix_force_a_full_redraw() {
        let valid = quad(1.);
        for suffix in [None, Some(&[0][..]), Some(&[0, 1, u32::MAX][..])] {
            let mut invalid = valid.clone();
            let Primitive::Mesh(ref mut mesh) = invalid.primitive else {
                unreachable!()
            };
            if let Some(indices) = suffix {
                mesh.indices.extend_from_slice(indices);
            } else {
                mesh.indices[5] = u32::MAX;
            }
            let a = std::slice::from_ref(&valid);
            let b = std::slice::from_ref(&invalid);
            assert_eq!(changes(a, b), Rect::EVERYTHING);
            assert_eq!(changes(b, a), Rect::EVERYTHING);
        }
    }

    #[test]
    fn mismatched_vertex_storage_cannot_index_the_retained_frame() {
        let mut image = quad(4.);
        let Primitive::Mesh(ref mut mesh) = image.primitive else {
            unreachable!()
        };
        mesh.vertices.clear();
        assert_eq!(changes(&[quad(4.)], &[image]), Rect::EVERYTHING);
    }

    #[test]
    fn unmanaged_or_unbounded_surfaces_use_the_original_paint_path() {
        let mut image = quad(4.);
        assert!(eligible([1024, 768], &[image.clone()]));
        assert!(!eligible([0, 30], &[]));
        assert!(!eligible([u32::MAX, u32::MAX], &[]));
        let Primitive::Mesh(ref mut mesh) = image.primitive else {
            unreachable!()
        };
        mesh.texture_id = TextureId::User(1);
        assert!(!eligible([100, 80], &[image]));
        let callback = egui::PaintCallback {
            rect: Rect::EVERYTHING,
            callback: std::sync::Arc::new(()),
        };
        assert!(!eligible(
            [100, 80],
            &[ClippedPrimitive {
                clip_rect: Rect::EVERYTHING,
                primitive: Primitive::Callback(callback)
            }]
        ));
    }
}
