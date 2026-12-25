//! `HyperLayout` engine orchestration, Pass 2 dispatch, lane-overflow filtering,
//! prefetch entry points, and host-memory oracle driver.

use std::sync::Arc;

use super::chunk;
use super::emit::{emit_host_blocks_with_opts, EmitInputs};
use super::pass1::{
    pass1_over_chunks, pass1_prepass_chunks, Pass1Batch, PrefetchedHyperData, PrepassAggregate,
};
use super::pass1_atlas::{pass1_over_chunks_with_atlas, Pass1MissStats};
use super::pass2_device::{self, DerivedEmit};
use super::pass2_host::layout_pass2_host;
use super::rederive::rederive_item_records;
use super::types::{ItemPrepass, SendPtr};
use crate::atlas::TrieTable;
use crate::text::fu_to_world;
use glyph_field::GlyphFieldMode;
use glyph_scene_data::layout_types::{
    EmittedSlots, GlyphArena, ItemParams, ItemPlacement, LayoutError, LayoutGlyphs, LayoutItem,
};
use glyph_text::{LayoutTrie, TrieSnapshot};

/// Precomputed Pass 1 chunks, ranges, aggregate, and font metrics handed to
/// Pass 2 emission.
struct Pass1Plan<'b> {
    chunks: Vec<chunk::LayoutChunk<'b>>,
    item_chunk_ranges: Vec<std::ops::Range<usize>>,
    agg: PrepassAggregate,
    bitmap_adv: f32,
    em_height_fu: u32,
}

impl<'b> Pass1Plan<'b> {
    fn slot_bases(&self) -> Vec<u32> {
        let mut slot_bases = Vec::with_capacity(self.item_chunk_ranges.len());
        for range in &self.item_chunk_ranges {
            slot_bases.push(self.agg.chunk_slot_bases[range.start]);
        }
        slot_bases
    }

    fn emit_inputs<'a, T: LayoutTrie + ?Sized>(
        &'a self,
        items: &'a [LayoutItem<'b>],
        slot_bases: &'a [u32],
        trie: &'a T,
    ) -> EmitInputs<'a, 'b, T> {
        EmitInputs {
            items,
            chunks: &self.chunks,
            item_chunk_ranges: &self.item_chunk_ranges,
            prepasses: &self.agg.prepasses,
            slot_bases,
            chunk_slot_bases: &self.agg.chunk_slot_bases,
            chunk_base_rows: &self.agg.chunk_base_rows,
            chunk_record_bases: &self.agg.chunk_record_bases,
            chunk_initial_cols: &self.agg.chunk_initial_cols,
            chunk_initial_seg_advs: &self.agg.chunk_initial_seg_advs,
            chunk_initial_line_advs: &self.agg.chunk_initial_line_advs,
            trie,
            bitmap_adv: self.bitmap_adv,
            em_height_fu: self.em_height_fu,
        }
    }
}

pub struct HyperLayout {
    trie: Option<Arc<TrieTable>>,
    /// Where the emitted slots will live: a load for a field (Some) emits
    /// the field's slots into host blocks and checks them against the
    /// machine; one without (the oracle's and the tests' host runs)
    /// produces the neutral 48 B records.
    home: Option<crate::budget::SlotHome>,
    /// Whose slot format a field load emits.
    field_mode: GlyphFieldMode,
    /// Whether Pass 2 builds per-item `(glyph_id, color)` emoji tint pairs for
    /// emoji-bearing items (default `true`; callers that do not need far-LOD
    /// emoji tinting can disable via [`Self::with_emoji_tints`]).
    collect_emoji_tints: bool,
    pub(crate) prefetched_data: Option<PrefetchedHyperData>,
}

impl Default for HyperLayout {
    fn default() -> Self {
        Self::new()
    }
}

impl HyperLayout {
    pub fn new() -> Self {
        Self {
            trie: None,
            home: None,
            field_mode: GlyphFieldMode::default(),
            collect_emoji_tints: true,
            prefetched_data: None,
        }
    }

    /// Construct a `HyperLayout` configured to emit directly into `field_mode`'s host blocks.
    pub fn for_field(home: crate::budget::SlotHome, field_mode: GlyphFieldMode) -> Self {
        Self {
            trie: None,
            home: Some(home),
            field_mode,
            collect_emoji_tints: true,
            prefetched_data: None,
        }
    }

    pub fn with_trie(trie: Arc<TrieTable>) -> Self {
        Self {
            trie: Some(trie),
            home: None,
            field_mode: GlyphFieldMode::default(),
            collect_emoji_tints: true,
            prefetched_data: None,
        }
    }

    /// Configure whether Pass 2 collects per-item `(glyph_id, color)` emoji tint
    /// pairs (`true` by default for far-LOD backdrop tinting; `false` skips the
    /// extra read pass over emoji-bearing items).
    pub fn with_emoji_tints(mut self, collect: bool) -> Self {
        self.collect_emoji_tints = collect;
        self
    }

    /// Toggle whether Pass 2 collects per-item emoji tint pairs.
    pub fn set_emoji_tints(&mut self, collect: bool) {
        self.collect_emoji_tints = collect;
    }

    /// Whether Pass 2 collects per-item emoji tint pairs.
    #[inline]
    pub const fn collects_emoji_tints(&self) -> bool {
        self.collect_emoji_tints
    }

    pub fn set_prefetched(&mut self, data: PrefetchedHyperData) {
        self.prefetched_data = Some(data);
    }
}

impl LayoutGlyphs for HyperLayout {
    fn name(&self) -> &'static str {
        "hyper-rust"
    }

    fn layout_validated_items(
        &mut self,
        items: &[LayoutItem<'_>],
        arena: &mut GlyphArena,
    ) -> Result<Vec<ItemPlacement>, LayoutError> {
        self.layout_items_internal(items, arena, true)
    }
}

impl HyperLayout {
    /// Run `HyperLayout` over `items` against a live [`glyph_font::FontAtlas`] and
    /// [`TrieSnapshot`] using the 2-phase lock-free Rayon Pass-1 miss-collection protocol:
    ///
    /// 1. Pass 1 runs lock-free across Rayon chunks over `&TrieSnapshot` (0 misses on pure ASCII
    ///    and warm characters), collecting any unresolved scalar/sequence misses per chunk.
    /// 2. If any chunk recorded misses, a brief serial barrier deduplicates and resolves them into
    ///    `font_atlas` (encoding Slug curves & lazily allocating `SparseEmojiSource` cells),
    ///    patches `snapshot`, and selectively re-runs Pass 1 **only** for chunks whose resolved
    ///    advance, survivor status, or emoji flag differed from Pass 1's prediction.
    /// 3. Pass 2 runs 100% lock-free across Rayon chunks over `&TrieSnapshot`.
    pub fn run_with_atlas(
        &mut self,
        items: &[LayoutItem<'_>],
        arena: &mut GlyphArena,
        font_atlas: &mut glyph_font::FontAtlas,
        snapshot: &mut TrieSnapshot,
    ) -> Result<(Vec<ItemPlacement>, Pass1MissStats), LayoutError> {
        for (i, item) in items.iter().enumerate() {
            item.params.validate(i)?;
        }
        self.layout_items_with_atlas_internal(items, arena, font_atlas, snapshot, true)
    }

    /// Run `HyperLayout` against an already-warm [`LayoutTrie`] (such as `&TrieSnapshot` or
    /// `&TrieTable`) without mutating a `FontAtlas`.
    pub fn layout_with_trie<T: LayoutTrie + ?Sized>(
        &mut self,
        items: &[LayoutItem<'_>],
        arena: &mut GlyphArena,
        trie: &T,
    ) -> Result<Vec<ItemPlacement>, LayoutError> {
        for (i, item) in items.iter().enumerate() {
            item.params.validate(i)?;
        }
        self.layout_items_with_trie_internal(items, arena, trie, true)
    }

    fn layout_items_internal(
        &mut self,
        items: &[LayoutItem<'_>],
        arena: &mut GlyphArena,
        allow_device: bool,
    ) -> Result<Vec<ItemPlacement>, LayoutError> {
        let trie = match &self.trie {
            Some(t) => Arc::clone(t),
            None => {
                let arc = crate::default_trie();
                self.trie = Some(Arc::clone(&arc));
                arc
            }
        };
        self.layout_items_with_trie_internal(items, arena, trie.as_ref(), allow_device)
    }

    fn layout_items_with_atlas_internal(
        &mut self,
        items: &[LayoutItem<'_>],
        arena: &mut GlyphArena,
        font_atlas: &mut glyph_font::FontAtlas,
        snapshot: &mut TrieSnapshot,
        allow_device: bool,
    ) -> Result<(Vec<ItemPlacement>, Pass1MissStats), LayoutError> {
        if items.is_empty() {
            return Ok((Vec::new(), Pass1MissStats::default()));
        }

        let em_height_fu = snapshot.metrics.em_height_fu;
        let bitmap_adv = fu_to_world(snapshot.bitmap_advance_fu, em_height_fu);

        let (chunks, item_chunk_ranges) = chunk::slice_items_into_chunks(items);
        let item_bytes: Vec<&[u8]> = items.iter().map(|it| it.bytes).collect();
        let file_params: Vec<ItemParams> = items.iter().map(|it| it.params).collect();

        let sp_pass1 = tracing::info_span!("hyper.pass1.atlas").entered();
        let batch = Pass1Batch {
            chunks: &chunks,
            item_chunk_ranges: &item_chunk_ranges,
            item_bytes: &item_bytes,
            file_params: &file_params,
            bitmap_adv,
            em_height_fu,
        };
        let (agg, stats) = pass1_over_chunks_with_atlas(&batch, font_atlas, snapshot);
        drop(sp_pass1);

        if allow_device && self.home.is_some() && self.field_mode == GlyphFieldMode::Derived {
            let over = derived_lane_overflow(&agg.prepasses, &file_params);
            if !over.is_empty() {
                for (item, why) in &over {
                    log::warn!(
                        "item {item}: {why}; laid out empty, the rest of the load is unaffected"
                    );
                }
                let kept = emptied_past_a_lane(items, &over);
                // All misses are already patched in `snapshot`; re-run cleanly over the kept items.
                let placements =
                    self.layout_items_with_trie_internal(&kept, arena, snapshot, allow_device)?;
                return Ok((placements, stats));
            }
        }

        let plan = Pass1Plan {
            chunks,
            item_chunk_ranges,
            agg,
            bitmap_adv,
            em_height_fu,
        };
        let placements = self.emit_pass2_from_agg(items, plan, snapshot, arena, allow_device)?;
        Ok((placements, stats))
    }

    fn layout_items_with_trie_internal<T: LayoutTrie + ?Sized>(
        &mut self,
        items: &[LayoutItem<'_>],
        arena: &mut GlyphArena,
        trie: &T,
        allow_device: bool,
    ) -> Result<Vec<ItemPlacement>, LayoutError> {
        let item_count = items.len();
        if item_count == 0 {
            return Ok(Vec::new());
        }

        let em_height_fu = trie.metrics().em_height_fu;
        let bitmap_adv = fu_to_world(trie.bitmap_advance_fu(), em_height_fu);

        // --- PASS 1 (Parallel): Prepass per chunk to find counts and max_row_extent ---
        let (chunks, item_chunk_ranges, agg) = if let Some(pre) = self.prefetched_data.take() {
            let chunks: Vec<chunk::LayoutChunk<'_>> = pre
                .chunk_defs
                .iter()
                .map(|def| chunk::LayoutChunk {
                    item_index: def.item_index,
                    bytes: &items[def.item_index].bytes
                        [def.byte_offset..def.byte_offset + def.byte_len],
                    byte_offset: def.byte_offset,
                })
                .collect();
            (chunks, pre.item_chunk_ranges, pre.aggregate)
        } else {
            let (chunks, item_chunk_ranges) = chunk::slice_items_into_chunks(items);
            let sp_pass1 = tracing::info_span!("hyper.pass1").entered();
            let agg = pass1_prepass_chunks(
                &chunks,
                &item_chunk_ranges,
                items,
                trie,
                bitmap_adv,
                em_height_fu,
            );
            drop(sp_pass1);
            (chunks, item_chunk_ranges, agg)
        };
        // The Derived lanes are release-time limits: past them a slot would
        // pack a wrong lane and misplace glyphs. An item past one is laid
        // out EMPTY, loudly, and every other item as it would have been: a
        // limit costs its own file, never the load (2026-10-31; until then
        // the whole load fell back to the Instanced field). Only where
        // Derived slots are packed: the host instances a device-less load
        // emits carry absolute positions and no lane (hyper-oracle's host
        // tier lays out items past every lane on purpose).
        if allow_device && self.home.is_some() && self.field_mode == GlyphFieldMode::Derived {
            let params: Vec<ItemParams> = items.iter().map(|it| it.params).collect();
            let over = derived_lane_overflow(&agg.prepasses, &params);
            if !over.is_empty() {
                for (item, why) in &over {
                    log::warn!(
                        "item {item}: {why}; laid out empty, the rest of the load is unaffected"
                    );
                }
                let kept = emptied_past_a_lane(items, &over);
                // An emptied item has no survivors, so the second Pass 1
                // finds nothing past a lane and this runs once.
                return self.layout_items_with_trie_internal(&kept, arena, trie, allow_device);
            }
        }

        let plan = Pass1Plan {
            chunks,
            item_chunk_ranges,
            agg,
            bitmap_adv,
            em_height_fu,
        };
        self.emit_pass2_from_agg(items, plan, trie, arena, allow_device)
    }

    fn emit_pass2_from_agg<T: LayoutTrie + ?Sized>(
        &self,
        items: &[LayoutItem<'_>],
        plan: Pass1Plan<'_>,
        trie: &T,
        arena: &mut GlyphArena,
        allow_device: bool,
    ) -> Result<Vec<ItemPlacement>, LayoutError> {
        let field_mode = self.field_mode;
        let total_survivors = plan.agg.total_survivors;
        let slot_bases = plan.slot_bases();

        // A load for a field emits its Derived slots into host blocks that
        // are the field's chunks (with or without a device: 2026-10-31).
        let emit_slots = allow_device
            && self.home.is_some()
            && total_survivors > 0
            && field_mode == GlyphFieldMode::Derived;

        if emit_slots {
            let home = self.home.as_ref().unwrap();

            // What the slots will ask of the machine, refused here if it is
            // more than it has: nothing is allocated yet.
            let slot_size = std::mem::size_of::<glyph_field_derived::DerivedSlot>() as u64;
            let total_slot_bytes = (total_survivors as u64).saturating_mul(slot_size);
            let staging = if home.device_copy {
                total_slot_bytes.min(2 * glyph_field::UPLOAD_BATCH_BYTES as u64)
            } else {
                0
            };
            let demand = crate::budget::SlotDemand {
                slots: total_survivors as u64,
                slot_bytes: slot_size,
                block_slots: u64::from(crate::config::settings().glyph_scene.derived_block_slots),
                host_blocks: true,
                device: home.device_copy,
                staging,
            };
            match crate::budget::check(&demand, &home.machine) {
                Ok(line) => println!("slots: {line}"),
                Err(why) => {
                    return Err(LayoutError {
                        backend: "hyper",
                        status: glyph_scene_data::layout_types::LAYOUT_PAST_BUDGET,
                        what: why,
                    });
                }
            }

            // Derived: each item owns `row_count` consecutive line-table
            // entries; their bases are known now, so Pass 2 writes final
            let inputs = plan.emit_inputs(items, &slot_bases, trie);

            // Derived slots land directly in host blocks that are the field's
            // chunks: the one copy the wgpu field uploads from and a makepad
            // renderer publishes.
            let block_slots = crate::config::settings().glyph_scene.derived_block_slots as usize;
            let (slots, pass2_out, emoji_tint_pairs) = emit_host_blocks_with_opts::<DerivedEmit, T>(
                &inputs,
                total_survivors,
                block_slots,
                self.collect_emoji_tints,
            );

            let emitted = EmittedSlots {
                slots,
                chunk_slots: block_slots,
                len: total_survivors,
                file_tints: pass2_out.file_tints,
                file_blocks: pass2_out.file_blocks,
                emoji_tint_pairs,
            };
            *arena = GlyphArena::from_emitted(emitted);
            Ok(pass2_out.placements)
        } else {
            let (tail_ptr, capacity) = arena.uninit_tail(total_survivors);
            assert!(capacity >= total_survivors);
            let placements = layout_pass2_host(
                items,
                &plan.agg.prepasses,
                &slot_bases,
                trie,
                plan.bitmap_adv,
                plan.em_height_fu,
                SendPtr(tail_ptr),
            );
            // SAFETY: `layout_pass2_host` wrote all `total_survivors` slots: each
            // item's Pass 1 survivors, contiguous from its slot base (Pass 1's prefix
            // sums). Held by hyper-oracle's host tier, which compares every instance;
            // nothing checks the count at run time.
            unsafe {
                arena.commit(total_survivors);
            }
            Ok(placements)
        }
    }
}

/// Convenience entry point for 2-phase Pass-1 miss-collecting `HyperLayout` over a live
/// [`glyph_font::FontAtlas`] and [`TrieSnapshot`].
pub fn layout_hyper_with_font(
    items: &[LayoutItem<'_>],
    arena: &mut GlyphArena,
    font_atlas: &mut glyph_font::FontAtlas,
    snapshot: &mut TrieSnapshot,
    home: Option<crate::budget::SlotHome>,
    field_mode: GlyphFieldMode,
) -> Result<(Vec<ItemPlacement>, Pass1MissStats), LayoutError> {
    let mut engine = match home {
        Some(h) => HyperLayout::for_field(h, field_mode),
        None => HyperLayout::new(),
    };
    engine.run_with_atlas(items, arena, font_atlas, snapshot)
}

/// The Derived slot's lanes have fixed widths (`glyph_field_derived::derive`:
/// `item:20`, `row:24 | x_page:8`), asserted only in debug builds where they
/// are packed. This is the release-time decision, made once per load from
/// Pass 1's aggregate, before any slot is emitted or any field built: every
/// item whose slots could not be packed, each with the limit it passes —
/// its `row_count` against `ROW_MAX`, a column-paged item's widest column
/// page (`max_line_cols / page_cols`) against `X_PAGE_MAX`, and an item past
/// `ITEM_MAX` that has a glyph to place (one with none packs no lane).
pub fn derived_lane_overflow(
    prepasses: &[ItemPrepass],
    params: &[ItemParams],
) -> Vec<(usize, String)> {
    use glyph_field_derived::{ITEM_MAX, ROW_MAX, WRAP_MAX, X_PAGE_MAX};
    let mut over = Vec::new();
    for (i, (pre, p)) in prepasses.iter().zip(params).enumerate() {
        if i as u64 > u64::from(ITEM_MAX) {
            if pre.survivor_count > 0 {
                over.push((
                    i,
                    format!(
                        "past the Derived item lane, which holds {} items (ITEM_MAX {ITEM_MAX})",
                        u64::from(ITEM_MAX) + 1
                    ),
                ));
            }
            continue;
        }
        // Rows are 0..row_count.
        if pre.row_count > 0 && pre.row_count - 1 > ROW_MAX {
            over.push((
                i,
                format!(
                    "{} rows, but the Derived row lane holds at most {} (ROW_MAX {ROW_MAX})",
                    pre.row_count,
                    u64::from(ROW_MAX) + 1
                ),
            ));
            continue;
        }
        if p.wrap_width > 0 && pre.max_line_cols > 0 {
            let max_wrap = (pre.max_line_cols - 1) / p.wrap_width as u32;
            if max_wrap > WRAP_MAX {
                over.push((
                    i,
                    format!(
                        "a line of {} leaders reaches wrap segment {max_wrap} at wrap_width {}, but the Derived lane holds at most {WRAP_MAX} (WRAP_MAX)",
                        pre.max_line_cols, p.wrap_width
                    ),
                ));
                continue;
            }
        }
        if p.has_page && p.page_cols > 0 {
            let pages = pre.max_line_cols / p.page_cols as u32;
            if pages > X_PAGE_MAX {
                over.push((
                    i,
                    format!(
                        "a line of {} leaders reaches column page {pages} at page_cols {}, but the Derived lane holds at most {X_PAGE_MAX} (X_PAGE_MAX)",
                        pre.max_line_cols, p.page_cols
                    ),
                ));
            }
        }
    }
    over
}

/// `items` with every item [`derived_lane_overflow`] named laid out EMPTY (no
/// bytes): what a load packs instead of a lane it cannot hold. The one copy,
/// so the load and the instrument that holds its device Pass 2 to the oracle
/// (`device_pass2_derived_on_host`) empty the same items the same way.
fn emptied_past_a_lane<'a>(
    items: &[LayoutItem<'a>],
    over: &[(usize, String)],
) -> Vec<LayoutItem<'a>> {
    let mut kept: Vec<LayoutItem<'a>> = items.to_vec();
    for (item, _) in over {
        kept[*item].bytes = &[];
    }
    kept
}

/// Computes Pass 1 chunk prepasses ahead of time during repository prefetching.
pub fn prefetch_hyper(
    files: &[glyph_scene_data::layout_types::RepoFile],
    file_params: &[ItemParams],
) -> PrefetchedHyperData {
    let trie = crate::default_trie();
    prefetch_hyper_with_trie(files, file_params, trie.as_ref())
}

/// Computes Pass 1 chunk prepasses against an explicit [`LayoutTrie`] (such as `&TrieSnapshot`).
pub fn prefetch_hyper_with_trie<T: LayoutTrie + ?Sized>(
    files: &[glyph_scene_data::layout_types::RepoFile],
    file_params: &[ItemParams],
    trie: &T,
) -> PrefetchedHyperData {
    let em_height_fu = trie.metrics().em_height_fu;
    let bitmap_adv = fu_to_world(trie.bitmap_advance_fu(), em_height_fu);

    let byte_slices: Vec<&[u8]> = files.iter().map(|f| f.bytes.as_slice()).collect();
    let (chunk_defs, item_chunk_ranges) = chunk::slice_byte_buffers_into_chunk_defs(&byte_slices);
    let chunks: Vec<chunk::LayoutChunk<'_>> = chunk_defs
        .iter()
        .map(|def| chunk::LayoutChunk {
            item_index: def.item_index,
            bytes: &byte_slices[def.item_index][def.byte_offset..def.byte_offset + def.byte_len],
            byte_offset: def.byte_offset,
        })
        .collect();

    let aggregate = pass1_over_chunks(
        &chunks,
        &item_chunk_ranges,
        &byte_slices,
        file_params,
        trie,
        bitmap_adv,
        em_height_fu,
    );

    PrefetchedHyperData {
        chunk_defs,
        item_chunk_ranges,
        aggregate,
    }
}

/// The DEVICE Pass 2 (`pass2_device.rs`, what every GPU load runs) written
/// into host memory, for instruments (`hyper_oracle`).
///
/// Faithful by construction, not by imitation: the three production
/// destinations (unified Metal's mapped buffer, the discrete path's mapped
/// staging buffer, and the host staging allocation) all hand
/// `EmitInputs::run` a raw address of writable memory sized for the total
/// survivors, built from the same Pass 1 calls `layout_items_internal` makes.
/// This hands it a host `Vec`. What it does not reach is what happens to the
/// bytes afterwards (the staging copy into VRAM, chunking across buffers)
/// and the background prefetch of Pass 1 (`prefetch_hyper`, which runs the
/// same Pass 1 driver, `pass1_over_chunks`, as the inline Pass 1 used here).
fn device_pass2_on_host<E: pass2_device::SlotEmit>(
    items: &[LayoutItem<'_>],
    trie: &TrieTable,
) -> (Vec<E::Slot>, Vec<ItemPlacement>)
where
    E::Slot: bytemuck::Zeroable,
{
    let em_height_fu = trie.metrics.em_height_fu;
    let bitmap_adv = fu_to_world(trie.bitmap_advance_fu, em_height_fu);
    let (chunks, item_chunk_ranges) = chunk::slice_items_into_chunks(items);
    let agg = pass1_prepass_chunks(
        &chunks,
        &item_chunk_ranges,
        items,
        trie,
        bitmap_adv,
        em_height_fu,
    );
    let plan = Pass1Plan {
        chunks,
        item_chunk_ranges,
        agg,
        bitmap_adv,
        em_height_fu,
    };
    let slot_bases = plan.slot_bases();
    let total_survivors = plan.agg.total_survivors;
    let mut slots = vec![<E::Slot as bytemuck::Zeroable>::zeroed(); total_survivors.max(1)];
    let inputs = plan.emit_inputs(items, &slot_bases, trie);
    let (out, _pairs) = inputs.run::<E>(slots.as_mut_ptr() as usize);
    slots.truncate(total_survivors);
    (slots, out.placements)
}

/// [`device_pass2_on_host`] in the Derived field's format (20 B `DerivedSlot`),
/// as a load runs it: an item past a Derived lane ([`derived_lane_overflow`])
/// is laid out EMPTY first, by the load's own code, and named in the third
/// return (ascending).
///
/// Until 2026-11-27 this called the emitter on every item as given, which no
/// load does. An item past a lane then packed a clamped lane in release
/// (`glyph_field_derived::pack_row` saturates; its limits are asserted in
/// debug builds only), and `hyper_oracle` built its expectation through the
/// same `pack_row`: the two agreed on the clamp, and the instrument passed
/// having compared nothing true about those glyphs. In a debug build the
/// assertion fired instead, which is how it was found.
pub(crate) fn device_pass2_derived_on_host(
    items: &[LayoutItem<'_>],
    trie: &TrieTable,
) -> (
    Vec<glyph_field_derived::DerivedSlot>,
    Vec<ItemPlacement>,
    Vec<usize>,
) {
    // Pass 1 as the load runs it, for the lanes alone: `device_pass2_on_host`
    // runs its own over the items that are left.
    let em_height_fu = trie.metrics.em_height_fu;
    let bitmap_adv = fu_to_world(trie.bitmap_advance_fu, em_height_fu);
    let (chunks, item_chunk_ranges) = chunk::slice_items_into_chunks(items);
    let agg = pass1_prepass_chunks(
        &chunks,
        &item_chunk_ranges,
        items,
        trie,
        bitmap_adv,
        em_height_fu,
    );
    let params: Vec<ItemParams> = items.iter().map(|it| it.params).collect();
    let over = derived_lane_overflow(&agg.prepasses, &params);
    let past: Vec<usize> = over.iter().map(|(item, _)| *item).collect();
    let (slots, placements) = if over.is_empty() {
        device_pass2_on_host::<DerivedEmit>(items, trie)
    } else {
        device_pass2_on_host::<DerivedEmit>(&emptied_past_a_lane(items, &over), trie)
    };
    (slots, placements, past)
}

impl glyph_scene_data::layout_types::VerifyLayout for HyperLayout {
    fn layout_validated_items_recording(
        &mut self,
        items: &[LayoutItem<'_>],
        arena: &mut GlyphArena,
    ) -> Result<
        (
            Vec<ItemPlacement>,
            Vec<glyph_scene_data::layout_types::GlyphRecord>,
        ),
        LayoutError,
    > {
        let placements = self.layout_items_internal(items, arena, false)?;
        let trie = match &self.trie {
            Some(t) => Arc::clone(t),
            None => {
                let arc = crate::default_trie();
                self.trie = Some(Arc::clone(&arc));
                arc
            }
        };
        let mut all_records = Vec::new();
        for item in items {
            all_records.extend(rederive_item_records(item.bytes, &item.params, &trie));
        }
        Ok((placements, all_records))
    }
}
