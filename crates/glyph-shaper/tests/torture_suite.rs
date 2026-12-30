//! Comprehensive verification and torture suite for `glyph-shaper`.
//!
//! Exercises bundled `assets/fonts/` and installed OS Noto multi-script fonts across Latin
//! kerning/ligatures, variable axes, Arabic cursive + harakat, Hebrew + embedded LTR BiDi,
//! Devanagari conjuncts, Thai stacked tone marks, CJK fallback, ZWJ/flag/skin-tone/keycap emoji,
//! 30-mark single-font & cross-font Zalgo towers, em-space cache bit-equality, and layout helpers.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use glyph_shaper::{
    font_space_is_shaping_neutral, BaseDirection, CaretAffinity, CaretHit, FontVariationSetting,
    LoadedFontSet, OpenTypeFeature, ShapedGlyphKind, ShaperFontSource, ShapingFamilyKey,
    ShapingOptions, TextShaper, VariationCoordinates,
};
use skrifa::FontRef;

fn assets_fonts_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../assets/fonts")
        .canonicalize()
        .expect("assets/fonts directory must exist")
}

/// Resolve the bundled `NotoSans-Variable.ttf` font path.
fn bundled_noto_sans_path() -> PathBuf {
    assets_fonts_dir().join("NotoSans-Variable.ttf")
}

const ARABIC_SYSTEM_FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/noto/NotoSansArabic-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSansArabic-Regular.ttf",
    "/System/Library/Fonts/Supplemental/GeezaPro.ttc",
    "/System/Library/Fonts/GeezaPro.ttc",
];

const HEBREW_SYSTEM_FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/noto/NotoSansHebrew-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSansHebrew-Regular.ttf",
    "/System/Library/Fonts/Supplemental/ArialHB.ttc",
    "/System/Library/Fonts/SFHebrew.ttf",
];

const DEVANAGARI_SYSTEM_FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/noto/NotoSansDevanagari-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSansDevanagari-Regular.ttf",
    "/System/Library/Fonts/Supplemental/DevanagariMT.ttc",
    "/System/Library/Fonts/Kohinoor.ttc",
];

const THAI_SYSTEM_FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/noto/NotoSansThai-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSansThai-Regular.ttf",
    "/System/Library/Fonts/Supplemental/Thonburi.ttc",
    "/System/Library/Fonts/Supplemental/Ayuthaya.ttf",
];

const CJK_SYSTEM_FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/System/Library/Fonts/PingFang.ttc",
    "/System/Library/Fonts/Hiragino Sans GB.ttc",
];

fn find_system_font(candidates: &[&str]) -> Option<PathBuf> {
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
}

fn load_noto_sans_set() -> LoadedFontSet {
    let mut fonts = LoadedFontSet::new();
    fonts
        .add_font_file(bundled_noto_sans_path(), 0, Vec::new())
        .expect("bundled Noto Sans must load");
    fonts
}

fn load_dejavu_sans_set() -> LoadedFontSet {
    let mut fonts = LoadedFontSet::new();
    fonts
        .add_font_file(assets_fonts_dir().join("DejaVuSans.ttf"), 0, Vec::new())
        .expect("bundled DejaVuSans.ttf must load");
    fonts
}

fn load_multiscript_font_set() -> LoadedFontSet {
    let mut fonts = LoadedFontSet::new();
    let dir = assets_fonts_dir();
    fonts
        .add_font_file(bundled_noto_sans_path(), 0, Vec::new())
        .expect("Noto Sans");
    fonts
        .add_font_file(dir.join("DejaVuSans.ttf"), 0, Vec::new())
        .expect("DejaVuSans");

    for candidates in [
        ARABIC_SYSTEM_FONT_CANDIDATES,
        HEBREW_SYSTEM_FONT_CANDIDATES,
        DEVANAGARI_SYSTEM_FONT_CANDIDATES,
        THAI_SYSTEM_FONT_CANDIDATES,
        CJK_SYSTEM_FONT_CANDIDATES,
    ] {
        if let Some(path) = find_system_font(candidates) {
            fonts
                .add_font_file(&path, 0, Vec::new())
                .unwrap_or_else(|error| panic!("failed loading {}: {error}", path.display()));
        }
    }
    fonts
}

#[test]
fn latin_proportional_advances_and_kerning() {
    let fonts = load_noto_sans_set();
    let mut shaper = TextShaper::new();
    let family = ShapingFamilyKey::regular(0);

    // Proportional widths: 'W' must be strictly wider than 'i', and 'M' wider than '.'.
    let wide_w = shaper.shape_line(&fonts, family, "W", &ShapingOptions::new());
    let narrow_i = shaper.shape_line(&fonts, family, "i", &ShapingOptions::new());
    let wide_m = shaper.shape_line(&fonts, family, "M", &ShapingOptions::new());
    let narrow_dot = shaper.shape_line(&fonts, family, ".", &ShapingOptions::new());
    assert!(
        wide_w.total_advance_em > narrow_i.total_advance_em * 2.0,
        "W ({}) should be much wider than i ({})",
        wide_w.total_advance_em,
        narrow_i.total_advance_em
    );
    assert!(
        wide_m.total_advance_em > narrow_dot.total_advance_em * 2.0,
        "M ({}) should be much wider than '.' ({})",
        wide_m.total_advance_em,
        narrow_dot.total_advance_em
    );

    // Kerning pairs must tighten total advance relative to kern=0.
    let no_kern = ShapingOptions::new().with_features([OpenTypeFeature::disabled(*b"kern")]);
    let default_options = ShapingOptions::new();
    for sample in ["AVATAR", "To", "Wa", "T."] {
        let kerned = shaper.shape_line(&fonts, family, sample, &default_options);
        let unkerned = shaper.shape_line(&fonts, family, sample, &no_kern);
        assert!(
            kerned.total_advance_em < unkerned.total_advance_em,
            "expected kerning to tighten {sample:?}: kerned={} vs unkerned={}",
            kerned.total_advance_em,
            unkerned.total_advance_em
        );
        assert!(!kerned.has_rtl);
        assert_eq!(kerned.glyphs.len(), sample.len());
    }
}

#[test]
fn opentype_standard_and_programming_ligatures() {
    let family = ShapingFamilyKey::regular(0);

    // Standard Latin ligatures in Noto Sans (fi, fl, ffi).
    let noto_fonts = load_noto_sans_set();
    let mut shaper = TextShaper::new();
    let no_liga = ShapingOptions::new().with_features([OpenTypeFeature::disabled(*b"liga")]);

    for (sample, expected_expanded_count) in [("fi", 2usize), ("fl", 2), ("ffi", 3)] {
        let ligated = shaper.shape_line(&noto_fonts, family, sample, &ShapingOptions::new());
        let expanded = shaper.shape_line(&noto_fonts, family, sample, &no_liga);
        assert_eq!(
            ligated.glyphs.len(),
            1,
            "expected {sample:?} to form 1 ligature glyph, got {:?}",
            ligated.glyphs
        );
        assert_eq!(ligated.glyphs[0].cluster_byte_start, 0);
        assert_eq!(ligated.glyphs[0].cluster_byte_end, sample.len());
        assert_eq!(expanded.glyphs.len(), expected_expanded_count);
    }

    // Programming ligatures / contextual alternates in Monaspace Neon Variable.
    let mut monaspace = LoadedFontSet::new();
    monaspace
        .add_font_file(
            assets_fonts_dir().join("MonaspaceNeonVar.ttf"),
            0,
            Vec::new(),
        )
        .expect("MonaspaceNeonVar.ttf");
    let prog_options = ShapingOptions::new().with_programming_ligatures();
    let plain_options = ShapingOptions::new().with_features([
        OpenTypeFeature::disabled(*b"calt"),
        OpenTypeFeature::disabled(*b"liga"),
    ]);

    for sample in ["->", "=>", "==="] {
        let with_ligatures = shaper.shape_line(&monaspace, family, sample, &prog_options);
        let without_ligatures = shaper.shape_line(&monaspace, family, sample, &plain_options);
        let ligated_ids: Vec<_> = with_ligatures
            .glyphs
            .iter()
            .map(|g| g.kind.clone())
            .collect();
        let plain_ids: Vec<_> = without_ligatures
            .glyphs
            .iter()
            .map(|g| g.kind.clone())
            .collect();
        assert_ne!(
            ligated_ids, plain_ids,
            "expected programming ligatures in MonaspaceNeonVar to alter glyph IDs for {sample:?}"
        );
    }
}

#[test]
fn variable_font_weight_axis_and_normalized_coords_parity() {
    let var_path = assets_fonts_dir().join("MonaspaceNeonVar.ttf");
    let var_bytes = std::fs::read(&var_path).expect("read MonaspaceNeonVar.ttf");
    let parsed = FontRef::from_index(&var_bytes, 0).expect("parse variable font");

    let mut light_set = LoadedFontSet::new();
    light_set
        .add_font_bytes(
            "monaspace-light",
            var_bytes.clone(),
            0,
            vec![FontVariationSetting::new(*b"wght", 200.0)],
        )
        .expect("light axis");

    let mut heavy_set = LoadedFontSet::new();
    heavy_set
        .add_font_bytes(
            "monaspace-heavy",
            var_bytes.clone(),
            0,
            vec![FontVariationSetting::new(*b"wght", 800.0)],
        )
        .expect("heavy axis");

    // Also verify proportional variable font (NotoSans-Variable if present, else wdth axis on Monaspace).
    let mut wide_set = LoadedFontSet::new();
    wide_set
        .add_font_bytes(
            "monaspace-wide",
            var_bytes.clone(),
            0,
            vec![
                FontVariationSetting::new(*b"wght", 700.0),
                FontVariationSetting::new(*b"wdth", 125.0),
            ],
        )
        .expect("wide axis");

    let mut shaper = TextShaper::new();
    let family = ShapingFamilyKey::regular(0);
    let options = ShapingOptions::new();

    let light_line = shaper.shape_line(&light_set, family, "Hello Variable 123", &options);
    let heavy_line = shaper.shape_line(&heavy_set, family, "Hello Variable 123", &options);
    let wide_line = shaper.shape_line(&wide_set, family, "Hello Variable 123", &options);

    assert_eq!(light_line.glyphs.len(), heavy_line.glyphs.len());
    assert!(
        wide_line.total_advance_em > light_line.total_advance_em,
        "expected wdth=125 advance ({}) > default wdth advance ({})",
        wide_line.total_advance_em,
        light_line.total_advance_em
    );

    // Verify VariationCoordinates::Normalized produces bit-identical output to UserSpace.
    struct NormalizedBridge<'a> {
        bytes: &'a [u8],
        normalized: Vec<harfrust::NormalizedCoord>,
        upem: u16,
        extents: glyph_shaper::FontFaceExtents,
    }
    impl ShaperFontSource for NormalizedBridge<'_> {
        fn routing_epoch(&self) -> u64 {
            99
        }
        fn font_face(&self, font_index: usize) -> Option<glyph_shaper::FontFaceRecord<'_>> {
            (font_index == 0).then_some(glyph_shaper::FontFaceRecord {
                font_bytes: self.bytes,
                face_index: 0,
                variation_coordinates: VariationCoordinates::Normalized(&self.normalized),
                units_per_em: self.upem,
                extents: self.extents,
            })
        }
        fn fallback_chain(&self, _key: ShapingFamilyKey, out: &mut Vec<usize>) {
            out.clear();
            out.push(0);
        }
        fn has_emoji_cluster(&self, _cluster_text: &str) -> bool {
            false
        }
    }

    use skrifa::MetadataProvider;
    let location = parsed.axes().location([
        (skrifa::Tag::new(b"wght"), 700.0_f32),
        (skrifa::Tag::new(b"wdth"), 125.0_f32),
    ]);
    let record = wide_set.font_face(0).expect("wide record");
    let normalized_bridge = NormalizedBridge {
        bytes: &var_bytes,
        normalized: location.coords().to_vec(),
        upem: record.units_per_em,
        extents: record.extents,
    };

    let normalized_line =
        shaper.shape_line_uncached(&normalized_bridge, family, "Hello Variable 123", &options);
    assert!(
        wide_line.bit_equals(&normalized_line),
        "VariationCoordinates::Normalized must match UserSpace bit-for-bit"
    );
}

#[test]
fn arabic_cursive_joins_vowel_marks_and_logical_order_emission() {
    let mut fonts = LoadedFontSet::new();
    let arabic_font = find_system_font(&[
        "/usr/share/fonts/noto/NotoSansArabic-Regular.ttf",
        "/usr/share/fonts/truetype/noto/NotoSansArabic-Regular.ttf",
    ])
    .unwrap_or_else(|| assets_fonts_dir().join("DejaVuSans.ttf"));
    fonts
        .add_font_file(&arabic_font, 0, Vec::new())
        .expect("load Arabic font");

    let mut shaper = TextShaper::new();
    let family = ShapingFamilyKey::regular(0);

    // 1. Cursive joining: "ببب" (3 Beh letters) must shape into 3 clusters whose primary
    //    advancing base glyphs have 3 distinct contextual glyph IDs (initial, medial, final),
    //    emitted in strictly ascending logical cluster order with descending visual pen_x_em.
    //    (Note: Noto Sans Arabic decomposes each Beh via GSUB `ccmp` into base tooth + dot below,
    //    yielding 6 glyphs across 3 logical clusters.)
    let joined = shaper.shape_line(&fonts, family, "ببب", &ShapingOptions::new());
    assert!(joined.has_rtl);
    assert!(joined.glyphs.iter().all(|glyph| glyph.is_rtl));
    for pair in joined.glyphs.windows(2) {
        assert!(pair[0].cluster_byte_start <= pair[1].cluster_byte_start);
    }
    let advancing_bases: Vec<_> = joined
        .glyphs
        .iter()
        .filter(|glyph| glyph.advance_em > 0.0)
        .collect();
    assert_eq!(
        advancing_bases.len(),
        3,
        "expected 3 advancing Beh base glyphs: {:?}",
        joined.glyphs
    );
    assert_ne!(advancing_bases[0].kind, advancing_bases[1].kind);
    assert_ne!(advancing_bases[1].kind, advancing_bases[2].kind);
    assert_ne!(advancing_bases[0].kind, advancing_bases[2].kind);
    assert!(advancing_bases[0].cluster_byte_start < advancing_bases[1].cluster_byte_start);
    assert!(advancing_bases[1].cluster_byte_start < advancing_bases[2].cluster_byte_start);
    assert!(advancing_bases[0].pen_x_em > advancing_bases[1].pen_x_em);
    assert!(advancing_bases[1].pen_x_em > advancing_bases[2].pen_x_em);

    // Verify explicit BaseDirection::RightToLeft on neutral/ASCII runs too.
    let forced_rtl = shaper.shape_line(
        &fonts,
        family,
        "ب",
        &ShapingOptions::new().with_base_direction(BaseDirection::RightToLeft),
    );
    assert!(forced_rtl.has_rtl);

    // 2. Obligatory Lam-Alef ligature ("لا"): 2 characters -> 1 or ligated glyph form distinct
    //    from isolated Lam + isolated Alef.
    let lam_alef = shaper.shape_line(&fonts, family, "لا", &ShapingOptions::new());
    assert!(lam_alef.has_rtl);
    assert!(
        lam_alef.glyphs.len() == 1 || lam_alef.total_advance_em > 0.0,
        "Lam-Alef must shape cleanly: {:?}",
        lam_alef.glyphs
    );
    assert!(lam_alef.glyphs.iter().all(|g| match g.kind {
        ShapedGlyphKind::Outline { glyph_id, .. } => glyph_id != 0,
        ShapedGlyphKind::Emoji { .. } => false,
    }));

    // 3. Arabic with harakat (vowel marks): "مَرْحَبًا بِالْعَالَمِ"
    let vocalized = "مَرْحَبًا بِالْعَالَمِ";
    let shaped = shaper.shape_line(&fonts, family, vocalized, &ShapingOptions::new());
    assert!(shaped.has_rtl);
    assert!(shaped.total_advance_em > 2.0);
    // Monotonic logical cluster order invariant!
    for pair in shaped.glyphs.windows(2) {
        assert!(
            pair[0].cluster_byte_start <= pair[1].cluster_byte_start,
            "Arabic glyphs must be in monotonic logical cluster order: {:?} vs {:?}",
            pair[0],
            pair[1]
        );
    }
    // Zero-advance combining vowel marks must exist alongside non-zero GPOS offsets.
    let mark_glyphs: Vec<_> = shaped
        .glyphs
        .iter()
        .filter(|glyph| glyph.advance_em == 0.0)
        .collect();
    assert!(
        !mark_glyphs.is_empty(),
        "expected zero-advance Arabic harakat marks"
    );
    assert!(
        mark_glyphs
            .iter()
            .any(|glyph| glyph.x_offset_em != 0.0 || glyph.vertical_offset_em != 0.0),
        "expected HarfBuzz GPOS anchor positioning on Arabic vowel marks"
    );
}

#[test]
fn hebrew_with_embedded_ltr_digits_and_ascii_bidi_and_carets() {
    let fonts = load_multiscript_font_set();
    let mut shaper = TextShaper::new();
    let family = ShapingFamilyKey::regular(0);

    let line_text = "שָׁלוֹם 12345 Rust עוֹלָם";
    let shaped = shaper.shape_line(&fonts, family, line_text, &ShapingOptions::new());

    assert!(shaped.has_rtl);
    assert!(shaped.total_advance_em > 5.0);

    // Zero .notdef across the entire mixed Hebrew + ASCII line!
    for glyph in &shaped.glyphs {
        if let ShapedGlyphKind::Outline { glyph_id, .. } = glyph.kind {
            assert_ne!(
                glyph_id, 0,
                "unexpected .notdef in {line_text:?}: {glyph:?}"
            );
        }
    }

    // Strict monotonic logical cluster emission!
    for pair in shaped.glyphs.windows(2) {
        assert!(
            pair[0].cluster_byte_start <= pair[1].cluster_byte_start,
            "BiDi line must emit glyphs in monotonic logical cluster order: {:?} then {:?}",
            pair[0],
            pair[1]
        );
    }

    // Check UAX #9 visual geometry:
    // Paragraph starts with Hebrew (RTL level 1), so visually left-to-right:
    //   [עוֹלָם (RTL)] ... [12345 Rust (LTR)] ... [שָׁלוֹם (RTL)]
    let byte_first_hebrew = 0usize;
    let byte_digit_1 = line_text.find('1').expect("digit 1");
    let byte_digit_5 = line_text.find('5').expect("digit 5");
    let byte_second_hebrew = line_text.find('ע').expect("second Hebrew word");

    let first_hebrew_glyph = shaped
        .glyphs
        .iter()
        .find(|g| g.cluster_byte_start == byte_first_hebrew)
        .expect("first Hebrew glyph");
    let digit_1_glyph = shaped
        .glyphs
        .iter()
        .find(|g| g.cluster_byte_start == byte_digit_1)
        .expect("digit 1 glyph");
    let digit_5_glyph = shaped
        .glyphs
        .iter()
        .find(|g| g.cluster_byte_start == byte_digit_5)
        .expect("digit 5 glyph");
    let second_hebrew_glyph = shaped
        .glyphs
        .iter()
        .find(|g| g.cluster_byte_start == byte_second_hebrew)
        .expect("second Hebrew glyph");

    assert!(first_hebrew_glyph.is_rtl);
    assert!(!digit_1_glyph.is_rtl);
    assert!(!digit_5_glyph.is_rtl);
    assert!(second_hebrew_glyph.is_rtl);

    // Visual order check: second Hebrew < digits/ASCII < first Hebrew, and '1' < '5'.
    assert!(
        second_hebrew_glyph.pen_x_em < digit_1_glyph.pen_x_em,
        "trailing Hebrew word should sit visually left of embedded LTR digits"
    );
    assert!(
        digit_1_glyph.pen_x_em < digit_5_glyph.pen_x_em,
        "embedded LTR digits must increase left-to-right"
    );
    assert!(
        digit_5_glyph.pen_x_em < first_hebrew_glyph.pen_x_em,
        "leading Hebrew word should sit visually right of embedded LTR digits"
    );

    // Caret and hit-test checks on RTL and embedded LTR runs.
    let caret_start = shaped.caret_x_em(line_text, 0);
    assert!(
        (caret_start - shaped.total_advance_em).abs() < 1e-3,
        "logical offset 0 in RTL paragraph should sit at visual right edge ({} vs {})",
        caret_start,
        shaped.total_advance_em
    );
    let hit_far_right = shaped.hit_byte_at_x_em(line_text, shaped.total_advance_em + 1.0);
    assert_eq!(hit_far_right, 0);
    let hit_far_left = shaped.hit_byte_at_x_em(line_text, -1.0);
    assert_eq!(hit_far_left, line_text.len());

    // Clicking slightly inside digit '1' left half should land on byte_digit_1.
    let hit_digit_1 = shaped.hit_byte_at_x_em(line_text, digit_1_glyph.pen_x_em + 0.05);
    assert_eq!(hit_digit_1, byte_digit_1);
}

#[test]
fn devanagari_conjuncts_and_prebase_matra_shaping() {
    let Some(deva_path) = find_system_font(DEVANAGARI_SYSTEM_FONT_CANDIDATES) else {
        eprintln!("SKIP devanagari_conjuncts_and_prebase_matra_shaping: no host Devanagari font");
        return;
    };
    let mut fonts = LoadedFontSet::new();
    fonts
        .add_font_file(&deva_path, 0, Vec::new())
        .expect("Devanagari system font");

    let mut shaper = TextShaper::new();
    let family = ShapingFamilyKey::regular(0);

    // क्ष = क + ् (virama) + ष (3 scalars -> single conjunct glyph!)
    let conjunct = "क्ष";
    assert_eq!(conjunct.chars().count(), 3);
    let shaped_conjunct = shaper.shape_line(&fonts, family, conjunct, &ShapingOptions::new());
    assert!(
        shaped_conjunct.glyphs.len() < 3,
        "Devanagari conjunct क्ष should ligate/reduce from 3 scalars: {:?}",
        shaped_conjunct.glyphs
    );
    assert!(shaped_conjunct.glyphs.iter().all(|g| matches!(
        g.kind,
        ShapedGlyphKind::Outline { glyph_id, .. } if glyph_id != 0
    )));

    // Full phrase with conjuncts + pre-base short-i vowel sign (हिन्दी).
    let phrase = "नमस्ते क्षत्रिय हिन्दी";
    let shaped_phrase = shaper.shape_line(&fonts, family, phrase, &ShapingOptions::new());
    assert!(!shaped_phrase.has_rtl);
    assert!(shaped_phrase.total_advance_em > 4.0);
    for glyph in &shaped_phrase.glyphs {
        assert!(
            matches!(glyph.kind, ShapedGlyphKind::Outline { glyph_id, .. } if glyph_id != 0),
            "unexpected .notdef in Devanagari phrase: {glyph:?}"
        );
    }
}

#[test]
fn thai_stacked_vowel_and_tone_marks() {
    let Some(thai_path) = find_system_font(THAI_SYSTEM_FONT_CANDIDATES) else {
        eprintln!("SKIP thai_stacked_vowel_and_tone_marks: no host Thai font");
        return;
    };
    let mut fonts = LoadedFontSet::new();
    fonts
        .add_font_file(&thai_path, 0, Vec::new())
        .expect("Thai system font");

    let mut shaper = TextShaper::new();
    let family = ShapingFamilyKey::regular(0);

    let thai_text = "น้ำจิ้ม ปีใหม่ กี๊";
    let shaped = shaper.shape_line(&fonts, family, thai_text, &ShapingOptions::new());
    assert!(!shaped.has_rtl);
    assert!(shaped.total_advance_em > 3.0);
    for glyph in &shaped.glyphs {
        assert!(
            matches!(glyph.kind, ShapedGlyphKind::Outline { glyph_id, .. } if glyph_id != 0),
            "unexpected .notdef in Thai text: {glyph:?}"
        );
    }

    // "กี๊" (ก + ี + ๊): stacked above-vowel + tone mark must produce zero-advance marks
    // with GPOS vertical/horizontal adjustment (not colliding blindly).
    let stacked_thai = shaper.shape_line(&fonts, family, "กี๊", &ShapingOptions::new());
    assert_eq!(stacked_thai.glyphs.len(), 3);
    assert_eq!(stacked_thai.glyphs[1].advance_em, 0.0);
    assert_eq!(stacked_thai.glyphs[2].advance_em, 0.0);
    assert!(
        stacked_thai.glyphs[2].vertical_offset_em > stacked_thai.glyphs[1].vertical_offset_em
            || stacked_thai.glyphs[2].vertical_offset_em != 0.0
            || stacked_thai.glyphs[2].x_offset_em != 0.0,
        "expected stacked Thai tone mark GPOS positioning: {:?}",
        stacked_thai.glyphs
    );
}

#[test]
fn cjk_recursive_multifont_fallback_and_dynamic_os_fallback() {
    let Some(cjk_path) = find_system_font(CJK_SYSTEM_FONT_CANDIDATES) else {
        eprintln!(
            "SKIP cjk_recursive_multifont_fallback_and_dynamic_os_fallback: no host CJK font"
        );
        return;
    };

    let mut fonts = LoadedFontSet::new();
    let latin_font_index = fonts
        .add_font_file(bundled_noto_sans_path(), 0, Vec::new())
        .expect("Noto Sans primary");
    let cjk_font_index = fonts
        .add_font_file(&cjk_path, 0, Vec::new())
        .expect("CJK system fallback");

    let mut shaper = TextShaper::new();
    let family = ShapingFamilyKey::regular(0);

    let mixed = "Hello 世界 日本語 World";
    let shaped = shaper.shape_line(&fonts, family, mixed, &ShapingOptions::new());
    assert!(!shaped.has_rtl);
    assert!(shaped.total_advance_em > 8.0);

    let mut saw_latin_font = false;
    let mut saw_cjk_font = false;
    for glyph in &shaped.glyphs {
        match glyph.kind {
            ShapedGlyphKind::Outline {
                font_index,
                glyph_id,
            } => {
                assert_ne!(
                    glyph_id, 0,
                    "unexpected .notdef in CJK mixed line: {glyph:?}"
                );
                if font_index == latin_font_index {
                    saw_latin_font = true;
                } else if font_index == cjk_font_index {
                    saw_cjk_font = true;
                }
            }
            ShapedGlyphKind::Emoji { .. } => panic!("unexpected emoji in CJK mixed line"),
        }
    }
    assert!(saw_latin_font, "expected Latin runs to use primary font");
    assert!(
        saw_cjk_font,
        "expected CJK runs to fall back to NotoSansCJK"
    );

    // Also verify DynamicFontSource lazy OS fallback discovery on miss!
    let mut lazy_fonts = LoadedFontSet::new();
    lazy_fonts
        .add_font_file(bundled_noto_sans_path(), 0, Vec::new())
        .expect("primary only");
    let cjk_path_clone = cjk_path.clone();
    lazy_fonts.set_dynamic_fallback_hook(move |codepoint, font_set| {
        if ('\u{4E00}'..='\u{9FFF}').contains(&codepoint) {
            font_set.add_font_file(&cjk_path_clone, 0, Vec::new()).ok()
        } else {
            None
        }
    });
    assert_eq!(lazy_fonts.face_count(), 1);
    let dynamic_shaped = shaper.shape_line_with_dynamic_fallback(
        &mut lazy_fonts,
        family,
        "Rust 世界",
        &ShapingOptions::new(),
    );
    assert_eq!(lazy_fonts.face_count(), 2);
    assert!(dynamic_shaped.glyphs.iter().all(|g| matches!(
        g.kind,
        ShapedGlyphKind::Outline { glyph_id, .. } if glyph_id != 0
    )));
}

#[test]
fn emoji_zwj_skin_tone_flag_keycap_vs16_and_vs15_routing() {
    let mut fonts = load_multiscript_font_set();
    let emoji_clusters = ["👨‍👩‍👧‍👦", "👍🏽", "🇺🇸", "1️⃣", "❤️", "🔥", "❤"];
    fonts.set_emoji_matcher(move |cluster| emoji_clusters.contains(&cluster), Some(1.15));

    let mut shaper = TextShaper::new();
    let family = ShapingFamilyKey::regular(0);

    let text = "Hi 👨‍👩‍👧‍👦 👍🏽 🇺🇸 1️⃣ ❤️ ❤\u{FE0E} ok";
    let shaped = shaper.shape_line(&fonts, family, text, &ShapingOptions::new());

    let emitted_emojis: Vec<(&str, f32)> = shaped
        .glyphs
        .iter()
        .filter_map(|glyph| match &glyph.kind {
            ShapedGlyphKind::Emoji { cluster_text } => {
                Some((cluster_text.as_str(), glyph.advance_em))
            }
            ShapedGlyphKind::Outline { .. } => None,
        })
        .collect();

    assert_eq!(
        emitted_emojis,
        vec![
            ("👨‍👩‍👧‍👦", 1.15),
            ("👍🏽", 1.15),
            ("🇺🇸", 1.15),
            ("1️⃣", 1.15),
            ("❤️", 1.15),
        ],
        "expected ZWJ, skin-tone, flag, keycap, and VS16 heart to route to Emoji while VS15 heart stays Outline"
    );

    // Verify VS15 text-presentation heart (`❤\u{FE0E}`) stayed Outline!
    let vs15_byte = text.find("❤\u{FE0E}").expect("VS15 heart");
    let vs15_glyph = shaped
        .glyphs
        .iter()
        .find(|glyph| glyph.cluster_byte_start == vs15_byte)
        .expect("VS15 heart glyph");
    assert!(
        matches!(vs15_glyph.kind, ShapedGlyphKind::Outline { glyph_id, .. } if glyph_id != 0),
        "VS15 heart must route to monochrome Outline, got {:?}",
        vs15_glyph.kind
    );

    // Verify emoji inside an RTL line preserves monotonic logical cluster order AND visual order!
    let rtl_emoji = "שלום 🔥 עולם";
    let shaped_rtl = shaper.shape_line(&fonts, family, rtl_emoji, &ShapingOptions::new());
    assert!(shaped_rtl.has_rtl);
    for pair in shaped_rtl.glyphs.windows(2) {
        assert!(pair[0].cluster_byte_start <= pair[1].cluster_byte_start);
    }
    let emoji_glyph = shaped_rtl
        .glyphs
        .iter()
        .find(
            |g| matches!(&g.kind, ShapedGlyphKind::Emoji { cluster_text } if cluster_text == "🔥"),
        )
        .expect("emoji in RTL line");
    let first_word_glyph = &shaped_rtl.glyphs[0];
    let last_word_glyph = shaped_rtl.glyphs.last().expect("last glyph");
    assert!(
        last_word_glyph.pen_x_em < emoji_glyph.pen_x_em
            && emoji_glyph.pen_x_em < first_word_glyph.pen_x_em,
        "emoji should sit visually between RTL words: last={} < emoji={} < first={}",
        last_word_glyph.pen_x_em,
        emoji_glyph.pen_x_em,
        first_word_glyph.pen_x_em
    );
}

#[test]
fn zalgo_30_mark_towers_single_font_and_no_mkmk_font() {
    // Use base `'q'` (no Unicode NFC precomposed `q-acute`) so HarfBuzz keeps 1 base + 30
    // separate mark glyphs = 31 glyphs total, AND also verify NFC-composing `'A' + 30 acute`.
    let mut zalgo_above = String::from("q");
    for _ in 0..30 {
        zalgo_above.push('\u{0301}'); // Combining Acute Accent (CCC 230)
    }

    let mut zalgo_above_nfc = String::from("A");
    for _ in 0..30 {
        zalgo_above_nfc.push('\u{0301}');
    }

    let mut zalgo_below = String::from("g");
    for _ in 0..15 {
        zalgo_below.push('\u{0323}'); // Combining Dot Below (CCC 220)
    }

    let mut zalgo_mixed = String::from("q");
    zalgo_mixed.push('\u{0336}'); // Combining Long Stroke Overlay (CCC 1)
    for step in 0..30 {
        // Cycle across several CCC 230 marks so we exercise heterogeneous above stacking too!
        let mark = match step % 4 {
            0 => '\u{0300}',
            1 => '\u{0301}',
            2 => '\u{0302}',
            _ => '\u{0308}',
        };
        zalgo_mixed.push(mark);
    }

    // 1. Font WITH native GPOS mark + mkmk (Noto Sans / DejaVu Sans).
    let noto_fonts = load_noto_sans_set();
    let mut shaper = TextShaper::new();
    let family = ShapingFamilyKey::regular(0);

    let shaped_above = shaper.shape_line(&noto_fonts, family, &zalgo_above, &ShapingOptions::new());
    assert_eq!(
        shaped_above.glyphs.len(),
        31,
        "1 base + 30 separate mark glyphs"
    );
    // All 30 acute marks share ONE glyph_id (O(1) atlas VRAM!).
    let first_mark_kind = shaped_above.glyphs[1].kind.clone();
    assert!(shaped_above.glyphs[1..]
        .iter()
        .all(|g| g.kind == first_mark_kind));
    // Vertical offset must accumulate strictly monotonically upward without clamping!
    for pair in shaped_above.glyphs[1..].windows(2) {
        assert!(
            pair[1].vertical_offset_em > pair[0].vertical_offset_em,
            "30-mark Zalgo above tower must climb strictly monotonically: {} -> {}",
            pair[0].vertical_offset_em,
            pair[1].vertical_offset_em
        );
    }
    let top_offset = shaped_above
        .glyphs
        .last()
        .expect("top mark")
        .vertical_offset_em;
    assert!(
        top_offset > 3.0 && top_offset.is_finite(),
        "expected towering unclamped vertical_offset_em (> 3.0 em), got {top_offset}"
    );

    // NFC-composing base `'A' + 30 acute`: `'Á'` + 29 acute marks = 30 glyphs, still strictly climbing!
    let shaped_nfc = shaper.shape_line(
        &noto_fonts,
        family,
        &zalgo_above_nfc,
        &ShapingOptions::new(),
    );
    assert_eq!(shaped_nfc.glyphs.len(), 30);
    for pair in shaped_nfc.glyphs[1..].windows(2) {
        assert!(pair[1].vertical_offset_em > pair[0].vertical_offset_em);
    }

    let shaped_below = shaper.shape_line(&noto_fonts, family, &zalgo_below, &ShapingOptions::new());
    assert_eq!(shaped_below.glyphs.len(), 16);
    for pair in shaped_below.glyphs[1..].windows(2) {
        assert!(
            pair[1].vertical_offset_em < pair[0].vertical_offset_em,
            "15-mark Zalgo below tower must descend strictly monotonically: {} -> {}",
            pair[0].vertical_offset_em,
            pair[1].vertical_offset_em
        );
    }
    let bottom_offset = shaped_below
        .glyphs
        .last()
        .expect("bottom mark")
        .vertical_offset_em;
    assert!(
        bottom_offset < -1.5 && bottom_offset.is_finite(),
        "expected deep unclamped negative vertical_offset_em (< -1.5 em), got {bottom_offset}"
    );

    // 2. Font WITHOUT GPOS mkmk (Cousine-Regular.ttf only has `mark`, no `mkmk`):
    //    must STILL accumulate monotonically across 30 stacked marks via synthetic CCC stacking!
    let mut cousine = LoadedFontSet::new();
    cousine
        .add_font_file(
            assets_fonts_dir().join("Cousine-Regular.ttf"),
            0,
            Vec::new(),
        )
        .expect("Cousine-Regular.ttf");
    let shaped_cousine = shaper.shape_line(&cousine, family, &zalgo_above, &ShapingOptions::new());
    assert_eq!(shaped_cousine.glyphs.len(), 31);
    for pair in shaped_cousine.glyphs[1..].windows(2) {
        assert!(
            pair[1].vertical_offset_em > pair[0].vertical_offset_em,
            "no-mkmk font must synthesize strictly monotonic Zalgo stacking: {} -> {}",
            pair[0].vertical_offset_em,
            pair[1].vertical_offset_em
        );
    }
    assert!(
        shaped_cousine
            .glyphs
            .last()
            .expect("top")
            .vertical_offset_em
            > 3.0,
        "expected > 3.0 em tower in no-mkmk font"
    );

    // Mixed overlay + 30 heterogeneous above marks must never panic or produce NaN.
    let shaped_mixed = shaper.shape_line(&noto_fonts, family, &zalgo_mixed, &ShapingOptions::new());
    assert_eq!(shaped_mixed.glyphs.len(), 32);
    assert!(shaped_mixed
        .glyphs
        .iter()
        .all(|g| g.vertical_offset_em.is_finite() && g.x_position_em.is_finite()));
}

#[test]
fn zalgo_cross_font_combining_mark_stacking_30_marks() {
    // Primary font `MonaspaceNeonVar.ttf` covers ASCII `'A'` but does NOT cover `U+1DC4`
    // (Combining Macron-Acute, CCC 230) or `U+0353` (Combining X Below, CCC 220); `DejaVuSans.ttf`
    // covers both! This exercises true cross-font combining-mark fallback + UCD CCC stacking.
    let dir = assets_fonts_dir();
    let mut fonts = LoadedFontSet::new();
    let primary_index = fonts
        .add_font_file(dir.join("MonaspaceNeonVar.ttf"), 0, Vec::new())
        .expect("MonaspaceNeonVar");
    let fallback_index = fonts
        .add_font_file(dir.join("DejaVuSans.ttf"), 0, Vec::new())
        .expect("DejaVuSans");

    // Verify precondition so test can never go vacuous!
    let primary_parsed =
        FontRef::from_index(fonts.font_face(primary_index).unwrap().font_bytes, 0).unwrap();
    let fallback_parsed =
        FontRef::from_index(fonts.font_face(fallback_index).unwrap().font_bytes, 0).unwrap();
    use skrifa::MetadataProvider;
    assert!(primary_parsed.charmap().map('A').is_some());
    assert!(primary_parsed.charmap().map('\u{1DC4}').is_none());
    assert!(primary_parsed.charmap().map('\u{0353}').is_none());
    assert!(fallback_parsed.charmap().map('\u{1DC4}').is_some());
    assert!(fallback_parsed.charmap().map('\u{0353}').is_some());

    let mut cross_font_above = String::from("A");
    for _ in 0..30 {
        cross_font_above.push('\u{1DC4}'); // CCC 230 above mark missing from Monaspace!
    }
    let mut cross_font_below = String::from("A");
    for _ in 0..15 {
        cross_font_below.push('\u{0353}'); // CCC 220 below mark missing from Monaspace!
    }

    let mut shaper = TextShaper::new();
    let family = ShapingFamilyKey::regular(0);

    let shaped_above = shaper.shape_line(&fonts, family, &cross_font_above, &ShapingOptions::new());
    assert_eq!(shaped_above.glyphs.len(), 31);
    assert!(
        matches!(shaped_above.glyphs[0].kind, ShapedGlyphKind::Outline { font_index, glyph_id } if font_index == primary_index && glyph_id != 0),
        "base 'A' must stay in primary font"
    );
    for glyph in &shaped_above.glyphs[1..] {
        assert!(
            matches!(glyph.kind, ShapedGlyphKind::Outline { font_index, glyph_id } if font_index == fallback_index && glyph_id != 0),
            "fallback combining mark must come from fallback font: {glyph:?}"
        );
        assert_eq!(glyph.advance_em, 0.0, "cross-font mark must have 0 advance");
    }
    for pair in shaped_above.glyphs[1..].windows(2) {
        assert!(
            pair[1].vertical_offset_em > pair[0].vertical_offset_em,
            "cross-font Zalgo above marks must stack strictly monotonically upward: {} -> {}",
            pair[0].vertical_offset_em,
            pair[1].vertical_offset_em
        );
    }
    assert!(
        shaped_above.glyphs.last().unwrap().vertical_offset_em > 4.0,
        "expected towering cross-font Zalgo > 4.0 em"
    );

    let shaped_below = shaper.shape_line(&fonts, family, &cross_font_below, &ShapingOptions::new());
    assert_eq!(shaped_below.glyphs.len(), 16);
    for pair in shaped_below.glyphs[1..].windows(2) {
        assert!(
            pair[1].vertical_offset_em < pair[0].vertical_offset_em,
            "cross-font Zalgo below marks must stack strictly monotonically downward: {} -> {}",
            pair[0].vertical_offset_em,
            pair[1].vertical_offset_em
        );
    }
    assert!(
        shaped_below.glyphs.last().unwrap().vertical_offset_em < -2.0,
        "expected deep cross-font Zalgo < -2.0 em"
    );
}

#[test]
fn cache_matches_uncached_bit_for_bit_across_multiscript_and_long_lines() {
    let mut fonts = load_multiscript_font_set();
    fonts.set_emoji_matcher(|cluster| matches!(cluster, "🔥" | "👨‍👩‍👧‍👦" | "🇺🇸"), Some(1.0));

    let mut shaper = TextShaper::new();
    let family = ShapingFamilyKey::regular(0);

    // Long pure-LTR sentences (> 128 bytes) repeating words so chunk cache hits are exercised!
    let long_latin_a = "AVATAR Typography office waffle To Wa T. shaping performance across long repeated words office waffle AVATAR Typography shaping performance across long repeated words office waffle AVATAR.";
    let long_latin_b = "AVATAR Typography office waffle To Wa T. another long line reusing cached words office waffle AVATAR Typography shaping performance across long repeated words office waffle.";
    assert!(long_latin_a.len() > 128);
    assert!(long_latin_b.len() > 128);

    let zalgo_short = format!("Z{}", "\u{0301}".repeat(20));

    let corpus: Vec<&str> = vec![
        "",
        "hello",
        "AVATAR To Wa T. fi fl ffi",
        "  leading and  double  spaces  ",
        "space plus mark: a \u{0301}b",
        long_latin_a,
        long_latin_b,
        "مَرْحَبًا بِالْعَالَمِ 12345",
        "שָׁלוֹם 12345 Rust עוֹלָם",
        "नमस्ते क्षत्रिय हिन्दी",
        "น้ำจิ้ม ปีใหม่ กี๊",
        "Hello 世界 日本語 World 🔥 👨‍👩‍👧‍👦 🇺🇸",
        &zalgo_short,
    ];

    let default_options = ShapingOptions::new();
    let no_liga_options =
        ShapingOptions::new().with_features([OpenTypeFeature::disabled(*b"liga")]);

    for &options in &[&default_options, &no_liga_options] {
        for &sample in &corpus {
            let uncached = shaper.shape_line_uncached(&fonts, family, sample, options);
            let cached_first = shaper.shape_line(&fonts, family, sample, options);
            let cached_second = shaper.shape_line(&fonts, family, sample, options);

            assert!(
                cached_first.bit_equals(&uncached),
                "first cached shape differed from uncached for {sample:?}"
            );
            assert!(
                cached_second.bit_equals(&uncached),
                "second cached shape differed from uncached for {sample:?}"
            );
        }
    }

    let stats_after = shaper.cache_stats();
    assert!(
        stats_after.line_cache_hits >= corpus.len() as u64,
        "expected whole-line cache hits, got {stats_after:?}"
    );

    // Explicitly verify space-neutral chunk splitting triggers on a space-neutral font
    // (Cousine-Regular.ttf has no space lookups) and matches uncached bit-for-bit!
    let mut cousine_fonts = LoadedFontSet::new();
    cousine_fonts
        .add_font_file(
            assets_fonts_dir().join("Cousine-Regular.ttf"),
            0,
            Vec::new(),
        )
        .expect("Cousine-Regular");
    let cousine_ref =
        FontRef::from_index(cousine_fonts.font_face(0).unwrap().font_bytes, 0).unwrap();
    assert!(
        font_space_is_shaping_neutral(&cousine_ref),
        "Cousine-Regular space glyph should be shaping-neutral"
    );

    let mut chunk_shaper = TextShaper::new();
    let uncached_a =
        chunk_shaper.shape_line_uncached(&cousine_fonts, family, long_latin_a, &default_options);
    let uncached_b =
        chunk_shaper.shape_line_uncached(&cousine_fonts, family, long_latin_b, &default_options);
    let cached_a = chunk_shaper.shape_line(&cousine_fonts, family, long_latin_a, &default_options);
    let cached_b = chunk_shaper.shape_line(&cousine_fonts, family, long_latin_b, &default_options);
    assert!(cached_a.bit_equals(&uncached_a));
    assert!(cached_b.bit_equals(&uncached_b));

    let chunk_stats = chunk_shaper.cache_stats();
    assert!(
        chunk_stats.chunk_cache_hits > 0 && chunk_stats.chunk_cache_misses > 0,
        "expected non-vacuous word-chunk cache hits and misses on long space-neutral lines, got {chunk_stats:?}"
    );

    // Also verify MonaspaceNeonVar (with calt) stays bit-equal cached vs uncached even on long lines!
    let mut monaspace = LoadedFontSet::new();
    monaspace
        .add_font_file(
            assets_fonts_dir().join("MonaspaceNeonVar.ttf"),
            0,
            Vec::new(),
        )
        .expect("MonaspaceNeonVar");
    let prog_long = "let arrow = x -> y => z === 0; let arrow = x -> y => z === 0; let arrow = x -> y => z === 0; let arrow = x -> y => z === 0; let arrow = x -> y => z === 0;";
    let prog_opts = ShapingOptions::new().with_programming_ligatures();
    let mono_uncached = chunk_shaper.shape_line_uncached(&monaspace, family, prog_long, &prog_opts);
    let mono_cached = chunk_shaper.shape_line(&monaspace, family, prog_long, &prog_opts);
    assert!(mono_cached.bit_equals(&mono_uncached));

    // Routing epoch bump must invalidate line and chunk caches automatically!
    cousine_fonts.bump_routing_epoch();
    let _ = chunk_shaper.shape_line(&cousine_fonts, family, "fresh", &default_options);
    assert_eq!(chunk_shaper.cache_stats().cached_line_entries, 1);
}

#[test]
fn layout_helpers_caret_ligature_subdivision_hit_test_wrap_and_ellipsis() {
    let fonts = load_noto_sans_set();
    let mut shaper = TextShaper::new();
    let family = ShapingFamilyKey::regular(0);
    let options = ShapingOptions::new();

    // 1. Ligature proportional subdivision on "office" ("ffi" at bytes 1..4).
    let word = "office";
    let shaped = shaper.shape_line(&fonts, family, word, &options);
    let x0 = shaped.caret_x_em(word, 0);
    let x1 = shaped.caret_x_em(word, 1);
    let x2 = shaped.caret_x_em(word, 2);
    let x3 = shaped.caret_x_em(word, 3);
    let x4 = shaped.caret_x_em(word, 4);
    let x6 = shaped.caret_x_em(word, 6);
    assert_eq!(x0, 0.0);
    assert!(x0 < x1 && x1 < x2 && x2 < x3 && x3 < x4 && x4 < x6);
    // Equal 1/3 steps inside "ffi" ligature:
    let step_1 = x2 - x1;
    let step_2 = x3 - x2;
    let step_3 = x4 - x3;
    assert!((step_1 - step_2).abs() < 1e-4 && (step_2 - step_3).abs() < 1e-4);

    // Hit-testing each ligature caret position recovers the exact byte offset!
    for (byte_offset, expected_x) in [(0, x0), (1, x1), (2, x2), (3, x3), (4, x4), (6, x6)] {
        assert_eq!(
            shaped.hit_byte_at_x_em(word, expected_x),
            byte_offset,
            "hit_byte_at_x_em({expected_x}) should round-trip to byte {byte_offset}"
        );
    }

    // Multi-byte UTF-8 non-boundary offset snaps safely without panicking.
    let utf8_word = "café";
    let mid_accent_caret = shaped.caret_x_em(utf8_word, 4); // inside 'é' (bytes 3..5)
    assert!(mid_accent_caret.is_finite());

    // 2. Word & grapheme wrapping (`wrap_lines_em`).
    let empty_wrapped = shaper.wrap_lines_em(&fonts, family, "", 10.0, &options);
    assert_eq!(empty_wrapped.len(), 1);
    assert_eq!(empty_wrapped[0].byte_range, 0..0);
    assert_eq!(empty_wrapped[0].width_em, 0.0);

    let paragraph =
        "The quick brown fox jumps over the official waffle.\nSecond\r\nThird line here";
    let max_width_em = 8.0;
    let wrapped = shaper.wrap_lines_em(&fonts, family, paragraph, max_width_em, &options);
    assert!(
        wrapped.len() >= 5,
        "expected multiple wrapped lines: {wrapped:?}"
    );
    for line in &wrapped {
        let slice = line.slice(paragraph);
        let actual_width = shaper
            .shape_line(&fonts, family, slice, &options)
            .total_advance_em;
        assert_eq!(
            line.width_em.to_bits(),
            actual_width.to_bits(),
            "wrapped line width must equal exact shaped width for {slice:?}"
        );
        assert!(
            line.width_em <= max_width_em + 1e-5,
            "wrapped line {slice:?} ({}) exceeded max_width_em ({max_width_em})",
            line.width_em
        );
    }

    // Oversized ligature word broken mid-word across `is_unsafe_to_break` ("official"):
    let narrow_max = 1.6;
    let narrow_wrapped = shaper.wrap_lines_em(&fonts, family, "official", narrow_max, &options);
    assert!(narrow_wrapped.len() >= 2);
    let reconstructed: String = narrow_wrapped
        .iter()
        .map(|line| line.slice("official"))
        .collect();
    assert_eq!(reconstructed, "official");
    for line in &narrow_wrapped {
        assert!(
            line.width_em <= narrow_max + 1e-5,
            "broken ligature line {:?} ({}) exceeded narrow_max ({narrow_max})",
            line.slice("official"),
            line.width_em
        );
    }

    // 3. Exact em-width ellipsis truncation (`truncate_with_ellipsis_em`).
    let label = "AVATAR official café";
    let full_width = shaper
        .shape_line(&fonts, family, label, &options)
        .total_advance_em;

    let borrowed =
        shaper.truncate_with_ellipsis_em(&fonts, family, label, full_width + 0.1, &options);
    assert!(matches!(borrowed, Cow::Borrowed(slice) if slice == label));

    // Infinity budget never truncates and never wraps; zero / negative / NaN budgets truncate to
    // "" and wrap to 1 grapheme cluster per line (matching `glyph-ui::TextMeasure`).
    let inf_truncated =
        shaper.truncate_with_ellipsis_em(&fonts, family, label, f32::INFINITY, &options);
    assert!(matches!(inf_truncated, Cow::Borrowed(slice) if slice == label));
    let nan_truncated = shaper.truncate_with_ellipsis_em(&fonts, family, label, f32::NAN, &options);
    assert_eq!(nan_truncated.as_ref(), "");
    let neg_truncated = shaper.truncate_with_ellipsis_em(&fonts, family, label, -1.0, &options);
    assert_eq!(neg_truncated.as_ref(), "");

    let inf_wrapped = shaper.wrap_lines_em(&fonts, family, "hello world", f32::INFINITY, &options);
    assert_eq!(inf_wrapped.len(), 1);
    assert_eq!(inf_wrapped[0].slice("hello world"), "hello world");

    for degenerate_budget in [0.0_f32, -2.0, f32::NAN] {
        let single_graphemes =
            shaper.wrap_lines_em(&fonts, family, "aé!", degenerate_budget, &options);
        let slices: Vec<&str> = single_graphemes
            .iter()
            .map(|line| line.slice("aé!"))
            .collect();
        assert_eq!(
            slices,
            vec!["a", "é", "!"],
            "degenerate wrap budget {degenerate_budget:?} must emit 1 grapheme cluster per line"
        );
    }

    // Trailing whitespace before the truncation cut is trimmed before appending `…`.
    let spaced = "alpha     beta";
    let alpha_plus_ellipsis = shaper
        .shape_line(&fonts, family, "alpha   \u{2026}", &options)
        .total_advance_em;
    let trimmed_truncated =
        shaper.truncate_with_ellipsis_em(&fonts, family, spaced, alpha_plus_ellipsis, &options);
    assert_eq!(
        trimmed_truncated.as_ref(),
        "alpha\u{2026}",
        "trailing whitespace before ellipsis must be trimmed"
    );

    let zero_budget = shaper.truncate_with_ellipsis_em(&fonts, family, label, 0.0, &options);
    assert_eq!(zero_budget.as_ref(), "");

    let tiny_budget = shaper.truncate_with_ellipsis_em(&fonts, family, label, 0.05, &options);
    assert_eq!(tiny_budget.as_ref(), "");

    for budget in [1.5_f32, 3.0, 5.0, 7.5] {
        let truncated = shaper.truncate_with_ellipsis_em(&fonts, family, label, budget, &options);
        assert!(
            truncated.ends_with('\u{2026}'),
            "expected ellipsis at budget {budget}, got {truncated:?}"
        );
        let measured = shaper
            .shape_line(&fonts, family, &truncated, &options)
            .total_advance_em;
        assert!(
            measured <= budget + 1e-5,
            "truncated {truncated:?} ({measured} em) exceeded budget {budget} em"
        );
    }
}

#[test]
fn long_space_neutral_line_with_cross_font_zalgo_matches_uncached_bit_for_bit() {
    // MesloLGS-NF-Mono (primary) and Cousine-Regular (fallback) are BOTH space-neutral, so a
    // >128-byte line enters `try_shape_long_line_via_chunks`. MesloLGS misses U+0350 (CCC 230),
    // which falls back to Cousine and triggers cross-font synthetic positioning
    // (`!exact_font_unit_origin`). Cached output must still match uncached bit-for-bit!
    let dir = assets_fonts_dir();
    let mut fonts = LoadedFontSet::new();
    let primary_index = fonts
        .add_font_file(dir.join("MesloLGS-NF-Mono.ttf"), 0, Vec::new())
        .expect("MesloLGS-NF-Mono");
    let fallback_index = fonts
        .add_font_file(dir.join("Cousine-Regular.ttf"), 0, Vec::new())
        .expect("Cousine-Regular");

    let primary_face =
        FontRef::from_index(fonts.font_face(primary_index).unwrap().font_bytes, 0).unwrap();
    let fallback_face =
        FontRef::from_index(fonts.font_face(fallback_index).unwrap().font_bytes, 0).unwrap();
    assert!(font_space_is_shaping_neutral(&primary_face));
    assert!(font_space_is_shaping_neutral(&fallback_face));

    let zalgo_word = format!("A{}", "\u{0350}".repeat(15));
    let long_line = format!(
        "prefix words to force long line caching beyond one hundred twenty eight bytes before the tower {zalgo_word} and repeated trailing words prefix words to force long line caching {zalgo_word}"
    );
    assert!(long_line.len() > 128);

    let mut shaper = TextShaper::new();
    let family = ShapingFamilyKey::regular(0);
    let options = ShapingOptions::new();

    let uncached = shaper.shape_line_uncached(&fonts, family, &long_line, &options);
    let cached_first = shaper.shape_line(&fonts, family, &long_line, &options);
    let cached_second = shaper.shape_line(&fonts, family, &long_line, &options);

    assert!(
        cached_first.bit_equals(&uncached),
        "long space-neutral line with cross-font Zalgo must match uncached bit-for-bit"
    );
    assert!(cached_second.bit_equals(&uncached));
    assert!(
        cached_first
            .glyphs
            .iter()
            .any(|glyph| matches!(glyph.kind, ShapedGlyphKind::Outline { font_index, .. } if font_index == fallback_index)),
        "precondition: cross-font fallback mark must have been emitted"
    );
}

#[test]
fn dejavu_sans_latin_and_arabic_sanity() {
    let fonts = load_dejavu_sans_set();
    let mut shaper = TextShaper::new();
    let family = ShapingFamilyKey::regular(0);

    let shaped = shaper.shape_line(&fonts, family, "fi AVATAR مرحبا", &ShapingOptions::new());
    assert!(shaped.has_rtl);
    assert!(shaped.total_advance_em > 4.0);
    for pair in shaped.glyphs.windows(2) {
        assert!(pair[0].cluster_byte_start <= pair[1].cluster_byte_start);
    }

    // Verify Arabic Lam-Alef ("لا") RTL ligature caret subdivision and hit-testing.
    let lam_alef = "لا";
    let shaped_lam_alef = shaper.shape_line(&fonts, family, lam_alef, &ShapingOptions::new());
    assert!(shaped_lam_alef.has_rtl);
    let caret_start = shaped_lam_alef.caret_x_em(lam_alef, 0);
    let caret_middle = shaped_lam_alef.caret_x_em(lam_alef, 2);
    let caret_end = shaped_lam_alef.caret_x_em(lam_alef, 4);
    assert!(
        caret_start > caret_middle && caret_middle > caret_end,
        "RTL Lam-Alef carets must progress right-to-left: start={caret_start} > mid={caret_middle} > end={caret_end}"
    );
    assert_eq!(shaped_lam_alef.hit_byte_at_x_em(lam_alef, caret_start), 0);
    assert_eq!(shaped_lam_alef.hit_byte_at_x_em(lam_alef, caret_middle), 2);
    assert_eq!(shaped_lam_alef.hit_byte_at_x_em(lam_alef, caret_end), 4);
}

#[test]
fn rtl_cross_font_zalgo_preserves_base_first_and_monotonic_stacking() {
    let Some(hebrew_path) = find_system_font(HEBREW_SYSTEM_FONT_CANDIDATES) else {
        eprintln!(
            "SKIP rtl_cross_font_zalgo_preserves_base_first_and_monotonic_stacking: no host Hebrew font"
        );
        return;
    };
    let mut fonts = LoadedFontSet::new();
    let hebrew_font_index = fonts
        .add_font_file(&hebrew_path, 0, Vec::new())
        .expect("Hebrew system font");
    let latin_mark_font_index = fonts
        .add_font_file(assets_fonts_dir().join("DejaVuSans.ttf"), 0, Vec::new())
        .expect("DejaVuSans");

    // Hebrew Alef (`א`) is covered by NotoSansHebrew, while `U+1DC4` (CCC 230 Latin combining mark)
    // is absent from NotoSansHebrew and falls back to DejaVuSans inside an RTL run!
    let mut rtl_zalgo = String::from("א");
    for _ in 0..20 {
        rtl_zalgo.push('\u{1DC4}');
    }

    let mut shaper = TextShaper::new();
    let shaped = shaper.shape_line(
        &fonts,
        ShapingFamilyKey::regular(0),
        &rtl_zalgo,
        &ShapingOptions::new(),
    );
    assert!(shaped.has_rtl);
    assert_eq!(shaped.glyphs.len(), 21);
    assert!(
        matches!(shaped.glyphs[0].kind, ShapedGlyphKind::Outline { font_index, glyph_id } if font_index == hebrew_font_index && glyph_id != 0),
        "RTL cross-font Zalgo must emit base Hebrew glyph FIRST after logical reordering"
    );
    for glyph in &shaped.glyphs[1..] {
        assert!(matches!(
            glyph.kind,
            ShapedGlyphKind::Outline { font_index, glyph_id }
                if font_index == latin_mark_font_index && glyph_id != 0
        ));
    }
    for pair in shaped.glyphs[1..].windows(2) {
        assert!(
            pair[1].vertical_offset_em > pair[0].vertical_offset_em,
            "RTL cross-font Zalgo marks must climb strictly monotonically in logical order: {} -> {}",
            pair[0].vertical_offset_em,
            pair[1].vertical_offset_em
        );
    }
}

#[test]
fn dynamic_os_fallback_skips_routed_emoji_and_truncation_keeps_clusters_intact() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let mut fonts = load_noto_sans_set();
    fonts.set_emoji_matcher(|cluster| matches!(cluster, "🔥" | "👨‍👩‍👧‍👦"), Some(1.0));
    let probe_count = Arc::new(AtomicUsize::new(0));
    let probe_counter_clone = Arc::clone(&probe_count);
    fonts.set_dynamic_fallback_hook(move |_codepoint, _set| {
        probe_counter_clone.fetch_add(1, Ordering::Relaxed);
        None
    });

    let mut shaper = TextShaper::new();
    let family = ShapingFamilyKey::regular(0);
    let options = ShapingOptions::new();

    let emoji_line = "Hi 🔥 👨‍👩‍👧‍👦 ok";
    let _ = shaper.shape_line_with_dynamic_fallback(&mut fonts, family, emoji_line, &options);
    assert_eq!(
        probe_count.load(Ordering::Relaxed),
        0,
        "routed color emoji clusters must never trigger OS outline fallback probes"
    );

    // Truncation across ZWJ emoji must never split mid-cluster!
    // Each emoji is 1.0 em and `…` is ~0.8 em, so budget 1.95 em fits 1 full ZWJ family + `…`
    // out of 3 families (3.0 em total).
    let truncated = shaper.truncate_with_ellipsis_em(&fonts, family, "👨‍👩‍👧‍👦👨‍👩‍👧‍👦👨‍👩‍👧‍👦", 1.95, &options);
    assert!(truncated.ends_with('\u{2026}'));
    assert!(truncated.starts_with("👨‍👩‍👧‍👦"));
    assert_eq!(truncated.as_ref(), "👨‍👩‍👧‍👦\u{2026}");

    // Unicode UAX #15 canonical reordering + NFC composition:
    // 1. `"A\u{0301}\u{0323}"` canonically reorders to `A + dot_below(220) + acute(230)`, then
    //    NFC-composes `A + dot_below` -> `Ạ` (U+1EA0), leaving acute(230) ABOVE `Ạ`.
    // 2. `"q\u{0301}\u{0323}"` cannot NFC-compose, so canonical reordering emits
    //    `[q, dot_below(below baseline), acute(above x-height)]`!
    let glyph_drawn_top_em = |glyph: &glyph_shaper::ShapedGlyph| -> f32 {
        use skrifa::MetadataProvider;
        let ShapedGlyphKind::Outline {
            font_index,
            glyph_id,
        } = glyph.kind
        else {
            panic!("expected outline glyph");
        };
        let record = fonts.font_face(font_index).expect("font face");
        let parsed = FontRef::from_index(record.font_bytes, record.face_index).expect("parse");
        let bounds = parsed
            .glyph_metrics(
                skrifa::instance::Size::unscaled(),
                skrifa::instance::LocationRef::default(),
            )
            .bounds(skrifa::GlyphId::new(u32::from(glyph_id)))
            .expect("glyph bounds");
        glyph.vertical_offset_em + bounds.y_max / f32::from(record.units_per_em)
    };

    let shaped_nfc_mixed = shaper.shape_line(&fonts, family, "A\u{0301}\u{0323}", &options);
    assert_eq!(shaped_nfc_mixed.glyphs.len(), 2);
    assert!(
        glyph_drawn_top_em(&shaped_nfc_mixed.glyphs[1]) > 0.7,
        "remaining acute after NFC-composed Ạ must render above cap height"
    );

    let shaped_q_mixed = shaper.shape_line(&fonts, family, "q\u{0301}\u{0323}", &options);
    assert_eq!(shaped_q_mixed.glyphs.len(), 3);
    assert!(
        glyph_drawn_top_em(&shaped_q_mixed.glyphs[1]) <= 0.05,
        "canonically reordered dot-below on 'q' must render below baseline, got {}",
        glyph_drawn_top_em(&shaped_q_mixed.glyphs[1])
    );
    assert!(
        glyph_drawn_top_em(&shaped_q_mixed.glyphs[2]) > 0.6,
        "canonically reordered acute on 'q' must render above x-height, got {}",
        glyph_drawn_top_em(&shaped_q_mixed.glyphs[2])
    );
}

#[test]
fn chunk_cache_matches_uncached_on_mixed_script_noto_sans_and_grapheme_extenders() {
    let noto_fonts = load_noto_sans_set();
    let noto_ref = FontRef::from_index(noto_fonts.font_face(0).unwrap().font_bytes, 0).unwrap();
    assert!(
        font_space_is_shaping_neutral(&noto_ref),
        "bundled NotoSans-Variable.ttf space glyph must be shaping-neutral so chunk caching runs"
    );

    let mut cousine_fonts = LoadedFontSet::new();
    cousine_fonts
        .add_font_file(
            assets_fonts_dir().join("Cousine-Regular.ttf"),
            0,
            Vec::new(),
        )
        .expect("Cousine-Regular");

    let family = ShapingFamilyKey::regular(0);
    let options = ShapingOptions::new();

    // Regression D1: leading script-neutral punctuation after a non-Latin script run MUST keep
    // its whole-line script context so `"Awe"` does not spuriously kern across script runs!
    let mut noto_shaper = TextShaper::new();
    let d1_repro = format!("{}\"Awe\" end", "Я ".repeat(50));
    assert!(d1_repro.len() > 128);
    let d1_uncached = noto_shaper.shape_line_uncached(&noto_fonts, family, &d1_repro, &options);
    let d1_cached = noto_shaper.shape_line(&noto_fonts, family, &d1_repro, &options);
    assert!(
        d1_cached.bit_equals(&d1_uncached),
        "D1 regression: cached ({}) differed from uncached ({}) on mixed Cyrillic + quoted Latin",
        d1_cached.total_advance_em,
        d1_uncached.total_advance_em
    );
    assert!(
        noto_shaper.cache_stats().chunk_cache_hits > 0,
        "D9: D1 repro must actually exercise chunk cache hits, got {:?}",
        noto_shaper.cache_stats()
    );

    // Deterministic 200-line mixed Cyrillic/Latin/Greek/punctuation fuzz on NotoSans-Variable.
    let tokens = [
        "Я",
        "Ж",
        "Ω",
        "\"Awe\"",
        "'To'",
        "(Wa)",
        "T.",
        "AVATAR",
        "office",
        "—",
        "...",
        "\"V\"",
        "\"W\"",
        "Привет",
        "end",
    ];
    let mut lcg_state: u64 = 0x9E37_79B9_7F4A_7C15;
    let hits_before_fuzz = noto_shaper.cache_stats().chunk_cache_hits;
    for case_index in 0..200usize {
        let mut line = String::with_capacity(220);
        while line.len() < 165 {
            lcg_state = lcg_state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let token = tokens[((lcg_state >> 32) as usize) % tokens.len()];
            line.push_str(token);
            line.push(' ');
        }
        let uncached = noto_shaper.shape_line_uncached(&noto_fonts, family, &line, &options);
        let cached = noto_shaper.shape_line(&noto_fonts, family, &line, &options);
        assert!(
            cached.bit_equals(&uncached),
            "D1 fuzz case {case_index} mismatch on NotoSans-Variable for {line:?}"
        );
    }
    assert!(
        noto_shaper.cache_stats().chunk_cache_hits > hits_before_fuzz + 100,
        "D9: mixed-script NotoSans fuzz must record substantial chunk cache hits"
    );

    // Regression D2: space followed by ANY UAX #29 grapheme extender (emoji skin-tone modifier,
    // halfwidth voiced marks `\u{FF9E}`/`\u{FF9F}`, combining marks, spacing marks `Mc`, tag
    // chars, ZWJ, ZWNJ) must NOT split the cluster across chunks, and cached == uncached bit-for-bit!
    let extender_cases: Vec<(&str, String)> = vec![
        (
            "emoji_skin_tone_modifier",
            format!("{}\u{1F3FB}tail end", "word ".repeat(30)),
        ),
        (
            "halfwidth_voiced_mark_ff9e",
            format!("{}\u{FF9E}tail end", "word ".repeat(30)),
        ),
        (
            "halfwidth_semivoiced_mark_ff9f",
            format!("{}\u{FF9F}tail end", "word ".repeat(30)),
        ),
        (
            "combining_acute_0301",
            format!("{}\u{0301}tail end", "word ".repeat(30)),
        ),
        (
            "spacing_combining_mark_093e",
            format!("{}\u{093E}tail end", "word ".repeat(30)),
        ),
        (
            "tag_character_e0067",
            format!("{}\u{E0067}tail end", "word ".repeat(30)),
        ),
        (
            "zwj_200d",
            format!("{}\u{200D}tail end", "word ".repeat(30)),
        ),
        (
            "zwnj_200c",
            format!("{}\u{200C}tail end", "word ".repeat(30)),
        ),
    ];

    for (font_label, font_set) in [
        ("NotoSans-Variable", &noto_fonts),
        ("Cousine", &cousine_fonts),
    ] {
        let mut shaper = TextShaper::new();
        for (case_label, text) in &extender_cases {
            assert!(text.len() > 128);
            let uncached = shaper.shape_line_uncached(font_set, family, text, &options);
            let cached = shaper.shape_line(font_set, family, text, &options);
            assert!(
                cached.bit_equals(&uncached),
                "D2 regression ({font_label} / {case_label}): cached differed from uncached"
            );
        }
        assert!(
            shaper.cache_stats().chunk_cache_hits > 50,
            "D9 ({font_label}): D2 extender cases must exercise chunk cache hits, got {:?}",
            shaper.cache_stats()
        );
    }
}

#[test]
fn wrap_lines_128kb_paragraph_is_linear_time_and_bounded_cache_memory() {
    let mut cousine_fonts = LoadedFontSet::new();
    cousine_fonts
        .add_font_file(
            assets_fonts_dir().join("Cousine-Regular.ttf"),
            0,
            Vec::new(),
        )
        .expect("Cousine-Regular");
    let family = ShapingFamilyKey::regular(0);
    let options = ShapingOptions::new();

    // Build a 128 KB paragraph (~131,072 bytes) with varied words so wrapped lines are unique.
    let mut giant_paragraph = String::with_capacity(132 * 1024);
    let mut word_counter = 0usize;
    while giant_paragraph.len() < 128 * 1024 {
        giant_paragraph.push_str("token");
        giant_paragraph.push_str(&word_counter.to_string());
        giant_paragraph.push(' ');
        word_counter += 1;
    }

    let mut shaper = TextShaper::new();
    let start_instant = std::time::Instant::now();
    let wrapped = shaper.wrap_lines_em(&cousine_fonts, family, &giant_paragraph, 30.0, &options);
    let elapsed = start_instant.elapsed();

    // Structural O(N) proof: wrapping the entire 128 KB paragraph shapes it ONCE and slices
    // every safe line break in O(1) without quadratic suffix re-shaping!
    let stats = shaper.cache_stats();
    assert!(
        stats.line_cache_misses <= 4,
        "D3: 128 KB paragraph wrap must shape once and slice safe breaks in O(1), got {} line misses",
        stats.line_cache_misses
    );
    // Generous non-flaky wall-clock ceiling (catches multi-second quadratic regressions while
    // never flaking under 32-core parallel workspace nextest contention).
    assert!(
        elapsed < std::time::Duration::from_millis(2_000),
        "D3: 128 KB paragraph wrap must stay O(N) (<2000ms debug even under load), took {elapsed:?}"
    );
    assert!(
        wrapped.len() > 1500,
        "expected >1500 wrapped lines at 30 em for 128 KB paragraph, got {}",
        wrapped.len()
    );
    for line in &wrapped {
        assert!(
            line.width_em <= 30.0 + 1e-2,
            "wrapped line exceeded 30 em budget: {}",
            line.width_em
        );
        assert!(!line.is_empty());
    }

    assert!(
        stats.cached_line_bytes <= 8 * 1024 * 1024,
        "D3: line cache bytes must stay bounded <= 8 MiB, got {}",
        stats.cached_line_bytes
    );
    assert!(
        stats.cached_chunk_bytes <= 8 * 1024 * 1024,
        "D3: chunk cache bytes must stay bounded <= 8 MiB, got {}",
        stats.cached_chunk_bytes
    );

    // Verify true LRU refresh on hit (capacity = 2: touching 'alpha' before inserting 'gamma'
    // evicts 'beta', keeping 'alpha' hot!).
    let mut tiny_lru = TextShaper::with_cache_capacities(2, 16);
    let _ = tiny_lru.shape_line(&cousine_fonts, family, "alpha", &options);
    let _ = tiny_lru.shape_line(&cousine_fonts, family, "beta", &options);
    let _ = tiny_lru.shape_line(&cousine_fonts, family, "alpha", &options); // refreshes alpha to MRU
    let _ = tiny_lru.shape_line(&cousine_fonts, family, "gamma", &options); // evicts beta (LRU)
    let hits_before = tiny_lru.cache_stats().line_cache_hits;
    let _ = tiny_lru.shape_line(&cousine_fonts, family, "alpha", &options);
    assert_eq!(
        tiny_lru.cache_stats().line_cache_hits,
        hits_before + 1,
        "true LRU must retain refreshed 'alpha' over stale 'beta'"
    );

    // Regression R1: wrapping 128 KB of pure spaces at both narrow (80 em) and wide (20,000 em)
    // budgets must stay strictly O(N) without quadratic backward whitespace scans!
    let giant_spaces = " ".repeat(128 * 1024);
    for max_width_em in [80.0_f32, 20_000.0_f32] {
        let mut space_shaper = TextShaper::new();
        let space_start = std::time::Instant::now();
        let wrapped_spaces = space_shaper.wrap_lines_em(
            &cousine_fonts,
            family,
            &giant_spaces,
            max_width_em,
            &options,
        );
        let space_elapsed = space_start.elapsed();
        let space_stats = space_shaper.cache_stats();
        assert!(
            space_stats.line_cache_misses <= 4,
            "R1: 128 KB whitespace wrap at max_width_em={max_width_em} must shape once, got {} misses",
            space_stats.line_cache_misses
        );
        assert!(
            space_elapsed < std::time::Duration::from_millis(2_000),
            "R1: 128 KB whitespace wrap at max_width_em={max_width_em} must stay O(N) (<2000ms debug), took {space_elapsed:?}"
        );
        let mut covered_bytes = 0usize;
        for line in &wrapped_spaces {
            assert!(
                line.width_em <= max_width_em + 1e-2,
                "wrapped whitespace line exceeded {max_width_em} em: {}",
                line.width_em
            );
            assert_eq!(line.byte_range.start, covered_bytes);
            assert!(!line.is_empty());
            covered_bytes = line.byte_range.end;
        }
        assert_eq!(
            covered_bytes,
            giant_spaces.len(),
            "wrapped whitespace lines must partition the entire 128 KB input cleanly"
        );
    }
}

#[test]
fn bidi_caret_affinity_reaches_both_edges_and_hit_test_handles_infinities_and_backward_snap() {
    let fonts = load_multiscript_font_set();
    let mut shaper = TextShaper::new();
    let family = ShapingFamilyKey::regular(0);
    let options = ShapingOptions::new();

    // Regression D7: `"abc אבג def"` has two BiDi boundaries at byte 4 and byte 10 where the
    // trailing edge of the previous run and leading edge of the next run lie at distinct X coords.
    let bidi_text = "abc אבג def";
    let shaped = shaper.shape_line(&fonts, family, bidi_text, &options);
    assert!(shaped.has_rtl);

    let boundary_before_hebrew = bidi_text.find('א').expect("hebrew start");
    let boundary_after_hebrew = bidi_text.find(" def").expect("trailing space");
    assert_eq!(boundary_before_hebrew, 4);
    assert_eq!(boundary_after_hebrew, 10);

    let edge_4_trailing =
        shaped.caret_x_em_with_affinity(bidi_text, boundary_before_hebrew, CaretAffinity::Trailing);
    let edge_4_leading =
        shaped.caret_x_em_with_affinity(bidi_text, boundary_before_hebrew, CaretAffinity::Leading);
    let edge_10_trailing =
        shaped.caret_x_em_with_affinity(bidi_text, boundary_after_hebrew, CaretAffinity::Trailing);
    let edge_10_leading =
        shaped.caret_x_em_with_affinity(bidi_text, boundary_after_hebrew, CaretAffinity::Leading);

    // Default `caret_x_em` preserves Leading affinity.
    assert_eq!(
        shaped
            .caret_x_em(bidi_text, boundary_before_hebrew)
            .to_bits(),
        edge_4_leading.to_bits()
    );
    // Both visual edges of the Hebrew run must be strictly distinct and reachable!
    assert!(
        edge_4_leading > edge_4_trailing + 0.5,
        "expected distinct visual edges at BiDi boundary 4: trailing={edge_4_trailing}, leading={edge_4_leading}"
    );
    assert!(
        (edge_4_trailing - edge_10_trailing).abs() < 1e-4,
        "trailing edge of ' ' (byte 4) and trailing edge of 'ג' (byte 10) meet at the left edge of the RTL run"
    );
    assert!(
        (edge_4_leading - edge_10_leading).abs() < 1e-4,
        "leading edge of 'א' (byte 4) and leading edge of ' ' (byte 10) meet at the right edge of the RTL run"
    );

    // Clicking slightly left of the left boundary (trailing half of ' ') round-trips back to
    // `edge_4_trailing`, NEVER jumping across the Hebrew word to `edge_4_leading`!
    let click_left_edge = shaped.hit_caret_at_x_em(bidi_text, edge_4_trailing - 0.05);
    assert_eq!(
        click_left_edge,
        CaretHit {
            byte_offset: boundary_before_hebrew,
            affinity: CaretAffinity::Trailing,
        }
    );
    let round_tripped_left = shaped.caret_x_em_with_affinity(
        bidi_text,
        click_left_edge.byte_offset,
        click_left_edge.affinity,
    );
    assert!((round_tripped_left - edge_4_trailing).abs() < 1e-4);

    // Clicking slightly left of the right boundary (leading half of 'א') round-trips back to `edge_4_leading`!
    let click_right_edge = shaped.hit_caret_at_x_em(bidi_text, edge_4_leading - 0.05);
    assert_eq!(
        click_right_edge,
        CaretHit {
            byte_offset: boundary_before_hebrew,
            affinity: CaretAffinity::Leading,
        }
    );
    let round_tripped_right = shaped.caret_x_em_with_affinity(
        bidi_text,
        click_right_edge.byte_offset,
        click_right_edge.affinity,
    );
    assert!((round_tripped_right - edge_4_leading).abs() < 1e-4);

    // Infinite & NaN X hit-testing on LTR text.
    let ltr = "AVATAR office";
    let shaped_ltr = shaper.shape_line(&fonts, family, ltr, &options);
    assert_eq!(shaped_ltr.hit_byte_at_x_em(ltr, f32::INFINITY), ltr.len());
    assert_eq!(shaped_ltr.hit_byte_at_x_em(ltr, f32::NEG_INFINITY), 0);
    assert_eq!(shaped_ltr.hit_byte_at_x_em(ltr, f32::NAN), 0);

    // Mid-grapheme byte offset inside a multi-grapheme cluster snaps BACKWARD (matching doc).
    let ligature_with_mark = "f\u{0301}i";
    let shaped_lig = shaper.shape_line(&fonts, family, ligature_with_mark, &options);
    let caret_at_0 = shaped_lig.caret_x_em(ligature_with_mark, 0);
    let caret_mid_first_grapheme = shaped_lig.caret_x_em(ligature_with_mark, 1);
    assert_eq!(
        caret_mid_first_grapheme.to_bits(),
        caret_at_0.to_bits(),
        "mid-grapheme offset 1 inside 'f\\u{{0301}}' must snap backward to offset 0"
    );
}

#[test]
fn adjacent_text_presentation_emoji_fallback_routes_each_cluster_individually() {
    let mut cousine = LoadedFontSet::new();
    cousine
        .add_font_file(
            assets_fonts_dir().join("Cousine-Regular.ttf"),
            0,
            Vec::new(),
        )
        .expect("Cousine-Regular");
    cousine.set_emoji_matcher(|cluster| cluster == "❤", Some(1.0));

    let mut shaper = TextShaper::new();
    let family = ShapingFamilyKey::regular(0);
    let options = ShapingOptions::new();

    // Regression D8: consecutive missing text-presentation emoji (`"❤❤"`, `"a❤❤b"`) must check
    // `has_emoji_cluster` per individual cluster rather than on the concatenated missing batch!
    let two_hearts = shaper.shape_line(&cousine, family, "❤❤", &options);
    assert_eq!(two_hearts.glyphs.len(), 2);
    assert_eq!(
        two_hearts.glyphs[0].kind,
        ShapedGlyphKind::Emoji {
            cluster_text: "❤".to_owned()
        }
    );
    assert_eq!(
        two_hearts.glyphs[1].kind,
        ShapedGlyphKind::Emoji {
            cluster_text: "❤".to_owned()
        }
    );
    assert_eq!(
        (
            two_hearts.glyphs[0].cluster_byte_start,
            two_hearts.glyphs[0].cluster_byte_end
        ),
        (0, 3)
    );
    assert_eq!(
        (
            two_hearts.glyphs[1].cluster_byte_start,
            two_hearts.glyphs[1].cluster_byte_end
        ),
        (3, 6)
    );

    let bracketed = shaper.shape_line(&cousine, family, "a❤❤b", &options);
    assert_eq!(bracketed.glyphs.len(), 4);
    assert!(matches!(
        bracketed.glyphs[0].kind,
        ShapedGlyphKind::Outline { glyph_id, .. } if glyph_id != 0
    ));
    assert_eq!(
        bracketed.glyphs[1].kind,
        ShapedGlyphKind::Emoji {
            cluster_text: "❤".to_owned()
        }
    );
    assert_eq!(
        bracketed.glyphs[2].kind,
        ShapedGlyphKind::Emoji {
            cluster_text: "❤".to_owned()
        }
    );
    assert!(matches!(
        bracketed.glyphs[3].kind,
        ShapedGlyphKind::Outline { glyph_id, .. } if glyph_id != 0
    ));

    // VS15 (`\u{FE0E}`) on the first heart still blocks color emoji while the adjacent bare heart
    // still routes cleanly to emoji!
    let vs15_then_bare = shaper.shape_line(&cousine, family, "❤\u{FE0E}❤", &options);
    let second_heart_start = "❤\u{FE0E}".len();
    assert!(
        vs15_then_bare
            .glyphs
            .iter()
            .filter(|glyph| glyph.cluster_byte_start < second_heart_start)
            .all(|glyph| matches!(glyph.kind, ShapedGlyphKind::Outline { .. })),
        "VS15-marked heart must stay Outline (not Emoji): {:?}",
        vs15_then_bare.glyphs
    );
    let trailing_emoji: Vec<_> = vs15_then_bare
        .glyphs
        .iter()
        .filter(|glyph| glyph.cluster_byte_start == second_heart_start)
        .collect();
    assert_eq!(trailing_emoji.len(), 1);
    assert_eq!(
        trailing_emoji[0].kind,
        ShapedGlyphKind::Emoji {
            cluster_text: "❤".to_owned()
        }
    );
}

#[test]
#[ignore = "optional differential oracle: requires hb-shape CLI installed on PATH"]
fn differential_oracle_against_hb_shape_cli() {
    let font_path = bundled_noto_sans_path();
    let sample = "AVATAR office waffle To Wa T.";

    let output = std::process::Command::new("hb-shape")
        .args([
            "--output-format=json",
            "--no-glyph-names",
            font_path.to_str().expect("utf8 path"),
            sample,
        ])
        .output()
        .expect("hb-shape must be installed on PATH to run this ignored differential test");
    assert!(
        output.status.success(),
        "hb-shape failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json_text = String::from_utf8(output.stdout).expect("utf8 json");
    let fonts = load_noto_sans_set();
    let units_per_em = f64::from(fonts.font_face(0).expect("face").units_per_em);
    let mut shaper = TextShaper::new();
    let shaped = shaper.shape_line(
        &fonts,
        ShapingFamilyKey::regular(0),
        sample,
        &ShapingOptions::new(),
    );

    // Parse simple `"g":<glyph_id>,"cl":<cluster>,"dx":<dx>,"dy":<dy>,"ax":<advance_x>` entries.
    let mut expected_glyph_ids = Vec::new();
    let mut expected_total_advance_font_units = 0i64;
    for chunk in json_text.split("{\"g\":").skip(1) {
        let glyph_id: u16 = chunk
            .split(',')
            .next()
            .expect("glyph id")
            .trim()
            .parse()
            .expect("u16 glyph id");
        let advance_font_units: i64 = chunk
            .split("\"ax\":")
            .nth(1)
            .expect("advance x")
            .split([',', '}'])
            .next()
            .expect("advance value")
            .trim()
            .parse()
            .expect("i64 advance");
        expected_glyph_ids.push(glyph_id);
        expected_total_advance_font_units += advance_font_units;
    }

    let actual_glyph_ids: Vec<u16> = shaped
        .glyphs
        .iter()
        .map(|glyph| match glyph.kind {
            ShapedGlyphKind::Outline { glyph_id, .. } => glyph_id,
            ShapedGlyphKind::Emoji { .. } => 0,
        })
        .collect();
    assert_eq!(actual_glyph_ids, expected_glyph_ids);
    let expected_advance_em = (expected_total_advance_font_units as f64 / units_per_em) as f32;
    assert_eq!(
        shaped.total_advance_em.to_bits(),
        expected_advance_em.to_bits()
    );
}
