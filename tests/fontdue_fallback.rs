use fontdue::{CodepointFont, Font, FontSettings};

fn assert_raster_parity(data: &[u8], glyphs: &[char]) -> usize {
    let settings = FontSettings::default();
    let eager = Font::from_bytes(data, settings).unwrap();
    let fallback = CodepointFont::from_bytes(data, settings).unwrap();
    let mut checked = 0;

    for &glyph in glyphs {
        if eager.has_glyph(glyph) {
            for size in [12.0, 14.5, 21.0] {
                assert_eq!(
                    fallback.rasterize(glyph, size, false),
                    Some(eager.rasterize(glyph, size)),
                    "grayscale glyph {glyph:?} at {size}px"
                );
                assert_eq!(
                    fallback.rasterize(glyph, size, true),
                    Some(eager.rasterize_subpixel(glyph, size)),
                    "subpixel glyph {glyph:?} at {size}px"
                );
            }
            checked += 1;
        } else {
            assert!(fallback.rasterize(glyph, 14.5, true).is_none());
        }
    }
    checked
}

#[test]
fn fallback_masks_match_eager_grayscale_and_subpixel_rasterization() {
    let fonts = eframe::egui::FontDefinitions::default();
    let mut checked = 0;
    for data in fonts.font_data.values() {
        checked += assert_raster_parity(
            data.font.as_ref(),
            &[' ', 'A', 'é', 'Ω', '→', '─', '♞', '中', '\u{10ffff}'],
        );
    }
    assert!(checked > 0);

    if let Some(path) = std::env::var_os("EMBER_TEST_CJK_FONT") {
        let data = std::fs::read(path).expect("read the selected CJK face collection");
        assert!(assert_raster_parity(&data, &['中', '文', 'あ', 'ア', '한', '글', '─', '→']) >= 6);
    }
}
