//! 2-phase Pass 1 miss-collection and live `FontAtlas` / `TrieSnapshot` barrier.

use rayon::prelude::*;
use std::collections::{HashMap, HashSet};

use super::char_resolve::{resolve_byte_char_collecting, CollectedMiss};
use super::pass1::{
    ascii_line_max_x, build_global_seg_adv_table, chunk_continues_line, LineWalkState, Pass1Batch,
    Pass1ChunkConfig, PrepassAggregate,
};
use super::pass1_aggregate::{aggregate_chunk_prepasses, measure_continued_lines};
use super::types::ChunkPrepass;
use crate::fold::rows_for_line;
use glyph_scene_data::layout_types::ItemParams;
use glyph_text::{LayoutTrie, MissKey, TrieSnapshot};

/// Counters from the 2-phase Pass-1 miss-collection barrier in
/// [`super::HyperLayout::run_with_atlas`] and [`super::layout_hyper_with_font`].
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

/// Resolved glyph attributes returned by `TrieSnapshot` for one scalar or
/// sequence miss, compared against Pass 1's prediction to decide chunk re-runs.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ResolvedMiss {
    advance_fu: i32,
    is_survivor: bool,
    is_emoji: bool,
}

impl ResolvedMiss {
    #[inline]
    fn matches_prediction(self, m: &CollectedMiss) -> bool {
        (self.advance_fu, self.is_survivor, self.is_emoji)
            == (
                m.predicted_advance_fu,
                m.predicted_survivor,
                m.predicted_emoji,
            )
    }
}

/// Deduplicated state for the serial miss-resolution barrier between lock-free
/// Pass 1 chunk walks.
#[derive(Default)]
struct MissBarrierState {
    stats: Pass1MissStats,
    resolved_scalars: HashMap<u32, ResolvedMiss>,
    resolved_sequences: HashMap<u32, ResolvedMiss>,
}

impl MissBarrierState {
    /// Pre-decode all unseen colour-emoji misses in parallel via Rayon before the
    /// serial `FontAtlas` / `TrieSnapshot` patch loop (cuts bulk emoji PNG + mip
    /// generation ~6–8×).
    fn predecode_emoji_batch(
        &self,
        active_indices: &[usize],
        chunk_misses: &[Vec<CollectedMiss>],
        font_atlas: &mut glyph_font::FontAtlas,
        snapshot: &TrieSnapshot,
    ) {
        if !font_atlas.has_emoji_source() {
            return;
        }
        let family = snapshot.family();
        let mut seen_batch: HashSet<MissKey> = HashSet::new();
        let mut key_buf = String::new();
        let mut key_ranges: Vec<std::ops::Range<usize>> = Vec::new();
        for &ci in active_indices {
            for m in &chunk_misses[ci] {
                if !seen_batch.insert(m.key) {
                    continue;
                }
                match m.key {
                    MissKey::Scalar(cp) => {
                        if !self.resolved_scalars.contains_key(&cp)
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
                        if !self.resolved_sequences.contains_key(&seq_idx) {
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

    fn resolve_batch(
        &mut self,
        active_indices: &[usize],
        chunk_misses: &[Vec<CollectedMiss>],
        font_atlas: &mut glyph_font::FontAtlas,
        snapshot: &mut TrieSnapshot,
    ) {
        for &ci in active_indices {
            for m in &chunk_misses[ci] {
                match m.key {
                    MissKey::Scalar(cp) => {
                        self.resolved_scalars.entry(cp).or_insert_with(|| {
                            self.stats.scalar_misses += 1;
                            let res = snapshot.resolve_and_patch_scalar(font_atlas, cp);
                            ResolvedMiss {
                                advance_fu: res.advance_fu,
                                is_survivor: res.glyph_id != 0,
                                is_emoji: res.is_emoji,
                            }
                        });
                    }
                    MissKey::Sequence(seq_idx) => {
                        self.resolved_sequences.entry(seq_idx).or_insert_with(|| {
                            self.stats.sequence_misses += 1;
                            let res = snapshot.resolve_and_patch_sequence(font_atlas, seq_idx);
                            ResolvedMiss {
                                advance_fu: res.advance_fu,
                                is_survivor: res.glyph_id != 0,
                                is_emoji: res.is_emoji,
                            }
                        });
                    }
                }
            }
        }
    }

    /// Identify only the chunks where any miss resolved differently from Pass 1's
    /// prediction (advance, survivor status, or emoji flag).
    fn dirty_chunks(
        &self,
        active_indices: &[usize],
        chunk_misses: &[Vec<CollectedMiss>],
    ) -> Vec<usize> {
        active_indices
            .iter()
            .copied()
            .filter(|&ci| {
                chunk_misses[ci].iter().any(|m| {
                    let actual = match m.key {
                        MissKey::Scalar(cp) => self.resolved_scalars[&cp],
                        MissKey::Sequence(seq_idx) => self.resolved_sequences[&seq_idx],
                    };
                    !actual.matches_prediction(m)
                })
            })
            .collect()
    }
}

/// Lock-free Pass-1 chunk walk that collects unresolved scalar/sequence misses
/// into a chunk-local `Vec<CollectedMiss>` (zero allocation on pure-ASCII / warm chunks).
#[inline(never)]
fn pass1_prepass_chunk_bytes_collecting<T: LayoutTrie + ?Sized>(
    bytes: &[u8],
    p: &ItemParams,
    trie: &T,
    bitmap_adv: f32,
    em_height_fu: u32,
    global_seg_adv_table: &[f32],
    continues_line: bool,
) -> (ChunkPrepass, Vec<CollectedMiss>) {
    let cfg = Pass1ChunkConfig::new(
        p,
        trie,
        bitmap_adv,
        em_height_fu,
        global_seg_adv_table,
        continues_line,
    );
    let fu = cfg.fold_unit as usize;

    let mut survivor_count = 0u32;
    let mut leader_count = 0u32;
    let mut max_row_extent = 0.0f64;
    let mut trailer_until = 0usize;
    let mut has_cluster = false;
    let mut has_emoji = false;
    let mut misses: Vec<CollectedMiss> = Vec::new();

    let has_newline = memchr::memchr(b'\n', bytes).is_some();

    if !has_newline {
        let mut state = LineWalkState::default();

        let is_pure_ascii = cfg.ascii_fast_ok && crate::text::is_pure_printable_ascii(bytes);
        if is_pure_ascii {
            let l = bytes.len();
            survivor_count = l as u32;
            leader_count = l as u32;
            state.col = l as i64;
            state.line_adv = l as f64 * cfg.ascii_adv as f64;
            if cfg.fold_unit > 0 {
                state.seg_adv = cfg.seg_adv_table[l % fu];
            }
            let widest = ascii_line_max_x(l, false, fu, cfg.seg_adv_table, cfg.ascii_adv);
            if widest > max_row_extent {
                max_row_extent = widest;
            }
        } else {
            for i in 0..bytes.len() {
                let (r, synthetic_emoji) = match resolve_byte_char_collecting(
                    bytes,
                    i,
                    cfg.rctx,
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
                let x = state.x(cfg.fold_unit);
                if x > max_row_extent {
                    max_row_extent = x;
                }
                state.advance_leader(bytes[i], r.advance, cfg.fold_unit, cfg.tabs);
            }
        }
        return (
            ChunkPrepass {
                survivor_count,
                leader_count,
                max_row_extent: if cfg.continues_line {
                    0.0
                } else {
                    max_row_extent
                },
                has_cluster,
                has_emoji,
                completed_rows: 0,
                has_newline: false,
                delta_col: state.col,
                delta_line_adv: state.line_adv,
                delta_seg_adv: state.seg_adv,
                first_seg_col: 0,
                last_seg_col: 0,
                last_seg_line_adv: 0.0,
                last_seg_seg_adv: 0.0,
                max_line_cols: state.col as u32,
            },
            misses,
        );
    }

    let mut pos = 0usize;
    let mut line_index = 0usize;
    let mut completed_rows = 0u32;
    let mut first_seg_col = 0i64;
    let mut last_seg = LineWalkState::default();
    let mut max_line_cols = 0u32;

    while pos < bytes.len() {
        let nl_pos = match memchr::memchr(b'\n', &bytes[pos..]) {
            Some(offset) => pos + offset,
            None => bytes.len(),
        };
        let line = &bytes[pos..nl_pos];
        let mut line_survivors = 0u32;
        let mut line_leaders = 0u32;
        let mut state = LineWalkState::default();
        let widest_before_line = max_row_extent;

        let is_pure_ascii = cfg.ascii_fast_ok && crate::text::is_pure_printable_ascii(line);
        if is_pure_ascii {
            let l = line.len();
            line_survivors = l as u32;
            line_leaders = l as u32;
            state.col = l as i64;
            state.line_adv = l as f64 * cfg.ascii_adv as f64;
            if cfg.fold_unit > 0 {
                state.seg_adv = cfg.seg_adv_table[l % fu];
            }
            let widest = ascii_line_max_x(
                l,
                nl_pos < bytes.len(),
                fu,
                cfg.seg_adv_table,
                cfg.ascii_adv,
            );
            if widest > max_row_extent {
                max_row_extent = widest;
            }
        } else {
            for i in pos..nl_pos {
                let (r, synthetic_emoji) = match resolve_byte_char_collecting(
                    bytes,
                    i,
                    cfg.rctx,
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
                let x = state.x(cfg.fold_unit);
                if x > max_row_extent {
                    max_row_extent = x;
                }
                state.advance_leader(bytes[i], r.advance, cfg.fold_unit, cfg.tabs);
            }
            if nl_pos < bytes.len() {
                let x = state.x(cfg.fold_unit);
                if x > max_row_extent {
                    max_row_extent = x;
                }
            }
        }

        survivor_count += line_survivors;
        if cfg.continues_line && line_index == 0 {
            max_row_extent = widest_before_line;
        }
        if state.col as u32 > max_line_cols {
            max_line_cols = state.col as u32;
        }

        if nl_pos < bytes.len() {
            line_leaders += 1;
            leader_count += line_leaders;

            if line_index == 0 {
                first_seg_col = state.col;
            } else {
                completed_rows += rows_for_line(state.col, cfg.wrap_w, cfg.wrap_mode) as u32;
            }
            pos = nl_pos + 1;
            line_index += 1;
        } else {
            leader_count += line_leaders;
            last_seg = state;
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
            last_seg_col: last_seg.col,
            last_seg_line_adv: last_seg.line_adv,
            last_seg_seg_adv: last_seg.seg_adv,
            max_line_cols,
        },
        misses,
    )
}

/// 2-phase Pass 1 with lock-free Rayon miss collection, serial resolution into
/// `font_atlas` + `snapshot`, and selective Pass-1 re-run ONLY for chunks whose
/// resolved advance, survivor status, or emoji flag differed from prediction.
pub(super) fn pass1_over_chunks_with_atlas(
    batch: &Pass1Batch<'_, '_>,
    font_atlas: &mut glyph_font::FontAtlas,
    snapshot: &mut TrieSnapshot,
) -> (PrepassAggregate, Pass1MissStats) {
    let global_seg_adv_table = build_global_seg_adv_table(
        batch.file_params,
        snapshot.metrics.advance_fu,
        batch.em_height_fu,
    );

    let (mut chunk_prepasses, mut chunk_misses): (Vec<ChunkPrepass>, Vec<Vec<CollectedMiss>>) =
        batch
            .chunks
            .par_iter()
            .map(|chunk| {
                pass1_prepass_chunk_bytes_collecting(
                    chunk.bytes,
                    &batch.file_params[chunk.item_index],
                    snapshot,
                    batch.bitmap_adv,
                    batch.em_height_fu,
                    &global_seg_adv_table,
                    chunk_continues_line(batch.item_bytes[chunk.item_index], chunk.byte_offset),
                )
            })
            .unzip();

    let mut barrier = MissBarrierState::default();

    // Normally runs 0 iterations (warm/ASCII) or 1 iteration (cold misses). Looping guarantees
    // that even if a failed sequence fell through to newly exposed unresolved scalars or shorter
    // sequences on a selective re-run, zero unresolved entries can reach Pass 2.
    let mut active_indices: Vec<usize> = (0..batch.chunks.len()).collect();
    while active_indices
        .iter()
        .any(|&ci| !chunk_misses[ci].is_empty())
    {
        barrier.predecode_emoji_batch(&active_indices, &chunk_misses, font_atlas, snapshot);
        barrier.resolve_batch(&active_indices, &chunk_misses, font_atlas, snapshot);
        let dirty_chunks = barrier.dirty_chunks(&active_indices, &chunk_misses);

        for &ci in &active_indices {
            chunk_misses[ci].clear();
        }

        if dirty_chunks.is_empty() {
            break;
        }

        barrier.stats.chunks_rerun += dirty_chunks.len();
        let rerun_results: Vec<(usize, ChunkPrepass, Vec<CollectedMiss>)> = dirty_chunks
            .par_iter()
            .map(|&ci| {
                let chunk = &batch.chunks[ci];
                let (pre, new_misses) = pass1_prepass_chunk_bytes_collecting(
                    chunk.bytes,
                    &batch.file_params[chunk.item_index],
                    snapshot,
                    batch.bitmap_adv,
                    batch.em_height_fu,
                    &global_seg_adv_table,
                    chunk_continues_line(batch.item_bytes[chunk.item_index], chunk.byte_offset),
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
        batch.item_chunk_ranges,
        batch.chunks,
        batch.file_params,
        snapshot,
        batch.bitmap_adv,
        batch.em_height_fu,
    );
    measure_continued_lines(&mut agg, batch, snapshot);
    (agg, barrier.stats)
}
