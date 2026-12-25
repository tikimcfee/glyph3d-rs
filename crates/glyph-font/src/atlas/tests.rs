//! Unit tests for [`super::FontAtlas`], caching, freeze semantics, and `cmap` parity.

use std::hint::black_box;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use skrifa::{FontRef, MetadataProvider};

use crate::constants::BLANK_SLOT;
use crate::fast_hash::FxHashMap;
use crate::text_run::{cluster_display_width, grapheme_clusters, is_blank_cluster};

use super::types::{SPRITE_LUT_BASE, SPRITE_LUT_LEN};
use super::{Face, FontAtlas, ResolvedTextGlyph, Slot};

#[test]
#[ignore = "baseline microbench for Bet B1; run in --release with -- --ignored --nocapture"]
fn bench_b1_cluster_cache_hits() {
    const BATCHES: usize = 200;
    const LOOKUPS_PER_BATCH: usize = 1_000;
    const TOTAL_LOOKUPS: usize = BATCHES * LOOKUPS_PER_BATCH;

    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root");
    let specs = crate::default_font_chain(&workspace_root.join("assets/fonts"));
    let emoji = crate::EmojiSheetIndex::load(&workspace_root.join("assets/atlas/emoji-sheet.bin"))
        .expect("load emoji-sheet.bin");
    let mut atlas = FontAtlas::load(&specs)
        .expect("load default font chain")
        .with_emoji_source(emoji);
    let family = atlas
        .family_id(crate::MONASPACE_NEON_FAMILY)
        .unwrap_or_else(|| atlas.default_family());

    let clusters: [&str; 32] = [
        "e\u{0301}",
        "a\u{0308}",
        "o\u{0302}",
        "u\u{0300}",
        "n\u{0303}",
        "c\u{0327}",
        "A\u{030A}",
        "s\u{030C}",
        "x\u{0301}",
        "q\u{0308}\u{0304}",
        "a\u{0301}\u{0323}",
        "o\u{0304}\u{0301}",
        "i\u{0308}",
        "z\u{0307}",
        "g\u{0306}",
        "u\u{030B}",
        "\u{1F469}\u{200D}\u{1F4BB}",
        "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
        "\u{2705}\u{FE0F}",
        "\u{26A0}\u{FE0F}",
        "\u{2764}\u{FE0F}",
        "\u{2764}\u{FE0E}",
        "\u{2728}\u{FE0F}",
        "\u{1F44D}\u{1F3FD}",
        "\u{1F44B}\u{1F3FC}",
        "\u{1F1FA}\u{1F1F8}",
        "\u{1F1EF}\u{1F1F5}",
        "1\u{FE0F}\u{20E3}",
        "2\u{FE0F}\u{20E3}",
        "\u{1F3F3}\u{FE0F}\u{200D}\u{1F308}",
        "\u{2699}\u{FE0F}",
        "\u{270F}\u{FE0F}",
    ];
    for &c in &clusters {
        assert!(c.chars().count() >= 2, "cluster {c:?} must be multi-scalar");
        let slot = atlas.cluster(family, Face::Regular, c);
        black_box(slot);
    }
    let cached_count =
        |a: &FontAtlas| -> usize { a.caches.cluster_cache.iter().map(FxHashMap::len).sum() };
    assert_eq!(cached_count(&atlas), clusters.len());

    let mut batch_ns = Vec::with_capacity(BATCHES);
    let mut slot_acc = 0u32;
    let total_start = Instant::now();
    for batch in 0..BATCHES {
        let t0 = Instant::now();
        let base = batch * LOOKUPS_PER_BATCH;
        for j in 0..LOOKUPS_PER_BATCH {
            let cluster = black_box(clusters[(base + j) & 31]);
            let slot = atlas.cluster(family, Face::Regular, cluster);
            slot_acc = slot_acc.wrapping_add(slot);
        }
        batch_ns.push(t0.elapsed().as_nanos());
    }
    let total_ms = total_start.elapsed().as_secs_f64() * 1e3;
    black_box(slot_acc);
    assert_eq!(
        cached_count(&atlas),
        clusters.len(),
        "all timed lookups must hit cluster_cache"
    );

    batch_ns.sort_unstable();
    let p50_ns = batch_ns[BATCHES / 2] as f64 / LOOKUPS_PER_BATCH as f64;
    let p95_ns = batch_ns[((BATCHES - 1) * 95) / 100] as f64 / LOOKUPS_PER_BATCH as f64;
    let mean_ns = batch_ns.iter().sum::<u128>() as f64 / TOTAL_LOOKUPS as f64;
    println!(
        "bench_b1_cluster_cache_hits clusters={} lookups={TOTAL_LOOKUPS}: \
         p50={p50_ns:.1} ns/lookup p95={p95_ns:.1} ns/lookup mean={mean_ns:.1} ns/lookup \
         total={total_ms:.2} ms",
        clusters.len(),
    );
}

#[test]
fn a_frozen_atlas_hands_out_nothing_new_and_nothing_at_or_above_its_mark() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root");
    let specs = crate::default_font_chain(&workspace_root.join("assets/fonts"));
    let mut atlas = FontAtlas::load(&specs).expect("load default font chain");
    let family = atlas.family_ids().into_iter().next().expect("a family");
    let family = atlas.family_id(family).expect("its id");

    // Three letters, then two stacks of marks no font has precomposed (composite slots),
    // then two more letters.
    let plain_a = atlas.glyph(family, Face::Regular, 'a');
    let plain_e = atlas.glyph(family, Face::Regular, 'e');
    let e_acute = atlas.glyph(family, Face::Regular, '\u{00e9}');
    let early_stack = "a\u{0301}\u{0302}\u{0303}";
    let late_stack = "a\u{0304}\u{0305}\u{0306}";
    let early = atlas.cluster(family, Face::Regular, early_stack);
    let late = atlas.cluster(family, Face::Regular, late_stack);
    let plain_z = atlas.glyph(family, Face::Regular, 'z');
    let n_tilde = atlas.glyph(family, Face::Regular, '\u{00f1}');
    assert!(plain_a < plain_e && plain_e < e_acute && e_acute < early && early < late);
    assert!(late < plain_z && plain_z < n_tilde);
    assert_eq!(atlas.frozen_from(), None);

    // The holder had room for everything up to the second stack, which never got there.
    atlas.freeze(late);
    assert_eq!(atlas.frozen_from(), Some(late));
    let slots = atlas.slot_count();
    let cached: usize = atlas.caches.cluster_cache.iter().map(FxHashMap::len).sum();

    // Below the mark: as ever.
    assert_eq!(atlas.glyph(family, Face::Regular, 'a'), plain_a);
    assert_eq!(atlas.cluster(family, Face::Regular, early_stack), early);
    // At the mark, though cached: its first letter stands for it. A letter above the mark
    // is nothing, alone or under marks.
    assert_eq!(atlas.cluster(family, Face::Regular, late_stack), plain_a);
    assert_eq!(atlas.glyph(family, Face::Regular, 'z'), BLANK_SLOT);
    assert_eq!(
        atlas.cluster(family, Face::Regular, "z\u{0301}\u{0302}\u{0303}"),
        BLANK_SLOT
    );
    // Never composed: its first letter as written, if that was asked for before.
    assert_eq!(
        atlas.cluster(family, Face::Regular, "e\u{0301}\u{0302}\u{0303}"),
        plain_e
    );
    assert_eq!(
        atlas.cluster(family, Face::Regular, "o\u{0301}\u{0302}\u{0303}"),
        BLANK_SLOT,
        "a letter nobody asked for was made for a frozen atlas"
    );
    // A glyph never asked for: nothing.
    assert_eq!(atlas.glyph(family, Face::Regular, '\u{0416}'), BLANK_SLOT);
    assert_eq!(atlas.cluster(family, Face::Regular, "\u{0416}"), BLANK_SLOT);
    // However much is asked, nothing is made and nothing is kept.
    for n in 0..500u32 {
        let mark = char::from_u32(0x0300 + n % 0x60).expect("a combining mark");
        let text: String = ['e', '\u{0301}', mark, '\u{0303}', '\u{0304}']
            .iter()
            .collect();
        assert_eq!(atlas.cluster(family, Face::Regular, &text), plain_e);
        let _ = atlas.glyph_u32(family, Face::Regular, 0x4e00 + n);
    }
    assert_eq!(atlas.slot_count(), slots, "a frozen atlas made slots");
    assert_eq!(
        atlas
            .caches
            .cluster_cache
            .iter()
            .map(FxHashMap::len)
            .sum::<usize>(),
        cached,
        "a frozen atlas kept the clusters it was asked for"
    );
    // A run of text takes its letters from the same tables, and the lists of what is
    // cached are for whoever copies them (a scene's glyph trie): neither hands out a
    // slot from the mark up.
    let mut run = Vec::new();
    let cols = atlas.resolve_text_into(family, Face::Regular, "a ze", &mut run);
    assert_eq!(
        cols, 4,
        "a letter that draws nothing still takes its column"
    );
    let run: Vec<(Slot, u32)> = run.iter().map(|g| (g.slot, g.col_offset)).collect();
    assert_eq!(run, [(plain_a, 0), (plain_e, 3)]);
    let clusters: Vec<(&str, Slot)> = atlas.cached_clusters_for(family, Face::Regular).collect();
    assert_eq!(clusters, [(early_stack, early)]);
    let scalars: Vec<(u32, Slot)> = atlas.cached_scalars_for(family, Face::Regular).collect();
    assert_eq!(scalars, [(0xe9, e_acute)]);
    // A later freeze cannot thaw what an earlier one froze.
    atlas.freeze(late + 100);
    assert_eq!(atlas.frozen_from(), Some(late));
}

#[test]
fn cluster_cache_hits_preserve_slots_and_invalidate_on_emoji_source_change() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root");
    let specs = crate::default_font_chain(&workspace_root.join("assets/fonts"));
    let mut atlas = FontAtlas::load(&specs).expect("load default font chain");
    let epoch_initial = atlas.routing_epoch();

    let other = FontAtlas::load(&specs).expect("load second atlas");
    assert_ne!(
        other.routing_epoch(),
        epoch_initial,
        "freshly loaded atlases must carry distinct routing epochs"
    );

    let family = atlas
        .family_id(crate::MONASPACE_NEON_FAMILY)
        .unwrap_or_else(|| atlas.default_family());
    let reg_e = atlas.cluster(family, Face::Regular, "e\u{0301}");
    let bold_e = atlas.cluster(family, Face::Bold, "e\u{0301}");
    assert_ne!(reg_e, BLANK_SLOT);
    assert_eq!(atlas.cluster(family, Face::Regular, "e\u{0301}"), reg_e);
    assert_eq!(atlas.cluster(family, Face::Bold, "e\u{0301}"), bold_e);
    assert_eq!(
        atlas
            .caches
            .cluster_cache
            .iter()
            .filter(|m| !m.is_empty())
            .count(),
        2
    );

    let emoji = crate::EmojiSheetIndex::load(&workspace_root.join("assets/atlas/emoji-sheet.bin"))
        .expect("load emoji-sheet.bin");
    let heart_before = atlas.cluster(family, Face::Regular, "\u{2764}\u{FE0F}");
    atlas.set_emoji_source(Some(Arc::new(emoji)));
    assert_ne!(atlas.routing_epoch(), epoch_initial);
    assert!(atlas.caches.cluster_cache.iter().all(FxHashMap::is_empty));

    let heart_after = atlas.cluster(family, Face::Regular, "\u{2764}\u{FE0F}");
    assert_ne!(heart_after, BLANK_SLOT);
    assert_ne!(heart_after, heart_before);
    assert!(atlas.is_bitmap_slot(heart_after));
    assert_eq!(
        atlas.cluster(family, Face::Regular, "\u{2764}\u{FE0F}"),
        heart_after
    );
}

#[test]
fn loaded_font_cmap_cache_matches_skrifa_and_skips_reparse_on_fallback_misses() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root");
    let specs = crate::default_font_chain(&workspace_root.join("assets/fonts"));
    let mut atlas = FontAtlas::load(&specs).expect("load default font chain");

    // Exhaustive parity check across the entire BMP (0..=0xFFFF), the emoji/symbol planes
    // (0x1F000..=0x1FFFF), all mapped cmap codepoints, and out-of-range/surrogate edges:
    // cached CmapCache must match fresh FontRef::from_index().charmap().map() 100%.
    for font_idx in 0..atlas.font_count() {
        let Some(loaded) = atlas.ensure_font(font_idx) else {
            continue;
        };
        let raw_face =
            FontRef::from_index(&loaded.bytes, loaded.face_index).expect("parse raw face");
        let charmap = raw_face.charmap();
        let check = |cp: u32| {
            let expected = char::from_u32(cp)
                .and_then(|ch| charmap.map(ch))
                .and_then(|g| u16::try_from(g.to_u32()).ok())
                .filter(|&g| g != 0);
            assert_eq!(
                loaded.glyph_id(cp),
                expected,
                "cmap mismatch on font '{}' U+{cp:04X}",
                loaded.name
            );
        };
        for cp in (0u32..=0xFFFF)
            .chain(0x1F000..=0x1FFFF)
            .chain(0xE0000..=0xE0200)
            .chain([0x10_FFFD, 0x10_FFFF, 0x11_0000, u32::MAX])
        {
            check(cp);
        }
        // Also verify every single codepoint present in the charmap of this font.
        for (cp, _) in charmap.mappings() {
            check(cp);
        }
    }

    // Snapshot parse_calls across all loaded fonts, then probe hundreds of uncovered
    // private-use / unassigned codepoints (fallback misses) + repeated glyph_id queries:
    // parse_calls must stay 100% unchanged (ZERO FontRef::from_index calls on miss probes).
    let parses_before: Vec<usize> = (0..atlas.font_count())
        .map(|i| {
            atlas
                .ensure_font(i)
                .map_or(0, |f| f.parse_calls.load(Ordering::Relaxed))
        })
        .collect();

    let fam = atlas.default_family();
    // Plane-16 high private/non-character range uncovered by all bundled fonts:
    for cp in 0x10_FF00u32..0x10_FF80u32 {
        assert_eq!(atlas.glyph_u32(fam, Face::Regular, cp), BLANK_SLOT);
    }
    // Also probe every loaded font's glyph_id directly for hits and misses.
    for font_idx in 0..atlas.font_count() {
        if let Some(loaded) = atlas.ensure_font(font_idx) {
            let _ = loaded.glyph_id('A' as u32);
            let _ = loaded.glyph_id(0x10_FFFD);
        }
    }

    let parses_after: Vec<usize> = (0..atlas.font_count())
        .map(|i| {
            atlas
                .ensure_font(i)
                .map_or(0, |f| f.parse_calls.load(Ordering::Relaxed))
        })
        .collect();
    assert_eq!(
        parses_before, parses_after,
        "fallback probes and cmap misses must not re-parse skrifa::FontRef"
    );
}

#[test]
fn slot_advance_em_records_outlines_sprites_bitmaps_and_composites() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root");
    let specs = crate::default_font_chain(&workspace_root.join("assets/fonts"));
    let emoji = crate::EmojiSheetIndex::load(&workspace_root.join("assets/atlas/emoji-sheet.bin"))
        .expect("load emoji-sheet.bin");
    let mut atlas = FontAtlas::load(&specs)
        .expect("load default font chain")
        .with_emoji_source(emoji);
    let cousine = atlas.family_id("cousine").expect("cousine family");
    let cm = atlas.family_metrics(cousine);
    let expected_cousine_adv = (cm.advance_fu as f64 / cm.extents.em_height()) as f32;

    assert_eq!(atlas.slot_advance_em(BLANK_SLOT), 0.0);

    let a_slot = atlas.glyph(cousine, Face::Regular, 'A');
    assert_eq!(
        atlas.slot_advance_em(a_slot).to_bits(),
        expected_cousine_adv.to_bits(),
        "Cousine 'A' advance_em must match exact advance_fu / em_height"
    );

    let box_slot = atlas.glyph(cousine, Face::Regular, '─');
    assert!(atlas.is_sprite_slot(box_slot));
    assert_eq!(
        atlas.slot_advance_em(box_slot).to_bits(),
        cm.aspect.to_bits(),
        "sprite advance_em must match its family cell aspect"
    );

    let emoji_slot = atlas.glyph(cousine, Face::Regular, '😀');
    assert!(atlas.is_bitmap_slot(emoji_slot));
    let dm = atlas.family_metrics(atlas.default_family());
    let expected_bitmap_adv = ((2 * dm.advance_fu) as f64 / dm.extents.em_height()) as f32;
    assert_eq!(
        atlas.slot_advance_em(emoji_slot).to_bits(),
        expected_bitmap_adv.to_bits(),
        "bitmap emoji advance_em must match 2x primary cell advance"
    );

    let comp_slot = atlas.cluster(cousine, Face::Regular, "x\u{0301}");
    assert!(atlas.is_composite_slot(comp_slot));
    assert!(
        (atlas.slot_advance_em(comp_slot) - expected_cousine_adv).abs() < 1e-6,
        "composite cluster advance_em must match its base cell advance"
    );

    // BMP Emoji_Presentation=Yes (⚡, ⌚, ✅, ✨, ⭐) prefer colour bitmap, while explicit
    // VS15 (U+FE0E) still forces monochrome outline rendering.
    for ch in ['⚡', '⌚', '✅', '✨', '⭐'] {
        let s = atlas.glyph(cousine, Face::Regular, ch);
        assert!(
            atlas.is_bitmap_slot(s),
            "BMP Emoji_Presentation '{ch}' (U+{:04X}) must route to bitmap",
            ch as u32
        );
    }
    let bolt_text = atlas.cluster(cousine, Face::Regular, "\u{26A1}\u{FE0E}");
    assert!(
        !atlas.is_bitmap_slot(bolt_text),
        "VS15 bolt must stay monochrome outline"
    );
}

#[test]
fn slot_modes_match_provenance_maps_across_all_slot_kinds() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root");
    let specs = crate::default_font_chain(&workspace_root.join("assets/fonts"));
    let emoji = crate::EmojiSheetIndex::load(&workspace_root.join("assets/atlas/emoji-sheet.bin"))
        .expect("load emoji-sheet.bin");
    let mut atlas = FontAtlas::load(&specs)
        .expect("load default font chain")
        .with_emoji_source(emoji);
    let fam = atlas.default_family();

    let outline = atlas.glyph(fam, Face::Regular, 'A');
    let sprite_box = atlas.glyph(fam, Face::Regular, '╭');
    let sprite_braille = atlas.glyph(fam, Face::Regular, '⣿');
    let bitmap = atlas.glyph(fam, Face::Regular, '😀');
    let composite = atlas.cluster(fam, Face::Regular, "x\u{0301}");
    let external = atlas.allocate_slot();

    assert!(!atlas.is_bitmap_slot(BLANK_SLOT) && !atlas.is_sprite_slot(BLANK_SLOT));
    assert!(!atlas.is_bitmap_slot(outline) && !atlas.is_sprite_slot(outline));
    assert!(!atlas.is_bitmap_slot(sprite_box) && atlas.is_sprite_slot(sprite_box));
    assert!(!atlas.is_bitmap_slot(sprite_braille) && atlas.is_sprite_slot(sprite_braille));
    assert!(atlas.is_bitmap_slot(bitmap) && !atlas.is_sprite_slot(bitmap));
    assert!(!atlas.is_bitmap_slot(composite) && !atlas.is_sprite_slot(composite));
    assert!(!atlas.is_bitmap_slot(external) && !atlas.is_sprite_slot(external));
    assert!(!atlas.is_bitmap_slot(u32::MAX) && !atlas.is_sprite_slot(u32::MAX));

    for slot in 0..atlas.slot_count() {
        assert_eq!(
            atlas.is_bitmap_slot(slot),
            atlas.slots.bitmap_sources.contains_key(&slot),
            "bitmap mode mismatch at slot {slot}"
        );
        assert_eq!(
            atlas.is_sprite_slot(slot),
            atlas.slots.sprite_sources.contains_key(&slot),
            "sprite mode mismatch at slot {slot}"
        );
    }
}

#[test]
fn resolve_text_into_ascii_fast_path_matches_grapheme_reference() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root");
    let specs = crate::default_font_chain(&workspace_root.join("assets/fonts"));
    let mut atlas_fast = FontAtlas::load(&specs).expect("load fast atlas");
    let mut atlas_ref = FontAtlas::load(&specs).expect("load ref atlas");
    let fam = atlas_fast.default_family();

    let samples = [
        "",
        "   ",
        "Hello, world! 0123456789 ~!@#$%^&*()-_=+[]{}|;:',.<>/?",
        "\x00\x01\t\r\n\x1f leading and \r\n trailing \x7f",
        " \r\n\t ",
        "a b  c   d",
    ];

    // Check both cold (first pass) and warm (second pass) parity against grapheme_clusters.
    for _pass in 0..2 {
        for face in [Face::Regular, Face::Bold, Face::Italic, Face::BoldItalic] {
            for &text in &samples {
                let mut fast_out = Vec::new();
                let fast_cols = atlas_fast.resolve_text_into(fam, face, text, &mut fast_out);

                let mut ref_out = Vec::new();
                let mut ref_cols = 0u32;
                for cluster in grapheme_clusters(text) {
                    let span_cols = cluster_display_width(cluster);
                    if span_cols > 0 && !is_blank_cluster(cluster) {
                        let slot = atlas_ref.cluster(fam, face, cluster);
                        if slot != BLANK_SLOT {
                            ref_out.push(ResolvedTextGlyph {
                                slot,
                                col_offset: ref_cols,
                                span_cols,
                                is_bitmap: atlas_ref.is_bitmap_slot(slot),
                                is_sprite: atlas_ref.is_sprite_slot(slot),
                            });
                        }
                    }
                    ref_cols = ref_cols.saturating_add(u32::from(span_cols));
                }

                assert_eq!(fast_cols, ref_cols, "col mismatch for {text:?} ({face:?})");
                assert_eq!(fast_out, ref_out, "glyph mismatch for {text:?} ({face:?})");
            }
        }
    }
}

#[test]
fn sprite_lut_and_cached_iterators_match_direct_routing() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root");
    let specs = crate::default_font_chain(&workspace_root.join("assets/fonts"));
    let emoji = crate::EmojiSheetIndex::load(&workspace_root.join("assets/atlas/emoji-sheet.bin"))
        .expect("load emoji-sheet.bin");
    let mut atlas = FontAtlas::load(&specs)
        .expect("load default font chain")
        .with_emoji_source(emoji);
    let fam = atlas.default_family();

    // Warm all 160 box-drawing + block-element sprites via Regular and check Bold hits LUT.
    for cp in SPRITE_LUT_BASE..SPRITE_LUT_BASE + SPRITE_LUT_LEN as u32 {
        let reg = atlas.glyph_u32(fam, Face::Regular, cp);
        assert_ne!(reg, BLANK_SLOT);
        assert!(atlas.is_sprite_slot(reg));
        let bold = atlas.glyph_u32(fam, Face::Bold, cp);
        assert_eq!(bold, reg, "sprite U+{cp:04X} must be face-independent");
    }
    let lambda = atlas.glyph(fam, Face::Regular, 'λ');
    let rocket = atlas.glyph(fam, Face::Regular, '🚀');
    let cluster = atlas.cluster(fam, Face::Regular, "x\u{0301}");

    let scalars: FxHashMap<u32, Slot> = atlas.cached_scalars_for(fam, Face::Regular).collect();
    assert_eq!(scalars.get(&('λ' as u32)), Some(&lambda));
    assert_eq!(scalars.get(&('🚀' as u32)), Some(&rocket));
    assert_eq!(
        scalars.get(&0x2500),
        Some(&atlas.glyph_u32(fam, Face::Regular, 0x2500))
    );
    assert_eq!(
        scalars.get(&0x259F),
        Some(&atlas.glyph_u32(fam, Face::Regular, 0x259F))
    );
    // Ensure zero duplicate codepoints from cached_scalars_for.
    let scalar_vec: Vec<_> = atlas.cached_scalars_for(fam, Face::Regular).collect();
    assert_eq!(scalar_vec.len(), scalars.len());

    let clusters: FxHashMap<&str, Slot> = atlas.cached_clusters_for(fam, Face::Regular).collect();
    assert_eq!(clusters.get("x\u{0301}"), Some(&cluster));

    // Cache invalidation clears sprite_lut, lookup_cache, and cluster_cache.
    atlas.invalidate_routing_caches();
    assert_eq!(atlas.cached_scalars_for(fam, Face::Regular).count(), 0);
    assert_eq!(atlas.cached_clusters_for(fam, Face::Regular).count(), 0);
}
