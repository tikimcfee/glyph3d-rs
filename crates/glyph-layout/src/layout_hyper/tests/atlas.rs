//! Live `FontAtlas` and `TrieSnapshot` 2-phase Pass 1 miss-collection tests
//! for `layout_hyper`.

use std::sync::Arc;

use super::super::{chunk, layout_hyper_with_font, HyperLayout, Pass1MissStats};
use crate::text::fu_to_world;
use glyph_field::GlyphFieldMode;
use glyph_scene_data::layout_types::{GlyphArena, ItemParams, LayoutItem, Paint};
use glyph_text::TrieSnapshot;

fn build_live_atlas_and_emoji(
    primary_family: &str,
    with_emoji: bool,
) -> (
    glyph_font::FontAtlas,
    glyph_font::FamilyId,
    Option<Arc<glyph_text::SparseEmojiSource>>,
) {
    let fonts_dir = glyph_text::repo_assets_dir().join("fonts");
    let emoji = with_emoji.then(|| {
        Arc::new(glyph_text::SparseEmojiSource::open_default().expect("open emoji-sheet.bin"))
    });
    let mut builder = glyph_font::FontChainBuilder::new()
        .fonts_dir(&fonts_dir)
        .primary_family(primary_family)
        .os_script_fallback(false)
        .missing_glyph_policy(glyph_font::MissingGlyphPolicy::Blank);
    if let Some(src) = &emoji {
        builder = builder.emoji_source(Arc::clone(src) as Arc<dyn glyph_font::EmojiSource>);
    }
    let (atlas, fam) = builder.build().expect("build FontAtlas chain");
    (atlas, fam, emoji)
}

#[test]
fn run_with_atlas_ascii_has_zero_misses_and_matches_fold_oracle() {
    use glyph_scene_data::layout_types::DEFAULT_COLOR_PACKED;

    let (mut atlas, fam, emoji) = build_live_atlas_and_emoji("cousine", true);
    let mut snapshot = TrieSnapshot::new(
        &mut atlas,
        fam,
        glyph_font::Face::Regular,
        emoji.as_deref().map(|e| e.index()),
    );
    // Multi-chunk pure ASCII (>64 KiB) exercises parallel Rayon Pass 1 + Pass 2.
    let mut big_ascii = String::with_capacity(80 * 1024);
    for i in 0..2000 {
        big_ascii.push_str(&format!("let line_{i:04} = value + 42; // pure ascii\n"));
    }
    assert!(big_ascii.len() > chunk::CHUNK_THRESHOLD_BYTES);

    let params = ItemParams {
        line_height: 1.25,
        wrap_width: 80,
        ..ItemParams::default()
    };
    let items = [LayoutItem {
        bytes: big_ascii.as_bytes(),
        params,
        group_id: 0,
        paint: Paint::Flat(DEFAULT_COLOR_PACKED),
    }];

    // 1. Derived path via HyperLayout::run_with_atlas.
    let mut derived_arena = GlyphArena::new();
    let mut derived_engine =
        HyperLayout::for_field(crate::budget::SlotHome::host(), GlyphFieldMode::Derived);
    let (derived_placements, stats) = derived_engine
        .run_with_atlas(&items, &mut derived_arena, &mut atlas, &mut snapshot)
        .expect("derived run_with_atlas");

    assert_eq!(
        stats.scalar_misses, 0,
        "pure ASCII must have 0 scalar misses"
    );
    assert_eq!(
        stats.sequence_misses, 0,
        "pure ASCII must have 0 sequence misses"
    );
    assert_eq!(stats.chunks_rerun, 0, "pure ASCII must re-run 0 chunks");
    assert_eq!(
        emoji.as_ref().expect("emoji").allocated_count(),
        0,
        "pure ASCII must decode 0 emoji PNGs"
    );

    let derived_emitted = derived_arena
        .take_emitted()
        .expect("Derived mode emits host blocks");
    assert_eq!(
        derived_emitted.slots.len(),
        derived_placements[0].slot_count as usize
    );

    // 2. Cross-check against fold::run_pipeline and rederive_cached over the same snapshot.
    let expected = crate::hyper_oracle::reference_item(big_ascii.as_bytes(), &params, &snapshot);
    let expected_survivors: Vec<_> = expected
        .records
        .iter()
        .filter(|r| r.glyph_id() != 0)
        .collect();
    assert_eq!(
        derived_placements[0].slot_count,
        expected_survivors.len() as u32
    );
    assert_eq!(
        derived_placements[0].record_count,
        expected.records.len() as u32
    );
    let rederived = crate::repo::rederive_cached(big_ascii.as_bytes(), &params, &snapshot)
        .expect("rederive_cached");
    assert_eq!(rederived.len(), expected.records.len());
    for (idx, (got, want)) in rederived.iter().zip(&expected.records).enumerate() {
        assert_eq!(got.glyph_id(), want.glyph_id(), "record {idx} glyph_id");
        assert_eq!(got.x().to_bits(), want.x().to_bits(), "record {idx} x");
        assert_eq!(got.y().to_bits(), want.y().to_bits(), "record {idx} y");
        assert_eq!(got.z().to_bits(), want.z().to_bits(), "record {idx} z");
    }
}

#[test]
fn run_with_atlas_cjk_emoji_and_zwj_vs16_selectively_reruns_only_wide_chunks() {
    use glyph_scene_data::layout_types::DEFAULT_COLOR_PACKED;

    let (mut atlas, fam, emoji) = build_live_atlas_and_emoji("cousine", true);
    let emoji = emoji.expect("emoji source");
    let mut snapshot = TrieSnapshot::new(
        &mut atlas,
        fam,
        glyph_font::Face::Regular,
        Some(emoji.index()),
    );

    // Item 0: multi-chunk pure ASCII (>70 KiB -> 2 chunks): 0 misses, 0 re-runs.
    let mut ascii_big = String::with_capacity(80 * 1024);
    for i in 0..2200 {
        ascii_big.push_str(&format!("const ITEM_{i:04}: u32 = {i} * 3 + 1;\n"));
    }
    assert!(ascii_big.len() > chunk::CHUNK_THRESHOLD_BYTES);

    // Item 1: 1-col Latin non-ASCII: scalar misses resolve with 1-col predicted == actual -> 0 re-run!
    let latin = "caf\u{00E9} r\u{00E9}sum\u{00E9} na\u{00EF}ve\n";

    // Item 2: wide CJK + single colour emoji (including BMP Emoji_Presentation U+26A1):
    // scalar misses predicted 1-col non-emoji, resolve 2-col (and emoji) -> ONLY THIS CHUNK re-runs!
    let cjk_and_emoji = "\u{4E16}\u{754C} \u{1F600}\u{1F680}\u{26A1}\n";

    // Item 3: ZWJ, keycap+VS16, flag+ZWJ, skin-tone, regional flag sequences in Cluster mode:
    // sequence misses predict 2-col emoji == actual 2-col emoji -> 0 re-run!
    let sequences = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467} \
                     1\u{FE0F}\u{20E3} \
                     \u{1F3F3}\u{FE0F}\u{200D}\u{1F308} \
                     \u{1F44D}\u{1F3FD} \
                     \u{1F1FA}\u{1F1F8}\n";

    let params = ItemParams {
        line_height: 1.25,
        wrap_width: 40,
        cluster_mode: crate::fold::ClusterMode::Cluster,
        ..ItemParams::default()
    };
    let items = [
        LayoutItem {
            bytes: ascii_big.as_bytes(),
            params,
            group_id: 0,
            paint: Paint::Flat(DEFAULT_COLOR_PACKED),
        },
        LayoutItem {
            bytes: latin.as_bytes(),
            params,
            group_id: 1,
            paint: Paint::Flat(DEFAULT_COLOR_PACKED),
        },
        LayoutItem {
            bytes: cjk_and_emoji.as_bytes(),
            params,
            group_id: 2,
            paint: Paint::Flat(DEFAULT_COLOR_PACKED),
        },
        LayoutItem {
            bytes: sequences.as_bytes(),
            params,
            group_id: 3,
            paint: Paint::Flat(DEFAULT_COLOR_PACKED),
        },
    ];

    // Cold run: Pass-1 collects misses -> serial resolve -> selective re-run of ONLY Item 2!
    let mut cold_arena = GlyphArena::new();
    let mut engine =
        HyperLayout::for_field(crate::budget::SlotHome::host(), GlyphFieldMode::Derived);
    let (cold_placements, cold_stats) = engine
        .run_with_atlas(&items, &mut cold_arena, &mut atlas, &mut snapshot)
        .expect("cold run_with_atlas");

    assert_eq!(
        cold_stats.scalar_misses, 7,
        "expected é, ï, 世, 界, 😀, 🚀, ⚡ as 7 unique scalar misses"
    );
    assert_eq!(
        cold_stats.sequence_misses, 5,
        "expected 5 unique emoji sequences (family, 1️⃣, rainbow flag, thumbs-up+tone, US flag)"
    );
    assert_eq!(
        cold_stats.chunks_rerun, 1,
        "ONLY Item 2's wide CJK/single-emoji chunk should re-run (not ASCII, 1-col Latin, or accurately predicted sequences)"
    );
    // Only the 8 distinct emoji glyphs used (3 single + 5 sequences) decoded on demand!
    assert_eq!(emoji.allocated_count(), 8);

    // Verify per-slot emoji flag (zero hardcoded slot IDs) covers BMP ⚡ as well as astral & sequences.
    for cp in [0x1F600u32, 0x1F680, 0x26A1] {
        let e = snapshot.lookup(cp);
        assert_ne!(e.glyph_id, 0, "U+{cp:X} must resolve to a non-zero slot");
        assert!(
            snapshot.is_emoji_glyph(e.glyph_id),
            "U+{cp:X} (slot {}) must be flagged as bitmap emoji",
            e.glyph_id
        );
        assert_eq!(e.advance_fu, snapshot.bitmap_advance_fu);
    }
    // CJK is 2-col outline (NOT emoji).
    let cjk_entry = snapshot.lookup(0x4E16);
    assert_eq!(cjk_entry.advance_fu, snapshot.bitmap_advance_fu);
    assert!(!snapshot.is_emoji_glyph(cjk_entry.glyph_id));

    let cold_slots = cold_arena.take_emitted().expect("cold Derived slots").slots;
    let cold_words: Vec<u32> = (0..cold_slots.len() as u32)
        .flat_map(|k| cold_slots.slot(k).to_vec())
        .collect();

    // Warm re-run on the same snapshot: 0 misses, 0 re-runs, bit-identical output!
    let mut warm_arena = GlyphArena::new();
    let (warm_placements, warm_stats) = engine
        .run_with_atlas(&items, &mut warm_arena, &mut atlas, &mut snapshot)
        .expect("warm run_with_atlas");
    assert_eq!(warm_stats, Pass1MissStats::default());
    assert_eq!(warm_placements.len(), cold_placements.len());
    for (i, (a, b)) in cold_placements.iter().zip(&warm_placements).enumerate() {
        assert!(a.bit_eq(b), "warm placement {i} differed from cold");
    }
    let warm_slots = warm_arena.take_emitted().expect("warm Derived slots").slots;
    let warm_words: Vec<u32> = (0..warm_slots.len() as u32)
        .flat_map(|k| warm_slots.slot(k).to_vec())
        .collect();
    assert_eq!(
        cold_words, warm_words,
        "cold and warm DerivedSlot words must be bit-for-bit identical"
    );

    // Cross-check EVERY item against fold::run_pipeline over the patched snapshot.
    let mut host_arena = GlyphArena::new();
    let (host_placements, host_stats) = layout_hyper_with_font(
        &items,
        &mut host_arena,
        &mut atlas,
        &mut snapshot,
        None,
        GlyphFieldMode::Derived,
    )
    .expect("host layout_hyper_with_font");
    assert_eq!(host_stats, Pass1MissStats::default());
    let host_instances = host_arena.instances();
    for (i, item) in items.iter().enumerate() {
        let want = crate::hyper_oracle::reference_item(item.bytes, &item.params, &snapshot);
        let want_survivors: Vec<_> = want.records.iter().filter(|r| r.glyph_id() != 0).collect();
        assert_eq!(
            host_placements[i].slot_count,
            want_survivors.len() as u32,
            "item {i} survivor count"
        );
        assert_eq!(
            host_placements[i].record_count,
            want.records.len() as u32,
            "item {i} record count"
        );
        let got_slice = &host_instances[host_placements[i].slot_base as usize
            ..(host_placements[i].slot_base + host_placements[i].slot_count) as usize];
        for (k, (g, w)) in got_slice.iter().zip(&want_survivors).enumerate() {
            assert_eq!(g.glyph_id, w.glyph_id(), "item {i} slot {k} glyph_id");
            assert_eq!(g.pos[0].to_bits(), w.x().to_bits(), "item {i} slot {k} x");
            assert_eq!(g.pos[1].to_bits(), w.y().to_bits(), "item {i} slot {k} y");
            assert_eq!(g.pos[2].to_bits(), w.z().to_bits(), "item {i} slot {k} z");
        }
    }

    // Edge case: snapshot with EmojiSheetIndex paired with an emoji-less FontAtlas.
    // The sequence miss fails to resolve (BLANK_SLOT), triggers re-run, and the loop
    // collects and resolves the newly exposed constituent scalars so zero FLAG_UNRESOLVED
    // survive into Pass 2.
    let (mut no_emoji_atlas, no_emoji_fam, _) = build_live_atlas_and_emoji("cousine", false);
    let mut fallback_snap = TrieSnapshot::new(
        &mut no_emoji_atlas,
        no_emoji_fam,
        glyph_font::Face::Regular,
        Some(emoji.index()),
    );
    let seq_item = [LayoutItem {
        bytes: sequences.as_bytes(),
        params,
        group_id: 0,
        paint: Paint::Flat(DEFAULT_COLOR_PACKED),
    }];
    let mut fb_arena = GlyphArena::new();
    let (fb_placements, fb_stats) = layout_hyper_with_font(
        &seq_item,
        &mut fb_arena,
        &mut no_emoji_atlas,
        &mut fallback_snap,
        None,
        GlyphFieldMode::Derived,
    )
    .expect("emoji-less fallback layout");
    assert!(
        fb_stats.sequence_misses >= 5 && fb_stats.chunks_rerun >= 1,
        "unexpected emoji-less fallback stats: {fb_stats:?}"
    );
    let mut fb_arena2 = GlyphArena::new();
    let fb_placements2 = HyperLayout::new()
        .layout_with_trie(&seq_item, &mut fb_arena2, &fallback_snap)
        .expect("warm layout_with_trie after fallback");
    assert!(fb_placements[0].bit_eq(&fb_placements2[0]));
    assert_eq!(fb_arena.instances().len(), fb_arena2.instances().len());
}

#[test]
fn run_with_atlas_monaspace_neon_uses_live_metrics_and_rederive_cached() {
    use glyph_scene_data::layout_types::DEFAULT_COLOR_PACKED;

    let (mut atlas, fam, emoji) = build_live_atlas_and_emoji("monaspace-neon", true);
    let mut snapshot = TrieSnapshot::new(
        &mut atlas,
        fam,
        glyph_font::Face::Regular,
        emoji.as_deref().map(|e| e.index()),
    );
    // Prove we are NOT using hardcoded Cousine (1229 / 2320) metrics.
    assert_ne!(
        snapshot.metrics.advance_fu, 1229,
        "monaspace-neon must have distinct live advance_fu from Cousine (1229)"
    );
    let live_cell = fu_to_world(
        snapshot.metrics.advance_fu as i32,
        snapshot.metrics.em_height_fu,
    );
    let cousine_cell = fu_to_world(1229, 2320);
    assert!(
        (live_cell - cousine_cell).abs() > 1e-4,
        "live_cell={live_cell} unexpectedly equals Cousine={cousine_cell}"
    );

    let text = b"ab\tc\n\xE4\xB8\x96\xF0\x9F\x9A\x80x\n"; // "ab\tc\n世🚀x\n"
    let params = ItemParams {
        line_height: 1.25,
        wrap_width: 16,
        tab_width: crate::fold::TabWidth::new(4).expect("tab 4"),
        ..ItemParams::default()
    };
    let items = [LayoutItem {
        bytes: text,
        params,
        group_id: 0,
        paint: Paint::Flat(DEFAULT_COLOR_PACKED),
    }];

    let mut host_arena = GlyphArena::new();
    let (placements, stats) = layout_hyper_with_font(
        &items,
        &mut host_arena,
        &mut atlas,
        &mut snapshot,
        None,
        GlyphFieldMode::Derived,
    )
    .expect("monaspace-neon layout");
    assert_eq!(stats.scalar_misses, 2, "世 and 🚀");
    assert_eq!(stats.chunks_rerun, 1);

    // Verify 'a', 'b', 'c' sit at exact multiples of live_cell (0, 1, 4 after 4-col tab!).
    let instances = host_arena.instances();
    assert_eq!(instances[0].pos[0].to_bits(), 0.0f32.to_bits());
    assert_eq!(instances[1].pos[0].to_bits(), live_cell.to_bits());
    let expected_c_x = (4.0 * live_cell as f64) as f32;
    assert_eq!(
        instances[2].pos[0].to_bits(),
        expected_c_x.to_bits(),
        "'c' after 4-col tab must use live monaspace-neon cell width"
    );

    // Verify '世' (2-col, uncovered without OS CJK fallback -> non-survivor advancing 2 cells)
    // followed by '🚀' (2-col emoji survivor) + 'x' sit at wide_adv and 2*wide_adv.
    let wide_adv = fu_to_world(snapshot.bitmap_advance_fu, snapshot.metrics.em_height_fu);
    assert_eq!(
        snapshot.lookup('世' as u32).advance_fu,
        snapshot.bitmap_advance_fu
    );
    assert_eq!(
        instances.len(),
        5,
        "a, b, c, 🚀, x (世 is BLANK_SLOT without OS fallback)"
    );
    assert_eq!(instances[3].pos[0].to_bits(), wide_adv.to_bits());
    assert_eq!(
        instances[4].pos[0].to_bits(),
        (wide_adv + wide_adv).to_bits()
    );

    // Verify Derived emission and rederive_cached agree bit-for-bit on live metrics.
    let mut derived_arena = GlyphArena::new();
    let mut derived_engine =
        HyperLayout::for_field(crate::budget::SlotHome::host(), GlyphFieldMode::Derived);
    let (derived_placements, _) = derived_engine
        .run_with_atlas(&items, &mut derived_arena, &mut atlas, &mut snapshot)
        .expect("monaspace-neon derived");
    assert!(derived_placements[0].bit_eq(&placements[0]));

    let recs = crate::repo::rederive_cached(text, &params, &snapshot).expect("rederive");
    let want = crate::hyper_oracle::reference_item(text, &params, &snapshot);
    assert_eq!(recs.len(), want.records.len());
    for (i, (g, w)) in recs.iter().zip(&want.records).enumerate() {
        assert_eq!(g.glyph_id(), w.glyph_id(), "rec {i} glyph_id");
        assert_eq!(g.x().to_bits(), w.x().to_bits(), "rec {i} x");
        assert_eq!(g.y().to_bits(), w.y().to_bits(), "rec {i} y");
    }

    // Verify tile_views_with_metrics uses live monaspace-neon metrics instead of Cousine 1229.
    let make_view = |name: &str, id: u32| crate::repo::FileView {
        rel_path: name.into(),
        dir: String::new(),
        buffer: id,
        group_id: id,
        byte_len: text.len(),
        slot_base: placements[0].slot_base as usize,
        slot_count: placements[0].slot_count as usize,
        record_count: placements[0].record_count as usize,
        ink: placements[0].ink,
        width: placements[0].ink.max[0] - placements[0].ink.min[0],
        height: placements[0].ink.max[1] - placements[0].ink.min[1],
        z_min: placements[0].ink.min[2],
        z_max: placements[0].ink.max[2],
        offset: [0.0; 3],
        item: params,
    };
    let pages = [placements[0].page, placements[0].page];
    let ends = [true, true];
    let mut views_live = vec![make_view("a.rs", 0), make_view("b.rs", 1)];
    let mut views_cousine = vec![make_view("a.rs", 0), make_view("b.rs", 1)];
    let _ = crate::repo::tile_views_with_metrics(
        &mut views_live,
        &pages,
        &ends,
        params.line_height as f32,
        snapshot.metrics,
    );
    let _ = crate::repo::tile_views(&mut views_cousine, &pages, &ends, params.line_height as f32);
    assert_ne!(
        views_live[1].offset[0].to_bits(),
        views_cousine[1].offset[0].to_bits(),
        "tile_views_with_metrics must reflect live font cell width"
    );
}

#[test]
fn warm_trie_snapshot_incurs_zero_pass1_misses_and_reruns() {
    let emoji =
        Arc::new(glyph_text::SparseEmojiSource::open_default().expect("open emoji-sheet.bin"));
    let fonts_dir = glyph_text::repo_assets_dir().join("fonts");
    let (mut atlas, family) = glyph_font::FontChainBuilder::new()
        .fonts_dir(&fonts_dir)
        .emoji_source(Arc::clone(&emoji) as Arc<dyn glyph_font::EmojiSource>)
        .build()
        .expect("build FontAtlas");

    let text = "fn demo() { let λ = '╭'; /* 😀 🚀 👨‍👩‍👧 🇺🇸 1️⃣ */ }\n".as_bytes();
    let items = [LayoutItem {
        bytes: text,
        params: ItemParams {
            line_height: 1.25,
            wrap_width: 80,
            cluster_mode: crate::fold::ClusterMode::Cluster,
            ..Default::default()
        },
        group_id: 0,
        paint: Paint::Flat(0xFFFF_FFFF),
    }];

    // Cold snapshot incurs scalar + sequence misses and chunk reruns.
    let mut cold_snap = TrieSnapshot::new(
        &mut atlas,
        family,
        glyph_font::Face::Regular,
        Some(emoji.index()),
    );
    let mut cold_arena = GlyphArena::new();
    let mut engine =
        HyperLayout::for_field(crate::budget::SlotHome::host(), GlyphFieldMode::Derived);
    let (cold_pl, cold_stats) = engine
        .run_with_atlas(&items, &mut cold_arena, &mut atlas, &mut cold_snap)
        .expect("cold run");
    assert!(cold_stats.scalar_misses > 0);
    assert!(cold_stats.sequence_misses > 0);

    // Warm snapshot built from the same FontAtlas must resolve every glyph up front:
    // 0 misses, 0 chunk reruns, and bit-exact placements + DerivedSlots.
    let mut warm_snap = TrieSnapshot::new(
        &mut atlas,
        family,
        glyph_font::Face::Regular,
        Some(emoji.index()),
    );
    let mut warm_arena = GlyphArena::new();
    let (warm_pl, warm_stats) = engine
        .run_with_atlas(&items, &mut warm_arena, &mut atlas, &mut warm_snap)
        .expect("warm run");
    assert_eq!(warm_stats, Pass1MissStats::default());
    assert_eq!(warm_pl, cold_pl);
    let cold_words: Vec<u32> = cold_arena
        .take_emitted()
        .unwrap()
        .slots
        .blocks()
        .iter()
        .flat_map(|b| b.iter().copied())
        .collect();
    let warm_words: Vec<u32> = warm_arena
        .take_emitted()
        .unwrap()
        .slots
        .blocks()
        .iter()
        .flat_map(|b| b.iter().copied())
        .collect();
    assert_eq!(warm_words, cold_words);
}
