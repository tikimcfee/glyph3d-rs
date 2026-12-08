//! Per-terminal GPU state: cell buffers and uniforms, dirty-row uploads, far-LOD tint.

use crate::WorldRect;
use bytemuck::{Pod, Zeroable};
use glam::Vec2;
use term_cells::Screen;

use crate::cell::{
    apply_hover_link_to_cell, apply_selection_to_cell, dirty_row_ranges_with_overlays,
    pack_cell_resolved, snap_row_span_to_wide, CellGpu, CellLinkHover, CellSelection,
};
use crate::metrics::sanitize_scale;

use super::cursor::{pack_cursor_flags, resolved_cursor_cell};
use super::{TerminalDraw, UploadStats, WallRenderer};

/// Per-terminal uniform block (`TerminalUniform` in `wall_cells.wgsl`, 80 B).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct TerminalUniform {
    origin: [f32; 2],
    z: f32,
    focused: u32,
    cols: u32,
    rows: u32,
    default_bg: u32,
    panel_opacity: f32,
    cursor_col: u32,
    cursor_row: u32,
    cursor_flags: u32,
    border_override: u32,
    scale: f32,
    cursor_color: u32,
    far_tint: u32,
    square_top: u32,
    /// The panel's world size as the wall frames it (`0` = the screen's own).
    panel_size: [f32; 2],
    /// Optional scale factor for panel padding (`0` = use `scale`).
    panel_pad_scale: f32,
    _pad3: u32,
}

pub(super) struct TerminalGpu {
    pub(super) cols: u16,
    pub(super) rows: u16,
    uploaded_gen: u64,
    uploaded_selection: Option<CellSelection>,
    uploaded_hover_link: Option<CellLinkHover>,
    pub(super) force_repack: bool,
    far_tint: u32,
    far_tint_gen: Option<u64>,
    pub(super) row_has_bg: Vec<bool>,
    pub(super) has_any_bg: bool,
    last_uniform: Option<[u8; std::mem::size_of::<TerminalUniform>()]>,
    uniform_buf: wgpu::Buffer,
    cells_buf: wgpu::Buffer,
    pub(super) bind_group: wgpu::BindGroup,
}

/// Compute packed sRGB RGBA8 mean-ink wash over a terminal's panel for far-zoom LOD
/// (`row_px < show_glyphs_px`), matching `GlyphFarLod` (`[lod] backdrop_gain = 0.7`).
/// Returns `0` when the terminal has no non-blank cells (panel draws pure `default_bg`).
fn compute_far_tint(screen: &Screen, gain: f32) -> u32 {
    let total = usize::from(screen.cols) * usize::from(screen.rows);
    if total == 0 || !gain.is_finite() || gain <= 0.0 {
        return 0;
    }
    const GLYPH_FILL: f32 = 0.30;
    let mut r_sum = 0.0f32;
    let mut g_sum = 0.0f32;
    let mut b_sum = 0.0f32;
    let mut weight_sum = 0.0f32;
    for cell in &screen.cells {
        if cell.width == 0 {
            continue;
        }
        let span = f32::from(cell.width);
        let bg_a = (cell.bg >> 24) & 0xFF;
        if bg_a != 0 {
            let w = span * (bg_a as f32 / 255.0);
            r_sum += (cell.bg & 0xFF) as f32 * w;
            g_sum += ((cell.bg >> 8) & 0xFF) as f32 * w;
            b_sum += ((cell.bg >> 16) & 0xFF) as f32 * w;
            weight_sum += w;
        }
        if cell.content != 0 && cell.content != u32::from(b' ') {
            let fg_a = (cell.fg >> 24) & 0xFF;
            if fg_a != 0 {
                let w = span * GLYPH_FILL * (fg_a as f32 / 255.0);
                r_sum += (cell.fg & 0xFF) as f32 * w;
                g_sum += ((cell.fg >> 8) & 0xFF) as f32 * w;
                b_sum += ((cell.fg >> 16) & 0xFF) as f32 * w;
                weight_sum += w;
            }
        }
    }
    if weight_sum <= 0.0 {
        return 0;
    }
    let r = (r_sum / weight_sum).clamp(0.0, 255.0).round() as u32;
    let g = (g_sum / weight_sum).clamp(0.0, 255.0).round() as u32;
    let b = (b_sum / weight_sum).clamp(0.0, 255.0).round() as u32;
    let cover = (weight_sum / total as f32).min(1.0);
    let a = ((cover * gain).clamp(0.0, 1.0) * 255.0).round() as u32;
    if a == 0 {
        return 0;
    }
    r | (g << 8) | (b << 16) | (a << 24)
}

impl WallRenderer {
    /// Release cached GPU buffers for a closed terminal.
    pub fn remove_terminal(&mut self, id: u64) -> bool {
        self.terminals.remove(&id).is_some()
    }

    /// Retain only cached terminal GPU entries matching `keep`, freeing all others.
    pub fn retain_terminals(&mut self, mut keep: impl FnMut(u64) -> bool) {
        self.terminals.retain(|&id, _| keep(id));
    }

    /// Number of terminals currently cached on the GPU.
    pub fn cached_terminal_count(&self) -> usize {
        self.terminals.len()
    }

    /// Number of terminals culled as off-screen on the most recent [`Self::prepare`].
    pub fn last_culled_terminals(&self) -> usize {
        self.last_culled_terminals
    }

    /// Number of visible terminals drawn as panel-only far-LOD on the most recent [`Self::prepare`].
    pub fn last_far_lod_terminals(&self) -> usize {
        self.last_far_lod_terminals
    }

    pub(super) fn sync_terminal(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        draw: &TerminalDraw<'_>,
        far_lod: bool,
        stats: &mut UploadStats,
    ) {
        let screen = draw.screen;
        let cols = screen.cols;
        let rows = screen.rows;
        let cell_count = usize::from(cols) * usize::from(rows);
        assert_eq!(
            screen.cells.len(),
            cell_count,
            "terminal {}: screen.cells.len() ({}) != cols*rows ({cell_count})",
            draw.id,
            screen.cells.len()
        );
        assert_eq!(
            screen.row_gen.len(),
            usize::from(rows),
            "terminal {}: screen.row_gen.len() ({}) != rows ({rows})",
            draw.id,
            screen.row_gen.len()
        );

        let needs_alloc = match self.terminals.get(&draw.id) {
            Some(existing) => existing.cols != cols || existing.rows != rows,
            None => true,
        };

        if needs_alloc {
            let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("wall terminal uniform"),
                size: std::mem::size_of::<TerminalUniform>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let min_slots = cell_count.max(1);
            let cells_buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("wall terminal cells"),
                size: (min_slots * std::mem::size_of::<CellGpu>()) as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("wall terminal bg"),
                layout: &self.term_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: uniform_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: cells_buf.as_entire_binding(),
                    },
                ],
            });
            self.terminals.insert(
                draw.id,
                TerminalGpu {
                    cols,
                    rows,
                    uploaded_gen: 0,
                    uploaded_selection: None,
                    uploaded_hover_link: None,
                    force_repack: true,
                    far_tint: 0,
                    far_tint_gen: None,
                    row_has_bg: vec![false; usize::from(rows)],
                    has_any_bg: false,
                    last_uniform: None,
                    uniform_buf,
                    cells_buf,
                    bind_group,
                },
            );
        }

        let gpu = self
            .terminals
            .get_mut(&draw.id)
            .expect("terminal GPU state just inserted");

        let far_tint = if far_lod {
            if gpu.far_tint_gen != Some(screen.generation) {
                gpu.far_tint = compute_far_tint(screen, self.style.far_backdrop_gain);
                gpu.far_tint_gen = Some(screen.generation);
            }
            gpu.far_tint
        } else {
            0
        };

        let (cursor_col, cursor_span) = resolved_cursor_cell(screen);
        let term_uniform = TerminalUniform {
            origin: draw.position.to_array(),
            z: draw.z,
            focused: u32::from(draw.focused),
            cols: u32::from(cols),
            rows: u32::from(rows),
            default_bg: screen.default_bg,
            panel_opacity: draw.panel_opacity.unwrap_or(self.style.panel_opacity),
            cursor_col: u32::from(cursor_col),
            cursor_row: u32::from(screen.cursor.row),
            cursor_flags: pack_cursor_flags(draw, self.cursor_blink.visible, cursor_span),
            border_override: draw.border_color.unwrap_or(0),
            scale: sanitize_scale(draw.scale),
            cursor_color: screen.cursor_color,
            far_tint,
            square_top: u32::from(draw.square_top),
            panel_size: draw
                .frame_size
                .map_or([0.0; 2], |s| [s.x.max(0.0), s.y.max(0.0)]),
            panel_pad_scale: draw.frame_pad_scale.map_or(0.0, sanitize_scale),
            _pad3: 0,
        };
        let uniform_bytes: [u8; std::mem::size_of::<TerminalUniform>()] =
            bytemuck::cast(term_uniform);
        if gpu.last_uniform != Some(uniform_bytes) {
            queue.write_buffer(&gpu.uniform_buf, 0, &uniform_bytes);
            gpu.last_uniform = Some(uniform_bytes);
        }

        if far_lod {
            return;
        }

        let active_selection = draw.selection.filter(|s| !s.is_empty());
        let active_hover_link = draw.hover_link.filter(|l| !l.is_empty());

        if cell_count == 0 {
            gpu.uploaded_gen = screen.generation;
            gpu.uploaded_selection = active_selection;
            gpu.uploaded_hover_link = active_hover_link;
            gpu.force_repack = false;
            return;
        }

        let upload_all = needs_alloc || gpu.force_repack || screen.generation < gpu.uploaded_gen;
        if upload_all {
            self.pack_scratch.clear();
            self.pack_scratch.reserve(cell_count);
            for r in 0..usize::from(rows) {
                let mut any_bg = false;
                let row_cells = screen.row(r as u16);
                let sel_span = active_selection.map_or(0..0, |s| {
                    snap_row_span_to_wide(row_cells, s.row_span(r as u16, cols))
                });
                let link_span = active_hover_link.map_or(0..0, |l| {
                    snap_row_span_to_wide(row_cells, l.row_span(r as u16, cols))
                });
                for (c, cell) in row_cells.iter().enumerate() {
                    let mut packed =
                        pack_cell_resolved(self.glyphs.resolve_cell(screen, cell), screen, cell);
                    let col_u16 = c as u16;
                    if let Some(sel) = active_selection {
                        if col_u16 >= sel_span.start && col_u16 < sel_span.end {
                            apply_selection_to_cell(&mut packed, &sel);
                        }
                    }
                    if let Some(link) = active_hover_link {
                        if col_u16 >= link_span.start && col_u16 < link_span.end {
                            apply_hover_link_to_cell(&mut packed, &link);
                        }
                    }
                    if (packed.bg >> 24) != 0 {
                        any_bg = true;
                    }
                    self.pack_scratch.push(packed);
                }
                gpu.row_has_bg[r] = any_bg;
            }
            gpu.has_any_bg = gpu.row_has_bg.iter().any(|&b| b);
            queue.write_buffer(&gpu.cells_buf, 0, bytemuck::cast_slice(&self.pack_scratch));
            gpu.uploaded_gen = screen.generation;
            gpu.uploaded_selection = active_selection;
            gpu.uploaded_hover_link = active_hover_link;
            gpu.force_repack = false;
            stats.terminals_uploaded += 1;
            stats.rows_uploaded += usize::from(rows);
            stats.write_calls += 1;
        } else if screen.generation != gpu.uploaded_gen
            || active_selection != gpu.uploaded_selection
            || active_hover_link != gpu.uploaded_hover_link
        {
            let dirty = dirty_row_ranges_with_overlays(
                &screen.row_gen,
                cols,
                screen.generation,
                gpu.uploaded_gen,
                gpu.uploaded_selection,
                active_selection,
                gpu.uploaded_hover_link,
                active_hover_link,
            );
            let cols_usize = usize::from(cols);
            if !dirty.is_empty() {
                stats.terminals_uploaded += 1;
            }
            for range in dirty {
                self.pack_scratch.clear();
                self.pack_scratch.reserve(range.len() * cols_usize);
                for r in range.clone() {
                    let mut any_bg = false;
                    let row_cells = screen.row(r as u16);
                    let sel_span = active_selection.map_or(0..0, |s| {
                        snap_row_span_to_wide(row_cells, s.row_span(r as u16, cols))
                    });
                    let link_span = active_hover_link.map_or(0..0, |l| {
                        snap_row_span_to_wide(row_cells, l.row_span(r as u16, cols))
                    });
                    for (c, cell) in row_cells.iter().enumerate() {
                        let mut packed = pack_cell_resolved(
                            self.glyphs.resolve_cell(screen, cell),
                            screen,
                            cell,
                        );
                        let col_u16 = c as u16;
                        if let Some(sel) = active_selection {
                            if col_u16 >= sel_span.start && col_u16 < sel_span.end {
                                apply_selection_to_cell(&mut packed, &sel);
                            }
                        }
                        if let Some(link) = active_hover_link {
                            if col_u16 >= link_span.start && col_u16 < link_span.end {
                                apply_hover_link_to_cell(&mut packed, &link);
                            }
                        }
                        if (packed.bg >> 24) != 0 {
                            any_bg = true;
                        }
                        self.pack_scratch.push(packed);
                    }
                    gpu.row_has_bg[r] = any_bg;
                }
                let byte_offset =
                    (range.start * cols_usize * std::mem::size_of::<CellGpu>()) as u64;
                queue.write_buffer(
                    &gpu.cells_buf,
                    byte_offset,
                    bytemuck::cast_slice(&self.pack_scratch),
                );
                stats.rows_uploaded += range.len();
                stats.write_calls += 1;
            }
            gpu.has_any_bg = gpu.row_has_bg.iter().any(|&b| b);
            gpu.uploaded_gen = screen.generation;
            gpu.uploaded_selection = active_selection;
            gpu.uploaded_hover_link = active_hover_link;
        }
    }

    /// `draw`'s unframed panel rectangle in world space (grid scaled by `draw.scale`, padding
    /// scaled by `frame_pad_scale.unwrap_or(draw.scale)`).
    pub(super) fn screen_panel_world_rect(&self, draw: &TerminalDraw<'_>) -> WorldRect {
        let cell_scale = sanitize_scale(draw.scale);
        let pad_scale = sanitize_scale(draw.frame_pad_scale.unwrap_or(draw.scale));
        let grid = self.metrics.scaled(cell_scale).grid_rect(
            draw.position,
            draw.screen.cols,
            draw.screen.rows,
        );
        let pad = self.style.panel_padding * pad_scale;
        WorldRect::new(
            Vec2::new(grid.min.x - pad, grid.min.y - pad),
            Vec2::new(grid.max.x + pad, grid.max.y + pad),
        )
    }

    /// `draw`'s panel in world space: the frame the wall gives it, or else its screen's.
    pub(super) fn panel_world_rect(&self, draw: &TerminalDraw<'_>) -> WorldRect {
        let screen_rect = self.screen_panel_world_rect(draw);
        match draw.frame_size {
            // Anchored where the screen's is: its top-left corner.
            Some(size) => WorldRect::new(
                Vec2::new(screen_rect.min.x, screen_rect.max.y - size.y.max(0.0)),
                Vec2::new(screen_rect.min.x + size.x.max(0.0), screen_rect.max.y),
            ),
            None => screen_rect,
        }
    }
}
