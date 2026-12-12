//! M1 native chrome surface builders (status bar, window titlebar, minimap, command palette,
//! and window frame).
//!
//! Every surface uses [`crate::layout::solve_layout`] to compute deterministic, non-overlapping
//! geometry and emits pure GPU-ready [`UiDrawList`] primitives (SDF rects, Slug text runs, and
//! interactive [`UiHitBox`] regions).

use serde::{Deserialize, Serialize};

use crate::draw::{UiDrawList, UiHitBox, UiRect, UiText};
use crate::layout::{
    clean_non_neg, find_rect, solve_layout, Align, Edges, Flow, LayoutNode, Size, Walk,
};
use crate::theme::ThemeTokens;

/// Data model for the top/bottom status bar layer surface.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StatusBarModel {
    pub output_name: String,
    pub workspaces: Vec<(u64, String, bool)>,
    pub focused_title: String,
    pub projection_label: String,
    pub overview: bool,
    pub window_count: usize,
    /// Optional compact status notice pill (e.g. shader reload error): `(label, sRGB accent color)`.
    #[serde(default)]
    pub notice: Option<(String, [f32; 4])>,
}

/// Data model for one window's native titlebar surface.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TitleBarModel {
    pub window_id: u64,
    pub title: String,
    pub app_id: String,
    pub focused: bool,
    pub urgent: bool,
    pub tabs: Vec<(u64, String, bool)>,
    /// Optional status pill rendered next to the close button: `(label, sRGB accent color)`.
    #[serde(default)]
    pub status_badge: Option<(String, [f32; 4])>,
}

/// One window entry inside a minimap workspace row.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MinimapWindow {
    pub window_id: u64,
    pub rect: [f32; 4],
    pub focused: bool,
    pub urgent: bool,
}

/// One workspace row in the minimap HUD surface.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MinimapWorkspace {
    pub workspace_id: u64,
    pub name: String,
    pub active: bool,
    pub view_offset: f32,
    pub view_width: f32,
    pub windows: Vec<MinimapWindow>,
}

/// Data model for the minimap overlay HUD surface.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MinimapModel {
    pub workspaces: Vec<MinimapWorkspace>,
}

/// Data model for the command palette overlay surface.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PaletteModel {
    pub query: String,
    pub items: Vec<(String, String)>,
    pub selected: usize,
}

/// Data model for the native `glyph-ui` floating performance & live-reload HUD overlay (`Mod+F1`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PerfHudModel {
    pub fps: f64,
    pub frame_p50_ms: f64,
    pub frame_p95_ms: f64,
    pub frame_max_ms: f64,
    pub jank20: u64,
    pub wake_hz: f64,
    pub phase_ms: Vec<(String, f64)>,
    pub gpu_passes_ms: Vec<(String, f64)>,
    pub rss_mib: f64,
    pub vram_used_mib: Option<f64>,
    pub vram_budget_mib: Option<f64>,
    pub window_count: usize,
    pub gpu_textures: usize,
    pub dmabuf_frames: u64,
    pub shm_frames: u64,
    pub config_gen: u64,
    pub shader_gen: u64,
    pub notices: Vec<(String, [f32; 4])>,
}

#[inline]
fn approx_text_width(text: &str, font_px: f32) -> f32 {
    text.chars().count() as f32 * clean_non_neg(font_px) * 0.6
}

#[inline]
fn clean_finite(v: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

/// Clip `rect` to `[0..bounds.0, 0..bounds.1]`; returns `None` when empty or non-finite.
fn clip_to_bounds(rect: [f32; 4], bounds: (f32, f32)) -> Option<[f32; 4]> {
    let bw = clean_non_neg(bounds.0);
    let bh = clean_non_neg(bounds.1);
    if bw <= 0.0 || bh <= 0.0 {
        return None;
    }
    let x0 = clean_finite(rect[0]).clamp(0.0, bw);
    let y0 = clean_finite(rect[1]).clamp(0.0, bh);
    let x1 = (clean_finite(rect[0]) + clean_non_neg(rect[2])).clamp(0.0, bw);
    let y1 = (clean_finite(rect[1]) + clean_non_neg(rect[3])).clamp(0.0, bh);
    let w = x1 - x0;
    let h = y1 - y0;
    if w > 0.0 && h > 0.0 && w.is_finite() && h.is_finite() {
        Some([x0, y0, w, h])
    } else {
        None
    }
}

/// Clip `rect` inside `container = [cx, cy, cw, ch]`.
fn clip_to_rect(rect: [f32; 4], container: [f32; 4]) -> Option<[f32; 4]> {
    let cx0 = clean_finite(container[0]);
    let cy0 = clean_finite(container[1]);
    let cx1 = cx0 + clean_non_neg(container[2]);
    let cy1 = cy0 + clean_non_neg(container[3]);
    if cx1 <= cx0 || cy1 <= cy0 {
        return None;
    }
    let x0 = clean_finite(rect[0]).clamp(cx0, cx1);
    let y0 = clean_finite(rect[1]).clamp(cy0, cy1);
    let x1 = (clean_finite(rect[0]) + clean_non_neg(rect[2])).clamp(cx0, cx1);
    let y1 = (clean_finite(rect[1]) + clean_non_neg(rect[3])).clamp(cy0, cy1);
    let w = x1 - x0;
    let h = y1 - y0;
    if w > 0.0 && h > 0.0 && w.is_finite() && h.is_finite() {
        Some([x0, y0, w, h])
    } else {
        None
    }
}

#[inline]
fn text_y_centered(rect: [f32; 4], font_px: f32) -> f32 {
    rect[1] + ((rect[3] - clean_non_neg(font_px)).max(0.0) * 0.5)
}

#[inline]
fn safe_radius(radius: f32, rect: [f32; 4]) -> f32 {
    clean_non_neg(radius).min(rect[2] * 0.5).min(rect[3] * 0.5)
}

#[inline]
fn safe_border(border_width: f32, rect: [f32; 4]) -> f32 {
    clean_non_neg(border_width)
        .min(rect[2] * 0.5)
        .min(rect[3] * 0.5)
}

/// Build the top/bottom status bar HUD surface.
#[must_use]
pub fn build_status_bar(model: &StatusBarModel, width: f32, theme: &ThemeTokens) -> UiDrawList {
    build_status_bar_ext(model, &[], width, theme)
}

/// Build the status bar HUD surface with an explicit list of urgent workspace IDs.
#[must_use]
pub fn build_status_bar_ext(
    model: &StatusBarModel,
    urgent_workspaces: &[u64],
    width: f32,
    theme: &ThemeTokens,
) -> UiDrawList {
    let w = clean_non_neg(width);
    let h = clean_non_neg(theme.bar_height);
    let mut dl = UiDrawList::new(w, h);
    let Some(bar_rect) = clip_to_bounds([0.0, 0.0, w, h], (w, h)) else {
        return dl;
    };

    let font_px = clean_non_neg(theme.font_px).max(8.0);
    let pill_font_px = (font_px - 1.0).max(8.0);
    let pad_x = clean_non_neg(theme.spacing).min(w * 0.25);
    let pad_y = 3.0_f32.min(h * 0.25);
    let gap = clean_non_neg(theme.spacing).clamp(4.0, 10.0).min(w * 0.1);
    let pill_gap = 6.0_f32.min(w * 0.05);

    dl.rects.push(UiRect {
        rect: bar_rect,
        fill: theme.bg_bar.0,
        border: theme.border_subtle.0,
        border_width: safe_border(1.0, bar_rect),
        radius: 0.0,
        corners: 0,
        z: 0.0,
    });

    // Left cluster: optional output badge + workspace pills.
    let mut left_children = Vec::new();
    let show_output = !model.output_name.is_empty() && w >= 360.0;
    if show_output {
        let out_w = (approx_text_width(&model.output_name, pill_font_px) + 12.0).max(32.0);
        left_children.push(LayoutNode::new("bar:output").with_walk(Walk {
            width: Size::Fixed(out_w),
            height: Size::Fill { weight: 1.0 },
            ..Walk::default()
        }));
    }
    for (id, name, _) in &model.workspaces {
        let pill_w = (approx_text_width(name, pill_font_px) + 16.0).max(26.0);
        left_children.push(LayoutNode::new(format!("ws:{id}")).with_walk(Walk {
            width: Size::Fixed(pill_w),
            height: Size::Fill { weight: 1.0 },
            ..Walk::default()
        }));
    }
    let left_node = LayoutNode::new("bar:left")
        .with_flow(Flow::Row)
        .with_align(Align::Center)
        .with_gap(pill_gap)
        .with_walk(Walk {
            width: Size::Fit,
            height: Size::Fill { weight: 1.0 },
            ..Walk::default()
        })
        .with_children(left_children);

    // Center cluster: focused window title.
    let center_node = LayoutNode::new("bar:center")
        .with_flow(Flow::Row)
        .with_align(Align::Center)
        .with_walk(Walk {
            width: Size::Fill { weight: 1.0 },
            height: Size::Fill { weight: 1.0 },
            ..Walk::default()
        });

    // Right cluster: projection toggle pill, overview toggle pill, window count badge.
    let proj_label = if model.projection_label.trim().is_empty() {
        "ORTHO"
    } else {
        model.projection_label.trim()
    };
    let overview_label = "OVERVIEW";
    let win_count_label = format!("{} win", model.window_count);

    let proj_w = (approx_text_width(proj_label, pill_font_px) + 16.0).max(46.0);
    let overview_w = (approx_text_width(overview_label, pill_font_px) + 16.0).max(66.0);
    let count_w = (approx_text_width(&win_count_label, pill_font_px) + 14.0).max(42.0);

    // Optional notice pill (e.g. a shader reload error), first in the right cluster so the
    // flex row keeps it clear of the mode pills; its width is capped so it never starves them.
    let notice = model
        .notice
        .as_ref()
        .filter(|(label, _)| !label.trim().is_empty());
    let mut right_children = Vec::with_capacity(4);
    if let Some((label, _)) = notice {
        let notice_w = (approx_text_width(label.trim(), pill_font_px) + 16.0)
            .max(32.0)
            .min((w * 0.3).max(0.0));
        right_children.push(LayoutNode::new("bar:notice").with_walk(Walk {
            width: Size::Fixed(notice_w),
            height: Size::Fill { weight: 1.0 },
            ..Walk::default()
        }));
    }

    let right_node = LayoutNode::new("bar:right")
        .with_flow(Flow::Row)
        .with_align(Align::Center)
        .with_gap(pill_gap)
        .with_walk(Walk {
            width: Size::Fit,
            height: Size::Fill { weight: 1.0 },
            ..Walk::default()
        })
        .with_children({
            right_children.extend([
                LayoutNode::new("toggle_projection").with_walk(Walk {
                    width: Size::Fixed(proj_w),
                    height: Size::Fill { weight: 1.0 },
                    ..Walk::default()
                }),
                LayoutNode::new("toggle_overview").with_walk(Walk {
                    width: Size::Fixed(overview_w),
                    height: Size::Fill { weight: 1.0 },
                    ..Walk::default()
                }),
                LayoutNode::new("bar:win_count").with_walk(Walk {
                    width: Size::Fixed(count_w),
                    height: Size::Fill { weight: 1.0 },
                    ..Walk::default()
                }),
            ]);
            right_children
        });

    let root = LayoutNode::new("bar:root")
        .with_flow(Flow::Row)
        .with_align(Align::Center)
        .with_padding(Edges::xy(pad_x, pad_y))
        .with_gap(gap)
        .with_walk(Walk::fixed(w, h))
        .with_children(vec![left_node, center_node, right_node]);

    let solved = solve_layout(&root, (w, h));

    // Output name badge.
    if show_output {
        if let Some(rect) = find_rect(&solved, "bar:output").and_then(|r| clip_to_bounds(r, (w, h)))
        {
            dl.rects.push(UiRect {
                rect,
                fill: theme.bg_panel.0,
                border: theme.border_subtle.0,
                border_width: safe_border(1.0, rect),
                radius: safe_radius(theme.radius_sm, rect),
                corners: 0,
                z: 0.1,
            });
            if rect[2] > 8.0 {
                dl.texts.push(UiText {
                    pos: [rect[0] + 6.0, text_y_centered(rect, pill_font_px)],
                    text: model.output_name.clone(),
                    color: theme.text_muted.0,
                    font_px: pill_font_px,
                    max_width: Some((rect[2] - 12.0).max(0.0)),
                    z: 0.2,
                });
            }
        }
    }

    // Workspace pills.
    for (id, name, active) in &model.workspaces {
        let hit_id = format!("ws:{id}");
        if let Some(rect) = find_rect(&solved, &hit_id).and_then(|r| clip_to_bounds(r, (w, h))) {
            let urgent = urgent_workspaces.contains(id);
            let (fill, border, text_color) = if urgent {
                (
                    theme.border_urgent.with_alpha(0.28).0,
                    theme.border_urgent.0,
                    theme.text_primary.0,
                )
            } else if *active {
                (
                    theme.bg_selected.0,
                    theme.border_focused.0,
                    theme.text_primary.0,
                )
            } else {
                (theme.bg_raised.0, theme.border_subtle.0, theme.text_muted.0)
            };
            dl.rects.push(UiRect {
                rect,
                fill,
                border,
                border_width: safe_border(if *active || urgent { 1.5 } else { 1.0 }, rect),
                radius: safe_radius(theme.radius_sm, rect),
                corners: 0,
                z: 0.1,
            });
            if rect[2] > 6.0 {
                let text_w = approx_text_width(name, pill_font_px);
                let tx = rect[0] + ((rect[2] - text_w).max(0.0) * 0.5).min(8.0);
                dl.texts.push(UiText {
                    pos: [tx, text_y_centered(rect, pill_font_px)],
                    text: name.clone(),
                    color: text_color,
                    font_px: pill_font_px,
                    max_width: Some((rect[2] - 8.0).max(0.0)),
                    z: 0.2,
                });
            }
            dl.hit_boxes.push(UiHitBox { id: hit_id, rect });
        }
    }

    // Center focused window title.
    if !model.focused_title.is_empty() {
        if let Some(rect) = find_rect(&solved, "bar:center").and_then(|r| clip_to_bounds(r, (w, h)))
        {
            if rect[2] > 8.0 {
                let est_w = approx_text_width(&model.focused_title, font_px);
                let tx = rect[0] + ((rect[2] - est_w).max(0.0) * 0.5);
                dl.texts.push(UiText {
                    pos: [tx, text_y_centered(rect, font_px)],
                    text: model.focused_title.clone(),
                    color: theme.text_primary.0,
                    font_px,
                    max_width: Some(rect[2]),
                    z: 0.2,
                });
            }
        }
    }

    // Notice pill.
    if let Some((label, color)) = notice {
        if let Some(rect) = find_rect(&solved, "bar:notice").and_then(|r| clip_to_bounds(r, (w, h)))
        {
            let c = color.map(|v| {
                if v.is_finite() {
                    v.clamp(0.0, 1.0)
                } else {
                    0.0
                }
            });
            dl.rects.push(UiRect {
                rect,
                fill: [c[0], c[1], c[2], 0.28],
                border: [c[0], c[1], c[2], 1.0],
                border_width: safe_border(1.5, rect),
                radius: safe_radius(theme.radius_sm, rect),
                corners: 0,
                z: 0.1,
            });
            if rect[2] > 6.0 {
                dl.texts.push(UiText {
                    pos: [
                        rect[0] + 8.0_f32.min(rect[2] * 0.25),
                        text_y_centered(rect, pill_font_px),
                    ],
                    text: label.trim().to_owned(),
                    color: theme.text_primary.0,
                    font_px: pill_font_px,
                    max_width: Some((rect[2] - 10.0).max(0.0)),
                    z: 0.2,
                });
            }
        }
    }

    // Projection toggle pill.
    if let Some(rect) =
        find_rect(&solved, "toggle_projection").and_then(|r| clip_to_bounds(r, (w, h)))
    {
        let lower = proj_label.to_ascii_lowercase();
        let is_3d = lower.contains("3d") || lower.contains("persp");
        let (fill, border, text_color) = if is_3d {
            (theme.bg_selected.0, theme.accent.0, theme.text_primary.0)
        } else {
            (
                theme.bg_raised.0,
                theme.border_subtle.0,
                theme.text_primary.0,
            )
        };
        dl.rects.push(UiRect {
            rect,
            fill,
            border,
            border_width: safe_border(if is_3d { 1.5 } else { 1.0 }, rect),
            radius: safe_radius(theme.radius_sm, rect),
            corners: 0,
            z: 0.1,
        });
        if rect[2] > 6.0 {
            let est_w = approx_text_width(proj_label, pill_font_px);
            let tx = rect[0] + ((rect[2] - est_w).max(0.0) * 0.5);
            dl.texts.push(UiText {
                pos: [tx, text_y_centered(rect, pill_font_px)],
                text: proj_label.to_owned(),
                color: text_color,
                font_px: pill_font_px,
                max_width: Some((rect[2] - 8.0).max(0.0)),
                z: 0.2,
            });
        }
        dl.hit_boxes.push(UiHitBox {
            id: "toggle_projection".to_owned(),
            rect,
        });
    }

    // Overview toggle pill.
    if let Some(rect) =
        find_rect(&solved, "toggle_overview").and_then(|r| clip_to_bounds(r, (w, h)))
    {
        let (fill, border, text_color) = if model.overview {
            (
                theme.bg_selected.0,
                theme.border_focused.0,
                theme.text_primary.0,
            )
        } else {
            (theme.bg_raised.0, theme.border_subtle.0, theme.text_muted.0)
        };
        dl.rects.push(UiRect {
            rect,
            fill,
            border,
            border_width: safe_border(if model.overview { 1.5 } else { 1.0 }, rect),
            radius: safe_radius(theme.radius_sm, rect),
            corners: 0,
            z: 0.1,
        });
        if rect[2] > 6.0 {
            let est_w = approx_text_width(overview_label, pill_font_px);
            let tx = rect[0] + ((rect[2] - est_w).max(0.0) * 0.5);
            dl.texts.push(UiText {
                pos: [tx, text_y_centered(rect, pill_font_px)],
                text: overview_label.to_owned(),
                color: text_color,
                font_px: pill_font_px,
                max_width: Some((rect[2] - 8.0).max(0.0)),
                z: 0.2,
            });
        }
        dl.hit_boxes.push(UiHitBox {
            id: "toggle_overview".to_owned(),
            rect,
        });
    }

    // Window count badge.
    if let Some(rect) = find_rect(&solved, "bar:win_count").and_then(|r| clip_to_bounds(r, (w, h)))
    {
        dl.rects.push(UiRect {
            rect,
            fill: theme.bg_panel.0,
            border: theme.border_subtle.0,
            border_width: safe_border(1.0, rect),
            radius: safe_radius(theme.radius_sm, rect),
            corners: 0,
            z: 0.1,
        });
        if rect[2] > 6.0 {
            let est_w = approx_text_width(&win_count_label, pill_font_px);
            let tx = rect[0] + ((rect[2] - est_w).max(0.0) * 0.5);
            dl.texts.push(UiText {
                pos: [tx, text_y_centered(rect, pill_font_px)],
                text: win_count_label,
                color: theme.text_muted.0,
                font_px: pill_font_px,
                max_width: Some((rect[2] - 8.0).max(0.0)),
                z: 0.2,
            });
        }
    }

    dl
}

/// Width of the floating [`build_perf_hud`] card before clamping to the surface.
pub const PERF_HUD_WIDTH: f32 = 320.0;

/// A finite, non-negative `f64` (anything else reads as `0`).
#[inline]
fn finite_non_neg(v: f64) -> f64 {
    if v.is_finite() {
        v.max(0.0)
    } else {
        0.0
    }
}

/// One row of the perf card: what [`build_perf_hud`] lays out and draws.
enum PerfRow {
    /// Plain text line.
    Line { text: String, muted: bool },
    /// Section caption.
    Caption(String),
    /// `label  [bar]  value` with the bar filled to `fraction`.
    Bar {
        label: String,
        value: String,
        fraction: f32,
        gpu: bool,
    },
    /// Highlighted notice pill.
    Notice { text: String, color: [f32; 4] },
}

/// Build the native `glyph-ui` floating performance & telemetry HUD card (`LayerZ::Overlay`).
///
/// `bounds` is the whole HUD surface (the output, in logical px); the card floats in its
/// top-right corner, below the status bar (`theme.bar_height`) with a 12 px margin, about
/// [`PERF_HUD_WIDTH`] wide and as tall as its rows (rows that do not fit are dropped). Rows:
/// header (`STAGE PERF` and the `close_perf_hud` `[x]` button), FPS/jank/wake summary, frame
/// time percentiles, one proportional bar per `phase_ms` entry, one per `gpu_passes_ms` entry
/// when there are any, RSS/VRAM, resource counts, live-reload generations, then every notice
/// as a highlighted pill. Every rect is finite, non-negative and inside `bounds`.
#[must_use]
pub fn build_perf_hud(model: &PerfHudModel, bounds: (f32, f32), theme: &ThemeTokens) -> UiDrawList {
    let bw = clean_non_neg(bounds.0);
    let bh = clean_non_neg(bounds.1);
    let mut dl = UiDrawList::new(bw, bh);
    let margin = 12.0_f32;
    let top = clean_non_neg(theme.bar_height) + margin;
    let card_w = PERF_HUD_WIDTH.min(bw - 2.0 * margin);
    let avail_h = bh - top - margin;
    if card_w < 48.0 || avail_h < 24.0 {
        return dl;
    }

    let font_px = (clean_non_neg(theme.font_px).max(8.0) - 1.0).max(8.0);
    let small_px = (font_px - 1.5).max(8.0);
    let pad = clean_non_neg(theme.spacing).clamp(4.0, 12.0);
    let row_h = font_px + 6.0;
    let row_gap = 2.0_f32;

    let mut rows: Vec<PerfRow> = vec![
        PerfRow::Line {
            text: format!(
                "FPS {:.1}  jank20: {}  wake: {:.0}/s",
                finite_non_neg(model.fps),
                model.jank20,
                finite_non_neg(model.wake_hz)
            ),
            muted: false,
        },
        PerfRow::Line {
            text: format!(
                "p50 {:.2}  p95 {:.2}  max {:.2} ms",
                finite_non_neg(model.frame_p50_ms),
                finite_non_neg(model.frame_p95_ms),
                finite_non_neg(model.frame_max_ms)
            ),
            muted: false,
        },
    ];
    let bar_rows = |rows: &mut Vec<PerfRow>, entries: &[(String, f64)], gpu: bool| {
        let total: f64 = entries.iter().map(|(_, v)| finite_non_neg(*v)).sum();
        for (label, v) in entries {
            let v = finite_non_neg(*v);
            let fraction = if total > 0.0 {
                (v / total).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            rows.push(PerfRow::Bar {
                label: label.clone(),
                value: format!("{v:.2}"),
                fraction,
                gpu,
            });
        }
    };
    if !model.phase_ms.is_empty() {
        rows.push(PerfRow::Caption("CPU phases (ms)".to_owned()));
        bar_rows(&mut rows, &model.phase_ms, false);
    }
    if !model.gpu_passes_ms.is_empty() {
        rows.push(PerfRow::Caption("GPU passes (ms)".to_owned()));
        bar_rows(&mut rows, &model.gpu_passes_ms, true);
    }
    let mut mem = format!("RSS {:.0} MiB", finite_non_neg(model.rss_mib));
    if let Some(used) = model.vram_used_mib {
        match model.vram_budget_mib {
            Some(budget) => mem.push_str(&format!(
                "  VRAM {:.0}/{:.0} MiB",
                finite_non_neg(used),
                finite_non_neg(budget)
            )),
            None => mem.push_str(&format!("  VRAM {:.0} MiB", finite_non_neg(used))),
        }
    }
    rows.push(PerfRow::Line {
        text: mem,
        muted: true,
    });
    rows.push(PerfRow::Line {
        text: format!(
            "win: {}  tex: {}  dma: {}  shm: {}",
            model.window_count, model.gpu_textures, model.dmabuf_frames, model.shm_frames
        ),
        muted: true,
    });
    rows.push(PerfRow::Line {
        text: format!("cfg#{}  shd#{}", model.config_gen, model.shader_gen),
        muted: true,
    });
    for (text, color) in &model.notices {
        rows.push(PerfRow::Notice {
            text: text.clone(),
            color: *color,
        });
    }

    // Keep the rows that fit under the header.
    let header_h = font_px + 10.0;
    let fixed_h = pad * 2.0 + header_h + row_gap;
    let fit = if avail_h > fixed_h {
        (((avail_h - fixed_h) + row_gap) / (row_h + row_gap)).floor() as usize
    } else {
        0
    };
    rows.truncate(fit);
    let card_h = (fixed_h + rows.len() as f32 * (row_h + row_gap)).min(avail_h);
    let origin = (bw - margin - card_w, top);

    let label_w = (card_w * 0.38).max(0.0);
    let value_w = approx_text_width("000.00", small_px) + 4.0;
    let close_w = (approx_text_width("[x]", font_px) + 10.0).min(card_w * 0.25);
    let mut children = vec![LayoutNode::new("perf:header")
        .with_flow(Flow::Row)
        .with_align(Align::Center)
        .with_gap(6.0)
        .with_walk(Walk {
            width: Size::Fill { weight: 1.0 },
            height: Size::Fixed(header_h),
            ..Walk::default()
        })
        .with_children(vec![
            LayoutNode::new("perf:title").with_walk(Walk::fill()),
            LayoutNode::new("close_perf_hud").with_walk(Walk {
                width: Size::Fixed(close_w),
                height: Size::Fill { weight: 1.0 },
                ..Walk::default()
            }),
        ])];
    for (i, row) in rows.iter().enumerate() {
        let node = LayoutNode::new(format!("perf:row:{i}")).with_walk(Walk {
            width: Size::Fill { weight: 1.0 },
            height: Size::Fixed(row_h),
            ..Walk::default()
        });
        let node = if let PerfRow::Bar { .. } = row {
            node.with_flow(Flow::Row)
                .with_align(Align::Center)
                .with_gap(6.0)
                .with_children(vec![
                    LayoutNode::new(format!("perf:row:{i}:label")).with_walk(Walk {
                        width: Size::Fixed(label_w),
                        height: Size::Fill { weight: 1.0 },
                        ..Walk::default()
                    }),
                    LayoutNode::new(format!("perf:row:{i}:bar")).with_walk(Walk {
                        width: Size::Fill { weight: 1.0 },
                        height: Size::Fixed((row_h * 0.45).max(2.0)),
                        ..Walk::default()
                    }),
                    LayoutNode::new(format!("perf:row:{i}:value")).with_walk(Walk {
                        width: Size::Fixed(value_w),
                        height: Size::Fill { weight: 1.0 },
                        ..Walk::default()
                    }),
                ])
        } else {
            node
        };
        children.push(node);
    }
    let root = LayoutNode::new("perf:card")
        .with_flow(Flow::Column)
        .with_align(Align::Stretch)
        .with_padding(Edges::all(pad))
        .with_gap(row_gap)
        .with_walk(Walk::fixed(card_w, card_h))
        .with_children(children);
    let solved = solve_layout(&root, (card_w, card_h));
    // Solved rects are card-local: move them to the card's place, then clip to the card.
    let Some(card) = clip_to_bounds([origin.0, origin.1, card_w, card_h], (bw, bh)) else {
        return dl;
    };
    let place = |id: &str| {
        find_rect(&solved, id)
            .map(|r| [r[0] + origin.0, r[1] + origin.1, r[2], r[3]])
            .and_then(|r| clip_to_rect(r, card))
    };

    dl.rects.push(UiRect {
        rect: card,
        fill: theme.bg_panel.with_alpha(0.92).0,
        border: theme.border_subtle.0,
        border_width: safe_border(1.0, card),
        radius: safe_radius(theme.radius_md, card),
        corners: 0,
        z: 0.0,
    });
    let text = |dl: &mut UiDrawList, rect: [f32; 4], s: String, color, px: f32, z: f32| {
        if rect[2] > 4.0 {
            dl.texts.push(UiText {
                pos: [rect[0] + 2.0, text_y_centered(rect, px)],
                text: s,
                color,
                font_px: px,
                max_width: Some((rect[2] - 4.0).max(0.0)),
                z,
            });
        }
    };
    if let Some(r) = place("perf:title") {
        text(
            &mut dl,
            r,
            "STAGE PERF".to_owned(),
            theme.accent.0,
            font_px,
            0.2,
        );
    }
    if let Some(r) = place("close_perf_hud") {
        dl.rects.push(UiRect {
            rect: r,
            fill: theme.bg_raised.0,
            border: theme.border_subtle.0,
            border_width: safe_border(1.0, r),
            radius: safe_radius(theme.radius_sm, r),
            corners: 0,
            z: 0.1,
        });
        text(
            &mut dl,
            r,
            "[x]".to_owned(),
            theme.text_muted.0,
            font_px,
            0.2,
        );
        dl.hit_boxes.push(UiHitBox {
            id: "close_perf_hud".to_owned(),
            rect: r,
        });
    }
    for (i, row) in rows.into_iter().enumerate() {
        let id = format!("perf:row:{i}");
        match row {
            PerfRow::Line { text: s, muted } => {
                if let Some(r) = place(&id) {
                    let c = if muted {
                        theme.text_muted.0
                    } else {
                        theme.text_primary.0
                    };
                    text(&mut dl, r, s, c, font_px, 0.2);
                }
            }
            PerfRow::Caption(s) => {
                if let Some(r) = place(&id) {
                    text(&mut dl, r, s, theme.text_muted.0, small_px, 0.2);
                }
            }
            PerfRow::Bar {
                label,
                value,
                fraction,
                gpu,
            } => {
                if let Some(r) = place(&format!("{id}:label")) {
                    text(&mut dl, r, label, theme.text_primary.0, small_px, 0.2);
                }
                if let Some(track) = place(&format!("{id}:bar")) {
                    dl.rects.push(UiRect {
                        rect: track,
                        fill: theme.bg_raised.0,
                        border: [0.0; 4],
                        border_width: 0.0,
                        radius: safe_radius(2.0, track),
                        corners: 0,
                        z: 0.1,
                    });
                    let fill_w = track[2] * fraction.clamp(0.0, 1.0);
                    if fill_w > 0.5 {
                        let r = [track[0], track[1], fill_w, track[3]];
                        let c = if gpu {
                            theme.border_focused.0
                        } else {
                            theme.accent.0
                        };
                        dl.rects.push(UiRect {
                            rect: r,
                            fill: c,
                            border: [0.0; 4],
                            border_width: 0.0,
                            radius: safe_radius(2.0, r),
                            corners: 0,
                            z: 0.15,
                        });
                    }
                }
                if let Some(r) = place(&format!("{id}:value")) {
                    text(&mut dl, r, value, theme.text_muted.0, small_px, 0.2);
                }
            }
            PerfRow::Notice { text: s, color } => {
                if let Some(row) = place(&id) {
                    let pill_w = (approx_text_width(&s, small_px) + 12.0).min(row[2]);
                    let r = [row[0], row[1], pill_w, row[3]];
                    let color = color.map(|c| {
                        if c.is_finite() {
                            c.clamp(0.0, 1.0)
                        } else {
                            0.0
                        }
                    });
                    dl.rects.push(UiRect {
                        rect: r,
                        fill: [color[0], color[1], color[2], 0.28],
                        border: [color[0], color[1], color[2], 1.0],
                        border_width: safe_border(1.0, r),
                        radius: safe_radius(theme.radius_sm, r),
                        corners: 0,
                        z: 0.1,
                    });
                    text(&mut dl, r, s, theme.text_primary.0, small_px, 0.2);
                }
            }
        }
    }
    dl
}

/// Build one window's native titlebar surface (with optional `app_id` pill, tab chips, drag handle,
/// and close button).
#[must_use]
pub fn build_title_bar(model: &TitleBarModel, width: f32, theme: &ThemeTokens) -> UiDrawList {
    let w = clean_non_neg(width);
    let h = clean_non_neg(theme.titlebar_height);
    let mut dl = UiDrawList::new(w, h);
    let Some(bar_rect) = clip_to_bounds([0.0, 0.0, w, h], (w, h)) else {
        return dl;
    };

    let font_px = clean_non_neg(theme.font_px).max(8.0);
    let badge_font_px = (font_px - 2.0).max(8.0);
    let tab_font_px = (font_px - 1.0).max(8.0);
    let pad_x = 6.0_f32.min(w * 0.25);
    let pad_y = 3.0_f32.min(h * 0.25);
    let gap = 6.0_f32.min(w * 0.1);

    let border = if model.urgent {
        theme.border_urgent.0
    } else if model.focused {
        theme.border_focused.0
    } else {
        theme.border_subtle.0
    };
    let fill = if model.focused {
        theme.bg_raised.0
    } else {
        theme.bg_panel.0
    };

    dl.rects.push(UiRect {
        rect: bar_rect,
        fill,
        border,
        border_width: safe_border(theme.border_width, bar_rect),
        radius: safe_radius(theme.radius_sm, bar_rect),
        corners: 4 | 8,
        z: 0.0,
    });

    // Base drag handle hit box covers the full titlebar; tab chips and close button are pushed
    // afterwards so reverse-order hit_test gives them priority over dragging.
    dl.hit_boxes.push(UiHitBox {
        id: format!("titlebar:{}", model.window_id),
        rect: bar_rect,
    });

    let close_sz = (h - pad_y * 2.0)
        .clamp(0.0, 20.0)
        .min((w - pad_x * 2.0).max(0.0));
    let show_app_badge = !model.app_id.is_empty() && w >= 80.0;
    let status_badge = model
        .status_badge
        .as_ref()
        .filter(|(label, _)| !label.is_empty() && w >= 120.0);
    let has_tabs = model.tabs.len() > 1;

    let mut row_children = Vec::new();
    if show_app_badge {
        let badge_w = (approx_text_width(&model.app_id, badge_font_px) + 12.0)
            .clamp(24.0, (w * 0.28).max(24.0));
        row_children.push(LayoutNode::new("titlebar:app_id").with_walk(Walk {
            width: Size::Fixed(badge_w),
            height: Size::Fill { weight: 1.0 },
            ..Walk::default()
        }));
    }

    if has_tabs {
        let tab_children: Vec<LayoutNode> = model
            .tabs
            .iter()
            .map(|(tab_id, _, _)| {
                LayoutNode::new(format!("tab:{tab_id}")).with_walk(Walk {
                    width: Size::Fill { weight: 1.0 },
                    height: Size::Fill { weight: 1.0 },
                    max_width: Some(180.0),
                    ..Walk::default()
                })
            })
            .collect();
        row_children.push(
            LayoutNode::new("titlebar:tabs")
                .with_flow(Flow::Row)
                .with_align(Align::Center)
                .with_gap(4.0_f32.min(w * 0.05))
                .with_walk(Walk {
                    width: Size::Fill { weight: 1.0 },
                    height: Size::Fill { weight: 1.0 },
                    ..Walk::default()
                })
                .with_children(tab_children),
        );
    } else {
        row_children.push(LayoutNode::new("titlebar:title").with_walk(Walk {
            width: Size::Fill { weight: 1.0 },
            height: Size::Fill { weight: 1.0 },
            ..Walk::default()
        }));
    }

    if let Some((badge_label, _)) = status_badge {
        let badge_w = (approx_text_width(badge_label, badge_font_px) + 12.0)
            .clamp(24.0, (w * 0.25).max(24.0));
        row_children.push(LayoutNode::new("titlebar:status_badge").with_walk(Walk {
            width: Size::Fixed(badge_w),
            height: Size::Fill { weight: 1.0 },
            ..Walk::default()
        }));
    }

    let close_id = format!("close:{}", model.window_id);
    if close_sz > 0.0 {
        row_children.push(LayoutNode::new(close_id.clone()).with_walk(Walk {
            width: Size::Fixed(close_sz),
            height: Size::Fixed(close_sz),
            ..Walk::default()
        }));
    }

    let root = LayoutNode::new("titlebar:root")
        .with_flow(Flow::Row)
        .with_align(Align::Center)
        .with_padding(Edges::xy(pad_x, pad_y))
        .with_gap(gap)
        .with_walk(Walk::fixed(w, h))
        .with_children(row_children);

    let solved = solve_layout(&root, (w, h));

    // Compact app_id pill badge.
    if show_app_badge {
        if let Some(rect) =
            find_rect(&solved, "titlebar:app_id").and_then(|r| clip_to_bounds(r, (w, h)))
        {
            dl.rects.push(UiRect {
                rect,
                fill: if model.focused {
                    theme.bg_selected.with_alpha(0.75).0
                } else {
                    theme.bg_bar.0
                },
                border: if model.focused {
                    theme.accent.with_alpha(0.65).0
                } else {
                    theme.border_subtle.0
                },
                border_width: safe_border(1.0, rect),
                radius: safe_radius(theme.radius_sm, rect),
                corners: 0,
                z: 0.1,
            });
            if rect[2] > 6.0 {
                let est_w = approx_text_width(&model.app_id, badge_font_px);
                let tx = rect[0] + ((rect[2] - est_w).max(0.0) * 0.5).min(6.0);
                dl.texts.push(UiText {
                    pos: [tx, text_y_centered(rect, badge_font_px)],
                    text: model.app_id.clone(),
                    color: if model.focused {
                        theme.accent.0
                    } else {
                        theme.text_muted.0
                    },
                    font_px: badge_font_px,
                    max_width: Some((rect[2] - 8.0).max(0.0)),
                    z: 0.2,
                });
            }
        }
    }

    if has_tabs {
        for (tab_id, tab_label, tab_active) in &model.tabs {
            let hit_id = format!("tab:{tab_id}");
            if let Some(rect) = find_rect(&solved, &hit_id).and_then(|r| clip_to_bounds(r, (w, h)))
            {
                let (tab_fill, tab_border, tab_text) = if *tab_active {
                    (
                        theme.bg_selected.0,
                        if model.urgent {
                            theme.border_urgent.0
                        } else {
                            theme.border_focused.0
                        },
                        theme.text_primary.0,
                    )
                } else {
                    (theme.bg_panel.0, theme.border_subtle.0, theme.text_muted.0)
                };
                dl.rects.push(UiRect {
                    rect,
                    fill: tab_fill,
                    border: tab_border,
                    border_width: safe_border(if *tab_active { 1.25 } else { 1.0 }, rect),
                    radius: safe_radius(theme.radius_sm, rect),
                    corners: 0,
                    z: 0.12,
                });
                if rect[2] > 8.0 && !tab_label.is_empty() {
                    dl.texts.push(UiText {
                        pos: [rect[0] + 6.0, text_y_centered(rect, tab_font_px)],
                        text: tab_label.clone(),
                        color: tab_text,
                        font_px: tab_font_px,
                        max_width: Some((rect[2] - 12.0).max(0.0)),
                        z: 0.2,
                    });
                }
                dl.hit_boxes.push(UiHitBox { id: hit_id, rect });
            }
        }
    } else if !model.title.is_empty() {
        if let Some(rect) =
            find_rect(&solved, "titlebar:title").and_then(|r| clip_to_bounds(r, (w, h)))
        {
            if rect[2] > 4.0 {
                dl.texts.push(UiText {
                    pos: [rect[0] + 2.0, text_y_centered(rect, font_px)],
                    text: model.title.clone(),
                    color: if model.focused {
                        theme.text_primary.0
                    } else {
                        theme.text_primary.with_alpha(0.82).0
                    },
                    font_px,
                    max_width: Some((rect[2] - 4.0).max(0.0)),
                    z: 0.2,
                });
            }
        }
    }

    // Optional status pill badge right before the close button.
    if let Some((badge_label, badge_color)) = status_badge {
        if let Some(rect) =
            find_rect(&solved, "titlebar:status_badge").and_then(|r| clip_to_bounds(r, (w, h)))
        {
            let r = clean_finite(badge_color[0]).clamp(0.0, 1.0);
            let g = clean_finite(badge_color[1]).clamp(0.0, 1.0);
            let b = clean_finite(badge_color[2]).clamp(0.0, 1.0);
            dl.rects.push(UiRect {
                rect,
                fill: [r, g, b, 0.22],
                border: [r, g, b, 0.85],
                border_width: safe_border(1.0, rect),
                radius: safe_radius(theme.radius_sm, rect),
                corners: 0,
                z: 0.1,
            });
            if rect[2] > 6.0 {
                let est_w = approx_text_width(badge_label, badge_font_px);
                let pad = ((rect[2] - est_w) * 0.5).max(4.0).min(rect[2] * 0.5);
                dl.texts.push(UiText {
                    pos: [rect[0] + pad, text_y_centered(rect, badge_font_px)],
                    text: badge_label.clone(),
                    color: [r, g, b, 1.0],
                    font_px: badge_font_px,
                    max_width: Some((rect[2] - 8.0).max(0.0)),
                    z: 0.2,
                });
            }
        }
    }

    // Crisp close button.
    if let Some(rect) = find_rect(&solved, &close_id).and_then(|r| clip_to_bounds(r, (w, h))) {
        dl.rects.push(UiRect {
            rect,
            fill: if model.urgent {
                theme.border_urgent.with_alpha(0.25).0
            } else {
                theme.bg_panel.0
            },
            border: if model.urgent {
                theme.border_urgent.0
            } else {
                theme.border_subtle.0
            },
            border_width: safe_border(1.0, rect),
            radius: safe_radius(theme.radius_sm, rect),
            corners: 0,
            z: 0.15,
        });
        if rect[2] >= 6.0 && rect[3] >= 6.0 {
            let glyph_px = (rect[3] * 0.72).min(font_px).max(6.0);
            let gx = rect[0] + ((rect[2] - glyph_px * 0.6).max(0.0) * 0.5);
            dl.texts.push(UiText {
                pos: [gx, text_y_centered(rect, glyph_px)],
                text: "×".to_owned(),
                color: if model.urgent {
                    theme.border_urgent.0
                } else if model.focused {
                    theme.text_primary.0
                } else {
                    theme.text_muted.0
                },
                font_px: glyph_px,
                max_width: Some(rect[2]),
                z: 0.25,
            });
        }
        dl.hit_boxes.push(UiHitBox { id: close_id, rect });
    }

    dl
}

/// Build the minimap HUD surface with proportional workspace strips, miniature window rects,
/// and an accent viewport outline showing `[view_offset .. view_offset + view_width]`.
#[must_use]
pub fn build_minimap(model: &MinimapModel, size: (f32, f32), theme: &ThemeTokens) -> UiDrawList {
    let w = clean_non_neg(size.0);
    let h = clean_non_neg(size.1);
    let mut dl = UiDrawList::new(w, h);
    let Some(panel_rect) = clip_to_bounds([0.0, 0.0, w, h], (w, h)) else {
        return dl;
    };

    dl.rects.push(UiRect {
        rect: panel_rect,
        fill: theme.bg_panel.0,
        border: theme.border_subtle.0,
        border_width: safe_border(1.0, panel_rect),
        radius: safe_radius(theme.radius_md, panel_rect),
        corners: 0,
        z: 0.0,
    });

    if model.workspaces.is_empty() {
        return dl;
    }

    let pad = clean_non_neg(theme.spacing).min(w * 0.25).min(h * 0.25);
    let gap = 6.0_f32.min(h * 0.1);
    let row_pad = 4.0_f32.min(w * 0.1).min(h * 0.1);
    let show_labels = w >= 140.0;
    let label_w = (w * 0.22).clamp(32.0, 56.0);
    let label_font_px = (clean_non_neg(theme.font_px) - 2.0).max(8.0);

    let ws_nodes: Vec<LayoutNode> = model
        .workspaces
        .iter()
        .map(|ws| {
            let mut row_children = Vec::new();
            if show_labels {
                row_children.push(
                    LayoutNode::new(format!("minimap:label:{}", ws.workspace_id)).with_walk(Walk {
                        width: Size::Fixed(label_w),
                        height: Size::Fill { weight: 1.0 },
                        ..Walk::default()
                    }),
                );
            }
            row_children.push(
                LayoutNode::new(format!("minimap:track:{}", ws.workspace_id)).with_walk(Walk {
                    width: Size::Fill { weight: 1.0 },
                    height: Size::Fill { weight: 1.0 },
                    ..Walk::default()
                }),
            );
            LayoutNode::new(format!("minimap:ws:{}", ws.workspace_id))
                .with_flow(Flow::Row)
                .with_align(Align::Stretch)
                .with_padding(Edges::all(row_pad))
                .with_gap(6.0_f32.min(w * 0.05))
                .with_walk(Walk {
                    width: Size::Fill { weight: 1.0 },
                    height: Size::Fill { weight: 1.0 },
                    max_height: Some(64.0),
                    ..Walk::default()
                })
                .with_children(row_children)
        })
        .collect();

    let root = LayoutNode::new("minimap:root")
        .with_flow(Flow::Column)
        .with_align(Align::Stretch)
        .with_padding(Edges::all(pad))
        .with_gap(gap)
        .with_walk(Walk::fixed(w, h))
        .with_children(ws_nodes);

    let solved = solve_layout(&root, (w, h));

    for ws in &model.workspaces {
        let ws_hit_id = format!("minimap:ws:{}", ws.workspace_id);
        let Some(row_rect) = find_rect(&solved, &ws_hit_id).and_then(|r| clip_to_bounds(r, (w, h)))
        else {
            continue;
        };

        dl.rects.push(UiRect {
            rect: row_rect,
            fill: if ws.active {
                theme.bg_selected.with_alpha(0.42).0
            } else {
                theme.bg_raised.with_alpha(0.65).0
            },
            border: if ws.active {
                theme.border_focused.0
            } else {
                theme.border_subtle.0
            },
            border_width: safe_border(if ws.active { 1.25 } else { 1.0 }, row_rect),
            radius: safe_radius(theme.radius_sm, row_rect),
            corners: 0,
            z: 0.1,
        });
        dl.hit_boxes.push(UiHitBox {
            id: ws_hit_id,
            rect: row_rect,
        });

        if show_labels && !ws.name.is_empty() {
            let label_id = format!("minimap:label:{}", ws.workspace_id);
            if let Some(lrect) =
                find_rect(&solved, &label_id).and_then(|r| clip_to_bounds(r, (w, h)))
            {
                if lrect[2] > 6.0 {
                    dl.texts.push(UiText {
                        pos: [lrect[0] + 2.0, text_y_centered(lrect, label_font_px)],
                        text: ws.name.clone(),
                        color: if ws.active {
                            theme.text_primary.0
                        } else {
                            theme.text_muted.0
                        },
                        font_px: label_font_px,
                        max_width: Some((lrect[2] - 4.0).max(0.0)),
                        z: 0.2,
                    });
                }
            }
        }

        let track_id = format!("minimap:track:{}", ws.workspace_id);
        let Some(track_rect) = find_rect(&solved, &track_id)
            .and_then(|r| clip_to_rect(r, row_rect))
            .and_then(|r| clip_to_bounds(r, (w, h)))
        else {
            continue;
        };

        // Subtle strip trough background.
        dl.rects.push(UiRect {
            rect: track_rect,
            fill: theme.bg_bar.with_alpha(0.55).0,
            border: [0.0, 0.0, 0.0, 0.0],
            border_width: 0.0,
            radius: safe_radius(2.0, track_rect),
            corners: 0,
            z: 0.12,
        });

        let v0 = clean_finite(ws.view_offset);
        let vw = clean_non_neg(ws.view_width);

        // Compute horizontal and vertical coordinate extents across viewport and windows.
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
            continue;
        }
        let span_x = (max_x - min_x).max(1.0);
        if !min_y.is_finite() || !max_y.is_finite() || max_y <= min_y {
            min_y = 0.0;
            max_y = 1.0;
        }
        let span_y = (max_y - min_y).max(1.0);

        let [tx, ty, tw, th] = track_rect;
        let scale_x = tw / span_x;
        let scale_y = th / span_y;

        // Per-window miniature rects + hit boxes (pushed after workspace hit box so windows win).
        for win in &ws.windows {
            let wx = clean_finite(win.rect[0]);
            let wy = clean_finite(win.rect[1]);
            let ww = clean_non_neg(win.rect[2]);
            let wh = clean_non_neg(win.rect[3]);

            let mx = tx + (wx - min_x) * scale_x;
            let my = ty + (wy - min_y) * scale_y;
            let mw = (ww * scale_x).max(2.0_f32.min(tw));
            let mh = (wh * scale_y).max(2.0_f32.min(th));

            if let Some(mrect) = clip_to_rect([mx, my, mw, mh], track_rect) {
                let (wfill, wborder) = if win.urgent {
                    (
                        theme.border_urgent.with_alpha(0.42).0,
                        theme.border_urgent.0,
                    )
                } else if win.focused {
                    (theme.bg_selected.0, theme.border_focused.0)
                } else {
                    (theme.bg_raised.0, theme.border_subtle.0)
                };
                dl.rects.push(UiRect {
                    rect: mrect,
                    fill: wfill,
                    border: wborder,
                    border_width: safe_border(1.0, mrect),
                    radius: safe_radius(2.0, mrect),
                    corners: 0,
                    z: 0.15,
                });
                dl.hit_boxes.push(UiHitBox {
                    id: format!("minimap:win:{}", win.window_id),
                    rect: mrect,
                });
            }
        }

        // Viewport outline rect `[view_offset .. view_offset + view_width]` in accent color.
        if vw > 0.0 {
            let vx = tx + (v0 - min_x) * scale_x;
            let v_rect_w = (vw * scale_x).max(2.0_f32.min(tw));
            if let Some(vrect) = clip_to_rect([vx, ty, v_rect_w, th], track_rect) {
                dl.rects.push(UiRect {
                    rect: vrect,
                    fill: theme.accent.with_alpha(0.12).0,
                    border: theme.accent.0,
                    border_width: safe_border(theme.border_width, vrect),
                    radius: safe_radius(2.0, vrect),
                    corners: 0,
                    z: 0.25,
                });
            }
        }
    }

    dl
}

/// Build the command palette modal overlay card with query prompt line, filtered item rows,
/// shortcut hints, selected row highlight, and per-row hit boxes (`"palette:<index>"`).
#[must_use]
pub fn build_palette(model: &PaletteModel, size: (f32, f32), theme: &ThemeTokens) -> UiDrawList {
    let w = clean_non_neg(size.0);
    let h = clean_non_neg(size.1);
    let mut dl = UiDrawList::new(w, h);
    let Some(card_rect) = clip_to_bounds([0.0, 0.0, w, h], (w, h)) else {
        return dl;
    };

    dl.rects.push(UiRect {
        rect: card_rect,
        fill: theme.bg_panel.0,
        border: theme.border_focused.0,
        border_width: safe_border(theme.border_width, card_rect),
        radius: safe_radius(theme.radius_md, card_rect),
        corners: 0,
        z: 0.0,
    });

    let font_px = clean_non_neg(theme.font_px).max(8.0);
    let query_font_px = font_px + 1.0;
    let hint_font_px = (font_px - 1.5).max(8.0);
    let pad = clean_non_neg(theme.spacing).min(w * 0.25).min(h * 0.25);
    let gap = 6.0_f32.min(h * 0.1);
    let inner_h = (h - pad * 2.0).max(0.0);
    let query_h = (query_font_px + 12.0).min(inner_h);
    let row_h = (font_px + 12.0).max(20.0);
    let row_gap = 4.0_f32;

    let divider_h = if inner_h > query_h + gap + 1.0 {
        1.0
    } else {
        0.0
    };
    let list_avail_h =
        (inner_h - query_h - divider_h - if divider_h > 0.0 { gap * 2.0 } else { 0.0 }).max(0.0);
    let max_visible = if list_avail_h >= row_h {
        ((list_avail_h + row_gap) / (row_h + row_gap)).floor() as usize
    } else {
        0
    };

    let (start_idx, end_idx) = if max_visible == 0 || model.items.is_empty() {
        (0, 0)
    } else if model.items.len() <= max_visible {
        (0, model.items.len())
    } else {
        let sel = model.selected.min(model.items.len() - 1);
        let start = if sel >= max_visible {
            sel + 1 - max_visible
        } else {
            0
        };
        (start, (start + max_visible).min(model.items.len()))
    };

    let mut root_children = vec![LayoutNode::new("palette:query").with_walk(Walk {
        width: Size::Fill { weight: 1.0 },
        height: Size::Fixed(query_h),
        ..Walk::default()
    })];

    if divider_h > 0.0 {
        root_children.push(LayoutNode::new("palette:divider").with_walk(Walk {
            width: Size::Fill { weight: 1.0 },
            height: Size::Fixed(divider_h),
            ..Walk::default()
        }));

        let row_pad_x = 8.0_f32.min(w * 0.1);
        let row_nodes: Vec<LayoutNode> = (start_idx..end_idx)
            .map(|idx| {
                let (_, shortcut) = &model.items[idx];
                let mut cols =
                    vec![
                        LayoutNode::new(format!("palette:{idx}:name")).with_walk(Walk {
                            width: Size::Fill { weight: 1.0 },
                            height: Size::Fill { weight: 1.0 },
                            ..Walk::default()
                        }),
                    ];
                if !shortcut.is_empty() {
                    let hint_w =
                        (approx_text_width(shortcut, hint_font_px) + 12.0).min((w * 0.35).max(0.0));
                    cols.push(
                        LayoutNode::new(format!("palette:{idx}:hint")).with_walk(Walk {
                            width: Size::Fixed(hint_w),
                            height: Size::Fill { weight: 1.0 },
                            ..Walk::default()
                        }),
                    );
                }
                LayoutNode::new(format!("palette:{idx}"))
                    .with_flow(Flow::Row)
                    .with_align(Align::Center)
                    .with_padding(Edges::xy(row_pad_x, 2.0))
                    .with_gap(8.0_f32.min(w * 0.05))
                    .with_walk(Walk {
                        width: Size::Fill { weight: 1.0 },
                        height: Size::Fixed(row_h),
                        ..Walk::default()
                    })
                    .with_children(cols)
            })
            .collect();

        root_children.push(
            LayoutNode::new("palette:list")
                .with_flow(Flow::Column)
                .with_align(Align::Stretch)
                .with_gap(row_gap)
                .with_walk(Walk {
                    width: Size::Fill { weight: 1.0 },
                    height: Size::Fill { weight: 1.0 },
                    ..Walk::default()
                })
                .with_children(row_nodes),
        );
    }

    let root = LayoutNode::new("palette:root")
        .with_flow(Flow::Column)
        .with_align(Align::Stretch)
        .with_padding(Edges::all(pad))
        .with_gap(gap)
        .with_walk(Walk::fixed(w, h))
        .with_children(root_children);

    let solved = solve_layout(&root, (w, h));

    // Query prompt bar.
    if let Some(qrect) = find_rect(&solved, "palette:query").and_then(|r| clip_to_bounds(r, (w, h)))
    {
        dl.rects.push(UiRect {
            rect: qrect,
            fill: theme.bg_raised.0,
            border: theme.border_subtle.0,
            border_width: safe_border(1.0, qrect),
            radius: safe_radius(theme.radius_sm, qrect),
            corners: 0,
            z: 0.1,
        });
        if qrect[2] > 8.0 {
            dl.texts.push(UiText {
                pos: [qrect[0] + 8.0, text_y_centered(qrect, query_font_px)],
                text: format!("> {}", model.query),
                color: theme.text_primary.0,
                font_px: query_font_px,
                max_width: Some((qrect[2] - 16.0).max(0.0)),
                z: 0.2,
            });
        }
    }

    // Divider line.
    if let Some(drect) =
        find_rect(&solved, "palette:divider").and_then(|r| clip_to_bounds(r, (w, h)))
    {
        dl.rects.push(UiRect {
            rect: drect,
            fill: theme.border_subtle.with_alpha(0.55).0,
            border: [0.0, 0.0, 0.0, 0.0],
            border_width: 0.0,
            radius: 0.0,
            corners: 0,
            z: 0.1,
        });
    }

    // Filtered command rows.
    for idx in start_idx..end_idx {
        let hit_id = format!("palette:{idx}");
        let Some(rrect) = find_rect(&solved, &hit_id).and_then(|r| clip_to_bounds(r, (w, h)))
        else {
            continue;
        };
        let selected = idx == model.selected;
        let (name, shortcut) = &model.items[idx];

        dl.rects.push(UiRect {
            rect: rrect,
            fill: if selected {
                theme.bg_selected.0
            } else {
                theme.bg_raised.with_alpha(0.35).0
            },
            border: if selected {
                theme.border_focused.0
            } else {
                [0.0, 0.0, 0.0, 0.0]
            },
            border_width: if selected {
                safe_border(1.0, rrect)
            } else {
                0.0
            },
            radius: safe_radius(theme.radius_sm, rrect),
            corners: 0,
            z: 0.1,
        });

        if let Some(nrect) =
            find_rect(&solved, &format!("palette:{idx}:name")).and_then(|r| clip_to_rect(r, rrect))
        {
            if nrect[2] > 4.0 && !name.is_empty() {
                dl.texts.push(UiText {
                    pos: [nrect[0], text_y_centered(nrect, font_px)],
                    text: name.clone(),
                    color: theme.text_primary.0,
                    font_px,
                    max_width: Some(nrect[2]),
                    z: 0.2,
                });
            }
        }

        if !shortcut.is_empty() {
            if let Some(hrect) = find_rect(&solved, &format!("palette:{idx}:hint"))
                .and_then(|r| clip_to_rect(r, rrect))
            {
                if hrect[2] > 6.0 {
                    dl.rects.push(UiRect {
                        rect: hrect,
                        fill: if selected {
                            theme.bg_panel.with_alpha(0.65).0
                        } else {
                            theme.bg_bar.with_alpha(0.6).0
                        },
                        border: theme.border_subtle.with_alpha(0.65).0,
                        border_width: safe_border(1.0, hrect),
                        radius: safe_radius(theme.radius_sm, hrect),
                        corners: 0,
                        z: 0.15,
                    });
                    let est_w = approx_text_width(shortcut, hint_font_px);
                    let hx = hrect[0] + ((hrect[2] - est_w).max(0.0) * 0.5);
                    dl.texts.push(UiText {
                        pos: [hx, text_y_centered(hrect, hint_font_px)],
                        text: shortcut.clone(),
                        color: if selected {
                            theme.accent.0
                        } else {
                            theme.text_muted.0
                        },
                        font_px: hint_font_px,
                        max_width: Some((hrect[2] - 6.0).max(0.0)),
                        z: 0.25,
                    });
                }
            }
        }

        dl.hit_boxes.push(UiHitBox {
            id: hit_id,
            rect: rrect,
        });
    }

    dl
}

/// Emit a crisp SDF outer border/shadow frame around a window slab.
///
/// All emitted rects have transparent interior fills (`alpha = 0.0`) so they frame the window
/// content without occluding it, and stay strictly inside `[0..width, 0..height]`.
#[must_use]
pub fn build_window_frame(
    width: f32,
    height: f32,
    focused: bool,
    urgent: bool,
    theme: &ThemeTokens,
) -> UiDrawList {
    let w = clean_non_neg(width);
    let h = clean_non_neg(height);
    let mut dl = UiDrawList::new(w, h);
    if w <= 0.0 || h <= 0.0 {
        return dl;
    }

    let max_inset = (w.min(h) * 0.25).max(0.0);
    let halo_inset = 1.0_f32.min(max_inset);
    let border_inset = 2.0_f32.min(max_inset);

    let mut children = vec![LayoutNode::new("frame:shadow").with_walk(Walk::fill())];
    if focused || urgent {
        children.push(LayoutNode::new("frame:halo").with_walk(Walk {
            margin: Edges::all(halo_inset),
            ..Walk::fill()
        }));
    }
    children.push(LayoutNode::new("frame:border").with_walk(Walk {
        margin: Edges::all(border_inset),
        ..Walk::fill()
    }));

    let root = LayoutNode::new("frame:root")
        .with_flow(Flow::Overlay)
        .with_align(Align::Center)
        .with_walk(Walk::fixed(w, h))
        .with_children(children);

    let solved = solve_layout(&root, (w, h));
    let transparent = [0.0, 0.0, 0.0, 0.0];

    // Soft outer drop-shadow ring.
    if let Some(srect) = find_rect(&solved, "frame:shadow").and_then(|r| clip_to_bounds(r, (w, h)))
    {
        dl.rects.push(UiRect {
            rect: srect,
            fill: transparent,
            border: theme
                .bg_scrim
                .with_alpha(if focused || urgent { 0.55 } else { 0.35 })
                .0,
            border_width: safe_border(clean_non_neg(theme.border_width) * 2.0, srect),
            radius: safe_radius(theme.radius_md, srect),
            corners: 0,
            z: 0.0,
        });
    }

    // Subtle focus/urgent halo ring.
    if focused || urgent {
        if let Some(hrect) =
            find_rect(&solved, "frame:halo").and_then(|r| clip_to_bounds(r, (w, h)))
        {
            let halo_color = if urgent {
                theme.border_urgent.with_alpha(0.38).0
            } else {
                theme.border_focused.with_alpha(0.32).0
            };
            dl.rects.push(UiRect {
                rect: hrect,
                fill: transparent,
                border: halo_color,
                border_width: safe_border(clean_non_neg(theme.border_width) * 1.35, hrect),
                radius: safe_radius(theme.radius_md, hrect),
                corners: 0,
                z: 0.1,
            });
        }
    }

    // Crisp inner SDF border.
    if let Some(brect) = find_rect(&solved, "frame:border").and_then(|r| clip_to_bounds(r, (w, h)))
    {
        let (border_color, bw) = if urgent {
            (theme.border_urgent.0, clean_non_neg(theme.border_width))
        } else if focused {
            (theme.border_focused.0, clean_non_neg(theme.border_width))
        } else {
            (
                theme.border_subtle.0,
                (clean_non_neg(theme.border_width) * 0.75).max(1.0),
            )
        };
        dl.rects.push(UiRect {
            rect: brect,
            fill: transparent,
            border: border_color,
            border_width: safe_border(bw, brect),
            radius: safe_radius(theme.radius_sm, brect),
            corners: 0,
            z: 0.2,
        });
    }

    dl
}

#[cfg(test)]
mod tests {
    use super::*;

    fn center_of(rect: [f32; 4]) -> (f32, f32) {
        (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5)
    }

    fn rects_overlap(a: [f32; 4], b: [f32; 4]) -> bool {
        let eps = 1e-3;
        a[0] + eps < b[0] + b[2]
            && b[0] + eps < a[0] + a[2]
            && a[1] + eps < b[1] + b[3]
            && b[1] + eps < a[1] + a[3]
    }

    fn assert_valid_draw_list(dl: &UiDrawList) {
        assert!(dl.size.0.is_finite() && dl.size.0 >= 0.0);
        assert!(dl.size.1.is_finite() && dl.size.1 >= 0.0);
        let eps = 1e-3;
        for r in &dl.rects {
            for v in r.rect {
                assert!(v.is_finite() && v >= 0.0, "invalid rect: {r:?}");
            }
            assert!(
                r.rect[0] + r.rect[2] <= dl.size.0 + eps,
                "rect overflows width: {:?} > {}",
                r.rect,
                dl.size.0
            );
            assert!(
                r.rect[1] + r.rect[3] <= dl.size.1 + eps,
                "rect overflows height: {:?} > {}",
                r.rect,
                dl.size.1
            );
            assert!(r.border_width.is_finite() && r.border_width >= 0.0);
            assert!(r.radius.is_finite() && r.radius >= 0.0);
            assert!(r.z.is_finite());
        }
        for t in &dl.texts {
            assert!(t.pos[0].is_finite() && t.pos[0] >= 0.0);
            assert!(t.pos[1].is_finite() && t.pos[1] >= 0.0);
            assert!(t.font_px.is_finite() && t.font_px > 0.0);
            if let Some(mw) = t.max_width {
                assert!(mw.is_finite() && mw >= 0.0);
            }
        }
        for hb in &dl.hit_boxes {
            for v in hb.rect {
                assert!(v.is_finite() && v >= 0.0, "invalid hitbox: {hb:?}");
            }
            assert!(hb.rect[0] + hb.rect[2] <= dl.size.0 + eps);
            assert!(hb.rect[1] + hb.rect[3] <= dl.size.1 + eps);
        }
    }

    #[test]
    fn status_bar_pills_do_not_overlap_and_hit_test_accurately() {
        let theme = ThemeTokens::dark();
        let model = StatusBarModel {
            output_name: "DP-1".into(),
            workspaces: vec![
                (1, "code".into(), true),
                (2, "term".into(), false),
                (3, "alert".into(), false),
            ],
            focused_title: "glyph-ui/chrome.rs".into(),
            projection_label: "3D".into(),
            overview: true,
            window_count: 5,
            notice: None,
        };

        let dl = build_status_bar_ext(&model, &[3], 1280.0, &theme);
        assert_valid_draw_list(&dl);

        // Expect workspace pills + projection toggle + overview toggle hit boxes.
        let expected_ids = [
            "ws:1",
            "ws:2",
            "ws:3",
            "toggle_projection",
            "toggle_overview",
        ];
        assert_eq!(dl.hit_boxes.len(), expected_ids.len());

        // No two interactive pills overlap.
        for i in 0..dl.hit_boxes.len() {
            for j in (i + 1)..dl.hit_boxes.len() {
                assert!(
                    !rects_overlap(dl.hit_boxes[i].rect, dl.hit_boxes[j].rect),
                    "hit boxes overlap: {:?} vs {:?}",
                    dl.hit_boxes[i],
                    dl.hit_boxes[j]
                );
            }
        }

        // Hitting each pill center returns its exact id.
        for id in expected_ids {
            let hb = dl.hit_boxes.iter().find(|h| h.id == id).expect(id);
            let (cx, cy) = center_of(hb.rect);
            assert_eq!(dl.hit_test(cx, cy), Some(id));
        }

        // Verify urgent workspace highlight, focused title, mode pills, and window count badge.
        assert!(dl.rects.iter().any(|r| r.border == theme.border_urgent.0));
        assert!(dl.texts.iter().any(|t| t.text == "glyph-ui/chrome.rs"));
        assert!(dl.texts.iter().any(|t| t.text == "3D"));
        assert!(dl.texts.iter().any(|t| t.text == "OVERVIEW"));
        assert!(dl.texts.iter().any(|t| t.text == "5 win"));

        // Empty projection_label falls back to ORTHO.
        let ortho_model = StatusBarModel {
            projection_label: String::new(),
            ..model
        };
        let dl_ortho = build_status_bar(&ortho_model, 1280.0, &theme);
        assert!(dl_ortho.texts.iter().any(|t| t.text == "ORTHO"));
    }

    #[test]
    fn title_bar_styling_and_tabbed_chips_hit_priority() {
        let theme = ThemeTokens::dark();

        // Single-window titlebar: app_id badge, title, drag handle, close button.
        let single = TitleBarModel {
            window_id: 42,
            title: "Editor".into(),
            app_id: "nvim".into(),
            focused: true,
            urgent: false,
            tabs: vec![],
            status_badge: None,
        };
        let dl = build_title_bar(&single, 520.0, &theme);
        assert_valid_draw_list(&dl);
        assert_eq!(dl.rects[0].border, theme.border_focused.0);
        assert!(dl.texts.iter().any(|t| t.text == "nvim"));
        assert!(dl.texts.iter().any(|t| t.text == "Editor"));

        let close_hb = dl.hit_boxes.iter().find(|h| h.id == "close:42").unwrap();
        let (cx, cy) = center_of(close_hb.rect);
        assert_eq!(dl.hit_test(cx, cy), Some("close:42"));
        assert_eq!(
            dl.hit_test(120.0, theme.titlebar_height * 0.5),
            Some("titlebar:42")
        );

        // Urgent titlebar uses urgent border.
        let urgent = TitleBarModel {
            urgent: true,
            ..single
        };
        let dl_urgent = build_title_bar(&urgent, 520.0, &theme);
        assert_eq!(dl_urgent.rects[0].border, theme.border_urgent.0);

        // Tabbed column titlebar: tabs.len() > 1 produces non-overlapping tab chips above drag handle.
        let tabbed = TitleBarModel {
            window_id: 10,
            title: "Column".into(),
            app_id: "term".into(),
            focused: true,
            urgent: false,
            tabs: vec![
                (10, "shell-1".into(), false),
                (11, "shell-2".into(), true),
                (12, "shell-3".into(), false),
            ],
            status_badge: None,
        };
        let dl_tabs = build_title_bar(&tabbed, 640.0, &theme);
        assert_valid_draw_list(&dl_tabs);

        let tab_hbs: Vec<&UiHitBox> = dl_tabs
            .hit_boxes
            .iter()
            .filter(|h| h.id.starts_with("tab:"))
            .collect();
        assert_eq!(tab_hbs.len(), 3);
        for i in 0..tab_hbs.len() {
            for j in (i + 1)..tab_hbs.len() {
                assert!(!rects_overlap(tab_hbs[i].rect, tab_hbs[j].rect));
            }
            let (tx, ty) = center_of(tab_hbs[i].rect);
            assert_eq!(dl_tabs.hit_test(tx, ty), Some(tab_hbs[i].id.as_str()));
        }
        let close_tabbed = dl_tabs
            .hit_boxes
            .iter()
            .find(|h| h.id == "close:10")
            .unwrap();
        let (ccx, ccy) = center_of(close_tabbed.rect);
        assert_eq!(dl_tabs.hit_test(ccx, ccy), Some("close:10"));
        assert!(dl_tabs
            .rects
            .iter()
            .any(|r| r.fill == theme.bg_selected.0 && r.border == theme.border_focused.0));
    }

    #[test]
    fn title_bar_status_badge_renders_cleanly_without_overlap_and_preserves_close_hit_priority() {
        let theme = ThemeTokens::dark();
        let accent = [0.2, 0.8, 0.5, 1.0];

        // Single-window titlebar with status badge.
        let model = TitleBarModel {
            window_id: 42,
            title: "Editor".into(),
            app_id: "term".into(),
            focused: true,
            urgent: false,
            tabs: vec![],
            status_badge: Some(("RUN".into(), accent)),
        };
        let dl = build_title_bar(&model, 520.0, &theme);
        assert_valid_draw_list(&dl);

        let badge_rect = dl
            .rects
            .iter()
            .find(|r| r.fill == [0.2, 0.8, 0.5, 0.22] && r.border == [0.2, 0.8, 0.5, 0.85])
            .expect("status badge rect");
        assert!((badge_rect.border_width - 1.0).abs() < 1e-6);
        assert!((badge_rect.z - 0.1).abs() < 1e-6);

        let badge_text = dl
            .texts
            .iter()
            .find(|t| t.text == "RUN")
            .expect("status badge text");
        assert_eq!(badge_text.color, [0.2, 0.8, 0.5, 1.0]);
        assert!(badge_text.pos[0] >= badge_rect.rect[0]);
        assert!(badge_text.pos[0] <= badge_rect.rect[0] + badge_rect.rect[2]);

        // Close button stays strictly to the right of the badge and retains hit-test priority.
        let close_hb = dl.hit_boxes.iter().find(|h| h.id == "close:42").unwrap();
        assert!(!rects_overlap(badge_rect.rect, close_hb.rect));
        assert!(badge_rect.rect[0] + badge_rect.rect[2] <= close_hb.rect[0] + 1e-3);
        let (cx, cy) = center_of(close_hb.rect);
        assert_eq!(dl.hit_test(cx, cy), Some("close:42"));

        // Clicking on the status pill falls through to the titlebar drag handle.
        let (bx, by) = center_of(badge_rect.rect);
        assert_eq!(dl.hit_test(bx, by), Some("titlebar:42"));

        // Tabbed titlebar at normal and tight (120px) widths: no overlap with tabs or close button.
        let wait_accent = [0.95, 0.68, 0.18, 1.0];
        let tabbed = TitleBarModel {
            window_id: 10,
            title: "Column".into(),
            app_id: "term".into(),
            focused: true,
            urgent: false,
            tabs: vec![
                (10, "shell-1".into(), false),
                (11, "shell-2".into(), true),
                (12, "shell-3".into(), false),
            ],
            status_badge: Some(("WAIT".into(), wait_accent)),
        };
        for width in [640.0, 120.0] {
            let dl_tabs = build_title_bar(&tabbed, width, &theme);
            assert_valid_draw_list(&dl_tabs);
            let pill = dl_tabs
                .rects
                .iter()
                .find(|r| {
                    r.fill == [0.95, 0.68, 0.18, 0.22] && r.border == [0.95, 0.68, 0.18, 0.85]
                })
                .expect("tabbed status badge rect");
            assert!(dl_tabs.texts.iter().any(|t| t.text == "WAIT"));

            let close_hb = dl_tabs
                .hit_boxes
                .iter()
                .find(|h| h.id == "close:10")
                .unwrap();
            assert!(!rects_overlap(pill.rect, close_hb.rect));
            let (ccx, ccy) = center_of(close_hb.rect);
            assert_eq!(dl_tabs.hit_test(ccx, ccy), Some("close:10"));

            for hb in dl_tabs
                .hit_boxes
                .iter()
                .filter(|h| h.id.starts_with("tab:"))
            {
                assert!(
                    !rects_overlap(pill.rect, hb.rect),
                    "badge {:?} overlapped tab {:?} at width {width}",
                    pill.rect,
                    hb.rect
                );
            }
        }
    }

    #[test]
    fn title_bar_status_badge_omitted_on_narrow_width_and_empty_label() {
        let theme = ThemeTokens::dark();
        let accent = [0.2, 0.8, 0.5, 1.0];

        let base = TitleBarModel {
            window_id: 7,
            title: "Narrow".into(),
            app_id: "term".into(),
            focused: true,
            urgent: false,
            tabs: vec![],
            status_badge: None,
        };
        let with_badge = TitleBarModel {
            status_badge: Some(("RUN".into(), accent)),
            ..base.clone()
        };
        let with_empty = TitleBarModel {
            status_badge: Some((String::new(), accent)),
            ..base.clone()
        };

        // Narrow width (< 120px) omits badge gracefully and matches None identically.
        let dl_narrow_badge = build_title_bar(&with_badge, 90.0, &theme);
        let dl_narrow_none = build_title_bar(&base, 90.0, &theme);
        assert_valid_draw_list(&dl_narrow_badge);
        assert!(!dl_narrow_badge.texts.iter().any(|t| t.text == "RUN"));
        assert_eq!(dl_narrow_badge, dl_narrow_none);

        // Empty badge label renders bit-for-bit identically to None.
        let dl_empty = build_title_bar(&with_empty, 520.0, &theme);
        let dl_none = build_title_bar(&base, 520.0, &theme);
        assert_valid_draw_list(&dl_empty);
        assert_eq!(dl_empty, dl_none);

        // Non-finite color channels are sanitized without panicking.
        let bad_color = TitleBarModel {
            status_badge: Some(("RUN".into(), [f32::NAN, f32::INFINITY, -2.0, 1.0])),
            ..base
        };
        let dl_bad = build_title_bar(&bad_color, 300.0, &theme);
        assert_valid_draw_list(&dl_bad);
    }

    #[test]
    fn minimap_scales_viewport_outline_and_windows_proportionally() {
        let theme = ThemeTokens::dark();
        let model = MinimapModel {
            workspaces: vec![MinimapWorkspace {
                workspace_id: 7,
                name: "main".into(),
                active: true,
                view_offset: 1000.0,
                view_width: 1000.0,
                windows: vec![
                    MinimapWindow {
                        window_id: 101,
                        rect: [0.0, 0.0, 1000.0, 1000.0],
                        focused: false,
                        urgent: false,
                    },
                    MinimapWindow {
                        window_id: 102,
                        rect: [1000.0, 0.0, 1000.0, 1000.0],
                        focused: true,
                        urgent: false,
                    },
                    MinimapWindow {
                        window_id: 103,
                        rect: [2000.0, 0.0, 2000.0, 1000.0],
                        focused: false,
                        urgent: true,
                    },
                ],
            }],
        };

        let dl = build_minimap(&model, (320.0, 96.0), &theme);
        assert_valid_draw_list(&dl);

        let w1 = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == "minimap:win:101")
            .unwrap();
        let w2 = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == "minimap:win:102")
            .unwrap();
        let w3 = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == "minimap:win:103")
            .unwrap();

        // Proportional horizontal scaling: w3 (2000px) is 2x w1 (1000px).
        assert!(((w3.rect[2] / w1.rect[2]) - 2.0).abs() < 0.05);
        assert!((w1.rect[2] - w2.rect[2]).abs() < 0.05);

        // Viewport outline in accent color matches window 2's `[1000..2000]` span.
        let vp_rect = dl
            .rects
            .iter()
            .find(|r| r.border == theme.accent.0)
            .expect("viewport outline rect");
        assert!((vp_rect.rect[0] - w2.rect[0]).abs() < 0.5);
        assert!((vp_rect.rect[2] - w2.rect[2]).abs() < 0.5);

        // Urgent & focused window colors present.
        assert!(dl.rects.iter().any(|r| r.border == theme.border_urgent.0));
        assert!(dl.rects.iter().any(|r| r.border == theme.border_focused.0));

        // Hit testing window hits window id; hitting workspace label hits workspace id.
        let (wx, wy) = center_of(w2.rect);
        assert_eq!(dl.hit_test(wx, wy), Some("minimap:win:102"));
        let ws_hb = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == "minimap:ws:7")
            .unwrap();
        assert_eq!(
            dl.hit_test(ws_hb.rect[0] + 6.0, ws_hb.rect[1] + ws_hb.rect[3] * 0.5),
            Some("minimap:ws:7")
        );
    }

    #[test]
    fn palette_renders_query_selected_row_shortcuts_and_scroll_window() {
        let theme = ThemeTokens::dark();
        let model = PaletteModel {
            query: "split".into(),
            items: vec![
                ("Split Horizontal".into(), "Mod+H".into()),
                ("Split Vertical".into(), "Mod+V".into()),
                ("Toggle Overview".into(), "Mod+O".into()),
            ],
            selected: 1,
        };

        let dl = build_palette(&model, (460.0, 220.0), &theme);
        assert_valid_draw_list(&dl);
        assert!(dl.texts.iter().any(|t| t.text == "> split"));
        assert!(dl.texts.iter().any(|t| t.text == "Split Vertical"));
        assert!(dl.texts.iter().any(|t| t.text == "Mod+V"));

        // Selected row highlighted with bg_selected + border_focused.
        let selected_rows: Vec<&UiRect> = dl
            .rects
            .iter()
            .filter(|r| r.fill == theme.bg_selected.0 && r.border == theme.border_focused.0)
            .collect();
        assert_eq!(selected_rows.len(), 1);

        // Each row has its own palette:<index> hit box.
        for idx in 0..3 {
            let id = format!("palette:{idx}");
            let hb = dl.hit_boxes.iter().find(|h| h.id == id).expect(&id);
            let (cx, cy) = center_of(hb.rect);
            assert_eq!(dl.hit_test(cx, cy), Some(id.as_str()));
        }

        // Scroll window keeps selected item visible when list exceeds viewport height.
        let long_model = PaletteModel {
            query: "cmd".into(),
            items: (0..12)
                .map(|i| (format!("Command {i}"), format!("Alt+{i}")))
                .collect(),
            selected: 10,
        };
        let dl_long = build_palette(&long_model, (420.0, 140.0), &theme);
        assert_valid_draw_list(&dl_long);
        let sel_hb = dl_long
            .hit_boxes
            .iter()
            .find(|h| h.id == "palette:10")
            .expect("scrolled selected row visible");
        let (sx, sy) = center_of(sel_hb.rect);
        assert_eq!(dl_long.hit_test(sx, sy), Some("palette:10"));
    }

    #[test]
    fn window_frame_emits_transparent_sdf_rings_for_states() {
        let theme = ThemeTokens::dark();

        let unfocused = build_window_frame(400.0, 300.0, false, false, &theme);
        assert_valid_draw_list(&unfocused);
        assert_eq!(unfocused.rects.len(), 2);
        assert!(unfocused.rects.iter().all(|r| r.fill[3] == 0.0));
        assert!(unfocused
            .rects
            .iter()
            .any(|r| r.border == theme.border_subtle.0));

        let focused = build_window_frame(400.0, 300.0, true, false, &theme);
        assert_valid_draw_list(&focused);
        assert_eq!(focused.rects.len(), 3);
        assert!(focused.rects.iter().all(|r| r.fill[3] == 0.0));
        assert!(focused
            .rects
            .iter()
            .any(|r| r.border == theme.border_focused.0));

        let urgent = build_window_frame(400.0, 300.0, true, true, &theme);
        assert_valid_draw_list(&urgent);
        assert_eq!(urgent.rects.len(), 3);
        assert!(urgent
            .rects
            .iter()
            .any(|r| r.border == theme.border_urgent.0));
    }

    #[test]
    fn tiny_and_degenerate_viewports_never_emit_nan_or_negative_rects() {
        let theme = ThemeTokens::dark();
        let status = StatusBarModel {
            output_name: "DP-1".into(),
            workspaces: vec![(1, "1".into(), true), (2, "2".into(), false)],
            focused_title: "Window".into(),
            projection_label: "ORTHO".into(),
            overview: false,
            window_count: 2,
            notice: None,
        };
        let title = TitleBarModel {
            window_id: 1,
            title: "Tiny".into(),
            app_id: "app".into(),
            focused: true,
            urgent: false,
            tabs: vec![(1, "A".into(), true), (2, "B".into(), false)],
            status_badge: None,
        };
        let minimap = MinimapModel {
            workspaces: vec![MinimapWorkspace {
                workspace_id: 1,
                name: "ws".into(),
                active: true,
                view_offset: 0.0,
                view_width: 1000.0,
                windows: vec![MinimapWindow {
                    window_id: 1,
                    rect: [0.0, 0.0, 500.0, 500.0],
                    focused: true,
                    urgent: false,
                }],
            }],
        };
        let palette = PaletteModel {
            query: "q".into(),
            items: vec![("Run".into(), "Enter".into())],
            selected: 0,
        };

        for (w, h) in [
            (0.0, 0.0),
            (1.0, 1.0),
            (6.0, 6.0),
            (20.0, 10.0),
            (-10.0, -5.0),
            (f32::NAN, f32::INFINITY),
        ] {
            assert_valid_draw_list(&build_status_bar(&status, w, &theme));
            assert_valid_draw_list(&build_title_bar(&title, w, &theme));
            assert_valid_draw_list(&build_minimap(&minimap, (w, h), &theme));
            assert_valid_draw_list(&build_palette(&palette, (w, h), &theme));
            assert_valid_draw_list(&build_window_frame(w, h, true, true, &theme));
        }
    }

    fn perf_model() -> PerfHudModel {
        PerfHudModel {
            fps: 59.94,
            frame_p50_ms: 4.2,
            frame_p95_ms: 9.81,
            frame_max_ms: 21.5,
            jank20: 2,
            wake_hz: 61.0,
            phase_ms: vec![
                ("input".into(), 0.2),
                ("wm".into(), 0.4),
                ("wayland".into(), 1.1),
                ("upload".into(), 0.8),
                ("plan".into(), 0.6),
                ("encode".into(), 0.3),
                ("present".into(), 2.0),
            ],
            gpu_passes_ms: vec![("stage_world".into(), 1.25), ("stage_hud".into(), 0.12)],
            rss_mib: 412.0,
            vram_used_mib: Some(900.0),
            vram_budget_mib: Some(32_000.0),
            window_count: 4,
            gpu_textures: 6,
            dmabuf_frames: 120,
            shm_frames: 30,
            config_gen: 3,
            shader_gen: 7,
            notices: vec![("stage_quad.wgsl: parse error".into(), [1.0, 0.3, 0.2, 1.0])],
        }
    }

    #[test]
    fn perf_hud_floats_top_right_with_every_section_and_a_close_button() {
        let theme = ThemeTokens::dark();
        let bounds = (1920.0, 1080.0);
        let dl = build_perf_hud(&perf_model(), bounds, &theme);
        assert_valid_draw_list(&dl);
        assert_eq!(dl.size, bounds);

        let card = dl.rects[0].rect;
        assert!(
            (card[0] + card[2] - (bounds.0 - 12.0)).abs() < 1e-3,
            "{card:?}"
        );
        assert!(
            (card[1] - (theme.bar_height + 12.0)).abs() < 1e-3,
            "{card:?}"
        );
        assert!((card[2] - PERF_HUD_WIDTH).abs() < 1e-3, "{card:?}");
        for r in &dl.rects {
            let inside = r.rect[0] >= card[0] - 1e-3
                && r.rect[1] >= card[1] - 1e-3
                && r.rect[0] + r.rect[2] <= card[0] + card[2] + 1e-3
                && r.rect[1] + r.rect[3] <= card[1] + card[3] + 1e-3;
            assert!(inside, "{:?} escapes the card {card:?}", r.rect);
        }

        let texts: Vec<&str> = dl.texts.iter().map(|t| t.text.as_str()).collect();
        for want in [
            "STAGE PERF",
            "FPS 59.9  jank20: 2  wake: 61/s",
            "p50 4.20  p95 9.81  max 21.50 ms",
            "present",
            "stage_world",
            "RSS 412 MiB  VRAM 900/32000 MiB",
            "win: 4  tex: 6  dma: 120  shm: 30",
            "cfg#3  shd#7",
            "stage_quad.wgsl: parse error",
        ] {
            assert!(texts.contains(&want), "missing {want:?} in {texts:?}");
        }
        assert_eq!(dl.hit_test_close(), Some("close_perf_hud"));
    }

    impl UiDrawList {
        /// Hit-test the centre of the `close_perf_hud` box (test helper).
        fn hit_test_close(&self) -> Option<&str> {
            let hb = self.hit_boxes.iter().find(|h| h.id == "close_perf_hud")?;
            let (x, y) = center_of(hb.rect);
            self.hit_test(x, y)
        }
    }

    #[test]
    fn perf_hud_bars_are_proportional_and_survive_hostile_numbers() {
        let theme = ThemeTokens::dark();
        let mut model = perf_model();
        model.phase_ms = vec![("a".into(), 1.0), ("b".into(), 3.0)];
        model.gpu_passes_ms.clear();
        model.notices.clear();
        let dl = build_perf_hud(&model, (1280.0, 720.0), &theme);
        assert_valid_draw_list(&dl);
        // Bars: (track, fill) pairs at z 0.1 / 0.15; fills are 1/4 and 3/4 of their tracks.
        let tracks: Vec<[f32; 4]> = dl
            .rects
            .iter()
            .filter(|r| (r.z - 0.1).abs() < 1e-6 && r.border_width == 0.0)
            .map(|r| r.rect)
            .collect();
        let fills: Vec<[f32; 4]> = dl
            .rects
            .iter()
            .filter(|r| (r.z - 0.15).abs() < 1e-6)
            .map(|r| r.rect)
            .collect();
        assert_eq!((tracks.len(), fills.len()), (2, 2), "{:?}", dl.rects);
        assert!((fills[0][2] / tracks[0][2] - 0.25).abs() < 1e-3);
        assert!((fills[1][2] / tracks[1][2] - 0.75).abs() < 1e-3);
        assert!(!dl.texts.iter().any(|t| t.text.contains("GPU passes")));

        model.fps = f64::NAN;
        model.frame_max_ms = f64::INFINITY;
        model.rss_mib = -5.0;
        model.phase_ms = vec![("nan".into(), f64::NAN), ("neg".into(), -1.0)];
        model.notices = vec![("bad colour".into(), [f32::NAN, 2.0, -1.0, 1.0])];
        let dl = build_perf_hud(&model, (1280.0, 720.0), &theme);
        assert_valid_draw_list(&dl);
        for r in &dl.rects {
            assert!(
                r.fill.iter().chain(&r.border).all(|c| c.is_finite()),
                "{r:?}"
            );
        }
        assert!(dl.texts.iter().any(|t| t.text.starts_with("FPS 0.0")));
    }

    #[test]
    fn perf_hud_degenerate_and_tiny_bounds_stay_inside_or_empty() {
        let theme = ThemeTokens::dark();
        let model = perf_model();
        for bounds in [
            (0.0, 0.0),
            (-10.0, 500.0),
            (f32::NAN, f32::INFINITY),
            (40.0, 40.0),
            (60.0, 50.0),
        ] {
            let dl = build_perf_hud(&model, bounds, &theme);
            assert_valid_draw_list(&dl);
            assert!(dl.rects.is_empty(), "{bounds:?}: {:?}", dl.rects);
        }
        // Small but usable: the card shrinks to fit and drops rows that do not fit.
        for bounds in [(120.0, 120.0), (200.0, 90.0), (340.0, 200.0)] {
            let dl = build_perf_hud(&model, bounds, &theme);
            assert_valid_draw_list(&dl);
            assert!(!dl.rects.is_empty(), "{bounds:?}");
            assert!(dl.texts.len() < 20, "{bounds:?}: rows must be dropped");
            let card = dl.rects[0].rect;
            assert!(card[2] <= bounds.0 - 24.0 + 1e-3, "{bounds:?}: {card:?}");
        }
    }

    #[test]
    fn status_bar_notice_pill_sits_left_of_the_mode_pills_without_overlap() {
        let theme = ThemeTokens::dark();
        let mut model = StatusBarModel {
            output_name: "DP-1".into(),
            workspaces: vec![(1, "code".into(), true), (2, "term".into(), false)],
            focused_title: "a long focused window title for the centre".into(),
            projection_label: "3D".into(),
            overview: false,
            window_count: 3,
            notice: Some(("shader error: stage_quad.wgsl".into(), [1.0, 0.3, 0.2, 1.0])),
        };
        for width in [1920.0, 1280.0, 900.0, 640.0, 420.0] {
            let dl = build_status_bar_ext(&model, &[], width, &theme);
            assert_valid_draw_list(&dl);
            let notice = dl
                .texts
                .iter()
                .find(|t| t.text == "shader error: stage_quad.wgsl")
                .unwrap_or_else(|| panic!("{width}: notice text missing"));
            let pill = dl
                .rects
                .iter()
                .find(|r| r.border == [1.0, 0.3, 0.2, 1.0])
                .unwrap_or_else(|| panic!("{width}: notice pill missing"))
                .rect;
            assert!(notice.pos[0] >= pill[0] && notice.pos[0] < pill[0] + pill[2]);
            let proj = dl
                .hit_boxes
                .iter()
                .find(|h| h.id == "toggle_projection")
                .expect("projection pill")
                .rect;
            assert!(
                pill[0] + pill[2] <= proj[0] + 1e-3,
                "{width}: {pill:?} vs {proj:?}"
            );
            for hb in &dl.hit_boxes {
                assert!(
                    !rects_overlap(pill, hb.rect),
                    "{width}: {pill:?} overlaps {hb:?}"
                );
            }
            for r in &dl.rects {
                if r.rect != pill && r.rect != dl.rects[0].rect {
                    assert!(
                        !rects_overlap(pill, r.rect),
                        "{width}: {pill:?} overlaps {r:?}"
                    );
                }
            }
        }
        // Blank notices draw nothing.
        model.notice = Some(("   ".into(), [1.0, 0.0, 0.0, 1.0]));
        let blank = build_status_bar_ext(&model, &[], 1280.0, &theme);
        model.notice = None;
        assert_eq!(blank, build_status_bar_ext(&model, &[], 1280.0, &theme));
    }

    #[test]
    fn chrome_models_and_layout_types_round_trip_through_json() {
        fn round_trip<T>(v: &T)
        where
            T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
        {
            let json = serde_json::to_string(v).expect("serialize");
            let back: T = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(&back, v, "{json}");
        }
        round_trip(&StatusBarModel {
            output_name: "DP-1".into(),
            workspaces: vec![(1, "a".into(), true)],
            focused_title: "t".into(),
            projection_label: "3D".into(),
            overview: true,
            window_count: 2,
            notice: Some(("n".into(), [0.5, 0.25, 1.0, 1.0])),
        });
        round_trip(&TitleBarModel {
            window_id: 9,
            title: "shell".into(),
            tabs: vec![(1, "x".into(), false)],
            status_badge: Some(("b".into(), [1.0; 4])),
            ..TitleBarModel::default()
        });
        round_trip(&MinimapModel {
            workspaces: vec![MinimapWorkspace {
                workspace_id: 1,
                name: "w".into(),
                ..MinimapWorkspace::default()
            }],
        });
        round_trip(&PaletteModel {
            query: "q".into(),
            items: vec![("a".into(), "b".into())],
            selected: 0,
        });
        round_trip(&perf_model());
        round_trip(&build_perf_hud(
            &perf_model(),
            (1280.0, 720.0),
            &ThemeTokens::dark(),
        ));
        let node = LayoutNode::new("root")
            .with_flow(Flow::Row)
            .with_padding(Edges::all(2.0))
            .with_children(vec![LayoutNode::new("child").with_walk(Walk::fill())]);
        round_trip(&node);
        round_trip(&solve_layout(&node, (100.0, 20.0)));
        // A model missing newer fields still parses (all `#[serde(default)]`).
        let old: PerfHudModel = serde_json::from_str(r#"{"fps": 30.0}"#).expect("partial");
        assert_eq!(old.fps, 30.0);
        let bar: StatusBarModel = serde_json::from_str(
            r#"{"output_name":"o","workspaces":[],"focused_title":"","projection_label":"",
                "overview":false,"window_count":0}"#,
        )
        .expect("no notice field");
        assert_eq!(bar.notice, None);
    }
}
