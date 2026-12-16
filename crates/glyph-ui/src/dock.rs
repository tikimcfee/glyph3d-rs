//! Native zero-`egui` movable left/right dockable, resizable, collapsible sidebar for Stage.
//!
//! Renders the dock sidebar (workspaces, projection/overview/minimap/settings controls, quick
//! launch shortcuts, notice banner, and scrollable open-surface list) and the collapsed edge
//! pull-tab as pure GPU-ready [`UiDrawList`] primitives.

use serde::{Deserialize, Serialize};

use crate::draw::{
    approx_text_width, clean_color, clip_to_bounds, safe_border, safe_radius, text_y_centered,
    UiDrawList, UiHitBox, UiRect, UiText,
};
use crate::layout::clean_non_neg;
use crate::theme::ThemeTokens;

/// Width in logical pixels of the interactive inner resize edge on the expanded dock sidebar.
pub const DOCK_RESIZE_EDGE_PX: f32 = 6.0;

/// Logical `(width, height)` of the vertically centered edge pull-tab when the dock is collapsed.
pub const DOCK_COLLAPSED_TAB_SIZE: (f32, f32) = (22.0, 56.0);

/// Which horizontal screen edge the Stage dock sidebar attaches to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DockSide {
    #[default]
    Left,
    Right,
}

impl DockSide {
    /// Opposite horizontal edge (`Left <-> Right`).
    #[must_use]
    pub const fn flipped(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }

    /// Canonical lowercase name (`"left"` or `"right"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }

    /// Parse `"left"` or `"right"` case-insensitively.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            _ => None,
        }
    }
}

/// One open Stage window/surface displayed in the dock sidebar's open-content list.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DockSurfaceEntry {
    pub window_id: u64,
    pub workspace_id: u64,
    pub workspace_name: String,
    pub on_active_workspace: bool,
    pub title: String,
    /// Compact type badge (`"TERM"`, `"RMT"`, `"REPO"`, `"APP"`, `"RING"`, `"STRM"`).
    pub kind_badge: String,
    pub focused: bool,
    pub urgent: bool,
    pub floating: bool,
    /// True when this window is an inactive tab inside a tabbed column.
    pub inactive_tab: bool,
    /// Optional compact live status pill (e.g. local fleet agent state): `(label, sRGB RGBA)`.
    #[serde(default)]
    pub status_badge: Option<(String, [f32; 4])>,
    /// Remaining permanent-kill arm progress (`1.0` freshly armed -> `0.0` expired/unarmed).
    #[serde(default)]
    pub kill_armed_progress: f32,
}

/// One row of the dock sidebar's `GROUPS` list: a group's header or one of its terminals.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DockHiddenTerminalEntry {
    /// Stable `g3d-termd` session identifier (used in `dock:attach:<id>` and `dock:kill_hidden:<id>`).
    pub termd_id: String,
    /// Display title (live terminal title or `termd_id` fallback).
    pub title: String,
    /// Optional compact subtitle (e.g. shortened working directory).
    #[serde(default)]
    pub subtitle: String,
    /// Optional compact live status pill (e.g. local fleet agent state): `(label, sRGB RGBA)`.
    #[serde(default)]
    pub status_badge: Option<(String, [f32; 4])>,
    /// Remaining permanent-kill arm progress (`1.0` freshly armed -> `0.0` expired/unarmed).
    #[serde(default)]
    pub kill_armed_progress: f32,
    /// The terminal has a window. A group's header: the group is running.
    #[serde(default)]
    pub open: bool,
    /// Its window opened without focus and has not been focused since (an accent `new` pill).
    #[serde(default)]
    pub new: bool,
    /// `Some(folded)`: this row is a group's header (`termd_id` is the group, `subtitle` its
    /// count or why it is down), not a terminal.
    #[serde(default)]
    pub group: Option<bool>,
}

/// Visible row capacities reported by [`build_dock_sidebar_with_capacities`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DockListCapacities {
    pub open_surfaces: usize,
    pub hidden_terminals: usize,
}

/// Data model for the expanded Stage dock sidebar surface.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DockSidebarModel {
    pub side: DockSide,
    pub output_name: String,
    /// Workspaces on this output: `(workspace_id, name, active, urgent)`.
    pub workspaces: Vec<(u64, String, bool, bool)>,
    pub focused_title: String,
    pub projection_label: String,
    pub overview: bool,
    /// True when the active overview uses Fit-All / Fit-Most framing (`Mod+G`).
    #[serde(default)]
    pub fit_all_overview: bool,
    pub minimap_visible: bool,
    pub settings_open: bool,
    pub window_count: usize,
    /// Optional compact status notice pill (shader/plugin/config error or active probe).
    #[serde(default)]
    pub notice: Option<(String, [f32; 4])>,
    /// Open windows/surfaces across workspaces on this output.
    pub surfaces: Vec<DockSurfaceEntry>,
    /// First visible row index in `surfaces` (for wheel scrolling).
    #[serde(default)]
    pub surface_scroll: usize,
    /// Live detached `g3d-termd` terminals in this namespace not currently open on Stage.
    #[serde(default)]
    pub hidden_terminals: Vec<DockHiddenTerminalEntry>,
    /// First visible row index in `hidden_terminals` (for wheel scrolling).
    #[serde(default)]
    pub hidden_scroll: usize,
    /// True while dragging the dock header to move Left <-> Right.
    #[serde(default)]
    pub moving: bool,
    /// True while dragging the inner resize edge.
    #[serde(default)]
    pub resizing: bool,
}

/// Clamp `scroll` so the open-surfaces list never scrolls past its final page.
#[must_use]
pub fn clamp_surface_scroll(scroll: usize, total: usize, visible: usize) -> usize {
    if visible == 0 || total <= visible {
        0
    } else {
        scroll.min(total - visible)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "compact internal button emitter keeps pill geometry, state and hit-box together"
)]
fn push_button(
    dl: &mut UiDrawList,
    bounds: (f32, f32),
    rect: [f32; 4],
    hit_id: &str,
    label: &str,
    active: bool,
    accent_bar: bool,
    font_px: f32,
    theme: &ThemeTokens,
) {
    let Some(r) = clip_to_bounds(rect, bounds) else {
        return;
    };
    let (fill, border, text_color) = if active {
        (
            theme.bg_selected.0,
            theme.border_focused.0,
            theme.text_primary.0,
        )
    } else {
        (theme.bg_raised.0, theme.border_subtle.0, theme.text_muted.0)
    };
    dl.rects.push(UiRect {
        rect: r,
        fill,
        border,
        border_width: safe_border(if active { 1.5 } else { 1.0 }, r),
        radius: safe_radius(theme.radius_sm, r),
        corners: 0,
        z: 0.1,
    });
    if accent_bar && active && r[2] > 10.0 && r[3] > 8.0 {
        let bar = [r[0] + 3.0, r[1] + 4.0, 2.5, (r[3] - 8.0).max(2.0)];
        if let Some(bar_clipped) = clip_to_bounds(bar, bounds) {
            dl.rects.push(UiRect {
                rect: bar_clipped,
                fill: theme.accent.0,
                border: [0.0; 4],
                border_width: 0.0,
                radius: safe_radius(1.25, bar_clipped),
                corners: 0,
                z: 0.15,
            });
        }
    }
    if r[2] > 6.0 && !label.is_empty() {
        let pad_left = if accent_bar && active { 9.0 } else { 5.0 };
        let inner_w = (r[2] - pad_left - 5.0).max(0.0);
        let est_w = approx_text_width(label, font_px);
        let tx = r[0] + pad_left + ((inner_w - est_w).max(0.0) * 0.5);
        dl.texts.push(UiText {
            pos: [tx, text_y_centered(r, font_px)],
            text: label.to_owned(),
            color: text_color,
            font_px,
            max_width: Some(inner_w),
            z: 0.2,
        });
    }
    dl.hit_boxes.push(UiHitBox {
        id: hit_id.to_owned(),
        rect: r,
    });
}

/// Build the expanded movable left/right Stage dock sidebar surface.
///
/// Emits deterministic, non-overlapping SDF rects, Slug text runs, and interactive hit boxes:
/// - Header drag handle (`dock:drag_move`), side-flip (`dock:flip_side`), collapse (`dock:toggle_collapse`)
/// - Workspace pills (`ws:<id>`)
/// - Toolbar controls (`toggle_projection`, `toggle_overview`, `dock:toggle_minimap`,
///   `dock:toggle_settings`) and quick launch row (`dock:spawn_terminal`, `dock:spawn_repo`,
///   `dock:toggle_palette`)
/// - Scrollable open-content list (`dock:surface_list`, `dock:win:<id>`, `dock:close:<id>`)
/// - Full-height inner resize edge (`dock:resize_edge`)
#[must_use]
pub fn build_dock_sidebar(
    model: &DockSidebarModel,
    size: (f32, f32),
    theme: &ThemeTokens,
) -> UiDrawList {
    build_dock_sidebar_with_capacity(model, size, theme).0
}

/// Build the expanded Stage dock sidebar and also return the exact number of open-surface rows
/// (`max_visible`) that fit in the list viewport at `size`, so callers can clamp scroll offsets
/// without dead-zone overshoot.
#[must_use]
pub fn build_dock_sidebar_with_capacity(
    model: &DockSidebarModel,
    size: (f32, f32),
    theme: &ThemeTokens,
) -> (UiDrawList, usize) {
    let (dl, caps) = build_dock_sidebar_with_capacities(model, size, theme);
    (dl, caps.open_surfaces)
}

/// Build the expanded Stage dock sidebar and return exact visible row capacities for both the
/// `OPEN SURFACES` list and the `HIDDEN` detached-terminals list.
#[must_use]
pub fn build_dock_sidebar_with_capacities(
    model: &DockSidebarModel,
    size: (f32, f32),
    theme: &ThemeTokens,
) -> (UiDrawList, DockListCapacities) {
    let w = clean_non_neg(size.0);
    let h = clean_non_neg(size.1);
    let bounds = (w, h);
    let mut dl = UiDrawList::new(w, h);
    let mut capacities = DockListCapacities::default();
    let Some(panel_rect) = clip_to_bounds([0.0, 0.0, w, h], bounds) else {
        return (dl, capacities);
    };

    // Main sidebar panel background: opaque, because windows scroll under the dock. The HUD
    // blends in linear light, so even 6% of a bright window shows through dark chrome as
    // readable text.
    dl.rects.push(UiRect {
        rect: panel_rect,
        fill: theme.bg_bar.with_alpha(1.0).0,
        border: theme.border_subtle.0,
        border_width: safe_border(1.0, panel_rect),
        radius: 0.0,
        corners: 0,
        z: 0.0,
    });

    // Reserve inset on the inner resize edge so controls never overlap the resize grip.
    let resize_w = DOCK_RESIZE_EDGE_PX.min(w * 0.2);
    let pad_x = clean_non_neg(theme.spacing).clamp(6.0, 12.0).min(w * 0.12);
    let pad_y = clean_non_neg(theme.spacing).clamp(6.0, 10.0).min(h * 0.1);
    let content_x = match model.side {
        DockSide::Left => pad_x,
        DockSide::Right => (pad_x + resize_w * 0.5).min(w),
    };
    let content_right = match model.side {
        DockSide::Left => (w - pad_x - resize_w * 0.5).max(content_x),
        DockSide::Right => (w - pad_x).max(content_x),
    };
    let cw = (content_right - content_x).max(0.0);

    let font_px = clean_non_neg(theme.font_px).clamp(9.0, 24.0);
    let small_px = (font_px - 1.5).max(8.0);
    let caption_px = (font_px - 2.5).max(8.0);
    let gap = 6.0_f32;
    let section_gap = 8.0_f32;

    let footer_h = if h >= 140.0 { 22.0 } else { 0.0 };
    let max_y = (h - pad_y - if footer_h > 0.0 { footer_h + gap } else { 0.0 }).max(pad_y);
    let mut y = pad_y;

    // ── 1. Header bar (drag-to-move grip + output badge + flip side + collapse) ──────────────
    let header_h = 28.0_f32.min((max_y - y).max(0.0));
    if header_h >= 12.0 && cw >= 24.0 {
        let header_rect = [content_x, y, cw, header_h];
        if let Some(hr) = clip_to_bounds(header_rect, bounds) {
            dl.rects.push(UiRect {
                rect: hr,
                fill: if model.moving {
                    theme.bg_selected.0
                } else {
                    theme.bg_panel.0
                },
                border: if model.moving {
                    theme.accent.0
                } else {
                    theme.border_subtle.0
                },
                border_width: safe_border(if model.moving { 1.5 } else { 1.0 }, hr),
                radius: safe_radius(theme.radius_sm, hr),
                corners: 0,
                z: 0.08,
            });
            dl.hit_boxes.push(UiHitBox {
                id: "dock:drag_move".to_owned(),
                rect: hr,
            });

            let btn_h = (hr[3] - 6.0).max(10.0);
            let btn_y = hr[1] + (hr[3] - btn_h) * 0.5;
            let btn_w = 24.0_f32.min((hr[2] * 0.24).max(12.0));
            let btn_gap = 4.0_f32;

            // Collapse button at far right of header; flip-side button immediately left of it.
            let collapse_x = hr[0] + hr[2] - 4.0 - btn_w;
            let flip_x = collapse_x - btn_gap - btn_w;
            let (flip_label, collapse_label) = match model.side {
                DockSide::Left => ("->", "<<"),
                DockSide::Right => ("<-", ">>"),
            };

            let title_right = (flip_x - 6.0).max(hr[0] + 4.0);
            let title_w = (title_right - (hr[0] + 6.0)).max(0.0);
            if title_w > 8.0 {
                let header_label = if model.moving {
                    "MOVE L / R".to_owned()
                } else if !model.output_name.is_empty() && title_w >= 90.0 {
                    format!(":: STAGE {}", model.output_name)
                } else {
                    ":: STAGE".to_owned()
                };
                dl.texts.push(UiText {
                    pos: [hr[0] + 6.0, text_y_centered(hr, small_px)],
                    text: header_label,
                    color: if model.moving {
                        theme.accent.0
                    } else {
                        theme.text_primary.0
                    },
                    font_px: small_px,
                    max_width: Some(title_w),
                    z: 0.2,
                });
            }

            if flip_x >= hr[0] + 2.0 {
                push_button(
                    &mut dl,
                    bounds,
                    [flip_x, btn_y, btn_w, btn_h],
                    "dock:flip_side",
                    flip_label,
                    false,
                    false,
                    caption_px,
                    theme,
                );
            }
            if collapse_x >= hr[0] + 2.0 {
                push_button(
                    &mut dl,
                    bounds,
                    [collapse_x, btn_y, btn_w, btn_h],
                    "dock:toggle_collapse",
                    collapse_label,
                    false,
                    false,
                    caption_px,
                    theme,
                );
            }
        }
        y += header_h + section_gap;
    }

    // ── 2. Optional notice banner (shader/plugin/config error or active probe) ───────────────
    if let Some((label, color)) = model.notice.as_ref().filter(|(l, _)| !l.trim().is_empty()) {
        let notice_h = 22.0_f32;
        if y + notice_h <= max_y && cw >= 24.0 {
            if let Some(nr) = clip_to_bounds([content_x, y, cw, notice_h], bounds) {
                let c = clean_color(*color);
                dl.rects.push(UiRect {
                    rect: nr,
                    fill: [c[0], c[1], c[2], 0.24],
                    border: [c[0], c[1], c[2], 1.0],
                    border_width: safe_border(1.25, nr),
                    radius: safe_radius(theme.radius_sm, nr),
                    corners: 0,
                    z: 0.1,
                });
                if nr[2] > 10.0 {
                    dl.texts.push(UiText {
                        pos: [nr[0] + 6.0, text_y_centered(nr, small_px)],
                        text: label.trim().to_owned(),
                        color: theme.text_primary.0,
                        font_px: small_px,
                        max_width: Some((nr[2] - 12.0).max(0.0)),
                        z: 0.2,
                    });
                }
            }
            y += notice_h + section_gap;
        }
    }

    // ── 3. Workspaces section (wrapping pills) ───────────────────────────────────────────────
    let caption_h = caption_px + 4.0;
    if y + caption_h <= max_y && cw >= 24.0 {
        let count_text = format!("{} win", model.window_count);
        let count_w = approx_text_width(&count_text, caption_px);
        dl.texts.push(UiText {
            pos: [content_x, y],
            text: "WORKSPACES".to_owned(),
            color: theme.text_muted.0,
            font_px: caption_px,
            max_width: Some((cw - count_w - 6.0).max(0.0)),
            z: 0.2,
        });
        if cw > count_w + 8.0 {
            dl.texts.push(UiText {
                pos: [(content_x + cw - count_w).max(content_x), y],
                text: count_text,
                color: theme.text_muted.0,
                font_px: caption_px,
                max_width: Some(count_w + 2.0),
                z: 0.2,
            });
        }
        y += caption_h + 3.0;

        let pill_h = 22.0_f32;
        let pill_gap = 4.0_f32;
        let mut px = content_x;
        let mut row_started = false;
        for (ws_id, name, active, urgent) in &model.workspaces {
            let pill_w = (approx_text_width(name, small_px) + 14.0)
                .clamp(28.0, cw.max(28.0))
                .min(cw);
            if row_started && px + pill_w > content_x + cw + 0.5 {
                px = content_x;
                y += pill_h + pill_gap;
                row_started = false;
            }
            if y + pill_h > max_y {
                break;
            }
            if let Some(pr) = clip_to_bounds([px, y, pill_w, pill_h], bounds) {
                let (fill, border, text_color) = if *urgent {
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
                    rect: pr,
                    fill,
                    border,
                    border_width: safe_border(if *active || *urgent { 1.5 } else { 1.0 }, pr),
                    radius: safe_radius(theme.radius_sm, pr),
                    corners: 0,
                    z: 0.1,
                });
                if pr[2] > 6.0 && !name.is_empty() {
                    let inner_w = (pr[2] - 8.0).max(0.0);
                    let est_w = approx_text_width(name, small_px);
                    let tx = pr[0] + 4.0 + ((inner_w - est_w).max(0.0) * 0.5);
                    dl.texts.push(UiText {
                        pos: [tx, text_y_centered(pr, small_px)],
                        text: name.clone(),
                        color: text_color,
                        font_px: small_px,
                        max_width: Some(inner_w),
                        z: 0.2,
                    });
                }
                dl.hit_boxes.push(UiHitBox {
                    id: format!("ws:{ws_id}"),
                    rect: pr,
                });
            }
            px += pill_w + pill_gap;
            row_started = true;
        }
        if row_started {
            y += pill_h + section_gap;
        } else {
            y += 2.0;
        }
    }

    // ── 4. Mode toggles, minimap, settings & quick-action buttons ────────────────────────────
    let ctrl_btn_h = 24.0_f32;
    let btn_gap = 5.0_f32;
    if y + caption_h + ctrl_btn_h <= max_y && cw >= 40.0 {
        dl.texts.push(UiText {
            pos: [content_x, y],
            text: "CONTROLS".to_owned(),
            color: theme.text_muted.0,
            font_px: caption_px,
            max_width: Some(cw),
            z: 0.2,
        });
        y += caption_h + 3.0;

        let half_w = ((cw - btn_gap) * 0.5).max(0.0);

        // Row 1: Projection (Ortho 2D / 3D Stage) + Overview + Fit All
        if y + ctrl_btn_h <= max_y {
            let third_w = ((cw - btn_gap * 2.0) / 3.0).max(0.0);
            let compact = third_w < 64.0;
            let proj_raw = model.projection_label.trim();
            let proj_full = if proj_raw.is_empty() {
                "Ortho 2D"
            } else {
                proj_raw
            };
            let proj_lower = proj_full.to_ascii_lowercase();
            let is_3d = proj_lower.contains("3d") || proj_lower.contains("persp");
            let proj_label = if compact {
                if is_3d {
                    "3D"
                } else {
                    "2D"
                }
            } else {
                proj_full
            };
            let overview_label = if compact { "View" } else { "Overview" };
            let fit_label = if compact { "Fit" } else { "Fit All" };
            let std_overview_active = model.overview && !model.fit_all_overview;
            let fit_overview_active = model.overview && model.fit_all_overview;
            push_button(
                &mut dl,
                bounds,
                [content_x, y, third_w, ctrl_btn_h],
                "toggle_projection",
                proj_label,
                is_3d,
                true,
                caption_px,
                theme,
            );
            push_button(
                &mut dl,
                bounds,
                [content_x + third_w + btn_gap, y, third_w, ctrl_btn_h],
                "toggle_overview",
                overview_label,
                std_overview_active,
                true,
                caption_px,
                theme,
            );
            push_button(
                &mut dl,
                bounds,
                [
                    content_x + (third_w + btn_gap) * 2.0,
                    y,
                    (cw - (third_w + btn_gap) * 2.0).max(0.0),
                    ctrl_btn_h,
                ],
                "dock:toggle_fit_all",
                fit_label,
                fit_overview_active,
                true,
                caption_px,
                theme,
            );
            y += ctrl_btn_h + btn_gap;
        }

        // Row 2: Minimap toggle + Settings button
        if y + ctrl_btn_h <= max_y {
            let map_label = if model.minimap_visible {
                "Minimap"
            } else {
                "Map Off"
            };
            push_button(
                &mut dl,
                bounds,
                [content_x, y, half_w, ctrl_btn_h],
                "dock:toggle_minimap",
                map_label,
                model.minimap_visible,
                true,
                small_px,
                theme,
            );
            push_button(
                &mut dl,
                bounds,
                [content_x + half_w + btn_gap, y, half_w, ctrl_btn_h],
                "dock:toggle_settings",
                "Settings",
                model.settings_open,
                true,
                small_px,
                theme,
            );
            y += ctrl_btn_h + btn_gap;
        }

        // Row 3: Quick actions (+Term, +Repo, Cmd palette)
        let action_h = 22.0_f32;
        if y + action_h <= max_y {
            let third_w = ((cw - btn_gap * 2.0) / 3.0).max(0.0);
            push_button(
                &mut dl,
                bounds,
                [content_x, y, third_w, action_h],
                "dock:spawn_terminal",
                "+Term",
                false,
                false,
                caption_px,
                theme,
            );
            push_button(
                &mut dl,
                bounds,
                [content_x + third_w + btn_gap, y, third_w, action_h],
                "dock:spawn_repo",
                "+Repo",
                false,
                false,
                caption_px,
                theme,
            );
            push_button(
                &mut dl,
                bounds,
                [
                    content_x + (third_w + btn_gap) * 2.0,
                    y,
                    (cw - (third_w + btn_gap) * 2.0).max(0.0),
                    action_h,
                ],
                "dock:toggle_palette",
                "Cmd",
                false,
                false,
                caption_px,
                theme,
            );
            y += action_h + section_gap;
        }
    }

    // ── 5. Subtle divider before open-surfaces list ──────────────────────────────────────────
    if y + 1.0 < max_y && cw >= 16.0 {
        if let Some(div) = clip_to_bounds([content_x, y, cw, 1.0], bounds) {
            dl.rects.push(UiRect {
                rect: div,
                fill: theme.border_subtle.with_alpha(0.55).0,
                border: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                corners: 0,
                z: 0.08,
            });
        }
        y += 1.0 + section_gap;
    }

    // ── 6. Scrollable open Stage content / surfaces list (+ optional HIDDEN terminals list) ──
    if y + caption_h + 16.0 <= max_y && cw >= 24.0 {
        let list_pad = 4.0_f32;
        let open_row_h = 28.0_f32;
        let hidden_row_h = 24.0_f32;
        let row_gap = 4.0_f32;
        let open_header_h = caption_h + 4.0;
        let hidden_chrome_h = 6.0 + 1.0 + 6.0 + caption_h + 4.0;
        let min_open_box = list_pad * 2.0 + open_row_h;
        let min_hidden_box = list_pad * 2.0 + hidden_row_h;
        let total_avail = (max_y - y).max(0.0);

        let (open_list_h, hidden_list_h) = if !model.hidden_terminals.is_empty()
            && total_avail >= open_header_h + min_open_box + hidden_chrome_h + min_hidden_box
        {
            let boxes_budget = (total_avail - open_header_h - hidden_chrome_h).max(0.0);
            let open_count = model.surfaces.len().max(1) as f32;
            let hidden_count = model.hidden_terminals.len() as f32;
            let desired_open =
                open_count * open_row_h + (open_count - 1.0).max(0.0) * row_gap + list_pad * 2.0;
            let desired_hidden = hidden_count * hidden_row_h
                + (hidden_count - 1.0).max(0.0) * row_gap
                + list_pad * 2.0;
            let max_hidden = (boxes_budget - min_open_box).max(min_hidden_box);
            // The groups take what the other windows leave when both fit.
            let hidden_h = if desired_open + desired_hidden <= boxes_budget {
                (boxes_budget - desired_open.max(min_open_box)).clamp(min_hidden_box, max_hidden)
            } else {
                let share = (boxes_budget * 0.62).max(min_hidden_box);
                let spare_after_open =
                    (boxes_budget - desired_open.max(min_open_box)).max(min_hidden_box);
                desired_hidden
                    .min(share.max(spare_after_open))
                    .clamp(min_hidden_box, max_hidden)
            };
            let open_h = (boxes_budget - hidden_h).max(min_open_box);
            (open_h, hidden_h)
        } else {
            ((total_avail - open_header_h).max(0.0), 0.0)
        };

        let list_header_y = y;
        y += open_header_h;
        let list_rect = [content_x, y, cw, open_list_h];
        y += open_list_h;

        let inner_list_h = (open_list_h - list_pad * 2.0).max(0.0);
        let max_visible = if inner_list_h >= open_row_h {
            ((inner_list_h + row_gap) / (open_row_h + row_gap)).floor() as usize
        } else {
            0
        };
        capacities.open_surfaces = max_visible;
        let total = model.surfaces.len();
        let start = clamp_surface_scroll(model.surface_scroll, total, max_visible);
        let end = (start + max_visible).min(total);

        // Section heading + optional pagination indicator.
        let right_meta = if total == 0 {
            "0".to_owned()
        } else if total > max_visible && max_visible > 0 {
            format!("{}-{}/{}", start + 1, end, total)
        } else {
            format!("{total}")
        };
        let meta_w = approx_text_width(&right_meta, caption_px);
        dl.texts.push(UiText {
            pos: [content_x, list_header_y],
            text: "OTHER WINDOWS".to_owned(),
            color: theme.text_muted.0,
            font_px: caption_px,
            max_width: Some((cw - meta_w - 6.0).max(0.0)),
            z: 0.2,
        });
        if cw > meta_w + 8.0 {
            dl.texts.push(UiText {
                pos: [(content_x + cw - meta_w).max(content_x), list_header_y],
                text: right_meta,
                color: theme.text_muted.0,
                font_px: caption_px,
                max_width: Some(meta_w + 2.0),
                z: 0.2,
            });
        }

        if let Some(lr) = clip_to_bounds(list_rect, bounds) {
            dl.rects.push(UiRect {
                rect: lr,
                fill: theme.bg_panel.with_alpha(0.55).0,
                border: theme.border_subtle.with_alpha(0.6).0,
                border_width: safe_border(1.0, lr),
                radius: safe_radius(theme.radius_sm, lr),
                corners: 0,
                z: 0.06,
            });
            dl.hit_boxes.push(UiHitBox {
                id: "dock:surface_list".to_owned(),
                rect: lr,
            });

            if total == 0 {
                if lr[2] > 16.0 && lr[3] > small_px + 4.0 {
                    dl.texts.push(UiText {
                        pos: [lr[0] + 8.0, lr[1] + 8.0],
                        text: "No other windows".to_owned(),
                        color: theme.text_muted.0,
                        font_px: small_px,
                        max_width: Some((lr[2] - 16.0).max(0.0)),
                        z: 0.2,
                    });
                }
            } else {
                let row_x = lr[0] + list_pad;
                let row_w = (lr[2] - list_pad * 2.0).max(0.0);
                let mut ry = lr[1] + list_pad;

                for entry in &model.surfaces[start..end] {
                    let Some(rr) = clip_to_bounds([row_x, ry, row_w, open_row_h], bounds) else {
                        break;
                    };
                    let armed_progress = if entry.kill_armed_progress.is_finite()
                        && entry.kill_armed_progress > 0.0
                    {
                        entry.kill_armed_progress.clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let (rfill, rborder, bw) = if armed_progress > 0.0 {
                        ([0.95, 0.25, 0.12, 0.28], [0.98, 0.48, 0.14, 1.0], 1.75)
                    } else if entry.urgent {
                        (
                            theme.border_urgent.with_alpha(0.24).0,
                            theme.border_urgent.0,
                            1.5,
                        )
                    } else if entry.focused {
                        (theme.bg_selected.0, theme.border_focused.0, 1.5)
                    } else if entry.on_active_workspace {
                        (
                            theme.bg_raised.with_alpha(0.75).0,
                            theme.border_subtle.0,
                            1.0,
                        )
                    } else {
                        (
                            theme.bg_panel.with_alpha(0.8).0,
                            theme.border_subtle.with_alpha(0.55).0,
                            1.0,
                        )
                    };
                    dl.rects.push(UiRect {
                        rect: rr,
                        fill: rfill,
                        border: rborder,
                        border_width: safe_border(bw, rr),
                        radius: safe_radius(theme.radius_sm, rr),
                        corners: 0,
                        z: 0.1,
                    });
                    // Depleting hazard progress bar along bottom edge when kill-armed.
                    if armed_progress > 0.0 && rr[2] > 6.0 && rr[3] > 6.0 {
                        let bar_w = ((rr[2] - 4.0) * armed_progress).max(2.0);
                        if let Some(bar_r) =
                            clip_to_bounds([rr[0] + 2.0, rr[1] + rr[3] - 3.0, bar_w, 2.5], bounds)
                        {
                            dl.rects.push(UiRect {
                                rect: bar_r,
                                fill: [1.0, 0.72, 0.12, 0.95],
                                border: [0.0; 4],
                                border_width: 0.0,
                                radius: safe_radius(1.0, bar_r),
                                corners: 0,
                                z: 0.18,
                            });
                        }
                    }
                    // Row click target (focus/jump); close button is pushed after so it wins hit_test.
                    dl.hit_boxes.push(UiHitBox {
                        id: format!("dock:win:{}", entry.window_id),
                        rect: rr,
                    });

                    // Focused/urgent/armed left accent strip.
                    if (armed_progress > 0.0 || entry.focused || entry.urgent)
                        && rr[2] > 12.0
                        && rr[3] > 8.0
                    {
                        let strip = [rr[0] + 2.5, rr[1] + 4.0, 2.5, (rr[3] - 8.0).max(2.0)];
                        if let Some(sr) = clip_to_bounds(strip, bounds) {
                            dl.rects.push(UiRect {
                                rect: sr,
                                fill: if armed_progress > 0.0 {
                                    [1.0, 0.72, 0.12, 1.0]
                                } else if entry.urgent {
                                    theme.border_urgent.0
                                } else {
                                    theme.accent.0
                                },
                                border: [0.0; 4],
                                border_width: 0.0,
                                radius: safe_radius(1.25, sr),
                                corners: 0,
                                z: 0.15,
                            });
                        }
                    }

                    let mut left_cursor = rr[0]
                        + if armed_progress > 0.0 || entry.focused || entry.urgent {
                            8.0
                        } else {
                            5.0
                        };
                    let mut right_cursor = rr[0] + rr[2] - 4.0;

                    // Compact close button on right side of row.
                    let close_sz = (rr[3] - 10.0).clamp(12.0, 18.0);
                    if right_cursor - close_sz > left_cursor + 24.0 {
                        let cx = right_cursor - close_sz;
                        let cy = rr[1] + (rr[3] - close_sz) * 0.5;
                        if let Some(cr) = clip_to_bounds([cx, cy, close_sz, close_sz], bounds) {
                            dl.rects.push(UiRect {
                                rect: cr,
                                fill: theme.bg_panel.with_alpha(0.75).0,
                                border: theme.border_subtle.with_alpha(0.75).0,
                                border_width: safe_border(1.0, cr),
                                radius: safe_radius(3.0, cr),
                                corners: 0,
                                z: 0.16,
                            });
                            let gpx = (cr[3] * 0.72).clamp(8.0, small_px);
                            let gx = cr[0] + ((cr[2] - gpx * 0.6).max(0.0) * 0.5);
                            dl.texts.push(UiText {
                                pos: [gx, text_y_centered(cr, gpx)],
                                text: "×".to_owned(),
                                color: if entry.focused {
                                    theme.text_primary.0
                                } else {
                                    theme.text_muted.0
                                },
                                font_px: gpx,
                                max_width: Some(cr[2]),
                                z: 0.25,
                            });
                            dl.hit_boxes.push(UiHitBox {
                                id: format!("dock:close:{}", entry.window_id),
                                rect: cr,
                            });
                        }
                        right_cursor = cx - 4.0;
                    }

                    // Optional live agent/status pill right before close button.
                    if let Some((badge_label, badge_color)) = entry
                        .status_badge
                        .as_ref()
                        .filter(|(l, _)| !l.trim().is_empty())
                    {
                        let bw_pill = (approx_text_width(badge_label.trim(), caption_px) + 8.0)
                            .clamp(22.0, 56.0);
                        if right_cursor - bw_pill > left_cursor + 40.0 {
                            let bx = right_cursor - bw_pill;
                            let bh = (rr[3] - 10.0).max(12.0);
                            let by = rr[1] + (rr[3] - bh) * 0.5;
                            if let Some(br) = clip_to_bounds([bx, by, bw_pill, bh], bounds) {
                                let c = clean_color(*badge_color);
                                dl.rects.push(UiRect {
                                    rect: br,
                                    fill: [c[0], c[1], c[2], 0.22],
                                    border: [c[0], c[1], c[2], 0.85],
                                    border_width: safe_border(1.0, br),
                                    radius: safe_radius(3.0, br),
                                    corners: 0,
                                    z: 0.15,
                                });
                                dl.texts.push(UiText {
                                    pos: [br[0] + 4.0, text_y_centered(br, caption_px)],
                                    text: badge_label.trim().to_owned(),
                                    color: [c[0], c[1], c[2], 1.0],
                                    font_px: caption_px,
                                    max_width: Some((br[2] - 8.0).max(0.0)),
                                    z: 0.22,
                                });
                            }
                            right_cursor = bx - 4.0;
                        }
                    } else if !entry.on_active_workspace && !entry.workspace_name.is_empty() {
                        // Show subtle workspace badge for surfaces on another workspace.
                        let ws_tag = format!("@{}", entry.workspace_name);
                        let tw = (approx_text_width(&ws_tag, caption_px) + 8.0).clamp(20.0, 52.0);
                        if right_cursor - tw > left_cursor + 44.0 {
                            let bx = right_cursor - tw;
                            let bh = (rr[3] - 10.0).max(12.0);
                            let by = rr[1] + (rr[3] - bh) * 0.5;
                            if let Some(br) = clip_to_bounds([bx, by, tw, bh], bounds) {
                                dl.rects.push(UiRect {
                                    rect: br,
                                    fill: theme.bg_bar.0,
                                    border: theme.border_subtle.with_alpha(0.6).0,
                                    border_width: safe_border(1.0, br),
                                    radius: safe_radius(3.0, br),
                                    corners: 0,
                                    z: 0.15,
                                });
                                dl.texts.push(UiText {
                                    pos: [br[0] + 4.0, text_y_centered(br, caption_px)],
                                    text: ws_tag,
                                    color: theme.text_muted.0,
                                    font_px: caption_px,
                                    max_width: Some((br[2] - 8.0).max(0.0)),
                                    z: 0.22,
                                });
                            }
                            right_cursor = bx - 4.0;
                        }
                    }

                    // Compact surface kind badge (TERM / REPO / APP / RING / STRM).
                    if !entry.kind_badge.is_empty() && right_cursor - left_cursor > 68.0 {
                        let kw = (approx_text_width(&entry.kind_badge, caption_px) + 8.0)
                            .clamp(24.0, 44.0);
                        let kh = (rr[3] - 10.0).max(12.0);
                        let ky = rr[1] + (rr[3] - kh) * 0.5;
                        if let Some(kr) = clip_to_bounds([left_cursor, ky, kw, kh], bounds) {
                            dl.rects.push(UiRect {
                                rect: kr,
                                fill: if entry.focused {
                                    theme.bg_panel.with_alpha(0.8).0
                                } else {
                                    theme.bg_bar.0
                                },
                                border: if entry.focused {
                                    theme.accent.with_alpha(0.65).0
                                } else {
                                    theme.border_subtle.with_alpha(0.65).0
                                },
                                border_width: safe_border(1.0, kr),
                                radius: safe_radius(3.0, kr),
                                corners: 0,
                                z: 0.15,
                            });
                            let est_w = approx_text_width(&entry.kind_badge, caption_px);
                            let kx = kr[0] + ((kr[2] - est_w).max(0.0) * 0.5).min(4.0);
                            dl.texts.push(UiText {
                                pos: [kx, text_y_centered(kr, caption_px)],
                                text: entry.kind_badge.clone(),
                                color: if entry.focused {
                                    theme.accent.0
                                } else {
                                    theme.text_muted.0
                                },
                                font_px: caption_px,
                                max_width: Some((kr[2] - 4.0).max(0.0)),
                                z: 0.22,
                            });
                        }
                        left_cursor += kw + 5.0;
                    }

                    // Surface title (with optional floating/tab prefix when space is tight).
                    let title_w = (right_cursor - left_cursor).max(0.0);
                    if title_w > 6.0 {
                        let base_title = if entry.title.trim().is_empty() {
                            format!("Window #{}", entry.window_id)
                        } else {
                            entry.title.clone()
                        };
                        let display_title = if entry.floating {
                            format!("[F] {base_title}")
                        } else if entry.inactive_tab {
                            format!("[T] {base_title}")
                        } else {
                            base_title
                        };
                        dl.texts.push(UiText {
                            pos: [left_cursor, text_y_centered(rr, small_px)],
                            text: display_title,
                            color: if entry.focused || armed_progress > 0.0 {
                                theme.text_primary.0
                            } else if entry.on_active_workspace {
                                theme.text_primary.with_alpha(0.84).0
                            } else {
                                theme.text_muted.0
                            },
                            font_px: small_px,
                            max_width: Some(title_w),
                            z: 0.22,
                        });
                    }

                    ry += open_row_h + row_gap;
                }
            }
        }

        // ── 6b. Optional HIDDEN detached `g3d-termd` terminals section ────────────────────────
        if hidden_list_h >= min_hidden_box && !model.hidden_terminals.is_empty() {
            y += 6.0;
            if let Some(div) = clip_to_bounds([content_x, y, cw, 1.0], bounds) {
                dl.rects.push(UiRect {
                    rect: div,
                    fill: theme.border_subtle.with_alpha(0.55).0,
                    border: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    corners: 0,
                    z: 0.08,
                });
            }
            y += 7.0;

            let hidden_header_y = y;
            y += caption_h + 4.0;
            let hidden_rect = [content_x, y, cw, hidden_list_h];

            let inner_hidden_h = (hidden_list_h - list_pad * 2.0).max(0.0);
            let max_hidden_visible = if inner_hidden_h >= hidden_row_h {
                ((inner_hidden_h + row_gap) / (hidden_row_h + row_gap)).floor() as usize
            } else {
                0
            };
            capacities.hidden_terminals = max_hidden_visible;
            let total_hidden = model.hidden_terminals.len();
            let h_start =
                clamp_surface_scroll(model.hidden_scroll, total_hidden, max_hidden_visible);
            let h_end = (h_start + max_hidden_visible).min(total_hidden);

            let hidden_meta = if total_hidden > max_hidden_visible && max_hidden_visible > 0 {
                format!("{}-{}/{}", h_start + 1, h_end, total_hidden)
            } else {
                format!("{total_hidden}")
            };
            let h_meta_w = approx_text_width(&hidden_meta, caption_px);
            dl.texts.push(UiText {
                pos: [content_x, hidden_header_y],
                text: "GROUPS".to_owned(),
                color: theme.text_muted.0,
                font_px: caption_px,
                max_width: Some((cw - h_meta_w - 6.0).max(0.0)),
                z: 0.2,
            });
            if cw > h_meta_w + 8.0 {
                dl.texts.push(UiText {
                    pos: [(content_x + cw - h_meta_w).max(content_x), hidden_header_y],
                    text: hidden_meta,
                    color: theme.text_muted.0,
                    font_px: caption_px,
                    max_width: Some(h_meta_w + 2.0),
                    z: 0.2,
                });
            }

            if let Some(hlr) = clip_to_bounds(hidden_rect, bounds) {
                dl.rects.push(UiRect {
                    rect: hlr,
                    fill: theme.bg_panel.with_alpha(0.45).0,
                    border: theme.border_subtle.with_alpha(0.55).0,
                    border_width: safe_border(1.0, hlr),
                    radius: safe_radius(theme.radius_sm, hlr),
                    corners: 0,
                    z: 0.06,
                });
                dl.hit_boxes.push(UiHitBox {
                    id: "dock:hidden_list".to_owned(),
                    rect: hlr,
                });

                let row_x = hlr[0] + list_pad;
                let row_w = (hlr[2] - list_pad * 2.0).max(0.0);
                let mut ry = hlr[1] + list_pad;

                for entry in &model.hidden_terminals[h_start..h_end] {
                    let Some(rr) = clip_to_bounds([row_x, ry, row_w, hidden_row_h], bounds) else {
                        break;
                    };
                    let armed_progress = if entry.kill_armed_progress.is_finite()
                        && entry.kill_armed_progress > 0.0
                    {
                        entry.kill_armed_progress.clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let header = entry.group.is_some();
                    let (rfill, rborder, bw) = if armed_progress > 0.0 {
                        ([0.95, 0.22, 0.12, 0.30], [0.98, 0.48, 0.14, 1.0], 1.75)
                    } else if header {
                        (
                            theme.bg_bar.with_alpha(0.95).0,
                            theme.accent.with_alpha(0.45).0,
                            1.0,
                        )
                    } else {
                        (
                            theme.bg_panel.with_alpha(0.75).0,
                            theme.border_subtle.with_alpha(0.55).0,
                            1.0,
                        )
                    };
                    dl.rects.push(UiRect {
                        rect: rr,
                        fill: rfill,
                        border: rborder,
                        border_width: safe_border(bw, rr),
                        radius: safe_radius(theme.radius_sm, rr),
                        corners: 0,
                        z: 0.1,
                    });
                    if armed_progress > 0.0 && rr[2] > 6.0 && rr[3] > 6.0 {
                        let bar_w = ((rr[2] - 4.0) * armed_progress).max(2.0);
                        if let Some(bar_r) =
                            clip_to_bounds([rr[0] + 2.0, rr[1] + rr[3] - 3.0, bar_w, 2.5], bounds)
                        {
                            dl.rects.push(UiRect {
                                rect: bar_r,
                                fill: [1.0, 0.72, 0.12, 0.95],
                                border: [0.0; 4],
                                border_width: 0.0,
                                radius: safe_radius(1.0, bar_r),
                                corners: 0,
                                z: 0.18,
                            });
                        }
                    }

                    // Row click re-attaches live PTY; kill button pushed after so it wins hit_test.
                    // A header folds its group; its kill button stops the whole group.
                    let (row_hit, kill_hit) = if header {
                        ("dock:group", "dock:stop_group")
                    } else {
                        ("dock:attach", "dock:kill_hidden")
                    };
                    dl.hit_boxes.push(UiHitBox {
                        id: format!("{row_hit}:{}", entry.termd_id),
                        rect: rr,
                    });

                    // Left bar: accent when the terminal has a window, amber when armed.
                    if !header && rr[2] > 12.0 && rr[3] > 8.0 {
                        let strip = [rr[0] + 2.5, rr[1] + 5.0, 2.5, (rr[3] - 10.0).max(2.0)];
                        if let Some(sr) = clip_to_bounds(strip, bounds) {
                            dl.rects.push(UiRect {
                                rect: sr,
                                fill: if armed_progress > 0.0 {
                                    [1.0, 0.72, 0.12, 1.0]
                                } else if entry.open {
                                    theme.accent.0
                                } else {
                                    theme.text_muted.with_alpha(0.45).0
                                },
                                border: [0.0; 4],
                                border_width: 0.0,
                                radius: safe_radius(1.25, sr),
                                corners: 0,
                                z: 0.15,
                            });
                        }
                    }

                    let left_cursor = rr[0] + 8.0;
                    let mut right_cursor = rr[0] + rr[2] - 4.0;

                    // Right-side permanent-kill button (2-step confirm: armed renders hazard `KILL`).
                    let kill_h = (rr[3] - 10.0).clamp(12.0, 18.0);
                    let kill_w = if (armed_progress > 0.0 || header) && rr[2] > 84.0 {
                        34.0
                    } else {
                        kill_h
                    };
                    // A group that isn't running has nothing to stop.
                    let stoppable = !header || entry.open;
                    if stoppable && right_cursor - kill_w > left_cursor + 24.0 {
                        let kx = right_cursor - kill_w;
                        let ky = rr[1] + (rr[3] - kill_h) * 0.5;
                        if let Some(kr) = clip_to_bounds([kx, ky, kill_w, kill_h], bounds) {
                            let (kfill, kborder, ktext_color, klabel, kfont) =
                                if armed_progress > 0.0 {
                                    let lbl = if kr[2] >= 28.0 { "KILL" } else { "!" };
                                    (
                                        [0.92, 0.20, 0.14, 0.92],
                                        [1.0, 0.76, 0.18, 1.0],
                                        theme.text_primary.0,
                                        lbl,
                                        caption_px.min(kr[3] * 0.72).max(8.0),
                                    )
                                } else if header && kr[2] >= 28.0 {
                                    // Stopping a group is bigger than closing one terminal.
                                    (
                                        theme.bg_bar.with_alpha(0.85).0,
                                        [0.98, 0.48, 0.14, 0.55],
                                        theme.text_muted.0,
                                        "stop",
                                        caption_px.min(kr[3] * 0.72).max(8.0),
                                    )
                                } else {
                                    (
                                        theme.bg_bar.with_alpha(0.85).0,
                                        theme.border_subtle.with_alpha(0.75).0,
                                        theme.text_muted.0,
                                        "×",
                                        (kr[3] * 0.72).clamp(8.0, small_px),
                                    )
                                };
                            dl.rects.push(UiRect {
                                rect: kr,
                                fill: kfill,
                                border: kborder,
                                border_width: safe_border(
                                    if armed_progress > 0.0 { 1.25 } else { 1.0 },
                                    kr,
                                ),
                                radius: safe_radius(3.0, kr),
                                corners: 0,
                                z: 0.16,
                            });
                            let est_w = approx_text_width(klabel, kfont);
                            let tx = kr[0] + ((kr[2] - est_w).max(0.0) * 0.5);
                            dl.texts.push(UiText {
                                pos: [tx, text_y_centered(kr, kfont)],
                                text: klabel.to_owned(),
                                color: ktext_color,
                                font_px: kfont,
                                max_width: Some(kr[2]),
                                z: 0.25,
                            });
                            dl.hit_boxes.push(UiHitBox {
                                id: format!("{kill_hit}:{}", entry.termd_id),
                                rect: kr,
                            });
                        }
                        right_cursor = kx - 4.0;
                    }

                    // Optional live agent/status pill right before kill button.
                    let new_badge = entry.new.then(|| ("new".to_owned(), theme.accent.0));
                    if let Some((badge_label, badge_color)) = entry
                        .status_badge
                        .as_ref()
                        .or(new_badge.as_ref())
                        .filter(|(l, _)| !l.trim().is_empty())
                    {
                        let bw_pill = (approx_text_width(badge_label.trim(), caption_px) + 8.0)
                            .clamp(22.0, 52.0);
                        if right_cursor - bw_pill > left_cursor + 36.0 {
                            let bx = right_cursor - bw_pill;
                            let bh = (rr[3] - 12.0).max(12.0);
                            let by = rr[1] + (rr[3] - bh) * 0.5;
                            if let Some(br) = clip_to_bounds([bx, by, bw_pill, bh], bounds) {
                                let c = clean_color(*badge_color);
                                dl.rects.push(UiRect {
                                    rect: br,
                                    fill: [c[0], c[1], c[2], 0.22],
                                    border: [c[0], c[1], c[2], 0.85],
                                    border_width: safe_border(1.0, br),
                                    radius: safe_radius(3.0, br),
                                    corners: 0,
                                    z: 0.15,
                                });
                                dl.texts.push(UiText {
                                    pos: [br[0] + 4.0, text_y_centered(br, caption_px)],
                                    text: badge_label.trim().to_owned(),
                                    color: [c[0], c[1], c[2], 1.0],
                                    font_px: caption_px,
                                    max_width: Some((br[2] - 8.0).max(0.0)),
                                    z: 0.22,
                                });
                            }
                            right_cursor = bx - 4.0;
                        }
                    }

                    // Title + optional muted CWD subtitle stacked cleanly inside row.
                    let title_w = (right_cursor - left_cursor).max(0.0);
                    if title_w > 6.0 {
                        let title_text = if let Some(folded) = entry.group {
                            let mark = if folded { "+" } else { "-" };
                            format!("{mark} {}  ({})", entry.title, entry.subtitle.trim())
                        } else if entry.title.trim().is_empty() {
                            entry.termd_id.clone()
                        } else {
                            entry.title.clone()
                        };
                        // One line: the title, and the short cwd at the right when it fits.
                        let sub = if header { "" } else { entry.subtitle.trim() };
                        let sub_w = approx_text_width(sub, caption_px);
                        let title_w = if !sub.is_empty() && title_w > sub_w + 48.0 {
                            dl.texts.push(UiText {
                                pos: [
                                    left_cursor + title_w - sub_w,
                                    text_y_centered(rr, caption_px),
                                ],
                                text: sub.to_owned(),
                                color: theme.text_muted.with_alpha(0.85).0,
                                font_px: caption_px,
                                max_width: Some(sub_w + 2.0),
                                z: 0.22,
                            });
                            title_w - sub_w - 8.0
                        } else {
                            title_w
                        };
                        let title_color = if armed_progress > 0.0 || header || entry.open {
                            theme.text_primary.0
                        } else {
                            theme.text_primary.with_alpha(0.76).0
                        };
                        dl.texts.push(UiText {
                            pos: [left_cursor, text_y_centered(rr, small_px)],
                            text: title_text,
                            color: title_color,
                            font_px: small_px,
                            max_width: Some(title_w),
                            z: 0.22,
                        });
                    }

                    ry += hidden_row_h + row_gap;
                }
            }
        }
    }

    // ── 7. Footer bar (focused title summary) ────────────────────────────────────────────────
    if footer_h > 0.0 && cw >= 24.0 {
        let fy = (h - pad_y - footer_h).max(0.0);
        if let Some(fr) = clip_to_bounds([content_x, fy, cw, footer_h], bounds) {
            dl.rects.push(UiRect {
                rect: fr,
                fill: theme.bg_panel.0,
                border: theme.border_subtle.with_alpha(0.65).0,
                border_width: safe_border(1.0, fr),
                radius: safe_radius(theme.radius_sm, fr),
                corners: 0,
                z: 0.08,
            });
            let footer_text = if !model.focused_title.trim().is_empty() {
                model.focused_title.trim().to_owned()
            } else {
                format!("{} open", model.window_count)
            };
            if fr[2] > 10.0 {
                dl.texts.push(UiText {
                    pos: [fr[0] + 6.0, text_y_centered(fr, caption_px)],
                    text: footer_text,
                    color: theme.text_muted.0,
                    font_px: caption_px,
                    max_width: Some((fr[2] - 12.0).max(0.0)),
                    z: 0.2,
                });
            }
        }
    }

    // ── 8. Inner resize edge visual indicator + top-priority hit box ─────────────────────────
    if resize_w > 0.0 {
        let (edge_x, line_x) = match model.side {
            DockSide::Left => (w - resize_w, (w - 2.0).max(0.0)),
            DockSide::Right => (0.0, 0.0),
        };
        if let Some(line_rect) = clip_to_bounds([line_x, 0.0, 2.0_f32.min(w), h], bounds) {
            dl.rects.push(UiRect {
                rect: line_rect,
                fill: if model.resizing {
                    theme.accent.0
                } else {
                    theme.border_subtle.with_alpha(0.75).0
                },
                border: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                corners: 0,
                z: 0.3,
            });
        }
        if let Some(edge_rect) = clip_to_bounds([edge_x, 0.0, resize_w, h], bounds) {
            dl.hit_boxes.push(UiHitBox {
                id: "dock:resize_edge".to_owned(),
                rect: edge_rect,
            });
        }
    }

    (dl, capacities)
}

/// Build the compact vertically centered edge pull-tab shown when the dock sidebar is collapsed.
#[must_use]
pub fn build_dock_collapsed_tab(
    side: DockSide,
    has_notice: bool,
    size: (f32, f32),
    theme: &ThemeTokens,
) -> UiDrawList {
    let w = clean_non_neg(size.0);
    let h = clean_non_neg(size.1);
    let bounds = (w, h);
    let mut dl = UiDrawList::new(w, h);
    let Some(rect) = clip_to_bounds([0.0, 0.0, w, h], bounds) else {
        return dl;
    };

    // Round only the inner corners so the outer edge sits flush against the screen border.
    // Corner mask: 1=BL, 2=BR, 4=TR, 8=TL.
    let corners = match side {
        DockSide::Left => 2 | 4,
        DockSide::Right => 1 | 8,
    };
    let border = if has_notice {
        theme.border_urgent.0
    } else {
        theme.border_focused.0
    };
    dl.rects.push(UiRect {
        rect,
        fill: theme.bg_bar.0,
        border,
        border_width: safe_border(1.5, rect),
        radius: safe_radius(theme.radius_md, rect),
        corners,
        z: 0.0,
    });

    let font_px = clean_non_neg(theme.font_px).clamp(9.0, 20.0);
    let glyph = match side {
        DockSide::Left => ">",
        DockSide::Right => "<",
    };
    if rect[2] > 6.0 && rect[3] > font_px {
        let est_w = approx_text_width(glyph, font_px);
        let tx = rect[0] + ((rect[2] - est_w).max(0.0) * 0.5);
        dl.texts.push(UiText {
            pos: [tx, text_y_centered(rect, font_px)],
            text: glyph.to_owned(),
            color: if has_notice {
                theme.border_urgent.0
            } else {
                theme.accent.0
            },
            font_px,
            max_width: Some(rect[2]),
            z: 0.2,
        });
    }

    dl.hit_boxes.push(UiHitBox {
        id: "dock:toggle_collapse".to_owned(),
        rect,
    });

    dl
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_wire::validate_draw_list;

    fn center_of(rect: [f32; 4]) -> (f32, f32) {
        (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5)
    }

    fn sample_model(side: DockSide) -> DockSidebarModel {
        DockSidebarModel {
            side,
            output_name: "DP-1".into(),
            workspaces: vec![
                (1, "main".into(), true, false),
                (2, "code".into(), false, false),
                (3, "alert".into(), false, true),
            ],
            focused_title: "shell — glyph3d-rs".into(),
            projection_label: "Ortho 2D".into(),
            overview: false,
            fit_all_overview: false,
            minimap_visible: true,
            settings_open: false,
            window_count: 4,
            notice: Some(("SHD ERR".into(), [0.96, 0.34, 0.28, 1.0])),
            surfaces: vec![
                DockSurfaceEntry {
                    window_id: 10,
                    workspace_id: 1,
                    workspace_name: "main".into(),
                    on_active_workspace: true,
                    title: "shell".into(),
                    kind_badge: "TERM".into(),
                    focused: true,
                    urgent: false,
                    floating: false,
                    inactive_tab: false,
                    status_badge: Some(("RUN".into(), [0.2, 0.8, 0.5, 1.0])),
                    kill_armed_progress: 0.0,
                },
                DockSurfaceEntry {
                    window_id: 11,
                    workspace_id: 1,
                    workspace_name: "main".into(),
                    on_active_workspace: true,
                    title: "glyph3d-rs".into(),
                    kind_badge: "REPO".into(),
                    focused: false,
                    urgent: false,
                    floating: false,
                    inactive_tab: true,
                    status_badge: None,
                    kill_armed_progress: 0.0,
                },
                DockSurfaceEntry {
                    window_id: 12,
                    workspace_id: 2,
                    workspace_name: "code".into(),
                    on_active_workspace: false,
                    title: "firefox".into(),
                    kind_badge: "APP".into(),
                    focused: false,
                    urgent: true,
                    floating: true,
                    inactive_tab: false,
                    status_badge: None,
                    kill_armed_progress: 0.0,
                },
            ],
            surface_scroll: 0,
            hidden_terminals: Vec::new(),
            hidden_scroll: 0,
            moving: false,
            resizing: false,
        }
    }

    #[test]
    fn dock_sidebar_left_and_right_pass_validation_and_expose_all_hit_boxes() {
        let theme = ThemeTokens::dark();
        for side in [DockSide::Left, DockSide::Right] {
            let model = sample_model(side);
            let dl = build_dock_sidebar(&model, (240.0, 900.0), &theme);
            validate_draw_list(&dl).expect("dock draw list valid");

            let expected_ids = [
                "dock:drag_move",
                "dock:flip_side",
                "dock:toggle_collapse",
                "ws:1",
                "ws:2",
                "ws:3",
                "toggle_projection",
                "toggle_overview",
                "dock:toggle_fit_all",
                "dock:toggle_minimap",
                "dock:toggle_settings",
                "dock:spawn_terminal",
                "dock:spawn_repo",
                "dock:toggle_palette",
                "dock:surface_list",
                "dock:win:10",
                "dock:close:10",
                "dock:win:11",
                "dock:close:11",
                "dock:win:12",
                "dock:close:12",
                "dock:resize_edge",
            ];
            for id in expected_ids {
                let hb = dl
                    .hit_boxes
                    .iter()
                    .find(|h| h.id == id)
                    .unwrap_or_else(|| panic!("missing hit box {id} for {side:?}"));
                let (cx, cy) = center_of(hb.rect);
                if id != "dock:drag_move"
                    && id != "dock:surface_list"
                    && !id.starts_with("dock:win:")
                {
                    assert_eq!(
                        dl.hit_test(cx, cy),
                        Some(id),
                        "button {id} shadowed on {side:?}"
                    );
                }
            }

            // Clicking left side of a surface row hits `dock:win:10`, while close button hits `dock:close:10`.
            let row = dl.hit_boxes.iter().find(|h| h.id == "dock:win:10").unwrap();
            assert_eq!(
                dl.hit_test(row.rect[0] + 12.0, row.rect[1] + row.rect[3] * 0.5),
                Some("dock:win:10")
            );
            let close = dl
                .hit_boxes
                .iter()
                .find(|h| h.id == "dock:close:10")
                .unwrap();
            let (ccx, ccy) = center_of(close.rect);
            assert_eq!(dl.hit_test(ccx, ccy), Some("dock:close:10"));

            // Resize edge sits on the inner edge of the dock.
            let edge = dl
                .hit_boxes
                .iter()
                .find(|h| h.id == "dock:resize_edge")
                .unwrap();
            match side {
                DockSide::Left => {
                    assert!((edge.rect[0] + edge.rect[2] - 240.0).abs() < 1e-3);
                }
                DockSide::Right => {
                    assert!(edge.rect[0].abs() < 1e-3);
                }
            }
        }
    }

    #[test]
    fn dock_sidebar_scroll_slicing_keeps_visible_window_in_bounds() {
        let theme = ThemeTokens::dark();
        let mut model = sample_model(DockSide::Left);
        model.notice = None;
        model.surfaces = (0..25)
            .map(|i| DockSurfaceEntry {
                window_id: 100 + i,
                workspace_id: 1,
                workspace_name: "main".into(),
                on_active_workspace: true,
                title: format!("Terminal {i}"),
                kind_badge: "TERM".into(),
                focused: i == 20,
                urgent: false,
                floating: false,
                inactive_tab: false,
                status_badge: None,
                kill_armed_progress: 0.0,
            })
            .collect();
        model.surface_scroll = 999; // Overshoot must clamp cleanly to final page.

        let dl = build_dock_sidebar(&model, (240.0, 520.0), &theme);
        validate_draw_list(&dl).expect("scrolled dock valid");

        // Final surface (window 124) must be visible, and total visible rows < 25.
        let win_hits: Vec<&str> = dl
            .hit_boxes
            .iter()
            .filter(|h| h.id.starts_with("dock:win:"))
            .map(|h| h.id.as_str())
            .collect();
        assert!(!win_hits.is_empty() && win_hits.len() < 25);
        assert_eq!(win_hits.last().copied(), Some("dock:win:124"));
    }

    #[test]
    fn collapsed_tab_passes_validation_and_rounds_inner_corners() {
        let theme = ThemeTokens::dark();
        for (side, expected_corners, expected_glyph) in
            [(DockSide::Left, 2 | 4, ">"), (DockSide::Right, 1 | 8, "<")]
        {
            let dl = build_dock_collapsed_tab(side, false, DOCK_COLLAPSED_TAB_SIZE, &theme);
            validate_draw_list(&dl).expect("collapsed tab valid");
            assert_eq!(dl.rects[0].corners, expected_corners);
            assert!(dl.texts.iter().any(|t| t.text == expected_glyph));
            assert_eq!(dl.hit_test(11.0, 28.0), Some("dock:toggle_collapse"));

            let urgent = build_dock_collapsed_tab(side, true, DOCK_COLLAPSED_TAB_SIZE, &theme);
            validate_draw_list(&urgent).expect("urgent collapsed tab valid");
            assert_eq!(urgent.rects[0].border, theme.border_urgent.0);
        }
    }

    #[test]
    fn degenerate_dock_sizes_never_produce_invalid_draw_lists() {
        let theme = ThemeTokens::dark();
        let model = sample_model(DockSide::Left);
        for (w, h) in [
            (0.0, 0.0),
            (1.0, 1.0),
            (40.0, 40.0),
            (180.0, 200.0),
            (480.0, 1200.0),
            (f32::NAN, 600.0),
            (-10.0, 400.0),
        ] {
            let dl = build_dock_sidebar(&model, (w, h), &theme);
            validate_draw_list(&dl).unwrap_or_else(|e| panic!("failed at ({w}, {h}): {e}"));
            let tab = build_dock_collapsed_tab(DockSide::Right, false, (w, h), &theme);
            validate_draw_list(&tab).unwrap_or_else(|e| panic!("tab failed at ({w}, {h}): {e}"));
        }
    }

    #[test]
    fn dock_side_helpers_round_trip() {
        assert_eq!(DockSide::Left.flipped(), DockSide::Right);
        assert_eq!(DockSide::Right.flipped(), DockSide::Left);
        assert_eq!(DockSide::parse("left"), Some(DockSide::Left));
        assert_eq!(DockSide::parse("RIGHT"), Some(DockSide::Right));
        assert_eq!(DockSide::parse("top"), None);
        assert_eq!(DockSide::Left.as_str(), "left");
        assert_eq!(DockSide::Right.as_str(), "right");
    }

    #[test]
    fn dock_sidebar_states_reflect_minimap_off_settings_open_moving_resizing_and_empty_surfaces() {
        let theme = ThemeTokens::dark();
        let mut model = sample_model(DockSide::Right);
        model.minimap_visible = false;
        model.settings_open = true;
        model.moving = true;
        model.resizing = true;
        model.surfaces.clear();
        model.window_count = 0;

        let dl = build_dock_sidebar(&model, (180.0, 720.0), &theme);
        validate_draw_list(&dl).expect("all visual state toggles valid");
        assert!(dl.texts.iter().any(|t| t.text == "Map Off"));
        assert!(dl.texts.iter().any(|t| t.text == "Settings"));
        assert!(dl.texts.iter().any(|t| t.text == "MOVE L / R"));
        assert!(dl.texts.iter().any(|t| t.text == "No other windows"));
        assert!(dl.rects.iter().any(|r| r.fill == theme.accent.0));
    }

    #[test]
    fn single_char_workspace_pill_centers_text_and_reports_exact_surface_capacity() {
        let theme = ThemeTokens::dark();
        let mut model = sample_model(DockSide::Left);
        model.notice = None;
        model.workspaces = vec![(1, "1".into(), true, false), (2, "2".into(), false, false)];
        model.surfaces = (0..15)
            .map(|i| DockSurfaceEntry {
                window_id: 200 + i,
                workspace_id: 1,
                workspace_name: "1".into(),
                on_active_workspace: true,
                title: format!("win-{i}"),
                kind_badge: "TERM".into(),
                ..DockSurfaceEntry::default()
            })
            .collect();

        let (dl, capacity) = build_dock_sidebar_with_capacity(&model, (240.0, 560.0), &theme);
        validate_draw_list(&dl).expect("valid dock");
        let rendered_rows = dl
            .hit_boxes
            .iter()
            .filter(|h| h.id.starts_with("dock:win:"))
            .count();
        assert!(capacity > 0 && capacity < 15);
        assert_eq!(rendered_rows, capacity);

        // Single-char workspace pill label `"1"` is centered horizontally inside its pill.
        let pill = dl.hit_boxes.iter().find(|h| h.id == "ws:1").unwrap();
        let txt = dl.texts.iter().find(|t| t.text == "1").unwrap();
        let pill_center = pill.rect[0] + pill.rect[2] * 0.5;
        let est_w = approx_text_width("1", txt.font_px);
        let text_center = txt.pos[0] + est_w * 0.5;
        assert!(
            (pill_center - text_center).abs() < 1.0,
            "pill center {pill_center} vs text center {text_center}"
        );
    }

    #[test]
    fn dock_hidden_section_and_armed_kill_rows_validate_and_preserve_hit_precedence() {
        let theme = ThemeTokens::dark();
        let mut model = sample_model(DockSide::Left);
        model.notice = None;
        model.surfaces[0].kill_armed_progress = 0.72;
        model.hidden_terminals = (0..6)
            .map(|i| DockHiddenTerminalEntry {
                termd_id: format!("stage-99-{i}"),
                title: format!("worker-{i}"),
                subtitle: format!("~/dev/proj-{i}"),
                status_badge: (i == 0).then(|| ("WAIT".into(), [0.95, 0.75, 0.2, 1.0])),
                kill_armed_progress: if i == 1 { 0.55 } else { 0.0 },
                open: i == 0 || i == 2,
                new: i == 3,
                group: (i == 0).then_some(false),
            })
            .collect();

        for (w, h) in [
            (240.0, 900.0),
            (180.0, 600.0),
            (180.0, 200.0),
            (480.0, 1200.0),
        ] {
            let (dl, _caps) = build_dock_sidebar_with_capacities(&model, (w, h), &theme);
            validate_draw_list(&dl).unwrap_or_else(|e| panic!("hidden dock failed ({w}x{h}): {e}"));
        }

        let (dl, caps) = build_dock_sidebar_with_capacities(&model, (240.0, 900.0), &theme);
        assert!(caps.open_surfaces >= 3);
        assert!(caps.hidden_terminals >= 6);
        assert!(dl.texts.iter().any(|t| t.text == "GROUPS"));
        assert!(dl.hit_boxes.iter().any(|h| h.id == "dock:group:stage-99-0"));
        assert!(dl
            .hit_boxes
            .iter()
            .any(|h| h.id == "dock:stop_group:stage-99-0"));
        // A group that isn't running has nothing to stop.
        let mut stopped = model.clone();
        stopped.hidden_terminals[0].open = false;
        let (quiet, _) = build_dock_sidebar_with_capacities(&stopped, (240.0, 900.0), &theme);
        assert!(!quiet
            .hit_boxes
            .iter()
            .any(|h| h.id.starts_with("dock:stop_group:")));
        assert!(dl.texts.iter().any(|t| t.text == "KILL"));
        assert!(dl.hit_boxes.iter().any(|h| h.id == "dock:hidden_list"));

        // Clicking left side of hidden row hits `dock:attach:<id>`, while kill button wins on right.
        let row = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == "dock:attach:stage-99-1")
            .expect("attach hit box");
        assert_eq!(
            dl.hit_test(row.rect[0] + 14.0, row.rect[1] + row.rect[3] * 0.5),
            Some("dock:attach:stage-99-1")
        );
        let kill_btn = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == "dock:kill_hidden:stage-99-1")
            .expect("kill hidden hit box");
        let (kx, ky) = center_of(kill_btn.rect);
        assert_eq!(dl.hit_test(kx, ky), Some("dock:kill_hidden:stage-99-1"));
    }
}
