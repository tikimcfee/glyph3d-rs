//! layout_hyper.rs — Ultra-fast parallel pure-Rust layout engine.
//!
//! Direct-to-arena streaming layout with Rayon parallelism:
//! - Zero SoA 52 B/byte intermediate heap allocations
//! - Zero intermediate GlyphRecord wire materialization
//! - Cache-resident register evaluation of positions, wrap, and pagination
//! - Parallel execution across files

use rayon::prelude::*;
use std::collections::HashMap;
use std::sync::Arc;

use crate::atlas::TrieTable;
use crate::fold::rows_for_line;
use crate::text::fu_to_world;
use glyph_field::GlyphFieldMode;
use glyph_scene_data::layout_types::{
    EmittedSlots, GlyphArena, ItemPlacement, LayoutError, LayoutGlyphs, LayoutItem,
};
use glyph_text::{LayoutTrie, MissKey, TrieSnapshot};

mod types;
pub use types::{ChunkPrepass, ItemPrepass, Pass2DeviceOutput, SendPtr};

pub(crate) mod char_resolve;
pub(crate) mod chunk;
pub(crate) mod tab_stop;
use char_resolve::{
    resolve_byte_char_cluster, resolve_byte_char_collecting, CollectedMiss, ResolveCtx,
};
use tab_stop::TabStops;

/// Counters from the 2-phase Pass-1 miss-collection barrier in
/// [`HyperLayout::run_with_atlas`] and [`layout_hyper_with_font`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pass1MissStats {
    /// Unique unresolved Unicode scalars resolved into `FontAtlas` during Pass 1.
    pub scalar_misses: usize,
    /// Unique unresolved multi-codepoint emoji sequences resolved into `FontAtlas`.
    pub sequence_misses: usize,
    /// Number of chunks whose Pass 1 re-ran because a resolved glyph's advance,
    /// survivor status, or emoji flag differed from Pass 1's prediction.
    pub chunks_rerun: usize,
}

mod emit;
use emit::{emit_host_blocks_with_opts, EmitInputs};

mod pass2_device;
use pass2_device::DerivedEmit;
mod page;
mod pass2_host;
pub use pass2_host::layout_pass2_host;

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
        let file_params: Vec<glyph_scene_data::layout_types::ItemParams> =
            items.iter().map(|it| it.params).collect();

        let sp_pass1 = tracing::info_span!("hyper.pass1.atlas").entered();
        let (agg, stats) = pass1_over_chunks_with_atlas(
            &chunks,
            &item_chunk_ranges,
            &item_bytes,
            &file_params,
            font_atlas,
            snapshot,
            bitmap_adv,
            em_height_fu,
        );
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

        let placements = self.emit_pass2_from_agg(
            items,
            &chunks,
            &item_chunk_ranges,
            agg,
            snapshot,
            bitmap_adv,
            em_height_fu,
            arena,
            allow_device,
        )?;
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
            let params: Vec<glyph_scene_data::layout_types::ItemParams> =
                items.iter().map(|it| it.params).collect();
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

        self.emit_pass2_from_agg(
            items,
            &chunks,
            &item_chunk_ranges,
            agg,
            trie,
            bitmap_adv,
            em_height_fu,
            arena,
            allow_device,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal Pass 2 dispatch sharing precomputed Pass 1 chunks and aggregate"
    )]
    fn emit_pass2_from_agg<T: LayoutTrie + ?Sized>(
        &self,
        items: &[LayoutItem<'_>],
        chunks: &[chunk::LayoutChunk<'_>],
        item_chunk_ranges: &[std::ops::Range<usize>],
        agg: PrepassAggregate,
        trie: &T,
        bitmap_adv: f32,
        em_height_fu: u32,
        arena: &mut GlyphArena,
        allow_device: bool,
    ) -> Result<Vec<ItemPlacement>, LayoutError> {
        let item_count = items.len();
        let field_mode = self.field_mode;

        let prepasses = agg.prepasses;
        let chunk_slot_bases = agg.chunk_slot_bases;
        let chunk_base_rows = agg.chunk_base_rows;
        let chunk_record_bases = agg.chunk_record_bases;
        let chunk_initial_cols = agg.chunk_initial_cols;
        let chunk_initial_seg_advs = agg.chunk_initial_seg_advs;
        let chunk_initial_line_advs = agg.chunk_initial_line_advs;
        let total_survivors = agg.total_survivors;

        let mut slot_bases = Vec::with_capacity(item_count);
        for range in item_chunk_ranges {
            slot_bases.push(chunk_slot_bases[range.start]);
        }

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
            let inputs = EmitInputs {
                items,
                chunks,
                item_chunk_ranges,
                prepasses: &prepasses,
                slot_bases: &slot_bases,
                chunk_slot_bases: &chunk_slot_bases,
                chunk_base_rows: &chunk_base_rows,
                chunk_record_bases: &chunk_record_bases,
                chunk_initial_cols: &chunk_initial_cols,
                chunk_initial_seg_advs: &chunk_initial_seg_advs,
                chunk_initial_line_advs: &chunk_initial_line_advs,
                trie,
                bitmap_adv,
                em_height_fu,
            };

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
                &prepasses,
                &slot_bases,
                trie,
                bitmap_adv,
                em_height_fu,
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
    params: &[glyph_scene_data::layout_types::ItemParams],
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

/// Prepass aggregation output holding per-item prepasses and per-chunk starting offsets.
#[derive(Clone, Debug)]
pub struct PrepassAggregate {
    pub prepasses: Vec<ItemPrepass>,
    pub chunk_slot_bases: Vec<u32>,
    pub chunk_base_rows: Vec<i64>,
    pub chunk_record_bases: Vec<usize>,
    pub chunk_initial_cols: Vec<i64>,
    pub chunk_initial_seg_advs: Vec<f32>,
    pub chunk_initial_line_advs: Vec<f64>,
    pub total_survivors: usize,
}

/// Precomputed chunks and Pass 1 metadata from background prefetch.
#[derive(Clone, Debug)]
pub struct PrefetchedHyperData {
    pub chunk_defs: Vec<chunk::ChunkDef>,
    pub item_chunk_ranges: Vec<std::ops::Range<usize>>,
    pub aggregate: PrepassAggregate,
}

/// The widest item-relative x a pure-ASCII line of `l` glyphs reaches, in the
/// sense of the fold's scalar 7 (`fold::layout_item`): the maximum over the
/// line's LEADERS of each one's x BEFORE its advance is added — so a glyph
/// counts at its left edge, and the newline (when `terminated`) at the x the
/// line closed on. Every ASCII glyph has `ascii_adv`, so with a fold unit the
/// x of column `c` is `seg_adv_table[c % fu]` (the table is the running f32
/// sum, the fold's own carrier); without one it is `c * ascii_adv` in f64,
/// which is exact. 0.0 for a line with no leader, the fold's starting value.
#[inline]
fn ascii_line_max_x(
    l: usize,
    terminated: bool,
    fu: usize,
    seg_adv_table: &[f32],
    ascii_adv: f32,
) -> f64 {
    // The last leader's column: the newline sits at `l`, the last glyph at
    // `l - 1`; the x is increasing in the column inside a fold unit.
    let last = if terminated {
        l
    } else if l > 0 {
        l - 1
    } else {
        return 0.0;
    };
    if fu > 0 {
        // A line that reaches the end of a fold unit has seen its widest
        // column, fu - 1; a terminator at an exact multiple sits at 0.
        seg_adv_table[last.min(fu - 1)] as f64
    } else {
        last as f64 * ascii_adv as f64
    }
}

/// Evaluates Pass 1 on a single byte slice (whole file or chunk).
///
/// `continues_line`: the chunk starts mid-line (an intra-line cut, see
/// `chunk.rs`). Its first line's x positions depend on the column and
/// segment advance it inherits, which only the aggregation knows, so that
/// portion contributes nothing to `max_row_extent` here; the aggregation
/// measures it with the true seed where the stride can reach an output
/// (`measure_continued_lines`).
// `inline(never)`: the walk kept as its own function, the shape it had as
// the non-collecting instantiation beside the retired line table's (which
// the M2 measured faster than one walk inlined into a dispatcher,
// 2026-10-10).
#[inline(never)]
pub(crate) fn pass1_prepass_chunk_bytes<T: LayoutTrie + ?Sized>(
    bytes: &[u8],
    p: &glyph_scene_data::layout_types::ItemParams,
    trie: &T,
    bitmap_adv: f32,
    em_height_fu: u32,
    global_seg_adv_table: &[f32],
    continues_line: bool,
) -> ChunkPrepass {
    let fold_unit = if p.wrap_width > 0 {
        p.wrap_width as i64
    } else if p.has_page {
        p.page_cols as i64
    } else {
        0
    };

    let mut survivor_count = 0u32;
    let mut leader_count = 0u32;
    let mut max_row_extent = 0.0f64;
    let mut trailer_until = 0usize;
    let mut has_cluster = false;
    let mut has_emoji = false;
    let cluster = char_resolve::clusters(p);
    let rctx = ResolveCtx {
        trie,
        bitmap_adv,
        em_height_fu,
        cluster,
    };
    let wrap_w = p.wrap_width as i64;
    let ascii_adv = fu_to_world(trie.metrics().advance_fu as i32, em_height_fu);
    let ascii_fast_ok = trie.ascii_fast_path_valid();
    // A continuing chunk's tabs are measured here from the CHUNK's start —
    // placeholders like the rest of its first line's x; the aggregation
    // walks such a chunk again from the true state (`walk_line_state`).
    let tabs = TabStops::of(p, ascii_adv);

    let fu = fold_unit as usize;
    let seg_adv_table: &[f32] = if fu > 0 && fu < global_seg_adv_table.len() {
        &global_seg_adv_table[..=fu]
    } else {
        &[]
    };

    let has_newline = memchr::memchr(b'\n', bytes).is_some();

    if !has_newline {
        let mut col = 0i64;
        let mut line_adv = 0.0f64;
        let mut seg_adv = 0.0f32;

        let is_pure_ascii = ascii_fast_ok && crate::text::is_pure_printable_ascii(bytes);
        if is_pure_ascii {
            let l = bytes.len();
            survivor_count = l as u32;
            leader_count = l as u32;
            col = l as i64;
            line_adv = l as f64 * ascii_adv as f64;
            if fold_unit > 0 {
                seg_adv = seg_adv_table[l % fu];
            }
            // No newline: the widest x is the last glyph's own (see
            // `ascii_line_max_x`).
            let widest = ascii_line_max_x(l, false, fu, seg_adv_table, ascii_adv);
            if widest > max_row_extent {
                max_row_extent = widest;
            }
        } else {
            for i in 0..bytes.len() {
                let r = match resolve_byte_char_cluster(
                    bytes,
                    i,
                    rctx,
                    &mut trailer_until,
                    &mut has_cluster,
                ) {
                    Some(r) => r,
                    None => continue,
                };
                has_emoji |= trie.is_emoji_glyph(r.glyph_id);
                leader_count += 1;
                if r.glyph_id != 0 {
                    survivor_count += 1;
                }
                // The fold's scalar 7: this leader's own x, BEFORE its
                // advance is added.
                let x = if fold_unit > 0 {
                    seg_adv as f64
                } else {
                    line_adv
                };
                if x > max_row_extent {
                    max_row_extent = x;
                }
                let (advance, line_advance_addend) = tabs.advance(bytes[i], r.advance, line_adv);
                col += 1;
                line_adv += line_advance_addend;
                if fold_unit > 0 {
                    if col % fold_unit == 0 {
                        seg_adv = 0.0;
                    } else {
                        seg_adv += advance;
                    }
                }
            }
        }
        return ChunkPrepass {
            survivor_count,
            leader_count,
            // A chunk that continues a line is that line's continuation
            // throughout: none of its x is known here.
            max_row_extent: if continues_line { 0.0 } else { max_row_extent },
            has_cluster,
            has_emoji,
            completed_rows: 0,
            has_newline: false,
            delta_col: col,
            delta_line_adv: line_adv,
            delta_seg_adv: seg_adv,
            first_seg_col: 0,
            last_seg_col: 0,
            last_seg_line_adv: 0.0,
            last_seg_seg_adv: 0.0,
            max_line_cols: col as u32,
        };
    }

    let mut pos = 0usize;
    let mut line_index = 0usize;
    let mut completed_rows = 0u32;
    let mut first_seg_col = 0i64;
    let mut last_seg_col = 0i64;
    let mut last_seg_line_adv = 0.0f64;
    let mut last_seg_seg_adv = 0.0f32;
    let mut max_line_cols = 0u32;

    while pos < bytes.len() {
        let nl_pos = match memchr::memchr(b'\n', &bytes[pos..]) {
            Some(offset) => pos + offset,
            None => bytes.len(),
        };
        let line = &bytes[pos..nl_pos];
        let mut line_survivors = 0u32;
        let mut line_leaders = 0u32;
        let mut line_col = 0i64;
        let mut line_adv = 0.0f64;
        let mut seg_adv = 0.0f32;
        // The first line of a continuing chunk is measured with its true
        // seed by the aggregation, not here (see the doc above).
        let widest_before_line = max_row_extent;

        let is_pure_ascii = ascii_fast_ok && crate::text::is_pure_printable_ascii(line);
        if is_pure_ascii {
            let l = line.len();
            line_survivors = l as u32;
            line_leaders = l as u32;
            line_col = l as i64;
            line_adv = l as f64 * ascii_adv as f64;
            if fold_unit > 0 {
                seg_adv = seg_adv_table[l % fu];
            }
            let widest = ascii_line_max_x(l, nl_pos < bytes.len(), fu, seg_adv_table, ascii_adv);
            if widest > max_row_extent {
                max_row_extent = widest;
            }
        } else {
            for i in pos..nl_pos {
                let r = match resolve_byte_char_cluster(
                    bytes,
                    i,
                    rctx,
                    &mut trailer_until,
                    &mut has_cluster,
                ) {
                    Some(r) => r,
                    None => continue,
                };
                has_emoji |= trie.is_emoji_glyph(r.glyph_id);
                line_leaders += 1;
                if r.glyph_id != 0 {
                    line_survivors += 1;
                }
                let x = if fold_unit > 0 {
                    seg_adv as f64
                } else {
                    line_adv
                };
                if x > max_row_extent {
                    max_row_extent = x;
                }
                let (advance, line_advance_addend) = tabs.advance(bytes[i], r.advance, line_adv);
                line_col += 1;
                line_adv += line_advance_addend;
                if fold_unit > 0 {
                    if line_col % fold_unit == 0 {
                        seg_adv = 0.0;
                    } else {
                        seg_adv += advance;
                    }
                }
            }
            if nl_pos < bytes.len() {
                // The newline is a leader too, at the x the line closed on.
                let x = if fold_unit > 0 {
                    seg_adv as f64
                } else {
                    line_adv
                };
                if x > max_row_extent {
                    max_row_extent = x;
                }
            }
        }

        survivor_count += line_survivors;
        if continues_line && line_index == 0 {
            max_row_extent = widest_before_line;
        }
        // Once per line, outside the per-byte loop (the lane-limit check).
        if line_col as u32 > max_line_cols {
            max_line_cols = line_col as u32;
        }

        if nl_pos < bytes.len() {
            line_leaders += 1;
            leader_count += line_leaders;

            if line_index == 0 {
                first_seg_col = line_col;
            } else {
                completed_rows += rows_for_line(line_col, wrap_w, p.wrap_mode) as u32;
            }
            pos = nl_pos + 1;
            line_index += 1;
        } else {
            leader_count += line_leaders;
            last_seg_col = line_col;
            last_seg_line_adv = line_adv;
            last_seg_seg_adv = seg_adv;
            break;
        }
    }

    ChunkPrepass {
        survivor_count,
        leader_count,
        max_row_extent,
        has_cluster,
        has_emoji,
        completed_rows,
        has_newline: true,
        delta_col: 0,
        delta_line_adv: 0.0,
        delta_seg_adv: 0.0,
        first_seg_col,
        last_seg_col,
        last_seg_line_adv,
        last_seg_seg_adv,
        max_line_cols,
    }
}

/// Lock-free Pass-1 chunk walk that collects unresolved scalar/sequence misses
/// into a chunk-local `Vec<CollectedMiss>` (zero allocation on pure-ASCII / warm chunks).
#[inline(never)]
fn pass1_prepass_chunk_bytes_collecting<T: LayoutTrie + ?Sized>(
    bytes: &[u8],
    p: &glyph_scene_data::layout_types::ItemParams,
    trie: &T,
    bitmap_adv: f32,
    em_height_fu: u32,
    global_seg_adv_table: &[f32],
    continues_line: bool,
) -> (ChunkPrepass, Vec<CollectedMiss>) {
    let fold_unit = if p.wrap_width > 0 {
        p.wrap_width as i64
    } else if p.has_page {
        p.page_cols as i64
    } else {
        0
    };

    let mut survivor_count = 0u32;
    let mut leader_count = 0u32;
    let mut max_row_extent = 0.0f64;
    let mut trailer_until = 0usize;
    let mut has_cluster = false;
    let mut has_emoji = false;
    let mut misses: Vec<CollectedMiss> = Vec::new();
    let cluster = char_resolve::clusters(p);
    let rctx = ResolveCtx {
        trie,
        bitmap_adv,
        em_height_fu,
        cluster,
    };
    let wrap_w = p.wrap_width as i64;
    let ascii_adv = fu_to_world(trie.metrics().advance_fu as i32, em_height_fu);
    let ascii_fast_ok = trie.ascii_fast_path_valid();
    let tabs = TabStops::of(p, ascii_adv);

    let fu = fold_unit as usize;
    let seg_adv_table: &[f32] = if fu > 0 && fu < global_seg_adv_table.len() {
        &global_seg_adv_table[..=fu]
    } else {
        &[]
    };

    let has_newline = memchr::memchr(b'\n', bytes).is_some();

    if !has_newline {
        let mut col = 0i64;
        let mut line_adv = 0.0f64;
        let mut seg_adv = 0.0f32;

        let is_pure_ascii = ascii_fast_ok && crate::text::is_pure_printable_ascii(bytes);
        if is_pure_ascii {
            let l = bytes.len();
            survivor_count = l as u32;
            leader_count = l as u32;
            col = l as i64;
            line_adv = l as f64 * ascii_adv as f64;
            if fold_unit > 0 {
                seg_adv = seg_adv_table[l % fu];
            }
            let widest = ascii_line_max_x(l, false, fu, seg_adv_table, ascii_adv);
            if widest > max_row_extent {
                max_row_extent = widest;
            }
        } else {
            for i in 0..bytes.len() {
                let (r, synthetic_emoji) = match resolve_byte_char_collecting(
                    bytes,
                    i,
                    rctx,
                    &mut trailer_until,
                    &mut has_cluster,
                    &mut misses,
                ) {
                    Some(pair) => pair,
                    None => continue,
                };
                has_emoji |= synthetic_emoji || trie.is_emoji_glyph(r.glyph_id);
                leader_count += 1;
                if r.glyph_id != 0 {
                    survivor_count += 1;
                }
                let x = if fold_unit > 0 {
                    seg_adv as f64
                } else {
                    line_adv
                };
                if x > max_row_extent {
                    max_row_extent = x;
                }
                let (advance, line_advance_addend) = tabs.advance(bytes[i], r.advance, line_adv);
                col += 1;
                line_adv += line_advance_addend;
                if fold_unit > 0 {
                    if col % fold_unit == 0 {
                        seg_adv = 0.0;
                    } else {
                        seg_adv += advance;
                    }
                }
            }
        }
        return (
            ChunkPrepass {
                survivor_count,
                leader_count,
                max_row_extent: if continues_line { 0.0 } else { max_row_extent },
                has_cluster,
                has_emoji,
                completed_rows: 0,
                has_newline: false,
                delta_col: col,
                delta_line_adv: line_adv,
                delta_seg_adv: seg_adv,
                first_seg_col: 0,
                last_seg_col: 0,
                last_seg_line_adv: 0.0,
                last_seg_seg_adv: 0.0,
                max_line_cols: col as u32,
            },
            misses,
        );
    }

    let mut pos = 0usize;
    let mut line_index = 0usize;
    let mut completed_rows = 0u32;
    let mut first_seg_col = 0i64;
    let mut last_seg_col = 0i64;
    let mut last_seg_line_adv = 0.0f64;
    let mut last_seg_seg_adv = 0.0f32;
    let mut max_line_cols = 0u32;

    while pos < bytes.len() {
        let nl_pos = match memchr::memchr(b'\n', &bytes[pos..]) {
            Some(offset) => pos + offset,
            None => bytes.len(),
        };
        let line = &bytes[pos..nl_pos];
        let mut line_survivors = 0u32;
        let mut line_leaders = 0u32;
        let mut line_col = 0i64;
        let mut line_adv = 0.0f64;
        let mut seg_adv = 0.0f32;
        let widest_before_line = max_row_extent;

        let is_pure_ascii = ascii_fast_ok && crate::text::is_pure_printable_ascii(line);
        if is_pure_ascii {
            let l = line.len();
            line_survivors = l as u32;
            line_leaders = l as u32;
            line_col = l as i64;
            line_adv = l as f64 * ascii_adv as f64;
            if fold_unit > 0 {
                seg_adv = seg_adv_table[l % fu];
            }
            let widest = ascii_line_max_x(l, nl_pos < bytes.len(), fu, seg_adv_table, ascii_adv);
            if widest > max_row_extent {
                max_row_extent = widest;
            }
        } else {
            for i in pos..nl_pos {
                let (r, synthetic_emoji) = match resolve_byte_char_collecting(
                    bytes,
                    i,
                    rctx,
                    &mut trailer_until,
                    &mut has_cluster,
                    &mut misses,
                ) {
                    Some(pair) => pair,
                    None => continue,
                };
                has_emoji |= synthetic_emoji || trie.is_emoji_glyph(r.glyph_id);
                line_leaders += 1;
                if r.glyph_id != 0 {
                    line_survivors += 1;
                }
                let x = if fold_unit > 0 {
                    seg_adv as f64
                } else {
                    line_adv
                };
                if x > max_row_extent {
                    max_row_extent = x;
                }
                let (advance, line_advance_addend) = tabs.advance(bytes[i], r.advance, line_adv);
                line_col += 1;
                line_adv += line_advance_addend;
                if fold_unit > 0 {
                    if line_col % fold_unit == 0 {
                        seg_adv = 0.0;
                    } else {
                        seg_adv += advance;
                    }
                }
            }
            if nl_pos < bytes.len() {
                let x = if fold_unit > 0 {
                    seg_adv as f64
                } else {
                    line_adv
                };
                if x > max_row_extent {
                    max_row_extent = x;
                }
            }
        }

        survivor_count += line_survivors;
        if continues_line && line_index == 0 {
            max_row_extent = widest_before_line;
        }
        if line_col as u32 > max_line_cols {
            max_line_cols = line_col as u32;
        }

        if nl_pos < bytes.len() {
            line_leaders += 1;
            leader_count += line_leaders;

            if line_index == 0 {
                first_seg_col = line_col;
            } else {
                completed_rows += rows_for_line(line_col, wrap_w, p.wrap_mode) as u32;
            }
            pos = nl_pos + 1;
            line_index += 1;
        } else {
            leader_count += line_leaders;
            last_seg_col = line_col;
            last_seg_line_adv = line_adv;
            last_seg_seg_adv = seg_adv;
            break;
        }
    }

    (
        ChunkPrepass {
            survivor_count,
            leader_count,
            max_row_extent,
            has_cluster,
            has_emoji,
            completed_rows,
            has_newline: true,
            delta_col: 0,
            delta_line_adv: 0.0,
            delta_seg_adv: 0.0,
            first_seg_col,
            last_seg_col,
            last_seg_line_adv,
            last_seg_seg_adv,
            max_line_cols,
        },
        misses,
    )
}

/// Evaluates Pass 1 across all chunks in parallel and aggregates per-item results.
pub(crate) fn pass1_prepass_chunks<T: LayoutTrie + ?Sized>(
    chunks: &[chunk::LayoutChunk<'_>],
    item_chunk_ranges: &[std::ops::Range<usize>],
    items: &[LayoutItem<'_>],
    trie: &T,
    bitmap_adv: f32,
    em_height_fu: u32,
) -> PrepassAggregate {
    let item_bytes: Vec<&[u8]> = items.iter().map(|it| it.bytes).collect();
    let file_params: Vec<glyph_scene_data::layout_types::ItemParams> =
        items.iter().map(|it| it.params).collect();
    pass1_over_chunks(
        chunks,
        item_chunk_ranges,
        &item_bytes,
        &file_params,
        trie,
        bitmap_adv,
        em_height_fu,
    )
}

/// Whether a chunk starts mid-line: an intra-line cut (`chunk.rs`).
#[inline]
fn chunk_continues_line(item_bytes: &[u8], byte_offset: usize) -> bool {
    byte_offset > 0 && item_bytes[byte_offset - 1] != b'\n'
}

fn build_global_seg_adv_table(
    file_params: &[glyph_scene_data::layout_types::ItemParams],
    advance_fu: u32,
    em_height_fu: u32,
) -> Vec<f32> {
    let max_fold_unit = file_params
        .iter()
        .map(|p| {
            if p.wrap_width > 0 {
                p.wrap_width as usize
            } else if p.has_page {
                p.page_cols as usize
            } else {
                0
            }
        })
        .max()
        .unwrap_or(0);

    let ascii_adv = fu_to_world(advance_fu as i32, em_height_fu);
    let mut table = Vec::with_capacity(max_fold_unit + 1);
    if max_fold_unit > 0 {
        let mut cur = 0.0f32;
        for _ in 0..=max_fold_unit {
            table.push(cur);
            cur += ascii_adv;
        }
    }
    table
}

/// 2-phase Pass 1 with lock-free Rayon miss collection, serial resolution into
/// `font_atlas` + `snapshot`, and selective Pass-1 re-run ONLY for chunks whose
/// resolved advance, survivor status, or emoji flag differed from prediction.
#[expect(
    clippy::too_many_arguments,
    reason = "internal 2-phase Pass 1 driver matching pass1_over_chunks"
)]
fn pass1_over_chunks_with_atlas(
    chunks: &[chunk::LayoutChunk<'_>],
    item_chunk_ranges: &[std::ops::Range<usize>],
    item_bytes: &[&[u8]],
    file_params: &[glyph_scene_data::layout_types::ItemParams],
    font_atlas: &mut glyph_font::FontAtlas,
    snapshot: &mut TrieSnapshot,
    bitmap_adv: f32,
    em_height_fu: u32,
) -> (PrepassAggregate, Pass1MissStats) {
    let global_seg_adv_table =
        build_global_seg_adv_table(file_params, snapshot.metrics.advance_fu, em_height_fu);

    let (mut chunk_prepasses, mut chunk_misses): (Vec<ChunkPrepass>, Vec<Vec<CollectedMiss>>) =
        chunks
            .par_iter()
            .map(|chunk| {
                pass1_prepass_chunk_bytes_collecting(
                    chunk.bytes,
                    &file_params[chunk.item_index],
                    snapshot,
                    bitmap_adv,
                    em_height_fu,
                    &global_seg_adv_table,
                    chunk_continues_line(item_bytes[chunk.item_index], chunk.byte_offset),
                )
            })
            .unzip();

    let mut stats = Pass1MissStats::default();
    let mut resolved_scalars: HashMap<u32, (i32, bool, bool)> = HashMap::new();
    let mut resolved_sequences: HashMap<u32, (i32, bool, bool)> = HashMap::new();

    // Normally runs 0 iterations (warm/ASCII) or 1 iteration (cold misses). Looping guarantees
    // that even if a failed sequence fell through to newly exposed unresolved scalars or shorter
    // sequences on a selective re-run, zero unresolved entries can reach Pass 2.
    let mut active_indices: Vec<usize> = (0..chunks.len()).collect();
    while active_indices
        .iter()
        .any(|&ci| !chunk_misses[ci].is_empty())
    {
        // Pre-decode all unseen colour-emoji misses in parallel via Rayon before the serial
        // FontAtlas / TrieSnapshot patch loop (cuts bulk emoji PNG + mip generation ~6–8×).
        if font_atlas.has_emoji_source() {
            let family = snapshot.family();
            let mut seen_batch: std::collections::HashSet<MissKey> =
                std::collections::HashSet::new();
            let mut key_buf = String::new();
            let mut key_ranges: Vec<std::ops::Range<usize>> = Vec::new();
            for &ci in &active_indices {
                for m in &chunk_misses[ci] {
                    if !seen_batch.insert(m.key) {
                        continue;
                    }
                    match m.key {
                        MissKey::Scalar(cp) => {
                            if !resolved_scalars.contains_key(&cp)
                                && font_atlas.would_route_scalar_to_emoji(family, cp)
                            {
                                if let Some(ch) = char::from_u32(cp) {
                                    let start = key_buf.len();
                                    key_buf.push(ch);
                                    key_ranges.push(start..key_buf.len());
                                }
                            }
                        }
                        MissKey::Sequence(seq_idx) => {
                            if !resolved_sequences.contains_key(&seq_idx) {
                                let start = key_buf.len();
                                for &cp in snapshot.sequence_cps(seq_idx) {
                                    if let Some(ch) = char::from_u32(cp) {
                                        key_buf.push(ch);
                                    }
                                }
                                if key_buf.len() > start {
                                    key_ranges.push(start..key_buf.len());
                                }
                            }
                        }
                    }
                }
            }
            if !key_ranges.is_empty() {
                let key_refs: Vec<&str> = key_ranges
                    .iter()
                    .map(|r| &key_buf[r.start..r.end])
                    .collect();
                font_atlas.predecode_emoji_keys(&key_refs);
            }
        }

        for &ci in &active_indices {
            for m in &chunk_misses[ci] {
                match m.key {
                    MissKey::Scalar(cp) => {
                        resolved_scalars.entry(cp).or_insert_with(|| {
                            stats.scalar_misses += 1;
                            let res = snapshot.resolve_and_patch_scalar(font_atlas, cp);
                            (res.advance_fu, res.glyph_id != 0, res.is_emoji)
                        });
                    }
                    MissKey::Sequence(seq_idx) => {
                        resolved_sequences.entry(seq_idx).or_insert_with(|| {
                            stats.sequence_misses += 1;
                            let res = snapshot.resolve_and_patch_sequence(font_atlas, seq_idx);
                            (res.advance_fu, res.glyph_id != 0, res.is_emoji)
                        });
                    }
                }
            }
        }

        // Identify only the chunks where any miss resolved differently from Pass 1's prediction
        // (advance, survivor status, or emoji flag).
        let dirty_chunks: Vec<usize> = active_indices
            .iter()
            .copied()
            .filter(|&ci| {
                chunk_misses[ci].iter().any(|m| {
                    let actual = match m.key {
                        MissKey::Scalar(cp) => resolved_scalars[&cp],
                        MissKey::Sequence(seq_idx) => resolved_sequences[&seq_idx],
                    };
                    actual
                        != (
                            m.predicted_advance_fu,
                            m.predicted_survivor,
                            m.predicted_emoji,
                        )
                })
            })
            .collect();

        for &ci in &active_indices {
            chunk_misses[ci].clear();
        }

        if dirty_chunks.is_empty() {
            break;
        }

        stats.chunks_rerun += dirty_chunks.len();
        let rerun_results: Vec<(usize, ChunkPrepass, Vec<CollectedMiss>)> = dirty_chunks
            .par_iter()
            .map(|&ci| {
                let chunk = &chunks[ci];
                let (pre, new_misses) = pass1_prepass_chunk_bytes_collecting(
                    chunk.bytes,
                    &file_params[chunk.item_index],
                    snapshot,
                    bitmap_adv,
                    em_height_fu,
                    &global_seg_adv_table,
                    chunk_continues_line(item_bytes[chunk.item_index], chunk.byte_offset),
                );
                (ci, pre, new_misses)
            })
            .collect();
        for (ci, pre, new_misses) in rerun_results {
            chunk_prepasses[ci] = pre;
            chunk_misses[ci] = new_misses;
        }
        active_indices = dirty_chunks;
    }

    let mut agg = aggregate_chunk_prepasses(
        &chunk_prepasses,
        item_chunk_ranges,
        chunks,
        file_params,
        snapshot,
        bitmap_adv,
        em_height_fu,
    );
    measure_continued_lines(
        &mut agg,
        chunks,
        item_bytes,
        file_params,
        snapshot,
        bitmap_adv,
        em_height_fu,
    );
    (agg, stats)
}

/// Pass 1 proper, shared by the inline path ([`pass1_prepass_chunks`]) and
/// the background prefetch ([`prefetch_hyper`]): the per-chunk walk in
/// parallel, the serial aggregation, then the continued lines measured.
pub(crate) fn pass1_over_chunks<T: LayoutTrie + ?Sized>(
    chunks: &[chunk::LayoutChunk<'_>],
    item_chunk_ranges: &[std::ops::Range<usize>],
    item_bytes: &[&[u8]],
    file_params: &[glyph_scene_data::layout_types::ItemParams],
    trie: &T,
    bitmap_adv: f32,
    em_height_fu: u32,
) -> PrepassAggregate {
    let global_seg_adv_table =
        build_global_seg_adv_table(file_params, trie.metrics().advance_fu, em_height_fu);

    let chunk_prepasses: Vec<ChunkPrepass> = chunks
        .par_iter()
        .map(|chunk| {
            pass1_prepass_chunk_bytes(
                chunk.bytes,
                &file_params[chunk.item_index],
                trie,
                bitmap_adv,
                em_height_fu,
                &global_seg_adv_table,
                chunk_continues_line(item_bytes[chunk.item_index], chunk.byte_offset),
            )
        })
        .collect();

    let mut agg = aggregate_chunk_prepasses(
        &chunk_prepasses,
        item_chunk_ranges,
        chunks,
        file_params,
        trie,
        bitmap_adv,
        em_height_fu,
    );
    measure_continued_lines(
        &mut agg,
        chunks,
        item_bytes,
        file_params,
        trie,
        bitmap_adv,
        em_height_fu,
    );
    agg
}

/// The segment advance a line has reached at the END of a chunk that holds
/// no newline — the seed of the chunk after it — computed as the fold
/// computes it: the running f32 sum of the advances since the segment's last
/// reset, in order. (Until 2026-10-09 this was `(col % fold_unit) * ascii_adv`,
/// a product that is neither that sum nor aware of non-ASCII advances: an ulp
/// of x for the next chunk's first partial segment, C15.)
///
/// The chunk spans columns `c0 .. c_end` of its line and enters with
/// `seg_in`. If a fold-unit boundary falls inside it, the sum restarts from 0
/// over its last `c_end % fold_unit` leaders; otherwise it continues from
/// `seg_in` over all of them. Either way only a TAIL of the chunk is walked:
/// it is found by counting leader bytes back from the end (a leader is any
/// byte that is not a continuation byte or an invalid lead — one per
/// record, trailers included), and resolved forward from the nearest ASCII
/// byte at or before it (or the chunk's start). No sequence or trailer span
/// crosses an ASCII byte (`chunk.rs`), so resolution from there agrees with
/// the walk of the whole chunk. Typical cost: one fold unit of bytes.
fn continued_segment_advance<T: LayoutTrie + ?Sized>(
    bytes: &[u8],
    c0: i64,
    c_end: i64,
    fold_unit: i64,
    seg_in: f32,
    rctx: ResolveCtx<'_, T>,
) -> f32 {
    if c_end % fold_unit == 0 {
        return 0.0;
    }
    let last_reset = c_end - c_end % fold_unit;
    let (tail, mut seg) = if last_reset > c0 {
        (c_end - last_reset, 0.0f32)
    } else {
        (c_end - c0, seg_in)
    };
    if tail == 0 {
        // A chunk with no leader carries its seed through unchanged. Not
        // reachable from the cut rule (a chunk after a cut starts at an
        // ASCII leader), but the walk below must never index past the end.
        return seg;
    }
    let mut tail_start = bytes.len();
    let mut found = 0i64;
    while found < tail {
        tail_start -= 1;
        if char_resolve::is_leader_byte(bytes[tail_start]) {
            found += 1;
        }
    }
    let mut from = tail_start;
    while from > 0 && bytes[from] >= 0x80 {
        from -= 1;
    }
    let mut trailer_until = 0usize;
    for pos in from..bytes.len() {
        if let Some(r) = char_resolve::resolve_byte_char(bytes, pos, rctx, &mut trailer_until) {
            if pos >= tail_start {
                seg += r.advance;
            }
        }
    }
    seg
}

/// The fold state `(col, line advance, segment advance)` at the end of a
/// chunk that holds no newline, entered with `state`: the serial walk, every
/// tab measured from the line's true cells. The aggregation's form for a
/// chunk whose tabs the per-chunk walk measured from its own start
/// (2026-10-11). The chunk starts at an ASCII byte (`chunk.rs`), so it
/// resolves as the walk of the whole item does.
fn walk_line_state<T: LayoutTrie + ?Sized>(
    bytes: &[u8],
    state: (i64, f64, f32),
    fold_unit: i64,
    rctx: ResolveCtx<'_, T>,
    tabs: TabStops,
) -> (i64, f64, f32) {
    let (mut col, mut line_adv, mut seg_adv) = state;
    let mut trailer_until = 0usize;
    for pos in 0..bytes.len() {
        let Some(r) = char_resolve::resolve_byte_char(bytes, pos, rctx, &mut trailer_until) else {
            continue;
        };
        debug_assert!(!r.is_newline, "walk_line_state walks one line");
        let (advance, line_advance_addend) = tabs.advance(bytes[pos], r.advance, line_adv);
        col += 1;
        line_adv += line_advance_addend;
        if fold_unit > 0 {
            if col % fold_unit == 0 {
                seg_adv = 0.0;
            } else {
                seg_adv += advance;
            }
        }
    }
    (col, line_adv, seg_adv)
}

pub(crate) fn aggregate_chunk_prepasses<T: LayoutTrie + ?Sized>(
    chunk_prepasses: &[ChunkPrepass],
    item_chunk_ranges: &[std::ops::Range<usize>],
    chunks: &[chunk::LayoutChunk<'_>],
    file_params: &[glyph_scene_data::layout_types::ItemParams],
    trie: &T,
    bitmap_adv: f32,
    em_height_fu: u32,
) -> PrepassAggregate {
    let total_chunks = chunks.len();
    let cell_advance = fu_to_world(trie.metrics().advance_fu as i32, em_height_fu);
    let mut prepasses = Vec::with_capacity(file_params.len());
    let mut chunk_slot_bases = Vec::with_capacity(total_chunks);
    let mut chunk_base_rows = Vec::with_capacity(total_chunks);
    let mut chunk_record_bases = Vec::with_capacity(total_chunks);
    let mut chunk_initial_cols = Vec::with_capacity(total_chunks);
    let mut chunk_initial_seg_advs = Vec::with_capacity(total_chunks);
    let mut chunk_initial_line_advs = Vec::with_capacity(total_chunks);
    let mut total_survivors = 0usize;

    for (item_idx, range) in item_chunk_ranges.iter().enumerate() {
        let p = &file_params[item_idx];
        let wrap_w = p.wrap_width as i64;
        let fold_unit = if p.wrap_width > 0 {
            p.wrap_width as i64
        } else if p.has_page {
            p.page_cols as i64
        } else {
            0
        };

        let mut item_survivor_count = 0u32;
        let mut item_leader_count = 0u32;
        let mut item_max_row_extent = 0.0f64;
        let mut item_has_cluster = false;
        let mut item_has_emoji = false;
        let mut item_max_line_cols = 0u32;

        let mut cur_base_row = 0i64;
        let mut cur_record_base = 0usize;
        let mut cur_col = 0i64;
        let mut cur_line_adv = 0.0f64;
        let mut cur_seg_adv = 0.0f32;

        for chunk_index in range.clone() {
            let cp = &chunk_prepasses[chunk_index];

            chunk_slot_bases.push(total_survivors as u32);
            chunk_base_rows.push(cur_base_row);
            chunk_record_bases.push(cur_record_base);
            chunk_initial_cols.push(cur_col);
            chunk_initial_seg_advs.push(cur_seg_adv);
            chunk_initial_line_advs.push(cur_line_adv);

            total_survivors += cp.survivor_count as usize;
            cur_record_base += cp.leader_count as usize;

            item_survivor_count += cp.survivor_count;
            item_leader_count += cp.leader_count;
            if cp.max_row_extent > item_max_row_extent {
                item_max_row_extent = cp.max_row_extent;
            }
            if cp.has_cluster {
                item_has_cluster = true;
            }
            item_has_emoji |= cp.has_emoji;
            // The widest line: the chunk's own lines, and the line it
            // continues at its true column (the inherited prefix added).
            item_max_line_cols = item_max_line_cols.max(cp.max_line_cols);
            let continued_total = if cp.has_newline {
                cur_col + cp.first_seg_col
            } else {
                cur_col + cp.delta_col
            };
            item_max_line_cols =
                item_max_line_cols.max(u32::try_from(continued_total).unwrap_or(u32::MAX));

            let tabs = TabStops::of(p, cell_advance);
            if !cp.has_newline
                && tabs.expands()
                && memchr::memchr(b'\t', chunks[chunk_index].bytes).is_some()
            {
                // A TAB'S ADVANCE DEPENDS ON THE LINE BEFORE IT (2026-10-11),
                // and the per-chunk walk measured this chunk's tabs from the
                // chunk's own start: its deltas are wrong whenever the line it
                // continues has not reached a stop. Walk it again from the
                // true state. Only a chunk inside one long line that holds a
                // tab under stops wider than a cell pays this.
                let (col, line_adv, seg_adv) = walk_line_state(
                    chunks[chunk_index].bytes,
                    (cur_col, cur_line_adv, cur_seg_adv),
                    fold_unit,
                    ResolveCtx {
                        trie,
                        bitmap_adv,
                        em_height_fu,
                        cluster: char_resolve::clusters(p),
                    },
                    tabs,
                );
                debug_assert_eq!(col, cur_col + cp.delta_col, "a tab moved a column");
                cur_col = col;
                cur_line_adv = line_adv;
                cur_seg_adv = seg_adv;
            } else if !cp.has_newline {
                let c0 = cur_col;
                cur_col += cp.delta_col;
                // f64 sums of f32 advances are exact at any realistic line
                // length, so the chunk's own sum added to the prefix is the
                // fold's serial sum.
                cur_line_adv += cp.delta_line_adv;
                if fold_unit > 0 {
                    // Only a later chunk of this item reads the seed.
                    if chunk_index + 1 < range.end {
                        cur_seg_adv = continued_segment_advance(
                            chunks[chunk_index].bytes,
                            c0,
                            cur_col,
                            fold_unit,
                            cur_seg_adv,
                            ResolveCtx {
                                trie,
                                bitmap_adv,
                                em_height_fu,
                                cluster: char_resolve::clusters(p),
                            },
                        );
                    }
                } else {
                    cur_seg_adv += cp.delta_seg_adv;
                }
            } else {
                let first_line_total = cur_col + cp.first_seg_col;
                cur_base_row += rows_for_line(first_line_total, wrap_w, p.wrap_mode);
                cur_base_row += cp.completed_rows as i64;

                cur_col = cp.last_seg_col;
                cur_line_adv = cp.last_seg_line_adv;
                cur_seg_adv = cp.last_seg_seg_adv;
            }
        }

        if cur_col > 0 {
            cur_base_row += rows_for_line(cur_col, wrap_w, p.wrap_mode);
        }

        prepasses.push(ItemPrepass {
            survivor_count: item_survivor_count,
            leader_count: item_leader_count,
            max_row_extent: item_max_row_extent,
            row_count: u32::try_from(cur_base_row).expect("item row count exceeds u32"),
            has_cluster: item_has_cluster,
            has_emoji: item_has_emoji,
            max_line_cols: item_max_line_cols,
        });
    }

    PrepassAggregate {
        prepasses,
        chunk_slot_bases,
        chunk_base_rows,
        chunk_record_bases,
        chunk_initial_cols,
        chunk_initial_seg_advs,
        chunk_initial_line_advs,
        total_survivors,
    }
}

/// Whether an item's page stride can reach any output: only a row-paged item
/// fans pages across x, only by `(y_page % pages_wide) * stride`, and that is
/// zero for every record unless some screen row reaches past the first page
/// and there is more than one page column. When it cannot, every emitter adds
/// `0 * stride` (an exact zero, the stride being finite) whatever
/// `max_row_extent` holds.
fn stride_reaches_output(p: &glyph_scene_data::layout_types::ItemParams, row_count: u32) -> bool {
    p.has_page
        && p.page_rows > 0
        && p.pages_wide > 1
        && row_count as i64 - 1 - p.scroll_rows as i64 >= p.page_rows as i64
}

/// The widest x of the first line of every chunk that CONTINUES a line,
/// measured with the seed the aggregation gave it, folded into its item's
/// `max_row_extent` — the part of the fold's scalar 7 the per-chunk walk
/// cannot see. Only for items whose stride reaches an output
/// ([`stride_reaches_output`]), since that is `max_row_extent`'s only
/// consumer; elsewhere it stays the widest x of the lines that start inside
/// a chunk. In parallel over the chunks; nothing runs for a corpus with no
/// intra-line cut.
fn measure_continued_lines<T: LayoutTrie + ?Sized>(
    agg: &mut PrepassAggregate,
    chunks: &[chunk::LayoutChunk<'_>],
    item_bytes: &[&[u8]],
    file_params: &[glyph_scene_data::layout_types::ItemParams],
    trie: &T,
    bitmap_adv: f32,
    em_height_fu: u32,
) {
    let wanted: Vec<usize> = (0..chunks.len())
        .filter(|&ci| {
            let c = &chunks[ci];
            chunk_continues_line(item_bytes[c.item_index], c.byte_offset)
                && stride_reaches_output(
                    &file_params[c.item_index],
                    agg.prepasses[c.item_index].row_count,
                )
        })
        .collect();
    if wanted.is_empty() {
        return;
    }
    let widest: Vec<(usize, f64)> = wanted
        .par_iter()
        .map(|&ci| {
            let c = &chunks[ci];
            let p = &file_params[c.item_index];
            let fold_unit = if p.wrap_width > 0 {
                p.wrap_width as i64
            } else if p.has_page {
                p.page_cols as i64
            } else {
                0
            };
            let cluster = char_resolve::clusters(p);
            let rctx = ResolveCtx {
                trie,
                bitmap_adv,
                em_height_fu,
                cluster,
            };
            let tabs = TabStops::of(
                p,
                fu_to_world(trie.metrics().advance_fu as i32, em_height_fu),
            );
            let mut col = agg.chunk_initial_cols[ci];
            let mut seg = agg.chunk_initial_seg_advs[ci];
            let mut line_adv = agg.chunk_initial_line_advs[ci];
            let mut widest = 0.0f64;
            let mut trailer_until = 0usize;
            for pos in 0..c.bytes.len() {
                let Some(r) =
                    char_resolve::resolve_byte_char(c.bytes, pos, rctx, &mut trailer_until)
                else {
                    continue;
                };
                // The fold's scalar 7: each leader's x before its advance,
                // the newline that closes the line included.
                let x = if fold_unit > 0 { seg as f64 } else { line_adv };
                if x > widest {
                    widest = x;
                }
                if r.is_newline {
                    break;
                }
                let (advance, line_advance_addend) =
                    tabs.advance(c.bytes[pos], r.advance, line_adv);
                col += 1;
                line_adv += line_advance_addend;
                if fold_unit > 0 {
                    if col % fold_unit == 0 {
                        seg = 0.0;
                    } else {
                        seg += advance;
                    }
                }
            }
            (c.item_index, widest)
        })
        .collect();
    for (item, w) in widest {
        if w > agg.prepasses[item].max_row_extent {
            agg.prepasses[item].max_row_extent = w;
        }
    }
}

/// Computes Pass 1 chunk prepasses ahead of time during repository prefetching.
pub fn prefetch_hyper(
    files: &[glyph_scene_data::layout_types::RepoFile],
    file_params: &[glyph_scene_data::layout_types::ItemParams],
) -> PrefetchedHyperData {
    let trie = crate::default_trie();
    prefetch_hyper_with_trie(files, file_params, trie.as_ref())
}

/// Computes Pass 1 chunk prepasses against an explicit [`LayoutTrie`] (such as `&TrieSnapshot`).
pub fn prefetch_hyper_with_trie<T: LayoutTrie + ?Sized>(
    files: &[glyph_scene_data::layout_types::RepoFile],
    file_params: &[glyph_scene_data::layout_types::ItemParams],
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
    let slot_bases: Vec<u32> = item_chunk_ranges
        .iter()
        .map(|r| agg.chunk_slot_bases[r.start])
        .collect();
    let mut slots = vec![<E::Slot as bytemuck::Zeroable>::zeroed(); agg.total_survivors.max(1)];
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
        trie,
        bitmap_adv,
        em_height_fu,
    };
    let (out, _pairs) = inputs.run::<E>(slots.as_mut_ptr() as usize);
    slots.truncate(agg.total_survivors);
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
    let params: Vec<glyph_scene_data::layout_types::ItemParams> =
        items.iter().map(|it| it.params).collect();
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

mod rederive;
pub use rederive::{rederive_item_records, resolve_spans_to_slot_colors};

#[cfg(test)]
mod tests {
    use super::*;
    use glyph_field_derived::DerivedSlot;
    use glyph_scene_data::layout_types::{ItemParams, Paint};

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
            let (out, pairs) =
                pass2_device::emit_windows::<E, _>(&inputs, &windows, total, &mut sink);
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
                let (slots, out, pairs) = emit::emit_host_blocks::<pass2_device::DerivedEmit, _>(
                    &inputs,
                    total,
                    block_slots,
                );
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
                assert!(words == ref_words, "block_slots {block_slots}: the blocks' words differ from the contiguous emission");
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
        let flat_updated_colors: Vec<u32> =
            arena_flat.instances().iter().map(|s| s.color).collect();
        assert_eq!(flat_updated_colors, spanned_colors);
    }

    /// The direct Derived emission (Pass 2 writing 20 B `DerivedSlot`s with
    /// final `line_idx` from Pass 1's row counts) must agree slot for slot
    /// with the host path it replaced: 48 B records transcoded afterwards.
    /// Covers unfolded, WrapBack and WrapDown folds, a wrap-heavy line, an
    /// empty item, and an emoji (non-ASCII) item.
    #[test]
    fn derived_direct_emission_matches_host_transcode() {
        use crate::fold::WrapMode;
        use bytemuck::Zeroable;
        use glyph_scene_data::layout_types::{ItemParams, Paint};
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
            let content = format!("let variable_{line_index} = compute_value_{line_index}(foo, bar, baz); // comment\n");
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
        let mut direct: Vec<glyph_field_derived::DerivedSlot> =
            vec![bytemuck::Zeroable::zeroed(); slots_acc as usize];
        let reference = {
            let r = crate::hyper_oracle::reference_item(bytes, &items[0].params, &trie);
            let mut arena = glyph_scene_data::layout_types::GlyphArena::new();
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
        use glyph_scene_data::layout_types::{
            GlyphArena, LayoutGlyphs, LayoutItem, DEFAULT_COLOR_PACKED,
        };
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
        use glyph_scene_data::layout_types::{GlyphArena, LayoutItem, DEFAULT_COLOR_PACKED};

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
        let expected =
            crate::hyper_oracle::reference_item(big_ascii.as_bytes(), &params, &snapshot);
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
        use glyph_scene_data::layout_types::{GlyphArena, LayoutItem, DEFAULT_COLOR_PACKED};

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
            let want_survivors: Vec<_> =
                want.records.iter().filter(|r| r.glyph_id() != 0).collect();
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
        use glyph_scene_data::layout_types::{GlyphArena, LayoutItem, DEFAULT_COLOR_PACKED};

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
        let _ =
            crate::repo::tile_views(&mut views_cousine, &pages, &ends, params.line_height as f32);
        assert_ne!(
            views_live[1].offset[0].to_bits(),
            views_cousine[1].offset[0].to_bits(),
            "tile_views_with_metrics must reflect live font cell width"
        );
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
    fn warm_trie_snapshot_incurs_zero_pass1_misses_and_reruns() {
        let emoji = std::sync::Arc::new(
            glyph_text::SparseEmojiSource::open_default().expect("open emoji-sheet.bin"),
        );
        let fonts_dir = glyph_text::repo_assets_dir().join("fonts");
        let (mut atlas, family) = glyph_font::FontChainBuilder::new()
            .fonts_dir(&fonts_dir)
            .emoji_source(
                std::sync::Arc::clone(&emoji) as std::sync::Arc<dyn glyph_font::EmojiSource>
            )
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
}
