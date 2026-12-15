//! Pure, deterministic camera framing math for Stage's Fit-All / Fit-Most Overview (`Mod+G`)
//! and 3D Perspective landing (`Mod+3` / `Mod+P`).
//!
//! Coordinates match `glyph_wm` and `glyph_compose`: right-handed world (`+X` right, `+Y` up,
//! `+Z` toward viewer), top-left logical screen pixels (`+Y` down).

use glam::Vec3;
use glyph_compose::StageCamera;
use glyph_wm::{CameraProjection, OutputId, Rect2D, WmState};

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

    #[must_use]
    pub fn center_x(&self) -> f32 {
        (self.min_x + self.max_x) * 0.5
    }

    #[must_use]
    pub fn center_y(&self) -> f32 {
        (self.min_y + self.max_y) * 0.5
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

/// Distance at which a straight-on perspective camera (`yaw = 0`, `pitch = 0`) frames exactly
/// `logical_h` world units vertically — used to seed the `Ortho -> Perspective` fly-out transition
/// cleanly from 1:1 view without a harsh jump.
#[must_use]
pub fn perspective_ortho_equivalent_distance(logical_h: f32, fov_y: f32) -> f32 {
    let h = logical_h.max(1.0);
    let half_tan = (fov_y.clamp(0.05, 3.0) * 0.5).tan().max(1e-3);
    (h / (2.0 * half_tan)).clamp(150.0, PERSPECTIVE_FIT_ALL_MAX_DISTANCE)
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
/// Anchors directly on the active workspace's viewport items `(active_cx, active_cy)` centered
/// symmetrically inside `working_area` (clearing the left/right dock). At `zoom = 1.0` this
/// reduces identically to pixel-exact `1:1` mapping; in `Mod+O` overview it frames the active
/// viewport items with neighboring rows/columns visible, keeps non-active rows stationary when
/// sliding the active row, and smoothly tracks workspace switches.
#[must_use]
pub fn compute_ortho_camera(
    wm: &WmState,
    output_id: OutputId,
    logical_size: (f32, f32),
    working_area: Rect2D,
    overview: bool,
    overview_zoom: f32,
) -> (Vec3, f32) {
    let anchor = wm.active_output_anchor(output_id).unwrap_or(Vec3::ZERO);
    let wa = if working_area.width > 1.0 && working_area.height > 1.0 {
        working_area
    } else {
        Rect2D::new(0.0, 0.0, logical_size.0.max(1.0), logical_size.1.max(1.0))
    };
    let zoom = if overview {
        overview_zoom.clamp(0.15, 0.95)
    } else {
        1.0
    };
    let active_cx = anchor.x + wa.x + wa.width * 0.5;
    let active_cy = anchor.y - wa.y - wa.height * 0.5;
    let target =
        ortho_target_for_working_area(active_cx, active_cy, anchor.z, logical_size, wa, zoom);
    (target, zoom)
}

/// Compute `(target, zoom)` for Fit-All / Fit-Most 2D Orthographic Overview (`Mod+G`).
///
/// Anchors horizontal focus stably on the viewport center `active_cx` and sizes zoom against the
/// `view_offset`-invariant unscrolled extent around `active_cx`, so sliding any single row
/// horizontally never drifts `camera.target.x` or `zoom` and never moves other rows on screen.
/// Vertically tracks `active_cy` within the Fit-All / Fit-Most bounds so switching workspaces
/// glides cleanly toward the active row whenever Fit-Most or vertical slack applies.
#[must_use]
pub fn compute_fit_all_ortho(
    wm: &WmState,
    output_id: OutputId,
    logical_size: (f32, f32),
    working_area: Rect2D,
    min_zoom: f32,
) -> (Vec3, f32) {
    let anchor = wm.active_output_anchor(output_id).unwrap_or(Vec3::ZERO);
    let wa = if working_area.width > 1.0 && working_area.height > 1.0 {
        working_area
    } else {
        Rect2D::new(0.0, 0.0, logical_size.0.max(1.0), logical_size.1.max(1.0))
    };
    let min_z = min_zoom.clamp(0.08, FIT_ALL_MAX_ZOOM);
    let active_cx = anchor.x + wa.x + wa.width * 0.5;
    let active_cy = anchor.y - wa.y - wa.height * 0.5;

    let Some(bbox) = collect_output_unscrolled_bbox(wm, output_id) else {
        let zoom = FIT_ALL_MAX_ZOOM;
        return (
            ortho_target_for_working_area(active_cx, active_cy, anchor.z, logical_size, wa, zoom),
            zoom,
        );
    };

    let avail_w = (wa.width * (1.0 - 2.0 * FIT_ALL_MARGIN_FRAC)).max(1.0);
    let avail_h = (wa.height * (1.0 - 2.0 * FIT_ALL_MARGIN_FRAC)).max(1.0);
    let max_half_x = (bbox.max_x - active_cx)
        .abs()
        .max((active_cx - bbox.min_x).abs())
        .max(wa.width * 0.5);
    let span_x = (2.0 * max_half_x).max(1.0);
    let raw_zoom = (avail_w / span_x).min(avail_h / bbox.height());
    let zoom = raw_zoom.clamp(min_z, FIT_ALL_MAX_ZOOM);

    let half_vis_h = avail_h / (2.0 * zoom);
    let (lo_y, hi_y) = if bbox.height() <= 2.0 * half_vis_h {
        (bbox.max_y - half_vis_h, bbox.min_y + half_vis_h)
    } else {
        (bbox.min_y + half_vis_h, bbox.max_y - half_vis_h)
    };
    let cy = active_cy.clamp(lo_y, hi_y);

    let target = ortho_target_for_working_area(active_cx, cy, anchor.z, logical_size, wa, zoom);
    (target, zoom)
}

/// Compute `(target, distance)` for Fit-All / Fit-Most when triggered in 3D Perspective mode,
/// preserving `(yaw, pitch, fov_y)` with `view_offset`-invariant horizontal framing so sliding
/// one row never shifts other rows.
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
    let anchor = wm.active_output_anchor(output_id).unwrap_or(Vec3::ZERO);
    let vp_w = logical_size.0.max(1.0);
    let vp_h = logical_size.1.max(1.0);
    let wa = if working_area.width > 1.0 && working_area.height > 1.0 {
        working_area
    } else {
        Rect2D::new(0.0, 0.0, vp_w, vp_h)
    };
    let half_tan = (fov_y.clamp(0.05, 3.0) * 0.5).tan().max(1e-3);
    let min_z = min_zoom.clamp(0.08, FIT_ALL_MAX_ZOOM);
    let max_d = (vp_h / (2.0 * half_tan * min_z)).clamp(2500.0, PERSPECTIVE_FIT_ALL_MAX_DISTANCE);
    let active_cx = anchor.x + wa.x + wa.width * 0.5;
    let active_cy = anchor.y - wa.y - wa.height * 0.5;
    let wa_cx = wa.x + wa.width * 0.5;
    let vp_cx = vp_w * 0.5;

    let Some(bbox) = collect_output_unscrolled_bbox(wm, output_id) else {
        let d = (wa.height * 1.4 / (2.0 * half_tan)).clamp(PERSPECTIVE_MIN_DISTANCE, max_d);
        let world_per_px = (2.0 * d * half_tan) / vp_h;
        let dock_shift_x = (wa_cx - vp_cx) * world_per_px / yaw.cos().abs().max(0.3);
        return (Vec3::new(active_cx - dock_shift_x, active_cy, anchor.z), d);
    };

    let wa_h_frac = (wa.height / vp_h).clamp(0.1, 1.0);
    let wa_aspect = (wa.width / vp_h).max(0.1);
    let margin = 1.0 / (1.0 - 2.0 * FIT_ALL_MARGIN_FRAC);
    let max_half_x = (bbox.max_x - active_cx)
        .abs()
        .max((active_cx - bbox.min_x).abs())
        .max(wa.width * 0.5);
    let span_x = (2.0 * max_half_x).max(1.0);
    let d_h = (bbox.height() * margin) / (2.0 * half_tan * wa_h_frac);
    let d_w = (span_x * margin) / (2.0 * half_tan * wa_aspect);
    let distance = d_h.max(d_w).clamp(PERSPECTIVE_MIN_DISTANCE, max_d);

    let half_vis_h = distance * half_tan * wa_h_frac / margin;
    let (lo_y, hi_y) = if bbox.height() <= 2.0 * half_vis_h {
        (bbox.max_y - half_vis_h, bbox.min_y + half_vis_h)
    } else {
        (bbox.min_y + half_vis_h, bbox.max_y - half_vis_h)
    };
    let cy = active_cy.clamp(lo_y, hi_y);

    let world_per_px = (2.0 * distance * half_tan) / vp_h;
    let dock_shift_x = (wa_cx - vp_cx) * world_per_px / yaw.cos().abs().max(0.3);
    let _ = pitch;
    (Vec3::new(active_cx - dock_shift_x, cy, anchor.z), distance)
}

/// Compute the default 3D Perspective landing camera (`Mod+3` / `Mod+P` and `Mod+0` reset in 3D):
///
/// - Eye positioned **above** (`pitch < 0`) and **to the right** (`yaw > 0`), looking **down and
///   to the left** across the workspace grid.
/// - Pulled back to frame `cfg.perspective_rows` (~3–4 rows × ~2–3 columns) focused directly on
///   the active workspace's viewport items and shifted horizontally to clear the dock exclusive
///   zone, so sliding the active row never moves other rows and switching workspaces glides
///   smoothly to the active row.
#[must_use]
pub fn compute_perspective_landing(
    wm: &WmState,
    output_id: OutputId,
    logical_size: (f32, f32),
    working_area: Rect2D,
    cfg: &ComposeConfig,
    fov_y: f32,
) -> StageCamera {
    let vp_w = logical_size.0.max(1.0);
    let vp_h = logical_size.1.max(1.0);
    let wa = if working_area.width > 1.0 && working_area.height > 1.0 {
        working_area
    } else {
        Rect2D::new(0.0, 0.0, vp_w, vp_h)
    };
    let yaw = cfg.perspective_yaw_deg.clamp(-75.0, 75.0).to_radians();
    let pitch = cfg.perspective_pitch_deg.clamp(-75.0, 75.0).to_radians();
    let rows = cfg.perspective_rows.clamp(1.0, 8.0);
    let fov = fov_y.clamp(0.05, 3.0);
    let half_tan = (fov * 0.5).tan().max(1e-3);

    let row_pitch = (wa.height + wm.workspace_y_spacing).max(1.0);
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

/// Compute the viewport-focused 3D perspective `target` for `output_id` at `(yaw, pitch, distance)`.
///
/// Anchors directly on the active workspace's viewport center `(active_cx, active_cy, anchor.z)`
/// shifted to clear the dock exclusive zone (`working_area`). Independent of every workspace's
/// horizontal `view_offset` so sliding one row never drifts the camera or moves other rows, while
/// switching workspaces glides smoothly to keep the active workspace's viewport items centered.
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
    let anchor = wm.active_output_anchor(output_id).unwrap_or(Vec3::ZERO);
    let vp_w = logical_size.0.max(1.0);
    let vp_h = logical_size.1.max(1.0);
    let wa = if working_area.width > 1.0 && working_area.height > 1.0 {
        working_area
    } else {
        Rect2D::new(0.0, 0.0, vp_w, vp_h)
    };
    let half_tan = (fov_y.clamp(0.05, 3.0) * 0.5).tan().max(1e-3);

    let active_cx = anchor.x + wa.x + wa.width * 0.5;
    let active_cy = anchor.y - wa.y - wa.height * 0.5;

    let wa_cx = wa.x + wa.width * 0.5;
    let vp_cx = vp_w * 0.5;
    let world_per_px = (2.0 * distance.max(10.0) * half_tan) / vp_h;
    let dock_shift_x = (wa_cx - vp_cx) * world_per_px / yaw.cos().abs().max(0.3);
    let _ = pitch;

    Vec3::new(active_cx - dock_shift_x, active_cy, anchor.z)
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
        let mut sid = 1u64;
        // Build 3 rows x 3 columns (each 50% width so each row overflows and scrolls horizontally).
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
}
