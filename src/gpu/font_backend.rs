use lru::LruCache;
use std::collections::HashMap;
use std::num::NonZeroUsize;

/// UV region of a rasterized glyph inside the atlas texture.
#[derive(Clone, Copy, Debug)]
pub struct GlyphRegion {
    pub u0: f32,
    pub v0: f32,
    pub u1: f32,
    pub v1: f32,
    pub width_px: f32,
    pub height_px: f32,
    pub bearing_x: f32,
    pub bearing_y: f32,
}

/// Dirty rectangle region (pixel coordinates) for incremental texture upload.
#[derive(Clone, Copy, Debug)]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl DirtyRect {
    pub fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// Key for the glyph cache: character + style + subpixel position.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct AtlasGlyphKey {
    pub ch: char,
    pub bold: bool,
    /// Subpixel horizontal offset: 0 = 0.0px, 1 = 0.25px, 2 = 0.5px, 3 = 0.75px
    pub subpixel_offset: u8,
}

/// Check if character is CJK or other wide script that shouldn't use subpixel binning.
fn is_cjk_or_wide(ch: char) -> bool {
    matches!(ch as u32,
        0x2E80..=0x2EFF |     // CJK Radicals Supplement
        0x3000..=0x303F |     // CJK Symbols and Punctuation
        0x3040..=0x309F |     // Hiragana
        0x30A0..=0x30FF |     // Katakana
        0x3100..=0x312F |     // Bopomofo
        0x3130..=0x318F |     // Hangul Compatibility Jamo
        0x3190..=0x319F |     // Kanbun
        0x31A0..=0x31BF |     // Bopomofo Extended
        0x31C0..=0x31EF |     // CJK Strokes
        0x31F0..=0x31FF |     // Katakana Phonetic Extensions
        0x3200..=0x32FF |     // Enclosed CJK Letters and Months
        0x3300..=0x33FF |     // CJK Compatibility
        0x4E00..=0x9FFF |     // CJK Unified Ideographs
        0xF900..=0xFAFF |     // CJK Compatibility Ideographs
        0x20000..=0x2A6DF    // CJK Unified Ideographs Extension B+
    )
}

impl AtlasGlyphKey {
    pub(super) fn new(ch: char, bold: bool, subpixel_offset: u8) -> Self {
        Self {
            ch,
            bold,
            subpixel_offset: if is_cjk_or_wide(ch) {
                0
            } else {
                subpixel_offset
            },
        }
    }
}

pub(super) fn subpixel_shift(bin: u8) -> f32 {
    match bin {
        1 => 0.25,
        2 => 0.5,
        3 => 0.75,
        _ => 0.0,
    }
}

pub(super) fn prepopulate_ascii(backend: &mut impl FontBackend, bins: u8) {
    for bold in [false, true] {
        for ch in ' '..='~' {
            for bin in 0..bins {
                backend.get_or_rasterize(ch, bold, bin);
            }
        }
    }
}

/// Pixel format belongs to the cached bitmap. Keep it out of the public
/// geometry type so existing backends can keep returning ordinary coverage.
#[derive(Clone, Copy)]
pub(super) struct CachedGlyph {
    pub region: GlyphRegion,
    pub intrinsic_color: bool,
}

/// Both rasterizers use the same square RGBA atlas and shelf allocator.
/// Backend-specific shaping caches and compaction policies stay with the fonts.
pub(super) struct GlyphAtlas {
    pub(super) bitmap: Vec<u8>,
    pub(super) size: u32,
    shelf_x: u32,
    shelf_y: u32,
    shelf_height: u32,
    pub(super) ascii_cache: HashMap<AtlasGlyphKey, GlyphRegion>,
    pub(super) unicode_cache: LruCache<AtlasGlyphKey, CachedGlyph>,
    pub(super) generation: u64,
    pub(super) dirty_rects: Vec<DirtyRect>,
    needs_full_upload: bool,
    pub(super) needs_rebind: bool,
}

impl GlyphAtlas {
    fn new(size: u32) -> Self {
        Self {
            bitmap: vec![0; (size * size * 4) as usize],
            size,
            shelf_x: 0,
            shelf_y: 0,
            shelf_height: 0,
            ascii_cache: HashMap::with_capacity(1024),
            unicode_cache: LruCache::new(NonZeroUsize::new(8192).unwrap()),
            generation: 0,
            dirty_rects: Vec::new(),
            needs_full_upload: false,
            needs_rebind: false,
        }
    }

    pub(super) fn create(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> (Self, wgpu::Texture, wgpu::TextureView, wgpu::Sampler) {
        let atlas = Self::new(INITIAL_ATLAS_SIZE);
        let (texture, view, sampler) = create_gpu_resources(device, atlas.size, atlas.size);
        upload_bitmap(queue, &texture, &atlas.bitmap, atlas.size, atlas.size);
        (atlas, texture, view, sampler)
    }

    #[inline]
    pub(super) fn cached(&mut self, key: &AtlasGlyphKey) -> Option<GlyphRegion> {
        if key.ch.is_ascii() {
            self.ascii_cache.get(key).copied()
        } else {
            self.unicode_cache.get(key).map(|glyph| glyph.region)
        }
    }

    pub(super) fn cache_insert(&mut self, key: AtlasGlyphKey, region: GlyphRegion) {
        if key.ch.is_ascii() {
            self.ascii_cache.insert(key, region);
        } else {
            self.unicode_cache.put(
                key,
                CachedGlyph {
                    region,
                    intrinsic_color: false,
                },
            );
        }
    }

    pub(super) fn intrinsic_color(&self, key: &AtlasGlyphKey) -> bool {
        self.unicode_cache
            .peek(key)
            .is_some_and(|glyph| glyph.intrinsic_color)
    }

    /// Reserve a padded region. A failed placement leaves the shelf intact.
    pub(super) fn allocate(&mut self, w: u32, h: u32) -> Option<DirtyRect> {
        if self.shelf_x + w > self.size || self.shelf_y + h.max(self.shelf_height) > self.size {
            let next_y = self.shelf_y + self.shelf_height;
            if w > self.size || next_y + h > self.size {
                return None;
            }
            self.shelf_x = 0;
            self.shelf_y = next_y;
            self.shelf_height = 0;
        }
        let rect = DirtyRect::new(self.shelf_x, self.shelf_y, w, h);
        self.shelf_x += w;
        self.shelf_height = self.shelf_height.max(h);
        Some(rect)
    }

    /// Return the old pixels so a backend can repack its live entries.
    pub(super) fn clear(&mut self, size: u32) -> Vec<u8> {
        self.generation = self.generation.wrapping_add(1);
        self.ascii_cache.clear();
        self.unicode_cache.clear();
        self.dirty_rects.clear();
        self.needs_full_upload = false;
        self.shelf_x = 0;
        self.shelf_y = 0;
        self.shelf_height = 0;
        self.size = size;
        std::mem::replace(&mut self.bitmap, vec![0; (size * size * 4) as usize])
    }

    pub(super) fn reset(
        &mut self,
        device: &wgpu::Device,
    ) -> (wgpu::Texture, wgpu::TextureView, wgpu::Sampler) {
        self.clear(INITIAL_ATLAS_SIZE);
        self.needs_rebind = true;
        create_gpu_resources(device, self.size, self.size)
    }

    pub(super) fn mark_full_upload(&mut self) {
        self.needs_full_upload = true;
        self.dirty_rects.clear();
    }

    /// Grow without relocating glyphs. Rescale every cached UV, including
    /// any glyph-ID entries held by a shaping backend.
    pub(super) fn grow<'a>(&mut self, extra: impl Iterator<Item = &'a mut GlyphRegion>) -> bool {
        let new_size = self.size * 2;
        if new_size > MAX_ATLAS_SIZE {
            return false;
        }
        let mut bitmap = vec![0; (new_size * new_size * 4) as usize];
        let stride = (self.size * 4) as usize;
        for (src, dst) in self
            .bitmap
            .chunks_exact(stride)
            .zip(bitmap.chunks_exact_mut(stride * 2))
        {
            dst[..stride].copy_from_slice(src);
        }

        let scale = self.size as f32 / new_size as f32;
        let rescale = |region: &mut GlyphRegion| {
            region.u0 *= scale;
            region.u1 *= scale;
            region.v0 *= scale;
            region.v1 *= scale;
        };
        self.ascii_cache.values_mut().for_each(rescale);
        for (_, glyph) in self.unicode_cache.iter_mut() {
            rescale(&mut glyph.region);
        }
        extra.for_each(rescale);
        self.bitmap = bitmap;
        self.size = new_size;
        self.generation = self.generation.wrapping_add(1);
        self.mark_full_upload();
        true
    }

    pub(super) fn ensure_uploaded(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        texture: &mut wgpu::Texture,
        view: &mut wgpu::TextureView,
        sampler: &mut wgpu::Sampler,
    ) {
        let tex_size = texture.size();
        if tex_size.width != self.size || tex_size.height != self.size {
            (*texture, *view, *sampler) = create_gpu_resources(device, self.size, self.size);
            // The CPU dimensions already changed in grow(). Signal replacement
            // here so callers always rebuild bindings for the new texture.
            self.needs_rebind = true;
            self.needs_full_upload = true;
        }
        if self.needs_full_upload {
            upload_bitmap(queue, texture, &self.bitmap, self.size, self.size);
            self.needs_full_upload = false;
        } else {
            for &rect in &self.dirty_rects {
                upload_region(queue, texture, &self.bitmap, self.size, self.size, rect);
            }
        }
        self.dirty_rects.clear();
    }
}

/// A shaped glyph from HarfRust, ready for rendering.
#[derive(Clone, Debug)]
pub struct ShapedGlyph {
    pub cluster: u32,
    // Advance/offset metrics from shaping. Retained as part of the shaping API;
    // the current monospace cluster→column placement does not consume them.
    #[allow(dead_code)]
    pub x_advance: f32,
    #[allow(dead_code)]
    pub x_offset: f32,
    #[allow(dead_code)]
    pub y_offset: f32,
    pub region: GlyphRegion,
}

pub trait FontBackend: Send + Sync {
    fn get_or_rasterize(&mut self, ch: char, bold: bool, subpixel_offset: u8) -> GlyphRegion;
    /// True for cached, full-color bitmaps which should bypass text tinting.
    /// Call after rasterization with the same cache key.
    fn has_intrinsic_color(&self, _ch: char, _bold: bool, _subpixel_offset: u8) -> bool {
        false
    }
    fn reset(&mut self, device: &wgpu::Device, queue: &wgpu::Queue);
    /// Re-target the atlas to a new pixel size, keeping the already-parsed
    /// fonts. Interactive zoom calls this instead of rebuilding the backend,
    /// which would re-resolve and re-read font files from disk.
    fn set_font_size_px(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, font_size_px: f32);
    fn font_metrics(&self) -> (f32, f32, f32);
    fn ensure_uploaded(&mut self, device: &wgpu::Device, queue: &wgpu::Queue);
    #[allow(dead_code)]
    fn backend_name(&self) -> &'static str;
    fn gpu_resources(&self) -> (&wgpu::TextureView, &wgpu::Sampler);
    fn atlas_dimensions(&self) -> (u32, u32);
    /// Changes whenever cached glyph UVs may have moved or been invalidated.
    fn content_generation(&self) -> u64 {
        0
    }
    fn take_needs_rebind(&mut self) -> bool;

    fn shape_run(
        &mut self,
        text: &str,
        bold: bool,
        subpixel_offset: u8,
    ) -> std::sync::Arc<Vec<ShapedGlyph>> {
        let mut glyphs = Vec::new();
        for (byte_idx, ch) in text.char_indices() {
            let region = self.get_or_rasterize(ch, bold, subpixel_offset);
            glyphs.push(ShapedGlyph {
                cluster: byte_idx as u32,
                x_advance: region.width_px,
                x_offset: 0.0,
                y_offset: 0.0,
                region,
            });
        }
        std::sync::Arc::new(glyphs)
    }

    fn supports_shaping(&self) -> bool {
        false
    }
}

pub const GLYPH_PADDING: u32 = 2;
pub const INITIAL_ATLAS_SIZE: u32 = 1024;
pub const MAX_ATLAS_SIZE: u32 = 4096;

pub fn create_gpu_resources(
    device: &wgpu::Device,
    width: u32,
    height: u32,
) -> (wgpu::Texture, wgpu::TextureView, wgpu::Sampler) {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("glyph_atlas"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });

    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("glyph_atlas_sampler"),
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    });

    (texture, view, sampler)
}

pub fn upload_bitmap(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    bitmap: &[u8],
    width: u32,
    height: u32,
) {
    upload_region(
        queue,
        texture,
        bitmap,
        width,
        height,
        DirtyRect::new(0, 0, width, height),
    );
}

fn upload_region(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    bitmap: &[u8],
    width: u32,
    height: u32,
    rect: DirtyRect,
) {
    let w = rect.width.min(width.saturating_sub(rect.x));
    let h = rect.height.min(height.saturating_sub(rect.y));
    if w == 0 || h == 0 {
        return;
    }
    // Queue::write_texture accepts the original row stride. Borrow the
    // rectangle directly instead of allocating and packing a copy per glyph.
    let stride = width as usize * 4;
    let start = rect.y as usize * stride + rect.x as usize * 4;
    let end = start + (h - 1) as usize * stride + w as usize * 4;
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d {
                x: rect.x,
                y: rect.y,
                z: 0,
            },
            aspect: wgpu::TextureAspect::All,
        },
        &bitmap[start..end],
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 4),
            rows_per_image: Some(h),
        },
        wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
    );
}

pub fn empty_glyph_region() -> GlyphRegion {
    GlyphRegion {
        u0: 0.0,
        v0: 0.0,
        u1: 0.0,
        v1: 0.0,
        width_px: 0.0,
        height_px: 0.0,
        bearing_x: 0.0,
        bearing_y: 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shelves_fit_exact_edges_without_moving_on_failed_reservations() {
        let mut atlas = GlyphAtlas::new(8);
        let first = atlas.allocate(5, 2).unwrap();
        assert_eq!((first.x, first.y), (0, 0));
        assert!(atlas.allocate(9, 1).is_none());
        let next = atlas.allocate(3, 5).unwrap();
        assert_eq!((next.x, next.y), (5, 0));
        assert!(atlas.allocate(2, 4).is_none());
        let last = atlas.allocate(8, 3).unwrap();
        assert_eq!((last.x, last.y), (0, 5));
        assert!(atlas.allocate(1, 1).is_none());
    }

    #[test]
    fn growth_preserves_rgba_rows_and_rescales_all_cached_regions() {
        let mut atlas = GlyphAtlas::new(2);
        atlas
            .bitmap
            .copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
        let original = atlas.bitmap.clone();
        let rect = atlas.allocate(2, 2).unwrap();
        atlas.dirty_rects.push(rect);
        let ascii = AtlasGlyphKey::new('A', false, 2);
        let wide = AtlasGlyphKey::new('界', true, 3);
        assert_eq!((ascii.subpixel_offset, wide.subpixel_offset), (2, 0));
        let mut shaped = GlyphRegion {
            u0: 0.5,
            v0: 0.25,
            u1: 1.0,
            v1: 0.75,
            width_px: 1.0,
            ..empty_glyph_region()
        };
        atlas.cache_insert(ascii, shaped);
        atlas.cache_insert(wide, shaped);
        let emoji = AtlasGlyphKey::new('😀', false, 0);
        atlas.unicode_cache.put(
            emoji,
            CachedGlyph {
                region: shaped,
                intrinsic_color: true,
            },
        );
        assert!(atlas.grow(std::iter::once(&mut shaped)));
        assert_eq!((atlas.size, atlas.generation), (4, 1));
        assert!(atlas.intrinsic_color(&emoji));
        assert!(!atlas.intrinsic_color(&wide));
        assert_eq!(&atlas.bitmap[..8], &original[..8]);
        assert_eq!(&atlas.bitmap[16..24], &original[8..]);
        assert!(atlas.bitmap[8..16]
            .iter()
            .chain(&atlas.bitmap[24..])
            .all(|b| *b == 0));
        assert!(atlas.needs_full_upload && atlas.dirty_rects.is_empty());
        for region in [
            atlas.cached(&ascii).unwrap(),
            atlas.cached(&wide).unwrap(),
            atlas.cached(&emoji).unwrap(),
            shaped,
        ] {
            assert_eq!(
                [region.u0, region.v0, region.u1, region.v1],
                [0.25, 0.125, 0.5, 0.375]
            );
            assert_eq!(region.width_px, 1.0);
        }
        let next = atlas.allocate(2, 2).unwrap();
        assert_eq!((next.x, next.y), (2, 0));

        atlas.dirty_rects.push(next);
        atlas.clear(2);
        assert_eq!((atlas.size, atlas.generation), (2, 2));
        assert!(!atlas.intrinsic_color(&emoji));
        assert!(atlas.cached(&ascii).is_none() && atlas.cached(&wide).is_none());
        assert!(!atlas.needs_full_upload && atlas.dirty_rects.is_empty());
        let first = atlas.allocate(2, 2).unwrap();
        assert_eq!((first.x, first.y), (0, 0));
    }
}
