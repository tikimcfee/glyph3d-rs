//! Repository walk, layout parameters, shelf packing, subsegment block
//! culling, fold/rederive helpers, prefetch, and placement utilities.
//!
//! Scene-level orchestration (`RepoLoad`, `load_repo*`, `into_staged`) stays
//! in `glyph3d-native::repo` alongside `LayoutController` and `StagedText`.

use std::path::Path;
use std::time::Duration;

use crate::layout::ItemParams;
use crate::scene_data::GroupRow;

/// Layout engine strategy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
pub enum Strategy {
    #[default]
    #[cfg_attr(feature = "clap", value(name = "hyper"))]
    Hyper,
    #[cfg_attr(feature = "clap", value(name = "direct"))]
    Direct,
    #[cfg_attr(feature = "clap", value(name = "batch"))]
    Batched,
    #[cfg_attr(feature = "clap", value(name = "naive"))]
    PerItem,
}

impl std::fmt::Display for Strategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Strategy::Hyper => write!(f, "hyper"),
            Strategy::Direct => write!(f, "direct"),
            Strategy::Batched => write!(f, "batch"),
            Strategy::PerItem => write!(f, "naive"),
        }
    }
}

impl std::str::FromStr for Strategy {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "hyper" => Ok(Strategy::Hyper),
            "direct" => Ok(Strategy::Direct),
            "batch" => Ok(Strategy::Batched),
            "naive" => Ok(Strategy::PerItem),
            other => Err(format!("unknown strategy {other:?}")),
        }
    }
}

impl Strategy {
    pub fn materializes_records(&self) -> bool {
        matches!(self, Strategy::Batched | Strategy::PerItem)
    }
}

use glyph_scene_data::layout_types::BackendPhases;

pub mod ignore;
pub use ignore::{glob_match, IgnoreLayer, IgnoreScope, IgnoreTier};

pub mod walk;
pub use walk::{
    walk_repo, walk_repo_with_limits, walk_repo_with_options, RepoWalkError, RepoWalkLimits,
    RepoWalkOptions, WalkResult, MAX_FILE_BYTES, SKIP_DIRS, SOURCE_EXTENSIONS,
};

pub mod params;
pub use params::{
    dir_tint, dir_tints, extension_tint, file_item_params, layout_shelf, FileView, RepoLayoutMode,
    RepoParams, DEFAULT_Z_WRAP_SPACING,
};

pub mod rederive;
pub use rederive::{compact_folds, rederive_cached, Folded};

pub mod cull_blocks;
pub use cull_blocks::{build_file_blocks, line_of_byte, line_starts_of};

pub struct LoadStats {
    pub walk: Duration,
    /// Time inside the layout seam. Since it landed this INCLUDES compaction and
    /// the extent reductions — they moved behind the seam, which is the whole
    /// point — so it is no longer comparable to the pre-seam "engine" number.
    pub backend: Duration,
    /// `backend`, split into the fold, the readback and compaction. The three
    /// have three different fixes, and item 3 of the plan is a decision
    /// between two of them, so the sum alone cannot answer it.
    pub phases: BackendPhases,
    pub stage: Duration,
    pub layout: Duration,
    pub files: usize,
    pub bytes: usize,
    pub records: usize,
    pub instances: usize,
    pub blanks: usize,
    pub skipped_large: usize,
    pub skipped_non_utf8: usize,
    pub dirs_visited: usize,
    pub strategy: Strategy,
}

/// Precomputed repository walk and optional GPU chain tables.
pub struct PrefetchedRepo {
    pub walk: WalkResult,
    pub file_params: Vec<ItemParams>,
    pub hyper_data: Option<crate::layout_hyper::PrefetchedHyperData>,
}

/// Run repository filesystem walking, file_params calculation and (for
/// `hyper`) the Pass 1 prefetch on a background thread.
pub fn prefetch_repo(dir: &Path, params: RepoParams, strategy: Strategy) -> PrefetchedRepo {
    let walk = walk_repo(dir);
    let file_params: Vec<ItemParams> = walk
        .files
        .iter()
        .map(|f| file_item_params(&params, f.bytes.len(), f.newline_count))
        .collect();

    let hyper_data = if strategy == Strategy::Hyper {
        Some(crate::layout_hyper::prefetch_hyper(
            &walk.files,
            &file_params,
        ))
    } else {
        None
    };

    PrefetchedRepo {
        walk,
        file_params,
        hyper_data,
    }
}

/// `--render-file`'s placement (2026-10-11): the views — copies of one
/// file — in a near-square grid, row-major, `ceil(sqrt(n))` columns, with a
/// gap of four primary-font advances, each drawn with an IDENTITY group row
/// at its grid offset (no directory tint: a text view is no repo's file).
/// The rule, the gap and the bounds are the ones the text stager used
/// before `--render-file` became a repo load, so the camera frames a file
/// as it always has.
///
/// A copy's block is its inked width from the pen origin (`ink.max.x`, the
/// width the shelf measures a file by; the page extent's `right` would add
/// the newline record's advance) by its rows down to the pen's row after a
/// final newline (an editor's empty last line): `line_height -
/// page.bottom`, plus a row when the file ends in a newline. The bounds add
/// the one row above row 0 that the stager's did (`max.y = line_height`),
/// and take depth from the pages.
pub fn tile_views(
    views: &mut [FileView],
    pages: &[crate::layout::PageExtent],
    ends_in_newline: &[bool],
    line_height: f32,
) -> (Vec<GroupRow>, [f32; 3], [f32; 3]) {
    let trie = crate::default_trie();
    tile_views_with_metrics(views, pages, ends_in_newline, line_height, trie.metrics)
}

/// [`tile_views`] using live primary font metrics instead of the baked `default_trie()`.
pub fn tile_views_with_metrics(
    views: &mut [FileView],
    pages: &[crate::layout::PageExtent],
    ends_in_newline: &[bool],
    line_height: f32,
    metrics: crate::atlas::PrimaryMetrics,
) -> (Vec<GroupRow>, [f32; 3], [f32; 3]) {
    assert_eq!(views.len(), pages.len(), "one page extent per view");
    let (mut block_width, mut block_height) = (0.0f32, 0.0f32);
    let (mut depth_min, mut depth_max) = (0.0f32, 0.0f32);
    for ((view, page), &newline_ended) in views.iter().zip(pages).zip(ends_in_newline) {
        block_width = block_width.max(view.ink.max[0]);
        block_height = block_height
            .max(line_height - page.bottom + if newline_ended { line_height } else { 0.0 });
        depth_min = depth_min.min(page.z_min);
        depth_max = depth_max.max(page.z_max);
    }
    let gap = 4.0 * crate::text::fu_to_world(metrics.advance_fu as i32, metrics.em_height_fu);
    let copies = views.len().max(1) as u32;
    let grid_columns = (copies as f32).sqrt().ceil() as u32;
    let grid_rows = copies.div_ceil(grid_columns);
    let mut rows = Vec::with_capacity(views.len());
    for (copy, view) in views.iter_mut().enumerate() {
        let column = copy as u32 % grid_columns;
        let row = copy as u32 / grid_columns;
        view.offset = [
            column as f32 * (block_width + gap),
            -(row as f32 * (block_height + gap)),
            0.0,
        ];
        rows.push(GroupRow::identity(view.offset));
    }
    let total_width = grid_columns as f32 * (block_width + gap) - gap;
    let total_height = grid_rows as f32 * (block_height + gap) - gap;
    log::info!("layout [tile]: {copies} views, block {block_width:?} x {block_height:?}, field {total_width:?} x {total_height:?}");
    (
        rows,
        [0.0, -total_height, depth_min],
        [total_width, line_height, depth_max],
    )
}

/// Each view at its given offset, unrotated and unscaled; the bounds are
/// the union of the views' ink at their offsets (an empty view's ink is
/// its pen origin).
pub fn place_views(
    views: &mut [FileView],
    offsets: &[[f32; 3]],
) -> (Vec<GroupRow>, [f32; 3], [f32; 3]) {
    assert_eq!(views.len(), offsets.len(), "one offset per view");
    let (mut bounds_min, mut bounds_max) = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
    let mut rows = Vec::with_capacity(views.len());
    for (view, offset) in views.iter_mut().zip(offsets) {
        view.offset = *offset;
        rows.push(GroupRow::identity(*offset));
        for axis in 0..3 {
            bounds_min[axis] = bounds_min[axis].min(offset[axis] + view.ink.min[axis]);
            bounds_max[axis] = bounds_max[axis].max(offset[axis] + view.ink.max[axis]);
        }
    }
    if views.is_empty() {
        return (rows, [0.0; 3], [0.0; 3]);
    }
    (rows, bounds_min, bounds_max)
}

#[cfg(test)]
#[expect(
    clippy::single_range_in_vec_init,
    reason = "a one-element slice of fold ranges is a real input here (one fold), not a mistyped (a..b).collect()"
)]
mod tests {
    use super::*;
    use crate::layout::GlyphRecord;
    use crate::text;

    // ── P2a: the fold compaction ─────────────────────────────────────────
    // Synthetic records: one glyph per record, y = -row × 2.0 (the pitch the
    // empirical shift must recover WITHOUT being told), x = col, z = 0.

    fn rec(row: u32, col: u32) -> GlyphRecord {
        GlyphRecord {
            measures: [col as f32, -(row as f32) * 2.0, 0.0, 1.0, 2.0],
            counts: [100 + row + col, row, col],
        }
    }

    fn lines_of(rows: &[u32]) -> Vec<u32> {
        rows.to_vec()
    }

    #[test]
    fn fold_drops_its_records_and_shifts_the_rest_by_its_own_span() {
        // One record per line, lines 0..5. Fold lines 1..=2 (the line range
        // is exclusive-end: 1..3 drops the records on lines 1 AND 2; lines
        // 3,4 shift into the freed span).
        let records: Vec<GlyphRecord> = (0..5).map(|l| rec(l, 0)).collect();
        let folded = compact_folds(&records, &[1..3], &lines_of(&[0, 1, 2, 3, 4]));
        assert_eq!(folded.dropped, 2);
        assert_eq!(folded.records.len(), 3);
        // Shift = y(line 1) − y(line 3) = −2 − (−6) = +4: line 3's y moves
        // from −6 to −2 — into the slot line 1 vacated.
        assert_eq!(folded.records[1].y(), -2.0);
        assert_eq!(folded.records[2].y(), -4.0);
        // Rows renumber: 0,3,4 → 0,1,2.
        assert_eq!(
            folded.records.iter().map(|r| r.row()).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        // Extents recomputed from the KEPT stream: bottom = −4 (was −8).
        assert_eq!(folded.page.bottom, -4.0);
        assert_eq!(folded.page.right, 1.0); // x + advance = 0 + 1
                                            // kept_ix: the join key back to parallel per-record data — the
                                            // compacted stream's originals, in order.
        assert_eq!(folded.kept_ix, vec![0, 3, 4]);
        // Glyph identity survives untouched — folds move, never rewrite.
        assert_eq!(folded.records[1].glyph_id(), 103);
    }

    #[test]
    fn multiple_folds_accumulate_their_spans() {
        let records: Vec<GlyphRecord> = (0..8).map(|l| rec(l, 0)).collect();
        let lines = lines_of(&(0..8).collect::<Vec<_>>());
        // Fold lines 1..2 and 5..6 (exclusive-end line ranges: 1..3, 5..7).
        let folded = compact_folds(&records, &[1..3, 5..7], &lines);
        assert_eq!(folded.dropped, 4);
        // Kept: 0,3,4,7. Fold 1 spans y(1)−y(3) = 4; fold 2 spans y(5)−y(7)
        // = 4; line 7 accumulates both (shift 8).
        assert_eq!(folded.records[3].y(), -14.0 + 8.0);
        assert_eq!(folded.records[3].row(), 3);
    }

    #[test]
    fn fold_at_eof_drops_but_shifts_nothing() {
        let records: Vec<GlyphRecord> = (0..4).map(|l| rec(l, 0)).collect();
        let folded = compact_folds(&records, &[3..4], &lines_of(&[0, 1, 2, 3]));
        assert_eq!(folded.dropped, 1);
        assert_eq!(folded.records.last().unwrap().y(), -4.0); // untouched
    }

    #[test]
    fn multi_record_lines_fold_and_shift_as_one_span() {
        // Lines 0 (2 records), 1 (3 records), 2 (1 record).
        let records = vec![
            rec(0, 0),
            rec(0, 1),
            rec(1, 0),
            rec(1, 1),
            rec(1, 2),
            rec(2, 0),
        ];
        let lines = lines_of(&[0, 0, 1, 1, 1, 2]);
        let folded = compact_folds(&records, &[1..2], &lines);
        assert_eq!(folded.dropped, 3);
        assert_eq!(folded.records.len(), 3);
        // The span is measured line-to-line: y(1)−y(2) = +2, not per record.
        assert_eq!(folded.records[2].y(), -4.0 + 2.0);
    }

    #[test]
    fn a_records_less_fold_is_the_documented_blind_spot() {
        // No records on line 1 (the stream jumps 0→2): folding it frees
        // pitch the empirical shift cannot see. Nothing drops, nothing
        // moves — the v1 limitation, pinned so it can't silently "improve".
        let records = vec![rec(0, 0), rec(2, 0)];
        let folded = compact_folds(&records, &[1..2], &lines_of(&[0, 2]));
        assert_eq!(folded.dropped, 0);
        assert_eq!(folded.records[1].y(), -4.0);
    }

    /// `--render-file`'s tiling (2026-10-11), the frame the text stager made
    /// before the file became a repo load: four copies of a three-line file
    /// in a 2x2 grid, a block being the inked width by the rows down to the
    /// pen's row after the final newline, four advances apart, each with an
    /// identity group row (no directory tint); the bounds carry the one row
    /// above row 0. A file with no final newline has no pen row below it.
    #[test]
    fn tile_views_frame_copies_as_the_text_stager_did() {
        let line_height = 1.25f32;
        let view = |copy: u32| FileView {
            rel_path: "copy.rs".into(),
            dir: String::new(),
            buffer: 0,
            group_id: copy,
            byte_len: 30,
            record_count: 30,
            slot_base: 27 * copy as usize,
            slot_count: 27,
            ink: crate::layout::InkExtent {
                min: [0.0, -3.0, 0.0],
                max: [10.0, 0.5, 0.0],
            },
            width: 10.0,
            height: 3.5,
            z_min: 0.0,
            z_max: 0.0,
            offset: [0.0; 3],
            item: file_item_params(&RepoParams::default(), 30, 3),
        };
        // Rows 0..2, so the last record's y is -2.5; right counts the
        // newline's advance, which the block must not.
        let page = crate::layout::PageExtent {
            right: 10.5,
            bottom: -2.5,
            z_min: -0.25,
            z_max: 0.0,
        };
        let mut views: Vec<FileView> = (0..4).map(view).collect();
        let (rows, bounds_min, bounds_max) =
            tile_views(&mut views, &[page; 4], &[true; 4], line_height);
        let m = crate::default_trie().metrics;
        let gap = 4.0 * text::fu_to_world(m.advance_fu as i32, m.em_height_fu);
        let (block_width, block_height) = (10.0, 1.25 + 2.5 + 1.25);
        let want = [
            [0.0, 0.0, 0.0],
            [block_width + gap, 0.0, 0.0],
            [0.0, -(block_height + gap), 0.0],
            [block_width + gap, -(block_height + gap), 0.0],
        ];
        for (copy, (v, row)) in views.iter().zip(&rows).enumerate() {
            assert_eq!(v.offset, want[copy], "copy {copy}'s offset");
            assert_eq!(
                row.cols,
                GroupRow::identity(want[copy]).cols,
                "copy {copy}'s group row is the identity at its offset"
            );
        }
        assert_eq!(bounds_min, [0.0, -(2.0 * block_height + gap), -0.25]);
        assert_eq!(bounds_max, [2.0 * block_width + gap, line_height, 0.0]);
        let (_, one_min, one_max) = tile_views(&mut views[..1], &[page], &[false], line_height);
        assert_eq!(
            (one_min, one_max),
            ([0.0, -(1.25 + 2.5), -0.25], [block_width, line_height, 0.0]),
            "no final newline, no pen row"
        );
    }
}
