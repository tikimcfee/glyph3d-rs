//! One window's terminal fills and glyph field: cached per row, rebuilt only where the screen
//! changed, with terminal fills emitted as zero-fringe hard rects (`stage_shapes.wgsl`) and
//! terminal ink stored in a fixed-grid `rows * cols` `DerivedField` synced by dirty sub-range.

#[cfg(test)]
use std::ops::Range;
use std::time::{Duration, Instant};

#[cfg(test)]
use glyph_field::split_at_chunks;
use glyph_field::{GlyphField, ItemParamsGpu};
use glyph_field_derived::{DerivedField, DerivedFieldGpu, DerivedSlot};
use glyph_font::{FontAtlas, GlyphCacheAtlas};
use glyph_gpu::gpu::GpuContext;
use glyph_gpu::{FieldLayouts, SyncStats};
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
    pub cursor_focused: bool,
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

    /// Resolved cursor `(cursor, head_col, span_cols)`: honors `cursor.wide_tail` directly
    /// (snapping left to `cursor.col - 1` with `span_cols = 2`), and also snaps on wide heads
    /// (`width == 2`) or trailing spacers (`width == 0` right after `width == 2`) so
    /// block/hollow/underline cursors cover the entire wide glyph.
    fn resolved_cursor(&self) -> Option<(Cursor, u16, u8)> {
        let cursor = self.cursor()?;
        let cols = usize::from(self.screen.cols);
        let row = usize::from(cursor.row);
        let col = usize::from(cursor.col);
        let cells = self.screen.cells.get(row * cols..(row + 1) * cols)?;
        let cell = cells.get(col)?;
        if cursor.wide_tail && cursor.col > 0 {
            Some((cursor, cursor.col - 1, 2))
        } else if cell.width == 2 {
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
    fn panel_shape(&self) -> ShapeInstance {
        let screen = self.screen;
        let (cw, ch) = self.cell;
        ShapeInstance::hard_rect(
            [
                0.0,
                0.0,
                f32::from(screen.cols) * cw,
                f32::from(screen.rows) * ch,
            ],
            unpack_rgba(screen.default_bg | 0xFF00_0000),
            z::TERM_PANEL,
        )
    }

    /// Effective cursor shape: unfocused terminals with a visible cursor always render as a crisp
    /// hollow outline ([`CursorShape::BlockHollow`]) regardless of the PTY's active shape.
    #[inline]
    fn effective_cursor_shape(&self, shape: CursorShape) -> CursorShape {
        if self.cursor_focused {
            shape
        } else {
            CursorShape::BlockHollow
        }
    }

    /// The cursor shape (`z::TERM_CURSOR = 0.03`), emitted AFTER row cell fills (`z::TERM_FILL`)
    /// and BEFORE style lines / glyph ink (`z::TERM_LINES`, `z::TERM_INK`) so translucent cursors
    /// blend cleanly over per-cell backgrounds under reverse-Z depth writing.
    fn cursor_shape(&self) -> Option<ShapeInstance> {
        let (cursor, head_col, span_cols) = self.resolved_cursor()?;
        let screen = self.screen;
        let (cw, ch) = self.cell;
        let color = if screen.cursor_color >> 24 != 0 {
            screen.cursor_color
        } else {
            screen.default_fg | 0xFF00_0000
        };
        let rgba = unpack_rgba(color);
        let (x, y) = (f32::from(head_col) * cw, f32::from(cursor.row) * ch);
        let span = f32::from(span_cols.max(1));
        match self.effective_cursor_shape(cursor.shape) {
            CursorShape::Block => Some(ShapeInstance::hard_rect(
                [x, y, span * cw, ch],
                rgba,
                z::TERM_CURSOR,
            )),
            CursorShape::BlockHollow => {
                let w = span * cw;
                let border_w = 1.0_f32.min(0.5 * w.min(ch)).max(0.0);
                Some(ShapeInstance::new(
                    [x, y, w, ch],
                    [0.0; 4],
                    rgba,
                    border_w,
                    0.0,
                    z::TERM_CURSOR,
                ))
            }
            CursorShape::Bar => Some(ShapeInstance::hard_rect(
                [x, y, 0.12 * cw, ch],
                rgba,
                z::TERM_CURSOR,
            )),
            CursorShape::Underline => Some(ShapeInstance::hard_rect(
                [x, y + 0.88 * ch, span * cw, 0.12 * ch],
                rgba,
                z::TERM_CURSOR,
            )),
        }
    }
}

/// What every row was laid out for: any change rebuilds them all.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Layout {
    screen_id: u64,
    cols: u16,
    rows: u16,
    default_bg: u32,
    /// Bits of `(cell_w, cell_h)` used for pixel-snapped fill rects and fitted outlines.
    cell_bits: [u32; 2],
    /// The atlas epoch, and the bits of the cell size and scale its tiles were baked at.
    tiles: Option<(u64, [u32; 3])>,
}

/// What is drawn around the rows: a change rebuilds only rows whose cursor or selection span changed.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Header {
    cursor: Cursor,
    cursor_visible: bool,
    cursor_focused: bool,
    default_fg: u32,
    cursor_color: u32,
    selection: Option<CellSelection>,
}

/// Everything the uploaded fills and `DerivedSlot`s depend on (intentionally excludes
/// `content_origin` and `group_id`, which update only the 80 B `ItemParamsGpu` with 0 slot bytes).
#[derive(Clone, Copy, Debug, PartialEq)]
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
                screen_id: screen.screen_id,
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
                cursor_focused: view.cursor_focused,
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
    /// Fixed-grid `cols`-long cached monochrome glyph instances (`stage_cells_cached.wgsl`);
    /// blank cells are [`CellInstance::zeroed`]; empty in `AnalyticSlug`.
    cached_ink: Vec<CellInstance>,
    /// Number of non-blank cached glyphs in [`Self::cached_ink`].
    cached_glyphs: u32,
    /// True when [`Self::cached_ink`] changed since the last `cached_buf` GPU sync.
    cached_dirty: bool,
    /// Compact non-blank overflow slots (`MODE_BITMAP` colour emoji or oversized analytic glyphs)
    /// for this row in `CachedAtlas` mode; empty in `AnalyticSlug`.
    overflow_ink: Vec<DerivedSlot>,
    /// Non-blank slots live for this row (analytic ink in `AnalyticSlug`, or `overflow_ink.len()`
    /// in `CachedAtlas`).
    field_slots: u32,
}

/// Scratch lists reused from frame to frame while planning (zero per-row heap allocations).
#[derive(Default)]
pub(super) struct CellScratch {
    /// One terminal row's fixed-grid `cols` slots staged before `DerivedField::write_slots_slice`
    /// (`AnalyticSlug`) or filtered into [`CachedRow::overflow_ink`] (`CachedAtlas`).
    pub row_slots: Vec<DerivedSlot>,
    /// Staging buffer for one rebuilt row's fills so unchanged fills skip `fills_buf` re-upload.
    pub row_fills: Vec<ShapeInstance>,
    /// Staging buffer for one rebuilt row's underline/strike lines.
    pub row_lines: Vec<ShapeInstance>,
    /// Staging buffer for one rebuilt row's fixed-grid cached glyphs.
    pub row_cached: Vec<CellInstance>,
    /// Flattened per-terminal hard-rect fills (`PANEL -> FILL -> CURSOR -> LINES`).
    pub fills: Vec<ShapeInstance>,
    /// Flattened per-terminal cached monochrome glyph instances (`CachedAtlas` multi-row upload).
    pub cached: Vec<CellInstance>,
    /// Flattened compact non-blank overflow slots across all rows (`CachedAtlas` only).
    pub overflow: Vec<DerivedSlot>,
    /// Reusable grapheme-cluster buffer for [`crate::batch::push_text_unified_with_scratch`].
    pub text_glyphs: Vec<glyph_font::ResolvedTextGlyph>,
}

/// Outcome of [`TermCache::update`].
pub(super) struct TermUpdateOutcome {
    /// `Some(rows_rebuilt)` when screen/cursor/selection/layout changed and buffers re-synced;
    /// `None` when the screen was unchanged (even if `ItemParamsGpu` shifted `content.xy`/`group`).
    pub rows_rebuilt: Option<u32>,
    /// Exact GPU sync stats from `DerivedFieldGpu::sync_field` (sub-range slot bytes & item bytes).
    pub sync_stats: SyncStats,
    /// Exact bytes uploaded to `fills_buf` during this update (`0` when fills/cursor unchanged).
    pub fills_bytes_uploaded: u64,
    /// Exact bytes uploaded to `cached_buf` during this update (`<= 1 row` on single-row edits).
    pub cached_bytes_uploaded: u64,
}

/// One window's terminal fills (`stage_shapes.wgsl` `SHAPE_MODE_HARD_RECT`) and unified
/// `DerivedField` + `DerivedFieldGpu` (fixed-grid `rows * cols` in `AnalyticSlug` for dirty-row
/// sub-range sync, or compacted sparse non-blank overflow slots in `CachedAtlas`), plus optional
/// lazy fixed-grid `CachedAtlas` monochrome instance buffer synced by dirty row sub-ranges.
pub(super) struct TermCache {
    /// `None` until the first update.
    shown: Option<Shown>,
    rows: Vec<CachedRow>,
    /// Per-terminal hard-rect fill buffer (`TERM_PANEL -> TERM_FILL -> TERM_CURSOR -> TERM_LINES`).
    pub fills_buf: GrowBuffer,
    pub fills_count: u32,
    /// Last uploaded panel/cursor hard rects for dirty-gating `fills_buf` uploads.
    last_panel_shape: Option<ShapeInstance>,
    last_cursor_shape: Option<Option<ShapeInstance>>,
    /// Where the cursor's instance sits in the last whole `fills_buf` upload (`None`: it held no
    /// cursor), so a cursor that alone moved is rewritten in place.
    cursor_slot: Option<u32>,
    fills_dirty: bool,
    /// Unified `DerivedField` (`rows * cols` fixed grid in `AnalyticSlug`, or compacted sparse
    /// overflow slots `0..field_non_blank` in `CachedAtlas`).
    pub field: DerivedField,
    pub field_gpu: DerivedFieldGpu,
    /// Whether `field_gpu` owns desktop `item_table` + `group_overrides` storage buffers.
    desktop_tables: bool,
    /// Latest `ItemParamsGpu` uploaded for item 0 (read by GLES 3.1 `GlesDrawUniform`).
    pub current_item: ItemParamsGpu,
    /// Total live slots drawn by `field_gpu` (`rows * cols` in `AnalyticSlug`; compact overflow
    /// count `field_non_blank` in `CachedAtlas`).
    pub grid_slots: u32,
    /// Total non-blank `DerivedSlot`s currently live in `field` (in `CachedAtlas`, this is the
    /// exact count of `MODE_BITMAP` colour emoji + oversized analytic overflow glyphs).
    pub field_non_blank: u32,
    /// True while `self.field` holds compacted sparse overflow slots (`CachedAtlas` mode) rather
    /// than a fixed `rows * cols` grid (`AnalyticSlug` mode).
    compact_overflow: bool,
    /// Last compact overflow slot stream uploaded to `self.field` (`CachedAtlas` mode), so pure
    /// ASCII row edits skip rewriting `self.field` and upload 0 slot bytes.
    last_overflow: Vec<DerivedSlot>,
    /// Lazy fixed-grid `rows * cols` cached monochrome glyph buffer (`None` in pure `AnalyticSlug`).
    pub cached_buf: Option<GrowBuffer>,
    /// Instance count drawn from `cached_buf` (`rows * cols` when `cached_non_blank > 0`, else `0`).
    pub cached_count: u32,
    /// Exact non-blank cached glyph count across all rows.
    cached_non_blank: u32,
    /// True whenever the entire `rows * cols` `cached_buf` needs a full upload (initial sync,
    /// resize, mode switch, epoch wrap, or recovery after an all-blank frame).
    cached_grid_dirty_all: bool,
    /// Wall-clock timestamp of the most recent render that drew this terminal.
    pub last_used_at: Instant,
}

impl TermCache {
    pub fn new(
        gpu: &GpuContext,
        layouts: &FieldLayouts,
        cols: u16,
        rows: u16,
        item: ItemParamsGpu,
        compact_overflow: bool,
        now: Instant,
    ) -> Self {
        let device = &gpu.device;
        let queue = &gpu.queue;
        let grid_len = usize::from(cols) * usize::from(rows);
        let initial_slots = if compact_overflow {
            64
        } else {
            grid_len.max(1)
        };
        let mut field =
            DerivedField::new_empty_with_capacity(initial_slots, TERM_BLOCK_SLOTS, &[item]);
        if !compact_overflow {
            field.resize(grid_len);
        }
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
            last_panel_shape: None,
            last_cursor_shape: None,
            cursor_slot: None,
            fills_dirty: true,
            field,
            field_gpu,
            desktop_tables: layouts.has_desktop_layouts(),
            current_item: item,
            grid_slots: if compact_overflow { 0 } else { grid_len as u32 },
            field_non_blank: 0,
            compact_overflow,
            last_overflow: Vec::new(),
            cached_buf: None,
            cached_count: 0,
            cached_non_blank: 0,
            cached_grid_dirty_all: true,
            last_used_at: now,
        }
    }

    /// Bring fills, `ItemParamsGpu`, and dirty `DerivedSlot` / `CachedAtlas` rows up to date.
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
        let compact = view.atlas.is_some() && cache_atlas.is_some();
        if self.shown == Some(want) && self.compact_overflow == compact {
            // Screen, cursor, selection, cell size, and cache epoch are unchanged. If `content.xy`
            // or `group_id` shifted, `sync_field` uploads ONLY the 80 B `ItemParamsGpu` row
            // (`slot_bytes_uploaded == 0`).
            let sync_stats = self
                .field_gpu
                .sync_field(&gpu.device, &gpu.queue, &self.field);
            return TermUpdateOutcome {
                rows_rebuilt: None,
                sync_stats,
                fills_bytes_uploaded: 0,
                cached_bytes_uploaded: 0,
            };
        }

        let mode_switched = self.compact_overflow != compact;
        let all = self.needs_every_row(view, &want) || mode_switched;
        self.compact_overflow = compact;
        if mode_switched {
            self.last_overflow.clear();
        }
        if all {
            self.cached_grid_dirty_all = true;
        }
        if !compact {
            let grid_len = usize::from(view.screen.cols) * usize::from(view.screen.rows);
            if self.field.glyph_count() as usize != grid_len {
                self.field.resize(grid_len);
            }
            self.grid_slots = grid_len as u32;
        }

        let rebuilt = self.rebuild_rows(view, all, compact, atlas, metrics, cache_atlas, scratch);
        let (fills_bytes_uploaded, cached_bytes_uploaded) =
            self.upload_fills_and_cached(gpu, view, rebuilt, mode_switched, scratch);
        let sync_stats = self
            .field_gpu
            .sync_field(&gpu.device, &gpu.queue, &self.field);
        self.shown = Some(want);

        TermUpdateOutcome {
            rows_rebuilt: Some(rebuilt),
            sync_stats,
            fills_bytes_uploaded,
            cached_bytes_uploaded,
        }
    }

    /// Total GPU buffer bytes owned by this terminal cache (`fills_buf` + `DerivedFieldGpu` slot
    /// chunks + desktop `item_table`/`group_overrides` + optional lazy `cached_buf`).
    pub fn buffer_bytes(&self) -> u64 {
        let slot_bytes: u64 = self
            .field_gpu
            .storage()
            .chunks()
            .iter()
            .map(|c| c.buffer.size())
            .sum();
        let desktop_table_bytes = if self.desktop_tables {
            let item_bytes = (self.field.item_table().len().max(1) as u64)
                * (std::mem::size_of::<ItemParamsGpu>() as u64);
            let override_bytes =
                (self.field.group_overrides().len() as u64) * (std::mem::size_of::<u32>() as u64);
            item_bytes + override_bytes
        } else {
            0
        };
        self.fills_buf.cap
            + slot_bytes
            + desktop_table_bytes
            + self.cached_buf.as_ref().map_or(0, |b| b.cap)
    }

    /// Collect `(chunk, chunk-local range)` slices covering `0..self.grid_slots`.
    #[cfg(test)]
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

    #[expect(
        clippy::too_many_arguments,
        reason = "rebuilds dirty rows across fills, lines, fixed-grid cached glyphs, and fixed/compact field slots"
    )]
    fn rebuild_rows(
        &mut self,
        view: &TermView<'_>,
        all: bool,
        compact_overflow: bool,
        atlas: &mut FontAtlas,
        metrics: &StageFontMetrics,
        mut cache_atlas: Option<&mut GlyphCacheAtlas>,
        scratch: &mut CellScratch,
    ) -> u32 {
        let block_cursor = view.resolved_cursor().filter(|&(c, head_col, _)| {
            if view.effective_cursor_shape(c.shape) != CursorShape::Block {
                return false;
            }
            // Only cells with drawable ink or underline/strikethrough rules are affected by
            // block-cursor foreground inversion; blank cells skip row rebuilds on focus toggles.
            let cols = usize::from(view.screen.cols);
            let idx = usize::from(c.row) * cols + usize::from(head_col);
            view.screen.cells.get(idx).is_some_and(|cell| {
                let has_glyph = cell.width != 0 && cell.content != 0 && cell.content != 0x20;
                let cell_attrs = view.screen.style(cell.style).attrs;
                let has_line = term_cells::attrs::underline(cell_attrs)
                    != term_cells::attrs::UNDERLINE_NONE
                    || (cell_attrs & term_cells::attrs::STRIKE) != 0;
                has_glyph || has_line
            })
        });
        let cols = usize::from(view.screen.cols);
        let want_rows = usize::from(view.screen.rows);
        if self.rows.len() != want_rows {
            self.rows.resize_with(want_rows, CachedRow::default);
            self.fills_dirty = true;
            self.cached_grid_dirty_all = true;
        }
        let mut rebuilt = 0;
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
            let direct_cached = self.cached_grid_dirty_all || row.row_gen != row_gen;
            let cached_arg = match (view.atlas, cache_atlas.as_deref_mut()) {
                (Some(pass), Some(ca)) if direct_cached => {
                    Some((ca, pass.scale, &mut row.cached_ink))
                }
                (Some(pass), Some(ca)) => Some((ca, pass.scale, &mut scratch.row_cached)),
                _ => {
                    row.cached_ink.clear();
                    row.cached_glyphs = 0;
                    row.cached_dirty = false;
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
                &mut scratch.row_fills,
                &mut scratch.row_lines,
                &mut scratch.row_slots,
                cached_arg,
            );
            if bytemuck::cast_slice::<ShapeInstance, u8>(&row.fills)
                != bytemuck::cast_slice::<ShapeInstance, u8>(&scratch.row_fills)
            {
                row.fills.clear();
                row.fills.extend_from_slice(&scratch.row_fills);
                self.fills_dirty = true;
            }
            if bytemuck::cast_slice::<ShapeInstance, u8>(&row.lines)
                != bytemuck::cast_slice::<ShapeInstance, u8>(&scratch.row_lines)
            {
                row.lines.clear();
                row.lines.extend_from_slice(&scratch.row_lines);
                self.fills_dirty = true;
            }
            if compact_overflow {
                if direct_cached {
                    row.cached_dirty = true;
                } else if bytemuck::cast_slice::<CellInstance, u8>(&row.cached_ink)
                    != bytemuck::cast_slice::<CellInstance, u8>(&scratch.row_cached)
                {
                    row.cached_ink.clear();
                    row.cached_ink.extend_from_slice(&scratch.row_cached);
                    row.cached_dirty = true;
                }
                row.cached_glyphs = row_stats.cached_glyphs;
                // `DerivedSlot::cell` is self-positioned by `(x, row)`: compact only the actual
                // non-blank overflow cells (`MODE_BITMAP` colour emoji / oversized glyphs) instead
                // of streaming `rows * cols` blank slots through `glyph_field_derived.wgsl`.
                row.overflow_ink.clear();
                if row_stats.field_slots > 0 {
                    row.overflow_ink.extend(
                        scratch
                            .row_slots
                            .iter()
                            .copied()
                            .filter(|s| s.glyph_id() != 0),
                    );
                }
                row.field_slots = row.overflow_ink.len() as u32;
            } else {
                row.overflow_ink.clear();
                // Zero-alloc in-place sub-range write into the fixed-grid `DerivedField`.
                if !scratch.row_slots.is_empty() {
                    self.field
                        .write_slots_slice((r * cols) as u32, &scratch.row_slots);
                }
                row.field_slots = row_stats.field_slots;
            }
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
        rebuilt: u32,
        mode_switched: bool,
        scratch: &mut CellScratch,
    ) -> (u64, u64) {
        let (device, queue) = (&gpu.device, &gpu.queue);
        let panel_shape = view.panel_shape();
        let cursor_shape = view.cursor_shape();
        let panel_changed = self
            .last_panel_shape
            .as_ref()
            .is_none_or(|prev| bytemuck::bytes_of(prev) != bytemuck::bytes_of(&panel_shape));
        let cursor_changed = match (self.last_cursor_shape.as_ref(), cursor_shape.as_ref()) {
            (None, _) => true,
            (Some(None), None) => false,
            (Some(Some(prev)), Some(cur)) => bytemuck::bytes_of(prev) != bytemuck::bytes_of(cur),
            _ => true,
        };
        let need_fills_upload = self.fills_dirty || panel_changed || cursor_changed;

        let CellScratch {
            fills,
            cached,
            overflow,
            ..
        } = scratch;

        let mut fills_bytes_uploaded = 0u64;
        // The cursor alone moved or changed (a cursor key in an editor, a blink): its one
        // instance is rewritten where it sits. Rebuilding the buffer for it re-uploaded every
        // background span of the terminal, 150 KB for a full-screen TUI with coloured cells.
        let cursor_in_place = match (self.cursor_slot, cursor_shape.as_ref()) {
            (Some(slot), Some(cursor)) if !self.fills_dirty && !panel_changed && cursor_changed => {
                let raw = bytemuck::bytes_of(cursor);
                queue.write_buffer(&self.fills_buf.buf, u64::from(slot) * raw.len() as u64, raw);
                fills_bytes_uploaded = raw.len() as u64;
                self.last_cursor_shape = Some(cursor_shape);
                true
            }
            _ => false,
        };
        if need_fills_upload && !cursor_in_place {
            fills.clear();
            // Strictly back-to-front hard-rect order:
            // TERM_PANEL (0.0) -> TERM_FILL (0.02) -> TERM_CURSOR (0.03) -> TERM_LINES (0.035).
            // Terminal ink (`DerivedField` or `CachedAtlas`) draws immediately after at `0.04`.
            fills.push(panel_shape);
            for row in &self.rows {
                fills.extend_from_slice(&row.fills);
            }
            self.cursor_slot = cursor_shape.is_some().then_some(fills.len() as u32);
            if let Some(cursor) = cursor_shape {
                fills.push(cursor);
            }
            for row in &self.rows {
                fills.extend_from_slice(&row.lines);
            }
            let raw = bytemuck::cast_slice(fills);
            self.fills_buf.write(device, queue, raw);
            fills_bytes_uploaded = raw.len() as u64;
            self.fills_count = fills.len() as u32;
            self.last_panel_shape = Some(panel_shape);
            self.last_cursor_shape = Some(cursor_shape);
            self.fills_dirty = false;
        }

        let mut cached_bytes_uploaded = 0u64;
        if self.compact_overflow {
            if rebuilt > 0 || mode_switched {
                overflow.clear();
                let mut cached_non_blank = 0u32;
                for row in &self.rows {
                    cached_non_blank += row.cached_glyphs;
                    overflow.extend_from_slice(&row.overflow_ink);
                }
                self.cached_non_blank = cached_non_blank;
                let field_non_blank = overflow.len() as u32;
                self.field_non_blank = field_non_blank;
                self.grid_slots = field_non_blank;
                if mode_switched || self.last_overflow != *overflow {
                    self.field.resize(overflow.len());
                    if !overflow.is_empty() {
                        self.field.write_slots_slice(0, overflow);
                    }
                    self.last_overflow.clear();
                    self.last_overflow.extend_from_slice(overflow);
                }
            }

            let cols = usize::from(view.screen.cols);
            let grid_len = self.rows.len() * cols;
            if self.cached_non_blank == 0 || grid_len == 0 {
                self.cached_count = 0;
                self.cached_grid_dirty_all = true;
                for row in &mut self.rows {
                    row.cached_dirty = false;
                }
            } else {
                self.cached_count = grid_len as u32;
                let grid_bytes = (grid_len * std::mem::size_of::<CellInstance>()) as u64;
                let needs_full = self.cached_grid_dirty_all
                    || self.cached_buf.as_ref().is_none_or(|b| b.cap < grid_bytes);
                if needs_full {
                    cached.clear();
                    cached.reserve(grid_len);
                    for row in &mut self.rows {
                        cached.extend_from_slice(&row.cached_ink);
                        row.cached_dirty = false;
                    }
                    let raw = bytemuck::cast_slice(cached);
                    let cbuf = self.cached_buf.get_or_insert_with(|| {
                        GrowBuffer::new(
                            device,
                            "glyph-compose terminal cached cells",
                            wgpu::BufferUsages::VERTEX,
                            grid_bytes.max(4 * 1024),
                        )
                    });
                    cbuf.write(device, queue, raw);
                    cached_bytes_uploaded = raw.len() as u64;
                    self.cached_grid_dirty_all = false;
                } else if let Some(cbuf) = self.cached_buf.as_ref() {
                    let row_bytes = cols * std::mem::size_of::<CellInstance>();
                    let mut r = 0usize;
                    while r < self.rows.len() {
                        if !self.rows[r].cached_dirty {
                            r += 1;
                            continue;
                        }
                        let start = r;
                        while r < self.rows.len() && self.rows[r].cached_dirty {
                            self.rows[r].cached_dirty = false;
                            r += 1;
                        }
                        let byte_off = (start * row_bytes) as u64;
                        if r == start + 1 {
                            let raw = bytemuck::cast_slice(&self.rows[start].cached_ink);
                            if !raw.is_empty() {
                                queue.write_buffer(&cbuf.buf, byte_off, raw);
                                cached_bytes_uploaded += raw.len() as u64;
                            }
                        } else {
                            cached.clear();
                            for row in &self.rows[start..r] {
                                cached.extend_from_slice(&row.cached_ink);
                            }
                            let raw = bytemuck::cast_slice(cached);
                            if !raw.is_empty() {
                                queue.write_buffer(&cbuf.buf, byte_off, raw);
                                cached_bytes_uploaded += raw.len() as u64;
                            }
                        }
                    }
                }
            }
        } else {
            self.cached_count = 0;
            self.cached_non_blank = 0;
            self.cached_grid_dirty_all = true;
            if rebuilt > 0 || mode_switched {
                let mut field_non_blank = 0u32;
                for row in &self.rows {
                    field_non_blank += row.field_slots;
                }
                self.field_non_blank = field_non_blank;
            }
        }

        (fills_bytes_uploaded, cached_bytes_uploaded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::batch::SHAPE_MODE_HARD_RECT;
    use term_cells::{rgb, Cell};

    fn make_view<'a>(screen: &'a Screen, cell: (f32, f32)) -> TermView<'a> {
        TermView {
            screen,
            cell,
            content_origin: (0.0, 0.0),
            group_id: 0,
            cursor_visible: true,
            cursor_focused: true,
            selection: None,
            atlas: None,
        }
    }

    #[test]
    fn resolved_cursor_honors_wide_tail_and_wide_head_and_clamps_col_zero() {
        let mut screen = Screen::new(8, 2);
        screen.row_mut(0)[2] = Cell {
            content: '漢' as u32,
            width: 2,
            ..Cell::BLANK
        };
        screen.row_mut(0)[3] = Cell {
            content: 0,
            width: 0,
            ..Cell::BLANK
        };

        // Explicit `wide_tail: true` snaps left to `col - 1` with `span_cols = 2`, even on a row
        // without a wide spacer cell.
        screen.cursor = Cursor {
            col: 5,
            row: 1,
            visible: true,
            shape: CursorShape::BlockHollow,
            blink: false,
            wide_tail: true,
        };
        let (c, head, span) = make_view(&screen, (10.0, 20.0))
            .resolved_cursor()
            .expect("visible cursor");
        assert_eq!((c.col, head, span), (5, 4, 2));

        // `wide_tail: true` at `col == 0` must not underflow; falls back to narrow span.
        screen.cursor = Cursor {
            col: 0,
            row: 1,
            visible: true,
            shape: CursorShape::BlockHollow,
            blink: false,
            wide_tail: true,
        };
        let (_, head0, span0) = make_view(&screen, (10.0, 20.0))
            .resolved_cursor()
            .expect("visible cursor at col 0");
        assert_eq!((head0, span0), (0, 1));

        // Wide head (`width == 2`) with `wide_tail: false` spans 2 cols from head.
        screen.cursor = Cursor {
            col: 2,
            row: 0,
            visible: true,
            shape: CursorShape::Block,
            blink: false,
            wide_tail: false,
        };
        let (_, head_w, span_w) = make_view(&screen, (10.0, 20.0))
            .resolved_cursor()
            .expect("wide head cursor");
        assert_eq!((head_w, span_w), (2, 2));

        // Wide spacer (`width == 0` after `width == 2`) still snaps left even if `wide_tail` is false.
        screen.cursor.col = 3;
        let (_, head_t, span_t) = make_view(&screen, (10.0, 20.0))
            .resolved_cursor()
            .expect("wide tail spacer cursor");
        assert_eq!((head_t, span_t), (2, 2));
    }

    #[test]
    fn cursor_shape_emits_hollow_outline_for_block_hollow_and_spans_wide_tail() {
        let mut screen = Screen::new(8, 2);
        screen.cursor_color = rgb(255, 180, 40);
        let cw = 12.0;
        let ch = 24.0;

        // Narrow BlockHollow: transparent fill, 1px crisp border, standard SDF rect mode (0.0).
        screen.cursor = Cursor {
            col: 2,
            row: 1,
            visible: true,
            shape: CursorShape::BlockHollow,
            blink: false,
            wide_tail: false,
        };
        let hollow = make_view(&screen, (cw, ch))
            .cursor_shape()
            .expect("hollow cursor shape");
        assert_eq!(hollow.rect, [2.0 * cw, ch, cw, ch]);
        assert_eq!(hollow.fill, [0.0; 4]);
        assert_eq!(hollow.border, unpack_rgba(screen.cursor_color));
        assert_eq!(hollow.style, [1.0, 0.0, z::TERM_CURSOR, 0.0]);

        // Wide-tail BlockHollow: snaps left by 1 column and spans 2 columns.
        screen.cursor = Cursor {
            col: 4,
            row: 0,
            visible: true,
            shape: CursorShape::BlockHollow,
            blink: false,
            wide_tail: true,
        };
        let hollow_wide = make_view(&screen, (cw, ch))
            .cursor_shape()
            .expect("wide hollow cursor shape");
        assert_eq!(hollow_wide.rect, [3.0 * cw, 0.0, 2.0 * cw, ch]);
        assert_eq!(hollow_wide.fill, [0.0; 4]);
        assert_eq!(hollow_wide.border, unpack_rgba(screen.cursor_color));
        assert_eq!(hollow_wide.style, [1.0, 0.0, z::TERM_CURSOR, 0.0]);

        // Solid Block uses hard-rect mode with filled color.
        screen.cursor.shape = CursorShape::Block;
        let solid_wide = make_view(&screen, (cw, ch))
            .cursor_shape()
            .expect("wide solid cursor shape");
        assert_eq!(solid_wide.rect, [3.0 * cw, 0.0, 2.0 * cw, ch]);
        assert_eq!(solid_wide.fill, unpack_rgba(screen.cursor_color));
        assert_eq!(
            solid_wide.style,
            [0.0, 0.0, z::TERM_CURSOR, SHAPE_MODE_HARD_RECT]
        );
    }

    #[test]
    fn unfocused_cursor_always_emits_hollow_outline_for_all_shapes_and_invalidates_header() {
        let mut screen = Screen::new(8, 2);
        screen.default_fg = rgb(210, 225, 240);
        screen.cursor_color = rgb(255, 180, 40);
        let cw = 12.0;
        let ch = 24.0;

        // Every cursor shape renders as a 1px crisp hollow outline when `cursor_focused` is false.
        for shape in [
            CursorShape::Block,
            CursorShape::BlockHollow,
            CursorShape::Bar,
            CursorShape::Underline,
        ] {
            screen.cursor = Cursor {
                col: 2,
                row: 1,
                visible: true,
                shape,
                blink: false,
                wide_tail: false,
            };
            let mut view = make_view(&screen, (cw, ch));
            let focused_shown = Shown::new(&view);
            view.cursor_focused = false;
            let unfocused_shown = Shown::new(&view);
            assert_ne!(
                focused_shown, unfocused_shown,
                "Header must distinguish cursor_focused for {shape:?}"
            );
            assert_eq!(
                focused_shown.layout, unfocused_shown.layout,
                "focus toggle must not invalidate terminal layout"
            );

            let out = view
                .cursor_shape()
                .expect("unfocused visible cursor must emit hollow outline");
            assert_eq!(out.rect, [2.0 * cw, ch, cw, ch], "shape={shape:?}");
            assert_eq!(out.fill, [0.0; 4], "shape={shape:?}");
            assert_eq!(out.border, unpack_rgba(screen.cursor_color));
            assert_eq!(out.style, [1.0, 0.0, z::TERM_CURSOR, 0.0]);
        }

        // Wide glyphs span both columns even when unfocused on Bar/Underline/Block.
        screen.row_mut(0)[3] = Cell {
            content: '漢' as u32,
            width: 2,
            ..Cell::BLANK
        };
        screen.row_mut(0)[4] = Cell {
            content: 0,
            width: 0,
            ..Cell::BLANK
        };
        screen.cursor = Cursor {
            col: 4,
            row: 0,
            visible: true,
            shape: CursorShape::Bar,
            blink: false,
            wide_tail: true,
        };
        let mut wide_view = make_view(&screen, (cw, ch));
        wide_view.cursor_focused = false;
        let wide_hollow = wide_view
            .cursor_shape()
            .expect("unfocused wide cursor shape");
        assert_eq!(wide_hollow.rect, [3.0 * cw, 0.0, 2.0 * cw, ch]);
        assert_eq!(wide_hollow.fill, [0.0; 4]);
        assert_eq!(wide_hollow.style, [1.0, 0.0, z::TERM_CURSOR, 0.0]);

        // Unset `cursor_color` (alpha 0) falls back to `default_fg | 0xFF00_0000`.
        screen.cursor_color = 0;
        let fallback = make_view(&screen, (cw, ch));
        let fallback_unfocused = TermView {
            cursor_focused: false,
            ..fallback
        };
        let out_fb = fallback_unfocused
            .cursor_shape()
            .expect("fallback color cursor");
        assert_eq!(out_fb.border, unpack_rgba(screen.default_fg | 0xFF00_0000));

        // Hidden cursor stays hidden even when unfocused.
        let mut hidden_view = make_view(&screen, (cw, ch));
        hidden_view.cursor_visible = false;
        hidden_view.cursor_focused = false;
        assert!(hidden_view.cursor_shape().is_none());
        screen.cursor.visible = false;
        let mut pty_hidden = make_view(&screen, (cw, ch));
        pty_hidden.cursor_focused = false;
        assert!(pty_hidden.cursor_shape().is_none());
    }
}
