use egui::{Color32, FontId, Galley, Painter};
use std::collections::HashMap;
use std::sync::Arc;

const MAX_SCALARS: usize = 256;
// A color gradient or a page of unrelated ideographs can miss on every
// cell. Fall back to egui for the rest of this paint after a run of misses.
const MISS_LIMIT: usize = 64;

/// One CPU grid paint uses a single monospace font, scale and font atlas.
/// Keep this local to that paint so a later egui pass can replace any of them.
pub(super) struct CellGalleys<'p> {
    painter: &'p Painter,
    font_size: f32,
    scalars: HashMap<(char, bool, Color32), Arc<Galley>>,
    misses: usize,
}

impl<'p> CellGalleys<'p> {
    pub(super) fn new(painter: &'p Painter, font_size: f32) -> Self {
        Self {
            painter,
            font_size,
            scalars: HashMap::new(),
            misses: 0,
        }
    }

    pub(super) fn layout(
        &mut self,
        character: char,
        rich_text: Option<&str>,
        bold: bool,
        color: Color32,
    ) -> Arc<Galley> {
        let key = (character, bold, color);
        // A cluster and a standalone scalar can have the same head character.
        let cacheable = rich_text.is_none() && self.misses < MISS_LIMIT;
        if cacheable {
            if let Some(galley) = self.scalars.get(&key) {
                self.misses = 0;
                return Arc::clone(galley);
            }
            self.misses += 1;
        }

        let mut font = FontId::monospace(self.font_size);
        if bold {
            font.size *= 1.1;
        }
        let text = rich_text
            .map(str::to_owned)
            .unwrap_or_else(|| character.to_string());
        let galley = self.painter.layout_no_wrap(text, font, color);
        if cacheable && self.scalars.len() < MAX_SCALARS {
            self.scalars.insert(key, Arc::clone(&galley));
        }
        galley
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeats_share_a_layout_only_for_matching_text_weight_and_color() {
        let mut output = egui::Context::default().run_ui(Default::default(), |ui| {
            let mut cache = CellGalleys::new(ui.painter(), 12.0);
            let normal = cache.layout('a', None, false, Color32::WHITE);
            for (ch, bold, color) in [
                ('a', false, Color32::WHITE),
                ('a', false, Color32::RED),
                ('a', true, Color32::WHITE),
                ('中', false, Color32::WHITE),
            ] {
                let actual = cache.layout(ch, None, bold, color);
                let mut font = FontId::monospace(12.0);
                if bold {
                    font.size *= 1.1;
                }
                let expected = ui.painter().layout_no_wrap(ch.to_string(), font, color);
                assert_eq!(actual, expected);
                assert!(Arc::ptr_eq(&actual, &cache.layout(ch, None, bold, color)));
            }
            assert_eq!(cache.scalars.len(), 4);
            assert!(Arc::ptr_eq(
                &normal,
                &cache.layout('a', None, false, Color32::WHITE)
            ));
        });
        output.textures_delta.clear();
    }

    #[test]
    fn rich_fallback_never_uses_or_replaces_a_scalar_with_the_same_head() {
        let mut output = egui::Context::default().run_ui(Default::default(), |ui| {
            let mut cache = CellGalleys::new(ui.painter(), 14.0);
            let plain = cache.layout('e', None, false, Color32::WHITE);
            for text in ["e\u{301}", "e\u{308}", "👩🏽\u{200d}💻"] {
                let ch = text.chars().next().unwrap();
                let actual = cache.layout(ch, Some(text), false, Color32::WHITE);
                assert_eq!(actual.job.text, text);
            }
            assert_eq!(cache.scalars.len(), 1);
            assert!(Arc::ptr_eq(
                &plain,
                &cache.layout('e', None, false, Color32::WHITE)
            ));
        });
        output.textures_delta.clear();
    }

    #[test]
    fn full_cache_preserves_hits_and_lays_out_new_styles_without_growing() {
        let mut output = egui::Context::default().run_ui(Default::default(), |ui| {
            let mut cache = CellGalleys::new(ui.painter(), 11.0);
            for i in 0..MAX_SCALARS {
                let color = Color32::from_rgb(i as u8, (i >> 8) as u8, 0);
                cache.layout('x', None, false, color);
                cache.layout('x', None, false, color);
            }
            let first = Arc::clone(&cache.scalars[&('x', false, Color32::BLACK)]);
            let overflow = cache.layout('y', None, false, Color32::WHITE);
            assert_eq!(overflow.job.text, "y");
            assert_eq!(cache.scalars.len(), MAX_SCALARS);
            assert!(Arc::ptr_eq(
                &first,
                &cache.layout('x', None, false, Color32::BLACK)
            ));
        });
        output.textures_delta.clear();
    }

    #[test]
    fn a_continuous_run_of_misses_stops_hashing_until_the_next_paint() {
        let mut output = egui::Context::default().run_ui(Default::default(), |ui| {
            let mut cache = CellGalleys::new(ui.painter(), 11.0);
            for i in 0..MISS_LIMIT {
                cache.layout('x', None, false, Color32::from_rgb(i as u8, 2, 3));
            }
            let fallback = cache.layout('x', None, false, Color32::from_rgb(0, 2, 3));
            assert_eq!(fallback.job.text, "x");
            assert_eq!(cache.misses, MISS_LIMIT);
            assert_eq!(cache.scalars.len(), MISS_LIMIT);
            let mut new_paint = CellGalleys::new(ui.painter(), 11.0);
            new_paint.layout('a', None, false, Color32::RED);
            new_paint.layout('a', None, false, Color32::RED);
            assert_eq!(new_paint.misses, 0);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn successive_grid_paints_use_the_current_font_size() {
        let ctx = egui::Context::default();
        for size in [11.0, 17.0] {
            let mut output = ctx.run_ui(Default::default(), |ui| {
                let mut cache = CellGalleys::new(ui.painter(), size);
                let actual = cache.layout('x', None, false, Color32::WHITE);
                assert_eq!(
                    actual.job.sections[0].format.font_id,
                    FontId::monospace(size)
                );
            });
            output.textures_delta.clear();
        }
    }
}
