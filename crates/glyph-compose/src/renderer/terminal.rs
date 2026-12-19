//! One window's terminal cells: cached per row, rebuilt only where the screen changed, and
//! uploaded only when something did.

use glyph_font::GlyphCacheAtlas;
use glyph_gpu::gpu::GpuContext;
use term_cells::{Cursor, CursorShape, Screen};

use super::{partition_cached_cells, AtlasPass, GrowBuffer};
use crate::batch::{z, CellInstance, StageFont, KIND_FILL};
use crate::frame::{CellSelection, RowSelection};

/// A terminal as its window shows it this frame.
pub(super) struct TermView<'a> {
    pub screen: &'a Screen,
    /// Logical pixels per cell, never negative.
    pub cell: (f32, f32),
    pub cursor_visible: bool,
    /// Optional active text selection highlight (rebuilds only affected rows).
    pub selection: Option<CellSelection>,
    /// The coverage atlas its glyphs come from (`None`: analytic).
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

    /// The opaque terminal panel behind every row (`z::TERM_PANEL = 0.0`).
    fn push_panel(&self, out: &mut Vec<CellInstance>) {
        let screen = self.screen;
        out.push(CellInstance::fill(
            [0.0, 0.0, f32::from(screen.cols), f32::from(screen.rows)],
            screen.default_bg | 0xFF00_0000,
            z::TERM_PANEL,
        ));
    }

    /// The cursor fill (`z::TERM_CURSOR = 0.03`), emitted AFTER row cell fills (`z::TERM_FILL`)
    /// and BEFORE style lines / glyph ink (`z::TERM_LINES`, `z::TERM_INK`) so translucent cursors
    /// blend cleanly over per-cell backgrounds under reverse-Z depth writing.
    fn push_cursor(&self, out: &mut Vec<CellInstance>) {
        let Some((cursor, head_col, span_cols)) = self.resolved_cursor() else {
            return;
        };
        let screen = self.screen;
        let color = if screen.cursor_color >> 24 != 0 {
            screen.cursor_color
        } else {
            screen.default_fg | 0xFF00_0000
        };
        let (x, y) = (f32::from(head_col), f32::from(cursor.row));
        let span = f32::from(span_cols.max(1));
        let rect = match cursor.shape {
            CursorShape::Block => [x, y, span, 1.0],
            CursorShape::Bar => [x, y, 0.12, 1.0],
            CursorShape::Underline => [x, y + 0.88, span, 0.12],
        };
        out.push(CellInstance::fill(rect, color, z::TERM_CURSOR));
    }
}

/// What every row was laid out for: any change rebuilds them all.
#[derive(Clone, Copy, PartialEq)]
struct Layout {
    cols: u16,
    rows: u16,
    default_bg: u32,
    /// Bits of `(cell_w, cell_h)` used for aspect-fitted outline glyph placement.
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

/// Everything the uploaded cells depend on.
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
    fills: Vec<CellInstance>,
    /// Style lines (`z::TERM_LINES`) and cached/analytic ink (`z::TERM_INK`), drawn after the cursor.
    ink: Vec<CellInstance>,
    /// Oversized glyphs and colour-emoji bitmaps (`MODE_BITMAP`) drawn via `stage_cells.wgsl`.
    overflow: Vec<CellInstance>,
}

/// Cell lists reused from frame to frame while planning.
#[derive(Default)]
pub(super) struct CellScratch {
    /// Cells not yet split into atlas tiles and analytic glyphs.
    pub raw: Vec<CellInstance>,
    pub cells: Vec<CellInstance>,
    pub overflow: Vec<CellInstance>,
}

/// One window's terminal cells on the GPU, and the rows they were gathered from.
pub(super) struct TermCache {
    /// `None` until the first update.
    shown: Option<Shown>,
    rows: Vec<CachedRow>,
    pub buf: GrowBuffer,
    pub count: u32,
    pub overflow_buf: Option<GrowBuffer>,
    pub overflow_count: u32,
    pub last_used: u64,
}

impl TermCache {
    pub fn new(device: &wgpu::Device) -> Self {
        Self {
            shown: None,
            rows: Vec::new(),
            buf: GrowBuffer::new(
                device,
                "glyph-compose terminal cells",
                wgpu::BufferUsages::VERTEX,
                16 * 1024,
            ),
            count: 0,
            overflow_buf: None,
            overflow_count: 0,
            last_used: 0,
        }
    }

    /// Bring the uploaded cells up to date with `view`. Returns how many rows were rebuilt, or
    /// `None` when they already showed it and nothing was uploaded.
    pub fn update(
        &mut self,
        gpu: &GpuContext,
        view: &TermView<'_>,
        font: &mut StageFont,
        atlas: Option<&mut GlyphCacheAtlas>,
        scratch: &mut CellScratch,
    ) -> Option<u32> {
        let want = Shown::new(view);
        if self.shown == Some(want) {
            return None;
        }
        let all = self.needs_every_row(view, &want);
        let rebuilt = self.rebuild_rows(view, all, font, atlas, &mut scratch.raw);
        self.upload(gpu, view, scratch);
        self.shown = Some(want);
        Some(rebuilt)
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
        font: &mut StageFont,
        mut atlas: Option<&mut GlyphCacheAtlas>,
        raw: &mut Vec<CellInstance>,
    ) -> u32 {
        let block_cursor = view
            .resolved_cursor()
            .filter(|(c, _, _)| c.shape == CursorShape::Block);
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
            raw.clear();
            font.build_terminal_row_fitted(
                view.screen,
                r,
                Some(view.cell),
                block_cursor_col,
                selected_row,
                raw,
            );
            row.fills.clear();
            row.ink.clear();
            row.overflow.clear();
            // Split pre-cursor cell background fills (`z::TERM_FILL`) from post-cursor style lines
            // and ink so upload emits strictly back-to-front: PANEL -> FILL -> CURSOR -> LINES/INK.
            let mut write = 0usize;
            for read in 0..raw.len() {
                let inst = raw[read];
                if inst.kind == KIND_FILL && inst.z < z::TERM_CURSOR {
                    row.fills.push(inst);
                } else {
                    raw[write] = inst;
                    write += 1;
                }
            }
            raw.truncate(write);
            if let (Some(pass), Some(atlas)) = (view.atlas, atlas.as_deref_mut()) {
                partition_cached_cells(
                    raw,
                    view.cell,
                    pass.scale,
                    &font.atlas,
                    atlas,
                    &mut row.ink,
                    &mut row.overflow,
                );
            } else {
                row.ink.extend_from_slice(raw);
            }
            row.row_gen = row_gen;
            row.block_cursor_col = block_cursor_col;
            row.selected_row = selected_row;
            rebuilt += 1;
        }
        rebuilt
    }

    fn upload(&mut self, gpu: &GpuContext, view: &TermView<'_>, scratch: &mut CellScratch) {
        let CellScratch {
            cells, overflow, ..
        } = scratch;
        cells.clear();
        overflow.clear();
        // Strictly back-to-front depth order: panel (0.0) -> cell fills (0.02) -> cursor (0.03)
        // -> lines (0.035) & ink (0.04).
        view.push_panel(cells);
        for row in &self.rows {
            cells.extend_from_slice(&row.fills);
        }
        view.push_cursor(cells);
        for row in &self.rows {
            cells.extend_from_slice(&row.ink);
            overflow.extend_from_slice(&row.overflow);
        }
        let (device, queue) = (&gpu.device, &gpu.queue);
        self.buf.write(device, queue, bytemuck::cast_slice(cells));
        self.count = cells.len() as u32;
        self.overflow_count = overflow.len() as u32;
        if !overflow.is_empty() {
            self.overflow_buf
                .get_or_insert_with(|| {
                    GrowBuffer::new(
                        device,
                        "glyph-compose terminal overflow cells",
                        wgpu::BufferUsages::VERTEX,
                        1024,
                    )
                })
                .write(device, queue, bytemuck::cast_slice(overflow));
        }
    }
}
