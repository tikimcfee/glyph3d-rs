//! Minimap overlay HUD surface builder.

use serde::{Deserialize, Serialize};

use crate::draw::{
    clean_finite, clip_to_bounds, intersect_rects, join_prefix_u64, safe_border, safe_radius,
    text_y_centered, UiDrawList, UiHitBox, UiRect, UiText,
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

/// Affine world-to-track projection computed across a workspace's viewport and windows.
struct TrackProjection {
    track_rect: [f32; 4],
    min_x: f32,
    min_y: f32,
    scale_x: f32,
    scale_y: f32,
}

impl TrackProjection {
    fn from_workspace(
        ws: &MinimapWorkspace,
        track_rect: [f32; 4],
        v0: f32,
        vw: f32,
    ) -> Option<Self> {
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;

        if vw > 0.0 {
            min_x = min_x.min(v0);
            max_x = max_x.max(v0 + vw);
        }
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

        if !min_x.is_finite() || !max_x.is_finite() {
            return None;
        }
        let span_x = (max_x - min_x).max(1.0);
        if !min_y.is_finite() || !max_y.is_finite() || max_y <= min_y {
            min_y = 0.0;
            max_y = 1.0;
        }
        let span_y = (max_y - min_y).max(1.0);

        let [_, _, tw, th] = track_rect;
        Some(Self {
            track_rect,
            min_x,
            min_y,
            scale_x: tw / span_x,
            scale_y: th / span_y,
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

struct MinimapPainter<'a> {
    dl: UiDrawList,
    bounds: (f32, f32),
    theme: &'a ThemeTokens,
    show_labels: bool,
    row_pad: f32,
    row_gap: f32,
    label_w: f32,
    label_font_px: f32,
}

impl MinimapPainter<'_> {
    fn draw_workspace_row(&mut self, ws: &MinimapWorkspace, raw_row: [f32; 4]) {
        let theme = self.theme;
        let Some(row_rect) = clip_to_bounds(raw_row, self.bounds) else {
            return;
        };

        self.dl.rects.push(UiRect {
            rect: row_rect,
            fill: if ws.active {
                theme.bg_selected.with_alpha(0.32).0
            } else {
                theme.bg_raised.with_alpha(0.35).0
            },
            border: [0.0; 4],
            border_width: 0.0,
            radius: safe_radius(theme.radius_sm, row_rect),
            corners: 0,
            z: 0.1,
        });
        self.dl.hit_boxes.push(UiHitBox {
            id: join_prefix_u64("minimap:ws:", ws.workspace_id),
            rect: row_rect,
        });

        let rx = raw_row[0] + self.row_pad;
        let ry = raw_row[1] + self.row_pad;
        let rw = (raw_row[2] - self.row_pad * 2.0).max(0.0);
        let rh = (raw_row[3] - self.row_pad * 2.0).max(0.0);

        let raw_track = if self.show_labels {
            if !ws.name.is_empty() {
                if let Some(lrect) = clip_to_bounds([rx, ry, self.label_w, rh], self.bounds) {
                    if lrect[2] > 6.0 {
                        self.dl.texts.push(UiText {
                            pos: [lrect[0] + 2.0, text_y_centered(lrect, self.label_font_px)],
                            text: theme
                                .fit(&ws.name, (lrect[2] - 4.0).max(0.0), self.label_font_px)
                                .into_owned(),
                            color: if ws.active {
                                theme.text_primary.0
                            } else {
                                theme.text_muted.0
                            },
                            font_px: self.label_font_px,
                            max_width: Some((lrect[2] - 4.0).max(0.0)),
                            z: 0.2,
                        });
                    }
                }
            }
            let track_w = (rw - self.row_gap - self.label_w).max(0.0);
            [rx + self.label_w + self.row_gap, ry, track_w, rh]
        } else {
            [rx, ry, rw, rh]
        };

        let Some(track_rect) =
            intersect_rects(raw_track, row_rect).and_then(|r| clip_to_bounds(r, self.bounds))
        else {
            return;
        };

        // Subtle strip trough background (quieter for empty `+1` trailing viewports).
        let trough_alpha = if ws.windows.is_empty() { 0.30 } else { 0.55 };
        self.dl.rects.push(UiRect {
            rect: track_rect,
            fill: theme.bg_bar.with_alpha(trough_alpha).0,
            border: [0.0, 0.0, 0.0, 0.0],
            border_width: 0.0,
            radius: safe_radius(2.0, track_rect),
            corners: 0,
            z: 0.12,
        });

        let v0 = clean_finite(ws.view_offset);
        let vw = clean_non_neg(ws.view_width);
        let Some(proj) = TrackProjection::from_workspace(ws, track_rect, v0, vw) else {
            return;
        };

        // Per-window miniature rects + hit boxes (pushed after workspace hit box so windows win).
        for win in &ws.windows {
            if let Some(mrect) = proj.project_window(win) {
                let (wfill, wborder, wbw) = if win.urgent {
                    (
                        theme.border_urgent.with_alpha(0.42).0,
                        theme.border_urgent.0,
                        1.0,
                    )
                } else if win.focused {
                    (theme.bg_selected.0, theme.border_focused.0, 1.0)
                } else {
                    (theme.bg_raised.with_alpha(0.75).0, [0.0; 4], 0.0)
                };
                self.dl.rects.push(UiRect {
                    rect: mrect,
                    fill: wfill,
                    border: wborder,
                    border_width: safe_border(wbw, mrect),
                    radius: safe_radius(2.0, mrect),
                    corners: 0,
                    z: 0.15,
                });
                self.dl.hit_boxes.push(UiHitBox {
                    id: join_prefix_u64("minimap:win:", win.window_id),
                    rect: mrect,
                });
            }
        }

        // Viewport outline rect `[view_offset .. view_offset + view_width]` in accent color.
        if vw > 0.0 {
            if let Some(vrect) = proj.project_viewport(v0, vw) {
                let (vfill, vborder) = if ws.active {
                    (theme.accent.with_alpha(0.10).0, theme.accent.0)
                } else {
                    (
                        theme.accent.with_alpha(0.04).0,
                        theme.accent.with_alpha(0.38).0,
                    )
                };
                self.dl.rects.push(UiRect {
                    rect: vrect,
                    fill: vfill,
                    border: vborder,
                    border_width: safe_border(theme.border_width, vrect),
                    radius: safe_radius(2.0, vrect),
                    corners: 0,
                    z: 0.25,
                });
            }
        }
    }
}

/// Build the minimap HUD surface with proportional workspace strips, miniature window rects,
/// and an accent viewport outline showing `[view_offset .. view_offset + view_width]`.
#[must_use]
pub fn build_minimap(model: &MinimapModel, size: (f32, f32), theme: &ThemeTokens) -> UiDrawList {
    let w = clean_non_neg(size.0);
    let h = clean_non_neg(size.1);
    let Some(panel_rect) = clip_to_bounds([0.0, 0.0, w, h], (w, h)) else {
        return UiDrawList::new(w, h);
    };

    if model.workspaces.is_empty() {
        let mut dl = UiDrawList::with_capacity(w, h, 1, 0, 0);
        dl.rects.push(UiRect {
            rect: panel_rect,
            fill: theme.bg_panel.0,
            border: theme.border_subtle.0,
            border_width: safe_border(1.0, panel_rect),
            radius: safe_radius(theme.radius_md, panel_rect),
            corners: 0,
            z: 0.0,
        });
        return dl;
    }

    let ws_count = model.workspaces.len();
    let total_wins: usize = model.workspaces.iter().map(|ws| ws.windows.len()).sum();
    let show_labels = w >= 140.0;
    let mut dl = UiDrawList::with_capacity(
        w,
        h,
        1 + ws_count * 3 + total_wins,
        if show_labels { ws_count } else { 0 },
        ws_count + total_wins,
    );

    dl.rects.push(UiRect {
        rect: panel_rect,
        fill: theme.bg_panel.0,
        border: theme.border_subtle.0,
        border_width: safe_border(1.0, panel_rect),
        radius: safe_radius(theme.radius_md, panel_rect),
        corners: 0,
        z: 0.0,
    });

    let pad = clean_non_neg(theme.spacing).min(w * 0.25).min(h * 0.25);
    let gap = 6.0_f32.min(h * 0.1);
    let row_pad = 4.0_f32.min(w * 0.1).min(h * 0.1);
    let row_gap = 6.0_f32.min(w * 0.05);
    let label_w = (w * 0.22).clamp(32.0, 56.0);
    let label_font_px = (clean_non_neg(theme.font_px) - 2.0).max(8.0);

    // Direct 1D vertical column layout matching `Flow::Column`, `Align::Stretch`, `Edges::all(pad)`.
    let inner_x = pad;
    let inner_y = pad;
    let inner_w = (w - pad * 2.0).max(0.0);
    let inner_h = (h - pad * 2.0).max(0.0);
    let total_gaps = if ws_count > 1 {
        gap * (ws_count - 1) as f32
    } else {
        0.0
    };
    let row_h = ((inner_h - total_gaps).max(0.0) / ws_count as f32).min(64.0);

    let mut painter = MinimapPainter {
        dl,
        bounds: (w, h),
        theme,
        show_labels,
        row_pad,
        row_gap,
        label_w,
        label_font_px,
    };

    let mut cursor_y = inner_y;
    for ws in &model.workspaces {
        painter.draw_workspace_row(ws, [inner_x, cursor_y, inner_w, row_h]);
        cursor_y += row_h + gap;
    }

    painter.dl
}
