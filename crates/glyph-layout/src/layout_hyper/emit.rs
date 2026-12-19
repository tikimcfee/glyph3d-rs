//! Where Pass 2's emitted slots land: directly into the Derived field's
//! pre-allocated [`HostSlots`] blocks in one Rayon pass ([`emit_host_blocks_with_opts`]),
//! with zero window barriers, zero 64 MiB intermediate scratch buffer, and zero
//! whole-stream memcpy. Chunks that straddle a `block_slots` boundary (~0.5% of
//! chunks at 262,144 slots/block) emit to a small chunk-local `MaybeUninit`
//! scratch and scatter across their spanned blocks.

use rayon::prelude::*;

use super::pass2_device::{
    emoji_tint_pairs, layout_pass2_chunk, layout_pass2_device, pass2_merge, ChunkPass2Output,
    SlotEmit,
};
use super::types::{ItemPrepass, Pass2DeviceOutput};
use glyph_field::HostSlots;
use glyph_scene_data::layout_types::LayoutItem;
use glyph_text::LayoutTrie;

/// The per-run inputs every emission shares.
pub(crate) struct EmitInputs<'a, 'b, T: LayoutTrie + ?Sized> {
    pub items: &'a [LayoutItem<'b>],
    pub chunks: &'a [super::chunk::LayoutChunk<'b>],
    pub item_chunk_ranges: &'a [std::ops::Range<usize>],
    pub prepasses: &'a [ItemPrepass],
    pub slot_bases: &'a [u32],
    pub chunk_slot_bases: &'a [u32],
    pub chunk_base_rows: &'a [i64],
    pub chunk_record_bases: &'a [usize],
    pub chunk_initial_cols: &'a [i64],
    pub chunk_initial_seg_advs: &'a [f32],
    pub chunk_initial_line_advs: &'a [f64],
    pub trie: &'a T,
    pub bitmap_adv: f32,
    pub em_height_fu: u32,
}

impl<T: LayoutTrie + ?Sized> EmitInputs<'_, '_, T> {
    /// Pass 2 into `dest_addr` (any writable memory sized for the total
    /// survivors of `E::Slot` — a contiguous host buffer for oracle/tests).
    pub(crate) fn run<E: SlotEmit>(&self, dest_addr: usize) -> (Pass2DeviceOutput, Vec<Vec<u32>>) {
        let sp_pass2 = tracing::info_span!("hyper.pass2").entered();
        let out = layout_pass2_device::<E, T>(self, dest_addr);
        drop(sp_pass2);
        let sp_tints = tracing::info_span!("hyper.emoji_tints").entered();
        let pairs = emoji_tint_pairs::<E>(dest_addr, &out);
        drop(sp_tints);
        (out, pairs)
    }
}

/// Pass 2 directly into host blocks of `block_slots` slots, always collecting
/// per-item emoji tint pairs (test/default wrapper over [`emit_host_blocks_with_opts`]).
#[cfg(test)]
pub(crate) fn emit_host_blocks<E: SlotEmit, T: LayoutTrie + ?Sized>(
    inputs: &EmitInputs<'_, '_, T>,
    total_survivors: usize,
    block_slots: usize,
) -> (HostSlots, Pass2DeviceOutput, Vec<Vec<u32>>) {
    emit_host_blocks_with_opts::<E, T>(inputs, total_survivors, block_slots, true)
}

/// Pass 2 directly into pre-allocated [`HostSlots`] blocks of `block_slots`
/// slots in a single Rayon pass.
///
/// - Non-straddling chunks write directly into their destination block's
///   `Arc<[u32]>` storage with zero scratch allocation and zero copy.
/// - Block-boundary-straddling chunks emit to a chunk-local `MaybeUninit`
///   buffer and scatter into `start_block..=end_block`.
/// - Because [`HostSlots`] is normal cached host RAM (not write-combined GPU
///   staging), emoji tint pairs are read directly from the final blocks when
///   `collect_emoji_tints` is `true` and skipped completely when `false`.
///
/// Bit-for-bit identical to contiguous emission
/// (`tests::host_blocks_match_the_contiguous_emission`).
pub(crate) fn emit_host_blocks_with_opts<E: SlotEmit, T: LayoutTrie + ?Sized>(
    inputs: &EmitInputs<'_, '_, T>,
    total_survivors: usize,
    block_slots: usize,
    collect_emoji_tints: bool,
) -> (HostSlots, Pass2DeviceOutput, Vec<Vec<u32>>) {
    let slot_bytes = std::mem::size_of::<E::Slot>();
    assert!(
        slot_bytes.is_multiple_of(4) && std::mem::align_of::<E::Slot>() <= 4,
        "host blocks are u32 words: the slot must be whole words, aligned to at most 4"
    );
    let mut slots = HostSlots::zeroed(total_survivors, block_slots, slot_bytes / 4);
    let block_count = slots.blocks().len();
    let sp = tracing::info_span!("hyper.pass2.blocks", blocks = block_count).entered();

    let n_chunks = inputs.chunks.len();
    let lut = crate::scene_data::srgb_to_linear_table();

    let results: Vec<ChunkPass2Output> = {
        let mut blocks = slots.block_words_mut();
        let block_ptrs: Vec<usize> = blocks.iter_mut().map(|b| b.as_mut_ptr() as usize).collect();

        (0..n_chunks)
            .into_par_iter()
            .map(|c| {
                let start = inputs.chunk_slot_bases[c] as usize;
                let end = if c + 1 < n_chunks {
                    inputs.chunk_slot_bases[c + 1] as usize
                } else {
                    total_survivors
                };
                let count = end - start;
                if count == 0 {
                    // Chunk emits 0 slots (`out_ptr` is never dereferenced).
                    let dummy_addr = block_ptrs[0].wrapping_sub(start * slot_bytes);
                    return layout_pass2_chunk::<E, T>(inputs, c, dummy_addr, lut);
                }
                let start_blk = start / block_slots;
                let end_blk = (end - 1) / block_slots;
                if start_blk == end_blk {
                    // Fast path (99%+ of chunks): entire chunk lands in one HostSlots block.
                    // Each chunk owns a strictly disjoint `[start..end)` range from Pass 1,
                    // so concurrent writes into the same block never alias.
                    let offset_in_blk = start - start_blk * block_slots;
                    let dest_addr = block_ptrs[start_blk]
                        .wrapping_add(offset_in_blk * slot_bytes)
                        .wrapping_sub(start * slot_bytes);
                    let out = layout_pass2_chunk::<E, T>(inputs, c, dest_addr, lut);
                    debug_assert_eq!(out.slot_count as usize, count);
                    out
                } else {
                    // Boundary-straddling chunk: emit to a small chunk-local buffer and scatter
                    // into `start_blk..=end_blk`.
                    let mut scratch: Vec<std::mem::MaybeUninit<E::Slot>> =
                        Vec::with_capacity(count);
                    let scratch_addr = scratch.as_mut_ptr() as usize;
                    let out = layout_pass2_chunk::<E, T>(
                        inputs,
                        c,
                        scratch_addr.wrapping_sub(start * slot_bytes),
                        lut,
                    );
                    assert_eq!(
                        out.slot_count as usize, count,
                        "chunk {c} emitted {} of its {count} slots",
                        out.slot_count
                    );
                    for (blk_idx, &blk_ptr) in block_ptrs
                        .iter()
                        .enumerate()
                        .take(end_blk + 1)
                        .skip(start_blk)
                    {
                        let blk_start = blk_idx * block_slots;
                        let lo = start.max(blk_start);
                        let hi = end.min(blk_start + block_slots);
                        let n_slots = hi - lo;
                        let src_off = (lo - start) * slot_bytes;
                        let dst_off = (lo - blk_start) * slot_bytes;
                        // SAFETY: `scratch` holds exactly `count` initialized slots (asserted
                        // above), chunk `c` uniquely owns global slot range `[start..end)`,
                        // and `lo..hi` lies within block `blk_idx`'s allocated capacity.
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                (scratch_addr + src_off) as *const u8,
                                (blk_ptr + dst_off) as *mut u8,
                                n_slots * slot_bytes,
                            );
                        }
                    }
                    out
                }
            })
            .collect()
    };

    let pass2 = pass2_merge::<E, T>(inputs, &results);
    let pairs = if collect_emoji_tints && pass2.file_tints.iter().any(|t| t.has_emoji) {
        let sp_tints = tracing::info_span!("hyper.emoji_tints").entered();
        let p = emoji_tint_pairs_from_host_blocks::<E>(&slots, &pass2);
        drop(sp_tints);
        p
    } else {
        vec![Vec::new(); inputs.items.len()]
    };
    drop(sp);
    (slots, pass2, pairs)
}

/// Read `(glyph_id, color)` tint pairs for emoji-bearing items directly from
/// cached [`HostSlots`] blocks.
fn emoji_tint_pairs_from_host_blocks<E: SlotEmit>(
    slots: &HostSlots,
    out: &Pass2DeviceOutput,
) -> Vec<Vec<u32>> {
    let block_slots = slots.block_slots();
    let slot_words = slots.slot_words();
    let blocks = slots.blocks();
    out.placements
        .par_iter()
        .zip(out.file_tints.par_iter())
        .map(|(pl, t)| {
            if !t.has_emoji || pl.slot_count == 0 {
                return Vec::new();
            }
            let start = pl.slot_base as usize;
            let end = start + pl.slot_count as usize;
            let mut pairs = Vec::with_capacity(pl.slot_count as usize * 2);
            let first_blk = start / block_slots;
            let last_blk = (end - 1) / block_slots;
            for (blk_idx, block) in blocks.iter().enumerate().take(last_blk + 1).skip(first_blk) {
                let blk_start = blk_idx * block_slots;
                let lo = start.max(blk_start) - blk_start;
                let hi = end.min(blk_start + block_slots) - blk_start;
                let words = &block[lo * slot_words..hi * slot_words];
                // SAFETY: `E::Slot` has size `slot_words * 4` and alignment `<= 4` (asserted in
                // `emit_host_blocks_with_opts`), and Pass 2 initialized all `hi - lo` slots.
                let slice = unsafe {
                    std::slice::from_raw_parts(words.as_ptr() as *const E::Slot, hi - lo)
                };
                for s in slice {
                    pairs.extend_from_slice(&E::tint_pair(s));
                }
            }
            pairs
        })
        .collect()
}
