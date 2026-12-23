//! Per-renderer Kitty textures. Placements still use the original image's
//! coordinate system; only the pixels uploaded to egui change resolution.
use crate::kitty_graphics::KittyImage;
use egui::{Color32, ColorImage, Rect, TextureHandle};
use image::{GenericImageView, Rgba};
use lru::LruCache;
use std::num::NonZeroUsize;
use std::sync::{Arc, Weak};

const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_ENTRIES: usize = 100;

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
    texture: TextureHandle,
}

pub(super) struct Cache {
    entries: LruCache<Key, Entry>,
    bytes: usize,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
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

    pub(super) fn get(
        &mut self,
        ctx: &egui::Context,
        image: &KittyImage,
        rect: Rect,
        clip: Rect,
        scale: f32,
    ) -> Option<TextureHandle> {
        if !rect.intersect(clip).is_positive() {
            return None;
        }
        let expected = (image.width as usize)
            .checked_mul(image.height as usize)?
            .checked_mul(4)?;
        if expected > MAX_BYTES {
            return None;
        }
        let key = Key::for_scale(image, scale, ctx.input(|i| i.max_texture_side))?;
        let (frame, data) = if let Some(playback) = &image.playback {
            let sample = playback.sample(std::time::Instant::now());
            if let Some(delay) = sample.next_in {
                ctx.request_repaint_after(delay);
            }
            (sample.index, sample.rgba)
        } else {
            (0, image.data.as_slice())
        };
        if expected != data.len() {
            return None;
        }
        if let Some(entry) = self.entries.get(&key).filter(|entry| entry.frame == frame) {
            return Some(entry.texture.clone());
        }
        let size = [key.width as usize, key.height as usize];
        let color_image = if (key.width, key.height) == (image.width, image.height) {
            ColorImage::from_rgba_unmultiplied(size, data)
        } else {
            let small = image::imageops::thumbnail(&Source(image, data), key.width, key.height);
            ColorImage::from_rgba_premultiplied(size, small.as_raw())
        };
        // One texture per scale, even for indefinitely looping animations.
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.frame = frame;
            entry.texture.set(color_image, egui::TextureOptions::LINEAR);
            return Some(entry.texture.clone());
        }
        while self.bytes + key.bytes() > MAX_BYTES || self.entries.len() >= MAX_ENTRIES {
            let (evicted, _) = self.entries.pop_lru()?;
            self.bytes -= evicted.bytes();
        }
        let texture = ctx.load_texture(
            format!(
                "kitty_{}_{}_{}x{}",
                image.id, key.revision, key.width, key.height
            ),
            color_image,
            egui::TextureOptions::LINEAR,
        );
        self.entries.put(
            key,
            Entry {
                frame,
                source: Arc::downgrade(&image.data),
                texture: texture.clone(),
            },
        );
        self.bytes += key.bytes();
        Some(texture)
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
}
