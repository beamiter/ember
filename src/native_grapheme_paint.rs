//! Pango cluster rasterization for the Linux terminal renderer.
//! Egui draws the shaped textures through its configured Glow or WGPU backend.
use egui::{Color32, Context, Painter, Rect, TextureHandle};
use jterm_engine::retained_bytes::{RetainedBytes, RetainedBytesBudget};
use std::{
    collections::VecDeque,
    sync::{Arc, LazyLock},
};

pub(crate) static CLUSTER_TEXTURE_CACHE_BUDGET: LazyLock<Arc<RetainedBytesBudget>> =
    LazyLock::new(|| Arc::new(RetainedBytesBudget::new(32 * 1024 * 1024)));

#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct Report {
    pub glyphs: usize,
    pub ink_pixels: usize,
    pub width: usize,
    pub height: usize,
}
pub(crate) struct Raster {
    pub rgba: Vec<u8>,
    #[cfg(test)]
    pub report: Report,
}
pub(crate) fn raster(
    text: &str,
    family: &str,
    font_px: f64,
    bold: bool,
    italic: bool,
    fg: Color32,
    size: (usize, usize),
) -> Option<Raster> {
    let (width, height) = size;
    if text.len() > 64
        || family.len() > 256
        || width == 0
        || height == 0
        || width > 256
        || height > 128
        || !font_px.is_finite()
        || font_px <= 0.0
    {
        return None;
    }
    let mut surface =
        cairo::ImageSurface::create(cairo::Format::ARgb32, width as i32, height as i32).ok()?;
    let context = cairo::Context::new(&surface).ok()?;
    let layout = pangocairo::functions::create_layout(&context);
    let mut font = pango::FontDescription::new();
    font.set_family(family);
    font.set_absolute_size(font_px * f64::from(pango::SCALE));
    font.set_weight(if bold {
        pango::Weight::Bold
    } else {
        pango::Weight::Normal
    });
    font.set_style(if italic {
        pango::Style::Italic
    } else {
        pango::Style::Normal
    });
    layout.set_font_description(Some(&font));
    layout.set_single_paragraph_mode(true);
    layout.set_text(text);
    #[cfg(test)]
    let glyphs = {
        let mut glyphs = 0;
        let mut runs = layout.iter();
        loop {
            if let Some(run) = runs.run_readonly() {
                glyphs += run.glyph_string().num_glyphs() as usize;
            }
            if !runs.next_run() {
                break;
            }
        }
        glyphs
    };
    let (_, logical) = layout.pixel_extents();
    let [red, green, blue, _] = fg.to_srgba_unmultiplied();
    context.set_source_rgba(
        f64::from(red) / 255.0,
        f64::from(green) / 255.0,
        f64::from(blue) / 255.0,
        1.0,
    );
    context.move_to(
        (width as f64 - f64::from(logical.width())) / 2.0 - f64::from(logical.x()),
        (height as f64 - f64::from(logical.height())) / 2.0 - f64::from(logical.y()),
    );
    pangocairo::functions::show_layout(&context, &layout);
    drop(layout);
    drop(context);
    surface.flush();
    let stride = surface.stride() as usize;
    let data = surface.data().ok()?;
    let mut rgba = vec![0; width * height * 4];
    #[cfg(test)]
    let mut ink = 0;
    for y in 0..height {
        for x in 0..width {
            let src = &data[y * stride + x * 4..][..4];
            let dst = &mut rgba[(y * width + x) * 4..][..4];
            // Cairo native-endian ARGB32 is premultiplied. Egui accepts that same
            // alpha convention; preserve intrinsic color-emoji channels.
            #[cfg(target_endian = "little")]
            let pixel = [src[2], src[1], src[0], src[3]];
            #[cfg(target_endian = "big")]
            let pixel = [src[1], src[2], src[3], src[0]];
            for i in 0..4 {
                dst[i] = ((u16::from(pixel[i]) * u16::from(fg.a()) + 127) / 255) as u8;
            }
            #[cfg(test)]
            if dst[3] != 0 {
                ink += 1;
            }
        }
    }
    Some(Raster {
        rgba,
        #[cfg(test)]
        report: Report {
            glyphs,
            ink_pixels: ink,
            width,
            height,
        },
    })
}
struct Entry {
    text: String,
    family: String,
    font: u64,
    bold: bool,
    italic: bool,
    fg: Color32,
    size: (usize, usize),
    texture: TextureHandle,
    #[cfg(test)]
    report: Report,
    _lease: RetainedBytes,
}
#[derive(Default)]
pub(crate) struct Cache {
    context: Option<Context>,
    entries: VecDeque<Entry>,
}
impl Cache {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn paint(
        &mut self,
        ctx: &Context,
        painter: &Painter,
        text: &str,
        family: &str,
        font: f32,
        bold: bool,
        italic: bool,
        fg: Color32,
        rect: Rect,
    ) -> bool {
        if self.context.as_ref() != Some(ctx) {
            self.entries.clear();
            self.context = Some(ctx.clone());
        }
        let ppp = ctx.pixels_per_point();
        let size = (
            (rect.width() * ppp).round() as usize,
            (rect.height() * ppp).round() as usize,
        );
        let px = f64::from(font * ppp);
        let hit = self.entries.iter().position(|e| {
            e.text == text
                && e.family == family
                && e.font == px.to_bits()
                && e.bold == bold
                && e.italic == italic
                && e.fg == fg
                && e.size == size
        });
        let entry = if let Some(index) = hit {
            self.entries.remove(index).unwrap()
        } else {
            let Some(bitmap) = raster(text, family, px, bold, italic, fg, size) else {
                return false;
            };
            let charge = bitmap.rgba.len().saturating_mul(2) + text.len() + family.len() + 256;
            while self.entries.len() >= 128
                || self
                    .entries
                    .iter()
                    .map(|e| e.size.0 * e.size.1 * 8 + 256 + e.text.len() + e.family.len())
                    .sum::<usize>()
                    .saturating_add(charge)
                    > 8 * 1024 * 1024
            {
                if self.entries.pop_front().is_none() {
                    return false;
                }
            }
            let Some(lease) = CLUSTER_TEXTURE_CACHE_BUDGET.reserve(charge) else {
                return false;
            };
            let image = egui::ColorImage::from_rgba_premultiplied([size.0, size.1], &bitmap.rgba);
            let texture =
                ctx.load_texture("native-rich-cluster", image, egui::TextureOptions::LINEAR);
            Entry {
                text: text.into(),
                family: family.into(),
                font: px.to_bits(),
                bold,
                italic,
                fg,
                size,
                texture,
                #[cfg(test)]
                report: bitmap.report,
                _lease: lease,
            }
        };
        painter.image(
            entry.texture.id(),
            rect,
            Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        self.entries.push_back(entry);
        true
    }
    #[cfg(test)]
    pub(crate) fn report(&self, text: &str) -> Option<&Report> {
        self.entries
            .iter()
            .find(|e| e.text == text)
            .map(|e| &e.report)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zwj_positive_pixels_join_and_differ_from_unjoined_reference() {
        let joined = raster(
            "👩\u{200d}💻",
            "Noto Color Emoji",
            24.0,
            false,
            false,
            Color32::WHITE,
            (48, 40),
        )
        .unwrap();
        let separate = raster(
            "👩💻",
            "Noto Color Emoji",
            24.0,
            false,
            false,
            Color32::WHITE,
            (48, 40),
        )
        .unwrap();
        assert_eq!(joined.report.glyphs, 1);
        assert_eq!(separate.report.glyphs, 2);
        assert!(joined.report.ink_pixels > 100);
        // A white text mask can have anti-aliased edges too. Intrinsic
        // yellow/brown pixels distinguish color emoji from a text fallback.
        assert!(joined
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[3] > 128 && pixel[0].saturating_sub(pixel[2]) > 60));
        assert_ne!(joined.rgba, separate.rgba);
        if let Some(path) = std::env::var_os("EMBER_P06_PIXEL_OUTPUT") {
            let path = std::path::Path::new(&path);
            std::fs::create_dir_all(path).unwrap();
            let reference = raster(
                "👩\u{200d}💻",
                "DejaVu Sans Mono",
                14.0,
                false,
                false,
                Color32::WHITE,
                (17, 20),
            )
            .unwrap();
            image::save_buffer(
                path.join("production-reference.png"),
                &reference.rgba,
                17,
                20,
                image::ColorType::Rgba8,
            )
            .unwrap();
            for (name, image) in [("joined", joined), ("unjoined", separate)] {
                image::save_buffer(
                    path.join(format!("{name}.png")),
                    &image.rgba,
                    image.report.width as u32,
                    image.report.height as u32,
                    image::ColorType::Rgba8,
                )
                .unwrap();
            }
        }
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    #[test]
    fn production_texture_cache_reuses_keys_and_bounds_entry_retention() {
        let ctx = Context::default();
        let mut cache = Cache::default();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(32.0, 32.0));
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.painter().clone();
            assert!(cache.paint(
                &ctx,
                &painter,
                "👩\u{200d}💻",
                "monospace",
                16.0,
                false,
                false,
                Color32::WHITE,
                rect
            ));
            let original = cache.entries.back().unwrap().texture.id();
            assert!(cache.paint(
                &ctx,
                &painter,
                "👩\u{200d}💻",
                "monospace",
                16.0,
                false,
                false,
                Color32::WHITE,
                rect
            ));
            assert_eq!(cache.entries.len(), 1);
            assert_eq!(cache.entries.back().unwrap().texture.id(), original);
            for shade in 0..140 {
                assert!(cache.paint(
                    &ctx,
                    &painter,
                    "👩\u{200d}💻",
                    "monospace",
                    16.0,
                    false,
                    false,
                    Color32::from_rgb(shade, 100, 90),
                    rect
                ));
            }
            assert!(cache.entries.len() <= 128);
        });
        output.textures_delta.clear();
    }
}
