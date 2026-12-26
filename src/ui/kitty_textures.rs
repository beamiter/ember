//! Per-renderer Kitty textures. Placements still use the original image's
//! coordinate system; only the pixels uploaded to egui change resolution.
use super::VideoTextureProvider;
use crate::kitty_graphics::KittyImage;
use egui::{Color32, ColorImage, Rect, TextureHandle, TextureId};
use egui_wgpu::RenderState;
use image::{GenericImageView, Rgba};
use lru::LruCache;
use std::num::NonZeroUsize;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Weak,
};

#[cfg(all(target_os = "linux", feature = "vaapi-dmabuf"))]
pub(crate) mod vaapi;

const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_ENTRIES: usize = 100;

/// A single visibility set spans all renderers of the native workspace.
/// Splitting, zooming or dropping one cache cannot revoke a sibling's sound.
#[derive(Clone, Default)]
pub(crate) struct WindowStreamAudio(
    Arc<parking_lot::Mutex<jterm_core::inline_media::VisibleStreamAudio<()>>>,
    #[cfg(all(target_os = "linux", feature = "vaapi-dmabuf"))] vaapi::Visibility,
);

#[allow(dead_code, reason = "The native workspace drives the pass lifecycle")]
impl WindowStreamAudio {
    pub(crate) fn observe_visibility(&self, input: &egui::RawInput) {
        // A hidden root may receive only logic ticks, or still paint because
        // a child viewport is visible. Neither case should renew root audio.
        if input.viewport_id == egui::ViewportId::ROOT && input.viewport().visible() == Some(false)
        {
            let mut audio = self.0.lock();
            audio.discard_frame();
            audio.finish_frame();
            #[cfg(all(target_os = "linux", feature = "vaapi-dmabuf"))]
            {
                self.1.discard();
                self.1.finish();
            }
        }
    }

    pub(crate) fn end_pass(&self, ctx: &egui::Context, complete: bool) {
        if ctx.viewport_id() != egui::ViewportId::ROOT {
            return;
        }
        if !complete || ctx.will_discard() {
            self.0.lock().discard_frame();
            #[cfg(all(target_os = "linux", feature = "vaapi-dmabuf"))]
            self.1.discard();
        } else {
            self.0.lock().finish_frame();
            #[cfg(all(target_os = "linux", feature = "vaapi-dmabuf"))]
            self.1.finish();
        }
    }
}

// Image ids can collide across tabs. The protocol adapter assigns each new
// payload a process-wide revision, including replacements of the same id.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    revision: u64,
    width: u32,
    height: u32,
}

struct Entry {
    frame: usize,
    source: Weak<Vec<u8>>,
    texture: Texture,
}

enum Texture {
    Managed(TextureHandle),
    Native(Native),
}

// Registered native views bypass ColorImage conversion, thumbnail filtering
// and egui's texture delta queue. The renderer owns the corresponding binding.
struct Native {
    renderer: Weak<egui::epaint::mutex::RwLock<egui_wgpu::Renderer>>,
    id: TextureId,
    source: NativeSource,
}

// The binding retains exactly one source. A DMA-BUF must keep its VA lease
// alive, and only our own upload texture may ever receive CPU writes.
enum NativeSource {
    Upload {
        texture: wgpu::Texture,
        first_submission: Arc<AtomicUsize>,
    },
    Host(wgpu::Texture),
    #[cfg(all(target_os = "linux", feature = "vaapi-dmabuf"))]
    DmaBuf(vaapi::Lease),
}

impl Drop for Native {
    fn drop(&mut self) {
        if let Some(renderer) = self.renderer.upgrade() {
            renderer.write().free_texture(&self.id);
        }
    }
}

impl Native {
    fn belongs_to(&self, state: &RenderState) -> bool {
        self.renderer.ptr_eq(&Arc::downgrade(&state.renderer))
    }

    fn allocate(state: &RenderState, key: Key, pixels: &[u8]) -> Self {
        let texture = state.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("inline video"),
            size: key.extent(),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        Self::upload(state, &texture, pixels);
        Self::bind(
            state,
            NativeSource::Upload {
                texture,
                first_submission: Arc::default(),
            },
        )
    }

    fn bind(state: &RenderState, source: NativeSource) -> Self {
        let id = match &source {
            NativeSource::Upload { texture, .. } | NativeSource::Host(texture) => {
                state.renderer.write().register_native_texture(
                    &state.device,
                    &texture.create_view(&Default::default()),
                    wgpu::FilterMode::Linear,
                )
            }
            #[cfg(all(target_os = "linux", feature = "vaapi-dmabuf"))]
            NativeSource::DmaBuf(lease) => lease.bind(state),
        };
        Self {
            renderer: Arc::downgrade(&state.renderer),
            id,
            source,
        }
    }

    fn upload(state: &RenderState, texture: &wgpu::Texture, pixels: &[u8]) {
        state.queue.write_texture(
            texture.as_image_copy(),
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4 * texture.width()),
                rows_per_image: None,
            },
            texture.size(),
        );
    }
}

/// A frame ready for sampling on this renderer's WGPU queue. The texture
/// must be a full-size, single-sampled, opaque Rgba8Unorm 2D texture with
/// TEXTURE_BINDING usage on the supplied device. Producer ownership is
/// shared via WGPU's refcounted handle. No CPU copy or readback is needed.
pub struct VideoTextureFrame {
    pub texture: wgpu::Texture,
    pub next_in: Option<std::time::Duration>,
}

// Video frames become available at a media-clock deadline. egui normally
// advances a repaint by one predicted frame, so a stream can wake up early,
// sample the same frame and present the whole window again. Keep the raw
// request nonzero even when late to avoid egui's extra settling pass.
fn request_stream_repaint(ctx: &egui::Context, remaining: std::time::Duration) {
    use std::time::Duration;

    let viewport = ctx.viewport_id();
    let predicted = ctx.input_for(viewport, |input| {
        Duration::try_from_secs_f32(input.predicted_dt).unwrap_or_default()
    });
    let delay = remaining
        .saturating_add(predicted)
        .max(Duration::from_nanos(1));
    ctx.request_repaint_after_for(delay, viewport);
}

impl Key {
    fn extent(self) -> wgpu::Extent3d {
        wgpu::Extent3d {
            width: self.width,
            height: self.height,
            depth_or_array_layers: 1,
        }
    }

    fn accepts(self, texture: &wgpu::Texture) -> bool {
        texture.size() == self.extent()
            && texture.dimension() == wgpu::TextureDimension::D2
            && texture.sample_count() == 1
            && texture.format() == wgpu::TextureFormat::Rgba8Unorm
            && texture
                .usage()
                .contains(wgpu::TextureUsages::TEXTURE_BINDING)
    }
}

pub(super) struct Painted {
    pub(super) id: TextureId,
    stream_pixels: Option<Arc<Vec<u8>>>,
}

impl Painted {
    /// Keep the exact frame the user saw alive for image open/copy jobs.
    /// GPU-only hosts never incur a readback or export a blank poster.
    pub(super) fn source(self, image: &KittyImage) -> Option<KittyImage> {
        let mut source = image.clone();
        if image
            .playback
            .as_ref()
            .is_some_and(|p| p.raster().is_stream())
        {
            source.data = self.stream_pixels?;
            source.playback = None;
        }
        Some(source)
    }
}

pub(super) struct Cache {
    entries: LruCache<Key, Entry>,
    // An evicted view may still be referenced by this pass's mesh.
    retired: Vec<Native>,
    pub(super) provider: Option<VideoTextureProvider>,
    pub(super) stream_audio: Option<super::WindowStreamAudio>,
    #[cfg(all(target_os = "linux", feature = "vaapi-dmabuf"))]
    vaapi: vaapi::Streams,
    bytes: usize,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            retired: Vec::new(),
            provider: None,
            stream_audio: None,
            #[cfg(all(target_os = "linux", feature = "vaapi-dmabuf"))]
            vaapi: Default::default(),
            entries: LruCache::new(NonZeroUsize::new(MAX_ENTRIES).unwrap()),
            bytes: 0,
        }
    }
}

impl Key {
    fn for_scale(image: &KittyImage, scale: f32, max_side: usize) -> Option<Self> {
        let (w, h) = (image.width, image.height);
        if w == 0 || h == 0 || max_side == 0 || !scale.is_finite() || scale <= 0.0 {
            return None;
        }
        let longest = w.max(h);
        let mut side = longest.min(u32::try_from(max_side).unwrap_or(u32::MAX));
        // Use the next larger resolution level. Small window resizes reuse
        // the upload, while zooming in can recover the original pixels.
        let wanted = ((longest as f32 * scale).ceil() as u32).max(1);
        while side / 2 >= wanted {
            side /= 2;
        }
        let resize =
            |n| (u64::from(n) * u64::from(side) + u64::from(longest / 2)) / u64::from(longest);
        Some(Self {
            revision: image.revision,
            width: (resize(w) as u32).max(1),
            height: (resize(h) as u32).max(1),
        })
    }

    fn bytes(self) -> usize {
        self.width as usize * self.height as usize * 4
    }
}

// Average premultiplied samples, so transparent pixels do not tint the
// thumbnail. The source remains borrowed, even for long, high-DPI images.
struct Source<'a>(&'a KittyImage, &'a [u8]);

impl GenericImageView for Source<'_> {
    type Pixel = Rgba<u8>;

    fn dimensions(&self) -> (u32, u32) {
        (self.0.width, self.0.height)
    }

    fn get_pixel(&self, x: u32, y: u32) -> Self::Pixel {
        let offset = ((y * self.0.width + x) * 4) as usize;
        let rgba = &self.1[offset..offset + 4];
        Rgba(Color32::from_rgba_unmultiplied(rgba[0], rgba[1], rgba[2], rgba[3]).to_array())
    }
}

impl Cache {
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    // Do not evict imagery owned by another tab or a held presentation
    // frame. A delete can release all sizes once the last source is gone.
    pub(super) fn prune(&mut self) {
        self.retired.clear();
        #[cfg(all(target_os = "linux", feature = "vaapi-dmabuf"))]
        self.vaapi.prune();
        let stale: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.source.strong_count() == 0)
            .map(|(key, _)| *key)
            .collect();
        for key in stale {
            self.entries.pop(&key);
            self.bytes -= key.bytes();
        }
    }

    fn evict(&mut self, key: Key) {
        if let Some(entry) = self.entries.pop(&key) {
            self.bytes -= key.bytes();
            if let Texture::Native(view) = entry.texture {
                self.retired.push(view);
            }
        }
    }

    fn insert(&mut self, image: &KittyImage, key: Key, frame: usize, texture: Texture) {
        while self.bytes + key.bytes() > MAX_BYTES || self.entries.len() >= MAX_ENTRIES {
            let (old, _) = self.entries.peek_lru().expect("the new texture fits alone");
            self.evict(*old);
        }
        self.entries.put(
            key,
            Entry {
                frame,
                source: Arc::downgrade(&image.data),
                texture,
            },
        );
        self.bytes += key.bytes();
    }

    fn imported(
        &mut self,
        image: &KittyImage,
        key: Key,
        state: &RenderState,
        texture: wgpu::Texture,
    ) -> TextureId {
        if let Some(entry) = self.entries.get(&key) {
            if let Texture::Native(view) = &entry.texture {
                if view.belongs_to(state)
                    && matches!(&view.source, NativeSource::Host(host) if *host == texture)
                {
                    return view.id;
                }
            }
        }
        self.evict(key);
        let view = Native::bind(state, NativeSource::Host(texture));
        let id = view.id;
        self.insert(image, key, 0, Texture::Native(view));
        id
    }

    fn first_submission(&self, key: Key, state: &RenderState) -> Option<&Arc<AtomicUsize>> {
        let Texture::Native(view) = &self.entries.peek(&key)?.texture else {
            return None;
        };
        let NativeSource::Upload {
            first_submission, ..
        } = &view.source
        else {
            return None;
        };
        view.belongs_to(state).then_some(first_submission)
    }

    fn upload(
        &mut self,
        image: &KittyImage,
        key: Key,
        state: &RenderState,
        frame: usize,
        data: &[u8],
    ) -> TextureId {
        if let Some(entry) = self.entries.get_mut(&key) {
            if let Texture::Native(
                view @ Native {
                    source: NativeSource::Upload { texture, .. },
                    ..
                },
            ) = &entry.texture
            {
                if view.belongs_to(state) {
                    if entry.frame != frame {
                        Native::upload(state, texture, data);
                        entry.frame = frame;
                    }
                    return view.id;
                }
            }
        }
        // Never upload fallback bytes into a producer-owned texture.
        self.evict(key);
        let view = Native::allocate(state, key, data);
        let id = view.id;
        self.insert(image, key, frame, Texture::Native(view));
        id
    }

    #[cfg(test)]
    fn get(
        &mut self,
        ctx: &egui::Context,
        image: &KittyImage,
        rect: Rect,
        clip: Rect,
        scale: f32,
    ) -> Option<TextureHandle> {
        let id = self.for_paint(ctx, image, rect, clip, scale, None)?.id;
        match &self.entries.peek_mru()?.1.texture {
            Texture::Managed(handle) if handle.id() == id => Some(handle.clone()),
            _ => None,
        }
    }

    pub(super) fn for_paint(
        &mut self,
        ctx: &egui::Context,
        image: &KittyImage,
        rect: Rect,
        clip: Rect,
        scale: f32,
        gpu: Option<&RenderState>,
    ) -> Option<Painted> {
        if !rect.intersect(clip).is_positive() {
            return None;
        }
        let expected = (image.width as usize)
            .checked_mul(image.height as usize)?
            .checked_mul(4)?;
        if expected > MAX_BYTES {
            return None;
        }
        let max_side = ctx.input(|i| i.max_texture_side);
        let mut key = Key::for_scale(image, scale, max_side)?;
        let now = std::time::Instant::now();
        let stream_raster = image
            .playback
            .as_deref()
            .map(|p| p.raster())
            .filter(|r| r.is_stream());
        let owner = stream_raster.is_some()
            && (self.stream_audio.is_none()
                || (ctx.viewport_id() == egui::ViewportId::ROOT
                    && ctx.input(|input| input.viewport().visible() != Some(false))));
        // Stream frames are opaque (or a zero-filled transparent poster).
        // Keep one native view at decoder resolution even across zooms.
        let native = stream_raster.and(gpu).filter(|state| {
            image.width.max(image.height) <= state.device.limits().max_texture_dimension_2d
        });
        if let (Some(state), Some(raster)) = (native, stream_raster) {
            key.width = image.width;
            key.height = image.height;
            #[cfg(all(target_os = "linux", feature = "vaapi-dmabuf"))]
            if self.provider.is_none() {
                if let Some(frame) = self.vaapi.poll(
                    image,
                    owner.then_some((state, ctx)),
                    self.stream_audio.as_ref().map(|a| &a.1),
                ) {
                    // A worker owns this stream. While waiting, retain the last
                    // image, including the final frame after pipeline shutdown.
                    if let Some(frame) = frame {
                        self.evict(key);
                        let view = Native::bind(state, NativeSource::DmaBuf(frame.lease));
                        state.renderer.write().track_video_submission(
                            view.id,
                            ctx.viewport_id(),
                            frame.submitted,
                        );
                        self.insert(image, key, 0, Texture::Native(view));
                    }
                    return self
                        .entries
                        .get(&key)
                        .and_then(|entry| match &entry.texture {
                            Texture::Native(view)
                                if view.belongs_to(state)
                                    && matches!(&view.source, NativeSource::DmaBuf(_)) =>
                            {
                                Some(Painted {
                                    id: view.id,
                                    stream_pixels: None,
                                })
                            }
                            _ => None,
                        });
                }
            }
            if let Some(frame) = self
                .provider
                .as_ref()
                .and_then(|provider| provider(state, raster, now))
                .filter(|frame| key.accepts(&frame.texture))
            {
                if let Some(delay) = frame.next_in {
                    request_stream_repaint(ctx, delay.saturating_sub(now.elapsed()));
                }
                return Some(Painted {
                    id: self.imported(image, key, state, frame.texture),
                    stream_pixels: None,
                });
            }
        }
        // Glow still needs a managed ColorImage. For streams, skip CPU
        // resampling and let the backend's linear sampler handle zooms.
        if stream_raster.is_some() && image.width.max(image.height) as usize <= max_side {
            key.width = image.width;
            key.height = image.height;
        }
        // A cold surface or shader compilation can take several frame periods.
        // Keep video and audio at zero until the root actually submits decoded
        // pixels. Standalone renderers have no native presentation callback.
        let preroll = owner
            && self.stream_audio.is_some()
            && native.is_some_and(|state| {
                self.first_submission(key, state)
                    .is_none_or(|count| count.load(Ordering::Acquire) == 0)
            });
        let stream = stream_raster.and_then(|raster| {
            // Only visible placements reaching the built-in decoder count.
            // Host textures and VA-API have independent playback owners.
            let sample = if preroll {
                jterm_core::inline_media::preroll_stream(raster, now)
            } else {
                jterm_core::inline_media::sample_stream(raster, now, owner)
            }?;
            if let Some(audio) = self.stream_audio.as_ref().filter(|_| owner) {
                audio.0.lock().mark((), raster);
            }
            Some(sample)
        });
        let (frame, data, next) = if let Some(sample) = &stream {
            (sample.index, sample.rgba.as_slice(), sample.next_in)
        } else if let Some(playback) = &image.playback {
            let sample = playback.sample(now);
            (sample.index, sample.rgba, sample.next_in)
        } else {
            (0, image.data.as_slice(), None)
        };
        if let Some(delay) = next {
            let remaining = delay.saturating_sub(now.elapsed());
            if stream.is_some() {
                request_stream_repaint(ctx, remaining);
            } else {
                ctx.request_repaint_after(remaining);
            }
        }
        if expected != data.len() {
            return None;
        }
        let painted = |id| {
            Some(Painted {
                id,
                stream_pixels: stream.as_ref().map(|frame| frame.rgba.clone()),
            })
        };
        if let (Some(state), Some(_)) = (native, stream.as_ref()) {
            let id = self.upload(image, key, state, frame, data);
            if next.is_some() {
                let viewport = ctx.viewport_id();
                let pass = ctx.cumulative_pass_nr_for(viewport);
                let mut renderer = state.renderer.write();
                // Prime the static background even on the transparent poster.
                // The poster must never acknowledge a decoded frame.
                renderer.note_stream_pass(viewport, pass, id);
                if preroll && frame != 0 {
                    if let Some(submitted) = self.first_submission(key, state) {
                        renderer.track_video_submission(id, viewport, submitted.clone());
                    }
                }
            }
            return painted(id);
        }
        if let Some(entry) = self.entries.get(&key).filter(|entry| entry.frame == frame) {
            if let Texture::Managed(handle) = &entry.texture {
                return painted(handle.id());
            }
        }
        let size = [key.width as usize, key.height as usize];
        let color_image = if (key.width, key.height) == (image.width, image.height) {
            if stream.is_some() {
                ColorImage::new(size, bytemuck::cast_slice(data).to_vec())
            } else {
                ColorImage::from_rgba_unmultiplied(size, data)
            }
        } else {
            let small = image::imageops::thumbnail(&Source(image, data), key.width, key.height);
            ColorImage::from_rgba_premultiplied(size, small.as_raw())
        };
        // A full update reallocates on egui-wgpu. At a fixed scale all
        // frames have the same dimensions, so update the current texture.
        if let Some(entry) = self.entries.get_mut(&key) {
            if let Texture::Managed(handle) = &mut entry.texture {
                entry.frame = frame;
                handle.set_partial([0, 0], color_image, egui::TextureOptions::LINEAR);
                return painted(handle.id());
            }
        }
        self.evict(key);
        let texture = ctx.load_texture(
            format!(
                "kitty_{}_{}_{}x{}",
                image.id, key.revision, key.width, key.height
            ),
            color_image,
            egui::TextureOptions::LINEAR,
        );
        let id = texture.id();
        self.insert(image, key, frame, Texture::Managed(texture));
        painted(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(revision: u64, width: u32, height: u32) -> KittyImage {
        KittyImage {
            playback: None,
            id: 49408,
            protocol_id: 49408,
            image_number: None,
            revision,
            width,
            height,
            data: Arc::new(vec![255; (width * height * 4) as usize]),
        }
    }

    pub(super) fn unopened_audio_stream() -> KittyImage {
        use jterm_core::inline_media::{decode_extended, Playback, MAX_MEDIA_PIXELS_BYTES};
        let mut packet = jterm_engine::terminal::STREAM_MAGIC.to_vec();
        packet.extend(1u64.to_be_bytes());
        packet.extend([0, 0, 0, 0, 0, 1, 0, 1, 24, 1]);
        let raster = Arc::new(decode_extended(&packet, MAX_MEDIA_PIXELS_BYTES).unwrap());
        let mut stream = image(1, 1, 1);
        stream.playback = Some(Arc::new(Playback::new(raster)));
        stream
    }

    fn audio_stream() -> KittyImage {
        let stream = unopened_audio_stream();
        // Test the real sampler without starting an external decoder.
        let raster = stream.playback.as_ref().unwrap().raster();
        drop(jterm_core::inline_media::take_stream_input(raster).unwrap());
        stream
    }

    #[test]
    fn stream_audio_survives_pane_changes_and_commits_only_the_last_complete_pass() {
        let ctx = egui::Context::default();
        ctx.options_mut(|o| o.max_passes = 2.try_into().unwrap());
        let audio = WindowStreamAudio::default();
        let pane = || Cache {
            stream_audio: Some(audio.clone()),
            ..Default::default()
        };
        let mut first = pane();
        let mut second = pane();
        let stream = audio_stream();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(8., 8.));
        let offscreen = rect.translate(egui::vec2(8., 0.));
        let mut output = ctx.run_ui(Default::default(), |_| {
            assert!(first.get(&ctx, &stream, rect, rect, 1.).is_some());
            audio.end_pass(&ctx, true);
        });
        output.textures_delta.clear();
        drop(first);
        assert!(!audio.0.lock().is_empty());
        let mut output = ctx.run_ui(Default::default(), |_| {
            audio.end_pass(&ctx, false);
        });
        output.textures_delta.clear();
        assert!(!audio.0.lock().is_empty());

        for visible_on_last_pass in [true, false] {
            let mut passes = 0;
            let mut output = ctx.run_ui(Default::default(), |_| {
                let last = passes == 1;
                let visible = last == visible_on_last_pass;
                let placement = if visible { rect } else { offscreen };
                assert_eq!(
                    second.get(&ctx, &stream, placement, rect, 1.).is_some(),
                    visible
                );
                if !last {
                    ctx.request_discard("collect terminal output before presenting");
                }
                audio.end_pass(&ctx, true);
                assert_eq!(audio.0.lock().is_empty(), last && !visible);
                passes += 1;
            });
            output.textures_delta.clear();
            assert_eq!(passes, 2);
        }
    }

    #[test]
    fn stream_audio_ignores_focus_and_children_and_stops_on_explicit_root_hide() {
        let ctx = egui::Context::default();
        let audio = WindowStreamAudio::default();
        let mut pane = Cache {
            stream_audio: Some(audio.clone()),
            ..Default::default()
        };
        let stream = audio_stream();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(8., 8.));
        let mut paint = |input| {
            let mut output = ctx.run_ui(input, |_| {
                assert!(pane.get(&ctx, &stream, rect, rect, 1.).is_some());
                audio.end_pass(&ctx, true);
            });
            output.textures_delta.clear();
        };
        let mut root = egui::RawInput {
            focused: false,
            ..Default::default()
        };
        paint(root.clone());
        audio.observe_visibility(&root);
        let _ = ctx.run_logic(&root, |_| {});
        assert!(!audio.0.lock().is_empty());

        let child_id = egui::ViewportId::from_hash_of("observer");
        let mut child = egui::RawInput {
            viewport_id: child_id,
            ..Default::default()
        };
        child.viewports.entry(child_id).or_default().occluded = Some(true);
        audio.observe_visibility(&child);
        let mut output = ctx.run_ui(child.clone(), |_| audio.end_pass(&ctx, true));
        output.textures_delta.clear();
        assert!(!audio.0.lock().is_empty());

        root.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .minimized = Some(true);
        audio.observe_visibility(&root);
        assert!(audio.0.lock().is_empty());
        // eframe may still draw the hidden root for a visible child.
        paint(root);
        child.viewports.entry(child_id).or_default().occluded = Some(false);
        paint(child);
        assert!(audio.0.lock().is_empty());
    }

    #[test]
    fn stream_repaint_targets_the_active_viewport_once_at_the_media_deadline() {
        use std::time::Duration;
        let id = egui::ViewportId::from_hash_of("video");
        let ctx = egui::Context::default();
        let paint = |request: Option<Duration>| {
            let mut input = egui::RawInput {
                viewport_id: id,
                predicted_dt: 0.016,
                ..Default::default()
            };
            input.viewports.insert(id, Default::default());
            let mut output = ctx.run_ui(input, |ui| {
                if let Some(remaining) = request {
                    request_stream_repaint(ui.ctx(), remaining);
                }
            });
            output.textures_delta.clear();
            output.viewport_output[&id].repaint_delay
        };
        for _ in 0..4 {
            paint(None);
        }
        for delay in [
            Duration::from_millis(42),
            Duration::from_millis(6),
            Duration::ZERO,
        ] {
            assert_eq!(paint(Some(delay)), delay);
            assert_eq!(paint(None), Duration::MAX);
        }
    }

    #[test]
    fn long_images_fit_the_backend_and_tiny_sources_are_never_upscaled() {
        let ctx = egui::Context::default();
        let mut cache = Cache::default();
        let image = image(1, 12288, 48);
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600., 80.));
        let mut output = ctx.run_ui(
            egui::RawInput {
                max_texture_side: Some(2048),
                ..Default::default()
            },
            |_| {
                let texture = cache.get(&ctx, &image, rect, rect, 1.).unwrap();
                assert_eq!(texture.size(), [2048, 8]);
                assert_eq!(cache.bytes(), 2048 * 8 * 4);
            },
        );
        output.textures_delta.clear();
        let key = Key::for_scale(&image, 0.00001, 2048).unwrap();
        assert_eq!((key.width, key.height), (1, 1));
        let key = Key::for_scale(&image, 4., 16384).unwrap();
        assert_eq!((key.width, key.height), (12288, 48));
    }

    #[test]
    fn reduction_averages_fine_detail_without_transparent_color_bleed() {
        let ctx = egui::Context::default();
        let mut cache = Cache::default();
        let mut fine = image(3, 64, 64);
        for (index, rgba) in Arc::make_mut(&mut fine.data)
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .enumerate()
        {
            if (index % 64 + index / 64) % 2 == 0 {
                rgba.copy_from_slice(&[255, 0, 0, 0]);
            } else {
                rgba.copy_from_slice(&[0, 0, 255, 255]);
            }
        }
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(8., 8.));
        let mut output = ctx.run_ui(Default::default(), |_| {
            assert_eq!(
                cache.get(&ctx, &fine, rect, rect, 0.125).unwrap().size(),
                [8, 8]
            );
        });
        assert!(output.textures_delta.set.values().flatten().any(|delta| {
            let egui::ImageData::Color(image) = &delta.image;
            image.size == [8, 8]
                && image.pixels.iter().all(|pixel| {
                    let [r, g, b, a] = pixel.to_array();
                    r == 0 && g == 0 && b == a && (127..=128).contains(&a)
                })
        }));
        output.textures_delta.clear();
    }

    #[test]
    fn malformed_payloads_are_skipped_and_eviction_preserves_accounting() {
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(8., 8.));
        let mut cache = Cache::default();
        let mut payload = image(1, 8, 8);
        payload.width = 7;
        assert!(cache.get(&ctx, &payload, rect, rect, 1.).is_none());
        payload.width = 8;
        for revision in 1..=(MAX_ENTRIES + 2) {
            payload.revision = revision as u64;
            assert!(cache.get(&ctx, &payload, rect, rect, 1.).is_some());
        }
        assert_eq!(cache.len(), MAX_ENTRIES);
        assert_eq!(cache.bytes(), MAX_ENTRIES * 8 * 8 * 4);
        drop(payload);
        cache.prune();
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn invisible_placements_skip_upload_and_reused_ids_keep_their_own_revisions() {
        let ctx = egui::Context::default();
        let mut cache = Cache::default();
        let first = image(4, 128, 64);
        let other_tab = image(5, 128, 64);
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(30., 15.));
        let offscreen = rect.translate(egui::vec2(30., 0.));
        assert!(cache.get(&ctx, &first, offscreen, rect, 0.20).is_none());
        assert_eq!(cache.len(), 0);
        let id = cache.get(&ctx, &first, rect, rect, 0.20).unwrap().id();
        assert_eq!(cache.get(&ctx, &first, rect, rect, 0.24).unwrap().id(), id);
        assert_ne!(cache.get(&ctx, &first, rect, rect, 1.).unwrap().id(), id);
        let sibling = cache.get(&ctx, &other_tab, rect, rect, 1.).unwrap().id();
        assert_ne!(sibling, id);
        assert_eq!(cache.len(), 3);
        let held = first.clone();
        drop(first);
        cache.prune();
        assert_eq!(cache.len(), 3);
        drop(held);
        cache.prune();
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.bytes(), 128 * 64 * 4);
        assert_eq!(
            cache.get(&ctx, &other_tab, rect, rect, 1.).unwrap().id(),
            sibling
        );
        drop(other_tab);
        cache.prune();
        assert_eq!((cache.len(), cache.bytes()), (0, 0));
    }

    /// Reproducible adapter test and upload microbenchmark. Explicitly opt
    /// in so a headless builder without a graphics adapter still runs tests.
    #[test]
    #[ignore = "requires a WGPU adapter"]
    fn stream_native_import_and_frame_upload() {
        use jterm_core::inline_media::{decode_extended, Playback, MAX_MEDIA_PIXELS_BYTES};
        use std::time::{Duration, Instant};
        let state = pollster::block_on(RenderState::create(
            &Default::default(),
            &wgpu::Instance::default(),
            None,
            Default::default(),
        ))
        .expect("select a WGPU adapter");
        let ctx = egui::Context::default();
        let mut cache = Cache::default();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320., 180.));
        let mut image = image(3, 640, 360);
        let key = Key::for_scale(&image, 1., 2048).unwrap();
        let mut packet = jterm_engine::terminal::STREAM_MAGIC.to_vec();
        packet.extend_from_slice(&1u64.to_be_bytes());
        packet.extend_from_slice(&0u32.to_be_bytes());
        packet.extend_from_slice(&640u16.to_be_bytes());
        packet.extend_from_slice(&360u16.to_be_bytes());
        packet.extend_from_slice(&[24, 0]);
        let raster = Arc::new(decode_extended(&packet, MAX_MEDIA_PIXELS_BYTES).unwrap());
        image.playback = Some(Arc::new(Playback::new(raster.clone())));
        // Deliberately omit COPY_DST. An accidental upload into this producer
        // texture is a WGPU validation error.
        let texture = state.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("imported test video"),
            size: key.extent(),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let imported = texture.clone();
        cache.provider = Some(Arc::new(move |_, _, _| {
            Some(VideoTextureFrame {
                texture: imported.clone(),
                next_in: None,
            })
        }));
        let painted = cache
            .for_paint(&ctx, &image, rect, rect, 0.5, Some(&state))
            .unwrap();
        let id = painted.id;
        assert!(painted.source(&image).is_none());
        assert!(matches!(id, TextureId::User(_)));
        assert_eq!(
            cache
                .for_paint(&ctx, &image, rect, rect, 1., Some(&state))
                .map(|t| t.id),
            Some(id)
        );
        assert!(jterm_core::inline_media::take_stream_input(&raster).is_some());
        assert!(state.renderer.read().texture(&id).is_some());
        let Texture::Native(view) = &cache.entries.peek(&key).unwrap().texture else {
            panic!()
        };
        assert!(matches!(&view.source, NativeSource::Host(host) if *host == texture));
        let pixels = image.data.clone();
        let source = Painted {
            id,
            stream_pixels: Some(pixels.clone()),
        }
        .source(&image)
        .unwrap();
        assert!(source.playback.is_none() && Arc::ptr_eq(&source.data, &pixels));
        drop((pixels, source));
        let handle = cache.upload(&image, key, &state, 0, &image.data);
        assert_ne!(handle, id);
        cache.prune();
        assert!(state.renderer.read().texture(&id).is_none());
        let fence = || {
            let submission = state.queue.submit([]);
            state
                .device
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(submission),
                    timeout: Some(Duration::from_secs(10)),
                })
                .unwrap();
        };
        fence();
        let mut old = vec![];
        let mut new = vec![];
        let mut reuse = vec![];
        let mut pixels = image.data.as_ref().clone();
        for index in 1..=34 {
            pixels[0] = index as u8;
            let started = Instant::now();
            let delta = egui::epaint::ImageDelta::full(
                ColorImage::from_rgba_unmultiplied([640, 360], &pixels),
                egui::TextureOptions::LINEAR,
            );
            state.renderer.write().update_texture(
                &state.device,
                &state.queue,
                TextureId::Managed(13),
                &delta,
            );
            fence();
            let baseline = started.elapsed();
            let started = Instant::now();
            assert_eq!(cache.upload(&image, key, &state, index, &pixels), handle);
            fence();
            let updated = started.elapsed();
            let started = Instant::now();
            assert_eq!(cache.upload(&image, key, &state, index, &pixels), handle);
            let hit = started.elapsed();
            if index > 4 {
                old.push(baseline.as_micros());
                new.push(updated.as_micros());
                reuse.push(hit.as_nanos());
            }
        }
        let report = |values: &mut [u128]| {
            values.sort_unstable();
            (values[14], values[28])
        };
        eprintln!("WGPU {:?} 640x360, n=30 (median,p95): egui full+fence {:?} us, native upload+fence {:?} us, cached id without submission {:?} ns", state.adapter.get_info().name, report(&mut old), report(&mut new), report(&mut reuse));
        state.renderer.write().free_texture(&TextureId::Managed(13));
        drop(image);
        cache.prune();
        assert_eq!((cache.len(), cache.bytes()), (0, 0));
        assert!(state.renderer.read().texture(&handle).is_none());
    }
}
