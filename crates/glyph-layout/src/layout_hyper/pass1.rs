//! Pass 1 parallel per-chunk prepass and fold-walk state for [`super::HyperLayout`].

use rayon::prelude::*;

use super::char_resolve::{self, resolve_byte_char_cluster, ResolveCtx};
use super::chunk;
use super::pass1_aggregate::{aggregate_chunk_prepasses, measure_continued_lines};
use super::tab_stop::TabStops;
use super::types::{ChunkPrepass, ItemPrepass};
use crate::fold::{rows_for_line, WrapMode};
use crate::text::fu_to_world;
use glyph_scene_data::layout_types::{ItemParams, LayoutItem};
use glyph_text::LayoutTrie;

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

/// Fold-walk carrier state `(col, line_adv, seg_adv)` for a single line or
/// intra-line continuation.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct LineWalkState {
    pub col: i64,
    pub line_adv: f64,
    pub seg_adv: f32,
}

impl LineWalkState {
    /// The fold's scalar 7: the current leader's item-relative x BEFORE its
    /// advance is added.
    #[inline(always)]
    pub(super) fn x(self, fold_unit: i64) -> f64 {
        if fold_unit > 0 {
            self.seg_adv as f64
        } else {
            self.line_adv
        }
    }

    /// Advance the fold state across one resolved leader byte.
    #[inline(always)]
    pub(super) fn advance_leader(
        &mut self,
        byte: u8,
        raw_advance: f32,
        fold_unit: i64,
        tabs: TabStops,
    ) {
        let (advance, line_advance_addend) = tabs.advance(byte, raw_advance, self.line_adv);
        self.col += 1;
        self.line_adv += line_advance_addend;
        if fold_unit > 0 {
            if self.col % fold_unit == 0 {
                self.seg_adv = 0.0;
            } else {
                self.seg_adv += advance;
            }
        }
    }
}

/// Per-chunk immutable Pass 1 configuration shared by the non-collecting and
/// miss-collecting chunk walkers.
pub(super) struct Pass1ChunkConfig<'a, T: LayoutTrie + ?Sized> {
    pub fold_unit: i64,
    pub wrap_w: i64,
    pub wrap_mode: WrapMode,
    pub rctx: ResolveCtx<'a, T>,
    pub ascii_adv: f32,
    pub ascii_fast_ok: bool,
    pub tabs: TabStops,
    pub seg_adv_table: &'a [f32],
    pub continues_line: bool,
}

impl<'a, T: LayoutTrie + ?Sized> Pass1ChunkConfig<'a, T> {
    #[inline]
    pub(super) fn new(
        p: &ItemParams,
        trie: &'a T,
        bitmap_adv: f32,
        em_height_fu: u32,
        global_seg_adv_table: &'a [f32],
        continues_line: bool,
    ) -> Self {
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
        let ascii_adv = fu_to_world(trie.metrics().advance_fu as i32, em_height_fu);
        let ascii_fast_ok = trie.ascii_fast_path_valid();
        // A continuing chunk's tabs are measured here from the CHUNK's start —
        // placeholders like the rest of its first line's x; the aggregation
        // walks such a chunk again from the true state (`walk_line_state`).
        let tabs = TabStops::of(p, ascii_adv);
        let fu = fold_unit as usize;
        let seg_adv_table: &'a [f32] = if fu > 0 && fu < global_seg_adv_table.len() {
            &global_seg_adv_table[..=fu]
        } else {
            &[]
        };
        Self {
            fold_unit,
            wrap_w: p.wrap_width as i64,
            wrap_mode: p.wrap_mode,
            rctx,
            ascii_adv,
            ascii_fast_ok,
            tabs,
            seg_adv_table,
            continues_line,
        }
    }
}

/// Shared Pass 1 batch inputs passed across parallel chunk drivers and
/// aggregation helpers.
pub(super) struct Pass1Batch<'a, 'b> {
    pub chunks: &'a [chunk::LayoutChunk<'b>],
    pub item_chunk_ranges: &'a [std::ops::Range<usize>],
    pub item_bytes: &'a [&'b [u8]],
    pub file_params: &'a [ItemParams],
    pub bitmap_adv: f32,
    pub em_height_fu: u32,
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
pub(super) fn ascii_line_max_x(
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

/// Whether a chunk starts mid-line: an intra-line cut (`chunk.rs`).
#[inline]
pub(super) fn chunk_continues_line(item_bytes: &[u8], byte_offset: usize) -> bool {
    byte_offset > 0 && item_bytes[byte_offset - 1] != b'\n'
}

pub(super) fn build_global_seg_adv_table(
    file_params: &[ItemParams],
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
    p: &ItemParams,
    trie: &T,
    bitmap_adv: f32,
    em_height_fu: u32,
    global_seg_adv_table: &[f32],
    continues_line: bool,
) -> ChunkPrepass {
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
            // No newline: the widest x is the last glyph's own (see
            // `ascii_line_max_x`).
            let widest = ascii_line_max_x(l, false, fu, cfg.seg_adv_table, cfg.ascii_adv);
            if widest > max_row_extent {
                max_row_extent = widest;
            }
        } else {
            for i in 0..bytes.len() {
                let r = match resolve_byte_char_cluster(
                    bytes,
                    i,
                    cfg.rctx,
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
                let x = state.x(cfg.fold_unit);
                if x > max_row_extent {
                    max_row_extent = x;
                }
                state.advance_leader(bytes[i], r.advance, cfg.fold_unit, cfg.tabs);
            }
        }
        return ChunkPrepass {
            survivor_count,
            leader_count,
            // A chunk that continues a line is that line's continuation
            // throughout: none of its x is known here.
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
        };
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
        // The first line of a continuing chunk is measured with its true
        // seed by the aggregation, not here (see the doc above).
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
                let r = match resolve_byte_char_cluster(
                    bytes,
                    i,
                    cfg.rctx,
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
                let x = state.x(cfg.fold_unit);
                if x > max_row_extent {
                    max_row_extent = x;
                }
                state.advance_leader(bytes[i], r.advance, cfg.fold_unit, cfg.tabs);
            }
            if nl_pos < bytes.len() {
                // The newline is a leader too, at the x the line closed on.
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
        // Once per line, outside the per-byte loop (the lane-limit check).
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
    }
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
    let file_params: Vec<ItemParams> = items.iter().map(|it| it.params).collect();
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

/// Pass 1 proper, shared by the inline path ([`pass1_prepass_chunks`]) and
/// the background prefetch ([`super::prefetch_hyper`]): the per-chunk walk in
/// parallel, the serial aggregation, then the continued lines measured.
pub(crate) fn pass1_over_chunks<T: LayoutTrie + ?Sized>(
    chunks: &[chunk::LayoutChunk<'_>],
    item_chunk_ranges: &[std::ops::Range<usize>],
    item_bytes: &[&[u8]],
    file_params: &[ItemParams],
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
    let batch = Pass1Batch {
        chunks,
        item_chunk_ranges,
        item_bytes,
        file_params,
        bitmap_adv,
        em_height_fu,
    };
    measure_continued_lines(&mut agg, &batch, trie);
    agg
}
