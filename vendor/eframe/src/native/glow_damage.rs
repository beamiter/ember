//! Retain one bounded egui frame for software GL. Always present a complete
//! back buffer, including on expose and on identical follow-up passes.
use egui::{ClippedPrimitive, Rect, TexturesDelta, epaint::Primitive};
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
            if !a.indices.len().is_multiple_of(3)
                || !b.indices.len().is_multiple_of(3)
                || !a.is_valid()
                || !b.is_valid()
            {
                return Rect::EVERYTHING;
            }
            // Appending a glyph changes the index count but the earlier
            // text can stay intact. Compare actual triangles in draw order.
            let mut bounds = Rect::NOTHING;
            for (left, right) in a.triangles().zip(b.triangles()) {
                let old = left.map(|i| a.vertices[i as usize]);
                let new = right.map(|i| b.vertices[i as usize]);
                if old != new {
                    for vertex in old.into_iter().chain(new) {
                        bounds.extend_with(vertex.pos);
                    }
                }
            }
            let common = a.indices.len().min(b.indices.len());
            let longer = if a.indices.len() > b.indices.len() {
                a
            } else {
                b
            };
            for &index in &longer.indices[common..] {
                bounds.extend_with(longer.vertices[index as usize].pos);
            }
            // Intersect only when applying the expanded scissor. A rounded
            // clip can admit a pixel right on the shape's floating edge.
            dirty = dirty.union(bounds);
        }
    }
    dirty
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
    use egui::{Color32, TextureId, epaint::Mesh, pos2};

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
