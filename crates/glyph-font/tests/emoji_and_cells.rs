//! Integration tests for colour-emoji routing (`EmojiSource` / `EmojiSheetIndex`) and the
//! single-entry-point cell resolver (`FontAtlas::resolve_cell`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(feature = "term-cells")]
use glyph_font::constants::GLYPH_MODE_SPRITE;
use glyph_font::constants::{BLANK_SLOT, GLYPH_MODE_BITMAP, GLYPH_MODE_OUTLINE};
#[cfg(feature = "term-cells")]
use glyph_font::ResolvedCell;
use glyph_font::{
    default_font_chain, text_display_cols, EmojiSheetError, EmojiSheetIndex, EmojiSource, Face,
    FontAtlas, FontChainBuilder, MissingGlyphPolicy, SlotKind, DEFAULT_FONT_FAMILY,
    MONASPACE_ARGON_FAMILY, MONASPACE_NEON_FAMILY,
};
#[cfg(feature = "term-cells")]
use term_cells::{attrs, rgb, Cell, Screen, CLUSTER_BASE};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn assets_fonts_dir() -> PathBuf {
    workspace_root().join("assets/fonts")
}

fn assets_atlas_dir() -> PathBuf {
    workspace_root().join("assets/atlas")
}

fn read_baked_glyphmap_entry(slot: u32) -> [u32; 4] {
    let bytes = std::fs::read(assets_atlas_dir().join("glyphmap.bin")).expect("read glyphmap.bin");
    let words: Vec<u32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&c| u32::from_le_bytes(c))
        .collect();
    assert_eq!(words[0], u32::from_le_bytes(*b"G3GM"));
    let hdr = (words[2] / 4) as usize;
    let o = hdr + slot as usize * 4;
    [words[o], words[o + 1], words[o + 2], words[o + 3]]
}

#[test]
fn emoji_sheet_index_matches_baked_atlas_cells() {
    let index = EmojiSheetIndex::load(&assets_atlas_dir().join("emoji-sheet.bin"))
        .expect("load emoji-sheet.bin");
    assert_eq!(index.cell_count(), 3985);
    assert_eq!(index.sequence_count(), 4166);

    // Pinned against FORMAT.md and baked glyphmap.bin:
    //   '🐀' (U+1F400) -> baked slot 3839 -> [0, 0, 1, 487]
    //   '🚀' (U+1F680) -> baked slot 4759 -> [0, 0, 1, 958]
    //   ZWJ family U+1F468 U+200D U+1F469 U+200D U+1F467 -> baked slot 6819
    assert_eq!(index.cell_for("🐀"), Some(487));
    assert_eq!(
        read_baked_glyphmap_entry(3839),
        [0, 0, GLYPH_MODE_BITMAP, 487]
    );

    assert_eq!(index.cell_for("🚀"), Some(958));
    assert_eq!(
        read_baked_glyphmap_entry(4759),
        [0, 0, GLYPH_MODE_BITMAP, 958]
    );

    let zwj_family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
    let baked_family = read_baked_glyphmap_entry(6819);
    assert_eq!(baked_family[2], GLYPH_MODE_BITMAP);
    assert_eq!(index.cell_for(zwj_family), Some(baked_family[3]));

    // Flags, skin tones, keycaps (with or without VS16), and VS16 heart.
    assert!(index.cell_for("\u{1F1FA}\u{1F1F8}").is_some(), "US flag");
    assert!(
        index.cell_for("\u{1F44D}\u{1F3FD}").is_some(),
        "thumbs up medium skin tone"
    );
    let keycap_vs16 = index.cell_for("1\u{FE0F}\u{20E3}");
    let keycap_plain = index.cell_for("1\u{20E3}");
    assert!(keycap_vs16.is_some());
    assert_eq!(keycap_vs16, keycap_plain);
    assert!(
        index.cell_for("\u{2764}\u{FE0F}").is_some(),
        "VS16 red heart"
    );

    // NotoColorEmoji carries a bitmap cell for ASCII '1' (one of the 117 text-default overlaps
    // documented in FORMAT.md) — proving the outline-first test in FontAtlas has teeth.
    assert!(index.cell_for("1").is_some());

    // No-cell cmap entries (space, ZWJ, tag space) and non-emoji clusters must return None.
    assert_eq!(index.cell_for(" "), None);
    assert_eq!(index.cell_for("\u{200D}"), None);
    assert_eq!(index.cell_for("\u{E0020}"), None);
    assert_eq!(index.cell_for("e\u{0301}"), None);
    assert_eq!(index.cell_for("x\u{0301}"), None);
}

#[test]
fn emoji_routing_precedence_and_closure_source() {
    let specs = default_font_chain(&assets_fonts_dir());
    let index = EmojiSheetIndex::load(&assets_atlas_dir().join("emoji-sheet.bin"))
        .expect("load emoji-sheet.bin");
    let mut atlas = FontAtlas::load(&specs)
        .expect("load default font chain")
        .with_emoji_source(index);
    let cousine = atlas.family_id(DEFAULT_FONT_FAMILY).unwrap();
    let neon = atlas.family_id(MONASPACE_NEON_FAMILY).unwrap();
    let argon = atlas.family_id(MONASPACE_ARGON_FAMILY).unwrap();

    // 1. Astral emoji (>= U+1F000): colour bitmap wins, shared across families & faces.
    let rocket_c = atlas.glyph(cousine, Face::Regular, '🚀');
    let rocket_n = atlas.glyph(neon, Face::Bold, '🚀');
    let rocket_a = atlas.glyph(argon, Face::Italic, '🚀');
    assert_eq!(rocket_c, rocket_n);
    assert_eq!(rocket_c, rocket_a);
    assert!(atlas.is_bitmap_slot(rocket_c));
    assert_eq!(atlas.bitmap_cell(rocket_c), Some(958));
    assert_eq!(atlas.map_entry(rocket_c), [0, 0, GLYPH_MODE_BITMAP, 958]);
    assert_eq!(atlas.slot_kind(rocket_c), SlotKind::Bitmap { cell: 958 });
    assert!(atlas.slot_curves(rocket_c).is_empty());

    // 2. BMP text-default symbols covered by outline fonts stay outline (mode 0).
    for ch in ['0', '1', '#', '*', '©', '®', '❤', '✓', '★', '☃'] {
        let slot = atlas.glyph(cousine, Face::Regular, ch);
        assert_ne!(slot, BLANK_SLOT);
        assert!(
            !atlas.is_bitmap_slot(slot),
            "BMP text-default '{ch}' (U+{:04X}) must stay outline",
            ch as u32
        );
        assert_eq!(atlas.map_entry(slot)[2], GLYPH_MODE_OUTLINE);
    }

    // 3. Explicit VS16 vs VS15 on BMP symbol ❤ (U+2764):
    //    "❤️" (VS16) -> colour emoji bitmap; "❤︎" (VS15) -> monochrome outline.
    let heart_outline = atlas.glyph(cousine, Face::Regular, '❤');
    let heart_color = atlas.cluster(cousine, Face::Regular, "\u{2764}\u{FE0F}");
    let heart_text = atlas.cluster(cousine, Face::Regular, "\u{2764}\u{FE0E}");
    assert!(
        atlas.is_bitmap_slot(heart_color),
        "VS16 heart must draw colour emoji"
    );
    assert_eq!(atlas.map_entry(heart_color)[2], GLYPH_MODE_BITMAP);
    assert_eq!(
        heart_text, heart_outline,
        "VS15 heart must draw monochrome outline"
    );
    assert_eq!(atlas.map_entry(heart_text)[2], GLYPH_MODE_OUTLINE);

    // 4. BMP emoji uncovered by any outline font (e.g. '✅' U+2705 or '✨' U+2728 or '⌚' U+231A)
    //    routes to a colour-emoji bitmap slot.
    let uncovered_bmp = ['⌚', '⌛', '✅', '✨', '❌', '❓']
        .into_iter()
        .find(|&ch| {
            let s = atlas.glyph(cousine, Face::Regular, ch);
            atlas.is_bitmap_slot(s)
        });
    assert!(
        uncovered_bmp.is_some(),
        "expected at least one uncovered BMP emoji to fall through to the bitmap sheet"
    );

    // 5. Emoji sequences: ZWJ family, flag, skin tone, keycap.
    let zwj_family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
    let fam_slot = atlas.cluster(neon, Face::Bold, zwj_family);
    let baked_family = read_baked_glyphmap_entry(6819);
    assert_eq!(atlas.map_entry(fam_slot), baked_family);
    assert_eq!(atlas.cluster(cousine, Face::Regular, zwj_family), fam_slot);

    let keycap = atlas.cluster(neon, Face::Regular, "1\u{FE0F}\u{20E3}");
    assert!(atlas.is_bitmap_slot(keycap));
    assert_eq!(atlas.cluster(neon, Face::Regular, "1\u{20E3}"), keycap);

    // Unknown ZWJ emoji sequence falls back to drawing its first emoji in colour.
    let unknown_zwj = atlas.cluster(neon, Face::Regular, "🚀\u{200D}🌟");
    assert_eq!(unknown_zwj, rocket_c);

    // 6. Combining-mark clusters still work with emoji source attached.
    let e_acute = atlas.cluster(neon, Face::Regular, "e\u{0301}");
    assert_eq!(e_acute, atlas.glyph(neon, Face::Regular, 'é'));
    let x_acute = atlas.cluster(neon, Face::Regular, "x\u{0301}");
    assert!(atlas.is_composite_slot(x_acute));
    assert!(!atlas.is_bitmap_slot(x_acute));

    // 7. Closure EmojiSource + dynamic set_emoji_source invalidates routing cache.
    let mut custom = FontAtlas::load(&specs).expect("load plain chain");
    let fam = custom.default_family();
    assert_eq!(custom.glyph(fam, Face::Regular, '🚀'), BLANK_SLOT);
    custom.set_emoji_source(Some(Arc::new(|text: &str| {
        if text == "🚀" {
            Some(777)
        } else {
            None
        }
    })));
    let s = custom.glyph(fam, Face::Regular, '🚀');
    assert_eq!(custom.map_entry(s), [0, 0, GLYPH_MODE_BITMAP, 777]);
}

#[cfg(feature = "term-cells")]
#[test]
fn resolve_cell_handles_all_terminal_cell_classes() {
    let specs = default_font_chain(&assets_fonts_dir());
    let index = EmojiSheetIndex::load(&assets_atlas_dir().join("emoji-sheet.bin"))
        .expect("load emoji-sheet.bin");
    let mut atlas = FontAtlas::load(&specs)
        .expect("load default font chain")
        .with_emoji_source(index);
    let neon = atlas.family_id(MONASPACE_NEON_FAMILY).unwrap();

    let mut screen = Screen::new(12, 2);
    let put_cell = |screen: &mut Screen,
                    row: u16,
                    col: usize,
                    content: u32,
                    cell_attrs: u16,
                    width: u8| {
        let style =
            screen.push_resolved_style(rgb(0xff, 0xff, 0xff), rgb(0x10, 0x20, 0x30), 0, cell_attrs);
        screen.row_mut(row)[col] = Cell {
            content,
            style,
            width,
            _pad: 0,
        };
    };

    // Row 0: blank, space, regular/bold/italic/bold-italic 'A', bold sprite '╭', wide emoji + trail.
    screen.row_mut(0)[0] = Cell::BLANK;
    put_cell(&mut screen, 0, 1, ' ' as u32, attrs::STRIKE, 1);
    put_cell(&mut screen, 0, 2, 'A' as u32, 0, 1);
    put_cell(&mut screen, 0, 3, 'A' as u32, attrs::BOLD, 1);
    put_cell(&mut screen, 0, 4, 'A' as u32, attrs::ITALIC, 1);
    put_cell(
        &mut screen,
        0,
        5,
        'A' as u32,
        attrs::BOLD | attrs::ITALIC,
        1,
    );
    put_cell(&mut screen, 0, 6, '╭' as u32, attrs::BOLD, 1);
    put_cell(&mut screen, 0, 7, '🚀' as u32, 0, 2);
    put_cell(&mut screen, 0, 8, 'X' as u32, attrs::STRIKE, 0); // trailing wide cell

    assert_eq!(
        atlas.resolve_cell(neon, &screen, &screen.row(0)[0]),
        ResolvedCell {
            slot: BLANK_SLOT,
            span_cols: 1
        }
    );
    assert_eq!(
        atlas.resolve_cell(neon, &screen, &screen.row(0)[1]),
        ResolvedCell {
            slot: BLANK_SLOT,
            span_cols: 1
        }
    );

    let r_reg = atlas.resolve_cell(neon, &screen, &screen.row(0)[2]);
    let r_bold = atlas.resolve_cell(neon, &screen, &screen.row(0)[3]);
    let r_ital = atlas.resolve_cell(neon, &screen, &screen.row(0)[4]);
    let r_bi = atlas.resolve_cell(neon, &screen, &screen.row(0)[5]);
    assert_eq!(
        (
            r_reg.span_cols,
            r_bold.span_cols,
            r_ital.span_cols,
            r_bi.span_cols
        ),
        (1, 1, 1, 1)
    );
    assert_eq!(
        std::collections::HashSet::from([r_reg.slot, r_bold.slot, r_ital.slot, r_bi.slot]).len(),
        4,
        "cell attrs must route to four distinct faces"
    );

    let r_sprite = atlas.resolve_cell(neon, &screen, &screen.row(0)[6]);
    assert_eq!(r_sprite.span_cols, 1);
    assert!(atlas.is_sprite_slot(r_sprite.slot));
    assert_eq!(atlas.map_entry(r_sprite.slot)[2], GLYPH_MODE_SPRITE);

    let r_rocket = atlas.resolve_cell(neon, &screen, &screen.row(0)[7]);
    assert_eq!(r_rocket.span_cols, 2);
    assert_eq!(
        atlas.map_entry(r_rocket.slot),
        [0, 0, GLYPH_MODE_BITMAP, 958]
    );

    // Trailing half of wide cell always yields (BLANK_SLOT, 0).
    assert_eq!(
        atlas.resolve_cell(neon, &screen, &screen.row(0)[8]),
        ResolvedCell {
            slot: BLANK_SLOT,
            span_cols: 0
        }
    );

    // Row 1: cluster entries (ZWJ family, bold composite x́, italic NFC é, VS16 ❤️, VS15 ❤︎, OOB).
    screen
        .clusters
        .push("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}".to_owned());
    screen.clusters.push("x\u{0301}".to_owned());
    screen.clusters.push("e\u{0301}".to_owned());
    screen.clusters.push("\u{2764}\u{FE0F}".to_owned());
    screen.clusters.push("\u{2764}\u{FE0E}".to_owned());

    put_cell(&mut screen, 1, 0, CLUSTER_BASE, 0, 2);
    put_cell(&mut screen, 1, 1, 0, 0, 0);
    put_cell(&mut screen, 1, 2, CLUSTER_BASE + 1, attrs::BOLD, 1);
    put_cell(&mut screen, 1, 3, CLUSTER_BASE + 2, attrs::ITALIC, 1);
    put_cell(&mut screen, 1, 4, CLUSTER_BASE + 3, 0, 2);
    put_cell(&mut screen, 1, 5, CLUSTER_BASE + 4, 0, 1);
    put_cell(&mut screen, 1, 6, CLUSTER_BASE + 99, 0, 1); // out-of-bounds cluster index

    let c_fam = atlas.resolve_cell(neon, &screen, &screen.row(1)[0]);
    assert_eq!(c_fam.span_cols, 2);
    assert_eq!(atlas.map_entry(c_fam.slot), read_baked_glyphmap_entry(6819));

    let c_x = atlas.resolve_cell(neon, &screen, &screen.row(1)[2]);
    assert_eq!(c_x.span_cols, 1);
    assert!(atlas.is_composite_slot(c_x.slot));
    assert_eq!(c_x.slot, atlas.cluster(neon, Face::Bold, "x\u{0301}"));

    let c_e = atlas.resolve_cell(neon, &screen, &screen.row(1)[3]);
    assert_eq!(c_e.span_cols, 1);
    assert_eq!(c_e.slot, atlas.glyph(neon, Face::Italic, 'é'));

    let c_heart_color = atlas.resolve_cell(neon, &screen, &screen.row(1)[4]);
    assert_eq!(c_heart_color.span_cols, 2);
    assert!(atlas.is_bitmap_slot(c_heart_color.slot));

    let c_heart_text = atlas.resolve_cell(neon, &screen, &screen.row(1)[5]);
    assert_eq!(c_heart_text.span_cols, 1);
    assert!(!atlas.is_bitmap_slot(c_heart_text.slot));
    assert_eq!(c_heart_text.slot, atlas.glyph(neon, Face::Regular, '❤'));

    assert_eq!(
        atlas.resolve_cell(neon, &screen, &screen.row(1)[6]),
        ResolvedCell {
            slot: BLANK_SLOT,
            span_cols: 1
        }
    );
}

#[test]
fn canonical_g3es_parser_exposes_header_entries_and_png_slices() {
    let path = assets_atlas_dir().join("emoji-sheet.bin");
    let bytes = std::fs::read(&path).expect("read emoji-sheet.bin");
    let index = EmojiSheetIndex::parse(&bytes).expect("parse emoji-sheet.bin");

    // Pinned against FORMAT.md.
    assert_eq!(index.cell_w(), 136);
    assert_eq!(index.cell_h(), 128);
    assert_eq!(index.cols(), 60);
    assert_eq!(index.rows(), 34);
    assert_eq!(index.layers(), 2);
    assert_eq!(index.layer_w(), 8192);
    assert_eq!(index.layer_h(), 4352);
    assert_eq!(index.ppem(), 109);
    assert_eq!(index.bearing_y(), 101);
    assert_eq!(index.advance_px(), 136);
    assert_eq!(index.cell_count(), 3985);
    assert_eq!(index.seq_max(), 9);
    assert_eq!(index.sequence_count(), 4166);
    assert_eq!(index.raw_sequence_count(), 4166);
    assert_eq!(index.sequences().len(), 4166 * (2 + index.seq_max()));
    assert_eq!(index.cmap_entries().len(), 1501);
    assert!(
        index.codepoints().len() < index.cmap_entries().len(),
        "cmap includes no-bitmap entries (ZWJ, space, tags) excluded from codepoints()"
    );
    assert_eq!(index.png_data_offset() + index.png_data_len(), bytes.len());

    // Verify cell_entry and cell_png_slice for a real emoji cell ('🚀' = 958).
    let rocket_cell = index.cell_for("🚀").expect("rocket cell");
    assert_eq!(rocket_cell, 958);
    let entry = index.cell_entry(rocket_cell).expect("rocket entry");
    assert!(entry.layer < index.layers());
    assert!(entry.x + index.cell_w() <= index.layer_w());
    assert!(entry.y + index.cell_h() <= index.layer_h());
    let png = index
        .cell_png_slice(&bytes, rocket_cell)
        .expect("rocket png slice");
    assert_eq!(png.len(), entry.png_len as usize);
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n", "slice must be a valid PNG");
    assert_eq!(index.cell_entry(index.cell_count()), None);
    assert_eq!(index.cell_png_slice(&bytes, index.cell_count()), None);

    // Reject bad magic and truncated headers cleanly.
    assert!(matches!(
        EmojiSheetIndex::parse(b"G3ES"),
        Err(EmojiSheetError::Invalid(_))
    ));
    let mut bad_magic = bytes[..256].to_vec();
    bad_magic[0..4].copy_from_slice(b"G3CV");
    assert!(matches!(
        EmojiSheetIndex::parse(&bad_magic),
        Err(EmojiSheetError::Invalid("bad magic (expected G3ES)"))
    ));
}

#[test]
fn font_chain_builder_weight_override_and_family_swaps_stay_clean() {
    let fonts_dir = assets_fonts_dir();
    let emoji = Arc::new(
        EmojiSheetIndex::load(&assets_atlas_dir().join("emoji-sheet.bin"))
            .expect("load emoji-sheet.bin"),
    );

    let (mut light, neon_l) = FontChainBuilder::new()
        .fonts_dir(&fonts_dir)
        .primary_family(MONASPACE_NEON_FAMILY)
        .weight_override(Some(300.0))
        .emoji_source(Arc::clone(&emoji) as Arc<dyn EmojiSource>)
        .build()
        .expect("build light neon atlas");
    let (mut heavy, neon_h) = FontChainBuilder::new()
        .fonts_dir(&fonts_dir)
        .primary_family(MONASPACE_NEON_FAMILY)
        .weight_override(Some(700.0))
        .emoji_source(Arc::clone(&emoji) as Arc<dyn EmojiSource>)
        .build()
        .expect("build heavy neon atlas");

    // Zero-boot guarantee: only Monaspace Neon's 4 faces loaded; 0 OS probes at startup.
    assert_eq!(light.loaded_font_count(), 4);
    assert_eq!(light.os_fallback_probe_count(), 0);
    assert_eq!(
        light.missing_glyph_policy(),
        MissingGlyphPolicy::ReplacementChar
    );
    assert!(light.os_script_fallback());

    // Weight override produces distinct outlines on the active family.
    let sl = light.glyph(neon_l, Face::Regular, 'H');
    let sh = heavy.glyph(neon_h, Face::Regular, 'H');
    assert_ne!(light.slot_curves(sl), heavy.slot_curves(sh));

    // Sibling primary families remain cleanly registered for runtime swaps without touching emoji.
    let cousine = light.family_id(DEFAULT_FONT_FAMILY).expect("cousine id");
    let argon = light
        .family_id(MONASPACE_ARGON_FAMILY)
        .expect("monaspace-argon id");
    assert_ne!(cousine, neon_l);
    assert_ne!(argon, neon_l);
    let rocket_before = light.glyph(neon_l, Face::Regular, '🚀');
    let rocket_after_swap = light.glyph(cousine, Face::Regular, '🚀');
    assert_eq!(rocket_before, rocket_after_swap);
    assert!(light.is_bitmap_slot(rocket_after_swap));

    // Dynamic register_family adds a custom-weight primary variant without disturbing existing
    // slots or EmojiSource, while inheriting all shared fallbacks.
    let custom_spec = glyph_font::monaspace_family_spec(
        "monaspace-neon-520",
        "Monaspace Neon 520",
        fonts_dir.join("MonaspaceNeonVar.ttf"),
    )
    .with_weight_override(520.0);
    let custom_fam = light
        .register_family(custom_spec)
        .expect("register custom weight family");
    let s_custom = light.glyph(custom_fam, Face::Regular, 'H');
    assert_ne!(s_custom, BLANK_SLOT);
    assert_ne!(light.slot_curves(s_custom), light.slot_curves(sl));
    assert_eq!(
        light.glyph(custom_fam, Face::Regular, '🚀'),
        rocket_before,
        "dynamically registered family shares existing bitmap emoji slot"
    );
    assert_ne!(
        light.glyph(custom_fam, Face::Regular, '\u{F021}'),
        BLANK_SLOT,
        "dynamically registered family inherits shared MesloLGS fallback"
    );

    // Static family primary with weight_override set must load cleanly (no UnknownAxis error).
    let (mut cousine_atlas, cousine_fam) = FontChainBuilder::new()
        .fonts_dir(&fonts_dir)
        .primary_family(DEFAULT_FONT_FAMILY)
        .weight_override(Some(520.0))
        .build()
        .expect("static cousine ignores wght override cleanly");
    assert_ne!(
        cousine_atlas.glyph(cousine_fam, Face::Regular, 'A'),
        BLANK_SLOT
    );
}

#[test]
fn missing_glyph_policy_replacement_char_vs_blank_and_non_printing() {
    let specs = default_font_chain(&assets_fonts_dir());

    // Raw FontAtlas::load defaults to MissingGlyphPolicy::Blank (existing test contract).
    let mut blank_atlas = FontAtlas::load(&specs).expect("load raw atlas");
    assert_eq!(
        blank_atlas.missing_glyph_policy(),
        MissingGlyphPolicy::Blank
    );
    let fam_b = blank_atlas.default_family();
    assert_eq!(
        blank_atlas.glyph(fam_b, Face::Regular, '\u{10FFFD}'),
        BLANK_SLOT
    );

    // ReplacementChar returns U+FFFD slot for genuinely uncovered printable codepoints,
    // and NEVER for whitespace, controls, zero-width joiners, VS, tags, or combining marks.
    let mut tofu_atlas = FontAtlas::load(&specs)
        .expect("load tofu atlas")
        .with_missing_glyph_policy(MissingGlyphPolicy::ReplacementChar);
    let fam = tofu_atlas.family_id(MONASPACE_NEON_FAMILY).unwrap();
    let fffd_slot = tofu_atlas.glyph(fam, Face::Regular, '\u{FFFD}');
    assert_ne!(fffd_slot, BLANK_SLOT);
    assert!(!tofu_atlas.slot_curves(fffd_slot).is_empty());

    // Uncovered printable codepoints resolve to U+FFFD tofu.
    for ch in ['\u{10FFFD}', '\u{0378}', '\u{100000}'] {
        let slot = tofu_atlas.glyph(fam, Face::Regular, ch);
        assert_eq!(
            slot, fffd_slot,
            "uncovered printable U+{:04X} must map to U+FFFD replacement slot",
            ch as u32
        );
    }

    // Controls, whitespace, ZW joiners, variation selectors, tags, and uncovered combining marks
    // MUST NEVER render U+FFFD tofu.
    for ch in [
        '\0',
        '\t',
        '\n',
        '\r',
        '\u{007F}',
        '\u{200B}',
        '\u{200C}',
        '\u{200D}',
        '\u{3000}',
        '\u{FE0E}',
        '\u{FE0F}',
        '\u{E0020}',
        '\u{1E000}',
    ] {
        let slot = tofu_atlas.glyph(fam, Face::Regular, ch);
        assert_ne!(
            slot, fffd_slot,
            "non-printing/combining U+{:04X} must never map to U+FFFD tofu",
            ch as u32
        );
        // Any font-covered empty whitespace/control is fine, otherwise BLANK_SLOT.
        if slot != BLANK_SLOT {
            assert!(
                tofu_atlas.slot_curves(slot).is_empty(),
                "non-printing U+{:04X} must not draw visible curves",
                ch as u32
            );
        }
    }
    assert_eq!(tofu_atlas.os_fallback_probe_count(), 0);
}

#[test]
fn resolve_text_handles_clusters_emoji_vs_flags_skin_tones_sprites_and_wide_chars() {
    let fonts_dir = assets_fonts_dir();
    let emoji = Arc::new(
        EmojiSheetIndex::load(&assets_atlas_dir().join("emoji-sheet.bin"))
            .expect("load emoji-sheet.bin"),
    );
    let (mut atlas, neon) = FontChainBuilder::new()
        .fonts_dir(&fonts_dir)
        .primary_family(MONASPACE_NEON_FAMILY)
        .emoji_source(emoji)
        .os_script_fallback(false)
        .missing_glyph_policy(MissingGlyphPolicy::Blank)
        .build()
        .expect("build atlas");

    // Plain ASCII with spaces.
    let hi = atlas.resolve_text(neon, Face::Regular, "Hi 3D");
    assert_eq!(hi.len(), 4);
    assert_eq!(
        hi.iter()
            .map(|g| (g.col_offset, g.span_cols, g.is_bitmap, g.is_sprite))
            .collect::<Vec<_>>(),
        vec![
            (0, 1, false, false),
            (1, 1, false, false),
            (3, 1, false, false),
            (4, 1, false, false),
        ]
    );
    assert_eq!(text_display_cols("Hi 3D"), 5);

    // Sprites + emoji + VS16/VS15 + ZWJ + skin tone + keycap + flag + combining mark.
    let sample = "╭🔥😀❤️❤︎👨‍👩‍👧👍🏽1️⃣🇺🇸e\u{0301}";
    let glyphs = atlas.resolve_text(neon, Face::Regular, sample);
    assert_eq!(glyphs.len(), 10, "expected 10 shaped grapheme clusters");

    let expected: &[(u32, u8, bool, bool)] = &[
        (0, 1, false, true),   // ╭ sprite
        (1, 2, true, false),   // 🔥 astral emoji
        (3, 2, true, false),   // 😀 astral emoji
        (5, 2, true, false),   // ❤️ (2764+FE0F) color emoji
        (7, 1, false, false),  // ❤︎ (2764+FE0E) monochrome outline
        (8, 2, true, false),   // 👨‍👩‍👧 ZWJ family
        (10, 2, true, false),  // 👍🏽 skin tone
        (12, 2, true, false),  // 1️⃣ keycap
        (14, 2, true, false),  // 🇺🇸 flag
        (16, 1, false, false), // e\u{0301} combining mark
    ];
    let actual: Vec<(u32, u8, bool, bool)> = glyphs
        .iter()
        .map(|g| (g.col_offset, g.span_cols, g.is_bitmap, g.is_sprite))
        .collect();
    assert_eq!(actual, expected);
    assert_eq!(text_display_cols(sample), 17);

    // Verify exact slot identity for VS16 vs VS15 and combining mark.
    assert_eq!(glyphs[4].slot, atlas.glyph(neon, Face::Regular, '❤'));
    assert_eq!(glyphs[9].slot, atlas.glyph(neon, Face::Regular, 'é'));
    assert_eq!(
        atlas.map_entry(glyphs[5].slot),
        read_baked_glyphmap_entry(6819),
        "ZWJ family slot must match baked glyphmap"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn lazy_os_script_fallback_discovers_cjk_once_and_caches_misses() {
    let fonts_dir = assets_fonts_dir();
    let (mut atlas, neon) = FontChainBuilder::new()
        .fonts_dir(&fonts_dir)
        .primary_family(MONASPACE_NEON_FAMILY)
        .os_script_fallback(true)
        .missing_glyph_policy(MissingGlyphPolicy::ReplacementChar)
        .build()
        .expect("build atlas with OS script fallback");

    // 0 OS probes at startup and for ASCII / sprites / bundled glyphs.
    assert_eq!(atlas.os_fallback_probe_count(), 0);
    let _ = atlas.glyph(neon, Face::Regular, 'A');
    let _ = atlas.glyph(neon, Face::Regular, '╭');
    let fffd_slot = atlas.glyph(neon, Face::Regular, '\u{FFFD}');
    assert_eq!(atlas.os_fallback_probe_count(), 0);

    // Non-printing/whitespace/combining chars never spawn an OS probe.
    for ch in ['\0', '\t', '\u{3000}', '\u{200D}', '\u{FE0F}', '\u{1E000}'] {
        let _ = atlas.glyph(neon, Face::Regular, ch);
    }
    assert_eq!(atlas.os_fallback_probe_count(), 0);

    // First CJK miss probes OS once and appends the discovered font to the live fallback list.
    let fonts_before = atlas.font_count();
    let han = atlas.glyph(neon, Face::Regular, '漢');
    assert_eq!(atlas.os_fallback_probe_count(), 1);
    assert_ne!(han, BLANK_SLOT);
    assert_ne!(
        han, fffd_slot,
        "CJK '漢' should resolve from an OS font, not tofu"
    );
    assert!(!atlas.slot_curves(han).is_empty());
    assert_eq!(atlas.font_count(), fonts_before + 1);

    // Subsequent CJK characters covered by the same discovered font resolve from memory with
    // ZERO additional OS probes, including after swapping to a sibling primary family.
    let zi = atlas.glyph(neon, Face::Regular, '字');
    assert_ne!(zi, BLANK_SLOT);
    assert_ne!(zi, fffd_slot);
    assert_eq!(atlas.os_fallback_probe_count(), 1);

    let cousine = atlas.family_id(DEFAULT_FONT_FAMILY).expect("cousine");
    let han_cousine = atlas.glyph(cousine, Face::Regular, '漢');
    assert_eq!(
        han_cousine, han,
        "shared OS fallback must work across sibling families"
    );
    assert_eq!(atlas.os_fallback_probe_count(), 1);

    // Truly uncovered printable codepoint probes once, falls back to U+FFFD tofu, and caches
    // the miss so re-querying (even on another face/family) never re-spawns a subprocess.
    let missing1 = atlas.glyph(neon, Face::Regular, '\u{10FFFD}');
    assert_eq!(missing1, fffd_slot);
    assert_eq!(atlas.os_fallback_probe_count(), 2);

    let missing2 = atlas.glyph(cousine, Face::Bold, '\u{10FFFD}');
    assert_ne!(missing2, BLANK_SLOT);
    assert_eq!(
        atlas.os_fallback_probe_count(),
        2,
        "cached miss must not re-spawn fc-match"
    );

    // Cluster-aware resolve_text over mixed ASCII + CJK produces 2-col span for '漢'.
    let mixed = atlas.resolve_text(neon, Face::Regular, "A漢B");
    assert_eq!(mixed.len(), 3);
    assert_eq!((mixed[0].col_offset, mixed[0].span_cols), (0, 1));
    assert_eq!((mixed[1].col_offset, mixed[1].span_cols), (1, 2));
    assert_eq!((mixed[2].col_offset, mixed[2].span_cols), (3, 1));
    assert_eq!(mixed[1].slot, han);
    assert_eq!(text_display_cols("A漢B"), 4);

    // Probing 500+ uncovered astral / PUA / non-character codepoints stays fast (cached
    // in-memory index, zero per-codepoint subprocess storm) and resolves cleanly to tofu.
    for cp in (0x1FA80u32..0x1FC00u32).chain(0x10_FE00..0x10_FF00) {
        let slot = atlas.glyph_u32(neon, Face::Regular, cp);
        assert_ne!(slot, BLANK_SLOT, "U+{cp:04X} should fall back to U+FFFD");
    }

    // Batch discovery returns deduplicated OS fallback fonts covering CJK while ignoring
    // ineligible / uncovered codepoints.
    let batch_cps: Vec<u32> = std::iter::once('漢' as u32)
        .chain(std::iter::once('字' as u32))
        .chain(0x1FA80u32..0x1FB00u32)
        .chain(0x10_FF00..0x10_FF40)
        .collect();
    let empty_loaded = std::collections::HashSet::new();
    let found = glyph_font::find_os_fallback_fonts_for_codepoints(&batch_cps, &empty_loaded);
    assert!(
        !found.is_empty(),
        "batch OS fallback must discover at least one CJK font"
    );
    let unique_keys: std::collections::HashSet<_> =
        found.iter().map(|f| (&f.path, f.face_index)).collect();
    assert_eq!(
        unique_keys.len(),
        found.len(),
        "batch OS fallback must not return duplicate (path, face_index) entries"
    );
}
