//! Derived direct emission, block cull bounds, lane-overflow, max_line_cols,
//! and staging budget unit tests for `layout_hyper`.

use super::super::emit::EmitInputs;
use super::super::pass1::pass1_prepass_chunks;
use super::super::pass2_device::DerivedEmit;
use super::super::{chunk, derived_lane_overflow, HyperLayout, ItemPrepass};
use crate::text::fu_to_world;
use glyph_field::GlyphFieldMode;
use glyph_field_derived::DerivedSlot;
use glyph_scene_data::layout_types::{GlyphArena, ItemParams, LayoutGlyphs, LayoutItem, Paint};

/// The direct Derived emission (Pass 2 writing 20 B `DerivedSlot`s with
/// final `line_idx` from Pass 1's row counts) must agree slot for slot
/// with the host path it replaced: 48 B records transcoded afterwards.
/// Covers unfolded, WrapBack and WrapDown folds, a wrap-heavy line, an
/// empty item, and an emoji (non-ASCII) item.
#[test]
fn derived_direct_emission_matches_host_transcode() {
    use crate::fold::WrapMode;
    use bytemuck::Zeroable;
    let long_line: Vec<u8> = b"0123456789abcdefghij".repeat(40);
    let mut wrapped = b"short\n".to_vec();
    wrapped.extend_from_slice(&long_line);
    wrapped.extend_from_slice(b"\n\n  tail line\nno newline at end");
    let emoji = "smile \u{1F600} ok\nflag \u{1F1FA}\u{1F1F8} x\n"
        .as_bytes()
        .to_vec();
    let plain = b"fn main() {\n    let x = 1;\n}\n".to_vec();
    let bodies: Vec<(&[u8], ItemParams)> = vec![
        (
            &plain,
            ItemParams {
                line_height: 1.25,
                ..Default::default()
            },
        ),
        (
            &wrapped,
            ItemParams {
                line_height: 1.25,
                wrap_width: 37,
                wrap_mode: WrapMode::Back,
                z_step: 0.15,
                origin_z: 2.0,
                ..Default::default()
            },
        ),
        (
            &wrapped,
            ItemParams {
                line_height: 1.25,
                wrap_width: 23,
                wrap_mode: WrapMode::Down,
                z_step: 0.15,
                ..Default::default()
            },
        ),
        (
            b"",
            ItemParams {
                line_height: 1.25,
                ..Default::default()
            },
        ),
        (
            &emoji,
            ItemParams {
                line_height: 1.25,
                wrap_width: 8,
                z_step: 0.1,
                ..Default::default()
            },
        ),
    ];
    let items: Vec<LayoutItem<'_>> = bodies
        .iter()
        .enumerate()
        .map(|(i, (bytes, params))| LayoutItem {
            bytes,
            params: *params,
            group_id: i as u32,
            paint: Paint::Flat(0x1234_5678 + i as u32),
        })
        .collect();

    // Host path: neutral 48 B records.
    let mut hyper = HyperLayout::new();
    let mut arena = GlyphArena::new();
    let host_places = hyper.layout_items(&items, &mut arena).expect("host layout");
    let host = arena.instances();

    // Direct path: Pass 1 + DerivedEmit into a host Vec.
    let trie = crate::default_trie();
    let em_height_fu = trie.metrics.em_height_fu;
    let bitmap_adv = fu_to_world(trie.bitmap_advance_fu, em_height_fu);
    let (chunks, item_chunk_ranges) = chunk::slice_items_into_chunks(&items);
    let agg = pass1_prepass_chunks(
        &chunks,
        &item_chunk_ranges,
        &items,
        &trie,
        bitmap_adv,
        em_height_fu,
    );
    let prepasses = agg.prepasses;
    let mut slot_bases = Vec::new();
    let mut slots_acc = 0u32;
    for p in &prepasses {
        slot_bases.push(slots_acc);
        slots_acc += p.survivor_count;
    }
    assert_eq!(slots_acc as usize, host.len());
    let mut direct = vec![DerivedSlot::zeroed(); host.len()];
    let inputs = EmitInputs {
        items: &items,
        chunks: &chunks,
        item_chunk_ranges: &item_chunk_ranges,
        prepasses: &prepasses,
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
    let (out, _pairs) = inputs.run::<DerivedEmit>(direct.as_mut_ptr() as usize);

    assert_eq!(out.placements.len(), host_places.len());
    for (a, b) in out.placements.iter().zip(&host_places) {
        assert_eq!((a.slot_base, a.slot_count), (b.slot_base, b.slot_count));
    }
    for (k, (d, h)) in direct.iter().zip(host).enumerate() {
        let p = &items[h.group_id as usize].params;
        let want_wrap = if p.z_step.abs() > 1e-6 {
            ((p.origin_z as f32 - h.pos[2]) / p.z_step as f32)
                .round()
                .max(0.0) as u32
        } else {
            0
        };
        assert_eq!(d.x.to_bits(), h.pos[0].to_bits(), "slot {k}: x");
        assert_eq!(
            d.glyph_id(),
            h.glyph_id & glyph_field_derived::GLYPH_ID_MAX,
            "slot {k}: glyph"
        );
        assert_eq!(d.wrap_segment(), want_wrap, "slot {k}: wrap segment");
        assert_eq!(d.span_cols(), 1, "slot {k}: span_cols");
        assert_eq!(d.color, h.color, "slot {k}: color");
        assert_eq!(d.group_id(), h.group_id, "slot {k}: group");
        assert_eq!(d.row, h.row, "slot {k}: row");
    }
}

#[test]
fn block_cull_bounds_enclose_all_slots() {
    let mut sample = String::new();
    for line_index in 0..40 {
        let indent = if line_index % 3 == 0 {
            "                    "
        } else {
            "    "
        };
        let content = format!(
            "let variable_{line_index} = compute_value_{line_index}(foo, bar, baz); // comment\n"
        );
        sample.push_str(indent);
        sample.push_str(&content);
    }
    let bytes = sample.as_bytes();
    let items = [LayoutItem {
        bytes,
        params: ItemParams {
            line_height: 1.25,
            ..Default::default()
        },
        group_id: 0,
        paint: Paint::Flat(glyph_scene_data::layout_types::DEFAULT_COLOR_PACKED),
    }];

    let trie = crate::default_trie();
    let em_height_fu = trie.metrics.em_height_fu;
    let bitmap_adv = fu_to_world(trie.bitmap_advance_fu, em_height_fu);
    let (chunks, item_chunk_ranges) = chunk::slice_items_into_chunks(&items);
    let agg = pass1_prepass_chunks(
        &chunks,
        &item_chunk_ranges,
        &items,
        &trie,
        bitmap_adv,
        em_height_fu,
    );
    let prepasses = agg.prepasses;
    assert!(prepasses[0].survivor_count > crate::scene_data::SUBSEG_BLOCK_SIZE as u32);

    let mut slot_bases = Vec::new();
    let mut slots_acc = 0u32;
    for p in &prepasses {
        slot_bases.push(slots_acc);
        slots_acc += p.survivor_count;
    }
    // The blocks come from the production emitter; the positions they
    // must enclose from the oracle-backed reference, which every slot
    // the emitter writes is held to (hyper-oracle). Until 2026-10-31
    // the positions were the Instanced emitter's own RenderSlots.
    let mut direct: Vec<DerivedSlot> = vec![bytemuck::Zeroable::zeroed(); slots_acc as usize];
    let reference = {
        let r = crate::hyper_oracle::reference_item(bytes, &items[0].params, &trie);
        let mut arena = GlyphArena::new();
        glyph_scene_data::layout_types::compact_records_into(
            &r.records,
            Paint::Flat(glyph_scene_data::layout_types::DEFAULT_COLOR_PACKED),
            0,
            &mut arena,
        );
        arena.instances().to_vec()
    };
    assert_eq!(
        reference.len(),
        slots_acc as usize,
        "the reference places every survivor"
    );
    let inputs = EmitInputs {
        items: &items,
        chunks: &chunks,
        item_chunk_ranges: &item_chunk_ranges,
        prepasses: &prepasses,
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
    let (out, _pairs) = inputs.run::<DerivedEmit>(direct.as_mut_ptr() as usize);
    assert!(!out.file_blocks.is_empty());
    let blocks = &out.file_blocks[0];
    assert!(
        blocks.len() >= 2,
        "must have multiple blocks for > 512 survivors, got {}",
        blocks.len()
    );

    for (block_index, block) in blocks.iter().enumerate() {
        assert!(
            block.min[0] <= block.max[0],
            "block {block_index} has inverted X: min {} > max {}",
            block.min[0],
            block.max[0]
        );
        assert!(
            block.min[1] <= block.max[1],
            "block {block_index} has inverted Y: min {} > max {}",
            block.min[1],
            block.max[1]
        );
        assert!(
            block.min[2] <= block.max[2],
            "block {block_index} has inverted Z: min {} > max {}",
            block.min[2],
            block.max[2]
        );

        let start = block.slot_base as usize;
        let end = (block.slot_base + block.slot_count) as usize;
        for (slot_idx, slot) in reference[start..end].iter().enumerate() {
            assert!(
                slot.pos[0] >= block.min[0] - 1e-4,
                "block {block_index}, slot {slot_idx}: x {} < min_x {}",
                slot.pos[0],
                block.min[0]
            );
            assert!(
                slot.pos[0] <= block.max[0] + 1e-4,
                "block {block_index}, slot {slot_idx}: x {} > max_x {}",
                slot.pos[0],
                block.max[0]
            );
            let half_h = 0.5 * slot.height;
            assert!(
                slot.pos[1] - half_h >= block.min[1] - 1e-4,
                "block {block_index}, slot {slot_idx}: y_lo {} < min_y {}",
                slot.pos[1] - half_h,
                block.min[1]
            );
            assert!(
                slot.pos[1] + half_h <= block.max[1] + 1e-4,
                "block {block_index}, slot {slot_idx}: y_hi {} > max_y {}",
                slot.pos[1] + half_h,
                block.max[1]
            );
        }
    }
}

fn prepass_with(row_count: u32, max_line_cols: u32) -> ItemPrepass {
    ItemPrepass {
        survivor_count: 1,
        leader_count: 1,
        max_row_extent: 0.0,
        row_count,
        has_cluster: false,
        has_emoji: false,
        max_line_cols,
    }
}

/// THE LANE LIMITS ARE A LOAD-TIME DECISION, PER ITEM. Every item past a
/// Derived lane is named with its limit; one within every lane passes,
/// including the exact boundaries, and an item past the item lane with
/// nothing to place packs no lane and is not named.
#[test]
fn derived_lane_overflow_names_every_item_past_a_lane() {
    use glyph_field_derived::{ITEM_MAX, ROW_MAX, WRAP_MAX, X_PAGE_MAX};
    let plain = ItemParams::default();
    let paged = ItemParams {
        has_page: true,
        page_cols: 10,
        ..ItemParams::default()
    };
    let wrapped = ItemParams {
        wrap_width: 10,
        ..ItemParams::default()
    };

    // Within: the boundary rows, boundary column page, and boundary wrap segment pass.
    let ok = [
        prepass_with(ROW_MAX + 1, 5),
        prepass_with(1, (X_PAGE_MAX + 1) * 10 - 1),
        prepass_with(1, (WRAP_MAX + 1) * 10),
        prepass_with(0, 0),
    ];
    assert!(derived_lane_overflow(&ok, &[plain, paged, wrapped, paged]).is_empty());

    // Rows, column pages, and wrap segments each named; a plain item has no column page or
    // wrap lane to exceed, whatever its widest line.
    let mixed = [
        prepass_with(3, 1),
        prepass_with(ROW_MAX + 2, 1),
        prepass_with(1, (X_PAGE_MAX + 1) * 10),
        prepass_with(1, (WRAP_MAX + 1) * 10 + 1),
        prepass_with(1, (X_PAGE_MAX + 1) * 10),
    ];
    let over = derived_lane_overflow(&mixed, &[plain, plain, paged, wrapped, plain]);
    assert_eq!(
        over.iter().map(|o| o.0).collect::<Vec<_>>(),
        [1, 2, 3],
        "{over:?}"
    );
    assert!(
        over[0].1.contains("ROW_MAX")
            && over[1].1.contains("X_PAGE_MAX")
            && over[2].1.contains("WRAP_MAX"),
        "{over:?}"
    );

    // Items: the two past the item lane are named, an empty one is not.
    let mut many = vec![prepass_with(1, 1); ITEM_MAX as usize + 4];
    many[ITEM_MAX as usize + 2].survivor_count = 0;
    let params = vec![plain; many.len()];
    let over = derived_lane_overflow(&many, &params);
    let first_past = ITEM_MAX as usize + 1;
    assert_eq!(
        over.iter().map(|o| o.0).collect::<Vec<_>>(),
        [first_past, first_past + 2],
        "{over:?}"
    );
    assert!(over[0].1.contains("ITEM_MAX"), "{over:?}");
}

/// An item past a lane costs that item alone (2026-10-31: the torvalds/linux
/// rule — a limit drops its component, never the load). Item 1's line
/// reaches a column page past `X_PAGE_MAX`; it is laid out empty, and
/// items 0 and 2 land exactly where a load without it puts them: the
/// same placements, the same Derived slots in the host blocks. No
/// device: a field load emits its host blocks without one (2026-10-31).
#[test]
fn an_item_past_a_lane_is_laid_out_empty_and_the_rest_is_untouched() {
    use glyph_scene_data::layout_types::DEFAULT_COLOR_PACKED;
    let plain = ItemParams {
        line_height: 1.25,
        ..ItemParams::default()
    };
    let paged = ItemParams {
        has_page: true,
        page_cols: 1,
        page_rows: 4,
        ..plain
    };
    let wide = "x".repeat(glyph_field_derived::X_PAGE_MAX as usize + 2);
    let item = |bytes, params, group_id| LayoutItem {
        bytes,
        params,
        group_id,
        paint: Paint::Flat(DEFAULT_COLOR_PACKED),
    };
    let run = |items: &[LayoutItem<'_>]| {
        let mut arena = GlyphArena::new();
        let mut engine =
            HyperLayout::for_field(crate::budget::SlotHome::host(), GlyphFieldMode::Derived);
        let placements = engine.layout_items(items, &mut arena).expect("layout");
        let slots = arena
            .take_emitted()
            .expect("a Derived load with a device emits host blocks")
            .slots;
        let words: Vec<u32> = (0..slots.len() as u32)
            .flat_map(|k| slots.slot(k).to_vec())
            .collect();
        (placements, words)
    };
    let (with, with_words) = run(&[
        item(b"fn a() {}\n", plain, 0),
        item(wide.as_bytes(), paged, 1),
        item(b"let b = 2;\n", plain, 2),
    ]);
    let (without, without_words) = run(&[
        item(b"fn a() {}\n", plain, 0),
        item(b"", paged, 1),
        item(b"let b = 2;\n", plain, 2),
    ]);
    assert_eq!(
        (with[1].slot_count, with[1].record_count),
        (0, 0),
        "the item past the lane is empty"
    );
    assert!(
        with.iter().zip(&without).all(|(a, b)| a.bit_eq(b)),
        "placements differ from a load without the item"
    );
    assert_eq!(with_words, without_words, "the other items' slots differ");
    assert!(
        with[0].slot_count > 0 && with[2].slot_count > 0,
        "the other items placed nothing"
    );
}

/// `max_line_cols` is the widest line in leaders over the whole item,
/// chunk cuts joined: held to the oracle-backed records (a line's leaders
/// are its records before the newline) over corpora with intra-line
/// chunk cuts (`chunk-cut.txt`) and multi-byte leaders, in both modes.
#[test]
fn max_line_cols_is_the_widest_line_in_leaders() {
    use crate::fold::ClusterMode;
    let trie = crate::default_trie();
    let em = trie.metrics.em_height_fu;
    let bitmap_adv = fu_to_world(trie.bitmap_advance_fu, em);
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut checked = 0usize;
    for mode in [ClusterMode::Cluster, ClusterMode::Leader] {
        for p in [
            "native/fixtures/chunk-cut.txt",
            "native/fixtures/g-pick-repo",
            "native/fixtures/g-cluster-repo",
            "native/fixtures/cubecl-fork",
        ] {
            let corpus = crate::hyper_oracle::load_corpus(&root.join(p), mode).expect(p);
            let items: Vec<LayoutItem<'_>> = corpus
                .items
                .iter()
                .map(|it| LayoutItem {
                    bytes: &it.bytes,
                    params: it.params,
                    group_id: 0,
                    paint: Paint::Flat(0),
                })
                .collect();
            let (chunks, ranges) = chunk::slice_items_into_chunks(&items);
            let agg = pass1_prepass_chunks(&chunks, &ranges, &items, &trie, bitmap_adv, em);
            for (i, it) in corpus.items.iter().enumerate() {
                let r = crate::hyper_oracle::reference_item(&it.bytes, &it.params, &trie);
                let mut widest = 0u32;
                let mut start = 0usize;
                for nl in
                    memchr::memchr_iter(b'\n', &it.bytes).chain(std::iter::once(it.bytes.len()))
                {
                    if nl > start || nl < it.bytes.len() {
                        let leaders = r
                            .record_bytes
                            .iter()
                            .filter(|&&b| b >= start && b < nl)
                            .count() as u32;
                        widest = widest.max(leaders);
                    }
                    start = nl + 1;
                    if start > it.bytes.len() {
                        break;
                    }
                }
                assert_eq!(
                    agg.prepasses[i].max_line_cols, widest,
                    "{} / {}",
                    corpus.name, it.label
                );
                checked += 1;
            }
        }
    }
    assert!(checked >= 20, "checked only {checked} items");
}

#[test]
fn staging_budget_cap_does_not_over_reserve_512_mib_for_small_scenes() {
    let machine = crate::budget::Machine {
        host_available: Some(256 * 1024 * 1024),
        device_name: "synthetic-small-gpu".into(),
        device: Some(crate::budget::DeviceMemory {
            heap_bytes: 256 * 1024 * 1024,
            budget_bytes: 128 * 1024 * 1024,
            usage_bytes: 64 * 1024 * 1024, // 64 MiB free (well below 512 MiB!)
        }),
        unified: false,
    };
    let home = crate::budget::SlotHome {
        machine,
        device_copy: true,
    };
    let trie = crate::default_trie();
    let items = [LayoutItem {
        bytes: b"fn tiny() -> u32 { 42 }\n",
        params: ItemParams {
            line_height: 1.25,
            wrap_width: 80,
            cluster_mode: crate::fold::ClusterMode::Cluster,
            ..Default::default()
        },
        group_id: 0,
        paint: Paint::Flat(0xFFFF_FFFF),
    }];
    let mut arena = GlyphArena::new();
    let mut engine = HyperLayout::for_field(home, GlyphFieldMode::Derived);
    let placements = engine
        .layout_with_trie(&items, &mut arena, &trie)
        .expect("small scene must fit under 64 MiB free device budget with capped staging");
    assert_eq!(placements.len(), 1);
    assert!(placements[0].slot_count > 0);
}
