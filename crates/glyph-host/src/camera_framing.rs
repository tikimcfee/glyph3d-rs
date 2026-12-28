//! Pure, deterministic camera framing math for Stage's Fit-All / Fit-Most Overview (`Mod+G`)
//! and 3D Perspective landing (`Mod+3` / `Mod+P`).
//!
//! Coordinates match `glyph_wm` and `glyph_compose`: right-handed world (`+X` right, `+Y` up,
//! `+Z` toward viewer), top-left logical screen pixels (`+Y` down).

use glam::Vec3;
use glyph_compose::StageCamera;
use glyph_wm::{CameraProjection, NavigationMode, OutputId, Rect2D, WmState};

use crate::live_config::ComposeConfig;

/// Maximum zoom applied by Fit-All Overview (`0.85` gives clear visual confirmation even with 1–2
/// windows without shrinking them excessively).
pub const FIT_ALL_MAX_ZOOM: f32 = 0.85;

/// Margin fraction reserved around the Fit-All bounding box inside `working_area` (6% per edge).
pub const FIT_ALL_MARGIN_FRAC: f32 = 0.06;

/// Minimum and maximum perspective landing distance in world units.
pub const PERSPECTIVE_MIN_DISTANCE: f32 = 1200.0;
pub const PERSPECTIVE_MAX_DISTANCE: f32 = 8000.0;

/// Maximum perspective distance used by Fit-All in 3D mode (matched to `Alt+scroll` ceiling).
pub const PERSPECTIVE_FIT_ALL_MAX_DISTANCE: f32 = 12_000.0;

/// Axis-aligned 2D bounding box in world XY coordinates (`+X` right, `+Y` up).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldBBox2D {
    pub min_x: f32,
    pub max_x: f32,
    pub min_y: f32,
    pub max_y: f32,
}

impl WorldBBox2D {
    #[must_use]
    pub fn width(&self) -> f32 {
        (self.max_x - self.min_x).max(1.0)
    }

    #[must_use]
    pub fn height(&self) -> f32 {
        (self.max_y - self.min_y).max(1.0)
    }
}

/// Collect the world-space XY bounding box covering every visible window across all workspaces on
/// `output_id` (including off-screen tiled columns and floating windows; excluding inactive tabs).
#[must_use]
pub fn collect_output_window_bbox(wm: &WmState, output_id: OutputId) -> Option<WorldBBox2D> {
    let out = wm.outputs.get(&output_id)?;
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut any = false;

    for &ws_id in &out.workspaces {
        let Some(ws) = wm.workspaces.get(&ws_id) else {
            continue;
        };
        for wid in ws
            .layout
            .windows()
            .into_iter()
            .chain(ws.floating.iter().copied())
        {
            let Some(win) = wm.windows.get(&wid) else {
                continue;
            };
            if !win.visible {
                continue;
            }
            let x0 = win.pose.translation.x;
            let y_top = win.pose.translation.y;
            let x1 = x0 + win.bounds.width.max(1.0);
            let y_bot = y_top - win.bounds.height.max(1.0);
            if !x0.is_finite() || !y_top.is_finite() || !x1.is_finite() || !y_bot.is_finite() {
                continue;
            }
            min_x = min_x.min(x0);
            max_x = max_x.max(x1);
            min_y = min_y.min(y_bot);
            max_y = max_y.max(y_top);
            any = true;
        }
    }

    any.then_some(WorldBBox2D {
        min_x,
        max_x,
        min_y,
        max_y,
    })
}

/// Collect the `view_offset`-invariant world-space XY bounding box covering every visible window
/// across all workspaces on `output_id`.
///
/// Undoing each workspace's horizontal `view_offset` on tiled windows keeps the bounding box
/// invariant when the user slides a single row horizontally, so Fit-All (`Mod+G`) never shifts
/// `camera.target.x` or `zoom` and never causes other rows to appear to move.
#[must_use]
pub fn collect_output_unscrolled_bbox(wm: &WmState, output_id: OutputId) -> Option<WorldBBox2D> {
    let out = wm.outputs.get(&output_id)?;
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut any = false;

    for &ws_id in &out.workspaces {
        let Some(ws) = wm.workspaces.get(&ws_id) else {
            continue;
        };
        for wid in ws.layout.windows() {
            let Some(win) = wm.windows.get(&wid) else {
                continue;
            };
            if !win.visible {
                continue;
            }
            let presented_fs =
                ws.fullscreen_window == Some(wid) && ws.layout.active_window() == Some(wid);
            let x0 = if presented_fs {
                win.pose.translation.x
            } else {
                win.pose.translation.x + ws.view_offset
            };
            let y_top = win.pose.translation.y;
            let x1 = x0 + win.bounds.width.max(1.0);
            let y_bot = y_top - win.bounds.height.max(1.0);
            if !x0.is_finite() || !y_top.is_finite() || !x1.is_finite() || !y_bot.is_finite() {
                continue;
            }
            min_x = min_x.min(x0);
            max_x = max_x.max(x1);
            min_y = min_y.min(y_bot);
            max_y = max_y.max(y_top);
            any = true;
        }
        for &wid in &ws.floating {
            let Some(win) = wm.windows.get(&wid) else {
                continue;
            };
            if !win.visible {
                continue;
            }
            let x0 = win.pose.translation.x;
            let y_top = win.pose.translation.y;
            let x1 = x0 + win.bounds.width.max(1.0);
            let y_bot = y_top - win.bounds.height.max(1.0);
            if !x0.is_finite() || !y_top.is_finite() || !x1.is_finite() || !y_bot.is_finite() {
                continue;
            }
            min_x = min_x.min(x0);
            max_x = max_x.max(x1);
            min_y = min_y.min(y_bot);
            max_y = max_y.max(y_top);
            any = true;
        }
    }

    any.then_some(WorldBBox2D {
        min_x,
        max_x,
        min_y,
        max_y,
    })
}

/// World-space XY center of the focused visible non-floating window on `output_id`, if any.
///
/// Floating windows are intentionally excluded so dragging a floating window never causes the
/// camera to chase the dragged window around in `NavigationMode::CameraPan`.
#[must_use]
fn focused_tiled_world_center(wm: &WmState, output_id: OutputId) -> Option<(f32, f32, f32)> {
    let wid = wm.seat.keyboard_focus?;
    let ws_id = wm.window_workspace.get(&wid)?;
    let ws = wm.workspaces.get(ws_id)?;
    if ws.output != output_id || ws.floating.contains(&wid) {
        return None;
    }
    let win = wm.windows.get(&wid)?;
    if !win.visible {
        return None;
    }
    let cx = win.pose.translation.x + win.bounds.width * 0.5;
    let cy = win.pose.translation.y - win.bounds.height * 0.5;
    let cz = win.pose.translation.z;
    if cx.is_finite() && cy.is_finite() && cz.is_finite() {
        Some((cx, cy, cz))
    } else {
        None
    }
}

/// Clamp `focus` along one axis inside a framed bounding interval `[min_v, max_v]` given
/// half-visible extent `half_vis`:
/// - When the entire interval fits (`span <= 2 * half_vis`), keep 100% of `[min_v, max_v]` inside
///   view while sliding toward `focus` within any available slack.
/// - When larger than the viewport (Fit-Most), clamp `focus` so zero outer margin is wasted.
#[inline]
fn clamp_axis_to_frame(focus: f32, min_v: f32, max_v: f32, half_vis: f32) -> f32 {
    let span = (max_v - min_v).max(1.0);
    let (lo, hi) = if span <= 2.0 * half_vis {
        (max_v - half_vis, min_v + half_vis)
    } else {
        (min_v + half_vis, max_v - half_vis)
    };
    if lo <= hi {
        focus.clamp(lo, hi)
    } else {
        (min_v + max_v) * 0.5
    }
}

/// Effective viewport rectangle, falling back to full `logical_size` when `rect` is degenerate.
#[inline]
fn effective_rect(rect: Rect2D, logical_size: (f32, f32)) -> Rect2D {
    if rect.width > 1.0 && rect.height > 1.0 {
        rect
    } else {
        Rect2D::new(0.0, 0.0, logical_size.0.max(1.0), logical_size.1.max(1.0))
    }
}

/// World-space center of `output_id`'s active workspace strip viewport using laid-out `layout_area`
/// (pinned in Overview / 3D Perspective so toggling overlays never shifts world anchors).
#[inline]
fn active_workspace_world_center(wm: &WmState, output_id: OutputId, la: Rect2D) -> Vec3 {
    let anchor = wm.active_output_anchor(output_id).unwrap_or(Vec3::ZERO);
    Vec3::new(
        anchor.x + la.x + la.width * 0.5,
        anchor.y - la.y - la.height * 0.5,
        anchor.z,
    )
}

/// World units subtended by one logical screen pixel at perspective `distance`.
#[inline]
fn world_per_px(distance: f32, half_tan: f32, vp_h: f32) -> f32 {
    (2.0 * distance.max(10.0) * half_tan) / vp_h.max(1.0)
}

/// Horizontal world-space target shift so a 3D perspective focus point projects to the center of
/// live `working_area` (clearing a left/right dock without altering camera distance or zoom).
#[inline]
fn perspective_dock_shift_x(
    wa: Rect2D,
    vp_w: f32,
    vp_h: f32,
    distance: f32,
    half_tan: f32,
    yaw: f32,
) -> f32 {
    let wa_cx = wa.x + wa.width * 0.5;
    let vp_cx = vp_w * 0.5;
    (wa_cx - vp_cx) * world_per_px(distance, half_tan, vp_h) / yaw.cos().abs().max(0.3)
}

/// Maximum distance returned by [`perspective_ortho_equivalent_distance`] (stays safely inside
/// `StageCamera::default().far = 20_000.0` so even unscaled 4K Fit-All unwinds with 0-pixel error).
const PERSPECTIVE_ORTHO_EQUIV_MAX_DISTANCE: f32 = 18_000.0;

/// Distance at which a straight-on perspective camera (`yaw = 0`, `pitch = 0`) frames exactly
/// `logical_h` world units vertically — used to seed the `Ortho -> Perspective` fly-out and to
/// unwind `Perspective -> Ortho` to a pixel-identical 0-pixel handoff at `z = 0`.
#[must_use]
pub fn perspective_ortho_equivalent_distance(logical_h: f32, fov_y: f32) -> f32 {
    let h = logical_h.max(1.0);
    let half_tan = (fov_y.clamp(0.05, 3.0) * 0.5).tan().max(1e-3);
    (h / (2.0 * half_tan)).clamp(150.0, PERSPECTIVE_ORTHO_EQUIV_MAX_DISTANCE)
}

/// Apparent logical-pixels-per-world-unit scale of `camera` on the `z = camera.target.z` plane
/// (`camera.zoom` in Ortho; `logical_h / (2 * distance * tan(fov_y / 2))` in Perspective).
#[cfg(test)]
#[must_use]
pub fn effective_camera_zoom(camera: &StageCamera, logical_h: f32) -> f32 {
    match camera.projection {
        CameraProjection::Ortho => camera.zoom.max(1e-4),
        CameraProjection::Perspective => {
            let half_tan = (camera.fov_y.clamp(0.05, 3.0) * 0.5).tan().max(1e-3);
            logical_h.max(1.0) / (2.0 * camera.distance.max(10.0) * half_tan)
        }
    }
}

/// Smooth 3D floor-grid opacity multiplier in `0.0..=1.0` driven by the live camera's
/// perspective tilt: `0.0` in Ortho and on straight-on Frame 0 (`yaw = 0, pitch = 0`), ramping
/// smoothly via cubic Hermite smoothstep to `1.0` at full 3D landing/orbited tilt and fading
/// cleanly to `0.0` before a `Perspective -> Ortho` handoff completes.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "called by StageApp::floor_grid_alpha_for_output integration hook"
    )
)]
#[must_use]
pub fn compute_floor_grid_alpha(camera: &StageCamera, cfg: &ComposeConfig) -> f32 {
    if camera.projection != CameraProjection::Perspective {
        return 0.0;
    }
    let yaw = if camera.yaw.is_finite() {
        camera.yaw
    } else {
        0.0
    };
    let pitch = if camera.pitch.is_finite() {
        camera.pitch
    } else {
        0.0
    };
    let tilt = yaw.hypot(pitch);
    if !tilt.is_finite() || tilt <= 1e-4 {
        return 0.0;
    }
    let ref_yaw = cfg.perspective_yaw_deg.clamp(-75.0, 75.0).to_radians();
    let ref_pitch = cfg.perspective_pitch_deg.clamp(-75.0, 75.0).to_radians();
    let full_tilt = (ref_yaw.hypot(ref_pitch) * 0.85).clamp(0.12, 0.85);
    let t = (tilt / full_tilt).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Shift an orthographic world center `(cx, cy)` so it projects to the center of `working_area`
/// instead of the raw `logical_size` center (ensuring framed windows clear the left/right dock).
#[must_use]
fn ortho_target_for_working_area(
    cx: f32,
    cy: f32,
    cz: f32,
    logical_size: (f32, f32),
    working_area: Rect2D,
    zoom: f32,
) -> Vec3 {
    let z = zoom.max(1e-4);
    let wa_cx = working_area.x + working_area.width * 0.5;
    let wa_cy = working_area.y + working_area.height * 0.5;
    let vp_cx = logical_size.0.max(1.0) * 0.5;
    let vp_cy = logical_size.1.max(1.0) * 0.5;
    Vec3::new(cx - (wa_cx - vp_cx) / z, cy + (wa_cy - vp_cy) / z, cz)
}

/// Compute `(target, zoom)` for standard 2D Orthographic mode (`1:1` normal view or `Mod+O`
/// overview).
///
/// World-space anchors come from `wm.layout_area(output_id)` (pinned while in Overview) while
/// screen centering uses live `working_area`, so toggling or dragging the sidebar in Overview
/// produces pure horizontal camera translation at constant `zoom` without resizing windows.
///
/// - In [`NavigationMode::CameraPan`] (default): `1:1` pans horizontally by the active
///   workspace's `target_view_offset` across fixed world columns; `Mod+O` overview focuses
///   directly on the focused tiled window's fixed world center (falling back to the panned
///   viewport center) centered symmetrically inside `working_area`.
/// - In [`NavigationMode::RowSlide`]: anchors symmetrically on `(active_cx, active_cy)` inside
///   `working_area` so sliding one row leaves other rows pixel-locked.
#[must_use]
pub fn compute_ortho_camera(
    wm: &WmState,
    output_id: OutputId,
    logical_size: (f32, f32),
    working_area: Rect2D,
    overview: bool,
    overview_zoom: f32,
) -> (Vec3, f32) {
    let wa = effective_rect(working_area, logical_size);
    let la = effective_rect(wm.layout_area(output_id), logical_size);
    let active_center = active_workspace_world_center(wm, output_id, la);
    let zoom = if overview {
        overview_zoom.clamp(0.15, 0.95)
    } else {
        1.0
    };
    let (cx, cy) = match wm.navigation_mode {
        NavigationMode::CameraPan => {
            let panned_cx = active_center.x + wm.active_target_view_offset(output_id);
            if overview {
                focused_tiled_world_center(wm, output_id)
                    .map_or((panned_cx, active_center.y), |(fx, fy, _)| (fx, fy))
            } else {
                (panned_cx, active_center.y)
            }
        }
        NavigationMode::RowSlide => (active_center.x, active_center.y),
    };
    let target = ortho_target_for_working_area(cx, cy, active_center.z, logical_size, wa, zoom);
    (target, zoom)
}

/// Compute `(target, zoom)` for Fit-All / Fit-Most 2D Orthographic Overview (`Mod+G`).
///
/// Fits the laid-out world content (anchored by `wm.layout_area(output_id)`) cleanly inside live
/// `working_area` (with [`FIT_ALL_MARGIN_FRAC`] margin clearing the dock).
///
/// - In [`NavigationMode::CameraPan`]: fits the true fixed world bounding box tightly inside
///   `working_area`; when Fit-Most kicks in below `min_zoom`, tracks `(focused_wx, focused_wy)`
///   smoothly with zero wasted margin.
/// - In [`NavigationMode::RowSlide`]: anchors horizontal focus on `active_cx` and sizes zoom
///   against the `view_offset`-invariant unscrolled extent so sliding one row never drifts other
///   rows on screen.
#[must_use]
pub fn compute_fit_all_ortho(
    wm: &WmState,
    output_id: OutputId,
    logical_size: (f32, f32),
    working_area: Rect2D,
    min_zoom: f32,
) -> (Vec3, f32) {
    let wa = effective_rect(working_area, logical_size);
    let la = effective_rect(wm.layout_area(output_id), logical_size);
    let active_center = active_workspace_world_center(wm, output_id, la);
    let min_z = min_zoom.clamp(0.08, FIT_ALL_MAX_ZOOM);
    let avail_w = (wa.width * (1.0 - 2.0 * FIT_ALL_MARGIN_FRAC)).max(1.0);
    let avail_h = (wa.height * (1.0 - 2.0 * FIT_ALL_MARGIN_FRAC)).max(1.0);

    match wm.navigation_mode {
        NavigationMode::CameraPan => {
            let fallback_x = active_center.x + wm.active_target_view_offset(output_id);
            let Some(bbox) = collect_output_window_bbox(wm, output_id) else {
                let zoom = FIT_ALL_MAX_ZOOM;
                return (
                    ortho_target_for_working_area(
                        fallback_x,
                        active_center.y,
                        active_center.z,
                        logical_size,
                        wa,
                        zoom,
                    ),
                    zoom,
                );
            };
            let raw_zoom = (avail_w / bbox.width()).min(avail_h / bbox.height());
            let zoom = raw_zoom.clamp(min_z, FIT_ALL_MAX_ZOOM);
            let half_vis_w = avail_w / (2.0 * zoom);
            let half_vis_h = avail_h / (2.0 * zoom);
            let (focus_x, focus_y) = focused_tiled_world_center(wm, output_id)
                .map_or((fallback_x, active_center.y), |(fx, fy, _)| (fx, fy));
            let cx = clamp_axis_to_frame(focus_x, bbox.min_x, bbox.max_x, half_vis_w);
            let cy = clamp_axis_to_frame(focus_y, bbox.min_y, bbox.max_y, half_vis_h);
            let target =
                ortho_target_for_working_area(cx, cy, active_center.z, logical_size, wa, zoom);
            (target, zoom)
        }
        NavigationMode::RowSlide => {
            let Some(bbox) = collect_output_unscrolled_bbox(wm, output_id) else {
                let zoom = FIT_ALL_MAX_ZOOM;
                return (
                    ortho_target_for_working_area(
                        active_center.x,
                        active_center.y,
                        active_center.z,
                        logical_size,
                        wa,
                        zoom,
                    ),
                    zoom,
                );
            };
            let max_half_x = (bbox.max_x - active_center.x)
                .abs()
                .max((active_center.x - bbox.min_x).abs())
                .max(la.width * 0.5);
            let span_x = (2.0 * max_half_x).max(1.0);
            let raw_zoom = (avail_w / span_x).min(avail_h / bbox.height());
            let zoom = raw_zoom.clamp(min_z, FIT_ALL_MAX_ZOOM);
            let half_vis_h = avail_h / (2.0 * zoom);
            let cy = clamp_axis_to_frame(active_center.y, bbox.min_y, bbox.max_y, half_vis_h);
            let target = ortho_target_for_working_area(
                active_center.x,
                cy,
                active_center.z,
                logical_size,
                wa,
                zoom,
            );
            (target, zoom)
        }
    }
}

/// Compute `(target, distance)` for Fit-All / Fit-Most when triggered in 3D Perspective mode,
/// preserving `(yaw, pitch, fov_y)`.
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "pure framing function takes explicit camera angles and viewport geometry"
)]
pub fn compute_fit_all_perspective(
    wm: &WmState,
    output_id: OutputId,
    logical_size: (f32, f32),
    working_area: Rect2D,
    yaw: f32,
    pitch: f32,
    fov_y: f32,
    min_zoom: f32,
) -> (Vec3, f32) {
    let vp_w = logical_size.0.max(1.0);
    let vp_h = logical_size.1.max(1.0);
    let wa = effective_rect(working_area, logical_size);
    let la = effective_rect(wm.layout_area(output_id), logical_size);
    let active_center = active_workspace_world_center(wm, output_id, la);
    let half_tan = (fov_y.clamp(0.05, 3.0) * 0.5).tan().max(1e-3);
    let min_z = min_zoom.clamp(0.08, FIT_ALL_MAX_ZOOM);
    let max_d = (vp_h / (2.0 * half_tan * min_z)).clamp(2500.0, PERSPECTIVE_FIT_ALL_MAX_DISTANCE);
    let wa_h_frac = (wa.height / vp_h).clamp(0.1, 1.0);
    let wa_aspect = (wa.width / vp_h).max(0.1);
    let margin = 1.0 / (1.0 - 2.0 * FIT_ALL_MARGIN_FRAC);
    let _ = pitch;

    match wm.navigation_mode {
        NavigationMode::CameraPan => {
            let fallback_x = active_center.x + wm.active_target_view_offset(output_id);
            let Some(bbox) = collect_output_window_bbox(wm, output_id) else {
                let d = (la.height * 1.4 / (2.0 * half_tan)).clamp(PERSPECTIVE_MIN_DISTANCE, max_d);
                let dock_shift_x = perspective_dock_shift_x(wa, vp_w, vp_h, d, half_tan, yaw);
                return (
                    Vec3::new(fallback_x - dock_shift_x, active_center.y, active_center.z),
                    d,
                );
            };
            let d_h = (bbox.height() * margin) / (2.0 * half_tan * wa_h_frac);
            let d_w = (bbox.width() * margin) / (2.0 * half_tan * wa_aspect);
            let distance = d_h.max(d_w).clamp(PERSPECTIVE_MIN_DISTANCE, max_d);
            let half_vis_h = distance * half_tan * wa_h_frac / margin;
            let half_vis_w = distance * half_tan * wa_aspect / margin;
            let (focus_x, focus_y) = focused_tiled_world_center(wm, output_id)
                .map_or((fallback_x, active_center.y), |(fx, fy, _)| (fx, fy));
            let cx = clamp_axis_to_frame(focus_x, bbox.min_x, bbox.max_x, half_vis_w);
            let cy = clamp_axis_to_frame(focus_y, bbox.min_y, bbox.max_y, half_vis_h);
            let dock_shift_x = perspective_dock_shift_x(wa, vp_w, vp_h, distance, half_tan, yaw);
            (Vec3::new(cx - dock_shift_x, cy, active_center.z), distance)
        }
        NavigationMode::RowSlide => {
            let Some(bbox) = collect_output_unscrolled_bbox(wm, output_id) else {
                let d = (la.height * 1.4 / (2.0 * half_tan)).clamp(PERSPECTIVE_MIN_DISTANCE, max_d);
                let dock_shift_x = perspective_dock_shift_x(wa, vp_w, vp_h, d, half_tan, yaw);
                return (
                    Vec3::new(
                        active_center.x - dock_shift_x,
                        active_center.y,
                        active_center.z,
                    ),
                    d,
                );
            };
            let max_half_x = (bbox.max_x - active_center.x)
                .abs()
                .max((active_center.x - bbox.min_x).abs())
                .max(la.width * 0.5);
            let span_x = (2.0 * max_half_x).max(1.0);
            let d_h = (bbox.height() * margin) / (2.0 * half_tan * wa_h_frac);
            let d_w = (span_x * margin) / (2.0 * half_tan * wa_aspect);
            let distance = d_h.max(d_w).clamp(PERSPECTIVE_MIN_DISTANCE, max_d);
            let half_vis_h = distance * half_tan * wa_h_frac / margin;
            let cy = clamp_axis_to_frame(active_center.y, bbox.min_y, bbox.max_y, half_vis_h);
            let dock_shift_x = perspective_dock_shift_x(wa, vp_w, vp_h, distance, half_tan, yaw);
            (
                Vec3::new(active_center.x - dock_shift_x, cy, active_center.z),
                distance,
            )
        }
    }
}

/// Compute the default 3D Perspective landing camera (`Mod+3` / `Mod+P` and `Mod+0` reset in 3D):
///
/// - Eye positioned **above** (`pitch < 0`) and **to the right** (`yaw > 0`), looking **down and
///   to the left** across the workspace grid.
/// - Pulled back to frame `cfg.perspective_rows` (~3–4 rows × ~2–3 columns) using pinned
///   `wm.layout_area(output_id)` height so `distance` stays constant across sidebar/bar toggles,
///   while shifting horizontally against live `working_area` to clear the dock.
#[must_use]
pub fn compute_perspective_landing(
    wm: &WmState,
    output_id: OutputId,
    logical_size: (f32, f32),
    working_area: Rect2D,
    cfg: &ComposeConfig,
    fov_y: f32,
) -> StageCamera {
    let wa = effective_rect(working_area, logical_size);
    let la = effective_rect(wm.layout_area(output_id), logical_size);
    let yaw = cfg.perspective_yaw_deg.clamp(-75.0, 75.0).to_radians();
    let pitch = cfg.perspective_pitch_deg.clamp(-75.0, 75.0).to_radians();
    let rows = cfg.perspective_rows.clamp(1.0, 8.0);
    let fov = fov_y.clamp(0.05, 3.0);
    let half_tan = (fov * 0.5).tan().max(1e-3);

    let row_pitch = (la.height + wm.workspace_y_spacing).max(1.0);
    let distance = ((rows * row_pitch * pitch.cos().abs().max(0.25)) / (2.0 * half_tan))
        .clamp(PERSPECTIVE_MIN_DISTANCE, PERSPECTIVE_MAX_DISTANCE);

    let target =
        compute_perspective_target(wm, output_id, logical_size, wa, yaw, pitch, distance, fov);

    StageCamera {
        projection: CameraProjection::Perspective,
        target,
        zoom: 1.0,
        yaw,
        pitch,
        distance,
        fov_y: fov,
        ..StageCamera::default()
    }
}

/// Compute the 3D perspective `target` for `output_id` at `(yaw, pitch, distance)`.
///
/// World focus derives from `wm.layout_area(output_id)` (pinned in 3D) while horizontal screen
/// offset derives from live `working_area`, so toggling or resizing the sidebar translates the
/// 3D scene horizontally with constant `distance` and zero window resize.
///
/// - In [`NavigationMode::CameraPan`] (default): focuses directly on the focused tiled window's
///   true world center `(focused_wx, focused_wy)` (falling back to `(active_cx + target_view_offset,
///   active_cy)` when empty or floating), so `Mod+Left`/`Right` smoothly flies the 3D camera
///   across the fixed multi-row grid without moving any window.
/// - In [`NavigationMode::RowSlide`]: anchors on `(active_cx, active_cy, anchor.z)` so sliding
///   one row leaves other rows pixel-locked while workspace switches glide smoothly between rows.
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "pure framing helper takes explicit camera angles, distance, and viewport geometry"
)]
pub fn compute_perspective_target(
    wm: &WmState,
    output_id: OutputId,
    logical_size: (f32, f32),
    working_area: Rect2D,
    yaw: f32,
    pitch: f32,
    distance: f32,
    fov_y: f32,
) -> Vec3 {
    let vp_w = logical_size.0.max(1.0);
    let vp_h = logical_size.1.max(1.0);
    let wa = effective_rect(working_area, logical_size);
    let la = effective_rect(wm.layout_area(output_id), logical_size);
    let active_center = active_workspace_world_center(wm, output_id, la);
    let half_tan = (fov_y.clamp(0.05, 3.0) * 0.5).tan().max(1e-3);

    let (cx, cy) = match wm.navigation_mode {
        NavigationMode::CameraPan => {
            let panned_cx = active_center.x + wm.active_target_view_offset(output_id);
            focused_tiled_world_center(wm, output_id)
                .map_or((panned_cx, active_center.y), |(fx, fy, _)| (fx, fy))
        }
        NavigationMode::RowSlide => (active_center.x, active_center.y),
    };

    let dock_shift_x = perspective_dock_shift_x(wa, vp_w, vp_h, distance, half_tan, yaw);
    let _ = pitch;

    Vec3::new(cx - dock_shift_x, cy, active_center.z)
}

#[cfg(test)]
mod tests {
    use glam::Vec2;
    use glyph_wm::{
        KeyboardInteractivity, LayerAnchor, LayerZ, SurfaceId, WindowSpec, WmAction, WmState,
    };

    use super::*;

    fn ndc_to_px(ndc: Vec3, vp: (f32, f32)) -> Vec2 {
        Vec2::new((ndc.x + 1.0) * 0.5 * vp.0, (1.0 - ndc.y) * 0.5 * vp.1)
    }

    fn wm_with_dock(left_dock_w: f32) -> (WmState, OutputId) {
        let mut wm = WmState::new();
        let (out, _ws) = wm.add_output("DP-1", (1440.0, 900.0), 1.0);
        if left_dock_w > 0.0 {
            wm.add_layer_surface(
                out,
                SurfaceId(9001),
                LayerZ::Top,
                LayerAnchor::LEFT_RAIL,
                (left_dock_w, 0.0),
                [0.0; 4],
                left_dock_w,
                KeyboardInteractivity::None,
            );
        }
        (wm, out)
    }

    #[test]
    fn fit_all_ortho_fits_multi_workspace_grid_inside_working_area_clearing_dock() {
        let (mut wm, out) = wm_with_dock(240.0);
        let mut sid = 1u64;
        // Build 3 workspaces x 3 columns = 9 windows.
        for row in 0..3 {
            if row > 0 {
                wm.dispatch(WmAction::CreateWorkspace {
                    output: out,
                    name: format!("ws-{}", row + 1),
                });
            }
            for _ in 0..3 {
                wm.open_window(WindowSpec::new(SurfaceId(sid), format!("w{sid}"), "term"));
                sid += 1;
            }
        }
        wm.snap_views();

        let vp = (1440.0, 900.0);
        let wa = wm.working_area(out);
        assert_eq!(wa, Rect2D::new(240.0, 0.0, 1200.0, 900.0));

        let (target, zoom) = compute_fit_all_ortho(&wm, out, vp, wa, 0.18);
        assert!(
            (0.18..0.55).contains(&zoom),
            "expected zoomed-out fit, got {zoom}"
        );

        let cam = StageCamera {
            projection: CameraProjection::Ortho,
            target,
            zoom,
            ..StageCamera::default()
        };
        let view_proj = cam.view_proj(vp);

        // Every visible window's top-left & bottom-right corners must project strictly inside `wa`!
        let bbox = collect_output_window_bbox(&wm, out).expect("bbox");
        let tl = ndc_to_px(
            view_proj.project_point3(Vec3::new(bbox.min_x, bbox.max_y, 0.0)),
            vp,
        );
        let br = ndc_to_px(
            view_proj.project_point3(Vec3::new(bbox.max_x, bbox.min_y, 0.0)),
            vp,
        );
        assert!(
            tl.x >= wa.x + 1.0 && br.x <= wa.right() - 1.0,
            "horizontal fit violated working_area: tl={tl:?} br={br:?} wa={wa:?}"
        );
        assert!(
            tl.y >= wa.y + 1.0 && br.y <= wa.bottom() - 1.0,
            "vertical fit violated working_area: tl={tl:?} br={br:?} wa={wa:?}"
        );
    }

    #[test]
    fn fit_most_clamps_to_min_zoom_and_keeps_focused_window_in_frame() {
        let (mut wm, out) = wm_with_dock(240.0);
        let mut sid = 1u64;
        // Build a huge 8 rows x 8 columns = 64-window wall that exceeds min_zoom = 0.18.
        let mut row0_first = None;
        let mut focus_target = None;
        for row in 0..8 {
            if row > 0 {
                wm.dispatch(WmAction::CreateWorkspace {
                    output: out,
                    name: format!("row-{row}"),
                });
            }
            for col in 0..8 {
                let wid = wm
                    .open_window(WindowSpec::new(
                        SurfaceId(sid),
                        format!("r{row}c{col}"),
                        "term",
                    ))
                    .unwrap();
                if row == 0 && col == 0 {
                    row0_first = Some(wid);
                }
                if row == 6 && col == 5 {
                    focus_target = Some(wid);
                }
                sid += 1;
            }
        }
        let focused = focus_target.unwrap();
        wm.dispatch(WmAction::FocusWindow(focused));
        wm.snap_views();

        let vp = (1440.0, 900.0);
        let wa = wm.working_area(out);
        let (target, zoom) = compute_fit_all_ortho(&wm, out, vp, wa, 0.18);
        assert!(
            (zoom - 0.18).abs() < 1e-4,
            "expected min_zoom floor, got {zoom}"
        );

        let cam = StageCamera {
            projection: CameraProjection::Ortho,
            target,
            zoom,
            ..StageCamera::default()
        };
        let view_proj = cam.view_proj(vp);
        let win = &wm.windows[&focused];
        let center = Vec3::new(
            win.pose.translation.x + win.bounds.width * 0.5,
            win.pose.translation.y - win.bounds.height * 0.5,
            0.0,
        );
        let px = ndc_to_px(view_proj.project_point3(center), vp);
        assert!(
            wa.contains(px),
            "focused window must remain inside working_area in Fit-Most mode: px={px:?} wa={wa:?}"
        );

        // Switching back to Row 0 glides Fit-Most target.y upward to frame Row 0 cleanly.
        wm.dispatch(WmAction::FocusWindow(row0_first.unwrap()));
        wm.snap_views();
        let (target_row0, zoom_row0) = compute_fit_all_ortho(&wm, out, vp, wa, 0.18);
        assert!((zoom_row0 - 0.18).abs() < 1e-4);
        assert!(
            target_row0.y > target.y + 1000.0,
            "Fit-Most should pan up toward Row 0: row6={} row0={}",
            target.y,
            target_row0.y
        );
    }

    #[test]
    fn perspective_landing_looks_down_and_left_and_frames_multiple_rows() {
        let (mut wm, out) = wm_with_dock(240.0);
        let mut sid = 1u64;
        // Create 4 workspaces (rows 0..3) × 3 columns each, keep focus on row 0 col 0.
        let mut row0_wins = Vec::new();
        for row in 0..4 {
            if row > 0 {
                wm.dispatch(WmAction::CreateWorkspace {
                    output: out,
                    name: format!("ws-{}", row + 1),
                });
            }
            for _ in 0..3 {
                let wid = wm
                    .open_window(WindowSpec::new(SurfaceId(sid), format!("w{sid}"), "term"))
                    .unwrap();
                if row == 0 {
                    row0_wins.push(wid);
                }
                sid += 1;
            }
        }
        wm.dispatch(WmAction::FocusWindow(row0_wins[0]));
        wm.snap_views();

        let vp = (1440.0, 900.0);
        let wa = wm.working_area(out);
        let cfg = ComposeConfig::default();
        let cam = compute_perspective_landing(&wm, out, vp, wa, &cfg, StageCamera::default().fov_y);

        assert_eq!(cam.projection, CameraProjection::Perspective);
        let eye = cam.eye_position();
        let look = (cam.target - eye).normalize();
        // Eye is strictly ABOVE and TO THE RIGHT of target -> looking DOWN (-Y) and LEFT (-X)!
        assert!(
            eye.x > cam.target.x && look.x < -0.1,
            "must look left: eye={eye:?} target={:?} look={look:?}",
            cam.target
        );
        assert!(
            eye.y > cam.target.y && look.y < -0.1,
            "must look down: eye={eye:?} target={:?} look={look:?}",
            cam.target
        );
        assert!(
            cam.distance > 2400.0 && cam.distance < 4200.0,
            "expected ~3-4 row distance, got {}",
            cam.distance
        );

        // Target tracks the active workspace's viewport center vertically (`row0_center_y`).
        let row0_anchor = wm.active_output_anchor(out).unwrap();
        let row0_center_y = row0_anchor.y - wa.height * 0.5;
        assert!(
            (cam.target.y - row0_center_y).abs() < 1e-3,
            "target.y ({}) should track active row 0 center ({row0_center_y})",
            cam.target.y
        );

        // All 3 columns of Row 0 must project strictly inside `working_area` horizontally
        // (clearing the 240px left dock and never clipping off the right viewport edge).
        let view_proj = cam.view_proj(vp);
        for &wid in &row0_wins {
            let win = &wm.windows[&wid];
            let tl = ndc_to_px(view_proj.project_point3(win.pose.translation), vp);
            let tr = ndc_to_px(
                view_proj
                    .project_point3(win.pose.translation + Vec3::new(win.bounds.width, 0.0, 0.0)),
                vp,
            );
            assert!(
                tl.x >= wa.x - 1.0 && tr.x <= wa.x + wa.width + 1.0,
                "row 0 window {wid:?} clipped horizontally: tl={tl:?} tr={tr:?} wa={wa:?}"
            );
        }

        // Ortho-equivalent distance is closer than 3D landing distance so Ortho -> 3D swoops back smoothly.
        let ortho_d = perspective_ortho_equivalent_distance(vp.1, cam.fov_y);
        assert!(ortho_d < cam.distance);
    }

    #[test]
    fn sliding_row_zero_never_moves_other_rows_and_switching_rows_moves_camera_focus() {
        let (mut wm, out) = wm_with_dock(240.0);
        let mut rs_cfg = wm.config();
        rs_cfg.navigation_mode = NavigationMode::RowSlide;
        wm.apply_config(rs_cfg);
        let mut sid = 1u64;
        // Build 3 rows x 3 full-width columns so each row overflows and scrolls horizontally
        // under Option A's 100%-viewport-fill tiling model.
        let mut rows_wins: Vec<Vec<glyph_wm::WindowId>> = Vec::new();
        for row in 0..3 {
            if row > 0 {
                wm.dispatch(WmAction::CreateWorkspace {
                    output: out,
                    name: format!("ws-{}", row + 1),
                });
            }
            let mut row_vec = Vec::new();
            for _ in 0..3 {
                let wid = wm
                    .open_window(WindowSpec::new(SurfaceId(sid), format!("w{sid}"), "term"))
                    .unwrap();
                wm.dispatch(WmAction::ToggleFullWidth);
                row_vec.push(wid);
                sid += 1;
            }
            rows_wins.push(row_vec);
        }
        // Start focused on Row 0, Col 0 (view_offset starts near 0 / centered left).
        wm.dispatch(WmAction::FocusWindow(rows_wins[0][0]));
        wm.snap_views();

        let vp = (1440.0, 900.0);
        let wa = wm.working_area(out);
        let cfg = ComposeConfig::default();
        let fov = StageCamera::default().fov_y;

        let project_rows_1_2 = |wm: &WmState, cam: &StageCamera| -> Vec<(Vec2, Vec2)> {
            let vp_mat = cam.view_proj(vp);
            rows_wins[1..]
                .iter()
                .flatten()
                .map(|wid| {
                    let win = &wm.windows[wid];
                    let tl = ndc_to_px(vp_mat.project_point3(win.pose.translation), vp);
                    let br = ndc_to_px(
                        vp_mat.project_point3(
                            win.pose.translation
                                + Vec3::new(win.bounds.width, -win.bounds.height, 0.0),
                        ),
                        vp,
                    );
                    (tl, br)
                })
                .collect()
        };

        // Snapshot cameras and Row 1 & Row 2 screen projections BEFORE sliding Row 0.
        let (ov_t0, ov_z0) = compute_ortho_camera(&wm, out, vp, wa, true, cfg.overview_zoom);
        let ov_cam0 = StageCamera {
            projection: CameraProjection::Ortho,
            target: ov_t0,
            zoom: ov_z0,
            ..StageCamera::default()
        };
        let (fa_t0, fa_z0) = compute_fit_all_ortho(&wm, out, vp, wa, cfg.fit_all_min_zoom);
        let fa_cam0 = StageCamera {
            projection: CameraProjection::Ortho,
            target: fa_t0,
            zoom: fa_z0,
            ..StageCamera::default()
        };
        let p3_cam0 = compute_perspective_landing(&wm, out, vp, wa, &cfg, fov);
        let (p3fa_t0, p3fa_d0) = compute_fit_all_perspective(
            &wm,
            out,
            vp,
            wa,
            p3_cam0.yaw,
            p3_cam0.pitch,
            fov,
            cfg.fit_all_min_zoom,
        );
        let p3fa_cam0 = StageCamera {
            target: p3fa_t0,
            distance: p3fa_d0,
            ..p3_cam0
        };

        let ov_r12_before = project_rows_1_2(&wm, &ov_cam0);
        let fa_r12_before = project_rows_1_2(&wm, &fa_cam0);
        let p3_r12_before = project_rows_1_2(&wm, &p3_cam0);
        let p3fa_r12_before = project_rows_1_2(&wm, &p3fa_cam0);

        // Slide Row 0 horizontally by focusing Col 2 (`view_offset` shifts by >= 550px!).
        let ws0_id = wm.outputs[&out].workspaces[0];
        let vo_before = wm.workspaces[&ws0_id].view_offset;
        wm.dispatch(WmAction::FocusWindow(rows_wins[0][2]));
        wm.snap_views();
        let vo_after = wm.workspaces[&ws0_id].view_offset;
        assert!(
            (vo_after - vo_before).abs() > 500.0,
            "expected large Row 0 horizontal slide: before={vo_before} after={vo_after}"
        );

        // Recompute ALL cameras after sliding Row 0.
        let (ov_t1, ov_z1) = compute_ortho_camera(&wm, out, vp, wa, true, cfg.overview_zoom);
        let ov_cam1 = StageCamera {
            projection: CameraProjection::Ortho,
            target: ov_t1,
            zoom: ov_z1,
            ..StageCamera::default()
        };
        let (fa_t1, fa_z1) = compute_fit_all_ortho(&wm, out, vp, wa, cfg.fit_all_min_zoom);
        let fa_cam1 = StageCamera {
            projection: CameraProjection::Ortho,
            target: fa_t1,
            zoom: fa_z1,
            ..StageCamera::default()
        };
        let p3_cam1 = compute_perspective_landing(&wm, out, vp, wa, &cfg, fov);
        let (p3fa_t1, p3fa_d1) = compute_fit_all_perspective(
            &wm,
            out,
            vp,
            wa,
            p3_cam1.yaw,
            p3_cam1.pitch,
            fov,
            cfg.fit_all_min_zoom,
        );
        let p3fa_cam1 = StageCamera {
            target: p3fa_t1,
            distance: p3fa_d1,
            ..p3_cam1
        };

        // Ironclad slide stability: zero drift in target.x / zoom / distance across ALL modes!
        assert!((ov_t1.x - ov_t0.x).abs() < 1e-4 && (ov_z1 - ov_z0).abs() < 1e-5);
        assert!((fa_t1.x - fa_t0.x).abs() < 1e-4 && (fa_z1 - fa_z0).abs() < 1e-5);
        assert!(
            (p3_cam1.target.x - p3_cam0.target.x).abs() < 1e-4
                && (p3_cam1.distance - p3_cam0.distance).abs() < 1e-4
        );
        assert!((p3fa_t1.x - p3fa_t0.x).abs() < 1e-4 && (p3fa_d1 - p3fa_d0).abs() < 1e-4);

        // Every window on Row 1 and Row 2 must project to the EXACT SAME screen pixels!
        for (name, before, after) in [
            ("Mod+O", ov_r12_before, project_rows_1_2(&wm, &ov_cam1)),
            (
                "Mod+G Ortho",
                fa_r12_before,
                project_rows_1_2(&wm, &fa_cam1),
            ),
            ("Mod+3 3D", p3_r12_before, project_rows_1_2(&wm, &p3_cam1)),
            (
                "Mod+G 3D",
                p3fa_r12_before,
                project_rows_1_2(&wm, &p3fa_cam1),
            ),
        ] {
            for (i, ((tl0, br0), (tl1, br1))) in before.iter().zip(after.iter()).enumerate() {
                assert!(
                    (*tl0 - *tl1).length() < 1e-3 && (*br0 - *br1).length() < 1e-3,
                    "{name}: row 1/2 window {i} drifted on Row 0 slide: before=({tl0:?},{br0:?}) after=({tl1:?},{br1:?})"
                );
            }
        }

        // Now switch active workspace from Row 0 -> Row 2: camera focus MUST glide smoothly
        // to Row 2's viewport items in BOTH 2D Overview (Mod+O) AND 3D Perspective (Mod+3)!
        wm.dispatch(WmAction::FocusWindow(rows_wins[2][0]));
        wm.snap_views();
        let row2_anchor = wm.active_output_anchor(out).unwrap();
        let row2_cy = row2_anchor.y - wa.height * 0.5;
        let row2_cx = row2_anchor.x + wa.x + wa.width * 0.5;
        let row2_vp_center = Vec3::new(row2_cx, row2_cy, row2_anchor.z);

        let (ov_t2, ov_z2) = compute_ortho_camera(&wm, out, vp, wa, true, cfg.overview_zoom);
        assert!(
            (ov_t2.y - row2_cy).abs() < 1e-3 && ov_t2.y < ov_t1.y - 1500.0,
            "Mod+O must follow Row 2: before={} after={} expected={row2_cy}",
            ov_t1.y,
            ov_t2.y
        );
        let ov_cam2 = StageCamera {
            projection: CameraProjection::Ortho,
            target: ov_t2,
            zoom: ov_z2,
            ..StageCamera::default()
        };
        let ov_px = ndc_to_px(ov_cam2.view_proj(vp).project_point3(row2_vp_center), vp);
        assert!(
            (ov_px.x - (wa.x + wa.width * 0.5)).abs() < 1.0
                && (ov_px.y - (wa.y + wa.height * 0.5)).abs() < 1.0,
            "Mod+O Row 2 viewport center should project to working_area center: {ov_px:?}"
        );

        let p3_cam2 = compute_perspective_landing(&wm, out, vp, wa, &cfg, fov);
        assert!(
            (p3_cam2.target.y - row2_cy).abs() < 1e-3
                && p3_cam2.target.y < p3_cam1.target.y - 1500.0,
            "Mod+3 must follow Row 2: before={} after={} expected={row2_cy}",
            p3_cam1.target.y,
            p3_cam2.target.y
        );
        let p3_px = ndc_to_px(p3_cam2.view_proj(vp).project_point3(row2_vp_center), vp);
        assert!(
            (p3_px.x - (wa.x + wa.width * 0.5)).abs() < 15.0
                && (p3_px.y - (wa.y + wa.height * 0.5)).abs() < 15.0,
            "Mod+3 Row 2 viewport center should project near working_area center: {p3_px:?}"
        );
    }

    #[test]
    fn camera_pan_flies_camera_across_fixed_world_columns_and_hit_tests_at_far_x() {
        use glyph_wm::HitTarget;

        let (mut wm, out) = wm_with_dock(240.0);
        assert_eq!(wm.navigation_mode, NavigationMode::CameraPan);
        let mut sid = 1u64;
        // 3 rows x 6 full-width columns -> col 5 sits well past world x = 2400 under Option A!
        let mut grid: Vec<Vec<glyph_wm::WindowId>> = Vec::new();
        for row in 0..3 {
            if row > 0 {
                wm.dispatch(WmAction::CreateWorkspace {
                    output: out,
                    name: format!("ws-{}", row + 1),
                });
            }
            let mut row_wins = Vec::new();
            for _ in 0..6 {
                let wid = wm
                    .open_window(WindowSpec::new(SurfaceId(sid), format!("w{sid}"), "term"))
                    .unwrap();
                wm.dispatch(WmAction::ToggleFullWidth);
                row_wins.push(wid);
                sid += 1;
            }
            grid.push(row_wins);
        }
        wm.dispatch(WmAction::FocusWindow(grid[0][0]));
        wm.snap_views();

        let vp = (1440.0, 900.0);
        let wa = wm.working_area(out);
        let cfg = ComposeConfig::default();
        let fov = StageCamera::default().fov_y;

        // Record true fixed world X of EVERY window across all 3 rows before navigating right.
        let all_x_before: Vec<f32> = grid
            .iter()
            .flatten()
            .map(|w| wm.windows[w].pose.translation.x)
            .collect();
        let (o1_t0, _) = compute_ortho_camera(&wm, out, vp, wa, false, cfg.overview_zoom);
        let (ov_t0, _) = compute_ortho_camera(&wm, out, vp, wa, true, cfg.overview_zoom);
        let p3_0 = compute_perspective_landing(&wm, out, vp, wa, &cfg, fov);

        // Navigate across the strip to Row 0 Col 5 (world x > 3000!).
        let far_win = grid[0][5];
        assert!(wm.windows[&far_win].pose.translation.x > 2400.0);
        wm.dispatch(WmAction::FocusWindow(far_win));
        wm.snap_views();

        // 1. ZERO windows moved in world X!
        let all_x_after: Vec<f32> = grid
            .iter()
            .flatten()
            .map(|w| wm.windows[w].pose.translation.x)
            .collect();
        for (i, (x0, x1)) in all_x_before.iter().zip(all_x_after.iter()).enumerate() {
            assert!(
                (*x0 - *x1).abs() < 1e-4,
                "CameraPan must NEVER shift window {i} world X: {x0} -> {x1}"
            );
        }

        // 2. Camera target.x moved right by > 2000 world units across 1:1 Ortho, Mod+O, and Mod+3!
        let (o1_t1, o1_z1) = compute_ortho_camera(&wm, out, vp, wa, false, cfg.overview_zoom);
        let (ov_t1, ov_z1) = compute_ortho_camera(&wm, out, vp, wa, true, cfg.overview_zoom);
        let p3_1 = compute_perspective_landing(&wm, out, vp, wa, &cfg, fov);
        assert!(o1_t1.x > o1_t0.x + 2000.0, "1:1 ortho camera panned");
        assert!(ov_t1.x > ov_t0.x + 2000.0, "Mod+O camera panned");
        assert!(
            p3_1.target.x > p3_0.target.x + 2000.0,
            "Mod+3 camera panned"
        );

        // 3. Ray picking / pointer hit-testing works accurately on far_win (world_x > 2400)
        //    in 1:1 Ortho, Mod+O Overview, AND Mod+3 3D Perspective!
        let fw = &wm.windows[&far_win];
        let far_center = Vec3::new(
            fw.pose.translation.x + fw.bounds.width * 0.5,
            fw.pose.translation.y - fw.bounds.height * 0.5,
            fw.pose.translation.z,
        );
        let o1_cam = StageCamera {
            projection: CameraProjection::Ortho,
            target: o1_t1,
            zoom: o1_z1,
            ..StageCamera::default()
        };
        let ov_cam = StageCamera {
            projection: CameraProjection::Ortho,
            target: ov_t1,
            zoom: ov_z1,
            ..StageCamera::default()
        };
        for (label, cam, proj) in [
            ("1:1 Ortho", o1_cam, CameraProjection::Ortho),
            ("Mod+O", ov_cam, CameraProjection::Ortho),
            ("Mod+3", p3_1, CameraProjection::Perspective),
        ] {
            wm.dispatch(WmAction::SetProjection(proj));
            let px = ndc_to_px(cam.view_proj(vp).project_point3(far_center), vp);
            assert!(
                wa.contains(px),
                "{label}: far window center {px:?} must land inside working_area {wa:?}"
            );
            let ray = cam.screen_ray(px, vp);
            let hit = wm.hit_test_ray(out, ray);
            assert_eq!(
                hit.target,
                HitTarget::Window(far_win),
                "{label}: ray pick at {px:?} must hit far_win"
            );
        }
    }

    /// Exact 2D Separating Axis Theorem check for two convex screen-space quads (needed in 3D
    /// Perspective where yaw + pitch tilt vertical edges diagonally, making axis-aligned screen
    /// boxes overlap even when adjacent slabs have a crisp visual gap).
    fn quads_overlap_2d(a: [Vec2; 4], b: [Vec2; 4]) -> bool {
        const EPS: f32 = 0.5;
        for quad in [a, b] {
            for i in 0..4 {
                let edge = quad[(i + 1) % 4] - quad[i];
                let axis = Vec2::new(-edge.y, edge.x);
                if axis.length_squared() < 1e-8 {
                    continue;
                }
                let (mut a_min, mut a_max) = (f32::INFINITY, f32::NEG_INFINITY);
                for p in a {
                    let d = p.dot(axis);
                    a_min = a_min.min(d);
                    a_max = a_max.max(d);
                }
                let (mut b_min, mut b_max) = (f32::INFINITY, f32::NEG_INFINITY);
                for p in b {
                    let d = p.dot(axis);
                    b_min = b_min.min(d);
                    b_max = b_max.max(d);
                }
                let tol = EPS * axis.length();
                if a_max <= b_min + tol || b_max <= a_min + tol {
                    return false;
                }
            }
        }
        true
    }

    #[test]
    fn move_right_into_empty_viewport_has_zero_screen_overlap_in_overview_fit_all_and_3d() {
        use glyph_wm::Direction;

        for dock_w in [0.0_f32, 383.0] {
            let (mut wm, out) = wm_with_dock(dock_w);
            let w1 = wm
                .open_window(WindowSpec::new(SurfaceId(1), "a", "term"))
                .unwrap();
            wm.dispatch(WmAction::ToggleFullWidth);
            let w2 = wm
                .open_window(WindowSpec::new(SurfaceId(2), "b", "term"))
                .unwrap();
            let w3 = wm
                .open_window(WindowSpec::new(SurfaceId(3), "c", "term"))
                .unwrap();
            wm.dispatch(WmAction::FocusWindow(w3));
            // Trigger the Mod+Shift+Right path onto the +1 empty viewport (0, 1).
            wm.dispatch(WmAction::MoveDir(Direction::Right));
            wm.snap_views();

            assert_eq!(wm.active_grid_pos(out), Some((0, 1)));
            // World-space X ranges must be strictly ordered left-to-right with positive gap.
            let r1 = wm.windows[&w1].pose.translation.x + wm.windows[&w1].bounds.width;
            let l2 = wm.windows[&w2].pose.translation.x;
            let r2 = l2 + wm.windows[&w2].bounds.width;
            let l3 = wm.windows[&w3].pose.translation.x;
            assert!(
                r1 + 1.0 < l2 && r2 + 1.0 < l3,
                "dock={dock_w}: world X must stay disjoint (r1={r1:.1}, l2={l2:.1}, r2={r2:.1}, l3={l3:.1})"
            );

            let wa = wm.working_area(out);
            let vp = (1440.0, 900.0);
            let cfg = ComposeConfig::default();
            let fov = StageCamera::default().fov_y;

            // Overview (`Mod+O`), Fit-All (`Mod+G`), and 3D Perspective (`Mod+3`) must all
            // project the three slabs with zero pairwise screen-space quad overlap!
            let (ov_t, ov_z) = compute_ortho_camera(&wm, out, vp, wa, true, cfg.overview_zoom);
            let ov_cam = StageCamera {
                projection: CameraProjection::Ortho,
                target: ov_t,
                zoom: ov_z,
                ..StageCamera::default()
            };
            let (fa_t, fa_z) = compute_fit_all_ortho(&wm, out, vp, wa, cfg.fit_all_min_zoom);
            let fa_cam = StageCamera {
                projection: CameraProjection::Ortho,
                target: fa_t,
                zoom: fa_z,
                ..StageCamera::default()
            };
            let p3_cam = compute_perspective_landing(&wm, out, vp, wa, &cfg, fov);

            for (label, cam) in [("Overview", ov_cam), ("Fit-All", fa_cam), ("3D", p3_cam)] {
                let vp_mat = cam.view_proj(vp);
                let quads: Vec<(glyph_wm::WindowId, [Vec2; 4])> = [w1, w2, w3]
                    .into_iter()
                    .map(|wid| {
                        let w = &wm.windows[&wid];
                        // Clockwise quad corners: TL, TR, BR, BL.
                        let world = [
                            w.pose.translation,
                            w.pose.translation + Vec3::new(w.bounds.width, 0.0, 0.0),
                            w.pose.translation + Vec3::new(w.bounds.width, -w.bounds.height, 0.0),
                            w.pose.translation + Vec3::new(0.0, -w.bounds.height, 0.0),
                        ];
                        (wid, world.map(|c| ndc_to_px(vp_mat.project_point3(c), vp)))
                    })
                    .collect();
                for i in 0..quads.len() {
                    for j in (i + 1)..quads.len() {
                        let (a, qa) = quads[i];
                        let (b, qb) = quads[j];
                        assert!(
                            !quads_overlap_2d(qa, qb),
                            "dock={dock_w} {label}: projected screen quads for {a:?} ({qa:?}) and {b:?} ({qb:?}) overlap!"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn overview_sidebar_toggle_is_pure_horizontal_translation_with_frozen_layout_and_zoom() {
        let (mut wm, out) = wm_with_dock(0.0);
        let w1 = wm
            .open_window(WindowSpec::new(SurfaceId(1), "a", "term"))
            .unwrap();
        let w2 = wm
            .open_window(WindowSpec::new(SurfaceId(2), "b", "term"))
            .unwrap();
        wm.dispatch(WmAction::FocusWindow(w1));
        wm.snap_views();

        let vp = (1440.0, 900.0);
        let cfg = ComposeConfig::default();

        // Enter standard Overview (`Mod+O`) while sidebar is closed.
        wm.dispatch(WmAction::ToggleOverview);
        let _ = wm.drain_effects();
        let poses_before = [wm.windows[&w1].pose, wm.windows[&w2].pose];
        let bounds_before = [wm.windows[&w1].bounds, wm.windows[&w2].bounds];
        let la_pinned = wm.layout_area(out);
        assert_eq!(la_pinned, Rect2D::new(0.0, 0.0, 1440.0, 900.0));
        let (t0, z0) =
            compute_ortho_camera(&wm, out, vp, wm.working_area(out), true, cfg.overview_zoom);

        // Open a 240px left sidebar in Overview: zero window resize, identical zoom, pure X shift.
        let dock_layer = wm
            .add_layer_surface(
                out,
                SurfaceId(9010),
                LayerZ::Top,
                LayerAnchor::LEFT_RAIL,
                (240.0, 0.0),
                [0.0; 4],
                240.0,
                KeyboardInteractivity::None,
            )
            .expect("dock layer");
        let effects = wm.drain_effects();
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, glyph_wm::WmEffect::ConfigureWindow { .. })),
            "opening sidebar in Overview must emit zero ConfigureWindow effects"
        );
        assert_eq!([wm.windows[&w1].pose, wm.windows[&w2].pose], poses_before);
        assert_eq!(
            [wm.windows[&w1].bounds, wm.windows[&w2].bounds],
            bounds_before
        );
        assert_eq!(wm.layout_area(out), la_pinned);
        let wa_open = wm.working_area(out);
        assert_eq!(wa_open, Rect2D::new(240.0, 0.0, 1200.0, 900.0));

        let (t1, z1) = compute_ortho_camera(&wm, out, vp, wa_open, true, cfg.overview_zoom);
        assert_eq!(
            z1, z0,
            "Overview zoom must stay identical when sidebar opens"
        );
        assert!(
            (t1.y - t0.y).abs() < 1e-4 && (t1.z - t0.z).abs() < 1e-4,
            "Overview sidebar toggle must translate horizontally only: t0={t0:?} t1={t1:?}"
        );
        assert!(
            ((t1.x - t0.x) - (-120.0 / z0)).abs() < 1e-3,
            "expected pure horizontal shift -120/z0 ({}), got {}",
            -120.0 / z0,
            t1.x - t0.x
        );

        // Focused window center projects squarely to the live working_area horizontal center.
        let cam1 = StageCamera {
            projection: CameraProjection::Ortho,
            target: t1,
            zoom: z1,
            ..StageCamera::default()
        };
        let win1 = &wm.windows[&w1];
        let w1_center = Vec3::new(
            win1.pose.translation.x + win1.bounds.width * 0.5,
            win1.pose.translation.y - win1.bounds.height * 0.5,
            win1.pose.translation.z,
        );
        let px = ndc_to_px(cam1.view_proj(vp).project_point3(w1_center), vp);
        assert!(
            (px.x - (wa_open.x + wa_open.width * 0.5)).abs() < 1.0,
            "focused pane center ({px:?}) must land at live working_area center ({})",
            wa_open.x + wa_open.width * 0.5
        );

        // Widen sidebar to 380px (simulating live drag): linear horizontal shift, constant zoom.
        if let Some(layer) = wm.layers.get_mut(&dock_layer) {
            layer.size = (380.0, 0.0);
            layer.exclusive_zone = 380.0;
        }
        wm.relayout_all();
        let _ = wm.drain_effects();
        let (t2, z2) =
            compute_ortho_camera(&wm, out, vp, wm.working_area(out), true, cfg.overview_zoom);
        assert_eq!(z2, z0);
        assert!(((t2.x - t0.x) - (-190.0 / z0)).abs() < 1e-3);

        // Exit Overview back to normal 2D Ortho -> panes immediately reconcile to live working_area!
        wm.dispatch(WmAction::ToggleOverview);
        assert_eq!(wm.layout_area(out), wm.working_area(out));
        assert!(
            wm.windows[&w1].bounds.width < bounds_before[0].width - 100.0,
            "exiting Overview with 380px sidebar must reflow panes to live working_area"
        );
    }

    #[test]
    fn perspective_sidebar_toggle_is_pure_horizontal_translation_with_frozen_layout_and_distance() {
        let (mut wm, out) = wm_with_dock(0.0);
        let w1 = wm
            .open_window(WindowSpec::new(SurfaceId(1), "a", "term"))
            .unwrap();
        let w2 = wm
            .open_window(WindowSpec::new(SurfaceId(2), "b", "term"))
            .unwrap();
        wm.dispatch(WmAction::FocusWindow(w1));
        wm.snap_views();

        let vp = (1440.0, 900.0);
        let cfg = ComposeConfig::default();
        let fov = StageCamera::default().fov_y;

        // Enter 3D Perspective (`Mod+3`) with sidebar closed.
        wm.dispatch(WmAction::SetProjection(CameraProjection::Perspective));
        let _ = wm.drain_effects();
        let poses_before = [wm.windows[&w1].pose, wm.windows[&w2].pose];
        let bounds_before = [wm.windows[&w1].bounds, wm.windows[&w2].bounds];
        let cam0 = compute_perspective_landing(&wm, out, vp, wm.working_area(out), &cfg, fov);

        // Open a 280px left sidebar AND a 28px top bar while in 3D Perspective.
        wm.add_layer_surface(
            out,
            SurfaceId(9011),
            LayerZ::Top,
            LayerAnchor::LEFT_RAIL,
            (280.0, 0.0),
            [0.0; 4],
            280.0,
            KeyboardInteractivity::None,
        );
        wm.add_layer_surface(
            out,
            SurfaceId(9012),
            LayerZ::Top,
            LayerAnchor::TOP_BAR,
            (0.0, 28.0),
            [0.0; 4],
            28.0,
            KeyboardInteractivity::None,
        );
        let effects = wm.drain_effects();
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, glyph_wm::WmEffect::ConfigureWindow { .. })),
            "toggling sidebar/top-bar in 3D must emit zero ConfigureWindow effects"
        );
        assert_eq!([wm.windows[&w1].pose, wm.windows[&w2].pose], poses_before);
        assert_eq!(
            [wm.windows[&w1].bounds, wm.windows[&w2].bounds],
            bounds_before
        );

        let wa_open = wm.working_area(out);
        let cam1 = compute_perspective_landing(&wm, out, vp, wa_open, &cfg, fov);
        assert_eq!(
            cam1.distance, cam0.distance,
            "3D perspective distance must remain bit-identical across sidebar/bar toggles"
        );
        assert_eq!((cam1.yaw, cam1.pitch), (cam0.yaw, cam0.pitch));
        assert!(
            (cam1.target.y - cam0.target.y).abs() < 1e-4
                && (cam1.target.z - cam0.target.z).abs() < 1e-4,
            "3D sidebar toggle must translate horizontally only: cam0={:?} cam1={:?}",
            cam0.target,
            cam1.target
        );
        assert!(
            cam1.target.x < cam0.target.x - 100.0,
            "left sidebar must shift camera target left to slide 3D scene right: {} vs {}",
            cam1.target.x,
            cam0.target.x
        );

        // Focused pane center projects right onto live working_area horizontal center (clearing dock).
        let win1 = &wm.windows[&w1];
        let w1_center = Vec3::new(
            win1.pose.translation.x + win1.bounds.width * 0.5,
            win1.pose.translation.y - win1.bounds.height * 0.5,
            win1.pose.translation.z,
        );
        let px = ndc_to_px(cam1.view_proj(vp).project_point3(w1_center), vp);
        assert!(
            (px.x - (wa_open.x + wa_open.width * 0.5)).abs() < 24.0,
            "focused 3D pane center ({px:?}) must land near live working_area center ({})",
            wa_open.x + wa_open.width * 0.5
        );

        // Returning to normal 2D Ortho immediately reconciles panes to live working_area.
        wm.dispatch(WmAction::SetProjection(CameraProjection::Ortho));
        assert_eq!(wm.layout_area(out), wm.working_area(out));
        assert!(wm.windows[&w1].bounds.width < bounds_before[0].width - 100.0);
    }

    #[test]
    fn floor_grid_alpha_fades_smoothly_across_ortho_straight_on_and_3d_tilt() {
        let cfg = ComposeConfig::default();
        let ortho = StageCamera {
            projection: CameraProjection::Ortho,
            yaw: 0.4,
            pitch: -0.4,
            ..StageCamera::default()
        };
        assert_eq!(
            compute_floor_grid_alpha(&ortho, &cfg),
            0.0,
            "Ortho projection must always report 0.0 floor grid alpha"
        );

        let straight_on = StageCamera {
            projection: CameraProjection::Perspective,
            yaw: 0.0,
            pitch: 0.0,
            ..StageCamera::default()
        };
        assert_eq!(
            compute_floor_grid_alpha(&straight_on, &cfg),
            0.0,
            "straight-on Frame-0 Perspective (yaw=0, pitch=0) must start at 0.0 alpha"
        );

        let full_yaw = cfg.perspective_yaw_deg.to_radians();
        let full_pitch = cfg.perspective_pitch_deg.to_radians();
        let mut prev = 0.0_f32;
        for step in 1..=20 {
            let frac = step as f32 / 20.0;
            let cam = StageCamera {
                projection: CameraProjection::Perspective,
                yaw: full_yaw * frac,
                pitch: full_pitch * frac,
                ..StageCamera::default()
            };
            let a = compute_floor_grid_alpha(&cam, &cfg);
            assert!(
                (0.0..=1.0).contains(&a) && a >= prev,
                "floor grid alpha must increase monotonically with tilt: step={step} prev={prev} a={a}"
            );
            prev = a;
        }
        assert!(
            (prev - 1.0).abs() < 1e-6,
            "full 3D landing tilt must reach 1.0 alpha, got {prev}"
        );

        // Near-unwound tilt (< 2e-4 rad) must already be below the compositor's 0.001 skip floor
        // so the floor grid vanishes smoothly BEFORE the Perspective -> Ortho handoff!
        let near_flat = StageCamera {
            projection: CameraProjection::Perspective,
            yaw: 2e-4,
            pitch: -2e-4,
            ..StageCamera::default()
        };
        assert!(
            compute_floor_grid_alpha(&near_flat, &cfg) < 0.001,
            "floor grid must fade below 0.001 before unwind handoff"
        );
    }

    #[test]
    fn perspective_ortho_equivalent_distance_matches_ortho_corners_to_subpixel_across_zooms() {
        let fov = StageCamera::default().fov_y;
        for (vp, zoom) in [
            ((1440.0, 900.0), 1.0_f32),
            ((1440.0, 900.0), 0.55),
            ((1440.0, 900.0), 0.18),
            ((3840.0, 2160.0), 0.18),
        ] {
            let target = Vec3::new(720.0, -450.0, 0.0);
            let ortho = StageCamera {
                projection: CameraProjection::Ortho,
                target,
                zoom,
                fov_y: fov,
                ..StageCamera::default()
            };
            let d = perspective_ortho_equivalent_distance(vp.1 / zoom, fov);
            let persp = StageCamera {
                projection: CameraProjection::Perspective,
                target,
                zoom: 1.0,
                yaw: 0.0,
                pitch: 0.0,
                distance: d,
                fov_y: fov,
                ..StageCamera::default()
            };
            assert!(
                (effective_camera_zoom(&persp, vp.1) - zoom).abs() < 1e-4,
                "effective zoom mismatch for vp={vp:?} zoom={zoom}: got {}",
                effective_camera_zoom(&persp, vp.1)
            );
            let vp_o = ortho.view_proj(vp);
            let vp_p = persp.view_proj(vp);
            for pt in [
                Vec3::new(target.x, target.y, 0.0),
                Vec3::new(target.x - 600.0, target.y + 350.0, 0.0),
                Vec3::new(target.x + 600.0, target.y - 350.0, 0.0),
            ] {
                let po = ndc_to_px(vp_o.project_point3(pt), vp);
                let pp = ndc_to_px(vp_p.project_point3(pt), vp);
                assert!(
                    (po - pp).length() < 1e-2,
                    "vp={vp:?} zoom={zoom}: Ortho {po:?} != Perspective {pp:?}"
                );
            }
        }
    }
}
