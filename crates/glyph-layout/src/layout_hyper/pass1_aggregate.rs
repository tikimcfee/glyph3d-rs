//! Pass 1 serial aggregation across chunk cuts and intra-line continuation measurement.

use rayon::prelude::*;

use super::char_resolve::{self, ResolveCtx};
use super::chunk;
use super::pass1::{chunk_continues_line, LineWalkState, Pass1Batch, PrepassAggregate};
use super::tab_stop::TabStops;
use super::types::{ChunkPrepass, ItemPrepass};
use crate::fold::rows_for_line;
use crate::text::fu_to_world;
use glyph_scene_data::layout_types::ItemParams;
use glyph_text::LayoutTrie;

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

/// The fold state at the end of a chunk that holds no newline, entered with
/// `state`: the serial walk, every tab measured from the line's true cells.
/// The aggregation's form for a chunk whose tabs the per-chunk walk measured
/// from its own start (2026-10-11). The chunk starts at an ASCII byte
/// (`chunk.rs`), so it resolves as the walk of the whole item does.
fn walk_line_state<T: LayoutTrie + ?Sized>(
    bytes: &[u8],
    mut state: LineWalkState,
    fold_unit: i64,
    rctx: ResolveCtx<'_, T>,
    tabs: TabStops,
) -> LineWalkState {
    let mut trailer_until = 0usize;
    for pos in 0..bytes.len() {
        let Some(r) = char_resolve::resolve_byte_char(bytes, pos, rctx, &mut trailer_until) else {
            continue;
        };
        debug_assert!(!r.is_newline, "walk_line_state walks one line");
        state.advance_leader(bytes[pos], r.advance, fold_unit, tabs);
    }
    state
}

pub(crate) fn aggregate_chunk_prepasses<T: LayoutTrie + ?Sized>(
    chunk_prepasses: &[ChunkPrepass],
    item_chunk_ranges: &[std::ops::Range<usize>],
    chunks: &[chunk::LayoutChunk<'_>],
    file_params: &[ItemParams],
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
        let mut cur = LineWalkState::default();

        for chunk_index in range.clone() {
            let cp = &chunk_prepasses[chunk_index];

            chunk_slot_bases.push(total_survivors as u32);
            chunk_base_rows.push(cur_base_row);
            chunk_record_bases.push(cur_record_base);
            chunk_initial_cols.push(cur.col);
            chunk_initial_seg_advs.push(cur.seg_adv);
            chunk_initial_line_advs.push(cur.line_adv);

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
                cur.col + cp.first_seg_col
            } else {
                cur.col + cp.delta_col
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
                let next = walk_line_state(
                    chunks[chunk_index].bytes,
                    cur,
                    fold_unit,
                    ResolveCtx {
                        trie,
                        bitmap_adv,
                        em_height_fu,
                        cluster: char_resolve::clusters(p),
                    },
                    tabs,
                );
                debug_assert_eq!(next.col, cur.col + cp.delta_col, "a tab moved a column");
                cur = next;
            } else if !cp.has_newline {
                let c0 = cur.col;
                cur.col += cp.delta_col;
                // f64 sums of f32 advances are exact at any realistic line
                // length, so the chunk's own sum added to the prefix is the
                // fold's serial sum.
                cur.line_adv += cp.delta_line_adv;
                if fold_unit > 0 {
                    // Only a later chunk of this item reads the seed.
                    if chunk_index + 1 < range.end {
                        cur.seg_adv = continued_segment_advance(
                            chunks[chunk_index].bytes,
                            c0,
                            cur.col,
                            fold_unit,
                            cur.seg_adv,
                            ResolveCtx {
                                trie,
                                bitmap_adv,
                                em_height_fu,
                                cluster: char_resolve::clusters(p),
                            },
                        );
                    }
                } else {
                    cur.seg_adv += cp.delta_seg_adv;
                }
            } else {
                let first_line_total = cur.col + cp.first_seg_col;
                cur_base_row += rows_for_line(first_line_total, wrap_w, p.wrap_mode);
                cur_base_row += cp.completed_rows as i64;

                cur = LineWalkState {
                    col: cp.last_seg_col,
                    line_adv: cp.last_seg_line_adv,
                    seg_adv: cp.last_seg_seg_adv,
                };
            }
        }

        if cur.col > 0 {
            cur_base_row += rows_for_line(cur.col, wrap_w, p.wrap_mode);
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
fn stride_reaches_output(p: &ItemParams, row_count: u32) -> bool {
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
pub(super) fn measure_continued_lines<T: LayoutTrie + ?Sized>(
    agg: &mut PrepassAggregate,
    batch: &Pass1Batch<'_, '_>,
    trie: &T,
) {
    let wanted: Vec<usize> = (0..batch.chunks.len())
        .filter(|&ci| {
            let c = &batch.chunks[ci];
            chunk_continues_line(batch.item_bytes[c.item_index], c.byte_offset)
                && stride_reaches_output(
                    &batch.file_params[c.item_index],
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
            let c = &batch.chunks[ci];
            let p = &batch.file_params[c.item_index];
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
                bitmap_adv: batch.bitmap_adv,
                em_height_fu: batch.em_height_fu,
                cluster,
            };
            let tabs = TabStops::of(
                p,
                fu_to_world(trie.metrics().advance_fu as i32, batch.em_height_fu),
            );
            let mut state = LineWalkState {
                col: agg.chunk_initial_cols[ci],
                line_adv: agg.chunk_initial_line_advs[ci],
                seg_adv: agg.chunk_initial_seg_advs[ci],
            };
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
                let x = state.x(fold_unit);
                if x > widest {
                    widest = x;
                }
                if r.is_newline {
                    break;
                }
                state.advance_leader(c.bytes[pos], r.advance, fold_unit, tabs);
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
