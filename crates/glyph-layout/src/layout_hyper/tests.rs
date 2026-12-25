//! Shared test fixtures and windowed/host-block/painting unit tests for `layout_hyper`.

mod atlas;
mod derived;

use super::emit::{self, EmitInputs};
use super::pass1::pass1_prepass_chunks;
use super::{chunk, pass2_device, resolve_spans_to_slot_colors, HyperLayout};
use crate::text::fu_to_world;
use glyph_field::GlyphFieldMode;
use glyph_field_derived::DerivedSlot;
use glyph_scene_data::layout_types::{GlyphArena, ItemParams, LayoutGlyphs, LayoutItem, Paint};

/// A host `WindowSink`: two window buffers used alternately (as the GPU
/// sink uses two staging buffers), each flushed into one stream buffer at
/// its window's offset — what the GPU copy does.
struct HostWindowSink {
    bufs: [Vec<u8>; 2],
    stream: Vec<u8>,
    slot_bytes: usize,
    windows_seen: usize,
}

impl pass2_device::WindowSink for HostWindowSink {
    fn begin(&mut self, k: usize, w: &pass2_device::SlotWindow) -> usize {
        let buf = &mut self.bufs[k % 2];
        buf.clear();
        buf.resize((w.slots.len() * self.slot_bytes).max(1), 0xA5);
        buf.as_mut_ptr() as usize
    }
    fn end(&mut self, k: usize, w: &pass2_device::SlotWindow) {
        let n = w.slots.len() * self.slot_bytes;
        let at = w.slots.start * self.slot_bytes;
        self.stream[at..at + n].copy_from_slice(&self.bufs[k % 2][..n]);
        self.windows_seen += 1;
    }
}

fn windowed_matches_unwindowed<E: pass2_device::SlotEmit>(
    items: &[LayoutItem<'_>],
    window_slots: &[usize],
) where
    E::Slot: bytemuck::Pod,
{
    let trie = crate::default_trie();
    let em_height_fu = trie.metrics.em_height_fu;
    let bitmap_adv = fu_to_world(trie.bitmap_advance_fu, em_height_fu);
    let (chunks, item_chunk_ranges) = chunk::slice_items_into_chunks(items);
    let agg = pass1_prepass_chunks(
        &chunks,
        &item_chunk_ranges,
        items,
        &trie,
        bitmap_adv,
        em_height_fu,
    );
    let slot_bases: Vec<u32> = item_chunk_ranges
        .iter()
        .map(|r| agg.chunk_slot_bases[r.start])
        .collect();
    let inputs = EmitInputs {
        items,
        chunks: &chunks,
        item_chunk_ranges: &item_chunk_ranges,
        prepasses: &agg.prepasses,
        slot_bases: &slot_bases,
        chunk_slot_bases: &agg.chunk_slot_bases,
        chunk_base_rows: &agg.chunk_base_rows,
        chunk_record_bases: &agg.chunk_record_bases,
        chunk_initial_cols: &agg.chunk_initial_cols,
        chunk_initial_seg_advs: &agg.chunk_initial_seg_advs,
        chunk_initial_line_advs: &agg.chunk_initial_line_advs,
        trie: &trie,
        bitmap_adv,
        em_height_fu,
    };
    let total = agg.total_survivors;
    let size = std::mem::size_of::<E::Slot>();
    let mut reference = vec![<E::Slot as bytemuck::Zeroable>::zeroed(); total.max(1)];
    let (ref_out, ref_pairs) = inputs.run::<E>(reference.as_mut_ptr() as usize);
    let ref_bytes: &[u8] = bytemuck::cast_slice(&reference[..total]);
    assert!(
        ref_pairs.iter().any(|p| !p.is_empty()),
        "the corpus must exercise the emoji scratch path"
    );
    assert!(
        chunks.len() > items.len(),
        "the corpus must cut some item into several chunks"
    );

    for &ws in window_slots {
        let windows = pass2_device::plan_windows(&agg.chunk_slot_bases, total, ws);
        let mut sink = HostWindowSink {
            bufs: [Vec::new(), Vec::new()],
            stream: vec![0x5A; total * size],
            slot_bytes: size,
            windows_seen: 0,
        };
        let (out, pairs) = pass2_device::emit_windows::<E, _>(&inputs, &windows, total, &mut sink);
        assert_eq!(sink.windows_seen, windows.len());
        assert!(
            sink.stream == ref_bytes,
            "window_slots {ws}: windowed slot bytes differ from the unwindowed emission"
        );
        assert_eq!(
            out.placements, ref_out.placements,
            "window_slots {ws}: placements"
        );
        assert_eq!(
            out.file_tints, ref_out.file_tints,
            "window_slots {ws}: tints"
        );
        assert_eq!(pairs, ref_pairs, "window_slots {ws}: emoji tint pairs");
    }
}

/// The windowed emission's corpus: an emoji item (its chunks detour
/// through scratch), items cut into several layout chunks, an empty
/// item, per-glyph colour.
fn with_window_corpus(f: impl FnOnce(&[LayoutItem<'_>])) {
    use crate::fold::WrapMode;
    let read = |p: &str| {
        std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../native")
                .join(p),
        )
        .expect(p)
    };
    let emoji = read("fixtures/emoji-view.txt");
    let cluster = read("fixtures/g-cluster-repo/main.rs");
    let cut = read("fixtures/chunk-cut-paint.txt");
    let plain = b"fn main() {\n    let x = 1;\n}\n".to_vec();
    let params = ItemParams {
        line_height: 1.25,
        wrap_width: 80,
        wrap_mode: WrapMode::Back,
        z_step: 0.15,
        ..Default::default()
    };
    // Per-glyph colour through the windows (the syntax paint these two
    // items carried until 2026-10-11 did the same job).
    let (cut_colors, cluster_colors) = (per_leader_colors(&cut), per_leader_colors(&cluster));
    let bodies: Vec<(&[u8], Paint)> = vec![
        (&plain, Paint::Flat(0x1234_5678)),
        (&emoji, Paint::Flat(0x2233_4455)),
        (&cut, Paint::PerRecord(&cut_colors)),
        (b"", Paint::Flat(0x0102_0304)),
        (&cluster, Paint::PerRecord(&cluster_colors)),
    ];
    let items: Vec<LayoutItem<'_>> = bodies
        .iter()
        .enumerate()
        .map(|(i, (bytes, paint))| LayoutItem {
            bytes,
            params,
            group_id: i as u32,
            paint: *paint,
        })
        .collect();
    f(&items);
}

/// One distinct opaque colour per record (a record per UTF-8 leader), so
/// `Paint::PerRecord` paints every glyph differently.
fn per_leader_colors(bytes: &[u8]) -> Vec<u32> {
    let leaders = bytes.iter().filter(|&&b| b & 0xC0 != 0x80).count() as u32;
    (0..leaders)
        .map(|i| 0xFF00_0000 | i.wrapping_mul(0x9E37_79B9) >> 8)
        .collect()
}

/// C22: emitting the slot stream window by window into staging memory —
/// with the emoji items' chunks detoured through host scratch for their
/// tint pairs — lands exactly the bytes, placements, tints and pairs of
/// the one-buffer emission, for one chunk per window, a few hundred
/// slots per window, and one window. Host memory only, so it holds on
/// every machine, unlike pixel-ab (which sees staging only on a discrete
/// GPU).
#[test]
fn windowed_emission_matches_unwindowed() {
    with_window_corpus(|items| {
        let sizes = [1, 700, usize::MAX];
        windowed_matches_unwindowed::<pass2_device::DerivedEmit>(items, &sizes);
    });
}

/// The Derived field's slots land in host blocks (2026-10-26): every
/// block size, from one slot to more than the stream, holds exactly the
/// words, placements, tints and pairs of the one-buffer emission, the
/// blocks covering the stream in order with only the last short. Block
/// edges fall inside windows, inside layout chunks and inside emoji
/// items (whose chunks detour through scratch), so the scatter is held
/// at every kind of seam.
#[test]
fn host_blocks_match_the_contiguous_emission() {
    with_window_corpus(|items| {
        let trie = crate::default_trie();
        let em_height_fu = trie.metrics.em_height_fu;
        let bitmap_adv = fu_to_world(trie.bitmap_advance_fu, em_height_fu);
        let (chunks, item_chunk_ranges) = chunk::slice_items_into_chunks(items);
        let agg = pass1_prepass_chunks(
            &chunks,
            &item_chunk_ranges,
            items,
            &trie,
            bitmap_adv,
            em_height_fu,
        );
        let slot_bases: Vec<u32> = item_chunk_ranges
            .iter()
            .map(|r| agg.chunk_slot_bases[r.start])
            .collect();
        let inputs = EmitInputs {
            items,
            chunks: &chunks,
            item_chunk_ranges: &item_chunk_ranges,
            prepasses: &agg.prepasses,
            slot_bases: &slot_bases,
            chunk_slot_bases: &agg.chunk_slot_bases,
            chunk_base_rows: &agg.chunk_base_rows,
            chunk_record_bases: &agg.chunk_record_bases,
            chunk_initial_cols: &agg.chunk_initial_cols,
            chunk_initial_seg_advs: &agg.chunk_initial_seg_advs,
            chunk_initial_line_advs: &agg.chunk_initial_line_advs,
            trie: &trie,
            bitmap_adv,
            em_height_fu,
        };
        let total = agg.total_survivors;
        let mut reference = vec![<DerivedSlot as bytemuck::Zeroable>::zeroed(); total.max(1)];
        let (ref_out, ref_pairs) =
            inputs.run::<pass2_device::DerivedEmit>(reference.as_mut_ptr() as usize);
        let ref_words: &[u32] = bytemuck::cast_slice(&reference[..total]);
        assert!(total > 1400, "the corpus must span many blocks of 700");
        for block_slots in [1, 7, 700, total + 3] {
            let (slots, out, pairs) =
                emit::emit_host_blocks::<pass2_device::DerivedEmit, _>(&inputs, total, block_slots);
            assert_eq!(
                (slots.len(), slots.block_slots(), slots.slot_words()),
                (total, block_slots, 5)
            );
            assert_eq!(
                slots.blocks().len(),
                total.div_ceil(block_slots),
                "block_slots {block_slots}: block count"
            );
            let lens: Vec<usize> = (0..slots.blocks().len())
                .map(|k| slots.block_len(k))
                .collect();
            assert!(
                lens[..lens.len() - 1].iter().all(|&n| n == block_slots),
                "block_slots {block_slots}: only the last block is short"
            );
            let words: Vec<u32> = slots
                .blocks()
                .iter()
                .flat_map(|b| b.iter().copied())
                .collect();
            assert!(
                words == ref_words,
                "block_slots {block_slots}: the blocks' words differ from the contiguous emission"
            );
            assert_eq!(
                out.placements, ref_out.placements,
                "block_slots {block_slots}: placements"
            );
            assert_eq!(
                out.file_tints, ref_out.file_tints,
                "block_slots {block_slots}: tints"
            );
            assert_eq!(
                pairs, ref_pairs,
                "block_slots {block_slots}: emoji tint pairs"
            );
        }
    });
}

#[test]
fn host_blocks_opt_out_of_emoji_tints_preserves_slots_and_skips_pairs() {
    with_window_corpus(|items| {
        let trie = crate::default_trie();
        let em_height_fu = trie.metrics.em_height_fu;
        let bitmap_adv = fu_to_world(trie.bitmap_advance_fu, em_height_fu);
        let (chunks, item_chunk_ranges) = chunk::slice_items_into_chunks(items);
        let agg = pass1_prepass_chunks(
            &chunks,
            &item_chunk_ranges,
            items,
            &trie,
            bitmap_adv,
            em_height_fu,
        );
        let slot_bases: Vec<u32> = item_chunk_ranges
            .iter()
            .map(|r| agg.chunk_slot_bases[r.start])
            .collect();
        let inputs = EmitInputs {
            items,
            chunks: &chunks,
            item_chunk_ranges: &item_chunk_ranges,
            prepasses: &agg.prepasses,
            slot_bases: &slot_bases,
            chunk_slot_bases: &agg.chunk_slot_bases,
            chunk_base_rows: &agg.chunk_base_rows,
            chunk_record_bases: &agg.chunk_record_bases,
            chunk_initial_cols: &agg.chunk_initial_cols,
            chunk_initial_seg_advs: &agg.chunk_initial_seg_advs,
            chunk_initial_line_advs: &agg.chunk_initial_line_advs,
            trie: &trie,
            bitmap_adv,
            em_height_fu,
        };
        let total = agg.total_survivors;
        let (ref_slots, ref_out, ref_pairs) = emit::emit_host_blocks_with_opts::<
            pass2_device::DerivedEmit,
            _,
        >(&inputs, total, 700, true);
        assert!(
            ref_pairs.iter().any(|p| !p.is_empty()),
            "corpus must contain at least one emoji item with tint pairs"
        );

        let (opt_slots, opt_out, opt_pairs) = emit::emit_host_blocks_with_opts::<
            pass2_device::DerivedEmit,
            _,
        >(&inputs, total, 700, false);
        let ref_words: Vec<u32> = ref_slots
            .blocks()
            .iter()
            .flat_map(|b| b.iter().copied())
            .collect();
        let opt_words: Vec<u32> = opt_slots
            .blocks()
            .iter()
            .flat_map(|b| b.iter().copied())
            .collect();
        assert_eq!(opt_words, ref_words);
        assert_eq!(opt_out.placements, ref_out.placements);
        assert_eq!(opt_out.file_tints, ref_out.file_tints);
        assert_eq!(opt_pairs.len(), items.len());
        assert!(opt_pairs.iter().all(Vec::is_empty));

        // Public HyperLayout::with_emoji_tints(false) routes through emit_host_blocks_with_opts.
        let mut arena = GlyphArena::new();
        let mut engine =
            HyperLayout::for_field(crate::budget::SlotHome::host(), GlyphFieldMode::Derived)
                .with_emoji_tints(false);
        assert!(!engine.collects_emoji_tints());
        let placements = engine
            .layout_with_trie(items, &mut arena, &trie)
            .expect("opt-out layout succeeds");
        assert_eq!(placements, ref_out.placements);
        let emitted = arena.take_emitted().expect("emitted slots");
        assert!(emitted.emoji_tint_pairs.iter().all(Vec::is_empty));
    });
}

#[test]
fn hyper_and_batched_agree_on_samples() {
    const SAMPLES: [&[u8]; 3] = [
        b"fn main() {\n    let x = 1;\n}\n",
        b"no trailing newline",
        b"   \t   \n\n   \n",
    ];
    let colors: Vec<Vec<u32>> = SAMPLES.iter().map(|b| per_leader_colors(b)).collect();
    let items: Vec<LayoutItem<'_>> = SAMPLES
        .iter()
        .enumerate()
        .map(|(i, bytes)| LayoutItem {
            bytes,
            params: ItemParams {
                line_height: 1.25,
                ..Default::default()
            },
            group_id: i as u32,
            paint: Paint::PerRecord(&colors[i]),
        })
        .collect();

    let mut hyper = HyperLayout::new();
    let mut hyper_arena = GlyphArena::new();
    let hyper_places = hyper
        .layout_items(&items, &mut hyper_arena)
        .expect("hyper layout");

    assert_eq!(hyper_places.len(), 3);
    assert_eq!(hyper_places[0].record_count, 29);
    assert_eq!(hyper_places[0].slot_count, 26);
    assert_eq!(hyper_places[0].slot_base, 0);

    assert_eq!(hyper_places[1].record_count, 19);
    assert_eq!(hyper_places[1].slot_count, 19);
    assert_eq!(hyper_places[1].slot_base, 26);

    assert_eq!(hyper_places[2].record_count, 13);
    assert_eq!(hyper_places[2].slot_count, 9);
    assert_eq!(hyper_places[2].slot_base, 45);
}

#[test]
fn hyper_byte_spans_painting() {
    use glyph_scene_data::layout_types::ByteSpan;
    let text = b"fn main() {\n    let x = 42;\n}\n";
    let spans = [
        ByteSpan {
            start: 0,
            end: 2,
            color: 0x1111_1111,
        }, // "fn"
        ByteSpan {
            start: 16,
            end: 19,
            color: 0x2222_2222,
        }, // "let"
        ByteSpan {
            start: 24,
            end: 26,
            color: 0x3333_3333,
        }, // "42"
    ];
    let item = LayoutItem {
        bytes: text,
        params: ItemParams {
            line_height: 1.25,
            ..Default::default()
        },
        group_id: 0,
        paint: Paint::ByteSpans(&spans),
    };
    let mut hyper = HyperLayout::new();
    let mut arena = GlyphArena::new();
    let places = hyper
        .layout_items(&[item], &mut arena)
        .expect("hyper layout");
    assert_eq!(places.len(), 1);
    let instances = arena.instances();
    // Instance 0 is 'f', 1 is 'n': color should be 0x1111_1111
    assert_eq!(instances[0].color, 0x1111_1111);
    assert_eq!(instances[1].color, 0x1111_1111);
    // ' ' is dropped/blank, 'm' is default color
    assert_eq!(
        instances[2].color,
        glyph_scene_data::layout_types::DEFAULT_COLOR_PACKED
    );
}

#[test]
fn resolve_spans_and_inplace_update_slot_colors() {
    use glyph_scene_data::layout_types::ByteSpan;
    let text = b"fn main() {\n    let x = 42;\n}\n";
    let spans = [
        ByteSpan {
            start: 0,
            end: 2,
            color: 0x1111_1111,
        }, // "fn"
        ByteSpan {
            start: 16,
            end: 19,
            color: 0x2222_2222,
        }, // "let"
        ByteSpan {
            start: 24,
            end: 26,
            color: 0x3333_3333,
        }, // "42"
    ];
    let mut hyper = HyperLayout::new();
    let trie = crate::default_trie();

    // 1. Layout directly with Paint::ByteSpans
    let item_spanned = LayoutItem {
        bytes: text,
        params: ItemParams {
            line_height: 1.25,
            ..Default::default()
        },
        group_id: 0,
        paint: Paint::ByteSpans(&spans),
    };
    let mut arena_spanned = GlyphArena::new();
    let places_spanned = hyper
        .layout_items(&[item_spanned], &mut arena_spanned)
        .expect("layout spanned");

    // 2. Layout with Paint::Flat
    let item_flat = LayoutItem {
        bytes: text,
        params: ItemParams {
            line_height: 1.25,
            ..Default::default()
        },
        group_id: 0,
        paint: Paint::Flat(glyph_scene_data::layout_types::DEFAULT_COLOR_PACKED),
    };
    let mut arena_flat = GlyphArena::new();
    let places_flat = hyper
        .layout_items(&[item_flat], &mut arena_flat)
        .expect("layout flat");

    assert_eq!(places_flat[0].slot_count, places_spanned[0].slot_count);

    // 3. Resolve spans to slot colors
    let resolved =
        resolve_spans_to_slot_colors(text, &spans, &trie, crate::fold::ClusterMode::default());
    assert_eq!(resolved.len(), places_flat[0].slot_count as usize);

    // Verify resolved colors exactly match the layout-time Paint::ByteSpans colors
    let spanned_colors: Vec<u32> = arena_spanned.instances().iter().map(|s| s.color).collect();
    assert_eq!(resolved, spanned_colors);

    // 4. Update flat arena in-place
    let updated = arena_flat.update_slot_colors(places_flat[0].slot_base as usize, &resolved);
    assert_eq!(updated, resolved.len());

    // Verify arena_flat now has identical colors to arena_spanned
    let flat_updated_colors: Vec<u32> = arena_flat.instances().iter().map(|s| s.color).collect();
    assert_eq!(flat_updated_colors, spanned_colors);
}
