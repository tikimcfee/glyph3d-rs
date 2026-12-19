//! One window's terminal fills and glyph field: cached per row, rebuilt only where the screen
//! changed, with terminal fills emitted as zero-fringe hard rects (`stage_shapes.wgsl`) and
//! terminal ink stored in a fixed-grid `rows * cols` `DerivedField` synced by dirty sub-range.

use std::ops::Range;
use std::time::Duration;

use glyph_field::{split_at_chunks, FieldLayouts, GlyphField, ItemParamsGpu, SyncStats};
use glyph_field_derived::{DerivedField, DerivedFieldGpu, DerivedSlot};
use glyph_font::{FontAtlas, GlyphCacheAtlas};
use glyph_gpu::gpu::GpuContext;
use term_cells::{Cursor, CursorShape, Screen};

use super::{AtlasPass, GrowBuffer};
use crate::batch::{
    build_terminal_row_unified, unpack_rgba, z, CellInstance, ShapeInstance, StageFontMetrics,
};
use crate::frame::{CellSelection, RowSelection};

/// Block size for a terminal's `DerivedField` (65,536 slots = 1.25 MiB cap; covers >256×256 grids
/// in a single chunk while still supporting arbitrarily large screens via multi-chunk splits).
const TERM_BLOCK_SLOTS: usize = 65_536;

/// Wait ceiling for initial `DerivedFieldGpu` upload batches.
const TERM_UPLOAD_WAIT: Duration = Duration::from_secs(30);

/// A terminal as its window shows it this frame.
pub(super) struct TermView<'a> {
    pub screen: &'a Screen,
    /// Logical pixels per cell, never negative.
    pub cell: (f32, f32),
    /// Content origin `(content.x, content.y)` in slab-local px (`+Y` down).
    pub content_origin: (f32, f32),
    /// Frame group-table index carrying this window slab's `Transform3D`, opacity, and `ClipBox`.
    pub group_id: u32,
    pub cursor_visible: bool,
    /// Optional active text selection highlight (rebuilds only affected rows).
    pub selection: Option<CellSelection>,
    /// The coverage atlas its glyphs come from (`None`: analytic `DerivedField`).
    pub atlas: Option<AtlasPass>,
}

impl TermView<'_> {
    /// The cursor to draw: shown, and on the grid.
    fn cursor(&self) -> Option<Cursor> {
        let (screen, cursor) = (self.screen, self.screen.cursor);
        (self.cursor_visible
            && cursor.visible
            && cursor.col < screen.cols
            && cursor.row < screen.rows)
            .then_some(cursor)
    }

    /// Resolved cursor `(cursor, head_col, span_cols)`: when the cursor sits on a wide cell
    /// (`width == 2`) or its trailing spacer (`width == 0` right after `width == 2`), snap to the
    /// head column with `span_cols = 2` so block/underline cursors cover the entire wide glyph.
    fn resolved_cursor(&self) -> Option<(Cursor, u16, u8)> {
        let cursor = self.cursor()?;
        let cols = usize::from(self.screen.cols);
        let row = usize::from(cursor.row);
        let col = usize::from(cursor.col);
        let cells = self.screen.cells.get(row * cols..(row + 1) * cols)?;
        let cell = cells.get(col)?;
        if cell.width == 2 {
            Some((cursor, cursor.col, 2))
        } else if cell.width == 0 && col > 0 && cells[col - 1].width == 2 {
            Some((cursor, cursor.col - 1, 2))
        } else {
            Some((cursor, cursor.col, 1))
        }
    }

    /// When row `r` last changed.
    fn row_gen(&self, r: usize) -> u64 {
        let screen = self.screen;
        screen.row_gen.get(r).copied().unwrap_or(screen.generation)
    }

    /// Build the 80 B `ItemParamsGpu::terminal(...)` describing this terminal's grid geometry and
    /// slab-local origin (`+Y` up: `origin_y = -content_origin.1`). Updating only this item row on
    /// titlebar/fullscreen shifts dirties **zero** `DerivedSlot`s.
    fn item_params(&self, metrics: &StageFontMetrics) -> ItemParamsGpu {
        let (cw, ch) = self.cell;
        let (glyph_y_off_px, glyph_h_px) = metrics.fitted_outline_px((cw, ch));
        ItemParamsGpu::terminal(
            self.group_id,
            self.content_origin.0,
            -self.content_origin.1,
            z::CONTENT + z::TERM_INK,
            cw,
            ch,
            glyph_h_px,
            glyph_y_off_px,
        )
    }

    /// The opaque terminal panel behind every row (`z::TERM_PANEL = 0.0`), in terminal-local px.
    fn push_panel(&self, out: &mut Vec<ShapeInstance>) {
        let screen = self.screen;
        let (cw, ch) = self.cell;
        out.push(ShapeInstance::hard_rect(
            [
                0.0,
                0.0,
                f32::from(screen.cols) * cw,
                f32::from(screen.rows) * ch,
            ],
            unpack_rgba(screen.default_bg | 0xFF00_0000),
            z::TERM_PANEL,
        ));
    }

    /// The cursor hard-rect (`z::TERM_CURSOR = 0.03`), emitted AFTER row cell fills (`z::TERM_FILL`)
    /// and BEFORE style lines / glyph ink (`z::TERM_LINES`, `z::TERM_INK`) so translucent cursors
    /// blend cleanly over per-cell backgrounds under reverse-Z depth writing.
    fn push_cursor(&self, out: &mut Vec<ShapeInstance>) {
        let Some((cursor, head_col, span_cols)) = self.resolved_cursor() else {
            return;
        };
        let screen = self.screen;
        let (cw, ch) = self.cell;
        let color = if screen.cursor_color >> 24 != 0 {
            screen.cursor_color
        } else {
            screen.default_fg | 0xFF00_0000
        };
        let (x, y) = (f32::from(head_col) * cw, f32::from(cursor.row) * ch);
        let span = f32::from(span_cols.max(1));
        let rect = match cursor.shape {
            CursorShape::Block => [x, y, span * cw, ch],
            CursorShape::Bar => [x, y, 0.12 * cw, ch],
            CursorShape::Underline => [x, y + 0.88 * ch, span * cw, 0.12 * ch],
        };
        out.push(ShapeInstance::hard_rect(
            rect,
            unpack_rgba(color),
            z::TERM_CURSOR,
        ));
    }
}

/// What every row was laid out for: any change rebuilds them all.
#[derive(Clone, Copy, PartialEq)]
struct Layout {
    cols: u16,
    rows: u16,
    default_bg: u32,
    /// Bits of `(cell_w, cell_h)` used for pixel-snapped fill rects and fitted outlines.
    cell_bits: [u32; 2],
    /// The atlas epoch, and the bits of the cell size and scale its tiles were baked at.
    tiles: Option<(u64, [u32; 3])>,
}

/// What is drawn around the rows: a change rebuilds only rows whose cursor or selection span changed.
#[derive(Clone, Copy, PartialEq)]
struct Header {
    cursor: Cursor,
    cursor_visible: bool,
    default_fg: u32,
    cursor_color: u32,
    selection: Option<CellSelection>,
}

/// Everything the uploaded fills and `DerivedSlot`s depend on (intentionally excludes
/// `content_origin` and `group_id`, which update only the 80 B `ItemParamsGpu` with 0 slot bytes).
#[derive(Clone, Copy, PartialEq)]
struct Shown {
    layout: Layout,
    header: Header,
    generation: u64,
}

impl Shown {
    fn new(view: &TermView<'_>) -> Self {
        let screen = view.screen;
        Self {
            layout: Layout {
                cols: screen.cols,
                rows: screen.rows,
                default_bg: screen.default_bg,
                cell_bits: [view.cell.0.to_bits(), view.cell.1.to_bits()],
                tiles: view.atlas.map(|a| {
                    (
                        a.epoch,
                        [view.cell.0, view.cell.1, a.scale].map(f32::to_bits),
                    )
                }),
            },
            header: Header {
                cursor: screen.cursor,
                cursor_visible: view.cursor_visible,
                default_fg: screen.default_fg,
                cursor_color: screen.cursor_color,
                selection: view.selection.filter(|s| !s.is_empty()),
            },
            generation: screen.generation,
        }
    }
}

#[derive(Default)]
struct CachedRow {
    row_gen: u64,
    block_cursor_col: Option<usize>,
    selected_row: Option<RowSelection>,
    /// Cell background and selection fills (`z::TERM_FILL`), drawn before the cursor.
    fills: Vec<ShapeInstance>,
    /// Underline and strikethrough rules (`z::TERM_LINES`), drawn after the cursor and before ink.
    lines: Vec<ShapeInstance>,
    /// Cached monochrome glyph instances (`stage_cells_cached.wgsl`); empty in `AnalyticSlug`.
    cached_ink: Vec<CellInstance>,
    /// Non-blank slots written into `TermCache::field` for this row (analytic ink or overflow).
    field_slots: u32,
}

/// Scratch lists reused from frame to frame while planning (zero per-row heap allocations).
#[derive(Default)]
pub(super) struct CellScratch {
    /// One terminal row's fixed-grid `cols` slots staged before `DerivedField::write_slots_slice`.
    pub row_slots: Vec<DerivedSlot>,
    /// Flattened per-terminal hard-rect fills (`PANEL -> FILL -> CURSOR -> LINES`).
    pub fills: Vec<ShapeInstance>,
    /// Flattened per-terminal cached monochrome glyph instances (`CachedAtlas` only).
    pub cached: Vec<CellInstance>,
}

/// Outcome of [`TermCache::update`].
pub(super) struct TermUpdateOutcome {
    /// `Some(rows_rebuilt)` when screen/cursor/selection/layout changed and buffers re-synced;
    /// `None` when the screen was unchanged (even if `ItemParamsGpu` shifted `content.xy`/`group`).
    pub rows_rebuilt: Option<u32>,
    /// Exact GPU sync stats from `DerivedFieldGpu::sync_field` (sub-range slot bytes & item bytes).
    pub sync_stats: SyncStats,
}

/// One window's terminal fills (`stage_shapes.wgsl` `SHAPE_MODE_HARD_RECT`) and fixed-grid
/// `rows * cols` `DerivedField` + `DerivedFieldGpu` (plus optional lazy `CachedAtlas` buffer).
pub(super) struct TermCache {
    /// `None` until the first update.
    shown: Option<Shown>,
    rows: Vec<CachedRow>,
    /// Per-terminal hard-rect fill buffer (`TERM_PANEL -> TERM_FILL -> TERM_CURSOR -> TERM_LINES`).
    pub fills_buf: GrowBuffer,
    pub fills_count: u32,
    /// Fixed-grid `rows * cols` unified `DerivedField` (analytic ink, or `CachedAtlas` overflow).
    pub field: DerivedField,
    pub field_gpu: DerivedFieldGpu,
    /// Latest `ItemParamsGpu` uploaded for item 0 (read by GLES 3.1 `GlesDrawUniform`).
    pub current_item: ItemParamsGpu,
    /// Total live grid slots (`rows * cols`) drawn by `field_gpu`.
    pub grid_slots: u32,
    /// Total non-blank `DerivedSlot`s currently live in `field` (in `CachedAtlas`, this is the
    /// exact count of `MODE_BITMAP` colour emoji + oversized analytic overflow glyphs).
    pub field_non_blank: u32,
    /// Lazy cached monochrome glyph buffer (`None` in pure `AnalyticSlug` sessions = 0 VRAM).
    pub cached_buf: Option<GrowBuffer>,
    pub cached_count: u32,
    pub last_used: u64,
}

impl TermCache {
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layouts: &FieldLayouts,
        cols: u16,
        rows: u16,
        item: ItemParamsGpu,
    ) -> Self {
        let initial_slots = (usize::from(cols) * usize::from(rows)).max(1);
        let mut field =
            DerivedField::new_empty_with_capacity(initial_slots, TERM_BLOCK_SLOTS, &[item]);
        field.resize(usize::from(cols) * usize::from(rows));
        let field_gpu =
            DerivedFieldGpu::new_with_layouts(device, queue, &field, layouts, TERM_UPLOAD_WAIT);
        Self {
            shown: None,
            rows: Vec::new(),
            fills_buf: GrowBuffer::new(
                device,
                "glyph-compose terminal fills",
                wgpu::BufferUsages::VERTEX,
                16 * 1024,
            ),
            fills_count: 0,
            field,
            field_gpu,
            current_item: item,
            grid_slots: (usize::from(cols) * usize::from(rows)) as u32,
            field_non_blank: 0,
            cached_buf: None,
            cached_count: 0,
            last_used: 0,
        }
    }

    /// Bring fills, `ItemParamsGpu`, and dirty `DerivedSlot` rows up to date with `view`.
    pub fn update(
        &mut self,
        gpu: &GpuContext,
        view: &TermView<'_>,
        atlas: &mut FontAtlas,
        metrics: &StageFontMetrics,
        cache_atlas: Option<&mut GlyphCacheAtlas>,
        scratch: &mut CellScratch,
    ) -> TermUpdateOutcome {
        let item = view.item_params(metrics);
        self.current_item = item;
        self.field.set_item(0, item);

        let want = Shown::new(view);
        if self.shown == Some(want) {
            // Screen, cursor, selection, cell size, and cache epoch are unchanged. If `content.xy`
            // or `group_id` shifted, `sync_field` uploads ONLY the 80 B `ItemParamsGpu` row
            // (`slot_bytes_uploaded == 0`).
            let sync_stats = self
                .field_gpu
                .sync_field(&gpu.device, &gpu.queue, &self.field);
            return TermUpdateOutcome {
                rows_rebuilt: None,
                sync_stats,
            };
        }

        let all = self.needs_every_row(view, &want);
        let grid_len = usize::from(view.screen.cols) * usize::from(view.screen.rows);
        if self.field.glyph_count() as usize != grid_len {
            self.field.resize(grid_len);
        }
        self.grid_slots = grid_len as u32;

        let rebuilt = self.rebuild_rows(view, all, atlas, metrics, cache_atlas, scratch);
        self.upload_fills_and_cached(gpu, view, scratch);
        let sync_stats = self
            .field_gpu
            .sync_field(&gpu.device, &gpu.queue, &self.field);
        self.shown = Some(want);

        TermUpdateOutcome {
            rows_rebuilt: Some(rebuilt),
            sync_stats,
        }
    }

    /// Total GPU buffer bytes owned by this terminal cache (`fills_buf` + `DerivedFieldGpu` slot
    /// chunks + optional lazy `cached_buf`).
    pub fn buffer_bytes(&self) -> u64 {
        let slot_bytes: u64 = self
            .field_gpu
            .storage()
            .chunks()
            .iter()
            .map(|c| c.buffer.size())
            .sum();
        self.fills_buf.cap + slot_bytes + self.cached_buf.as_ref().map_or(0, |b| b.cap)
    }

    /// Collect `(chunk, chunk-local range)` slices covering `0..self.grid_slots`.
    pub fn draw_ranges(&self, out: &mut Vec<(u32, Range<u32>)>) {
        out.clear();
        if self.grid_slots == 0 {
            return;
        }
        let chunk_cap = self.field.chunk_capacity().max(1);
        for (chunk, range, _) in split_at_chunks(0, self.grid_slots, chunk_cap) {
            out.push((chunk, range));
        }
    }

    fn needs_every_row(&self, view: &TermView<'_>, want: &Shown) -> bool {
        let Some(shown) = &self.shown else {
            return true;
        };
        // A caller that writes `screen.cells` and bumps `screen.generation` without
        // `Screen::touch_row` doesn't say which row it changed.
        let unnamed_change = || {
            shown.generation != want.generation
                && shown.header == want.header
                && (self.rows.iter().enumerate()).all(|(r, row)| row.row_gen == view.row_gen(r))
        };
        shown.layout != want.layout || unnamed_change()
    }

    fn rebuild_rows(
        &mut self,
        view: &TermView<'_>,
        all: bool,
        atlas: &mut FontAtlas,
        metrics: &StageFontMetrics,
        mut cache_atlas: Option<&mut GlyphCacheAtlas>,
        scratch: &mut CellScratch,
    ) -> u32 {
        let block_cursor = view
            .resolved_cursor()
            .filter(|(c, _, _)| c.shape == CursorShape::Block);
        let cols = usize::from(view.screen.cols);
        let mut rebuilt = 0;
        self.rows
            .resize_with(usize::from(view.screen.rows), CachedRow::default);
        let active_selection = view.selection.filter(|s| !s.is_empty());

        for (r, row) in self.rows.iter_mut().enumerate() {
            let row_gen = view.row_gen(r);
            let block_cursor_col = block_cursor
                .filter(|(c, _, _)| usize::from(c.row) == r)
                .map(|(_, head_col, _)| usize::from(head_col));
            let selected_row =
                active_selection.and_then(|sel| sel.row_selection(r as u16, view.screen.cols));
            if !all
                && row.row_gen == row_gen
                && row.block_cursor_col == block_cursor_col
                && row.selected_row == selected_row
            {
                continue;
            }
            let cached_arg = match (view.atlas, cache_atlas.as_deref_mut()) {
                (Some(pass), Some(ca)) => Some((ca, pass.scale, &mut row.cached_ink)),
                _ => {
                    row.cached_ink.clear();
                    None
                }
            };
            let row_stats = build_terminal_row_unified(
                atlas,
                metrics,
                view.screen,
                r,
                view.cell,
                block_cursor_col,
                selected_row,
                &mut row.fills,
                &mut row.lines,
                &mut scratch.row_slots,
                cached_arg,
            );
            // Zero-alloc in-place sub-range write into the fixed-grid `DerivedField`.
            if !scratch.row_slots.is_empty() {
                self.field
                    .write_slots_slice((r * cols) as u32, &scratch.row_slots);
            }
            row.field_slots = row_stats.field_slots;
            row.row_gen = row_gen;
            row.block_cursor_col = block_cursor_col;
            row.selected_row = selected_row;
            rebuilt += 1;
        }
        rebuilt
    }

    fn upload_fills_and_cached(
        &mut self,
        gpu: &GpuContext,
        view: &TermView<'_>,
        scratch: &mut CellScratch,
    ) {
        let CellScratch { fills, cached, .. } = scratch;
        fills.clear();
        cached.clear();
        // Strictly back-to-front hard-rect order:
        // TERM_PANEL (0.0) -> TERM_FILL (0.02) -> TERM_CURSOR (0.03) -> TERM_LINES (0.035).
        // Terminal ink (`DerivedField` or `CachedAtlas`) draws immediately after at `0.04`.
        view.push_panel(fills);
        for row in &self.rows {
            fills.extend_from_slice(&row.fills);
        }
        view.push_cursor(fills);
        let mut field_non_blank = 0u32;
        for row in &self.rows {
            fills.extend_from_slice(&row.lines);
            cached.extend_from_slice(&row.cached_ink);
            field_non_blank += row.field_slots;
        }
        let (device, queue) = (&gpu.device, &gpu.queue);
        self.fills_buf
            .write(device, queue, bytemuck::cast_slice(fills));
        self.fills_count = fills.len() as u32;
        self.field_non_blank = field_non_blank;
        self.cached_count = cached.len() as u32;
        if !cached.is_empty() {
            self.cached_buf
                .get_or_insert_with(|| {
                    GrowBuffer::new(
                        device,
                        "glyph-compose terminal cached cells",
                        wgpu::BufferUsages::VERTEX,
                        4 * 1024,
                    )
                })
                .write(device, queue, bytemuck::cast_slice(cached));
        }
    }
}
