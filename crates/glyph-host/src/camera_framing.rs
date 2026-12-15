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

/// World-space XY center of the focused visible window on `output_id`, if any.
#[must_use]
fn focused_window_world_center(wm: &WmState, output_id: OutputId) -> Option<(f32, f32, f32)> {
    let wid = wm.seat.keyboard_focus?;
    let ws_id = wm.window_workspace.get(&wid)?;
    let ws = wm.workspaces.get(ws_id)?;
    if ws.output != output_id {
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

/// Compute `(target, zoom)` for Fit-All / Fit-Most 2D Orthographic Overview (`Mod+G`).
///
/// Fits the entire world bounding box of all visible windows on `output_id` inside `working_area`
/// (with [`FIT_ALL_MARGIN_FRAC`] breathing room so the dock never overlaps). When the content is
/// too large to fit above `min_zoom`, smoothly degrades to **Fit-Most** at `min_zoom`, keeping
/// the focused window inside view with zero wasted outer margin.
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

    let Some(bbox) = collect_output_window_bbox(wm, output_id) else {
        let cx = anchor.x + wa.x + wa.width * 0.5;
        let cy = anchor.y - wa.y - wa.height * 0.5;
        let zoom = FIT_ALL_MAX_ZOOM;
        return (
            ortho_target_for_working_area(cx, cy, anchor.z, logical_size, wa, zoom),
            zoom,
        );
    };

    let avail_w = (wa.width * (1.0 - 2.0 * FIT_ALL_MARGIN_FRAC)).max(1.0);
    let avail_h = (wa.height * (1.0 - 2.0 * FIT_ALL_MARGIN_FRAC)).max(1.0);
    let raw_zoom = (avail_w / bbox.width()).min(avail_h / bbox.height());
    let zoom = raw_zoom.clamp(min_z, FIT_ALL_MAX_ZOOM);

    let half_vis_w = avail_w / (2.0 * zoom);
    let half_vis_h = avail_h / (2.0 * zoom);
    let (focus_x, focus_y, focus_z) = focused_window_world_center(wm, output_id).unwrap_or((
        anchor.x + wa.x + wa.width * 0.5,
        anchor.y - wa.y - wa.height * 0.5,
        anchor.z,
    ));

    let cx = if bbox.width() <= 2.0 * half_vis_w {
        bbox.center_x()
    } else {
        focus_x.clamp(bbox.min_x + half_vis_w, bbox.max_x - half_vis_w)
    };
    let cy = if bbox.height() <= 2.0 * half_vis_h {
        bbox.center_y()
    } else {
        focus_y.clamp(bbox.min_y + half_vis_h, bbox.max_y - half_vis_h)
    };

    let target = ortho_target_for_working_area(cx, cy, focus_z, logical_size, wa, zoom);
    (target, zoom)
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

    let Some(bbox) = collect_output_window_bbox(wm, output_id) else {
        let cx = anchor.x + wa.x + wa.width * 0.5;
        let cy = anchor.y - wa.y - wa.height * 0.5;
        let d = (wa.height * 1.4 / (2.0 * half_tan)).clamp(PERSPECTIVE_MIN_DISTANCE, max_d);
        return (Vec3::new(cx, cy, anchor.z), d);
    };

    let wa_h_frac = (wa.height / vp_h).clamp(0.1, 1.0);
    let wa_aspect = (wa.width / vp_h).max(0.1);
    let margin = 1.0 / (1.0 - 2.0 * FIT_ALL_MARGIN_FRAC);
    let d_h = (bbox.height() * margin) / (2.0 * half_tan * wa_h_frac);
    let d_w = (bbox.width() * margin) / (2.0 * half_tan * wa_aspect);
    let distance = d_h.max(d_w).clamp(PERSPECTIVE_MIN_DISTANCE, max_d);

    let half_vis_h = distance * half_tan * wa_h_frac / margin;
    let half_vis_w = distance * half_tan * wa_aspect / margin;
    let (focus_x, focus_y, focus_z) = focused_window_world_center(wm, output_id).unwrap_or((
        anchor.x + wa.x + wa.width * 0.5,
        anchor.y - wa.y - wa.height * 0.5,
        anchor.z,
    ));

    let cx = if bbox.width() <= 2.0 * half_vis_w {
        bbox.center_x()
    } else {
        focus_x.clamp(bbox.min_x + half_vis_w, bbox.max_x - half_vis_w)
    };
    let cy = if bbox.height() <= 2.0 * half_vis_h {
        bbox.center_y()
    } else {
        focus_y.clamp(bbox.min_y + half_vis_h, bbox.max_y - half_vis_h)
    };

    let wa_cx = wa.x + wa.width * 0.5;
    let vp_cx = vp_w * 0.5;
    let world_per_px = (2.0 * distance * half_tan) / vp_h;
    let dock_shift_x = (wa_cx - vp_cx) * world_per_px / yaw.cos().abs().max(0.3);
    let _ = pitch;
    (Vec3::new(cx - dock_shift_x, cy, focus_z), distance)
}

/// Compute the default 3D Perspective landing camera (`Mod+3` / `Mod+P` and `Mod+0` reset in 3D):
///
/// - Eye positioned **above** (`pitch < 0`) and **to the right** (`yaw > 0`), looking **down and
///   to the left** across the workspace grid.
/// - Pulled back to frame `cfg.perspective_rows` (~3–4 rows × ~2–3 columns) cleanly around the
///   active workspace, biased vertically toward populated rows so Row 0 doesn't waste half the
///   frame on empty sky, and shifted horizontally to clear the dock exclusive zone.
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

/// Compute the smart perspective `target` for `output_id` at an arbitrary `(yaw, pitch, distance)`
/// so manual `Alt+drag` orbit can keep its custom angle/distance while still tracking the active
/// workspace cluster cleanly.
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
    let focus_x = focused_window_world_center(wm, output_id).map_or(active_cx, |(fx, _, _)| fx);

    // Bias both horizontal and vertical targets toward the populated workspace cluster so being on
    // Row 0 / Col 0 with rows below and columns to the right frames the populated grid cleanly
    // inside `working_area` instead of leaving void on one side and clipping the other.
    let (cx, cy) = if let Some(bbox) = collect_output_window_bbox(wm, output_id) {
        let wa_aspect = (wa.width / vp_h).max(0.1);
        let half_vis_x = (distance * half_tan * wa_aspect) / yaw.cos().abs().max(0.25);
        let cx = if bbox.width() <= 2.0 * half_vis_x {
            bbox.center_x()
        } else {
            let margin_x = half_vis_x * 0.72;
            let lo = bbox.min_x + margin_x;
            let hi = bbox.max_x - margin_x;
            if lo <= hi {
                focus_x.clamp(lo, hi)
            } else {
                bbox.center_x()
            }
        };

        let half_vis_y = (distance * half_tan) / pitch.cos().abs().max(0.25);
        let cy = if bbox.height() <= 2.0 * half_vis_y {
            bbox.center_y()
        } else {
            let margin_y = half_vis_y * 0.72;
            let lo = bbox.min_y + margin_y;
            let hi = bbox.max_y - margin_y;
            if lo <= hi {
                active_cy.clamp(lo, hi)
            } else {
                bbox.center_y()
            }
        };
        (cx, cy)
    } else {
        (active_cx, active_cy)
    };

    let wa_cx = wa.x + wa.width * 0.5;
    let vp_cx = vp_w * 0.5;
    let world_per_px = (2.0 * distance.max(10.0) * half_tan) / vp_h;
    let dock_shift_x = (wa_cx - vp_cx) * world_per_px / yaw.cos().abs().max(0.3);

    Vec3::new(cx - dock_shift_x, cy, anchor.z)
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

        // Because we're on row 0 with 4 populated rows below, target.y must bias downward below row 0's center!
        let row0_anchor = wm.active_output_anchor(out).unwrap();
        let row0_center_y = row0_anchor.y - wa.height * 0.5;
        assert!(
            cam.target.y < row0_center_y - 100.0,
            "target.y ({}) should bias below row 0 center ({row0_center_y}) into populated cluster",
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
}
