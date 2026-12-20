//! Repository layout parameters, view metadata, directory/extension tints, and shelf packing.

use crate::scene_data::GroupRow;
use crate::text;
use glyph_scene_data::layout_types::ItemParams;

/// Default intra-line wrap Z-step pitch, as a multiple of `CELL_HEIGHT_WORLD`
/// (`RepoParams::z_wrap_spacing`, CLI `--z-wrap-spacing`, and Stage `+Repo`).
pub const DEFAULT_Z_WRAP_SPACING: f64 = 0.5;

/// All layout dials for the repo field in one struct.
#[derive(Clone, Copy, Debug)]
pub struct RepoParams {
    /// Wrap each file at this many glyph columns (engine fold unit).
    pub wrap_cols: i32,
    /// Line pitch in world units.
    pub line_height: f64,
    /// Engine pagination: rows per page — long files fan out as side-by-side
    /// pages of (wrap_cols × page_rows), `max_pages_wide` per band, bands
    /// stacked `page_rows*line_height + band_gap_y` apart. This bounds every
    /// file's footprint regardless of its line count (no page is taller than
    /// page_rows), which keeps the field's ink density uniform.
    pub page_rows: i32,
    pub max_pages_wide: i32,
    /// World-space gap between a file's fanned pages.
    pub page_gap_x: f64,
    pub band_gap_y: f64,
    /// World-space gaps between file footprints on the shelf grid.
    pub gap_x: f32,
    pub gap_y: f32,
    /// Target width/height aspect for the page grid.
    pub grid_aspect: f32,
    /// THE WRAP STAIRCASE. Z step per intra-line wrap segment, as a multiple
    /// of the em cell height — the web's `zWrapSpacing`
    /// (`workers/builders/index.js`, historically 0.15; default [`DEFAULT_Z_WRAP_SPACING`] = 0.5),
    /// and `ItemParams::z_step` is this times `CELL_HEIGHT_WORLD`, exactly as
    /// `CodeGrid.js:1365` computes it.
    ///
    /// WHY IT IS A DIAL AND NOT A CONSTANT. This is three-dimensional word
    /// wrap: when a single logical line runs past `wrap_cols`, the fold rolls
    /// it to the next row AND steps it back in Z, so a wrapped line reads as
    /// a staircase receding from the viewer instead of a flat block that
    /// looks like separate lines. The degenerate case is what proves it — a
    /// few hundred thousand characters of minified JSON with no newline at
    /// all becomes a legible wrapped page with visible depth, rather than one
    /// endless thin rectangle.
    ///
    /// The fold has always computed this (`fold.rs`: `wrap_segment = col /
    /// wrap_width`, then `z = origin_z - wrap_segment * z_step`) and the
    /// `.pipe.bin` corpus has always gated it. THIS call site was passing 0,
    /// so every repo render was flat — the algorithm was ported and then
    /// never wired. Setting it to 0 restores that flatness exactly.
    pub z_wrap_spacing: f64,
    /// HOW A WRAP IS SPENT. `WrapDown` advances the visual row, so
    /// a 305,978-character line in a real bundle takes 3,060 rows and pushes
    /// every later line that far into the distance. `WrapBack` (the default
    /// since dde3f82) keeps the row and spends the wrap in depth instead, so
    /// the same line is ONE row and the derangement goes into the axis nothing
    /// else on the shelf is using.
    ///
    /// Measured on `native/fixtures/visual-check/one-long-line.txt`: 440 rows in
    /// WrapDown, 1 in WrapBack. `repo-wide` renders the default mode and
    /// `repo-down` keeps the other covered, so a default here is pinned by a
    /// golden frame either way (docs/agents/checks.md, "Which view covers what").
    pub wrap_mode: crate::fold::WrapMode,
    /// THE SEQUENCE PASS, per item: whether a codepoint sequence the font draws
    /// as ONE glyph (ZWJ families, RI flags, skin tones, keycaps) resolves to
    /// its sequence slot, with trailing leaders zeroed. Leader is the
    /// params-level default (ItemParams agrees — `text::reference_layout`,
    /// which resolves no sequences, depends on that); the CLI/product default flipped to cluster on
    /// 2026-09-22, and the goldens pin their mode explicitly.
    pub cluster_mode: crate::fold::ClusterMode,
    /// TAB STOPS, per item (`fold::TabWidth`, 2026-10-11): a tab advances to
    /// the next multiple of this many display cells of its line. The default
    /// is the `[layout] tab_width_cells` setting (one cell — the layout before
    /// stops, and every golden's); `--tab-width` sets it per load.
    pub tab_width: crate::fold::TabWidth,
    /// Spatial arrangement mode for the repository files across the canvas.
    pub layout_mode: RepoLayoutMode,
    /// The glyph field the layout emits for: `Derived` (20 B `DerivedSlot`),
    /// written by HyperLayout's Pass 2 straight into the field's host
    /// blocks — no transcode between layout and field.
    pub field_mode: glyph_field::GlyphFieldMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[cfg_attr(feature = "clap", value(rename_all = "lower"))]
pub enum RepoLayoutMode {
    /// Traditional height-classed shelf packing across the whole repo.
    #[default]
    Shelf,
    /// Hierarchical directory-based neighborhood carrels.
    Carrel,
    /// Every file a book contain-fitted onto a uniform page; directories as
    /// pageable volumes, nested one depth step back (`library`).
    Library,
}

impl std::fmt::Display for RepoLayoutMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RepoLayoutMode::Shelf => write!(f, "shelf"),
            RepoLayoutMode::Carrel => write!(f, "carrel"),
            RepoLayoutMode::Library => write!(f, "library"),
        }
    }
}

impl std::str::FromStr for RepoLayoutMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "shelf" => Ok(RepoLayoutMode::Shelf),
            "carrel" => Ok(RepoLayoutMode::Carrel),
            "library" => Ok(RepoLayoutMode::Library),
            other => Err(format!("unknown layout mode {other:?}")),
        }
    }
}

impl Default for RepoParams {
    fn default() -> Self {
        Self {
            wrap_cols: 100,
            line_height: (text::CELL_HEIGHT_WORLD * text::LINE_HEIGHT_FACTOR) as f64,
            page_rows: 128,
            max_pages_wide: 32,
            page_gap_x: 4.0,
            band_gap_y: 6.0,
            gap_x: 2.5,
            gap_y: 6.0,
            grid_aspect: 1.6,
            z_wrap_spacing: DEFAULT_Z_WRAP_SPACING,
            wrap_mode: crate::fold::WrapMode::Back,
            cluster_mode: crate::fold::ClusterMode::Leader,
            tab_width: crate::config::settings().layout.tab_width(),
            layout_mode: RepoLayoutMode::Shelf,
            field_mode: glyph_field::GlyphFieldMode::default(),
        }
    }
}

/// Per-file engine params: shared wrap/line pitch, plus pagination sized from
/// an estimate of the file's FOLDED row count. Folded rows ≈ max(newlines,
/// bytes/wrap_cols): the newline count alone misses minified single-line
/// files (one \n, megabytes of content — the wrap fold, not the newline,
/// makes their rows). The ESTIMATE only guides pages_wide proportions — the
/// actual footprint is measured from the records afterwards, so an
/// under/over-estimate never breaks the layout.
pub fn file_item_params(p: &RepoParams, byte_len: usize, newline_count: usize) -> ItemParams {
    let page_h = p.page_rows as f64 * p.line_height;
    // ≈ a full 100-col page width + inner gap; only guides the wide choice.
    let page_w = p.wrap_cols as f64 * 0.53 + p.page_gap_x;
    let rows_est = newline_count
        .max(byte_len / p.wrap_cols.max(1) as usize)
        .max(1);
    let pages = rows_est.div_ceil(p.page_rows as usize);
    let wide = ((pages as f64 * page_h * p.grid_aspect as f64 / page_w)
        .sqrt()
        .ceil() as i32)
        .clamp(1, p.max_pages_wide);
    ItemParams {
        line_height: p.line_height,
        wrap_width: p.wrap_cols,
        wrap_mode: p.wrap_mode,
        cluster_mode: p.cluster_mode,
        tab_width: p.tab_width,
        has_page: true,
        page_rows: p.page_rows,
        page_cols: 0,
        scroll_rows: 0,
        pages_wide: wide,
        page_gap_x: p.page_gap_x,
        band_stride_y: page_h + p.band_gap_y,
        z_step: text::CELL_HEIGHT_WORLD as f64 * p.z_wrap_spacing,
        // depth_per_band / depth_per_col are the PAGE-PLANE depth terms, which
        // the web applies only when the page axis is 'z' (`pageDepth`,
        // CodeGrid.js:1464). This field fans a file's pages across x and y —
        // `pages_wide` columns, `band_stride_y` bands — so its page planes are
        // coplanar by construction and these stay 0. They are a different
        // feature from the wrap staircase above, not a companion to it.
        depth_per_band: 0.0,
        depth_per_col: 0.0,
        page_line_height: 0.0,
        ..Default::default()
    }
}

/// One view's layout record: a walked file's slot range in the shared
/// arena, its extents and params. A repo load makes one per file; a
/// `--render-file --copies N` load N over its one file (2026-10-11), each
/// naming the file it reads in `buffer`. Picking reads the slot-range
/// fields (plus the engine params, which make a deterministic re-layout
/// possible). The engine-record base and row count were part of the
/// original MegaGlyphField-style contract but no reader ever landed —
/// dropped in the Stage J sweep (re-derivable from `item`).
pub struct FileView {
    pub rel_path: String,
    /// Parent directory (relative) — the group-tint key.
    pub dir: String,
    /// The walked file the view reads (its index in the walk): the view
    /// registry's `buffer`.
    pub buffer: u32,
    /// The group row the file draws with (`group_rows_of_views`).
    pub group_id: u32,
    /// The file's length in bytes.
    pub byte_len: usize,
    pub record_count: usize,
    /// Render-arena range (instances; blanks/missing are dropped from it).
    pub slot_base: usize,
    pub slot_count: usize,
    pub ink: glyph_scene_data::layout_types::InkExtent,
    /// Exact ink size in world units (derived from `ink.max - ink.min`).
    pub width: f32,
    pub height: f32,
    /// Depth extent of the ink.
    pub z_min: f32,
    pub z_max: f32,
    /// Group offset assigned by the grid layout.
    pub offset: [f32; 3],
    /// Stage G: the exact engine params this file was laid out with. A pick
    /// re-runs the engine with THESE params, so the re-derived geometry is
    /// bit-identical to what was staged.
    pub item: ItemParams,
}

/// Per-directory tints (multiplied with the glyph colors through the group
/// color, colorBlend 0): `[repo] dir_tints`. Stage G's `tint-cycle` verb
/// walks this same palette. Never empty (`config` refuses that).
pub fn dir_tints() -> &'static [[f32; 3]] {
    &crate::config::settings().repo.dir_tints
}

pub fn dir_tint(dir: &str) -> [f32; 3] {
    // FNV-1a 32-bit over the directory path.
    let mut h: u32 = 0x811C9DC5;
    for b in dir.as_bytes() {
        h ^= *b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    let tints = dir_tints();
    tints[(h as usize) % tints.len()]
}

/// File-extension LOD backdrop tint (in linear sRGB space):
/// `[[repo.extension_tints]]`, first entry listing the extension wins, else
/// `[repo] extension_tint_fallback`. Per file, not per glyph — a linear scan
/// of a dozen entries.
pub fn extension_tint(path: &str) -> [f32; 3] {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let repo = &crate::config::settings().repo;
    repo.extension_tints
        .iter()
        .find(|e| e.extensions.iter().any(|x| x == ext))
        .map_or(repo.extension_tint_fallback, |e| e.tint)
}

/// Packed SHELF layout, classed by height: files are stably partitioned into
/// height classes (small / medium / large), each class shelf-packed
/// left-to-right in path order (consecutive files — same directory — stay
/// adjacent within a class), classes stacked top to bottom. Shelf packing
/// alone pays each shelf its tallest member's height; with a real repo's
/// skewed heights (1-page files next to 400-page lock files) that wastes
/// 2-3× the field's height. Classing keeps shelf-mates similar in height,
/// so the field's aspect actually approaches `grid_aspect`.
pub fn layout_shelf(
    views: &mut [FileView],
    params: &RepoParams,
) -> (Vec<GroupRow>, [f32; 3], [f32; 3]) {
    let page_h = params.page_rows as f32 * params.line_height as f32;
    // Class bounds in world units: ≤2 pages tall, ≤16 pages tall, monsters.
    let class_of = |h: f32| -> usize {
        if h <= 2.5 * page_h {
            0
        } else if h <= 16.5 * page_h {
            1
        } else {
            2
        }
    };
    let mut order: Vec<usize> = (0..views.len()).collect();
    order.sort_by_key(|&i| class_of(views[i].height)); // stable: path order kept within a class

    let area: f32 = views
        .iter()
        .map(|v| (v.width + params.gap_x) * (v.height + params.gap_y))
        .sum();
    let target_w = (area * params.grid_aspect).sqrt().max(1.0);

    let mut offsets: Vec<[f32; 3]> = vec![[0.0; 3]; views.len()];
    let mut x = 0f32; // pen: left edge of the next page on this shelf
    let mut shelf_top = 0f32; // y of the current shelf's top edge
    let mut shelf_h = 0f32; // tallest page on the current shelf
    let mut max_x = 0f32;
    let mut prev_class = 0usize;
    for &i in &order {
        let v = &views[i];
        let cls = class_of(v.height);
        // Class boundary or full shelf → close the shelf, drop down.
        if (cls != prev_class) || (x > 0.0 && x + v.width > target_w) {
            shelf_top -= shelf_h + params.gap_y;
            x = 0.0;
            shelf_h = 0.0;
            prev_class = cls;
        }
        offsets[i] = [x, shelf_top, 0.0];
        x += v.width + params.gap_x;
        max_x = max_x.max(x - params.gap_x);
        shelf_h = shelf_h.max(v.height);
    }
    let min_y = shelf_top - shelf_h;

    let mut groups = Vec::with_capacity(views.len());
    // Scene depth is the union of the placed files' own depth, not a constant.
    // Seeded at 0 so a wholly planar field still reports a zero-thickness slab
    // rather than an inverted one.
    let (mut min_z, mut max_z) = (0.0f32, 0.0f32);
    for (v, off) in views.iter_mut().zip(offsets.iter()) {
        v.offset = *off;
        min_z = min_z.min(v.offset[2] + v.z_min);
        max_z = max_z.max(v.offset[2] + v.z_max);

        groups.push(GroupRow::tinted(v.offset, dir_tint(&v.dir)));
    }
    log::info!(
        "layout [shelf]: target_w {:.0}, field {:.0}x{:.0}",
        target_w,
        max_x.max(1.0),
        -min_y,
    );
    (
        groups,
        [0.0, min_y, min_z],
        [max_x.max(1.0), params.line_height as f32, max_z],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The seam the whole z_wrap_spacing chain hangs on: the CLI flag sets
    /// RepoParams::z_wrap_spacing, and this is the ONE place it becomes the
    /// engine's z_step (× CELL_HEIGHT_WORLD, as CodeGrid.js:1365 computes
    /// it). If this mapping moves, the flag, the field's doc comment, and
    /// the web's semantics all have to move together.
    #[test]
    fn z_wrap_spacing_becomes_z_step_times_cell_height() {
        let p = RepoParams {
            z_wrap_spacing: 0.6,
            ..Default::default()
        };
        let item = file_item_params(&p, 10_000, 100);
        assert_eq!(item.z_step, text::CELL_HEIGHT_WORLD as f64 * 0.6);
        // 0 is the documented flat layout, in domain — not clamped away.
        let p = RepoParams {
            z_wrap_spacing: 0.0,
            ..Default::default()
        };
        assert_eq!(file_item_params(&p, 10_000, 100).z_step, 0.0);
        // The canonical default is shared across RepoParams, CLI, and Stage +Repo.
        assert_eq!(RepoParams::default().z_wrap_spacing, DEFAULT_Z_WRAP_SPACING);
        assert_eq!(RepoParams::default().z_wrap_spacing, 0.5);
    }
}
