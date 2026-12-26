//! On software GL, rasterizing stationary UI can cost more than the video.
//! Keep one offscreen image of the leading managed meshes. Never depend on
//! the previous contents of a swapchain image, or cache a callback or video.
use super::CaptureState;
use crate::{RenderState, Renderer, ScreenDescriptor};
use epaint::{ClippedPrimitive, Primitive, TextureId};
use wgpu::TextureFormat;

// Bound the per-painter CPU snapshot, exact comparison work and GPU storage
// (one single-sample, four-byte texture with no mip chain).
const MAX_JOBS: usize = 2048;
const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_PIXELS: u32 = 2 * 1024 * 1024;

#[derive(PartialEq)]
struct Key {
    viewport: egui::ViewportId,
    size: [u32; 2],
    density: f32,
    clear: [f32; 4],
    format: TextureFormat,
    revision: u64,
}

#[derive(Default)]
pub(super) struct Cache {
    adapter: Option<(wgpu::Device, bool)>,
    previous: Option<Key>,
    prefix: Vec<ClippedPrimitive>,
    texture: Option<CaptureState>,
    ready: bool,
    stable: usize,
}

fn supported(screen: &ScreenDescriptor, extent: wgpu::Extent3d, format: TextureFormat) -> bool {
    let [width, height] = screen.size_in_pixels;
    width > 0
        && height > 0
        && width.saturating_mul(height) <= MAX_PIXELS
        && width == extent.width
        && height == extent.height
        && extent.depth_or_array_layers == 1
        && matches!(
            format,
            TextureFormat::Rgba8Unorm | TextureFormat::Bgra8Unorm
        )
}

fn background(jobs: &[ClippedPrimitive], video: TextureId) -> Option<&[ClippedPrimitive]> {
    if jobs.len() > MAX_JOBS || !matches!(video, TextureId::User(_)) {
        return None;
    }
    let mut count = 0;
    let mut bytes = 0;
    for job in jobs {
        let Primitive::Mesh(mesh) = &job.primitive else {
            break;
        };
        if !matches!(mesh.texture_id, TextureId::Managed(_)) {
            break;
        }
        bytes += size_of::<ClippedPrimitive>()
            + size_of_val(mesh.vertices.as_slice())
            + size_of_val(mesh.indices.as_slice());
        if bytes > MAX_BYTES {
            return None;
        }
        count += 1;
    }
    let present = jobs[count..]
        .iter()
        .any(|job| matches!(&job.primitive, Primitive::Mesh(m) if m.texture_id == video));
    (count > 0 && present).then_some(&jobs[..count])
}

fn identical(a: &ClippedPrimitive, b: &ClippedPrimitive) -> bool {
    let (Primitive::Mesh(left), Primitive::Mesh(right)) = (&a.primitive, &b.primitive) else {
        return false;
    };
    a.clip_rect == b.clip_rect
        && left.texture_id == right.texture_id
        && left.indices == right.indices
        && bytemuck::cast_slice::<_, u8>(&left.vertices)
            == bytemuck::cast_slice::<_, u8>(&right.vertices)
}

impl Cache {
    fn clear(&mut self) {
        self.texture = None;
        self.previous = None;
        self.prefix = Vec::new();
        self.ready = false;
        self.stable = 0;
    }

    // A cursor or a status overlay can animate after a large static
    // background. Cache only the leading meshes that still compare equal.
    // Whenever the boundary changes, repaint the layer before sampling it.
    fn repeated(&mut self, key: Key, prefix: &[ClippedPrimitive]) -> bool {
        let common = if self.previous.as_ref() == Some(&key)
            && (self.ready || self.prefix.len() == prefix.len())
        {
            self.prefix
                .iter()
                .zip(prefix)
                .take_while(|(a, b)| identical(a, b))
                .count()
        } else {
            0
        };
        if self
            .previous
            .as_ref()
            .is_some_and(|old| old.size != key.size || old.format != key.format)
        {
            self.texture = None;
        }
        self.previous = Some(key);
        self.prefix.truncate(common);
        self.prefix.extend_from_slice(&prefix[common..]);
        self.ready &= common > 0 && common == self.stable;
        self.stable = common;
        common > 0
    }

    // A hit skips both the draw and the buffer upload for the managed prefix.
    // A changed prefix still needs all its vertices for the offscreen pass.
    pub(super) fn cached_meshes(&self) -> usize {
        if self.ready { self.stable } else { 0 }
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) fn plan(
        &mut self,
        state: &RenderState,
        renderer: &Renderer,
        target: &wgpu::Texture,
        screen: &ScreenDescriptor,
        jobs: &[ClippedPrimitive],
        clear: [f32; 4],
        viewport: egui::ViewportId,
        video: Option<TextureId>,
    ) -> Option<usize> {
        let device = &state.device;
        if video.is_some() && self.adapter.as_ref().is_none_or(|(old, _)| old != device) {
            self.clear();
            let info = state.adapter.get_info();
            let cpu_gl =
                info.backend == wgpu::Backend::Gl && info.device_type == wgpu::DeviceType::Cpu;
            self.adapter = Some((device.clone(), cpu_gl));
        }

        let prefix = video
            .filter(|_| {
                matches!(self.adapter, Some((_, true)))
                    && target.sample_count() == 1
                    && target.mip_level_count() == 1
                    && target.dimension() == wgpu::TextureDimension::D2
                    && supported(screen, target.size(), target.format())
            })
            .and_then(|id| background(jobs, id));
        let (Some(prefix), Some(revision)) = (prefix, renderer.managed_revision) else {
            if self.previous.is_some() {
                self.clear();
            }
            return None;
        };
        let key = Key {
            viewport,
            size: screen.size_in_pixels,
            density: screen.pixels_per_point,
            clear,
            format: target.format(),
            revision,
        };
        let repeated = self.repeated(key, prefix);
        log::trace!(
            target: "stream_layer",
            "{:?} {} meshes={} jobs={}",
            viewport,
            if !repeated { "miss" } else if self.ready { "hit" } else { "populate" },
            self.stable,
            jobs.len(),
        );
        if !repeated {
            return None;
        }
        self.texture
            .get_or_insert_with(|| CaptureState::new(device, target));
        Some(self.stable)
    }

    pub(super) fn paint(
        &mut self,
        renderer: &Renderer,
        encoder: &mut wgpu::CommandEncoder,
        screen: &ScreenDescriptor,
        prefix: &[ClippedPrimitive],
        clear: [f32; 4],
    ) -> &CaptureState {
        let layer = self.texture.as_ref().expect("a planned stream layer");
        if !self.ready {
            let view = layer.texture.create_view(&Default::default());
            let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("egui_stream_background"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: f64::from(clear[0]),
                            g: f64::from(clear[1]),
                            b: f64::from(clear[2]),
                            a: f64::from(clear[3]),
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            // Populate and sample in the same encoder, in order.
            renderer.render(&mut pass.forget_lifetime(), prefix, screen);
            self.ready = true;
        }
        layer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Color32, Rect, pos2};

    const VIDEO: TextureId = TextureId::User(42);

    fn mesh(texture_id: TextureId) -> ClippedPrimitive {
        let rect = Rect::from_min_max(pos2(10.0, 20.0), pos2(40.0, 50.0));
        let mut mesh = epaint::Mesh::default();
        mesh.add_colored_rect(rect, Color32::WHITE);
        mesh.texture_id = texture_id;
        ClippedPrimitive {
            clip_rect: rect,
            primitive: Primitive::Mesh(mesh),
        }
    }

    fn key() -> Key {
        Key {
            viewport: egui::ViewportId::ROOT,
            size: [1280, 720],
            density: 1.0,
            clear: [0.0; 4],
            format: TextureFormat::Rgba8Unorm,
            revision: 3,
        }
    }

    #[test]
    fn user_textures_and_callbacks_end_the_prefix() {
        let a = mesh(TextureId::Managed(0));
        let b = mesh(VIDEO);
        let callback = ClippedPrimitive {
            clip_rect: a.clip_rect,
            primitive: Primitive::Callback(egui::PaintCallback {
                rect: a.clip_rect,
                callback: std::sync::Arc::new(()),
            }),
        };
        for boundary in [mesh(TextureId::User(1)), callback] {
            let jobs = [a.clone(), boundary, a.clone(), b.clone()];
            assert_eq!(background(&jobs, VIDEO).map(<[_]>::len), Some(1));
            assert!(background(&jobs[1..], VIDEO).is_none(), "empty prefix");
            assert!(background(&jobs[..3], VIDEO).is_none(), "no current video");
        }
    }

    #[test]
    fn a_single_pixel_or_geometry_change_invalidates_the_background() {
        let original = mesh(TextureId::Managed(0));
        let mut cache = Cache::default();
        for test in 0..5 {
            let mut other = original.clone();
            let Primitive::Mesh(m) = &mut other.primitive else {
                unreachable!()
            };
            match test {
                0 => other.clip_rect.max.x -= 1.0,
                1 => m.texture_id = TextureId::Managed(1),
                2 => m.indices.swap(1, 2),
                3 => m.vertices[0].color = Color32::BLACK,
                _ => m.vertices[0].uv.x += f32::EPSILON,
            }
            assert!(
                !cache.repeated(key(), core::slice::from_ref(&original)),
                "first frame {test}"
            );
            assert!(
                cache.repeated(key(), core::slice::from_ref(&original)),
                "exact repeat {test}"
            );
            cache.ready = true;
            assert!(!cache.repeated(key(), &[other]), "changed geometry {test}");
            assert!(!cache.ready, "stale layer {test}");
        }
    }

    #[test]
    fn changing_overlay_reuses_only_the_identical_background() {
        let mut cache = Cache::default();
        let mut jobs = [mesh(TextureId::Managed(0)), mesh(TextureId::Managed(1))];
        assert!(!cache.repeated(key(), &jobs));
        assert!(cache.repeated(key(), &jobs));
        assert_eq!(cache.stable, 2);
        assert_eq!(cache.cached_meshes(), 0, "populate from the full upload");
        cache.ready = true;
        assert!(cache.repeated(key(), &jobs));
        assert_eq!(cache.cached_meshes(), 2, "the prefix is already on the GPU");

        jobs[1].clip_rect.max.x -= 1.0;
        assert!(cache.repeated(key(), &jobs));
        assert_eq!(cache.stable, 1);
        assert!(!cache.ready, "must erase the previous overlay");
        assert_eq!(cache.cached_meshes(), 0, "shrink requires full upload");
        cache.ready = true;
        jobs[1].clip_rect.max.x -= 1.0;
        assert!(cache.repeated(key(), &jobs));
        assert!(cache.ready, "reuse just the static layer");
        assert_eq!(cache.cached_meshes(), 1, "upload the live overlay");
        assert_eq!(cache.stable, 1);

        assert!(cache.repeated(key(), &jobs));
        assert_eq!(cache.stable, 2);
        assert!(
            !cache.ready,
            "rebuild before skipping the now stable overlay"
        );
        assert_eq!(cache.cached_meshes(), 0, "growth requires full upload");
        cache.ready = true;
        assert!(cache.repeated(key(), &jobs[..1]));
        assert_eq!(cache.stable, 1);
        assert!(!cache.ready);
        cache.ready = true;
        jobs[0].clip_rect.max.x -= 1.0;
        assert!(!cache.repeated(key(), &jobs));
        assert_eq!(cache.stable, 0);
        assert!(!cache.ready);
    }

    #[test]
    fn all_render_inputs_participate_in_matching() {
        let jobs = [mesh(TextureId::Managed(1)), mesh(TextureId::Managed(2))];
        for changed in [
            Key {
                viewport: egui::ViewportId::from_hash_of("other"),
                ..key()
            },
            Key {
                size: [1280, 721],
                ..key()
            },
            Key {
                density: 1.25,
                ..key()
            },
            Key {
                clear: [0.0, 0.0, 0.0, 1.0],
                ..key()
            },
            Key {
                format: TextureFormat::Bgra8Unorm,
                ..key()
            },
            Key {
                revision: 4,
                ..key()
            },
        ] {
            let mut cache = Cache::default();
            assert!(!cache.repeated(key(), &jobs[..1]), "first frame");
            assert!(!cache.repeated(key(), &jobs), "new mesh");
            assert!(cache.repeated(key(), &jobs), "exact match");
            assert!(!cache.repeated(changed, &jobs), "changed render input");
            cache.clear();
            assert!(
                cache.prefix.is_empty() && cache.previous.is_none(),
                "discard snapshots"
            );
        }
    }

    #[test]
    fn oversized_or_mismatched_targets_always_render_directly() {
        let allowed = |size: [u32; 2], width, format| {
            supported(
                &ScreenDescriptor {
                    size_in_pixels: size,
                    pixels_per_point: 1.0,
                },
                wgpu::Extent3d {
                    width,
                    height: size[1],
                    depth_or_array_layers: 1,
                },
                format,
            )
        };
        let format = TextureFormat::Rgba8Unorm;
        assert!(allowed([2048, 1024], 2048, format), "at budget");
        assert!(!allowed([2048, 1025], 2048, format), "over budget");
        assert!(!allowed([1280, 720], 1279, format), "actual size differs");
        assert!(
            !allowed([1280, 720], 1280, TextureFormat::Rgba8UnormSrgb),
            "requires color conversion"
        );
        assert!(!allowed([u32::MAX; 2], u32::MAX, format), "overflow");

        let mut jobs = vec![mesh(TextureId::Managed(0)); MAX_JOBS];
        jobs.push(mesh(VIDEO));
        assert!(background(&jobs, VIDEO).is_none(), "too many jobs");
        let mut a = mesh(TextureId::Managed(0));
        let Primitive::Mesh(m) = &mut a.primitive else {
            unreachable!()
        };
        m.indices.resize(MAX_BYTES / size_of::<u32>(), 0);
        assert!(
            background(&[a, mesh(VIDEO)], VIDEO).is_none(),
            "oversized snapshot"
        );
    }
}
