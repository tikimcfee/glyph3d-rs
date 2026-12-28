//! Pure 3D/2D ray casting, floating-window hit testing, workspace strip projection,
//! and constraint-clamped floating resize geometry.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::slice;

use glam::Vec2;
use glyph_compose::StageCamera;
use glyph_ui::UiDrawList;
use glyph_wm::state::{FLOAT_MIN_HEIGHT, FLOAT_MIN_WIDTH};
use glyph_wm::{
    CameraProjection, NavigationMode, OutputId, Ray3D, Rect2D, SplitGutter, WindowId, WmState,
    WorkspaceId,
};

use super::types::{ResizeEdge, RESIZE_BORDER_PX, TOP_RESIZE_BORDER_PX};
use crate::input::HudHitRegion;

/// Result of ray-hitting the front-most visible floating window on an output.
#[derive(Clone, Copy, Debug)]
pub(super) struct FloatingHit {
    pub window: WindowId,
    pub local: Vec2,
    pub width: f32,
    pub height: f32,
}

/// Immutable pointer, camera, and WM query inputs bundled for drag/hit geometry helpers.
#[derive(Clone, Copy)]
pub(super) struct PointerContext<'a> {
    pub output: OutputId,
    pub screen_px: Vec2,
    pub viewport: (f32, f32),
    pub camera: &'a StageCamera,
    pub wm: &'a WmState,
}

impl<'a> PointerContext<'a> {
    pub(super) fn new(
        output: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &'a StageCamera,
        wm: &'a WmState,
    ) -> Self {
        Self {
            output,
            screen_px,
            viewport,
            camera,
            wm,
        }
    }

    pub(super) fn screen_ray(&self) -> Ray3D {
        self.camera.screen_ray(self.screen_px, self.viewport)
    }

    pub(super) fn world_delta_from(&self, start_screen_px: Vec2, plane_z: f32) -> Option<Vec2> {
        let start_w = ray_on_z_plane(
            self.camera.screen_ray(start_screen_px, self.viewport),
            plane_z,
        )?;
        let cur_w = ray_on_z_plane(self.screen_ray(), plane_z)?;
        Some(cur_w - start_w)
    }

    /// Compute the pointer's offset from `win_pose`'s top-left world XY (`+Y` down) on `plane_z`.
    pub(super) fn floating_grab_offset(
        &self,
        win_pose: glam::Vec3,
        plane_z: f32,
        fallback: Vec2,
    ) -> Vec2 {
        let Some(hit_ydown) = ray_on_z_plane(self.screen_ray(), plane_z) else {
            return fallback;
        };
        hit_ydown - Vec2::new(win_pose.x, -win_pose.y)
    }

    /// Resolve the destination workspace and output-local `(x, y)` for dragging floating `window`
    /// across viewports in zoomed-out Overview or 3D Perspective mode.
    pub(super) fn floating_target_in_workspace(
        &self,
        window: WindowId,
        grab_offset: Vec2,
        fallback_plane_z: f32,
    ) -> Option<(WorkspaceId, Vec2)> {
        let (target_ws, _) = self.screen_to_workspace_strip()?;
        let ws = self.wm.workspaces.get(&target_ws)?;
        let la = self.wm.layout_area(self.output);
        let on_target = self.wm.window_workspace.get(&window) == Some(&target_ws);
        let target_z = if on_target {
            self.wm
                .windows
                .get(&window)
                .map_or(fallback_plane_z, |w| w.pose.translation.z)
        } else {
            ws.world_origin.z
                + self.wm.floating_z_lift
                + ws.floating.len() as f32 * self.wm.floating_z_step
        };
        let cur_world_ydown = ray_on_z_plane(self.screen_ray(), target_z)?;
        let desired_win_ydown = cur_world_ydown - grab_offset;
        let anchor_x = ws.world_origin.x - la.x;
        let anchor_y = ws.world_origin.y + la.y;
        let vp_x_off = match self.wm.navigation_mode {
            NavigationMode::CameraPan => ws.view_offset,
            NavigationMode::RowSlide => 0.0,
        };
        let x = desired_win_ydown.x - anchor_x - vp_x_off;
        let y = desired_win_ydown.y + anchor_y;
        Some((target_ws, Vec2::new(x, y)))
    }

    pub(super) fn hit_topmost_floating(&self) -> Option<FloatingHit> {
        let out = self.wm.outputs.get(&self.output)?;
        let ray = self.screen_ray();
        let workspaces: &[WorkspaceId] =
            if out.overview || self.wm.projection == CameraProjection::Perspective {
                &out.workspaces
            } else {
                slice::from_ref(&out.active_workspace)
            };

        let mut best: Option<(f32, FloatingHit)> = None;
        for &ws_id in workspaces {
            let Some(ws) = self.wm.workspaces.get(&ws_id) else {
                continue;
            };
            // Front-most floating window sits at the end of `ws.floating`.
            for &id in ws.floating.iter().rev() {
                let Some(win) = self.wm.windows.get(&id).filter(|w| w.visible) else {
                    continue;
                };
                // Match `WmState::hit_test_ray` slot-clipped bounds so hit-testing agrees with rendering.
                let hit_bounds = if win.local_rect.width > 0.0 && win.local_rect.height > 0.0 {
                    glyph_wm::Bounds3D::volume(
                        win.bounds.width.min(win.local_rect.width),
                        win.bounds.height.min(win.local_rect.height),
                        win.bounds.depth,
                    )
                } else {
                    win.bounds
                };
                let Some((dist, local)) = ray.intersect_slab_front(win.pose, hit_bounds) else {
                    continue;
                };
                if best.is_none_or(|(best_d, _)| dist < best_d) {
                    best = Some((
                        dist,
                        FloatingHit {
                            window: id,
                            local,
                            width: hit_bounds.width,
                            height: hit_bounds.height,
                        },
                    ));
                }
            }
        }
        best.map(|(_, hit)| hit)
    }

    pub(super) fn screen_to_output_local(&self) -> Option<(WorkspaceId, Vec2)> {
        let out = self.wm.outputs.get(&self.output)?;
        let ws_id = out.active_workspace;
        let ws = self.wm.workspaces.get(&ws_id)?;
        let la = self.wm.layout_area(self.output);
        let ray = self.screen_ray();
        let world_ydown = ray_on_z_plane(ray, ws.world_origin.z)?;
        let pan_offset = match self.wm.navigation_mode {
            NavigationMode::CameraPan => ws.view_offset,
            NavigationMode::RowSlide => 0.0,
        };
        let local_x = la.x + (world_ydown.x - ws.world_origin.x) - pan_offset;
        let local_y = la.y + (world_ydown.y + ws.world_origin.y);
        Some((ws_id, Vec2::new(local_x, local_y)))
    }

    pub(super) fn hit_split_gutter(&self) -> Option<(WorkspaceId, Vec2, SplitGutter)> {
        let (ws_id, local_px) = self.screen_to_output_local()?;
        let gutter = self.wm.hit_test_split_gutter(self.output, local_px)?;
        Some((ws_id, local_px, gutter))
    }

    pub(super) fn screen_to_workspace_strip(&self) -> Option<(WorkspaceId, Vec2)> {
        let out = self.wm.outputs.get(&self.output)?;
        let ray = self.screen_ray();
        let la = self.wm.layout_area(self.output);

        let scroll_x_for = |view_offset: f32| match self.wm.navigation_mode {
            NavigationMode::CameraPan => 0.0,
            NavigationMode::RowSlide => view_offset,
        };

        if out.overview || self.wm.projection == CameraProjection::Perspective {
            let layout_input = self.wm.layout_input(self.output);
            let mut best: Option<(f32, f32, WorkspaceId, Vec2)> = None;
            for &ws_id in &out.workspaces {
                let Some(ws) = self.wm.workspaces.get(&ws_id) else {
                    continue;
                };
                let Some(world_ydown) = ray_on_z_plane(ray, ws.world_origin.z) else {
                    continue;
                };
                let world_rel_x = world_ydown.x - ws.world_origin.x;
                let strip_x = world_rel_x + scroll_x_for(ws.view_offset);
                let strip_y = world_ydown.y + ws.world_origin.y;
                let content_w = ws.layout.content_width(layout_input);
                let (x_min, x_max) = match self.wm.navigation_mode {
                    NavigationMode::CameraPan => (0.0, content_w.max(la.width)),
                    NavigationMode::RowSlide => (
                        (-ws.view_offset).min(0.0),
                        (content_w - ws.view_offset).max(la.width),
                    ),
                };
                let x_dist = if world_rel_x < x_min {
                    x_min - world_rel_x
                } else if world_rel_x > x_max {
                    world_rel_x - x_max
                } else {
                    0.0
                };
                let y_dist = if strip_y < 0.0 {
                    -strip_y
                } else if strip_y > la.height {
                    strip_y - la.height
                } else {
                    0.0
                };
                let dist_sq = x_dist * x_dist + y_dist * y_dist;
                let center_x_dist = (world_rel_x - 0.5 * (x_min + x_max)).abs();
                if best.is_none_or(|(bd, bc, ..)| {
                    dist_sq < bd - 1e-3 || ((dist_sq - bd).abs() <= 1e-3 && center_x_dist < bc)
                }) {
                    best = Some((dist_sq, center_x_dist, ws_id, Vec2::new(strip_x, strip_y)));
                }
            }
            if let Some((_, _, ws_id, pt)) = best {
                return Some((ws_id, pt));
            }
        }

        let ws_id = out.active_workspace;
        if let Some(ws) = self.wm.workspaces.get(&ws_id) {
            if let Some(world_ydown) = ray_on_z_plane(ray, ws.world_origin.z) {
                return Some((
                    ws_id,
                    Vec2::new(
                        world_ydown.x - ws.world_origin.x + scroll_x_for(ws.view_offset),
                        world_ydown.y + ws.world_origin.y,
                    ),
                ));
            }
        }
        self.wm.screen_to_strip(self.output, self.screen_px)
    }
}

pub(super) fn edge_at_local(
    local: Vec2,
    width: f32,
    height: f32,
    has_titlebar: bool,
) -> Option<ResizeEdge> {
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    let top_border = if has_titlebar {
        TOP_RESIZE_BORDER_PX
    } else {
        RESIZE_BORDER_PX
    };
    let mut near_w = local.x <= RESIZE_BORDER_PX;
    let mut near_e = local.x >= width - RESIZE_BORDER_PX;
    if near_w && near_e {
        if local.x <= width - local.x {
            near_e = false;
        } else {
            near_w = false;
        }
    }
    let mut near_n = local.y <= top_border;
    let mut near_s = local.y >= height - RESIZE_BORDER_PX;
    if near_n && near_s {
        if local.y <= height - local.y {
            near_s = false;
        } else {
            near_n = false;
        }
    }
    match (near_w, near_e, near_n, near_s) {
        (true, false, true, false) => Some(ResizeEdge::NW),
        (false, true, true, false) => Some(ResizeEdge::NE),
        (true, false, false, true) => Some(ResizeEdge::SW),
        (false, true, false, true) => Some(ResizeEdge::SE),
        (true, false, false, false) => Some(ResizeEdge::W),
        (false, true, false, false) => Some(ResizeEdge::E),
        (false, false, true, false) => Some(ResizeEdge::N),
        (false, false, false, true) => Some(ResizeEdge::S),
        _ => None,
    }
}

/// Pick a natural resize edge/corner when initiating `Mod+Right-press` anywhere inside a floating
/// window (3×3 zone grid, defaulting to bottom-right `SE` in the center).
pub(super) fn edge_for_mod_right_press(local: Vec2, width: f32, height: f32) -> ResizeEdge {
    let left = local.x < width / 3.0;
    let right = local.x > width * (2.0 / 3.0);
    let top = local.y < height / 3.0;
    let bottom = local.y > height * (2.0 / 3.0);
    match (left, right, top, bottom) {
        (true, false, true, false) => ResizeEdge::NW,
        (false, true, true, false) => ResizeEdge::NE,
        (true, false, false, true) => ResizeEdge::SW,
        (false, true, false, true) => ResizeEdge::SE,
        (true, false, false, false) => ResizeEdge::W,
        (false, true, false, false) => ResizeEdge::E,
        (false, false, true, false) => ResizeEdge::N,
        (false, false, false, true) => ResizeEdge::S,
        _ => ResizeEdge::SE,
    }
}

pub(super) fn ray_on_z_plane(ray: Ray3D, plane_z: f32) -> Option<Vec2> {
    if ray.dir.z.abs() < 1e-6 {
        return None;
    }
    let t = (plane_z - ray.origin.z) / ray.dir.z;
    if !t.is_finite() || t < 0.0 {
        return None;
    }
    let world = ray.origin + ray.dir * t;
    Some(Vec2::new(world.x, -world.y))
}

pub(super) fn hits_hud(hud_layers: &[HudHitRegion], screen_px: Vec2) -> bool {
    hud_layers.iter().any(|h| h.rect.contains(screen_px))
}

#[inline]
fn is_titlebar_button_hit_id(id: &str) -> bool {
    id.starts_with("close:")
        || id.starts_with("tab:")
        || id.starts_with("titlebar:pin:")
        || id.starts_with(glyph_ui::TITLEBAR_ZLAYER_HIT_PREFIX)
        || id.starts_with(glyph_ui::TITLEBAR_ZCHAT_HIT_PREFIX)
        || id.starts_with(glyph_ui::TITLEBAR_ZPOP_HIT_PREFIX)
        || id.starts_with(glyph_ui::TITLEBAR_ZRESTACK_HIT_PREFIX)
}

pub(super) fn is_titlebar_button<D: Borrow<UiDrawList>>(
    title_bars: &HashMap<WindowId, D>,
    win_id: WindowId,
    local_pos: Vec2,
) -> bool {
    title_bars
        .get(&win_id)
        .and_then(|dl| dl.borrow().hit_test(local_pos.x, local_pos.y))
        .is_some_and(is_titlebar_button_hit_id)
}

/// Returns `true` when `local_pos` lies on the window's draggable `titlebar:` handle (excluding
/// close/tab/pin/Z-stack buttons and any leading cutout reserved for native macOS window traffic
/// lights). Falls back to `true` when no built `UiDrawList` was supplied (headless tests).
pub(super) fn is_titlebar_drag_handle<D: Borrow<UiDrawList>>(
    title_bars: &HashMap<WindowId, D>,
    win_id: WindowId,
    local_pos: Vec2,
) -> bool {
    match title_bars.get(&win_id) {
        Some(dl) => dl
            .borrow()
            .hit_test(local_pos.x, local_pos.y)
            .is_some_and(|id| id.starts_with("titlebar:") && !is_titlebar_button_hit_id(id)),
        None => true,
    }
}

/// Compute resized floating rect from `start_rect` and `delta` while honoring window constraints,
/// output bounds, and anchoring the opposite edge/corner when dragging West or North edges.
pub(super) fn compute_resized_rect(
    start_rect: Rect2D,
    edge: ResizeEdge,
    delta: Vec2,
    wm: &WmState,
    window: WindowId,
    output: OutputId,
) -> Rect2D {
    let out_size = wm
        .outputs
        .get(&output)
        .map_or((1600.0, 1000.0), |o| o.logical_size);
    let out_max_w = out_size.0.max(FLOAT_MIN_WIDTH);
    let out_max_h = out_size.1.max(FLOAT_MIN_HEIGHT);
    let constraints = wm
        .windows
        .get(&window)
        .map(|w| w.constraints)
        .unwrap_or_default();
    let chrome = wm.titlebar_height().max(0.0);

    let min_w = constraints.min_width.max(FLOAT_MIN_WIDTH).min(out_max_w);
    let min_h = (constraints.min_height + chrome)
        .max(FLOAT_MIN_HEIGHT)
        .min(out_max_h);
    let max_w = constraints
        .max_width
        .unwrap_or(out_max_w)
        .min(out_max_w)
        .max(min_w);
    let max_h = constraints
        .max_height
        .map(|mh| mh + chrome)
        .unwrap_or(out_max_h)
        .min(out_max_h)
        .max(min_h);

    let wa = wm.working_area(output);
    let max_north_h = if edge.has_north() {
        (start_rect.bottom() - wa.y).max(min_h).min(max_h)
    } else {
        max_h
    };
    let h_cap = if edge.has_north() { max_north_h } else { max_h };
    let raw_w = if edge.has_east() {
        (start_rect.width + delta.x).clamp(min_w, max_w)
    } else if edge.has_west() {
        (start_rect.width - delta.x).clamp(min_w, max_w)
    } else {
        start_rect.width
    };
    let raw_h = if edge.has_south() {
        (start_rect.height + delta.y).clamp(min_h, max_h)
    } else if edge.has_north() {
        (start_rect.height - delta.y).clamp(min_h, max_north_h)
    } else {
        start_rect.height
    };

    let (clamped_w, mut clamped_h) = constraints.clamp_size_with_chrome_inset(raw_w, raw_h, chrome);
    if clamped_h < FLOAT_MIN_HEIGHT {
        if let Some(sy) = constraints.step_y.filter(|&s| s.is_finite() && s > 0.0) {
            let needed_content = (FLOAT_MIN_HEIGHT - chrome).max(constraints.min_height);
            let snapped_up = (needed_content / sy).ceil() * sy;
            let within_max = constraints
                .max_height
                .is_none_or(|mh| snapped_up <= mh.max(constraints.min_height));
            if within_max && snapped_up + chrome <= h_cap {
                clamped_h = snapped_up + chrome;
            }
        }
    }
    let final_w = if edge.has_east() || edge.has_west() {
        clamped_w.clamp(FLOAT_MIN_WIDTH.min(max_w), max_w)
    } else {
        start_rect.width
    };
    let final_h = if edge.has_north() {
        clamped_h.clamp(FLOAT_MIN_HEIGHT.min(max_north_h), max_north_h)
    } else if edge.has_south() {
        clamped_h.clamp(FLOAT_MIN_HEIGHT.min(max_h), max_h)
    } else {
        start_rect.height
    };

    let x = if edge.has_west() {
        start_rect.right() - final_w
    } else {
        start_rect.x
    };
    let y = if edge.has_north() {
        start_rect.bottom() - final_h
    } else {
        start_rect.y
    };

    Rect2D::new(x, y, final_w, final_h)
}

#[cfg(test)]
pub(super) fn hit_split_gutter(
    wm: &WmState,
    output_id: OutputId,
    screen_px: Vec2,
    viewport: (f32, f32),
    camera: &StageCamera,
) -> Option<(WorkspaceId, Vec2, SplitGutter)> {
    PointerContext::new(output_id, screen_px, viewport, camera, wm).hit_split_gutter()
}

#[cfg(test)]
pub(super) fn screen_to_workspace_strip(
    wm: &WmState,
    output_id: OutputId,
    screen_px: Vec2,
    viewport: (f32, f32),
    camera: &StageCamera,
) -> Option<(WorkspaceId, Vec2)> {
    PointerContext::new(output_id, screen_px, viewport, camera, wm).screen_to_workspace_strip()
}

#[cfg(test)]
mod tests {
    use glyph_ui::{
        UiHitBox, TITLEBAR_ZCHAT_HIT_PREFIX, TITLEBAR_ZLAYER_HIT_PREFIX, TITLEBAR_ZPOP_HIT_PREFIX,
        TITLEBAR_ZRESTACK_HIT_PREFIX,
    };

    use super::*;

    #[test]
    fn z_stack_titlebar_chips_are_buttons_and_never_drag_handles() {
        let win_id = WindowId(7);
        let mut dl = UiDrawList::new(600.0, 28.0);
        dl.hit_boxes.push(UiHitBox {
            id: "titlebar:7".to_owned(),
            rect: [0.0, 0.0, 600.0, 28.0],
        });
        let buttons = [
            (format!("{TITLEBAR_ZLAYER_HIT_PREFIX}7"), 100.0),
            (format!("{TITLEBAR_ZCHAT_HIT_PREFIX}7"), 160.0),
            (format!("{TITLEBAR_ZPOP_HIT_PREFIX}7"), 220.0),
            (format!("{TITLEBAR_ZRESTACK_HIT_PREFIX}7"), 280.0),
            ("close:7".to_owned(), 560.0),
            ("tab:7".to_owned(), 340.0),
            ("titlebar:pin:7".to_owned(), 400.0),
        ];
        for (id, x) in &buttons {
            dl.hit_boxes.push(UiHitBox {
                id: id.clone(),
                rect: [*x, 2.0, 48.0, 24.0],
            });
        }
        let mut bars = HashMap::new();
        bars.insert(win_id, dl);

        // Bare titlebar area is draggable and not a button.
        let handle_pt = Vec2::new(40.0, 14.0);
        assert!(!is_titlebar_button(&bars, win_id, handle_pt));
        assert!(is_titlebar_drag_handle(&bars, win_id, handle_pt));

        // Every Z-stack chip (and close/tab/pin) is a button and never starts a drag.
        for (id, x) in &buttons {
            let pt = Vec2::new(*x + 12.0, 14.0);
            assert!(
                is_titlebar_button(&bars, win_id, pt),
                "{id} must be recognized as a titlebar button"
            );
            assert!(
                !is_titlebar_drag_handle(&bars, win_id, pt),
                "{id} must never initiate a titlebar drag"
            );
        }
    }
}
