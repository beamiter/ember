use super::font_backend::{
    empty_glyph_region, prepopulate_ascii, subpixel_shift, AtlasGlyphKey, CachedGlyph, DirtyRect,
    FontBackend, GlyphAtlas, GlyphRegion, GLYPH_PADDING,
};
use ab_glyph::{point, Font, FontVec, GlyphId, PxScale, ScaleFont};
use std::sync::Arc;

pub struct AbGlyphAtlas {
    font_regular: FontVec,
    font_bold: Option<FontVec>,
    fallback_fonts: Vec<FontVec>,
    font_size_px: f32,
    font_weight: f32,
    atlas: GlyphAtlas,
    pub texture: wgpu::Texture,
    pub view: wgpu::TextureView,
    pub sampler: wgpu::Sampler,
}

impl AbGlyphAtlas {
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        font_data_regular: &[u8],
        font_data_bold: Option<&[u8]>,
        fallback_font_data: &[Arc<eframe::egui::FontData>],
        font_size_px: f32,
        font_weight: f32,
    ) -> Self {
        let font_regular =
            FontVec::try_from_vec(font_data_regular.to_vec()).expect("failed to load regular font");
        let font_bold = font_data_bold
            .map(|data| FontVec::try_from_vec(data.to_vec()).expect("failed to load bold font"));
        let fallback_fonts: Vec<FontVec> = fallback_font_data
            .iter()
            .filter_map(|data| FontVec::try_from_vec(data.font.to_vec()).ok())
            .collect();

        let (atlas, texture, view, sampler) = GlyphAtlas::create(device, queue);

        let mut atlas = AbGlyphAtlas {
            font_regular,
            font_bold,
            fallback_fonts,
            font_size_px,
            font_weight,
            atlas,
            texture,
            view,
            sampler,
        };

        prepopulate_ascii(&mut atlas, 4);
        atlas
    }

    /// Grow as often as needed before attempting to reclaim evicted entries.
    fn ensure_space(&mut self, w: u32, h: u32) -> Option<DirtyRect> {
        loop {
            if let Some(rect) = self.atlas.allocate(w, h) {
                return Some(rect);
            }
            if !self.atlas.grow(std::iter::empty()) {
                self.compact();
                return self.atlas.allocate(w, h);
            }
        }
    }

    /// 重新打包所有存活字形(ASCII 永久缓存 + Unicode LRU),回收被 LRU 淘汰
    /// 字形遗留、却永不归还的货架死空间。仅在 grow 到上限后调用。
    fn compact(&mut self) {
        let ascii_entries: Vec<(AtlasGlyphKey, GlyphRegion)> = self
            .atlas
            .ascii_cache
            .iter()
            .map(|(k, v)| (*k, *v))
            .collect();
        // LruCache::iter 从最近到最旧;反转后按最旧→最新重插,保持 LRU 顺序。
        let mut unicode_entries: Vec<(AtlasGlyphKey, CachedGlyph)> = self
            .atlas
            .unicode_cache
            .iter()
            .map(|(k, v)| (*k, *v))
            .collect();
        unicode_entries.reverse();

        let old_size = self.atlas.size;
        let old_bitmap = self.atlas.clear(old_size);

        for (key, region) in ascii_entries {
            self.replace_glyph(&old_bitmap, old_size, key, region, false);
        }
        for (key, glyph) in unicode_entries {
            self.replace_glyph(
                &old_bitmap,
                old_size,
                key,
                glyph.region,
                glyph.intrinsic_color,
            );
        }

        self.atlas.mark_full_upload();
    }

    /// 在重打包过程中,将单个存活字形的像素从旧位图复制到新货架,并更新 UV。
    fn replace_glyph(
        &mut self,
        old_bitmap: &[u8],
        old_size: u32,
        key: AtlasGlyphKey,
        region: GlyphRegion,
        intrinsic_color: bool,
    ) {
        let glyph_w = region.width_px.round() as u32;
        let glyph_h = region.height_px.round() as u32;
        // 不占用货架的字形(空字形 / 无轮廓的 advance 记录,UV 全为 0):原样保留。
        if glyph_w == 0 || glyph_h == 0 || region.u1 <= region.u0 {
            self.atlas.cache_insert(key, region);
            return;
        }

        let src_x = (region.u0 * old_size as f32).round() as u32;
        let src_y = (region.v0 * old_size as f32).round() as u32;

        let padded_w = glyph_w + GLYPH_PADDING * 2;
        let padded_h = glyph_h + GLYPH_PADDING * 2;
        let Some(rect) = self.atlas.allocate(padded_w, padded_h) else {
            // 重打包后仍放不下:丢弃该字形(下次用到会重新光栅化)。
            self.atlas.cache_insert(key, empty_glyph_region());
            return;
        };

        let dst_x = rect.x + GLYPH_PADDING;
        let dst_y = rect.y + GLYPH_PADDING;

        for row in 0..glyph_h {
            let src_start = (((src_y + row) * old_size + src_x) * 4) as usize;
            let dst_start = (((dst_y + row) * self.atlas.size + dst_x) * 4) as usize;
            let len = (glyph_w * 4) as usize;
            if src_start + len <= old_bitmap.len() && dst_start + len <= self.atlas.bitmap.len() {
                self.atlas.bitmap[dst_start..dst_start + len]
                    .copy_from_slice(&old_bitmap[src_start..src_start + len]);
            }
        }

        let new_region = GlyphRegion {
            u0: dst_x as f32 / self.atlas.size as f32,
            v0: dst_y as f32 / self.atlas.size as f32,
            u1: (dst_x + glyph_w) as f32 / self.atlas.size as f32,
            v1: (dst_y + glyph_h) as f32 / self.atlas.size as f32,
            ..region
        };
        if intrinsic_color {
            self.atlas.unicode_cache.put(
                key,
                CachedGlyph {
                    region: new_region,
                    intrinsic_color,
                },
            );
        } else {
            self.atlas.cache_insert(key, new_region);
        }
    }
}

impl FontBackend for AbGlyphAtlas {
    fn get_or_rasterize(&mut self, ch: char, bold: bool, subpixel_offset: u8) -> GlyphRegion {
        let key = AtlasGlyphKey::new(ch, bold, subpixel_offset);
        if let Some(region) = self.atlas.cached(&key) {
            return region;
        }

        let font = if bold {
            self.font_bold.as_ref().unwrap_or(&self.font_regular)
        } else {
            &self.font_regular
        };

        let scale = PxScale::from(self.font_size_px);
        let scaled_font = font.as_scaled(scale);

        let glyph_id = font.glyph_id(ch);
        if glyph_id.0 == 0 {
            if let Some(bitmap) = super::emoji::raster(ch, self.font_metrics()) {
                let (w, h) = bitmap.padded_size();
                let Some(rect) = self.ensure_space(w, h) else {
                    return empty_glyph_region();
                };
                return bitmap.place(&mut self.atlas, rect, key);
            }
        }
        let (glyph_id, used_font): (GlyphId, &FontVec) = if glyph_id.0 == 0 && bold {
            let fallback_id = self.font_regular.glyph_id(ch);
            if fallback_id.0 != 0 {
                (fallback_id, &self.font_regular)
            } else {
                let mut found = None;
                for fb in &self.fallback_fonts {
                    let fb_id = fb.glyph_id(ch);
                    if fb_id.0 != 0 {
                        found = Some((fb_id, fb as &FontVec));
                        break;
                    }
                }
                found.unwrap_or((fallback_id, &self.font_regular))
            }
        } else if glyph_id.0 == 0 {
            let mut found = None;
            for fb in &self.fallback_fonts {
                let fb_id = fb.glyph_id(ch);
                if fb_id.0 != 0 {
                    found = Some((fb_id, fb as &FontVec));
                    break;
                }
            }
            found.unwrap_or((glyph_id, font))
        } else {
            (glyph_id, font)
        };

        let primary_ascent = self.font_regular.as_scaled(scale).ascent();
        let glyph = glyph_id.with_scale_and_position(scale, point(0.0, primary_ascent));

        if let Some(outlined) = used_font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            let glyph_w = (bounds.max.x - bounds.min.x).ceil() as u32;
            let glyph_h = (bounds.max.y - bounds.min.y).ceil() as u32;

            if glyph_w == 0 || glyph_h == 0 {
                let region = empty_glyph_region();
                self.atlas.cache_insert(key, region);
                return region;
            }

            let padded_w = glyph_w + GLYPH_PADDING * 2;
            let padded_h = glyph_h + GLYPH_PADDING * 2;

            let Some(rect) = self.ensure_space(padded_w, padded_h) else {
                let region = empty_glyph_region();
                self.atlas.cache_insert(key, region);
                return region;
            };

            let bx = rect.x + GLYPH_PADDING;
            let by = rect.y + GLYPH_PADDING;
            let weight_boost = if bold { 1.0 } else { self.font_weight };
            outlined.draw(|x, y, alpha| {
                let px = bx + x;
                let py = by + y;
                if px < self.atlas.size && py < self.atlas.size {
                    // The fragment shader reads coverage from the RGB channels;
                    // store raw (unboosted-curve) coverage there like the
                    // fontdue backend does.
                    let boosted_alpha = (alpha * weight_boost).min(1.0);
                    let a8 = (boosted_alpha * 255.0 + 0.5) as u8;
                    let pixel = [a8, a8, a8, a8];
                    let dst_idx = ((py * self.atlas.size + px) * 4) as usize;
                    self.atlas.bitmap[dst_idx..dst_idx + 4].copy_from_slice(&pixel);
                }
            });

            // Record dirty rectangle (with padding)
            self.atlas.dirty_rects.push(rect);

            // Apply subpixel offset to bearing_x: 0 → 0.0px, 1 → 0.25px, 2 → 0.5px, 3 → 0.75px
            let subpixel_shift = subpixel_shift(subpixel_offset);

            let region = GlyphRegion {
                u0: bx as f32 / self.atlas.size as f32,
                v0: by as f32 / self.atlas.size as f32,
                u1: (bx + glyph_w) as f32 / self.atlas.size as f32,
                v1: (by + glyph_h) as f32 / self.atlas.size as f32,
                width_px: glyph_w as f32,
                height_px: glyph_h as f32,
                bearing_x: bounds.min.x + subpixel_shift,
                bearing_y: bounds.min.y,
            };
            self.atlas.cache_insert(key, region);
            region
        } else {
            let h_advance = scaled_font.h_advance(glyph_id);
            let subpixel_shift = subpixel_shift(key.subpixel_offset);
            let region = GlyphRegion {
                u0: 0.0,
                v0: 0.0,
                u1: 0.0,
                v1: 0.0,
                width_px: h_advance,
                height_px: 0.0,
                bearing_x: subpixel_shift,
                bearing_y: 0.0,
            };
            self.atlas.cache_insert(key, region);
            region
        }
    }

    fn reset(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
        (self.texture, self.view, self.sampler) = self.atlas.reset(device);

        prepopulate_ascii(self, 4);
        self.ensure_uploaded(device, queue);
    }

    fn set_font_size_px(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, font_size_px: f32) {
        if (self.font_size_px - font_size_px).abs() < 0.01 {
            return;
        }
        self.font_size_px = font_size_px;
        self.reset(device, queue);
    }

    fn font_metrics(&self) -> (f32, f32, f32) {
        let scale = PxScale::from(self.font_size_px);
        let scaled = self.font_regular.as_scaled(scale);
        let ascent = scaled.ascent();
        let descent = scaled.descent();
        let advance = scaled.h_advance(self.font_regular.glyph_id('0'));
        (ascent, descent, advance)
    }

    fn ensure_uploaded(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
        self.atlas.ensure_uploaded(
            device,
            queue,
            &mut self.texture,
            &mut self.view,
            &mut self.sampler,
        );
    }

    fn has_intrinsic_color(&self, ch: char, bold: bool, subpixel_offset: u8) -> bool {
        self.atlas
            .intrinsic_color(&AtlasGlyphKey::new(ch, bold, subpixel_offset))
    }

    fn backend_name(&self) -> &'static str {
        "ab_glyph"
    }

    fn gpu_resources(&self) -> (&wgpu::TextureView, &wgpu::Sampler) {
        (&self.view, &self.sampler)
    }

    fn atlas_dimensions(&self) -> (u32, u32) {
        (self.atlas.size, self.atlas.size)
    }

    fn content_generation(&self) -> u64 {
        self.atlas.generation
    }

    fn take_needs_rebind(&mut self) -> bool {
        std::mem::take(&mut self.atlas.needs_rebind)
    }
}
