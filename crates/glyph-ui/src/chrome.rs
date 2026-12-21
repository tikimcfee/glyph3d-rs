//! Native chrome surface builders (status bar, window titlebar, minimap, command palette,
//! and window frame).
//!
//! Every surface uses [`crate::layout::solve_layout`] to compute deterministic, non-overlapping
//! geometry and emits pure GPU-ready [`UiDrawList`] primitives (SDF rects, Slug text runs, and
//! interactive [`UiHitBox`] regions).

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::draw::{
    approx_text_width, clean_color, clean_finite, clip_to_bounds, join_prefix_u64, safe_border,
    safe_radius, text_y_centered, UiDrawList, UiHitBox, UiRect, UiText,
};
use crate::layout::{
    clean_non_neg, find_rect, solve_layout, Align, Edges, Flow, LayoutNode, Size, Walk,
};
use crate::theme::{Color, ThemeTokens};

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
    /// Optional leading horizontal inset (logical px) shifting titlebar contents right to clear
    /// native macOS window traffic lights when the dock is collapsed or on the right.
    #[serde(default)]
    pub leading_inset: f32,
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

pub use crate::palette::{build_palette, palette_height_for_rows, PaletteEntry, PaletteModel};

fn default_empty_cue_pad() -> f32 {
    8.0
}

fn default_empty_cue_opacity() -> f32 {
    1.0
}

/// Data model for the calm empty-viewport content-boundary cue rendered inside `working_area`
/// when the active growing-grid viewport has zero windows.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EmptyViewportCueModel {
    /// 1-based grid row (`1`, `2`, ...).
    pub grid_row: usize,
    /// 1-based grid column (`1`, `2`, ...).
    pub grid_col: usize,
    /// Primary shortcut label for spawning a terminal (e.g. `"Super+T"` or `"Cmd+T"`).
    pub spawn_shortcut: String,
    /// Quiet directional navigation hint (e.g. `"Super+Arrows / H J L to navigate"`).
    pub nav_hint: String,
    /// Outer content inset matching the WM strip padding (`WmState::pad`, in logical px).
    #[serde(default = "default_empty_cue_pad")]
    pub pad: f32,
    /// Smooth fade-in opacity in `0.0..=1.0` (animated by the host; defaults to `1.0`).
    #[serde(default = "default_empty_cue_opacity")]
    pub opacity: f32,
    /// True when fleet agent spawning is available (renders a secondary `+ Agent` pill).
    #[serde(default)]
    pub fleet_enabled: bool,
}

impl Default for EmptyViewportCueModel {
    fn default() -> Self {
        Self {
            grid_row: 0,
            grid_col: 0,
            spawn_shortcut: String::new(),
            nav_hint: String::new(),
            pad: default_empty_cue_pad(),
            opacity: default_empty_cue_opacity(),
            fleet_enabled: false,
        }
    }
}

/// Canonical hit-box ID for the clickable `+ Terminal` button on the empty-viewport cue.
pub const EMPTY_VIEWPORT_SPAWN_HIT_ID: &str = "empty_viewport:spawn_terminal";

/// Canonical hit-box ID for the clickable `+ Agent` button on the empty-viewport cue.
pub const EMPTY_VIEWPORT_SPAWN_AGENT_HIT_ID: &str = "empty_viewport:spawn_agent";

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

/// Height of the status bar [`build_status_bar`] draws, in logical px.
const STATUS_BAR_HEIGHT: f32 = 28.0;

/// Build the top/bottom status bar HUD surface.
#[must_use]
pub fn build_status_bar(model: &StatusBarModel, width: f32, theme: &ThemeTokens) -> UiDrawList {
    build_status_bar_ext(model, &[], width, theme)
}

/// One status bar pill: its look, and how its label sits inside it.
struct BarPill {
    /// Layout name, and hit id when `clickable`.
    id: String,
    label: String,
    width: f32,
    fill: Color,
    border: Color,
    border_width: f32,
    text: Color,
    /// Label inset, given the inset that would center it and the pill's width.
    inset: fn(f32, f32) -> f32,
    /// How much narrower than the pill its label stays.
    margin: f32,
    clickable: bool,
}

impl BarPill {
    /// An unlit, clickable pill with a centered label.
    fn new(id: impl Into<String>, label: &str, width: f32, theme: &ThemeTokens) -> Self {
        Self {
            id: id.into(),
            label: label.to_owned(),
            width,
            fill: theme.bg_raised.with_alpha(0.55),
            border: Color([0.0; 4]),
            border_width: 0.0,
            text: theme.text_muted,
            inset: |centered, _| centered,
            margin: 8.0,
            clickable: true,
        }
    }

    fn node(&self) -> LayoutNode {
        LayoutNode::new(self.id.clone()).with_walk(Walk {
            width: Size::Fixed(self.width),
            height: Size::Fill { weight: 1.0 },
            ..Walk::default()
        })
    }

    fn draw(self, dl: &mut UiDrawList, rect: [f32; 4], font_px: f32, radius: f32) {
        dl.rects.push(UiRect {
            rect,
            fill: self.fill.0,
            border: self.border.0,
            border_width: safe_border(self.border_width, rect),
            radius: safe_radius(radius, rect),
            corners: 0,
            z: 0.1,
        });
        if rect[2] > 6.0 {
            let centered = (rect[2] - approx_text_width(&self.label, font_px)).max(0.0) * 0.5;
            let x = rect[0] + (self.inset)(centered, rect[2]);
            dl.texts.push(UiText {
                pos: [x, text_y_centered(rect, font_px)],
                text: self.label,
                color: self.text.0,
                font_px,
                max_width: Some((rect[2] - self.margin).max(0.0)),
                z: 0.2,
            });
        }
        if self.clickable {
            dl.hit_boxes.push(UiHitBox { id: self.id, rect });
        }
    }
}

/// Output badge (on a wide bar), then one pill per workspace.
fn status_bar_left(
    model: &StatusBarModel,
    urgent_workspaces: &[u64],
    (w, font_px): (f32, f32),
    theme: &ThemeTokens,
) -> Vec<BarPill> {
    let mut pills = Vec::new();
    let output = &model.output_name;
    if !output.is_empty() && w >= 360.0 {
        let width = (approx_text_width(output, font_px) + 12.0).max(32.0);
        pills.push(BarPill {
            fill: theme.bg_panel,
            inset: |_, _| 6.0,
            margin: 12.0,
            clickable: false,
            ..BarPill::new("bar:output", output, width, theme)
        });
    }
    for (id, name, active) in &model.workspaces {
        let width = (approx_text_width(name, font_px) + 16.0).max(26.0);
        let mut pill = BarPill::new(format!("ws:{id}"), name, width, theme);
        pill.inset = |centered, _| centered.min(8.0);
        let urgent = urgent_workspaces.contains(id);
        if urgent || *active {
            pill.text = theme.text_primary;
            (pill.fill, pill.border, pill.border_width) = if urgent {
                (
                    theme.border_urgent.with_alpha(0.24),
                    theme.border_urgent,
                    1.0,
                )
            } else {
                (theme.bg_selected, Color([0.0; 4]), 0.0)
            };
        }
        pills.push(pill);
    }
    pills
}

/// Notice, projection toggle, overview toggle and window count.
fn status_bar_right(
    model: &StatusBarModel,
    (w, font_px): (f32, f32),
    theme: &ThemeTokens,
) -> Vec<BarPill> {
    let fitted =
        |label: &str, pad: f32, min: f32| (approx_text_width(label, font_px) + pad).max(min);
    let mut pills = Vec::with_capacity(4);
    if let Some((label, color)) = &model.notice {
        let label = label.trim();
        if !label.is_empty() {
            let color = Color(clean_color(*color));
            // First in the row and capped, so it never starves the mode pills.
            let width = fitted(label, 16.0, 32.0).min((w * 0.3).max(0.0));
            pills.push(BarPill {
                fill: color.with_alpha(0.28),
                border: color.with_alpha(1.0),
                border_width: 1.5,
                text: theme.text_primary,
                inset: |_, width| 8.0_f32.min(width * 0.25),
                margin: 10.0,
                clickable: false,
                ..BarPill::new("bar:notice", label, width, theme)
            });
        }
    }

    let projection = match model.projection_label.trim() {
        "" => "ORTHO",
        label => label,
    };
    let width = fitted(projection, 16.0, 46.0);
    let mut pill = BarPill::new("toggle_projection", projection, width, theme);
    pill.text = theme.text_primary;
    let lower = projection.to_ascii_lowercase();
    if lower.contains("3d") || lower.contains("persp") {
        (pill.fill, pill.border, pill.border_width) = (theme.bg_selected, Color([0.0; 4]), 0.0);
    }
    pills.push(pill);

    let width = fitted("OVERVIEW", 16.0, 66.0);
    let mut pill = BarPill::new("toggle_overview", "OVERVIEW", width, theme);
    if model.overview {
        (pill.fill, pill.border) = (theme.bg_selected, Color([0.0; 4]));
        (pill.border_width, pill.text) = (0.0, theme.text_primary);
    }
    pills.push(pill);

    let count = format!("{} win", model.window_count);
    pills.push(BarPill {
        fill: theme.bg_panel,
        clickable: false,
        ..BarPill::new("bar:win_count", &count, fitted(&count, 14.0, 42.0), theme)
    });
    pills
}

/// Build the status bar HUD surface with an explicit list of urgent workspace IDs.
#[must_use]
pub fn build_status_bar_ext(
    model: &StatusBarModel,
    urgent_workspaces: &[u64],
    width: f32,
    theme: &ThemeTokens,
) -> UiDrawList {
    let (w, h) = (clean_non_neg(width), STATUS_BAR_HEIGHT);
    let mut dl = UiDrawList::new(w, h);
    let Some(bar_rect) = clip_to_bounds([0.0, 0.0, w, h], (w, h)) else {
        return dl;
    };
    let font_px = clean_non_neg(theme.font_px).max(8.0);
    let pill_px = (font_px - 1.0).max(8.0);
    let pad_x = clean_non_neg(theme.spacing).min(w * 0.25);
    let gap = clean_non_neg(theme.spacing).clamp(4.0, 10.0).min(w * 0.1);
    dl.rects.push(UiRect {
        rect: bar_rect,
        fill: theme.bg_bar.0,
        border: theme.border_subtle.0,
        border_width: safe_border(1.0, bar_rect),
        radius: 0.0,
        corners: 0,
        z: 0.0,
    });

    let left = status_bar_left(model, urgent_workspaces, (w, pill_px), theme);
    let right = status_bar_right(model, (w, pill_px), theme);
    let group = |id: &str, width: Size, pills: &[BarPill]| {
        LayoutNode::new(id)
            .with_flow(Flow::Row)
            .with_align(Align::Center)
            .with_gap(6.0_f32.min(w * 0.05))
            .with_walk(Walk {
                width,
                height: Size::Fill { weight: 1.0 },
                ..Walk::default()
            })
            .with_children(pills.iter().map(BarPill::node).collect())
    };
    let root = LayoutNode::new("bar:root")
        .with_flow(Flow::Row)
        .with_align(Align::Center)
        .with_padding(Edges::xy(pad_x, 3.0))
        .with_gap(gap)
        .with_walk(Walk::fixed(w, h))
        .with_children(vec![
            group("bar:left", Size::Fit, &left),
            group("bar:center", Size::Fill { weight: 1.0 }, &[]),
            group("bar:right", Size::Fit, &right),
        ]);
    let solved = solve_layout(&root, (w, h));
    let place = |id: &str| find_rect(&solved, id).and_then(|r| clip_to_bounds(r, (w, h)));

    for pill in left {
        if let Some(rect) = place(&pill.id) {
            pill.draw(&mut dl, rect, pill_px, theme.radius_sm);
        }
    }
    let title = &model.focused_title;
    if let Some(rect) = place("bar:center").filter(|r| r[2] > 8.0 && !title.is_empty()) {
        let inset = (rect[2] - approx_text_width(title, font_px)).max(0.0) * 0.5;
        dl.texts.push(UiText {
            pos: [rect[0] + inset, text_y_centered(rect, font_px)],
            text: title.clone(),
            color: theme.text_primary.0,
            font_px,
            max_width: Some(rect[2]),
            z: 0.2,
        });
    }
    for pill in right {
        if let Some(rect) = place(&pill.id) {
            pill.draw(&mut dl, rect, pill_px, theme.radius_sm);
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
/// top-right corner with a 12 px margin, about
/// [`PERF_HUD_WIDTH`] wide and as tall as its rows (rows that do not fit are dropped). Rows:
/// header (`STAGE PERF` and the `close_perf_hud` `[x]` button), FPS/jank/wake summary, frame
/// time percentiles, one proportional bar per `phase_ms` entry, one per `gpu_passes_ms` entry
/// when there are any, RSS/VRAM, resource counts, live-reload generations, then every notice
/// as a highlighted pill. Every rect is finite, non-negative and inside `bounds`.
#[must_use]
pub fn build_perf_hud(model: &PerfHudModel, bounds: (f32, f32), theme: &ThemeTokens) -> UiDrawList {
    let bw = clean_non_neg(bounds.0);
    let bh = clean_non_neg(bounds.1);
    let margin = 12.0_f32;
    let top = margin;
    let card_w = PERF_HUD_WIDTH.min(bw - 2.0 * margin);
    let avail_h = bh - top - margin;
    if card_w < 48.0 || avail_h < 24.0 {
        return UiDrawList::new(bw, bh);
    }

    let font_px = (clean_non_neg(theme.font_px).max(8.0) - 1.0).max(8.0);
    let small_px = (font_px - 1.5).max(8.0);
    let pad = clean_non_neg(theme.spacing).clamp(4.0, 12.0);
    let row_h = font_px + 6.0;
    let row_gap = 2.0_f32;

    let est_rows = 5
        + usize::from(!model.phase_ms.is_empty())
        + model.phase_ms.len()
        + usize::from(!model.gpu_passes_ms.is_empty())
        + model.gpu_passes_ms.len()
        + model.notices.len();
    let mut rows: Vec<PerfRow> = Vec::with_capacity(est_rows);
    rows.push(PerfRow::Line {
        text: format!(
            "FPS {:.1}  jank20: {}  wake: {:.0}/s",
            finite_non_neg(model.fps),
            model.jank20,
            finite_non_neg(model.wake_hz)
        ),
        muted: false,
    });
    rows.push(PerfRow::Line {
        text: format!(
            "p50 {:.2}  p95 {:.2}  max {:.2} ms",
            finite_non_neg(model.frame_p50_ms),
            finite_non_neg(model.frame_p95_ms),
            finite_non_neg(model.frame_max_ms)
        ),
        muted: false,
    });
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
    let mut mem = String::with_capacity(36);
    let _ = write!(mem, "RSS {:.0} MiB", finite_non_neg(model.rss_mib));
    if let Some(used) = model.vram_used_mib {
        match model.vram_budget_mib {
            Some(budget) => {
                let _ = write!(
                    mem,
                    "  VRAM {:.0}/{:.0} MiB",
                    finite_non_neg(used),
                    finite_non_neg(budget)
                );
            }
            None => {
                let _ = write!(mem, "  VRAM {:.0} MiB", finite_non_neg(used));
            }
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

    let Some(card) = clip_to_bounds([origin.0, origin.1, card_w, card_h], (bw, bh)) else {
        return UiDrawList::new(bw, bh);
    };

    let bar_count = rows
        .iter()
        .filter(|r| matches!(r, PerfRow::Bar { .. }))
        .count();
    let notice_count = rows
        .iter()
        .filter(|r| matches!(r, PerfRow::Notice { .. }))
        .count();
    let mut dl = UiDrawList::with_capacity(
        bw,
        bh,
        2 + bar_count * 2 + notice_count,
        2 + rows.len() + bar_count,
        1,
    );

    let place = |local: [f32; 4]| {
        clip_to_rect(
            [local[0] + origin.0, local[1] + origin.1, local[2], local[3]],
            card,
        )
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

    let inner_w = (card_w - pad * 2.0).max(0.0);
    let label_w = (card_w * 0.38).max(0.0);
    let value_w = approx_text_width("000.00", small_px) + 4.0;
    let close_w = (approx_text_width("[x]", font_px) + 10.0).min(card_w * 0.25);

    // Header row: `[title (Fill) | gap 6.0 | close (Fixed(close_w))]` inside `[pad, pad, inner_w, header_h]`.
    let title_w = (inner_w - 6.0 - close_w).max(0.0);
    if let Some(r) = place([pad, pad, title_w, header_h]) {
        text(
            &mut dl,
            r,
            "STAGE PERF".to_owned(),
            theme.accent.0,
            font_px,
            0.2,
        );
    }
    if let Some(r) = place([pad + title_w + 6.0, pad, close_w, header_h]) {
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

    let bar_h = (row_h * 0.45).max(2.0);
    let bar_y_off = (row_h - bar_h).max(0.0) * 0.5;
    let bar_w = (inner_w - 12.0 - label_w - value_w).max(0.0);
    let bar_x = pad + label_w + 6.0;
    let value_x = bar_x + bar_w + 6.0;

    let mut cursor_y = pad + header_h + row_gap;
    for row in rows {
        let row_local = [pad, cursor_y, inner_w, row_h];
        match row {
            PerfRow::Line { text: s, muted } => {
                if let Some(r) = place(row_local) {
                    let c = if muted {
                        theme.text_muted.0
                    } else {
                        theme.text_primary.0
                    };
                    text(&mut dl, r, s, c, font_px, 0.2);
                }
            }
            PerfRow::Caption(s) => {
                if let Some(r) = place(row_local) {
                    text(&mut dl, r, s, theme.text_muted.0, small_px, 0.2);
                }
            }
            PerfRow::Bar {
                label,
                value,
                fraction,
                gpu,
            } => {
                if let Some(r) = place([pad, cursor_y, label_w, row_h]) {
                    text(&mut dl, r, label, theme.text_primary.0, small_px, 0.2);
                }
                if let Some(track) = place([bar_x, cursor_y + bar_y_off, bar_w, bar_h]) {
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
                if let Some(r) = place([value_x, cursor_y, value_w, row_h]) {
                    text(&mut dl, r, value, theme.text_muted.0, small_px, 0.2);
                }
            }
            PerfRow::Notice { text: s, color } => {
                if let Some(row_r) = place(row_local) {
                    let pill_w = (approx_text_width(&s, small_px) + 12.0).min(row_r[2]);
                    let r = [row_r[0], row_r[1], pill_w, row_r[3]];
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
        cursor_y += row_h + row_gap;
    }
    dl
}

/// Build one window's native titlebar surface (with optional `app_id` pill, tab chips, drag handle,
/// and close button).
#[must_use]
pub fn build_title_bar(model: &TitleBarModel, width: f32, theme: &ThemeTokens) -> UiDrawList {
    let w = clean_non_neg(width);
    let h = clean_non_neg(theme.titlebar_height);
    let Some(bar_rect) = clip_to_bounds([0.0, 0.0, w, h], (w, h)) else {
        return UiDrawList::new(w, h);
    };

    let font_px = clean_non_neg(theme.font_px).max(8.0);
    let badge_font_px = (font_px - 2.0).max(8.0);
    let tab_font_px = (font_px - 1.0).max(8.0);
    let pad_x = 10.0_f32.min(w * 0.25);
    let leading = clean_non_neg(model.leading_inset).min((w * 0.5).max(0.0));
    let pad_y = 3.0_f32.min(h * 0.25);
    let gap = 6.0_f32.min(w * 0.1);
    let inner_x = pad_x + leading;
    let inner_y = pad_y;
    let inner_w = (w - pad_x * 2.0 - leading).max(0.0);
    let inner_h = (h - pad_y * 2.0).max(0.0);

    let close_sz = (h - pad_y * 2.0).clamp(0.0, 20.0).min(inner_w);
    let show_app_badge = !model.app_id.is_empty() && inner_w >= 60.0;
    let status_badge = model
        .status_badge
        .as_ref()
        .filter(|(label, _)| !label.is_empty() && inner_w >= 100.0);
    let has_tabs = model.tabs.len() > 1;
    let has_close = close_sz > 0.0;

    let extra_tabs = if has_tabs { model.tabs.len() } else { 0 };
    let mut dl = UiDrawList::with_capacity(
        w,
        h,
        4 + extra_tabs + usize::from(show_app_badge) + usize::from(status_badge.is_some()),
        2 + extra_tabs + usize::from(show_app_badge) + usize::from(status_badge.is_some()),
        1 + extra_tabs + usize::from(has_close),
    );

    // Tonal surface elevation distinguishes focused/urgent titlebars without duplicating the
    // slab's outer focus frame as a second full-box border.
    let fill = if model.urgent {
        let b = theme.bg_raised.0;
        let u = theme.border_urgent.0;
        [
            b[0] + (u[0] - b[0]) * 0.16,
            b[1] + (u[1] - b[1]) * 0.16,
            b[2] + (u[2] - b[2]) * 0.16,
            b[3].max(0.96),
        ]
    } else if model.focused {
        theme.bg_raised.0
    } else {
        theme.bg_bar.with_alpha(0.96).0
    };

    dl.rects.push(UiRect {
        rect: bar_rect,
        fill,
        border: [0.0; 4],
        border_width: 0.0,
        radius: safe_radius(theme.radius_md, bar_rect),
        corners: 4 | 8,
        z: 0.0,
    });

    // Subtle bottom hairline separating titlebar chrome from window content.
    if h >= 4.0 {
        let sep_color = if model.urgent {
            theme.border_urgent.with_alpha(0.65).0
        } else if model.focused {
            theme.border_subtle.with_alpha(0.55).0
        } else {
            theme.border_subtle.with_alpha(0.30).0
        };
        if let Some(sep_rect) = clip_to_bounds([0.0, h - 1.0, w, 1.0], (w, h)) {
            dl.rects.push(UiRect {
                rect: sep_rect,
                fill: sep_color,
                border: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                corners: 0,
                z: 0.05,
            });
        }
    }

    // Slim left accent indicator on focused or urgent windows (pad_x keeps text aligned whether lit or not).
    if (model.focused || model.urgent) && w >= 16.0 && h >= 10.0 {
        let stripe_color = if model.urgent {
            theme.border_urgent.0
        } else {
            theme.accent.with_alpha(0.78).0
        };
        let inset_y = (h * 0.24).clamp(3.0, 6.0);
        let stripe_h = (h - inset_y * 2.0).max(2.0);
        if let Some(stripe_rect) = clip_to_bounds([4.0 + leading, inset_y, 2.0, stripe_h], (w, h)) {
            dl.rects.push(UiRect {
                rect: stripe_rect,
                fill: stripe_color,
                border: [0.0; 4],
                border_width: 0.0,
                radius: safe_radius(1.0, stripe_rect),
                corners: 0,
                z: 0.08,
            });
        }
    }

    // Base drag handle hit box covers the full titlebar; tab chips and close button are pushed
    // afterwards so reverse-order hit_test gives them priority over dragging.
    dl.hit_boxes.push(UiHitBox {
        id: join_prefix_u64("titlebar:", model.window_id),
        rect: bar_rect,
    });

    // Direct 1D horizontal row layout matching `Flow::Row`, `Align::Center`, `Edges::xy(pad_x, pad_y)`.
    let (app_est_w, app_badge_w) = if show_app_badge {
        let est = approx_text_width(&model.app_id, badge_font_px);
        (est, (est + 12.0).clamp(24.0, (w * 0.28).max(24.0)))
    } else {
        (0.0, 0.0)
    };
    let (status_est_w, status_badge_w) = if let Some((badge_label, _)) = status_badge {
        let est = approx_text_width(badge_label, badge_font_px);
        (est, (est + 12.0).clamp(24.0, (w * 0.25).max(24.0)))
    } else {
        (0.0, 0.0)
    };

    let child_count = 1
        + usize::from(show_app_badge)
        + usize::from(status_badge.is_some())
        + usize::from(has_close);
    let total_gaps = if child_count > 1 {
        gap * (child_count - 1) as f32
    } else {
        0.0
    };
    let used_w = total_gaps + app_badge_w + status_badge_w + if has_close { close_sz } else { 0.0 };
    let center_w = (inner_w - used_w).max(0.0);

    let mut cursor_x = inner_x;

    // Compact borderless app_id pill badge.
    if show_app_badge {
        let raw_rect = [cursor_x, inner_y, app_badge_w, inner_h];
        cursor_x += app_badge_w + gap;
        if let Some(rect) = clip_to_bounds(raw_rect, (w, h)) {
            dl.rects.push(UiRect {
                rect,
                fill: if model.focused {
                    theme.bg_selected.with_alpha(0.55).0
                } else {
                    theme.bg_panel.with_alpha(0.65).0
                },
                border: [0.0; 4],
                border_width: 0.0,
                radius: safe_radius(theme.radius_sm, rect),
                corners: 0,
                z: 0.1,
            });
            if rect[2] > 6.0 {
                let tx = rect[0] + ((rect[2] - app_est_w).max(0.0) * 0.5).min(6.0);
                dl.texts.push(UiText {
                    pos: [tx, text_y_centered(rect, badge_font_px)],
                    text: model.app_id.clone(),
                    color: if model.focused {
                        theme.accent.with_alpha(0.95).0
                    } else {
                        theme.text_muted.with_alpha(0.75).0
                    },
                    font_px: badge_font_px,
                    max_width: Some((rect[2] - 8.0).max(0.0)),
                    z: 0.2,
                });
            }
        }
    }

    let center_x = cursor_x;
    cursor_x += center_w + gap;

    if has_tabs {
        let tab_gap = 4.0_f32.min(w * 0.05);
        let tab_count = model.tabs.len();
        let tab_total_gaps = tab_gap * (tab_count - 1) as f32;
        let tab_w = ((center_w - tab_total_gaps).max(0.0) / tab_count as f32).min(180.0);
        let mut tx = center_x;
        for (tab_id, tab_label, tab_active) in &model.tabs {
            let raw_tab = [tx, inner_y, tab_w, inner_h];
            tx += tab_w + tab_gap;
            if let Some(rect) = clip_to_bounds(raw_tab, (w, h)) {
                let (tab_fill, tab_border, tab_bw, tab_text) = if *tab_active {
                    let (b, bw) = if model.urgent {
                        (theme.border_urgent.0, 1.0)
                    } else {
                        ([0.0; 4], 0.0)
                    };
                    (theme.bg_selected.0, b, bw, theme.text_primary.0)
                } else {
                    (
                        theme.bg_panel.with_alpha(0.55).0,
                        [0.0; 4],
                        0.0,
                        theme.text_muted.0,
                    )
                };
                dl.rects.push(UiRect {
                    rect,
                    fill: tab_fill,
                    border: tab_border,
                    border_width: safe_border(tab_bw, rect),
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
                dl.hit_boxes.push(UiHitBox {
                    id: join_prefix_u64("tab:", *tab_id),
                    rect,
                });
            }
        }
    } else if !model.title.is_empty() {
        if let Some(rect) = clip_to_bounds([center_x, inner_y, center_w, inner_h], (w, h)) {
            if rect[2] > 4.0 {
                dl.texts.push(UiText {
                    pos: [rect[0] + 2.0, text_y_centered(rect, font_px)],
                    text: model.title.clone(),
                    color: if model.focused {
                        theme.text_primary.0
                    } else {
                        theme.text_muted.0
                    },
                    font_px,
                    max_width: Some((rect[2] - 4.0).max(0.0)),
                    z: 0.2,
                });
            }
        }
    }

    // Optional borderless low-contrast status pill badge right before the close button.
    if let Some((badge_label, badge_color)) = status_badge {
        let raw_rect = [cursor_x, inner_y, status_badge_w, inner_h];
        cursor_x += status_badge_w + gap;
        if let Some(rect) = clip_to_bounds(raw_rect, (w, h)) {
            let r = clean_finite(badge_color[0]).clamp(0.0, 1.0);
            let g = clean_finite(badge_color[1]).clamp(0.0, 1.0);
            let b = clean_finite(badge_color[2]).clamp(0.0, 1.0);
            dl.rects.push(UiRect {
                rect,
                fill: [r, g, b, 0.18],
                border: [0.0; 4],
                border_width: 0.0,
                radius: safe_radius(theme.radius_sm, rect),
                corners: 0,
                z: 0.1,
            });
            if rect[2] > 6.0 {
                let pad = ((rect[2] - status_est_w) * 0.5).max(4.0).min(rect[2] * 0.5);
                dl.texts.push(UiText {
                    pos: [rect[0] + pad, text_y_centered(rect, badge_font_px)],
                    text: badge_label.clone(),
                    color: [r, g, b, 0.95],
                    font_px: badge_font_px,
                    max_width: Some((rect[2] - 8.0).max(0.0)),
                    z: 0.2,
                });
            }
        }
    }

    // Quiet borderless close button (urgent retains a warm coral outline).
    if has_close {
        let close_y = inner_y + (inner_h - close_sz).max(0.0) * 0.5;
        if let Some(rect) = clip_to_bounds([cursor_x, close_y, close_sz, close_sz], (w, h)) {
            dl.rects.push(UiRect {
                rect,
                fill: if model.urgent {
                    theme.border_urgent.with_alpha(0.22).0
                } else if model.focused {
                    theme.bg_panel.with_alpha(0.55).0
                } else {
                    theme.bg_panel.with_alpha(0.32).0
                },
                border: if model.urgent {
                    theme.border_urgent.with_alpha(0.80).0
                } else {
                    [0.0; 4]
                },
                border_width: if model.urgent {
                    safe_border(1.0, rect)
                } else {
                    0.0
                },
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
                        theme.text_primary.with_alpha(0.82).0
                    } else {
                        theme.text_muted.with_alpha(0.70).0
                    },
                    font_px: glyph_px,
                    max_width: Some(rect[2]),
                    z: 0.25,
                });
            }
            dl.hit_boxes.push(UiHitBox {
                id: join_prefix_u64("close:", model.window_id),
                rect,
            });
        }
    }

    dl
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

    let mut cursor_y = inner_y;
    for ws in &model.workspaces {
        let raw_row = [inner_x, cursor_y, inner_w, row_h];
        cursor_y += row_h + gap;
        let Some(row_rect) = clip_to_bounds(raw_row, (w, h)) else {
            continue;
        };

        dl.rects.push(UiRect {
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
        dl.hit_boxes.push(UiHitBox {
            id: join_prefix_u64("minimap:ws:", ws.workspace_id),
            rect: row_rect,
        });

        let rx = raw_row[0] + row_pad;
        let ry = raw_row[1] + row_pad;
        let rw = (raw_row[2] - row_pad * 2.0).max(0.0);
        let rh = (raw_row[3] - row_pad * 2.0).max(0.0);

        let raw_track = if show_labels {
            if !ws.name.is_empty() {
                if let Some(lrect) = clip_to_bounds([rx, ry, label_w, rh], (w, h)) {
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
            let track_w = (rw - row_gap - label_w).max(0.0);
            [rx + label_w + row_gap, ry, track_w, rh]
        } else {
            [rx, ry, rw, rh]
        };

        let Some(track_rect) =
            clip_to_rect(raw_track, row_rect).and_then(|r| clip_to_bounds(r, (w, h)))
        else {
            continue;
        };

        // Subtle strip trough background (quieter for empty `+1` trailing viewports).
        let trough_alpha = if ws.windows.is_empty() { 0.30 } else { 0.55 };
        dl.rects.push(UiRect {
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
                dl.rects.push(UiRect {
                    rect: mrect,
                    fill: wfill,
                    border: wborder,
                    border_width: safe_border(wbw, mrect),
                    radius: safe_radius(2.0, mrect),
                    corners: 0,
                    z: 0.15,
                });
                dl.hit_boxes.push(UiHitBox {
                    id: join_prefix_u64("minimap:win:", win.window_id),
                    rect: mrect,
                });
            }
        }

        // Viewport outline rect `[view_offset .. view_offset + view_width]` in accent color.
        if vw > 0.0 {
            let vx = tx + (v0 - min_x) * scale_x;
            let v_rect_w = (vw * scale_x).max(2.0_f32.min(tw));
            if let Some(vrect) = clip_to_rect([vx, ty, v_rect_w, th], track_rect) {
                let (vfill, vborder) = if ws.active {
                    (theme.accent.with_alpha(0.10).0, theme.accent.0)
                } else {
                    (
                        theme.accent.with_alpha(0.04).0,
                        theme.accent.with_alpha(0.38).0,
                    )
                };
                dl.rects.push(UiRect {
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

    dl
}

const DASH_LEN: f32 = 8.0;
const DASH_TARGET_GAP: f32 = 8.0;
const MAX_DASHES_PER_EDGE: usize = 220;

fn dashed_edge_count(span: f32) -> usize {
    if span < 12.0 {
        return 0;
    }
    let raw_count = ((span - DASH_TARGET_GAP) / (DASH_LEN + DASH_TARGET_GAP))
        .floor()
        .max(1.0) as usize;
    raw_count.min(MAX_DASHES_PER_EDGE)
}

/// Emit symmetrically spaced 1px dashes along one edge of an empty-viewport boundary frame.
fn emit_dashed_edge(
    dl: &mut UiDrawList,
    start: f32,
    span: f32,
    horizontal: bool,
    fixed_coord: f32,
    color: [f32; 4],
    bounds: (f32, f32),
) {
    if span < 12.0 {
        return;
    }
    let raw_count = ((span - DASH_TARGET_GAP) / (DASH_LEN + DASH_TARGET_GAP))
        .floor()
        .max(1.0) as usize;
    let (count, eff_dash) = if raw_count > MAX_DASHES_PER_EDGE {
        (
            MAX_DASHES_PER_EDGE,
            (span / (2.0 * MAX_DASHES_PER_EDGE as f32)).max(DASH_LEN),
        )
    } else {
        (raw_count, DASH_LEN)
    };
    let gap = ((span - count as f32 * eff_dash) / (count as f32 + 1.0)).max(2.0);
    let end = start + span;
    for i in 0..count {
        let pos = (start + gap + i as f32 * (eff_dash + gap)).round();
        let len = eff_dash.min(end - pos);
        if len < 1.0 {
            continue;
        }
        let raw = if horizontal {
            [pos, fixed_coord, len, 1.0]
        } else {
            [fixed_coord, pos, 1.0, len]
        };
        if let Some(rect) = clip_to_bounds(raw, bounds) {
            dl.rects.push(UiRect {
                rect,
                fill: color,
                border: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                corners: 0,
                z: 0.05,
            });
        }
    }
}

/// Build the calm empty-viewport content-boundary cue inside `working_area`.
///
/// Draws a very light `1px` dashed frame right on the actual content boundaries (`pad` inset
/// matching a full-viewport pane), a quiet top-left grid coordinate whisper (`1, 2`), muted
/// keyboard hints, and a subtle clickable `+ Terminal` pill (`EMPTY_VIEWPORT_SPAWN_HIT_ID`)
/// scaled cleanly by `model.opacity` (`0.0..=1.0`) for smooth fade-in.
#[must_use]
pub fn build_empty_viewport_cue(
    model: &EmptyViewportCueModel,
    size: (f32, f32),
    theme: &ThemeTokens,
) -> UiDrawList {
    let w = clean_non_neg(size.0);
    let h = clean_non_neg(size.1);
    let mut dl = UiDrawList::new(w, h);
    if w < 120.0 || h < 96.0 {
        return dl;
    }

    let op = if model.opacity.is_finite() {
        model.opacity.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let visible = op > 0.001;

    let inset = clean_non_neg(model.pad).min(w * 0.25).min(h * 0.25);
    let x0 = inset.round();
    let y0 = inset.round();
    let x1 = (w - inset).round().max(x0 + 2.0).min(w);
    let y1 = (h - inset).round().max(y0 + 2.0).min(h);
    let cw = (x1 - x0).max(0.0);
    let ch = (y1 - y0).max(0.0);

    // Light 1px dashed border tracing exact content boundaries + crisp corner L-ticks.
    if visible && cw >= 16.0 && ch >= 16.0 {
        let corner_len = 6.0_f32.min(cw * 0.15).min(ch * 0.15).floor().max(2.0);
        let h_span = (cw - 2.0 * corner_len).max(0.0);
        let v_span = (ch - 2.0 * corner_len).max(0.0);
        dl.rects
            .reserve(8 + 2 * dashed_edge_count(h_span) + 2 * dashed_edge_count(v_span) + 2);
        dl.texts.reserve(4);
        dl.hit_boxes.reserve(2);
        let corner_color = theme.text_muted.with_alpha(0.36 * op).0;
        let dash_color = theme.text_muted.with_alpha(0.24 * op).0;
        let v_leg = (corner_len - 1.0).max(0.0);

        let corner_segments = [
            // Top-left (non-overlapping corner pixel)
            [x0, y0, corner_len, 1.0],
            [x0, y0 + 1.0, 1.0, v_leg],
            // Top-right
            [x1 - corner_len, y0, corner_len, 1.0],
            [x1 - 1.0, y0 + 1.0, 1.0, v_leg],
            // Bottom-left
            [x0, y1 - 1.0, corner_len, 1.0],
            [x0, y1 - corner_len, 1.0, v_leg],
            // Bottom-right
            [x1 - corner_len, y1 - 1.0, corner_len, 1.0],
            [x1 - 1.0, y1 - corner_len, 1.0, v_leg],
        ];
        for seg in corner_segments {
            if seg[2] >= 1.0 && seg[3] >= 1.0 {
                if let Some(rect) = clip_to_bounds(seg, (w, h)) {
                    dl.rects.push(UiRect {
                        rect,
                        fill: corner_color,
                        border: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        corners: 0,
                        z: 0.06,
                    });
                }
            }
        }

        emit_dashed_edge(
            &mut dl,
            x0 + corner_len,
            h_span,
            true,
            y0,
            dash_color,
            (w, h),
        );
        emit_dashed_edge(
            &mut dl,
            x0 + corner_len,
            h_span,
            true,
            y1 - 1.0,
            dash_color,
            (w, h),
        );
        emit_dashed_edge(
            &mut dl,
            y0 + corner_len,
            v_span,
            false,
            x0,
            dash_color,
            (w, h),
        );
        emit_dashed_edge(
            &mut dl,
            y0 + corner_len,
            v_span,
            false,
            x1 - 1.0,
            dash_color,
            (w, h),
        );
    }

    let base_font = clean_non_neg(theme.font_px).max(10.0);
    let coord_font = (base_font - 2.0).max(9.0);
    let hint_font = (base_font - 1.0).max(10.0);
    let btn_font = base_font.clamp(11.0, 15.0);

    // Subtle grid coordinate whisper tucked softly in the top-left inside the dashed frame.
    if visible && cw >= 160.0 && ch >= 120.0 {
        let row = model.grid_row.max(1);
        let col = model.grid_col.max(1);
        let coord_text = format!("{row}, {col}");
        let cx = x0 + 14.0;
        let cy = y0 + 10.0;
        dl.texts.push(UiText {
            pos: [cx, cy],
            text: coord_text,
            color: theme.text_muted.with_alpha(0.42 * op).0,
            font_px: coord_font,
            max_width: Some((cw - 28.0).max(0.0)),
            z: 0.15,
        });
    }

    let spawn = model.spawn_shortcut.trim();
    let nav = model.nav_hint.trim();
    let hint_text = match (spawn.is_empty(), nav.is_empty()) {
        (false, false) => format!("{spawn} for terminal  ·  {nav}"),
        (false, true) => format!("{spawn} for terminal"),
        (true, false) => nav.to_owned(),
        (true, true) => String::new(),
    };
    let btn_text = "+ Terminal";
    let agent_text = "+ Agent";

    let avail_w = (cw - 32.0).max(80.0);
    let hint_h = if hint_text.is_empty() {
        0.0
    } else {
        (hint_font + 8.0).min(24.0)
    };
    let btn_w = (approx_text_width(btn_text, btn_font) + 34.0).clamp(108.0, avail_w);
    let agent_w = (approx_text_width(agent_text, btn_font) + 30.0).clamp(92.0, avail_w);
    let btn_h = (btn_font + 18.0).clamp(30.0, 38.0);
    let btn_gap = 10.0;
    let gap_hint_btn = 14.0;

    let side_by_side = model.fleet_enabled && btn_w + btn_gap + agent_w <= avail_w;
    let stacked = model.fleet_enabled && !side_by_side && ch >= btn_h * 2.0 + btn_gap + 24.0;
    let buttons_h = if stacked {
        btn_h * 2.0 + btn_gap
    } else {
        btn_h
    };

    let show_hint = !hint_text.is_empty() && ch >= (hint_h + gap_hint_btn + buttons_h + 24.0);
    let used_h = if show_hint {
        hint_h + gap_hint_btn + buttons_h
    } else {
        buttons_h
    };
    let mut y = y0 + ((ch - used_h) * 0.5).max(8.0);

    if show_hint {
        if visible {
            let hx = x0 + ((cw - avail_w) * 0.5).max(0.0);
            if let Some(hrect) = clip_to_bounds([hx, y, avail_w, hint_h], (w, h)) {
                let tw = approx_text_width(&hint_text, hint_font);
                let tx = hrect[0] + ((hrect[2] - tw).max(0.0) * 0.5);
                dl.texts.push(UiText {
                    pos: [tx, text_y_centered(hrect, hint_font)],
                    text: hint_text,
                    color: theme.text_muted.with_alpha(0.76 * op).0,
                    font_px: hint_font,
                    max_width: Some(hrect[2]),
                    z: 0.2,
                });
            }
        }
        y += hint_h + gap_hint_btn;
    }

    let emit_pill = |dl: &mut UiDrawList,
                     raw_rect: [f32; 4],
                     id: &str,
                     label: &str,
                     fill: [f32; 4],
                     border: [f32; 4],
                     text_color: [f32; 4]| {
        if let Some(btn_rect) = clip_to_bounds(raw_rect, (w, h)) {
            if visible {
                dl.rects.push(UiRect {
                    rect: btn_rect,
                    fill,
                    border,
                    border_width: safe_border(1.0, btn_rect),
                    radius: safe_radius(theme.radius_md, btn_rect),
                    corners: 0,
                    z: 0.15,
                });
                let tw = approx_text_width(label, btn_font);
                let tx = btn_rect[0] + ((btn_rect[2] - tw).max(0.0) * 0.5);
                dl.texts.push(UiText {
                    pos: [tx, text_y_centered(btn_rect, btn_font)],
                    text: label.to_owned(),
                    color: text_color,
                    font_px: btn_font,
                    max_width: Some((btn_rect[2] - 12.0).max(0.0)),
                    z: 0.25,
                });
            }
            dl.hit_boxes.push(UiHitBox {
                id: id.to_owned(),
                rect: btn_rect,
            });
        }
    };

    let term_fill = theme.bg_raised.with_alpha(0.68 * op).0;
    let term_border = theme.border_subtle.with_alpha(0.62 * op).0;
    let term_text = theme.text_primary.with_alpha(0.90 * op).0;

    if !model.fleet_enabled {
        let btn_x = x0 + ((cw - btn_w) * 0.5).max(0.0);
        emit_pill(
            &mut dl,
            [btn_x, y, btn_w, btn_h],
            EMPTY_VIEWPORT_SPAWN_HIT_ID,
            btn_text,
            term_fill,
            term_border,
            term_text,
        );
    } else {
        let agent_fill = theme.bg_panel.with_alpha(0.56 * op).0;
        let agent_border = theme.accent.with_alpha(0.42 * op).0;
        let agent_text_color = theme.accent.with_alpha(0.88 * op).0;

        if side_by_side {
            let total_w = btn_w + btn_gap + agent_w;
            let start_x = x0 + ((cw - total_w) * 0.5).max(0.0);
            emit_pill(
                &mut dl,
                [start_x, y, btn_w, btn_h],
                EMPTY_VIEWPORT_SPAWN_HIT_ID,
                btn_text,
                term_fill,
                term_border,
                term_text,
            );
            emit_pill(
                &mut dl,
                [start_x + btn_w + btn_gap, y, agent_w, btn_h],
                EMPTY_VIEWPORT_SPAWN_AGENT_HIT_ID,
                agent_text,
                agent_fill,
                agent_border,
                agent_text_color,
            );
        } else if stacked {
            let term_x = x0 + ((cw - btn_w) * 0.5).max(0.0);
            let agent_x = x0 + ((cw - agent_w) * 0.5).max(0.0);
            emit_pill(
                &mut dl,
                [term_x, y, btn_w, btn_h],
                EMPTY_VIEWPORT_SPAWN_HIT_ID,
                btn_text,
                term_fill,
                term_border,
                term_text,
            );
            emit_pill(
                &mut dl,
                [agent_x, y + btn_h + btn_gap, agent_w, btn_h],
                EMPTY_VIEWPORT_SPAWN_AGENT_HIT_ID,
                agent_text,
                agent_fill,
                agent_border,
                agent_text_color,
            );
        } else {
            let compact_gap = 6.0;
            let half_w = ((avail_w - compact_gap) * 0.5).max(36.0);
            let start_x = x0 + ((cw - (half_w * 2.0 + compact_gap)) * 0.5).max(0.0);
            emit_pill(
                &mut dl,
                [start_x, y, half_w, btn_h],
                EMPTY_VIEWPORT_SPAWN_HIT_ID,
                btn_text,
                term_fill,
                term_border,
                term_text,
            );
            emit_pill(
                &mut dl,
                [start_x + half_w + compact_gap, y, half_w, btn_h],
                EMPTY_VIEWPORT_SPAWN_AGENT_HIT_ID,
                agent_text,
                agent_fill,
                agent_border,
                agent_text_color,
            );
        }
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
            leading_inset: 0.0,
        };
        let dl = build_title_bar(&single, 520.0, &theme);
        assert_valid_draw_list(&dl);
        // No duplicate full-box focus border around the titlebar; tonal lift + slim left accent cue instead.
        assert_eq!(dl.rects[0].fill, theme.bg_raised.0);
        assert_eq!(dl.rects[0].border_width, 0.0);
        assert!(!dl.rects.iter().any(|r| r.border == theme.border_focused.0));
        assert!(dl
            .rects
            .iter()
            .any(|r| r.fill == theme.accent.with_alpha(0.78).0 && r.rect[2] <= 3.0));
        assert!(dl.texts.iter().any(|t| t.text == "nvim"));
        assert!(dl.texts.iter().any(|t| t.text == "Editor"));

        // Unfocused titlebar drops to quieter recessed surface and muted title without accent stripe.
        let unfocused = TitleBarModel {
            focused: false,
            ..single.clone()
        };
        let dl_unfocused = build_title_bar(&unfocused, 520.0, &theme);
        assert_valid_draw_list(&dl_unfocused);
        assert_eq!(dl_unfocused.rects[0].fill, theme.bg_bar.with_alpha(0.96).0);
        assert!(!dl_unfocused
            .rects
            .iter()
            .any(|r| r.fill == theme.accent.with_alpha(0.78).0));
        let unfoc_title = dl_unfocused
            .texts
            .iter()
            .find(|t| t.text == "Editor")
            .unwrap();
        assert_eq!(unfoc_title.color, theme.text_muted.0);

        let close_hb = dl.hit_boxes.iter().find(|h| h.id == "close:42").unwrap();
        let (cx, cy) = center_of(close_hb.rect);
        assert_eq!(dl.hit_test(cx, cy), Some("close:42"));
        assert_eq!(
            dl.hit_test(120.0, theme.titlebar_height * 0.5),
            Some("titlebar:42")
        );

        // Urgent titlebar shows warm coral left accent bar & bottom hairline without a heavy full-box border.
        let urgent = TitleBarModel {
            urgent: true,
            ..single
        };
        let dl_urgent = build_title_bar(&urgent, 520.0, &theme);
        assert_eq!(dl_urgent.rects[0].border_width, 0.0);
        assert!(dl_urgent
            .rects
            .iter()
            .any(|r| r.fill == theme.border_urgent.0));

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
            leading_inset: 0.0,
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
            .any(|r| r.fill == theme.bg_selected.0 && r.border_width == 0.0));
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
            leading_inset: 0.0,
        };
        let dl = build_title_bar(&model, 520.0, &theme);
        assert_valid_draw_list(&dl);

        let badge_rect = dl
            .rects
            .iter()
            .find(|r| r.fill == [0.2, 0.8, 0.5, 0.18] && r.border_width == 0.0)
            .expect("status badge rect");
        assert!((badge_rect.z - 0.1).abs() < 1e-6);

        let badge_text = dl
            .texts
            .iter()
            .find(|t| t.text == "RUN")
            .expect("status badge text");
        assert_eq!(badge_text.color, [0.2, 0.8, 0.5, 0.95]);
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
            leading_inset: 0.0,
        };
        for width in [640.0, 120.0] {
            let dl_tabs = build_title_bar(&tabbed, width, &theme);
            assert_valid_draw_list(&dl_tabs);
            let pill = dl_tabs
                .rects
                .iter()
                .find(|r| r.fill == [0.95, 0.68, 0.18, 0.18] && r.border_width == 0.0)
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
            leading_inset: 0.0,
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
    fn palette_height_for_rows_fits_exactly_that_many_rows() {
        for theme in [ThemeTokens::dark(), ThemeTokens::high_contrast()] {
            let model = PaletteModel {
                query: "rename".into(),
                entries: (0..5)
                    .map(|i| PaletteEntry::Item {
                        index: i,
                        label: format!("Row {i}"),
                        category: String::new(),
                        shortcut: String::new(),
                    })
                    .collect(),
                selected: 0,
                ..PaletteModel::default()
            };
            for rows in 1..=3 {
                let h = palette_height_for_rows(rows, &theme);
                let sized = PaletteModel {
                    card_height: h,
                    ..model.clone()
                };
                let metrics = crate::palette::palette_list_metrics(&sized, (1280.0, 720.0), &theme);
                assert!(metrics.viewport_rect[3] > 0.0);
                let dl = build_palette(&sized, (1280.0, 720.0), &theme);
                assert_valid_draw_list(&dl);
            }
        }
    }

    #[test]
    fn palette_renders_query_selected_row_shortcuts_and_scroll_window() {
        let theme = ThemeTokens::dark();
        let model = PaletteModel {
            query: "split".into(),
            entries: vec![
                PaletteEntry::Item {
                    index: 0,
                    label: "Split Horizontal".into(),
                    category: "Windows & Layout".into(),
                    shortcut: "Mod+H".into(),
                },
                PaletteEntry::Item {
                    index: 1,
                    label: "Split Vertical".into(),
                    category: "Windows & Layout".into(),
                    shortcut: "Mod+V".into(),
                },
                PaletteEntry::Item {
                    index: 2,
                    label: "Toggle Overview".into(),
                    category: "View & Workspaces".into(),
                    shortcut: "Mod+O".into(),
                },
            ],
            selected: 1,
            filtered_count: 3,
            total_count: 3,
            show_category_tags: true,
            ..PaletteModel::default()
        };

        let dl = build_palette(&model, (1280.0, 720.0), &theme);
        assert_valid_draw_list(&dl);
        assert!(dl.texts.iter().any(|t| t.text == "split"));
        assert_eq!(dl.clips.len(), 1);
        assert!(dl.clips[0].texts.iter().any(|t| t.text == "Split Vertical"));
        assert!(dl.clips[0].texts.iter().any(|t| t.text == "Mod+V"));

        // Selected row highlighted with borderless tonal `bg_selected` + left accent pip.
        let selected_rows: Vec<&UiRect> = dl.clips[0]
            .rects
            .iter()
            .filter(|r| r.fill[..3] == theme.bg_selected.0[..3])
            .collect();
        assert_eq!(selected_rows.len(), 1);

        // Each row has its own palette:<index> hit box.
        for idx in 0..3 {
            let id = format!("palette:{idx}");
            let hb = dl.hit_boxes.iter().find(|h| h.id == id).expect(&id);
            let (cx, cy) = center_of(hb.rect);
            assert_eq!(dl.hit_test(cx, cy), Some(id.as_str()));
        }

        // Scrolling down brings item 10 cleanly into the clipped viewport.
        let mut long_model = PaletteModel {
            query: "cmd".into(),
            entries: (0..18)
                .map(|i| PaletteEntry::Item {
                    index: i,
                    label: format!("Command {i}"),
                    category: "Apps & Stage".into(),
                    shortcut: format!("Alt+{i}"),
                })
                .collect(),
            selected: 10,
            card_height: 260.0,
            ..PaletteModel::default()
        };
        let metrics = crate::palette::palette_list_metrics(&long_model, (1280.0, 720.0), &theme);
        let (y0, _) = metrics.item_y_span(10).expect("item 10 span");
        long_model.scroll_px = (y0 - 20.0).clamp(0.0, metrics.max_scroll_px);
        let dl_long = build_palette(&long_model, (1280.0, 720.0), &theme);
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
            leading_inset: 0.0,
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
            entries: vec![PaletteEntry::Item {
                index: 0,
                label: "Run".into(),
                category: String::new(),
                shortcut: "Enter".into(),
            }],
            selected: 0,
            ..PaletteModel::default()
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
        assert!((card[1] - 12.0).abs() < 1e-3, "{card:?}");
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
            entries: vec![PaletteEntry::Item {
                index: 0,
                label: "a".into(),
                category: "cat".into(),
                shortcut: "b".into(),
            }],
            selected: 0,
            ..PaletteModel::default()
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

    #[test]
    fn empty_viewport_cue_draws_content_boundary_dashes_without_title_and_scales_opacity() {
        let theme = ThemeTokens::dark();
        let model = EmptyViewportCueModel {
            grid_row: 1,
            grid_col: 2,
            spawn_shortcut: "Super+T".into(),
            nav_hint: "Super+Arrows / H J L to navigate".into(),
            pad: 8.0,
            opacity: 1.0,
            fleet_enabled: false,
        };
        for &(w, h) in &[
            (3840.0, 2160.0),
            (1360.0, 1000.0),
            (640.0, 480.0),
            (240.0, 140.0),
            (80.0, 60.0),
        ] {
            let dl = build_empty_viewport_cue(&model, (w, h), &theme);
            assert_valid_draw_list(&dl);
            crate::validate_draw_list(&dl).expect("plugin wire validation");
        }
        let dl = build_empty_viewport_cue(&model, (1360.0, 1000.0), &theme);
        // No "Empty viewport" title anywhere.
        assert!(
            !dl.texts
                .iter()
                .any(|t| t.text.to_ascii_lowercase().contains("empty viewport")),
            "empty viewport cue must not display 'Empty viewport' text: {:?}",
            dl.texts.iter().map(|t| &t.text).collect::<Vec<_>>()
        );
        // Quiet top-left coordinate whisper + centered shortcut hint + "+ Terminal" pill.
        assert!(dl.texts.iter().any(|t| t.text == "1, 2"));
        assert!(dl
            .texts
            .iter()
            .any(|t| t.text.contains("Super+T for terminal")));
        assert!(dl.texts.iter().any(|t| t.text == "+ Terminal"));

        // 1px dashed boundary frame sits right on [pad, pad, w - 2*pad, h - 2*pad].
        let top_dashes: Vec<_> = dl
            .rects
            .iter()
            .filter(|r| (r.rect[1] - 8.0).abs() < 0.5 && (r.rect[3] - 1.0).abs() < 0.1)
            .collect();
        let bottom_dashes: Vec<_> = dl
            .rects
            .iter()
            .filter(|r| (r.rect[1] - 991.0).abs() < 0.5 && (r.rect[3] - 1.0).abs() < 0.1)
            .collect();
        let left_dashes: Vec<_> = dl
            .rects
            .iter()
            .filter(|r| (r.rect[0] - 8.0).abs() < 0.5 && (r.rect[2] - 1.0).abs() < 0.1)
            .collect();
        let right_dashes: Vec<_> = dl
            .rects
            .iter()
            .filter(|r| (r.rect[0] - 1351.0).abs() < 0.5 && (r.rect[2] - 1.0).abs() < 0.1)
            .collect();
        assert!(
            top_dashes.len() >= 10
                && bottom_dashes.len() >= 10
                && left_dashes.len() >= 10
                && right_dashes.len() >= 10,
            "all four content-boundary edges should carry dashed border segments"
        );

        // Button hit-box stays centered and clickable.
        assert_eq!(dl.hit_boxes.len(), 1);
        let hb = &dl.hit_boxes[0];
        assert_eq!(hb.id, EMPTY_VIEWPORT_SPAWN_HIT_ID);
        let (cx, cy) = center_of(hb.rect);
        assert!(
            (cx - 680.0).abs() < 2.0,
            "button centered horizontally: {cx}"
        );
        assert_eq!(dl.hit_test(cx, cy), Some(EMPTY_VIEWPORT_SPAWN_HIT_ID));

        // Opacity scaling: 0.0 hides visual primitives while preserving click hit-box; 0.5 halves alpha.
        let zero_dl = build_empty_viewport_cue(
            &EmptyViewportCueModel {
                opacity: 0.0,
                ..model.clone()
            },
            (1360.0, 1000.0),
            &theme,
        );
        assert!(zero_dl.rects.is_empty() && zero_dl.texts.is_empty());
        assert_eq!(zero_dl.hit_boxes.len(), 1);

        let half_dl = build_empty_viewport_cue(
            &EmptyViewportCueModel {
                opacity: 0.5,
                ..model
            },
            (1360.0, 1000.0),
            &theme,
        );
        let full_dash_alpha = top_dashes[0].fill[3];
        let half_dash_alpha = half_dl
            .rects
            .iter()
            .find(|r| (r.rect[1] - 8.0).abs() < 0.5 && (r.rect[3] - 1.0).abs() < 0.1)
            .expect("half-opacity top dash")
            .fill[3];
        assert!(
            (half_dash_alpha - full_dash_alpha * 0.5).abs() < 1e-4,
            "dash alpha should scale linearly with opacity ({half_dash_alpha} vs {})",
            full_dash_alpha * 0.5
        );
    }

    #[test]
    fn empty_viewport_cue_renders_secondary_agent_pill_when_fleet_enabled() {
        let theme = ThemeTokens::dark();
        let model = EmptyViewportCueModel {
            grid_row: 1,
            grid_col: 1,
            spawn_shortcut: "Super+T".into(),
            nav_hint: "Super+Arrows to navigate".into(),
            pad: 8.0,
            opacity: 1.0,
            fleet_enabled: true,
        };

        for (w, h) in [
            (1920.0, 1080.0),
            (1280.0, 720.0),
            (320.0, 240.0),
            (220.0, 140.0),
            (160.0, 120.0),
        ] {
            let dl = build_empty_viewport_cue(&model, (w, h), &theme);
            assert_valid_draw_list(&dl);
            crate::validate_draw_list(&dl)
                .unwrap_or_else(|e| panic!("fleet empty cue invalid at {w}x{h}: {e}"));

            let term_hb = dl
                .hit_boxes
                .iter()
                .find(|h| h.id == EMPTY_VIEWPORT_SPAWN_HIT_ID)
                .expect("terminal button hit box");
            let agent_hb = dl
                .hit_boxes
                .iter()
                .find(|h| h.id == EMPTY_VIEWPORT_SPAWN_AGENT_HIT_ID)
                .expect("agent button hit box");
            let (tx, ty) = center_of(term_hb.rect);
            let (ax, ay) = center_of(agent_hb.rect);
            assert_eq!(dl.hit_test(tx, ty), Some(EMPTY_VIEWPORT_SPAWN_HIT_ID));
            assert_eq!(dl.hit_test(ax, ay), Some(EMPTY_VIEWPORT_SPAWN_AGENT_HIT_ID));
            // Buttons must never overlap each other.
            let x_sep = term_hb.rect[0] + term_hb.rect[2] <= agent_hb.rect[0] + 0.01
                || agent_hb.rect[0] + agent_hb.rect[2] <= term_hb.rect[0] + 0.01;
            let y_sep = term_hb.rect[1] + term_hb.rect[3] <= agent_hb.rect[1] + 0.01
                || agent_hb.rect[1] + agent_hb.rect[3] <= term_hb.rect[1] + 0.01;
            assert!(x_sep || y_sep, "buttons overlap at {w}x{h}");
        }

        let wide = build_empty_viewport_cue(&model, (1280.0, 720.0), &theme);
        assert!(wide.texts.iter().any(|t| t.text == "+ Terminal"));
        assert!(wide.texts.iter().any(|t| t.text == "+ Agent"));

        let zero = build_empty_viewport_cue(
            &EmptyViewportCueModel {
                opacity: 0.0,
                ..model
            },
            (1280.0, 720.0),
            &theme,
        );
        assert!(zero.rects.is_empty() && zero.texts.is_empty());
        assert_eq!(zero.hit_boxes.len(), 2);
    }

    #[test]
    fn title_bar_leading_inset_shifts_content_and_keeps_full_drag_bar() {
        let theme = ThemeTokens::dark();
        let base = TitleBarModel {
            window_id: 7,
            title: "user@host:~".to_owned(),
            app_id: "glyph.terminal".to_owned(),
            focused: true,
            urgent: false,
            tabs: vec![],
            status_badge: None,
            leading_inset: 0.0,
        };
        let shifted = TitleBarModel {
            leading_inset: 72.0,
            ..base.clone()
        };
        let dl_base = build_title_bar(&base, 520.0, &theme);
        let dl_shifted = build_title_bar(&shifted, 520.0, &theme);
        assert_valid_draw_list(&dl_shifted);

        let base_title = dl_base
            .texts
            .iter()
            .find(|t| t.text == "user@host:~")
            .unwrap();
        let shifted_title = dl_shifted
            .texts
            .iter()
            .find(|t| t.text == "user@host:~")
            .unwrap();
        assert!(
            (shifted_title.pos[0] - base_title.pos[0] - 72.0).abs() < 0.01,
            "expected title shifted right by 72px ({} vs {})",
            shifted_title.pos[0],
            base_title.pos[0]
        );
        // Drag hit box still spans the full width starting at x = 0.
        let drag = dl_shifted
            .hit_boxes
            .iter()
            .find(|h| h.id == "titlebar:7")
            .unwrap();
        assert_eq!(drag.rect[0], 0.0);
        assert_eq!(drag.rect[2], 520.0);
    }
}
