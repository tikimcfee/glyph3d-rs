//! Empty-viewport content-boundary cue surface builder.

use serde::{Deserialize, Serialize};

use crate::draw::{
    clip_to_bounds, safe_border, safe_radius, text_y_centered, UiDrawList, UiHitBox, UiRect, UiText,
};
use crate::layout::clean_non_neg;
use crate::theme::ThemeTokens;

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

impl EmptyViewportCueModel {
    /// Build the calm empty-viewport cue draw list inside `working_area`, omitting the redundant
    /// outer 1px dashed boundary frame when `world_slot_drawn` is `true` (because the compositor
    /// already draws the world-space empty-slot frame at the exact landing rect), while keeping
    /// the top-left grid coordinate whisper, centered shortcut/nav hint, and clickable
    /// `+ Terminal` / `+ Agent` action pills intact.
    #[must_use]
    pub fn build_draw_list(
        &self,
        size: (f32, f32),
        theme: &ThemeTokens,
        world_slot_drawn: bool,
    ) -> UiDrawList {
        build_empty_viewport_cue_inner(self, size, theme, world_slot_drawn)
    }
}

/// Canonical hit-box ID for the clickable `+ Terminal` button on the empty-viewport cue.
pub const EMPTY_VIEWPORT_SPAWN_HIT_ID: &str = "empty_viewport:spawn_terminal";

/// Canonical hit-box ID for the clickable `+ Agent` button on the empty-viewport cue.
pub const EMPTY_VIEWPORT_SPAWN_AGENT_HIT_ID: &str = "empty_viewport:spawn_agent";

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

/// Geometry specification for one symmetrically dashed border edge.
struct DashedEdge {
    start: f32,
    span: f32,
    horizontal: bool,
    fixed_coord: f32,
}

/// Content-boundary frame computed from the viewport size and outer strip padding.
struct CueFrame {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    cw: f32,
    ch: f32,
    bounds: (f32, f32),
}

impl CueFrame {
    fn new(w: f32, h: f32, pad: f32) -> Self {
        let inset = clean_non_neg(pad).min(w * 0.25).min(h * 0.25);
        let x0 = inset.round();
        let y0 = inset.round();
        let x1 = (w - inset).round().max(x0 + 2.0).min(w);
        let y1 = (h - inset).round().max(y0 + 2.0).min(h);
        Self {
            x0,
            y0,
            x1,
            y1,
            cw: (x1 - x0).max(0.0),
            ch: (y1 - y0).max(0.0),
            bounds: (w, h),
        }
    }

    fn emit_dashed_edge(&self, dl: &mut UiDrawList, edge: DashedEdge, color: [f32; 4]) {
        if edge.span < 12.0 {
            return;
        }
        let raw_count = ((edge.span - DASH_TARGET_GAP) / (DASH_LEN + DASH_TARGET_GAP))
            .floor()
            .max(1.0) as usize;
        let (count, eff_dash) = if raw_count > MAX_DASHES_PER_EDGE {
            (
                MAX_DASHES_PER_EDGE,
                (edge.span / (2.0 * MAX_DASHES_PER_EDGE as f32)).max(DASH_LEN),
            )
        } else {
            (raw_count, DASH_LEN)
        };
        let gap = ((edge.span - count as f32 * eff_dash) / (count as f32 + 1.0)).max(2.0);
        let end = edge.start + edge.span;
        for i in 0..count {
            let pos = (edge.start + gap + i as f32 * (eff_dash + gap)).round();
            let len = eff_dash.min(end - pos);
            if len < 1.0 {
                continue;
            }
            let raw = if edge.horizontal {
                [pos, edge.fixed_coord, len, 1.0]
            } else {
                [edge.fixed_coord, pos, 1.0, len]
            };
            if let Some(rect) = clip_to_bounds(raw, self.bounds) {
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

    fn emit_dashed_border(&self, dl: &mut UiDrawList, theme: &ThemeTokens, op: f32) {
        if self.cw < 16.0 || self.ch < 16.0 {
            return;
        }
        let corner_len = 6.0_f32
            .min(self.cw * 0.15)
            .min(self.ch * 0.15)
            .floor()
            .max(2.0);
        let h_span = (self.cw - 2.0 * corner_len).max(0.0);
        let v_span = (self.ch - 2.0 * corner_len).max(0.0);
        dl.rects
            .reserve(8 + 2 * dashed_edge_count(h_span) + 2 * dashed_edge_count(v_span) + 2);
        dl.texts.reserve(4);
        dl.hit_boxes.reserve(2);
        let corner_color = theme.text_muted.with_alpha(0.36 * op).0;
        let dash_color = theme.text_muted.with_alpha(0.24 * op).0;
        let v_leg = (corner_len - 1.0).max(0.0);

        let corner_segments = [
            // Top-left (non-overlapping corner pixel)
            [self.x0, self.y0, corner_len, 1.0],
            [self.x0, self.y0 + 1.0, 1.0, v_leg],
            // Top-right
            [self.x1 - corner_len, self.y0, corner_len, 1.0],
            [self.x1 - 1.0, self.y0 + 1.0, 1.0, v_leg],
            // Bottom-left
            [self.x0, self.y1 - 1.0, corner_len, 1.0],
            [self.x0, self.y1 - corner_len, 1.0, v_leg],
            // Bottom-right
            [self.x1 - corner_len, self.y1 - 1.0, corner_len, 1.0],
            [self.x1 - 1.0, self.y1 - corner_len, 1.0, v_leg],
        ];
        for seg in corner_segments {
            if seg[2] >= 1.0 && seg[3] >= 1.0 {
                if let Some(rect) = clip_to_bounds(seg, self.bounds) {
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

        let edges = [
            DashedEdge {
                start: self.x0 + corner_len,
                span: h_span,
                horizontal: true,
                fixed_coord: self.y0,
            },
            DashedEdge {
                start: self.x0 + corner_len,
                span: h_span,
                horizontal: true,
                fixed_coord: self.y1 - 1.0,
            },
            DashedEdge {
                start: self.y0 + corner_len,
                span: v_span,
                horizontal: false,
                fixed_coord: self.x0,
            },
            DashedEdge {
                start: self.y0 + corner_len,
                span: v_span,
                horizontal: false,
                fixed_coord: self.x1 - 1.0,
            },
        ];
        for edge in edges {
            self.emit_dashed_edge(dl, edge, dash_color);
        }
    }
}

/// Visual and interactive specification for one centered action pill button.
struct CuePill<'a> {
    rect: [f32; 4],
    id: &'a str,
    label: &'a str,
    fill: [f32; 4],
    border: [f32; 4],
    text_color: [f32; 4],
}

struct CuePillPainter<'a> {
    bounds: (f32, f32),
    theme: &'a ThemeTokens,
    btn_font: f32,
    visible: bool,
}

impl CuePillPainter<'_> {
    fn emit(&self, dl: &mut UiDrawList, pill: CuePill<'_>) {
        if let Some(btn_rect) = clip_to_bounds(pill.rect, self.bounds) {
            if self.visible {
                dl.rects.push(UiRect {
                    rect: btn_rect,
                    fill: pill.fill,
                    border: pill.border,
                    border_width: safe_border(1.0, btn_rect),
                    radius: safe_radius(self.theme.radius_md, btn_rect),
                    corners: 0,
                    z: 0.15,
                });
                let tw = self.theme.text_width(pill.label, self.btn_font);
                let tx = btn_rect[0] + ((btn_rect[2] - tw).max(0.0) * 0.5);
                dl.texts.push(UiText {
                    pos: [tx, text_y_centered(btn_rect, self.btn_font)],
                    text: pill.label.to_owned(),
                    color: pill.text_color,
                    font_px: self.btn_font,
                    max_width: Some((btn_rect[2] - 12.0).max(0.0)),
                    z: 0.25,
                });
            }
            dl.hit_boxes.push(UiHitBox {
                id: pill.id.to_owned(),
                rect: btn_rect,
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
///
/// Call [`EmptyViewportCueModel::build_draw_list`] with `world_slot_drawn = true` when the
/// compositor is already drawing the world-space empty-slot frame to omit the redundant outer
/// dashed border.
#[must_use]
pub fn build_empty_viewport_cue(
    model: &EmptyViewportCueModel,
    size: (f32, f32),
    theme: &ThemeTokens,
) -> UiDrawList {
    build_empty_viewport_cue_inner(model, size, theme, false)
}

fn build_empty_viewport_cue_inner(
    model: &EmptyViewportCueModel,
    size: (f32, f32),
    theme: &ThemeTokens,
    world_slot_drawn: bool,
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
    let frame = CueFrame::new(w, h, model.pad);

    // Light 1px dashed border tracing exact content boundaries + crisp corner L-ticks
    // (omitted when the compositor already renders the world-space empty-slot frame).
    if visible {
        if world_slot_drawn {
            dl.rects.reserve(2);
            dl.texts.reserve(4);
            dl.hit_boxes.reserve(2);
        } else {
            frame.emit_dashed_border(&mut dl, theme, op);
        }
    }

    let base_font = clean_non_neg(theme.font_px).max(10.0);
    let coord_font = (base_font - 2.0).max(9.0);
    let hint_font = (base_font - 1.0).max(10.0);
    let btn_font = base_font.clamp(11.0, 15.0);

    // Subtle grid coordinate whisper tucked softly in the top-left inside the dashed frame.
    if visible && frame.cw >= 160.0 && frame.ch >= 120.0 {
        let row = model.grid_row.max(1);
        let col = model.grid_col.max(1);
        let coord_text = format!("{row}, {col}");
        let cx = frame.x0 + 14.0;
        let cy = frame.y0 + 10.0;
        dl.texts.push(UiText {
            pos: [cx, cy],
            text: coord_text,
            color: theme.text_muted.with_alpha(0.42 * op).0,
            font_px: coord_font,
            max_width: Some((frame.cw - 28.0).max(0.0)),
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

    let avail_w = (frame.cw - 32.0).max(80.0);
    let hint_h = if hint_text.is_empty() {
        0.0
    } else {
        (hint_font + 8.0).min(24.0)
    };
    let btn_w = (theme.text_width(btn_text, btn_font) + 34.0).clamp(108.0, avail_w);
    let agent_w = (theme.text_width(agent_text, btn_font) + 30.0).clamp(92.0, avail_w);
    let btn_h = (btn_font + 18.0).clamp(30.0, 38.0);
    let btn_gap = 10.0;
    let gap_hint_btn = 14.0;

    let side_by_side = model.fleet_enabled && btn_w + btn_gap + agent_w <= avail_w;
    let stacked = model.fleet_enabled && !side_by_side && frame.ch >= btn_h * 2.0 + btn_gap + 24.0;
    let buttons_h = if stacked {
        btn_h * 2.0 + btn_gap
    } else {
        btn_h
    };

    let show_hint = !hint_text.is_empty() && frame.ch >= (hint_h + gap_hint_btn + buttons_h + 24.0);
    let used_h = if show_hint {
        hint_h + gap_hint_btn + buttons_h
    } else {
        buttons_h
    };
    let mut y = frame.y0 + ((frame.ch - used_h) * 0.5).max(8.0);

    if show_hint {
        if visible {
            let hx = frame.x0 + ((frame.cw - avail_w) * 0.5).max(0.0);
            if let Some(hrect) = clip_to_bounds([hx, y, avail_w, hint_h], frame.bounds) {
                let tw = theme.text_width(&hint_text, hint_font);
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

    let pills = CuePillPainter {
        bounds: frame.bounds,
        theme,
        btn_font,
        visible,
    };
    let term_fill = theme.bg_raised.with_alpha(0.68 * op).0;
    let term_border = theme.border_subtle.with_alpha(0.62 * op).0;
    let term_text = theme.text_primary.with_alpha(0.90 * op).0;

    if !model.fleet_enabled {
        let btn_x = frame.x0 + ((frame.cw - btn_w) * 0.5).max(0.0);
        pills.emit(
            &mut dl,
            CuePill {
                rect: [btn_x, y, btn_w, btn_h],
                id: EMPTY_VIEWPORT_SPAWN_HIT_ID,
                label: btn_text,
                fill: term_fill,
                border: term_border,
                text_color: term_text,
            },
        );
    } else {
        let agent_fill = theme.bg_panel.with_alpha(0.56 * op).0;
        let agent_border = theme.accent.with_alpha(0.42 * op).0;
        let agent_text_color = theme.accent.with_alpha(0.88 * op).0;

        let (term_rect, agent_rect) = if side_by_side {
            let total_w = btn_w + btn_gap + agent_w;
            let start_x = frame.x0 + ((frame.cw - total_w) * 0.5).max(0.0);
            (
                [start_x, y, btn_w, btn_h],
                [start_x + btn_w + btn_gap, y, agent_w, btn_h],
            )
        } else if stacked {
            let term_x = frame.x0 + ((frame.cw - btn_w) * 0.5).max(0.0);
            let agent_x = frame.x0 + ((frame.cw - agent_w) * 0.5).max(0.0);
            (
                [term_x, y, btn_w, btn_h],
                [agent_x, y + btn_h + btn_gap, agent_w, btn_h],
            )
        } else {
            let compact_gap = 6.0;
            let half_w = ((avail_w - compact_gap) * 0.5).max(36.0);
            let start_x = frame.x0 + ((frame.cw - (half_w * 2.0 + compact_gap)) * 0.5).max(0.0);
            (
                [start_x, y, half_w, btn_h],
                [start_x + half_w + compact_gap, y, half_w, btn_h],
            )
        };

        pills.emit(
            &mut dl,
            CuePill {
                rect: term_rect,
                id: EMPTY_VIEWPORT_SPAWN_HIT_ID,
                label: btn_text,
                fill: term_fill,
                border: term_border,
                text_color: term_text,
            },
        );
        pills.emit(
            &mut dl,
            CuePill {
                rect: agent_rect,
                id: EMPTY_VIEWPORT_SPAWN_AGENT_HIT_ID,
                label: agent_text,
                fill: agent_fill,
                border: agent_border,
                text_color: agent_text_color,
            },
        );
    }

    dl
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_draw_list_omits_outer_dashed_frame_when_world_slot_drawn() {
        let theme = ThemeTokens::dark();
        let model = EmptyViewportCueModel {
            grid_row: 1,
            grid_col: 2,
            spawn_shortcut: "Super+T".into(),
            nav_hint: "Super+Arrows / H J L to navigate".into(),
            pad: 8.0,
            opacity: 1.0,
            fleet_enabled: true,
        };

        // Default (`world_slot_drawn = false`) matches `build_empty_viewport_cue` identically.
        let with_dashes = model.build_draw_list((1280.0, 800.0), &theme, false);
        assert_eq!(
            with_dashes,
            build_empty_viewport_cue(&model, (1280.0, 800.0), &theme)
        );
        assert!(
            with_dashes.rects.len() > 20,
            "legacy HUD dashed border should emit dash + corner rects"
        );

        // `world_slot_drawn = true` omits the redundant outer dashed frame while preserving
        // coordinate whisper, nav hint, and both clickable action pills.
        let without_dashes = model.build_draw_list((1280.0, 800.0), &theme, true);
        crate::validate_draw_list(&without_dashes).expect("plugin wire validation");
        assert_eq!(
            without_dashes.rects.len(),
            2,
            "only the + Terminal and + Agent pill rects should remain when world_slot_drawn=true"
        );
        assert_eq!(without_dashes.hit_boxes, with_dashes.hit_boxes);
        assert_eq!(without_dashes.texts, with_dashes.texts);
    }
}
