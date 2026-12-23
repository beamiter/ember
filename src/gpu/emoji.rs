//! Optional bitmap fallback for wide emoji missing from the primary font.
//! Font discovery runs during configuration. The first matching cache miss
//! reads the font through the same bounded file reader as the outline fonts.
use super::font_backend::{
    AtlasGlyphKey, CachedGlyph, DirtyRect, GlyphAtlas, GlyphRegion, GLYPH_PADDING,
};
use ab_glyph::{Font, FontVec, GlyphImageFormat};
use image::RgbaImage;
use std::{io::Cursor, path::PathBuf, sync::OnceLock};
use unicode_width::UnicodeWidthChar;

static PATH: OnceLock<PathBuf> = OnceLock::new();
static FACE: OnceLock<Option<FontVec>> = OnceLock::new();

pub fn register(path: PathBuf) {
    let _ = PATH.set(path);
}

fn emoji_presentation(ch: char) -> bool {
    ch.width() == Some(2) && jterm_engine::native_graphemes::prefers_emoji_font(ch, None, true)
}

pub(super) struct Bitmap {
    pixels: RgbaImage,
    x: f32,
    y: f32,
}

pub(super) fn raster(ch: char, metrics: (f32, f32, f32)) -> Option<Bitmap> {
    if !emoji_presentation(ch) {
        return None;
    }
    let path = PATH.get()?;
    let face = FACE
        .get_or_init(|| {
            let bytes = crate::font_file::read_font_file(path).ok()?;
            FontVec::try_from_vec(bytes).ok()
        })
        .as_ref()?;
    let id = face.glyph_id(ch);
    if id.0 == 0 {
        return None;
    }
    let image = face.glyph_raster_image2(id, metrics.2.ceil() as u16)?;
    if !matches!(image.format, GlyphImageFormat::Png) {
        return None;
    }
    Bitmap::decode(image.data, metrics)
}

impl Bitmap {
    fn decode(bytes: &[u8], (ascent, descent, advance): (f32, f32, f32)) -> Option<Self> {
        let width = 2.0 * advance;
        let height = ascent - descent;
        if bytes.len() > 1024 * 1024
            || !(1.0..=256.0).contains(&width)
            || !(1.0..=256.0).contains(&height)
        {
            return None;
        }
        let mut reader =
            image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Png);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(512);
        limits.max_image_height = Some(512);
        limits.max_alloc = Some(4 * 1024 * 1024);
        reader.limits(limits);
        let mut source = reader.decode().ok()?.into_rgba8();
        let ratio = (width / source.width() as f32).min(height / source.height() as f32);
        let w = (source.width() as f32 * ratio).round().max(1.0) as u32;
        let h = (source.height() as f32 * ratio).round().max(1.0) as u32;
        // Filter associated colors to avoid dark rims, then restore straight
        // RGBA for both the ordinary and dual-source fragment shaders.
        for pixel in source.pixels_mut() {
            let a = u16::from(pixel[3]);
            for c in &mut pixel.0[..3] {
                *c = ((u16::from(*c) * a + 127) / 255) as u8;
            }
        }
        let mut pixels =
            image::imageops::resize(&source, w, h, image::imageops::FilterType::Triangle);
        for pixel in pixels.pixels_mut() {
            if let Some(alpha) = std::num::NonZeroU16::new(u16::from(pixel[3])) {
                for c in &mut pixel.0[..3] {
                    *c = ((u16::from(*c) * 255 + alpha.get() / 2) / alpha).min(255) as u8;
                }
            }
        }
        Some(Self {
            pixels,
            x: (width - w as f32) / 2.0,
            y: (height - h as f32) / 2.0,
        })
    }

    pub(super) fn padded_size(&self) -> (u32, u32) {
        (
            self.pixels.width() + GLYPH_PADDING * 2,
            self.pixels.height() + GLYPH_PADDING * 2,
        )
    }

    pub(super) fn place(
        self,
        atlas: &mut GlyphAtlas,
        rect: DirtyRect,
        key: AtlasGlyphKey,
    ) -> GlyphRegion {
        let (w, h) = self.pixels.dimensions();
        let x = rect.x + GLYPH_PADDING;
        let y = rect.y + GLYPH_PADDING;
        for (row, pixels) in self
            .pixels
            .as_raw()
            .chunks_exact(w as usize * 4)
            .enumerate()
        {
            let start = (((y + row as u32) * atlas.size + x) * 4) as usize;
            atlas.bitmap[start..start + pixels.len()].copy_from_slice(pixels);
        }
        atlas.dirty_rects.push(rect);
        let size = atlas.size as f32;
        let region = GlyphRegion {
            u0: x as f32 / size,
            v0: y as f32 / size,
            u1: (x + w) as f32 / size,
            v1: (y + h) as f32 / size,
            width_px: w as f32,
            height_px: h as f32,
            bearing_x: self.x,
            bearing_y: self.y,
        };
        debug_assert!(!key.ch.is_ascii());
        atlas.unicode_cache.put(
            key,
            CachedGlyph {
                region,
                intrinsic_color: true,
            },
        );
        region
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_symbols_digits_and_cjk_keep_their_own_fonts() {
        for ch in ['A', '1', '↔', '⚠', '中', '\u{fe0f}'] {
            assert!(!emoji_presentation(ch));
        }
        for ch in ['🧪', '😀', '💌', '✅'] {
            assert!(emoji_presentation(ch));
        }
    }

    #[test]
    fn filters_in_associated_color_and_rejects_bad_strikes() {
        let metrics = (1.0, 0.0, 0.5);
        let data = image::RgbaImage::from_raw(2, 1, vec![255, 0, 0, 255, 0, 0, 255, 0]).unwrap();
        let mut bytes = Cursor::new(Vec::new());
        data.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
        let png = bytes.into_inner();
        let bitmap = Bitmap::decode(&png, metrics).unwrap();
        assert_eq!(
            bitmap.padded_size(),
            (1 + GLYPH_PADDING * 2, 1 + GLYPH_PADDING * 2)
        );
        let p = bitmap.pixels.get_pixel(0, 0);
        assert!(p[0] > 250 && p[1] == 0 && p[2] == 0 && (126..=129).contains(&p[3]));
        assert!(Bitmap::decode(&png[..8], metrics).is_none());
        assert!(Bitmap::decode(&png, (f32::NAN, 0., 1.)).is_none());
        assert!(Bitmap::decode(&png, (25., 0., 512.)).is_none());
    }
}
