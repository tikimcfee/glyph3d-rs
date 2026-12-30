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
fn font_atlas_lazy_variable_weight_faces_share_bytes_and_preserve_boot_counts() {
    let fonts_dir = assets_fonts_dir();

    // Default monospace chain preserves its exact boot font count (14).
    let (mono_baseline, _) = FontChainBuilder::new()
        .fonts_dir(&fonts_dir)
        .build()
        .expect("build default monospace chain");
    assert_eq!(mono_baseline.font_count(), 14);

    // Single bundled `NOTO_SANS_FAMILY` without hand-registered per-weight families.
    let (mut atlas, _primary_family) = FontChainBuilder::new()
        .fonts_dir(&fonts_dir)
        .include_ui_sans(true)
        .build()
        .expect("build atlas with bundled Noto Sans Variable");
    let boot_font_count = atlas.font_count();
    let noto_family = atlas
        .family_id(NOTO_SANS_FAMILY)
        .expect("bundled noto-sans family must be registered");

    let mut shaper = TextShaper::new();
    let options = ShapingOptions::new();
    let sample = "AVATAR Typography 0123456789";

    let upright_weights = [300u16, 400, 500, 600, 700];
    let mut upright_advances = Vec::new();
    let mut upright_font_indices = Vec::new();
    let mut upright_slots = Vec::new();

    for weight in upright_weights {
        let key = ShapingFamilyKey::new(noto_family.0 as u32, weight, false);
        let shaped = shaper.shape_line(&atlas, key, sample, &options);
        upright_advances.push(shaped.total_advance_em);
        let (font_index, glyph_id) = match shaped.glyphs[0].kind {
            ShapedGlyphKind::Outline {
                font_index,
                glyph_id,
            } => (font_index, glyph_id),
            ShapedGlyphKind::Emoji { .. } => panic!("expected outline"),
        };
        assert!(
            atlas.font_name(font_index).is_some(),
            "font_name must resolve for weight={weight} font_index={font_index}"
        );
        upright_font_indices.push(font_index);
        let slot = atlas.resolve_shaped_glyph(font_index, glyph_id);
        assert_ne!(slot, BLANK_SLOT);
        assert!(atlas.is_ink_slot(slot));
        upright_slots.push(slot);
    }

    // Lazily instantiating optical weights must NOT alter `font_count()` (preserving boot indices).
    assert_eq!(atlas.font_count(), boot_font_count);

    // Strictly monotonic advances Light(300) < Regular(400) < Medium(500) < SemiBold(600) < Bold(700).
    for pair in upright_advances.windows(2) {
        assert!(
            pair[1] > pair[0],
            "expected strictly increasing weight advances across 300..=700, got {upright_advances:?}"
        );
    }

    // Every weight produces a distinct `font_index` and distinct `MODE_INK` atlas slot, while
    // sharing the exact same underlying `Arc<[u8]>` backing buffer as Regular(400).
    let unique_slots: std::collections::HashSet<u32> = upright_slots.iter().copied().collect();
    assert_eq!(unique_slots.len(), upright_weights.len());
    let regular_font_index = upright_font_indices[1];
    for &font_index in &upright_font_indices {
        assert!(
            atlas.shares_font_bytes(regular_font_index, font_index),
            "variable weight font_index {font_index} must share Arc<[u8]> with Regular ({regular_font_index})"
        );
    }

    // Italic variable weights (400 < 500 < 600 < 700) also instantiate cleanly sharing italic bytes!
    let italic_weights = [400u16, 500, 600, 700];
    let mut italic_advances = Vec::new();
    let mut italic_indices = Vec::new();
    for weight in italic_weights {
        let key = ShapingFamilyKey::new(noto_family.0 as u32, weight, true);
        let shaped = shaper.shape_line(&atlas, key, sample, &options);
        italic_advances.push(shaped.total_advance_em);
        let font_index = match shaped.glyphs[0].kind {
            ShapedGlyphKind::Outline { font_index, .. } => font_index,
            ShapedGlyphKind::Emoji { .. } => panic!("expected outline"),
        };
        italic_indices.push(font_index);
    }
    for pair in italic_advances.windows(2) {
        assert!(
            pair[1] > pair[0],
            "expected strictly increasing italic weight advances across 400..=700, got {italic_advances:?}"
        );
    }
    // Lazily instantiated italic weights (500, 600) share `Arc<[u8]>` with Italic Regular (400),
    // and every italic weight stays distinct from the upright font buffer!
    assert!(atlas.shares_font_bytes(italic_indices[0], italic_indices[1]));
    assert!(atlas.shares_font_bytes(italic_indices[0], italic_indices[2]));
    for &font_index in &italic_indices {
        assert!(!atlas.shares_font_bytes(regular_font_index, font_index));
    }
}

#[test]
fn font_atlas_dynamic_os_fallback_discovers_missing_script_on_demand() {
    let fonts_dir = assets_fonts_dir();
    let noto_spec = noto_sans_family_spec(&fonts_dir);
    let mut atlas = FontAtlas::load(&[noto_spec])
        .expect("load Noto Sans only")
        .with_os_script_fallback(true);

    let initial_epoch = ShaperFontSource::routing_epoch(&atlas);
    let mut primary_shaper = TextShaper::new();
    let mut observer_shaper = TextShaper::new();
    let family_key = ShapingFamilyKey::regular(0);

    // Seed a second shaper with cached `.notdef` glyphs BEFORE discovery runs.
    let stale_before =
        observer_shaper.shape_line(&atlas, family_key, "Hello مرحبا", &ShapingOptions::new());
    assert!(
        stale_before
            .glyphs
            .iter()
            .any(|glyph| matches!(glyph.kind, ShapedGlyphKind::Outline { glyph_id: 0, .. })),
        "expected cached .notdef before OS script fallback discovery"
    );

    let shaped = primary_shaper.shape_line_with_dynamic_fallback(
        &mut atlas,
        family_key,
        "Hello مرحبا",
        &ShapingOptions::new(),
    );
    assert!(shaped.has_rtl);
    if atlas.font_count() <= 4 {
        eprintln!("SKIP OS Arabic fallback assertions: no host OS Arabic font discovered");
        return;
    }

    // Discovering a new OS fallback font MUST bump `routing_epoch` so EVERY other `TextShaper`
    // sharing this `FontAtlas` automatically invalidates its cached `.notdef`s!
    assert_ne!(
        ShaperFontSource::routing_epoch(&atlas),
        initial_epoch,
        "discovering a new OS fallback font must advance routing_epoch"
    );
    for glyph in &shaped.glyphs {
        if let ShapedGlyphKind::Outline { glyph_id, .. } = glyph.kind {
            assert_ne!(
                glyph_id, 0,
                "expected zero .notdef after OS script fallback"
            );
        }
    }

    let refreshed_observer =
        observer_shaper.shape_line(&atlas, family_key, "Hello مرحبا", &ShapingOptions::new());
    assert!(
        refreshed_observer.bit_equals(&shaped),
        "second TextShaper must invalidate cached .notdef via bumped routing_epoch"
    );
}
