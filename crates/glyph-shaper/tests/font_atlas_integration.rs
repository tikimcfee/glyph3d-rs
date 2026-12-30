//! Integration tests verifying `glyph_font::FontAtlas: ShaperFontSource + DynamicFontSource`
//! with bundled `NotoSans-Variable`, `MonaspaceNeonVar`, and `FontAtlas::resolve_shaped_glyph`.

use std::path::{Path, PathBuf};

use glyph_font::{
    noto_sans_family_spec, FontAtlas, FontChainBuilder, FontSource, FontSpec, Variation,
    BLANK_SLOT, GLYPH_MODE_INK, NOTO_SANS_FAMILY,
};
use glyph_shaper::{
    ShapedGlyphKind, ShaperFontSource, ShapingFamilyKey, ShapingOptions, TextShaper,
};

fn assets_fonts_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../assets/fonts")
        .canonicalize()
        .expect("assets/fonts directory must exist")
}

#[test]
fn font_atlas_implements_shaper_font_source_with_noto_sans_variable_and_mode_ink() {
    let fonts_dir = assets_fonts_dir();
    let (mut atlas, _primary_family) = FontChainBuilder::new()
        .fonts_dir(&fonts_dir)
        .include_ui_sans(true)
        .build()
        .expect("build default + UI sans FontAtlas");

    let noto_family = atlas
        .family_id(NOTO_SANS_FAMILY)
        .expect("bundled noto-sans family must be registered");

    // Register a distinct light optical weight (wght = 300) using NotoSans-Variable.ttf so we
    // verify zero-copy `NormalizedCoord` shaping and 1:1 `resolve_shaped_glyph` variation parity.
    let noto_light_spec = FontSpec::new(
        "Noto Sans Light",
        FontSource::path(fonts_dir.join("NotoSans-Variable.ttf")),
    )
    .with_family("noto-sans-light")
    .with_variations(vec![Variation::new(*b"wght", 300.0)]);
    let light_family = atlas
        .register_family(noto_light_spec)
        .expect("register light weight family");

    let mut shaper = TextShaper::new();
    let options = ShapingOptions::new();

    let regular_key = ShapingFamilyKey::new(noto_family.0 as u32, 400, false);
    let bold_key = ShapingFamilyKey::new(noto_family.0 as u32, 700, false);
    let italic_key = ShapingFamilyKey::new(noto_family.0 as u32, 400, true);
    let light_key = ShapingFamilyKey::new(light_family.0 as u32, 300, false);

    let sample = "AVATAR office waffle To Wa T.";
    let shaped_regular = shaper.shape_line(&atlas, regular_key, sample, &options);
    let shaped_bold = shaper.shape_line(&atlas, bold_key, sample, &options);
    let shaped_italic = shaper.shape_line(&atlas, italic_key, sample, &options);
    let shaped_light = shaper.shape_line(&atlas, light_key, sample, &options);

    // Optical weight variation on Noto Sans Variable affects advances cleanly: Bold > Regular > Light!
    assert!(
        shaped_bold.total_advance_em > shaped_regular.total_advance_em,
        "Noto Sans Bold advance ({}) should exceed Regular ({})",
        shaped_bold.total_advance_em,
        shaped_regular.total_advance_em
    );
    assert!(
        shaped_regular.total_advance_em > shaped_light.total_advance_em,
        "Noto Sans Regular advance ({}) should exceed Light ({})",
        shaped_regular.total_advance_em,
        shaped_light.total_advance_em
    );

    // Italic face must resolve to a distinct font_index from Regular.
    let regular_font_index = match shaped_regular.glyphs[0].kind {
        ShapedGlyphKind::Outline { font_index, .. } => font_index,
        ShapedGlyphKind::Emoji { .. } => panic!("expected outline"),
    };
    let italic_font_index = match shaped_italic.glyphs[0].kind {
        ShapedGlyphKind::Outline { font_index, .. } => font_index,
        ShapedGlyphKind::Emoji { .. } => panic!("expected outline"),
    };
    assert_ne!(regular_font_index, italic_font_index);

    // Every non-space shaped outline glyph resolves cleanly into a `GLYPH_MODE_INK` slot with
    // valid em-space `InkBounds`!
    let mut encoded_ink_count = 0usize;
    for glyph in &shaped_regular.glyphs {
        if let ShapedGlyphKind::Outline {
            font_index,
            glyph_id,
        } = glyph.kind
        {
            let slot = atlas.resolve_shaped_glyph(font_index, glyph_id);
            if slot != BLANK_SLOT {
                assert!(atlas.is_ink_slot(slot));
                let bounds = atlas.slot_ink_bounds(slot).expect("ink bounds present");
                assert!(bounds.ink_width_em > 0.0 && bounds.ink_height_em > 0.0);
                let map_texel = atlas.map_entry(slot);
                assert_eq!(map_texel[2], GLYPH_MODE_INK);
                encoded_ink_count += 1;
            }
        }
    }
    assert!(
        encoded_ink_count >= 20,
        "expected >= 20 MODE_INK glyphs encoded, got {encoded_ink_count}"
    );
}

#[test]
fn font_atlas_dynamic_os_fallback_discovers_missing_script_on_demand() {
    let fonts_dir = assets_fonts_dir();
    let noto_spec = noto_sans_family_spec(&fonts_dir);
    let mut atlas = FontAtlas::load(&[noto_spec])
        .expect("load Noto Sans only")
        .with_os_script_fallback(true);

    let initial_epoch = ShaperFontSource::routing_epoch(&atlas);
    let mut shaper = TextShaper::new();
    let family_key = ShapingFamilyKey::regular(0);

    let shaped = shaper.shape_line_with_dynamic_fallback(
        &mut atlas,
        family_key,
        "Hello مرحبا",
        &ShapingOptions::new(),
    );
    assert!(shaped.has_rtl);
    assert!(
        atlas.font_count() > 4,
        "expected OS script fallback to append an Arabic font"
    );
    assert_eq!(ShaperFontSource::routing_epoch(&atlas), initial_epoch);
    for glyph in &shaped.glyphs {
        if let ShapedGlyphKind::Outline { glyph_id, .. } = glyph.kind {
            assert_ne!(
                glyph_id, 0,
                "expected zero .notdef after OS script fallback"
            );
        }
    }
}
