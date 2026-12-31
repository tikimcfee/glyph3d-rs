//! Minimap overlay HUD surface builder.

use serde::{Deserialize, Serialize};

use crate::draw::{
    clean_finite, clip_to_bounds, intersect_rects, safe_border, safe_radius, UiDrawList,
    UiDrawListWriter, UiRect,
};
use crate::layout::clean_non_neg;
use crate::theme::ThemeTokens;

/// One window entry inside a minimap workspace cell.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MinimapWindow {
    pub window_id: u64,
    pub rect: [f32; 4],
    pub focused: bool,
    pub urgent: bool,
    /// True when this window floats above the tiled plane.
    #[serde(default)]
    pub floating: bool,
}

/// One workspace cell in the minimap HUD surface.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MinimapWorkspace {
    pub workspace_id: u64,
    pub name: String,
    pub active: bool,
    pub view_offset: f32,
    pub view_width: f32,
    /// Viewport logical height (`0.0` falls back to 16:10 aspect from `view_width`).
    #[serde(default)]
    pub view_height: f32,
    /// 0-based row index in `Output::workspace_grid`.
    #[serde(default)]
    pub grid_row: usize,
    /// 0-based column index in `Output::workspace_grid[grid_row]`.
    #[serde(default)]
    pub grid_col: usize,
    pub windows: Vec<MinimapWindow>,
}

/// Data model for the minimap overlay HUD surface.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MinimapModel {
    pub workspaces: Vec<MinimapWorkspace>,
    /// Optional hovered workspace id (`minimap:ws:<id>`) for hover highlight feedback.
    #[serde(default)]
    pub hovered_workspace: Option<u64>,
}

const DEFAULT_VIEW_WIDTH: f32 = 1600.0;
const FALLBACK_HEIGHT_RATIO: f32 = 0.625;
const MIN_LABEL_CELL_W: f32 = 26.0;
const MIN_LABEL_CELL_H: f32 = 28.0;
const DASH_LEN: f32 = 4.0;
const DASH_GAP: f32 = 3.0;
const MAX_DASHES_PER_EDGE: usize = 16;

/// Effective logical viewport `(width, height)` for one workspace cell.
fn effective_view_size(ws: &MinimapWorkspace, fallback_w: f32) -> (f32, f32) {
    let raw_w = clean_non_neg(ws.view_width);
    let vw = if raw_w > 1.0 { raw_w } else { fallback_w };
    let raw_h = clean_non_neg(ws.view_height);
    let vh = if raw_h > 1.0 {
        raw_h
    } else {
        vw * FALLBACK_HEIGHT_RATIO
    };
    (vw, vh)
}

/// Affine world-to-cell projection across a workspace's viewport and windows.
struct CellProjection {
    track_rect: [f32; 4],
    min_x: f32,
    min_y: f32,
    scale_x: f32,
    scale_y: f32,
}

impl CellProjection {
    fn from_workspace(
        ws: &MinimapWorkspace,
        track_rect: [f32; 4],
        v0: f32,
        eff_vw: f32,
        eff_vh: f32,
    ) -> Option<Self> {
        let mut min_x = v0;
        let mut max_x = v0 + eff_vw;
        let mut min_y = 0.0_f32;
        let mut max_y = eff_vh;

        for win in &ws.windows {
            let wx = clean_finite(win.rect[0]);
            let wy = clean_finite(win.rect[1]);
            let ww = clean_non_neg(win.rect[2]);
            let wh = clean_non_neg(win.rect[3]);
            min_x = min_x.min(wx);
            max_x = max_x.max(wx + ww);
            min_y = min_y.min(wy);
            max_y = max_y.max(wy + wh);
        }

        if !min_x.is_finite() || !max_x.is_finite() || !min_y.is_finite() || !max_y.is_finite() {
            return None;
        }
        let span_x = (max_x - min_x).max(1.0);
        let span_y = (max_y - min_y).max(1.0);
        let [_, _, tw, th] = track_rect;
        let scale_x = tw / span_x;
        let scale_y = th / span_y;
        if !scale_x.is_finite() || !scale_y.is_finite() || scale_x <= 0.0 || scale_y <= 0.0 {
            return None;
        }
        Some(Self {
            track_rect,
            min_x,
            min_y,
            scale_x,
            scale_y,
        })
    }

    fn project_window(&self, win: &MinimapWindow) -> Option<[f32; 4]> {
        let [tx, ty, tw, th] = self.track_rect;
        let wx = clean_finite(win.rect[0]);
        let wy = clean_finite(win.rect[1]);
        let ww = clean_non_neg(win.rect[2]);
        let wh = clean_non_neg(win.rect[3]);

        let mx = tx + (wx - self.min_x) * self.scale_x;
        let my = ty + (wy - self.min_y) * self.scale_y;
        let mw = (ww * self.scale_x).max(2.0_f32.min(tw));
        let mh = (wh * self.scale_y).max(2.0_f32.min(th));
        intersect_rects([mx, my, mw, mh], self.track_rect)
    }

    fn project_viewport(&self, v0: f32, vw: f32) -> Option<[f32; 4]> {
        let [tx, ty, tw, th] = self.track_rect;
        let vx = tx + (v0 - self.min_x) * self.scale_x;
        let v_rect_w = (vw * self.scale_x).max(2.0_f32.min(tw));
        intersect_rects([vx, ty, v_rect_w, th], self.track_rect)
    }
}

/// Uniform 2D spatial grid layout metrics computed across all workspaces.
struct GridLayout {
    origin_x: f32,
    origin_y: f32,
    cell_w: f32,
    cell_h: f32,
    cell_gap: f32,
    ref_vw: f32,
}

impl GridLayout {
    fn compute(workspaces: &[MinimapWorkspace], w: f32, h: f32, spacing: f32) -> Option<Self> {
        let mut max_row: usize = 0;
        let mut max_col: usize = 0;
        for ws in workspaces {
            max_row = max_row.max(ws.grid_row);
            max_col = max_col.max(ws.grid_col);
        }
        let num_rows = max_row.saturating_add(1);
        let max_cols = max_col.saturating_add(1);

        // Reference viewport dimensions from the first workspace declaring a positive width.
        let (ref_vw, ref_vh) = workspaces
            .iter()
            .find(|ws| clean_non_neg(ws.view_width) > 1.0)
            .map_or(
                (
                    DEFAULT_VIEW_WIDTH,
                    DEFAULT_VIEW_WIDTH * FALLBACK_HEIGHT_RATIO,
                ),
                |ws| effective_view_size(ws, DEFAULT_VIEW_WIDTH),
            );

        let pad = clean_non_neg(spacing).min(w * 0.15).min(h * 0.15);
        let inner_w = (w - pad * 2.0).max(0.0);
        let inner_h = (h - pad * 2.0).max(0.0);
        if inner_w <= 0.0 || inner_h <= 0.0 {
            return None;
        }

        let base_gap = 6.0_f32;
        let max_gap_x = if max_cols > 1 {
            inner_w / (max_cols as f32 * 3.0)
        } else {
            f32::INFINITY
        };
        let max_gap_y = if num_rows > 1 {
            inner_h / (num_rows as f32 * 3.0)
        } else {
            f32::INFINITY
        };
        let cell_gap = if max_cols > 1 || num_rows > 1 {
            base_gap.min(max_gap_x).min(max_gap_y).max(0.0)
        } else {
            0.0
        };

        let total_gap_x = cell_gap * max_cols.saturating_sub(1) as f32;
        let total_gap_y = cell_gap * num_rows.saturating_sub(1) as f32;
        let avail_w = (inner_w - total_gap_x).max(0.0);
        let avail_h = (inner_h - total_gap_y).max(0.0);
        if avail_w <= 0.0 || avail_h <= 0.0 {
            return None;
        }

        let scale_x = avail_w / (max_cols as f32 * ref_vw);
        let scale_y = avail_h / (num_rows as f32 * ref_vh);
        let scale = clean_non_neg(scale_x.min(scale_y));
        let cell_w = ref_vw * scale;
        let cell_h = ref_vh * scale;
        if !cell_w.is_finite() || !cell_h.is_finite() || cell_w <= 0.0 || cell_h <= 0.0 {
            return None;
        }

        let grid_w = cell_w * max_cols as f32 + total_gap_x;
        let grid_h = cell_h * num_rows as f32 + total_gap_y;
        let origin_x = pad + ((inner_w - grid_w) * 0.5).max(0.0);
        let origin_y = pad + ((inner_h - grid_h) * 0.5).max(0.0);
        if !origin_x.is_finite() || !origin_y.is_finite() {
            return None;
        }

        Some(Self {
            origin_x,
            origin_y,
            cell_w,
            cell_h,
            cell_gap,
            ref_vw,
        })
    }

    fn cell_rect(&self, row: usize, col: usize) -> [f32; 4] {
        let x = self.origin_x + col as f32 * (self.cell_w + self.cell_gap);
        let y = self.origin_y + row as f32 * (self.cell_h + self.cell_gap);
        [x, y, self.cell_w, self.cell_h]
    }
}

struct MinimapPainter<'a, 'b> {
    writer: UiDrawListWriter<'b>,
    bounds: (f32, f32),
    theme: &'a ThemeTokens,
    label_font_px: f32,
    ref_vw: f32,
    hovered_workspace: Option<u64>,
}

impl MinimapPainter<'_, '_> {
    fn emit_dashed_outline(&mut self, rect: [f32; 4], color: [f32; 4]) {
        let [x, y, w, h] = rect;
        if w < 16.0 || h < 12.0 {
            return;
        }
        let edges = [
            (x + 1.0, w - 2.0, true, y),
            (x + 1.0, w - 2.0, true, (y + h - 1.0).max(y)),
            (y + 1.0, h - 2.0, false, x),
            (y + 1.0, h - 2.0, false, (x + w - 1.0).max(x)),
        ];
        for (start, span, horizontal, fixed) in edges {
            if span < DASH_LEN {
                continue;
            }
            let raw_count = ((span - DASH_GAP) / (DASH_LEN + DASH_GAP)).floor().max(1.0) as usize;
            let count = raw_count.min(MAX_DASHES_PER_EDGE);
            let gap = ((span - count as f32 * DASH_LEN) / (count as f32 + 1.0)).max(1.5);
            let end = start + span;
            for i in 0..count {
                let pos = start + gap + i as f32 * (DASH_LEN + gap);
                let len = DASH_LEN.min(end - pos);
                if len < 1.0 {
                    continue;
                }
                let raw = if horizontal {
                    [pos, fixed, len, 1.0]
                } else {
                    [fixed, pos, 1.0, len]
                };
                if let Some(dash) = clip_to_bounds(raw, self.bounds) {
                    self.writer.push_rect(UiRect {
                        rect: dash,
                        fill: color,
                        border: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        corners: 0,
                        z: 0.11,
                    });
                }
            }
        }
    }

    fn draw_window(&mut self, proj: &CellProjection, win: &MinimapWindow) {
        let Some(mrect) = proj.project_window(win) else {
            return;
        };
        let theme = self.theme;
        let (wfill, wborder, wbw, wz) = if win.floating {
            if win.urgent {
                (
                    theme.border_urgent.with_alpha(0.58).0,
                    theme.border_urgent.0,
                    1.25,
                    0.24,
                )
            } else if win.focused {
                (
                    theme.bg_selected.with_alpha(0.95).0,
                    theme.border_focused.0,
                    1.25,
                    0.24,
                )
            } else {
                (
                    theme.bg_raised.with_alpha(0.95).0,
                    theme.accent.with_alpha(0.82).0,
                    1.0,
                    0.24,
                )
            }
        } else if win.urgent {
            (
                theme.border_urgent.with_alpha(0.42).0,
                theme.border_urgent.0,
                1.0,
                0.16,
            )
        } else if win.focused {
            (theme.bg_selected.0, theme.border_focused.0, 1.0, 0.16)
        } else {
            (
                theme.bg_raised.with_alpha(0.80).0,
                theme.border_subtle.with_alpha(0.45).0,
                0.75,
                0.16,
            )
        };
        self.writer.push_rect(UiRect {
            rect: mrect,
            fill: wfill,
            border: wborder,
            border_width: safe_border(wbw, mrect),
            radius: safe_radius(2.0, mrect),
            corners: 0,
            z: wz,
        });
        self.writer
            .push_hit_prefix_u64("minimap:win:", win.window_id, mrect);
    }

    fn draw_workspace_cell(&mut self, ws: &MinimapWorkspace, raw_cell: [f32; 4]) {
        let theme = self.theme;
        let Some(cell_rect) = clip_to_bounds(raw_cell, self.bounds) else {
            return;
        };
        let is_hovered = self.hovered_workspace == Some(ws.workspace_id);
        let is_empty = ws.windows.is_empty();

        // Cell backdrop: dimmer dashed/faded outline for empty cells, brighter for active cell,
        // and gentle accent hover tint when hovered.
        let use_dashed =
            is_empty && !ws.active && !is_hovered && cell_rect[2] >= 16.0 && cell_rect[3] >= 12.0;
        let (cell_fill, cell_border, cell_bw) = if ws.active {
            if is_hovered {
                (
                    theme.accent.with_alpha(0.24).0,
                    theme.accent.with_alpha(0.95).0,
                    theme.border_width.max(1.0),
                )
            } else {
                (
                    theme.bg_selected.with_alpha(0.36).0,
                    theme.accent.with_alpha(0.65).0,
                    theme.border_width.max(1.0),
                )
            }
        } else if is_hovered {
            (
                theme.accent.with_alpha(0.18).0,
                theme.accent.with_alpha(0.75).0,
                1.0,
            )
        } else if is_empty {
            (
                theme.bg_bar.with_alpha(0.28).0,
                if use_dashed {
                    [0.0; 4]
                } else {
                    theme.border_subtle.with_alpha(0.35).0
                },
                if use_dashed { 0.0 } else { 1.0 },
            )
        } else {
            (
                theme.bg_bar.with_alpha(0.55).0,
                theme.border_subtle.with_alpha(0.55).0,
                1.0,
            )
        };

        self.writer.push_rect(UiRect {
            rect: cell_rect,
            fill: cell_fill,
            border: cell_border,
            border_width: safe_border(cell_bw, cell_rect),
            radius: safe_radius(theme.radius_sm.min(3.0), cell_rect),
            corners: 0,
            z: 0.10,
        });
        if use_dashed {
            self.emit_dashed_outline(cell_rect, theme.border_subtle.with_alpha(0.50).0);
        }

        // Workspace hit box covers the entire cell (window hit boxes pushed later take priority).
        self.writer
            .push_hit_prefix_u64("minimap:ws:", ws.workspace_id, cell_rect);

        // Quiet corner label in a slim top band when the cell is big enough so it never overlaps
        // miniature windows underneath.
        let show_label = !ws.name.is_empty()
            && cell_rect[2] >= MIN_LABEL_CELL_W
            && cell_rect[3] >= MIN_LABEL_CELL_H;
        let label_band_h = if show_label {
            let max_w = (cell_rect[2] - 6.0).max(0.0);
            let text_x = cell_rect[0] + 3.0;
            let text_y = cell_rect[1] + 1.0;
            if max_w > 0.0 && text_x < self.bounds.0 && text_y < self.bounds.1 {
                let color = if ws.active || is_hovered {
                    theme.text_primary.0
                } else {
                    theme.text_muted.0
                };
                self.writer.push_fitted_text_aligned(
                    &ws.name,
                    max_w,
                    self.label_font_px,
                    theme.effective_char_aspect(),
                    color,
                    0.28,
                    true,
                    |_| [text_x, text_y],
                );
            }
            (self.label_font_px + 2.0).min(cell_rect[3] * 0.4)
        } else {
            0.0
        };

        let inset = 2.0_f32.min(cell_rect[2] * 0.1).min(cell_rect[3] * 0.1);
        let top_inset = if label_band_h > 0.0 {
            label_band_h
        } else {
            inset
        };
        let track_raw = [
            cell_rect[0] + inset,
            cell_rect[1] + top_inset,
            (cell_rect[2] - inset * 2.0).max(0.0),
            (cell_rect[3] - top_inset - inset).max(0.0),
        ];
        let Some(track_rect) =
            intersect_rects(track_raw, cell_rect).and_then(|r| clip_to_bounds(r, self.bounds))
        else {
            return;
        };

        let v0 = clean_finite(ws.view_offset);
        let (eff_vw, eff_vh) = effective_view_size(ws, self.ref_vw);
        let Some(proj) = CellProjection::from_workspace(ws, track_rect, v0, eff_vw, eff_vh) else {
            return;
        };

        // Pass 1: Tiled windows (columns side-by-side, vertical splits stacked).
        for win in ws.windows.iter().filter(|w| !w.floating) {
            self.draw_window(&proj, win);
        }

        // Viewport frame outline `[view_offset .. view_offset + view_width]` in accent color.
        let vw = clean_non_neg(ws.view_width);
        if vw > 0.0 && (ws.active || !is_empty) {
            if let Some(vrect) = proj.project_viewport(v0, vw) {
                let (vfill, vborder) = if ws.active {
                    (theme.accent.with_alpha(0.08).0, theme.accent.0)
                } else {
                    (
                        theme.accent.with_alpha(0.03).0,
                        theme.accent.with_alpha(0.32).0,
                    )
                };
                self.writer.push_rect(UiRect {
                    rect: vrect,
                    fill: vfill,
                    border: vborder,
                    border_width: safe_border(theme.border_width, vrect),
                    radius: safe_radius(2.0, vrect),
                    corners: 0,
                    z: 0.20,
                });
            }
        }

        // Pass 2: Floating windows ON TOP of tiled windows and viewport outline so visitors stand
        // out crisply and win hit-testing over tiled windows underneath.
        for win in ws.windows.iter().filter(|w| w.floating) {
            self.draw_window(&proj, win);
        }
    }
}

/// Build the minimap HUD surface into an existing [`UiDrawList`], recycling its backing `Vec`
/// and `String` capacities across warm frames for zero steady-state heap allocations.
pub fn build_minimap_into(
    model: &MinimapModel,
    size: (f32, f32),
    theme: &ThemeTokens,
    out: &mut UiDrawList,
) {
    let w = clean_non_neg(size.0);
    let h = clean_non_neg(size.1);
    let Some(panel_rect) = clip_to_bounds([0.0, 0.0, w, h], (w, h)) else {
        out.reset_for_reuse(w, h);
        return;
    };

    if model.workspaces.is_empty() {
        let mut writer = out.reuse_writer(w, h);
        writer.reserve(1, 0, 0);
        writer.push_rect(UiRect {
            rect: panel_rect,
            fill: theme.bg_panel.0,
            border: theme.border_subtle.0,
            border_width: safe_border(1.0, panel_rect),
            radius: safe_radius(theme.radius_md, panel_rect),
            corners: 0,
            z: 0.0,
        });
        writer.finish();
        return;
    }

    let ws_count = model.workspaces.len();
    let total_wins: usize = model.workspaces.iter().map(|ws| ws.windows.len()).sum();
    let mut writer = out.reuse_writer(w, h);
    writer.reserve(
        1 + ws_count * 3 + total_wins,
        ws_count,
        ws_count + total_wins,
    );

    writer.push_rect(UiRect {
        rect: panel_rect,
        fill: theme.bg_panel.0,
        border: theme.border_subtle.0,
        border_width: safe_border(1.0, panel_rect),
        radius: safe_radius(theme.radius_md, panel_rect),
        corners: 0,
        z: 0.0,
    });

    let Some(grid) = GridLayout::compute(&model.workspaces, w, h, theme.spacing) else {
        writer.finish();
        return;
    };
    let label_font_px = (clean_non_neg(theme.font_px) - 4.0).clamp(8.0, 10.0);

    let mut painter = MinimapPainter {
        writer,
        bounds: (w, h),
        theme,
        label_font_px,
        ref_vw: grid.ref_vw,
        hovered_workspace: model.hovered_workspace,
    };

    for ws in &model.workspaces {
        let raw_cell = grid.cell_rect(ws.grid_row, ws.grid_col);
        painter.draw_workspace_cell(ws, raw_cell);
    }

    painter.writer.finish();
}

/// Build the minimap HUD surface as an aspect-preserved 2D spatial grid of workspace cells,
/// miniature tiled and floating window rects, hover highlights, and accent viewport outlines.
#[must_use]
pub fn build_minimap(model: &MinimapModel, size: (f32, f32), theme: &ThemeTokens) -> UiDrawList {
    let mut dl = UiDrawList::new(0.0, 0.0);
    build_minimap_into(model, size, theme, &mut dl);
    dl
}
