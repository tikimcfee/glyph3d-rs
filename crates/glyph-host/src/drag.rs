//! Mouse drag & resize state machine: titlebar drag-to-reorder columns and drag-into-tabs
//! (with live `ComposeFrame::drag_hint`), plus floating window move and 8-edge resize.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::slice;
use std::time::{Duration, Instant};

use glam::Vec2;
use glyph_compose::StageCamera;
use glyph_port::{Modifiers, MouseButton};
use glyph_ui::UiDrawList;
use glyph_wm::state::{FLOAT_MIN_HEIGHT, FLOAT_MIN_WIDTH};
use glyph_wm::{
    CameraProjection, GutterOrientation, HitTarget, NavigationMode, OutputId, Ray3D, Rect2D,
    SplitGutter, WindowId, WmAction, WmState, WorkspaceId,
};
use winit::window::CursorIcon;

use crate::anim::WindowAnimator;
use crate::input::{wm_chord_held, HudHitRegion};
use crate::StageModKey;

/// Hit thickness (in logical pixels) along each edge and corner of a floating window.
pub const RESIZE_BORDER_PX: f32 = 8.0;
/// Pointer movement distance (in logical pixels) before a tiled titlebar press becomes a drag.
pub const DRAG_DEADZONE_PX: f32 = 6.0;
/// Maximum elapsed interval between two left clicks on a split gutter to trigger `EqualizeSplits`.
pub const GUTTER_DOUBLE_CLICK_TIMEOUT: Duration = Duration::from_millis(350);
/// Maximum pointer travel between two clicks on a split gutter to count as a double-click.
pub const GUTTER_DOUBLE_CLICK_MAX_DIST_PX: f32 = 8.0;

/// Which edge or corner of a floating window is being resized.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResizeEdge {
    N,
    S,
    E,
    W,
    NE,
    NW,
    SE,
    SW,
}

impl ResizeEdge {
    /// Whether this edge/corner moves the top (North) boundary.
    #[must_use]
    pub const fn has_north(self) -> bool {
        matches!(self, Self::N | Self::NE | Self::NW)
    }

    /// Whether this edge/corner moves the bottom (South) boundary.
    #[must_use]
    pub const fn has_south(self) -> bool {
        matches!(self, Self::S | Self::SE | Self::SW)
    }

    /// Whether this edge/corner moves the right (East) boundary.
    #[must_use]
    pub const fn has_east(self) -> bool {
        matches!(self, Self::E | Self::NE | Self::SE)
    }

    /// Whether this edge/corner moves the left (West) boundary.
    #[must_use]
    pub const fn has_west(self) -> bool {
        matches!(self, Self::W | Self::NW | Self::SW)
    }

    /// Matching cursor hint for this resize direction.
    #[must_use]
    pub const fn cursor_hint(self) -> DragCursorHint {
        match self {
            Self::E | Self::W => DragCursorHint::ResizeEW,
            Self::N | Self::S => DragCursorHint::ResizeNS,
            Self::NE | Self::SW => DragCursorHint::ResizeNESW,
            Self::NW | Self::SE => DragCursorHint::ResizeNWSE,
        }
    }

    /// Decode an `xdg_toplevel.resize` edge bitmask (`1=top, 2=bottom, 4=left, 8=right`).
    #[must_use]
    pub const fn from_xdg_edges(edges: u32) -> Option<Self> {
        let n = (edges & 1) != 0;
        let s = (edges & 2) != 0;
        let w = (edges & 4) != 0;
        let e = (edges & 8) != 0;
        if (n && s) || (w && e) {
            return None;
        }
        match (n, s, w, e) {
            (true, false, false, false) => Some(Self::N),
            (false, true, false, false) => Some(Self::S),
            (false, false, true, false) => Some(Self::W),
            (false, false, false, true) => Some(Self::E),
            (true, false, true, false) => Some(Self::NW),
            (true, false, false, true) => Some(Self::NE),
            (false, true, true, false) => Some(Self::SW),
            (false, true, false, true) => Some(Self::SE),
            _ => None,
        }
    }
}

/// Logical cursor icon hint returned by [`DragController`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DragCursorHint {
    #[default]
    Default,
    Grab,
    Grabbing,
    ColResize,
    RowResize,
    ResizeEW,
    ResizeNS,
    ResizeNESW,
    ResizeNWSE,
}

impl DragCursorHint {
    /// Convert this hint into a `winit` cursor icon.
    #[must_use]
    pub const fn to_winit_cursor(self) -> CursorIcon {
        match self {
            Self::Default => CursorIcon::Default,
            Self::Grab => CursorIcon::Grab,
            Self::Grabbing => CursorIcon::Grabbing,
            Self::ColResize => CursorIcon::ColResize,
            Self::RowResize => CursorIcon::RowResize,
            Self::ResizeEW => CursorIcon::EwResize,
            Self::ResizeNS => CursorIcon::NsResize,
            Self::ResizeNESW => CursorIcon::NeswResize,
            Self::ResizeNWSE => CursorIcon::NwseResize,
        }
    }
}

const fn gutter_cursor(orientation: GutterOrientation) -> DragCursorHint {
    match orientation {
        GutterOrientation::Vertical => DragCursorHint::ColResize,
        GutterOrientation::Horizontal => DragCursorHint::RowResize,
    }
}

/// Outcome of feeding one mouse event to [`DragController`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DragEvent {
    pub actions: Vec<WmAction>,
    pub consumed: bool,
    pub cursor: DragCursorHint,
}

#[derive(Clone, Copy, Debug)]
enum DragState {
    Idle,
    PendingTileDrag {
        window: WindowId,
        workspace: WorkspaceId,
        output: OutputId,
        button: MouseButton,
        start_screen_px: Vec2,
    },
    TileReorder {
        window: WindowId,
        workspace: WorkspaceId,
        output: OutputId,
        button: MouseButton,
        strip_pt: Vec2,
    },
    MoveFloating {
        window: WindowId,
        output: OutputId,
        button: MouseButton,
        plane_z: f32,
        start_screen_px: Vec2,
        start_rect: Rect2D,
    },
    ResizeFloating {
        window: WindowId,
        output: OutputId,
        button: MouseButton,
        edge: ResizeEdge,
        plane_z: f32,
        start_screen_px: Vec2,
        start_rect: Rect2D,
    },
    ResizeColumnSeam {
        output: OutputId,
        workspace: WorkspaceId,
        left_col: usize,
        button: MouseButton,
        grab_offset_x: f32,
        start_screen_px: Vec2,
    },
    ResizeStackSeam {
        output: OutputId,
        workspace: WorkspaceId,
        col: usize,
        top_idx: usize,
        button: MouseButton,
        grab_offset_y: f32,
        start_screen_px: Vec2,
    },
}

#[derive(Clone, Copy, Debug)]
struct GutterClick {
    output: OutputId,
    workspace: WorkspaceId,
    orientation: GutterOrientation,
    col: usize,
    row: Option<usize>,
    at: Instant,
    screen_px: Vec2,
}

/// Pure, deterministic mouse drag & resize controller (zero OS window dependency).
#[derive(Clone, Debug)]
pub struct DragController {
    state: DragState,
    last_gutter_click: Option<GutterClick>,
}

impl Default for DragController {
    fn default() -> Self {
        Self::new()
    }
}

fn hit_topmost_floating(
    wm: &WmState,
    output: OutputId,
    screen_px: Vec2,
    viewport: (f32, f32),
    camera: &StageCamera,
) -> Option<(WindowId, Vec2, f32, f32)> {
    let out = wm.outputs.get(&output)?;
    let ray = camera.screen_ray(screen_px, viewport);
    let workspaces: &[WorkspaceId] =
        if out.overview || wm.projection == CameraProjection::Perspective {
            &out.workspaces
        } else {
            slice::from_ref(&out.active_workspace)
        };

    let mut best: Option<(f32, WindowId, Vec2, f32, f32)> = None;
    for &ws_id in workspaces {
        let Some(ws) = wm.workspaces.get(&ws_id) else {
            continue;
        };
        // Front-most floating window sits at the end of `ws.floating`.
        for &id in ws.floating.iter().rev() {
            let Some(win) = wm.windows.get(&id).filter(|w| w.visible) else {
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
            if best.is_none_or(|(best_d, ..)| dist < best_d) {
                best = Some((dist, id, local, hit_bounds.width, hit_bounds.height));
            }
        }
    }
    best.map(|(_, id, local, w, h)| (id, local, w, h))
}

fn edge_at_local(local: Vec2, width: f32, height: f32) -> Option<ResizeEdge> {
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    let mut near_w = local.x <= RESIZE_BORDER_PX;
    let mut near_e = local.x >= width - RESIZE_BORDER_PX;
    if near_w && near_e {
        if local.x <= width - local.x {
            near_e = false;
        } else {
            near_w = false;
        }
    }
    let mut near_n = local.y <= RESIZE_BORDER_PX;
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
fn edge_for_mod_right_press(local: Vec2, width: f32, height: f32) -> ResizeEdge {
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

fn ray_on_z_plane(ray: Ray3D, plane_z: f32) -> Option<Vec2> {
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

fn hits_hud(hud_layers: &[HudHitRegion], screen_px: Vec2) -> bool {
    hud_layers.iter().any(|h| h.rect.contains(screen_px))
}

fn is_titlebar_button<D: Borrow<UiDrawList>>(
    title_bars: &HashMap<WindowId, D>,
    win_id: WindowId,
    local_pos: Vec2,
) -> bool {
    title_bars
        .get(&win_id)
        .and_then(|dl| dl.borrow().hit_test(local_pos.x, local_pos.y))
        .is_some_and(|id| id.starts_with("close:") || id.starts_with("tab:"))
}

fn screen_to_output_local(
    wm: &WmState,
    output_id: OutputId,
    screen_px: Vec2,
    viewport: (f32, f32),
    camera: &StageCamera,
) -> Option<(WorkspaceId, Vec2)> {
    let out = wm.outputs.get(&output_id)?;
    let ws_id = out.active_workspace;
    let ws = wm.workspaces.get(&ws_id)?;
    let la = wm.layout_area(output_id);
    let ray = camera.screen_ray(screen_px, viewport);
    let world_ydown = ray_on_z_plane(ray, ws.world_origin.z)?;
    let pan_offset = match wm.navigation_mode {
        NavigationMode::CameraPan => ws.view_offset,
        NavigationMode::RowSlide => 0.0,
    };
    let local_x = la.x + (world_ydown.x - ws.world_origin.x) - pan_offset;
    let local_y = la.y + (world_ydown.y + ws.world_origin.y);
    Some((ws_id, Vec2::new(local_x, local_y)))
}

fn hit_split_gutter(
    wm: &WmState,
    output_id: OutputId,
    screen_px: Vec2,
    viewport: (f32, f32),
    camera: &StageCamera,
) -> Option<(WorkspaceId, Vec2, SplitGutter)> {
    let (ws_id, local_px) = screen_to_output_local(wm, output_id, screen_px, viewport, camera)?;
    let gutter = wm.hit_test_split_gutter(output_id, local_px)?;
    Some((ws_id, local_px, gutter))
}

fn screen_to_workspace_strip(
    wm: &WmState,
    output_id: OutputId,
    screen_px: Vec2,
    viewport: (f32, f32),
    camera: &StageCamera,
) -> Option<(WorkspaceId, Vec2)> {
    let out = wm.outputs.get(&output_id)?;
    let ray = camera.screen_ray(screen_px, viewport);
    let la = wm.layout_area(output_id);

    let scroll_x_for = |view_offset: f32| match wm.navigation_mode {
        NavigationMode::CameraPan => 0.0,
        NavigationMode::RowSlide => view_offset,
    };

    if out.overview || wm.projection == CameraProjection::Perspective {
        let layout_input = wm.layout_input(output_id);
        let mut best: Option<(f32, f32, WorkspaceId, Vec2)> = None;
        for &ws_id in &out.workspaces {
            let Some(ws) = wm.workspaces.get(&ws_id) else {
                continue;
            };
            let Some(world_ydown) = ray_on_z_plane(ray, ws.world_origin.z) else {
                continue;
            };
            let world_rel_x = world_ydown.x - ws.world_origin.x;
            let strip_x = world_rel_x + scroll_x_for(ws.view_offset);
            let strip_y = world_ydown.y + ws.world_origin.y;
            let content_w = ws.layout.content_width(layout_input);
            let (x_min, x_max) = match wm.navigation_mode {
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
    if let Some(ws) = wm.workspaces.get(&ws_id) {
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
    wm.screen_to_strip(output_id, screen_px)
}

/// Compute resized floating rect from `start_rect` and `delta` while honoring window constraints,
/// output bounds, and anchoring the opposite edge/corner when dragging West or North edges.
fn compute_resized_rect(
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

impl DragController {
    /// Create an idle drag controller.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: DragState::Idle,
            last_gutter_click: None,
        }
    }

    /// Whether a pointer gesture (pending or active drag/resize) is currently owned by this
    /// controller.
    #[must_use]
    pub fn is_active(&self) -> bool {
        !matches!(self.state, DragState::Idle)
    }

    /// The window currently undergoing direct move, resize, or tile reorder (passed as
    /// `direct_drag_window` to [`crate::anim::WindowAnimator::sync_and_step`]).
    #[must_use]
    pub fn active_window(&self) -> Option<WindowId> {
        match self.state {
            DragState::MoveFloating { window, .. }
            | DragState::ResizeFloating { window, .. }
            | DragState::TileReorder { window, .. } => Some(window),
            DragState::Idle
            | DragState::PendingTileDrag { .. }
            | DragState::ResizeColumnSeam { .. }
            | DragState::ResizeStackSeam { .. } => None,
        }
    }

    /// Active workspace undergoing direct coupled split-divider resize so all adjacent tiled
    /// panes snap 1:1 with the pointer without animation lag.
    #[must_use]
    pub fn direct_snap_workspace(&self) -> Option<WorkspaceId> {
        match self.state {
            DragState::ResizeColumnSeam { workspace, .. }
            | DragState::ResizeStackSeam { workspace, .. } => Some(workspace),
            _ => None,
        }
    }

    /// Whether a live interactive resize drag (floating edge/corner or coupled split seam) is
    /// currently underway.
    #[must_use]
    pub fn is_resizing(&self) -> bool {
        matches!(
            self.state,
            DragState::ResizeFloating { .. }
                | DragState::ResizeColumnSeam { .. }
                | DragState::ResizeStackSeam { .. }
        )
    }

    /// The drop-target rectangle (world, Y down) while a tiled window is being reordered, on the
    /// output hosting the drag only.
    #[must_use]
    pub fn drag_hint_for_output(&self, output_id: OutputId, wm: &WmState) -> Option<Rect2D> {
        match self.state {
            DragState::TileReorder {
                window,
                workspace,
                output,
                strip_pt,
                ..
            } if output == output_id => wm.drag_hint_world(window, workspace, strip_pt),
            _ => None,
        }
    }

    fn active_button(&self) -> Option<MouseButton> {
        match self.state {
            DragState::Idle => None,
            DragState::PendingTileDrag { button, .. }
            | DragState::TileReorder { button, .. }
            | DragState::MoveFloating { button, .. }
            | DragState::ResizeFloating { button, .. }
            | DragState::ResizeColumnSeam { button, .. }
            | DragState::ResizeStackSeam { button, .. } => Some(button),
        }
    }

    /// Cancel any in-progress or pending drag (e.g. on Escape, window blur, or output close).
    pub fn cancel(&mut self) {
        self.state = DragState::Idle;
    }

    /// Cancel the active/pending drag if it belongs to `id` (e.g. when `id` closes).
    pub fn clear_window(&mut self, id: WindowId) {
        let matches = match self.state {
            DragState::Idle
            | DragState::ResizeColumnSeam { .. }
            | DragState::ResizeStackSeam { .. } => false,
            DragState::PendingTileDrag { window, .. }
            | DragState::TileReorder { window, .. }
            | DragState::MoveFloating { window, .. }
            | DragState::ResizeFloating { window, .. } => window == id,
        };
        if matches {
            self.state = DragState::Idle;
        }
    }

    fn current_cursor(&self) -> DragCursorHint {
        match self.state {
            DragState::Idle => DragCursorHint::Default,
            DragState::PendingTileDrag { .. } => DragCursorHint::Grab,
            DragState::TileReorder { .. } | DragState::MoveFloating { .. } => {
                DragCursorHint::Grabbing
            }
            DragState::ResizeFloating { edge, .. } => edge.cursor_hint(),
            DragState::ResizeColumnSeam { .. } => DragCursorHint::ColResize,
            DragState::ResizeStackSeam { .. } => DragCursorHint::RowResize,
        }
    }

    /// Cursor icon hint for hovering at `screen_px` (reflects active drag state or hovered
    /// floating resize borders / window titlebars).
    #[cfg(test)]
    #[expect(
        clippy::too_many_arguments,
        reason = "pure drag controller takes immutable output/camera/wm/hud inputs for deterministic testing"
    )]
    #[must_use]
    pub fn hover_cursor<D: Borrow<UiDrawList>>(
        &self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        animator: &WindowAnimator,
        hud_layers: &[HudHitRegion],
        title_bars: &HashMap<WindowId, D>,
        titlebar_height: f32,
    ) -> DragCursorHint {
        self.hover_cursor_inner(
            output_id,
            screen_px,
            viewport,
            camera,
            wm,
            animator,
            hud_layers,
            title_bars,
            titlebar_height,
            None,
        )
    }

    /// Same as [`Self::hover_cursor`] reusing a precomputed 3D window ray hit from
    /// `PointerRouter::route_motion_with_popups` so pointer motion casts at most one WM ray.
    #[expect(
        clippy::too_many_arguments,
        reason = "pure hover query takes immutable camera/wm/hud/titlebar state plus precomputed ray hit"
    )]
    #[must_use]
    pub fn hover_cursor_with_ray_hit<D: Borrow<UiDrawList>>(
        &self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        animator: &WindowAnimator,
        hud_layers: &[HudHitRegion],
        title_bars: &HashMap<WindowId, D>,
        titlebar_height: f32,
        precomputed_ray_hit: Option<(WindowId, Vec2)>,
    ) -> DragCursorHint {
        self.hover_cursor_inner(
            output_id,
            screen_px,
            viewport,
            camera,
            wm,
            animator,
            hud_layers,
            title_bars,
            titlebar_height,
            Some(precomputed_ray_hit),
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shared hover cursor implementation supporting optional precomputed WM ray hit"
    )]
    fn hover_cursor_inner<D: Borrow<UiDrawList>>(
        &self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        animator: &WindowAnimator,
        hud_layers: &[HudHitRegion],
        title_bars: &HashMap<WindowId, D>,
        titlebar_height: f32,
        precomputed_ray_hit: Option<Option<(WindowId, Vec2)>>,
    ) -> DragCursorHint {
        if self.is_active() {
            return self.current_cursor();
        }
        if hits_hud(hud_layers, screen_px) {
            return DragCursorHint::Default;
        }
        if let Some((win_id, local, w, h)) =
            hit_topmost_floating(wm, output_id, screen_px, viewport, camera)
        {
            if let Some(edge) = edge_at_local(local, w, h) {
                let on_button = local.y > 2.0
                    && local.x < w - 2.0
                    && is_titlebar_button(title_bars, win_id, local);
                if !on_button {
                    return edge.cursor_hint();
                }
            }
            let th = if wm
                .windows
                .get(&win_id)
                .is_some_and(|w| animator.displayed_fullscreen(w))
            {
                0.0
            } else {
                titlebar_height
            };
            if th > 0.0 && local.y < th && !is_titlebar_button(title_bars, win_id, local) {
                return DragCursorHint::Grab;
            }
            return DragCursorHint::Default;
        }
        if let Some((_, _, gutter)) = hit_split_gutter(wm, output_id, screen_px, viewport, camera) {
            return gutter_cursor(gutter.orientation);
        }
        let window_hit = match precomputed_ray_hit {
            Some(hit) => hit,
            None => {
                let ray = camera.screen_ray(screen_px, viewport);
                let hit = wm.hit_test_ray(output_id, ray);
                match hit.target {
                    HitTarget::Window(win_id) => Some((win_id, hit.local_pos)),
                    _ => None,
                }
            }
        };
        if let Some((win_id, local_pos)) = window_hit {
            if let Some(win) = wm.windows.get(&win_id) {
                if !animator.displayed_fullscreen(win)
                    && titlebar_height > 0.0
                    && local_pos.y < titlebar_height
                    && !is_titlebar_button(title_bars, win_id, local_pos)
                {
                    return DragCursorHint::Grab;
                }
            }
        }
        DragCursorHint::Default
    }

    /// Handle a mouse button press at `screen_px`.
    #[expect(
        clippy::too_many_arguments,
        reason = "pure drag controller takes immutable output/camera/wm/hud inputs for deterministic testing"
    )]
    pub fn on_mouse_press<D: Borrow<UiDrawList>>(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        animator: &WindowAnimator,
        hud_layers: &[HudHitRegion],
        title_bars: &HashMap<WindowId, D>,
        titlebar_height: f32,
        button: MouseButton,
        mods: Modifiers,
        wm_mod: StageModKey,
    ) -> DragEvent {
        self.on_mouse_press_at(
            output_id,
            screen_px,
            viewport,
            camera,
            wm,
            animator,
            hud_layers,
            title_bars,
            titlebar_height,
            button,
            mods,
            wm_mod,
            Instant::now(),
        )
    }

    /// Handle a mouse button press at `screen_px` with an explicit timestamp `now` (enabling
    /// deterministic unit tests of double-click split equalization).
    #[expect(
        clippy::too_many_arguments,
        reason = "pure drag controller takes immutable output/camera/wm/hud inputs for deterministic testing"
    )]
    pub fn on_mouse_press_at<D: Borrow<UiDrawList>>(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        animator: &WindowAnimator,
        hud_layers: &[HudHitRegion],
        title_bars: &HashMap<WindowId, D>,
        titlebar_height: f32,
        button: MouseButton,
        mods: Modifiers,
        wm_mod: StageModKey,
        now: Instant,
    ) -> DragEvent {
        if let Some(drag_btn) = self.active_button() {
            return DragEvent {
                actions: Vec::new(),
                consumed: button == drag_btn,
                cursor: self.current_cursor(),
            };
        }
        if hits_hud(hud_layers, screen_px) {
            self.last_gutter_click = None;
            return DragEvent::default();
        }

        let ray = camera.screen_ray(screen_px, viewport);

        // 1. Mod+Left (move) or Mod+Right (resize) anywhere on a floating window.
        if wm_chord_held(mods, wm_mod) {
            self.last_gutter_click = None;
            if let Some((win_id, local, w, h)) =
                hit_topmost_floating(wm, output_id, screen_px, viewport, camera)
            {
                let (Some(win), Some(start_rect)) =
                    (wm.windows.get(&win_id), wm.floating_rect(win_id))
                else {
                    return DragEvent::default();
                };
                let plane_z = win.pose.translation.z;
                if ray_on_z_plane(ray, plane_z).is_none() {
                    return DragEvent::default();
                }
                match button {
                    MouseButton::Left => {
                        self.state = DragState::MoveFloating {
                            window: win_id,
                            output: output_id,
                            button,
                            plane_z,
                            start_screen_px: screen_px,
                            start_rect,
                        };
                        return DragEvent {
                            actions: vec![WmAction::RaiseFloating(win_id)],
                            consumed: true,
                            cursor: DragCursorHint::Grabbing,
                        };
                    }
                    MouseButton::Right => {
                        let edge = edge_for_mod_right_press(local, w, h);
                        self.state = DragState::ResizeFloating {
                            window: win_id,
                            output: output_id,
                            button,
                            edge,
                            plane_z,
                            start_screen_px: screen_px,
                            start_rect,
                        };
                        return DragEvent {
                            actions: vec![
                                WmAction::RaiseFloating(win_id),
                                WmAction::BeginResizeFloating(win_id),
                            ],
                            consumed: true,
                            cursor: edge.cursor_hint(),
                        };
                    }
                    _ => return DragEvent::default(),
                }
            }
            return DragEvent::default();
        }

        if button != MouseButton::Left {
            self.last_gutter_click = None;
            return DragEvent::default();
        }

        // 2. Left-press on a floating window edge/corner -> ResizeFloating.
        let hit_floating = hit_topmost_floating(wm, output_id, screen_px, viewport, camera);
        if let Some((win_id, local, w, h)) = hit_floating {
            self.last_gutter_click = None;
            if let Some(edge) = edge_at_local(local, w, h) {
                let on_button = local.y > 2.0
                    && local.x < w - 2.0
                    && is_titlebar_button(title_bars, win_id, local);
                if !on_button {
                    if let (Some(win), Some(start_rect)) =
                        (wm.windows.get(&win_id), wm.floating_rect(win_id))
                    {
                        let plane_z = win.pose.translation.z;
                        if ray_on_z_plane(ray, plane_z).is_none() {
                            return DragEvent::default();
                        }
                        self.state = DragState::ResizeFloating {
                            window: win_id,
                            output: output_id,
                            button,
                            edge,
                            plane_z,
                            start_screen_px: screen_px,
                            start_rect,
                        };
                        return DragEvent {
                            actions: vec![
                                WmAction::RaiseFloating(win_id),
                                WmAction::BeginResizeFloating(win_id),
                            ],
                            consumed: true,
                            cursor: edge.cursor_hint(),
                        };
                    }
                }
            }
        }

        // 2.5. Left-press on a tiled split divider gutter (occluded by any floating window):
        //      double-click -> EqualizeSplits; single drag -> coupled column/stack seam resize.
        if hit_floating.is_none() {
            if let Some((workspace, local_px, gutter)) =
                hit_split_gutter(wm, output_id, screen_px, viewport, camera)
            {
                let cursor = gutter_cursor(gutter.orientation);
                let is_double_click = self.last_gutter_click.is_some_and(|prev| {
                    prev.output == output_id
                        && prev.workspace == workspace
                        && prev.orientation == gutter.orientation
                        && prev.col == gutter.col
                        && prev.row == gutter.row
                        && now.saturating_duration_since(prev.at) <= GUTTER_DOUBLE_CLICK_TIMEOUT
                        && (screen_px - prev.screen_px).length() <= GUTTER_DOUBLE_CLICK_MAX_DIST_PX
                });
                if is_double_click {
                    self.last_gutter_click = None;
                    return DragEvent {
                        actions: vec![WmAction::EqualizeSplits],
                        consumed: true,
                        cursor,
                    };
                }
                self.last_gutter_click = Some(GutterClick {
                    output: output_id,
                    workspace,
                    orientation: gutter.orientation,
                    col: gutter.col,
                    row: gutter.row,
                    at: now,
                    screen_px,
                });
                let begin_action = match gutter.orientation {
                    GutterOrientation::Vertical => {
                        let mid_x = gutter.rect.x + gutter.rect.width * 0.5;
                        self.state = DragState::ResizeColumnSeam {
                            output: output_id,
                            workspace,
                            left_col: gutter.col,
                            button,
                            grab_offset_x: local_px.x - mid_x,
                            start_screen_px: screen_px,
                        };
                        WmAction::BeginResizeColumnSeam {
                            left_col: gutter.col,
                        }
                    }
                    GutterOrientation::Horizontal => {
                        if let Some(top_idx) = gutter.row {
                            let mid_y = gutter.rect.y + gutter.rect.height * 0.5;
                            self.state = DragState::ResizeStackSeam {
                                output: output_id,
                                workspace,
                                col: gutter.col,
                                top_idx,
                                button,
                                grab_offset_y: local_px.y - mid_y,
                                start_screen_px: screen_px,
                            };
                            WmAction::BeginResizeStackSeam {
                                col: gutter.col,
                                top_idx,
                            }
                        } else {
                            return DragEvent::default();
                        }
                    }
                };
                return DragEvent {
                    actions: vec![begin_action],
                    consumed: true,
                    cursor,
                };
            }
        }
        self.last_gutter_click = None;

        // 3. Left-press on a window's titlebar (excluding tab/close buttons):
        //    floating -> MoveFloating; tiled -> PendingTileDrag.
        let hit = wm.hit_test_ray(output_id, ray);
        let HitTarget::Window(win_id) = hit.target else {
            return DragEvent::default();
        };
        let Some(win) = wm.windows.get(&win_id) else {
            return DragEvent::default();
        };
        if animator.displayed_fullscreen(win)
            || titlebar_height <= 0.0
            || hit.local_pos.y >= titlebar_height
        {
            return DragEvent::default();
        }
        if is_titlebar_button(title_bars, win_id, hit.local_pos) {
            return DragEvent::default();
        }

        if wm.is_floating_window(win_id) {
            let Some(start_rect) = wm.floating_rect(win_id) else {
                return DragEvent::default();
            };
            let plane_z = win.pose.translation.z;
            if ray_on_z_plane(ray, plane_z).is_none() {
                return DragEvent::default();
            }
            self.state = DragState::MoveFloating {
                window: win_id,
                output: output_id,
                button,
                plane_z,
                start_screen_px: screen_px,
                start_rect,
            };
            DragEvent {
                actions: vec![WmAction::RaiseFloating(win_id)],
                consumed: true,
                cursor: DragCursorHint::Grabbing,
            }
        } else {
            let Some(&workspace) = wm.window_workspace.get(&win_id) else {
                return DragEvent::default();
            };
            self.state = DragState::PendingTileDrag {
                window: win_id,
                workspace,
                output: output_id,
                button,
                start_screen_px: screen_px,
            };
            DragEvent {
                actions: vec![WmAction::FocusWindow(win_id)],
                consumed: true,
                cursor: DragCursorHint::Grab,
            }
        }
    }

    /// Initiate an interactive move from a client-side decoration request (`xdg_toplevel.move`).
    #[expect(
        clippy::too_many_arguments,
        reason = "pure client move handler takes immutable camera/wm/animator inputs"
    )]
    pub fn begin_client_move(
        &mut self,
        output_id: OutputId,
        win_id: WindowId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        animator: &WindowAnimator,
    ) -> DragEvent {
        let Some(win) = wm.windows.get(&win_id) else {
            return DragEvent::default();
        };
        if animator.displayed_fullscreen(win) {
            return DragEvent::default();
        }
        if win.flags.floating {
            let Some(start_rect) = win.floating_rect else {
                return DragEvent::default();
            };
            self.state = DragState::MoveFloating {
                window: win_id,
                output: output_id,
                button: MouseButton::Left,
                plane_z: win.pose.translation.z,
                start_screen_px: screen_px,
                start_rect,
            };
            DragEvent {
                actions: vec![WmAction::RaiseFloating(win_id)],
                consumed: true,
                cursor: DragCursorHint::Grabbing,
            }
        } else {
            let Some(&workspace) = wm.window_workspace.get(&win_id) else {
                return DragEvent::default();
            };
            let (target_ws, strip_pt) =
                screen_to_workspace_strip(wm, output_id, screen_px, viewport, camera)
                    .unwrap_or((workspace, Vec2::ZERO));
            self.state = DragState::TileReorder {
                window: win_id,
                workspace: target_ws,
                output: output_id,
                button: MouseButton::Left,
                strip_pt,
            };
            DragEvent {
                actions: vec![WmAction::FocusWindow(win_id)],
                consumed: true,
                cursor: DragCursorHint::Grabbing,
            }
        }
    }

    /// Initiate an interactive resize from a client-side decoration request (`xdg_toplevel.resize`).
    pub fn begin_client_resize(
        &mut self,
        output_id: OutputId,
        win_id: WindowId,
        xdg_edges: u32,
        screen_px: Vec2,
        wm: &WmState,
        animator: &WindowAnimator,
    ) -> DragEvent {
        let Some(edge) = ResizeEdge::from_xdg_edges(xdg_edges) else {
            return DragEvent::default();
        };
        let Some(win) = wm.windows.get(&win_id) else {
            return DragEvent::default();
        };
        if !win.flags.floating || animator.displayed_fullscreen(win) {
            return DragEvent::default();
        }
        let Some(start_rect) = win.floating_rect else {
            return DragEvent::default();
        };
        self.state = DragState::ResizeFloating {
            window: win_id,
            output: output_id,
            button: MouseButton::Left,
            edge,
            plane_z: win.pose.translation.z,
            start_screen_px: screen_px,
            start_rect,
        };
        DragEvent {
            actions: vec![
                WmAction::RaiseFloating(win_id),
                WmAction::BeginResizeFloating(win_id),
            ],
            consumed: true,
            cursor: edge.cursor_hint(),
        }
    }

    /// Handle pointer motion at `screen_px`.
    pub fn on_mouse_move(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
    ) -> DragEvent {
        match self.state {
            DragState::Idle => DragEvent::default(),
            DragState::PendingTileDrag {
                window,
                workspace,
                output,
                button,
                start_screen_px,
            } => {
                if !wm.windows.contains_key(&window) {
                    self.state = DragState::Idle;
                    return DragEvent::default();
                }
                if output != output_id {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: DragCursorHint::Grab,
                    };
                }
                if (screen_px - start_screen_px).length() >= DRAG_DEADZONE_PX {
                    let (target_ws, strip_pt) =
                        screen_to_workspace_strip(wm, output_id, screen_px, viewport, camera)
                            .unwrap_or((workspace, Vec2::ZERO));
                    self.state = DragState::TileReorder {
                        window,
                        workspace: target_ws,
                        output,
                        button,
                        strip_pt,
                    };
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: DragCursorHint::Grabbing,
                    };
                }
                DragEvent {
                    actions: Vec::new(),
                    consumed: true,
                    cursor: DragCursorHint::Grab,
                }
            }
            DragState::TileReorder {
                window,
                ref mut workspace,
                output,
                ref mut strip_pt,
                ..
            } => {
                if !wm.windows.contains_key(&window) {
                    self.state = DragState::Idle;
                    return DragEvent::default();
                }
                if output == output_id {
                    if let Some((ws, pt)) =
                        screen_to_workspace_strip(wm, output_id, screen_px, viewport, camera)
                    {
                        *workspace = ws;
                        *strip_pt = pt;
                    }
                }
                DragEvent {
                    actions: Vec::new(),
                    consumed: true,
                    cursor: DragCursorHint::Grabbing,
                }
            }
            DragState::MoveFloating {
                window,
                output,
                plane_z,
                start_screen_px,
                start_rect,
                ..
            } => {
                if !wm.is_floating_window(window) {
                    self.state = DragState::Idle;
                    return DragEvent::default();
                }
                if output != output_id {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: DragCursorHint::Grabbing,
                    };
                }
                // Use the live post-raise z-plane and project BOTH start & current screen points
                // through the current camera so camera pans or grazing rays never jump/teleport.
                let z = wm
                    .windows
                    .get(&window)
                    .map_or(plane_z, |w| w.pose.translation.z);
                let (Some(start_w), Some(cur_w)) = (
                    ray_on_z_plane(camera.screen_ray(start_screen_px, viewport), z),
                    ray_on_z_plane(camera.screen_ray(screen_px, viewport), z),
                ) else {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: DragCursorHint::Grabbing,
                    };
                };
                let delta = cur_w - start_w;
                DragEvent {
                    actions: vec![WmAction::MoveFloating {
                        window,
                        x: start_rect.x + delta.x,
                        y: start_rect.y + delta.y,
                    }],
                    consumed: true,
                    cursor: DragCursorHint::Grabbing,
                }
            }
            DragState::ResizeFloating {
                window,
                output,
                edge,
                plane_z,
                start_screen_px,
                start_rect,
                ..
            } => {
                if !wm.is_floating_window(window) {
                    self.state = DragState::Idle;
                    return DragEvent {
                        actions: vec![WmAction::EndResizeDrag],
                        consumed: false,
                        cursor: DragCursorHint::Default,
                    };
                }
                if output != output_id {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: edge.cursor_hint(),
                    };
                }
                let z = wm
                    .windows
                    .get(&window)
                    .map_or(plane_z, |w| w.pose.translation.z);
                let (Some(start_w), Some(cur_w)) = (
                    ray_on_z_plane(camera.screen_ray(start_screen_px, viewport), z),
                    ray_on_z_plane(camera.screen_ray(screen_px, viewport), z),
                ) else {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: edge.cursor_hint(),
                    };
                };
                let delta = cur_w - start_w;
                let next = compute_resized_rect(start_rect, edge, delta, wm, window, output);
                DragEvent {
                    actions: vec![WmAction::ResizeFloating {
                        window,
                        x: next.x,
                        y: next.y,
                        width: next.width,
                        height: next.height,
                    }],
                    consumed: true,
                    cursor: edge.cursor_hint(),
                }
            }
            DragState::ResizeColumnSeam {
                output,
                workspace,
                left_col,
                grab_offset_x,
                start_screen_px,
                ..
            } => {
                if (screen_px - start_screen_px).length() >= DRAG_DEADZONE_PX {
                    self.last_gutter_click = None;
                }
                if output != output_id {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: DragCursorHint::ColResize,
                    };
                }
                let active_ok = wm
                    .outputs
                    .get(&output)
                    .is_some_and(|o| o.active_workspace == workspace && !o.overview);
                let Some(gutter) = active_ok
                    .then(|| {
                        wm.split_gutters(output).into_iter().find(|g| {
                            g.orientation == GutterOrientation::Vertical && g.col == left_col
                        })
                    })
                    .flatten()
                else {
                    self.state = DragState::Idle;
                    return DragEvent {
                        actions: vec![WmAction::EndResizeDrag],
                        consumed: false,
                        cursor: DragCursorHint::Default,
                    };
                };
                let Some((_, local_px)) =
                    screen_to_output_local(wm, output_id, screen_px, viewport, camera)
                else {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: DragCursorHint::ColResize,
                    };
                };
                let cur_mid_x = gutter.rect.x + gutter.rect.width * 0.5;
                let delta_px = (local_px.x - grab_offset_x) - cur_mid_x;
                let actions = if delta_px.is_finite() && delta_px.abs() >= 0.25 {
                    vec![WmAction::ResizeColumnSeam { left_col, delta_px }]
                } else {
                    Vec::new()
                };
                DragEvent {
                    actions,
                    consumed: true,
                    cursor: DragCursorHint::ColResize,
                }
            }
            DragState::ResizeStackSeam {
                output,
                workspace,
                col,
                top_idx,
                grab_offset_y,
                start_screen_px,
                ..
            } => {
                if (screen_px - start_screen_px).length() >= DRAG_DEADZONE_PX {
                    self.last_gutter_click = None;
                }
                if output != output_id {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: DragCursorHint::RowResize,
                    };
                }
                let active_ok = wm
                    .outputs
                    .get(&output)
                    .is_some_and(|o| o.active_workspace == workspace && !o.overview);
                let Some(gutter) = active_ok
                    .then(|| {
                        wm.split_gutters(output).into_iter().find(|g| {
                            g.orientation == GutterOrientation::Horizontal
                                && g.col == col
                                && g.row == Some(top_idx)
                        })
                    })
                    .flatten()
                else {
                    self.state = DragState::Idle;
                    return DragEvent {
                        actions: vec![WmAction::EndResizeDrag],
                        consumed: false,
                        cursor: DragCursorHint::Default,
                    };
                };
                let Some((_, local_px)) =
                    screen_to_output_local(wm, output_id, screen_px, viewport, camera)
                else {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: DragCursorHint::RowResize,
                    };
                };
                let cur_mid_y = gutter.rect.y + gutter.rect.height * 0.5;
                let delta_px = (local_px.y - grab_offset_y) - cur_mid_y;
                let actions = if delta_px.is_finite() && delta_px.abs() >= 0.25 {
                    vec![WmAction::ResizeStackSeam {
                        col,
                        top_idx,
                        delta_px,
                    }]
                } else {
                    Vec::new()
                };
                DragEvent {
                    actions,
                    consumed: true,
                    cursor: DragCursorHint::RowResize,
                }
            }
        }
    }

    /// Handle a mouse button release at `screen_px`.
    pub fn on_mouse_release(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        button: MouseButton,
    ) -> DragEvent {
        match self.state {
            DragState::Idle => DragEvent::default(),
            DragState::PendingTileDrag {
                button: drag_btn, ..
            } => {
                if button != drag_btn {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: false,
                        cursor: self.current_cursor(),
                    };
                }
                self.state = DragState::Idle;
                DragEvent {
                    actions: Vec::new(),
                    consumed: true,
                    cursor: DragCursorHint::Default,
                }
            }
            DragState::TileReorder {
                window,
                workspace,
                output,
                button: drag_btn,
                strip_pt,
            } => {
                if button != drag_btn {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: false,
                        cursor: DragCursorHint::Grabbing,
                    };
                }
                let (drop_ws, drop_pt) = if output == output_id {
                    screen_to_workspace_strip(wm, output_id, screen_px, viewport, camera)
                        .unwrap_or((workspace, strip_pt))
                } else {
                    (workspace, strip_pt)
                };
                self.state = DragState::Idle;
                let actions = if wm.windows.contains_key(&window) {
                    vec![WmAction::DropWindow {
                        window,
                        workspace: drop_ws,
                        local_x: drop_pt.x,
                        local_y: drop_pt.y,
                    }]
                } else {
                    Vec::new()
                };
                DragEvent {
                    actions,
                    consumed: true,
                    cursor: DragCursorHint::Default,
                }
            }
            DragState::MoveFloating {
                button: drag_btn, ..
            } => {
                if button != drag_btn {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: false,
                        cursor: self.current_cursor(),
                    };
                }
                self.state = DragState::Idle;
                DragEvent {
                    actions: Vec::new(),
                    consumed: true,
                    cursor: DragCursorHint::Default,
                }
            }
            DragState::ResizeFloating {
                button: drag_btn, ..
            }
            | DragState::ResizeColumnSeam {
                button: drag_btn, ..
            }
            | DragState::ResizeStackSeam {
                button: drag_btn, ..
            } => {
                if button != drag_btn {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: false,
                        cursor: self.current_cursor(),
                    };
                }
                self.state = DragState::Idle;
                DragEvent {
                    actions: vec![WmAction::EndResizeDrag],
                    consumed: true,
                    cursor: DragCursorHint::Default,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use glyph_ui::{build_title_bar, ThemeTokens, TitleBarModel};
    use glyph_wm::{SurfaceId, WindowSpec};

    use super::*;
    use crate::screens::default_camera_for_viewport;

    const VP: (f32, f32) = (1600.0, 1000.0);
    const TB_H: f32 = 24.0;

    fn close(a: f32, b: f32) {
        assert!((a - b).abs() < 0.5, "{a} != {b}");
    }

    fn setup_wm() -> (
        WmState,
        OutputId,
        WorkspaceId,
        StageCamera,
        WindowId,
        WindowId,
    ) {
        let mut wm = WmState::new();
        let (out_id, ws_id) = wm.add_output("out-1", VP, 1.0);
        let w1 = wm
            .open_window(WindowSpec::new(SurfaceId(1), "w1", "term"))
            .unwrap();
        let w2 = wm
            .open_window(WindowSpec::new(SurfaceId(2), "w2", "term"))
            .unwrap();
        let cam = default_camera_for_viewport(VP);
        (wm, out_id, ws_id, cam, w1, w2)
    }

    fn apply(wm: &mut WmState, ev: &DragEvent) {
        for act in &ev.actions {
            wm.dispatch(act.clone());
        }
    }

    #[test]
    fn tiled_titlebar_deadzone_tile_reorder_drag_hint_and_drop() {
        let (mut wm, out_id, ws_id, cam, w1, w2) = setup_wm();
        let mut drag = DragController::new();
        let anim = WindowAnimator::new();
        let empty_tbs: HashMap<WindowId, UiDrawList> = HashMap::new();

        // Press on w2's titlebar.
        let p2 = wm.windows[&w2].pose.translation;
        let b2 = wm.windows[&w2].bounds;
        let start = Vec2::new(p2.x + b2.width * 0.5, -p2.y + 10.0);
        let ev_press = drag.on_mouse_press(
            out_id,
            start,
            VP,
            &cam,
            &wm,
            &anim,
            &[],
            &empty_tbs,
            TB_H,
            MouseButton::Left,
            Modifiers::default(),
            StageModKey::Super,
        );
        assert!(ev_press.consumed);
        assert!(drag.is_active());
        assert_eq!(drag.active_window(), None, "still inside deadzone");
        assert!(drag.drag_hint_for_output(out_id, &wm).is_none());

        // Move < DRAG_DEADZONE_PX: stays pending, no drag_hint yet.
        let ev_small = drag.on_mouse_move(out_id, start + Vec2::new(3.0, 0.0), VP, &cam, &wm);
        assert!(ev_small.consumed);
        assert!(drag.drag_hint_for_output(out_id, &wm).is_none());

        // Move over w1's left edge (> DRAG_DEADZONE_PX): promotes to TileReorder with live drag_hint!
        let p1 = wm.windows[&w1].pose.translation;
        let drop_target = Vec2::new(p1.x + 12.0, -p1.y + 200.0);
        let ev_move = drag.on_mouse_move(out_id, drop_target, VP, &cam, &wm);
        assert!(ev_move.consumed);
        assert_eq!(ev_move.cursor, DragCursorHint::Grabbing);
        assert_eq!(drag.active_window(), Some(w2));
        let hint = drag
            .drag_hint_for_output(out_id, &wm)
            .expect("live world drag hint");
        assert!(hint.width > 0.0 && hint.height > 0.0);

        // Release emits DropWindow and moves w2 to the left of w1.
        let ev_rel = drag.on_mouse_release(out_id, drop_target, VP, &cam, &wm, MouseButton::Left);
        assert!(ev_rel.consumed);
        assert!(!drag.is_active());
        assert!(drag.drag_hint_for_output(out_id, &wm).is_none());
        assert!(matches!(
            ev_rel.actions.as_slice(),
            [WmAction::DropWindow { window, workspace, .. }] if *window == w2 && *workspace == ws_id
        ));
        apply(&mut wm, &ev_rel);
        assert_eq!(wm.workspaces[&ws_id].layout.windows(), vec![w2, w1]);
    }

    #[test]
    fn titlebar_close_and_tab_buttons_are_not_consumed_by_drag() {
        let (wm, out_id, _, cam, w1, _) = setup_wm();
        let theme = ThemeTokens::default();
        let w1_bounds = wm.windows[&w1].bounds;
        let w1_pose = wm.windows[&w1].pose;
        let tb = build_title_bar(
            &TitleBarModel {
                window_id: w1.0,
                title: "w1".to_owned(),
                app_id: "term".to_owned(),
                focused: true,
                urgent: false,
                tabs: vec![],
                status_badge: None,
            },
            w1_bounds.width,
            &theme,
        );
        let close_hb = tb
            .hit_boxes
            .iter()
            .find(|hb| hb.id == format!("close:{}", w1.0))
            .expect("close button hitbox");
        let close_screen = Vec2::new(
            w1_pose.translation.x + close_hb.rect[0] + close_hb.rect[2] * 0.5,
            -w1_pose.translation.y + close_hb.rect[1] + close_hb.rect[3] * 0.5,
        );
        let mut tbs = HashMap::new();
        tbs.insert(w1, tb);

        let mut drag = DragController::new();
        let anim = WindowAnimator::new();
        let ev = drag.on_mouse_press(
            out_id,
            close_screen,
            VP,
            &cam,
            &wm,
            &anim,
            &[],
            &tbs,
            theme.titlebar_height,
            MouseButton::Left,
            Modifiers::default(),
            StageModKey::Super,
        );
        assert!(!ev.consumed);
        assert!(!drag.is_active());
    }

    #[test]
    fn floating_titlebar_and_mod_left_move_and_cancel() {
        let (mut wm, out_id, _, cam, _, w2) = setup_wm();
        wm.dispatch(WmAction::ToggleFloating);
        wm.dispatch(WmAction::ResizeFloating {
            window: w2,
            x: 300.0,
            y: 200.0,
            width: 400.0,
            height: 300.0,
        });
        let mut drag = DragController::new();
        let anim = WindowAnimator::new();
        let empty_tbs: HashMap<WindowId, UiDrawList> = HashMap::new();

        // Titlebar move (well away from 8px edges).
        let start = Vec2::new(500.0, 214.0);
        let ev_p = drag.on_mouse_press(
            out_id,
            start,
            VP,
            &cam,
            &wm,
            &anim,
            &[],
            &empty_tbs,
            TB_H,
            MouseButton::Left,
            Modifiers::default(),
            StageModKey::Super,
        );
        assert!(ev_p.consumed);
        assert_eq!(ev_p.actions, vec![WmAction::RaiseFloating(w2)]);
        assert_eq!(drag.active_window(), Some(w2));
        apply(&mut wm, &ev_p);

        let ev_m = drag.on_mouse_move(out_id, start + Vec2::new(75.0, -40.0), VP, &cam, &wm);
        assert!(ev_m.consumed);
        apply(&mut wm, &ev_m);
        let r = wm.floating_rect(w2).unwrap();
        close(r.x, 375.0);
        close(r.y, 160.0);

        // Cancel clears active drag immediately.
        drag.cancel();
        assert!(!drag.is_active());
        assert_eq!(drag.active_window(), None);

        // Mod+Left anywhere in the interior also moves the floating window.
        let center = Vec2::new(r.x + 200.0, r.y + 150.0);
        let mods = Modifiers {
            super_key: true,
            ..Modifiers::default()
        };
        let ev_mp = drag.on_mouse_press(
            out_id,
            center,
            VP,
            &cam,
            &wm,
            &anim,
            &[],
            &empty_tbs,
            TB_H,
            MouseButton::Left,
            mods,
            StageModKey::Super,
        );
        assert!(ev_mp.consumed);
        assert_eq!(ev_mp.actions, vec![WmAction::RaiseFloating(w2)]);
        let ev_mm = drag.on_mouse_move(out_id, center + Vec2::new(25.0, 30.0), VP, &cam, &wm);
        apply(&mut wm, &ev_mm);
        let r2 = wm.floating_rect(w2).unwrap();
        close(r2.x, 400.0);
        close(r2.y, 190.0);
        let ev_rel = drag.on_mouse_release(
            out_id,
            center + Vec2::new(25.0, 30.0),
            VP,
            &cam,
            &wm,
            MouseButton::Left,
        );
        assert!(ev_rel.consumed);
        assert!(!drag.is_active());
    }

    #[test]
    fn all_eight_floating_resize_edges_anchor_opposite_edge_and_update_hover_cursor() {
        let (mut wm, out_id, _, cam, _, w2) = setup_wm();
        wm.dispatch(WmAction::ToggleFloating);
        let empty_tbs: HashMap<WindowId, UiDrawList> = HashMap::new();

        let base = Rect2D::new(400.0, 300.0, 400.0, 300.0);
        let cases: [(ResizeEdge, Vec2, Vec2, DragCursorHint); 8] = [
            (
                ResizeEdge::N,
                Vec2::new(base.x + 200.0, base.y + 3.0),
                Vec2::new(0.0, -50.0),
                DragCursorHint::ResizeNS,
            ),
            (
                ResizeEdge::S,
                Vec2::new(base.x + 200.0, base.bottom() - 3.0),
                Vec2::new(0.0, 50.0),
                DragCursorHint::ResizeNS,
            ),
            (
                ResizeEdge::E,
                Vec2::new(base.right() - 3.0, base.y + 150.0),
                Vec2::new(60.0, 0.0),
                DragCursorHint::ResizeEW,
            ),
            (
                ResizeEdge::W,
                Vec2::new(base.x + 3.0, base.y + 150.0),
                Vec2::new(-60.0, 0.0),
                DragCursorHint::ResizeEW,
            ),
            (
                ResizeEdge::NE,
                Vec2::new(base.right() - 3.0, base.y + 3.0),
                Vec2::new(40.0, -30.0),
                DragCursorHint::ResizeNESW,
            ),
            (
                ResizeEdge::NW,
                Vec2::new(base.x + 3.0, base.y + 3.0),
                Vec2::new(-40.0, -30.0),
                DragCursorHint::ResizeNWSE,
            ),
            (
                ResizeEdge::SE,
                Vec2::new(base.right() - 3.0, base.bottom() - 3.0),
                Vec2::new(40.0, 30.0),
                DragCursorHint::ResizeNWSE,
            ),
            (
                ResizeEdge::SW,
                Vec2::new(base.x + 3.0, base.bottom() - 3.0),
                Vec2::new(-40.0, 30.0),
                DragCursorHint::ResizeNESW,
            ),
        ];

        for (edge, grab_pt, delta, want_cursor) in cases {
            wm.dispatch(WmAction::ResizeFloating {
                window: w2,
                x: base.x,
                y: base.y,
                width: base.width,
                height: base.height,
            });

            let mut drag = DragController::new();
            let anim = WindowAnimator::new();
            assert_eq!(
                drag.hover_cursor(out_id, grab_pt, VP, &cam, &wm, &anim, &[], &empty_tbs, TB_H),
                want_cursor,
                "hover cursor for {edge:?}"
            );
            // Verify winit cursor mapping never panics and matches expected variant.
            let _ = want_cursor.to_winit_cursor();

            let ev_p = drag.on_mouse_press(
                out_id,
                grab_pt,
                VP,
                &cam,
                &wm,
                &anim,
                &[],
                &empty_tbs,
                TB_H,
                MouseButton::Left,
                Modifiers::default(),
                StageModKey::Super,
            );
            assert!(ev_p.consumed);
            assert_eq!(ev_p.cursor, want_cursor);
            assert_eq!(
                ev_p.actions,
                vec![
                    WmAction::RaiseFloating(w2),
                    WmAction::BeginResizeFloating(w2),
                ]
            );
            apply(&mut wm, &ev_p);
            assert!(wm.windows[&w2].flags.resizing);

            let ev_m = drag.on_mouse_move(out_id, grab_pt + delta, VP, &cam, &wm);
            apply(&mut wm, &ev_m);
            let grown = wm.floating_rect(w2).unwrap();

            // Verify opposite edges stay strictly anchored!
            if edge.has_west() {
                close(grown.right(), base.right());
                close(grown.width, base.width - delta.x);
            } else if edge.has_east() {
                close(grown.x, base.x);
                close(grown.width, base.width + delta.x);
            } else {
                close(grown.x, base.x);
                close(grown.width, base.width);
            }
            if edge.has_north() {
                close(grown.bottom(), base.bottom());
                close(grown.height, base.height - delta.y);
            } else if edge.has_south() {
                close(grown.y, base.y);
                close(grown.height, base.height + delta.y);
            } else {
                close(grown.y, base.y);
                close(grown.height, base.height);
            }

            // Over-shrinking West/North past min size must still pin opposite right/bottom edge!
            if edge.has_west() || edge.has_north() {
                let over_shrink = Vec2::new(
                    if edge.has_west() { 2000.0 } else { 0.0 },
                    if edge.has_north() { 2000.0 } else { 0.0 },
                );
                let ev_min = drag.on_mouse_move(out_id, grab_pt + over_shrink, VP, &cam, &wm);
                apply(&mut wm, &ev_min);
                let clamped = wm.floating_rect(w2).unwrap();
                if edge.has_west() {
                    close(clamped.width, FLOAT_MIN_WIDTH);
                    close(clamped.right(), base.right());
                }
                if edge.has_north() {
                    close(clamped.height, FLOAT_MIN_HEIGHT);
                    close(clamped.bottom(), base.bottom());
                }
            }

            let ev_rel = drag.on_mouse_release(out_id, grab_pt, VP, &cam, &wm, MouseButton::Left);
            assert_eq!(ev_rel.actions, vec![WmAction::EndResizeDrag]);
            apply(&mut wm, &ev_rel);
            assert!(!wm.windows[&w2].flags.resizing);
            assert!(!drag.is_active());
        }
    }

    #[test]
    fn mod_right_press_resizes_floating_and_clear_window_cancels() {
        let (mut wm, out_id, _, cam, _, w2) = setup_wm();
        wm.dispatch(WmAction::ToggleFloating);
        wm.dispatch(WmAction::ResizeFloating {
            window: w2,
            x: 300.0,
            y: 200.0,
            width: 400.0,
            height: 300.0,
        });
        let mut drag = DragController::new();
        let anim = WindowAnimator::new();
        let empty_tbs: HashMap<WindowId, UiDrawList> = HashMap::new();
        let mods = Modifiers {
            ctrl: true,
            alt: true,
            ..Modifiers::default()
        };
        let center = Vec2::new(500.0, 350.0);
        let ev_p = drag.on_mouse_press(
            out_id,
            center,
            VP,
            &cam,
            &wm,
            &anim,
            &[],
            &empty_tbs,
            TB_H,
            MouseButton::Right,
            mods,
            StageModKey::CtrlAlt,
        );
        assert!(ev_p.consumed);
        assert_eq!(ev_p.cursor, DragCursorHint::ResizeNWSE);
        let ev_m = drag.on_mouse_move(out_id, center + Vec2::new(50.0, 40.0), VP, &cam, &wm);
        apply(&mut wm, &ev_m);
        let r = wm.floating_rect(w2).unwrap();
        close(r.width, 450.0);
        close(r.height, 340.0);

        drag.clear_window(w2);
        assert!(!drag.is_active());
    }

    #[test]
    fn non_drag_button_release_passes_through_and_north_resize_clamps_to_working_area() {
        let (mut wm, out_id, _, cam, _, w2) = setup_wm();
        // Install a 28px top bar so working_area.y == 28.0.
        wm.dispatch(WmAction::AddLayerSurface {
            output: out_id,
            surface: SurfaceId(999),
            layer: glyph_wm::LayerZ::Top,
            anchor: glyph_wm::LayerAnchor::TOP_BAR,
            size: (0.0, 28.0),
            margin: [0.0; 4],
            exclusive_zone: 28.0,
            keyboard: glyph_wm::KeyboardInteractivity::None,
        });
        wm.dispatch(WmAction::ToggleFloating);
        let base = Rect2D::new(300.0, 60.0, 400.0, 300.0);
        wm.dispatch(WmAction::ResizeFloating {
            window: w2,
            x: base.x,
            y: base.y,
            width: base.width,
            height: base.height,
        });
        let mut drag = DragController::new();
        let anim = WindowAnimator::new();
        let empty_tbs: HashMap<WindowId, UiDrawList> = HashMap::new();
        let north_grab = Vec2::new(base.x + 200.0, base.y + 2.0);
        let ev_p = drag.on_mouse_press(
            out_id,
            north_grab,
            VP,
            &cam,
            &wm,
            &anim,
            &[],
            &empty_tbs,
            TB_H,
            MouseButton::Left,
            Modifiers::default(),
            StageModKey::Super,
        );
        assert!(ev_p.consumed);

        // Releasing a DIFFERENT button (Right) while Left-dragging must NOT be consumed!
        let ev_other = drag.on_mouse_release(out_id, north_grab, VP, &cam, &wm, MouseButton::Right);
        assert!(
            !ev_other.consumed,
            "non-drag button release must pass through"
        );
        assert!(drag.is_active(), "Left drag must stay active");

        // Dragging North edge 100px above the 28px top bar must clamp y to 28.0 and keep South edge pinned!
        let ev_m = drag.on_mouse_move(out_id, north_grab + Vec2::new(0.0, -100.0), VP, &cam, &wm);
        apply(&mut wm, &ev_m);
        let r = wm.floating_rect(w2).unwrap();
        close(r.y, 28.0);
        close(r.bottom(), base.bottom());

        let ev_rel = drag.on_mouse_release(
            out_id,
            north_grab + Vec2::new(0.0, -100.0),
            VP,
            &cam,
            &wm,
            MouseButton::Left,
        );
        assert!(ev_rel.consumed);
        assert!(!drag.is_active());
    }

    #[test]
    fn xdg_edges_decode_and_client_move_resize_requests_drive_drag() {
        assert_eq!(ResizeEdge::from_xdg_edges(0), None);
        assert_eq!(ResizeEdge::from_xdg_edges(1), Some(ResizeEdge::N));
        assert_eq!(ResizeEdge::from_xdg_edges(2), Some(ResizeEdge::S));
        assert_eq!(ResizeEdge::from_xdg_edges(4), Some(ResizeEdge::W));
        assert_eq!(ResizeEdge::from_xdg_edges(8), Some(ResizeEdge::E));
        assert_eq!(ResizeEdge::from_xdg_edges(5), Some(ResizeEdge::NW));
        assert_eq!(ResizeEdge::from_xdg_edges(9), Some(ResizeEdge::NE));
        assert_eq!(ResizeEdge::from_xdg_edges(6), Some(ResizeEdge::SW));
        assert_eq!(ResizeEdge::from_xdg_edges(10), Some(ResizeEdge::SE));
        assert_eq!(ResizeEdge::from_xdg_edges(3), None); // N+S invalid
        assert_eq!(ResizeEdge::from_xdg_edges(12), None); // W+E invalid

        let (mut wm, out_id, _, cam, w1, w2) = setup_wm();
        let mut drag = DragController::new();
        let anim = WindowAnimator::new();

        // Client move on tiled window starts TileReorder immediately.
        let ev_tile =
            drag.begin_client_move(out_id, w1, Vec2::new(120.0, 80.0), VP, &cam, &wm, &anim);
        assert!(ev_tile.consumed);
        assert_eq!(ev_tile.cursor, DragCursorHint::Grabbing);
        assert_eq!(drag.active_window(), Some(w1));
        drag.cancel();

        // Client resize on tiled window is ignored (tiled uses strip width presets).
        let ev_tiled_rsz =
            drag.begin_client_resize(out_id, w1, 10, Vec2::new(120.0, 80.0), &wm, &anim);
        assert!(!ev_tiled_rsz.consumed);
        assert!(!drag.is_active());

        // Client move + resize on floating window work end-to-end.
        wm.dispatch(WmAction::FocusWindow(w2));
        wm.dispatch(WmAction::ToggleFloating);
        let start = wm.floating_rect(w2).expect("floating rect");
        let ev_rsz = drag.begin_client_resize(out_id, w2, 10, Vec2::new(500.0, 400.0), &wm, &anim);
        assert!(ev_rsz.consumed);
        assert_eq!(ev_rsz.cursor, DragCursorHint::ResizeNWSE);
        let ev_m = drag.on_mouse_move(out_id, Vec2::new(540.0, 430.0), VP, &cam, &wm);
        apply(&mut wm, &ev_m);
        let resized = wm.floating_rect(w2).expect("resized rect");
        close(resized.width, start.width + 40.0);
        close(resized.height, start.height + 30.0);
    }

    #[test]
    fn camera_pan_tiled_and_floating_drag_work_at_far_panned_column() {
        let (mut wm, out_id, ws_id, mut cam, w1, w2) = setup_wm();
        assert_eq!(wm.navigation_mode, NavigationMode::CameraPan);
        // Expand w1 and w2 to full width so subsequent columns genuinely overflow past x > 2000
        // under Option A's 100%-viewport-fill tiling model.
        wm.dispatch(WmAction::FocusWindow(w1));
        wm.dispatch(WmAction::ToggleFullWidth);
        wm.dispatch(WmAction::FocusWindow(w2));
        wm.dispatch(WmAction::ToggleFullWidth);
        let w3 = wm
            .open_window(WindowSpec::new(SurfaceId(12), "w3", "term"))
            .unwrap();
        let w4 = wm
            .open_window(WindowSpec::new(SurfaceId(13), "w4", "term"))
            .unwrap();
        let w5 = wm
            .open_window(WindowSpec::new(SurfaceId(14), "w5", "term"))
            .unwrap();
        wm.snap_views();

        let wa = wm.working_area(out_id);
        let (target, zoom) =
            crate::camera_framing::compute_ortho_camera(&wm, out_id, VP, wa, false, 0.55);
        cam.target = target;
        cam.zoom = zoom;
        assert!(wm.windows[&w5].pose.translation.x > 2000.0);

        // Start a tiled drag on w5's titlebar at far panned world X and verify strip_pt + hint match!
        let vp_mat = cam.view_proj(VP);
        let w5_tl = wm.windows[&w5].pose.translation;
        let ndc = vp_mat.project_point3(w5_tl + glam::Vec3::new(100.0, -10.0, 0.0));
        let press_px = Vec2::new((ndc.x + 1.0) * 0.5 * VP.0, (1.0 - ndc.y) * 0.5 * VP.1);
        let mut drag = DragController::new();
        let anim = WindowAnimator::new();
        let tbs: HashMap<WindowId, UiDrawList> = HashMap::new();
        let ev_p = drag.on_mouse_press(
            out_id,
            press_px,
            VP,
            &cam,
            &wm,
            &anim,
            &[],
            &tbs,
            26.0,
            MouseButton::Left,
            Modifiers::default(),
            StageModKey::Super,
        );
        assert!(
            ev_p.consumed,
            "press on far panned titlebar must start drag"
        );
        let w4_tl = wm.windows[&w4].pose.translation;
        let ndc_dst = vp_mat.project_point3(w4_tl + glam::Vec3::new(100.0, -200.0, 0.0));
        let dst_px = Vec2::new(
            (ndc_dst.x + 1.0) * 0.5 * VP.0,
            (1.0 - ndc_dst.y) * 0.5 * VP.1,
        );
        let ev_m = drag.on_mouse_move(out_id, dst_px, VP, &cam, &wm);
        assert!(ev_m.consumed);
        let hint = drag
            .drag_hint_for_output(out_id, &wm)
            .expect("hint at far column");
        assert!(
            hint.x > 1400.0,
            "CameraPan drag hint must sit at true world X (> 1400), got {:?}",
            hint
        );
        let ev_r = drag.on_mouse_release(out_id, dst_px, VP, &cam, &wm, MouseButton::Left);
        apply(&mut wm, &ev_r);
        assert!(wm.workspaces[&ws_id].layout.windows().contains(&w3));

        // Floating window at far panned offset also drags 1:1 with cursor!
        wm.dispatch(WmAction::FocusWindow(w5));
        wm.dispatch(WmAction::ToggleFloating);
        wm.snap_views();
        let f_start = wm.floating_rect(w5).expect("floating rect");
        let f_tl = wm.windows[&w5].pose.translation;
        let f_ndc = cam
            .view_proj(VP)
            .project_point3(f_tl + glam::Vec3::new(60.0, -10.0, 0.0));
        let f_press = Vec2::new((f_ndc.x + 1.0) * 0.5 * VP.0, (1.0 - f_ndc.y) * 0.5 * VP.1);
        let ev_fp = drag.on_mouse_press(
            out_id,
            f_press,
            VP,
            &cam,
            &wm,
            &anim,
            &[],
            &tbs,
            26.0,
            MouseButton::Left,
            Modifiers::default(),
            StageModKey::Super,
        );
        assert!(ev_fp.consumed, "floating titlebar press at far camera X");
        let ev_fm = drag.on_mouse_move(out_id, f_press + Vec2::new(45.0, 25.0), VP, &cam, &wm);
        apply(&mut wm, &ev_fm);
        let f_moved = wm.floating_rect(w5).expect("moved floating rect");
        close(f_moved.x, f_start.x + 45.0);
        close(f_moved.y, f_start.y + 25.0);
    }

    #[test]
    fn split_gutter_hover_drag_and_double_click_equalize_work_for_columns_and_stacks() {
        let (mut wm, out_id, ws_id, cam, w1, w2) = setup_wm();
        // Split w2 horizontally so we have both a vertical column seam (between w1 and [w2/w3])
        // and a horizontal stack seam (between w2 and w3).
        wm.dispatch(WmAction::FocusWindow(w2));
        let w3 = wm
            .open_window_split(
                WindowSpec::new(SurfaceId(12), "w3", "term"),
                glyph_wm::SplitPlacement::Horizontal,
            )
            .unwrap();
        wm.snap_views();

        let gutters = wm.split_gutters(out_id);
        let v_gutter = gutters
            .iter()
            .find(|g| g.orientation == GutterOrientation::Vertical)
            .copied()
            .expect("vertical column seam");
        let h_gutter = gutters
            .iter()
            .find(|g| g.orientation == GutterOrientation::Horizontal)
            .copied()
            .expect("horizontal stack seam");

        let v_mid = Vec2::new(
            v_gutter.rect.x + v_gutter.rect.width * 0.5,
            v_gutter.rect.y + v_gutter.rect.height * 0.5,
        );
        let h_mid = Vec2::new(
            h_gutter.rect.x + h_gutter.rect.width * 0.5,
            h_gutter.rect.y + h_gutter.rect.height * 0.5,
        );

        let mut drag = DragController::new();
        let anim = WindowAnimator::new();
        let tbs: HashMap<WindowId, UiDrawList> = HashMap::new();

        // 1. Hover cursor hints match ColResize / RowResize.
        assert_eq!(
            drag.hover_cursor(out_id, v_mid, VP, &cam, &wm, &anim, &[], &tbs, 26.0),
            DragCursorHint::ColResize
        );
        assert_eq!(
            drag.hover_cursor(out_id, h_mid, VP, &cam, &wm, &anim, &[], &tbs, 26.0),
            DragCursorHint::RowResize
        );

        // 2. Drag vertical seam +180px right: w1 grows by +180, w2/w3 shrink by -180.
        let w1_before = wm.windows[&w1].bounds.width;
        let w2_before = wm.windows[&w2].bounds.width;
        let t0 = Instant::now();
        let ev_p = drag.on_mouse_press_at(
            out_id,
            v_mid,
            VP,
            &cam,
            &wm,
            &anim,
            &[],
            &tbs,
            26.0,
            MouseButton::Left,
            Modifiers::default(),
            StageModKey::Super,
            t0,
        );
        assert!(ev_p.consumed);
        assert_eq!(ev_p.cursor, DragCursorHint::ColResize);
        assert_eq!(
            ev_p.actions,
            vec![WmAction::BeginResizeColumnSeam {
                left_col: v_gutter.col
            }]
        );
        apply(&mut wm, &ev_p);
        assert!(wm.windows[&w1].flags.resizing);
        assert!(wm.windows[&w2].flags.resizing);
        assert!(wm.windows[&w3].flags.resizing);
        assert_eq!(drag.direct_snap_workspace(), Some(ws_id));

        let ev_m = drag.on_mouse_move(out_id, v_mid + Vec2::new(180.0, 0.0), VP, &cam, &wm);
        assert!(ev_m.consumed);
        assert_eq!(ev_m.cursor, DragCursorHint::ColResize);
        apply(&mut wm, &ev_m);
        close(wm.windows[&w1].bounds.width, w1_before + 180.0);
        close(wm.windows[&w2].bounds.width, w2_before - 180.0);
        close(wm.windows[&w3].bounds.width, w2_before - 180.0);

        let ev_r = drag.on_mouse_release(
            out_id,
            v_mid + Vec2::new(180.0, 0.0),
            VP,
            &cam,
            &wm,
            MouseButton::Left,
        );
        assert!(ev_r.consumed);
        assert_eq!(ev_r.actions, vec![WmAction::EndResizeDrag]);
        apply(&mut wm, &ev_r);
        assert!(!wm.windows[&w1].flags.resizing);
        assert!(!wm.windows[&w2].flags.resizing);
        assert!(!wm.windows[&w3].flags.resizing);
        assert!(!drag.is_active());
        assert_eq!(drag.direct_snap_workspace(), None);

        // 3. Drag horizontal stack seam +110px down: w2 grows by +110, w3 shrinks by -110.
        let h_gutter2 = wm
            .split_gutters(out_id)
            .into_iter()
            .find(|g| g.orientation == GutterOrientation::Horizontal)
            .expect("horizontal seam after col drag");
        let h_mid2 = Vec2::new(
            h_gutter2.rect.x + h_gutter2.rect.width * 0.5,
            h_gutter2.rect.y + h_gutter2.rect.height * 0.5,
        );
        let h2_before = wm.windows[&w2].bounds.height;
        let h3_before = wm.windows[&w3].bounds.height;
        let t1 = t0 + Duration::from_secs(1);
        let ev_hp = drag.on_mouse_press_at(
            out_id,
            h_mid2,
            VP,
            &cam,
            &wm,
            &anim,
            &[],
            &tbs,
            26.0,
            MouseButton::Left,
            Modifiers::default(),
            StageModKey::Super,
            t1,
        );
        assert!(ev_hp.consumed && ev_hp.cursor == DragCursorHint::RowResize);
        assert_eq!(
            ev_hp.actions,
            vec![WmAction::BeginResizeStackSeam {
                col: h_gutter2.col,
                top_idx: h_gutter2.row.unwrap(),
            }]
        );
        apply(&mut wm, &ev_hp);
        assert!(!wm.windows[&w1].flags.resizing);
        assert!(wm.windows[&w2].flags.resizing);
        assert!(wm.windows[&w3].flags.resizing);
        let ev_hm = drag.on_mouse_move(out_id, h_mid2 + Vec2::new(0.0, 110.0), VP, &cam, &wm);
        apply(&mut wm, &ev_hm);
        close(wm.windows[&w2].bounds.height, h2_before + 110.0);
        close(wm.windows[&w3].bounds.height, h3_before - 110.0);
        let ev_hr = drag.on_mouse_release(
            out_id,
            h_mid2 + Vec2::new(0.0, 110.0),
            VP,
            &cam,
            &wm,
            MouseButton::Left,
        );
        assert_eq!(ev_hr.actions, vec![WmAction::EndResizeDrag]);
        apply(&mut wm, &ev_hr);
        assert!(!wm.windows[&w2].flags.resizing);
        assert!(!wm.windows[&w3].flags.resizing);

        // 4. Double-click on the moved vertical gutter dispatches EqualizeSplits and restores 50/50!
        let v_gutter2 = wm
            .split_gutters(out_id)
            .into_iter()
            .find(|g| g.orientation == GutterOrientation::Vertical)
            .expect("moved vertical seam");
        let v_mid2 = Vec2::new(
            v_gutter2.rect.x + v_gutter2.rect.width * 0.5,
            v_gutter2.rect.y + v_gutter2.rect.height * 0.5,
        );
        let t2 = t1 + Duration::from_secs(1);
        let ev_c1 = drag.on_mouse_press_at(
            out_id,
            v_mid2,
            VP,
            &cam,
            &wm,
            &anim,
            &[],
            &tbs,
            26.0,
            MouseButton::Left,
            Modifiers::default(),
            StageModKey::Super,
            t2,
        );
        assert!(ev_c1.consumed);
        assert_eq!(
            ev_c1.actions,
            vec![WmAction::BeginResizeColumnSeam {
                left_col: v_gutter2.col
            }]
        );
        apply(&mut wm, &ev_c1);
        let ev_c1_rel = drag.on_mouse_release(out_id, v_mid2, VP, &cam, &wm, MouseButton::Left);
        assert_eq!(ev_c1_rel.actions, vec![WmAction::EndResizeDrag]);
        apply(&mut wm, &ev_c1_rel);

        let ev_c2 = drag.on_mouse_press_at(
            out_id,
            v_mid2,
            VP,
            &cam,
            &wm,
            &anim,
            &[],
            &tbs,
            26.0,
            MouseButton::Left,
            Modifiers::default(),
            StageModKey::Super,
            t2 + Duration::from_millis(120),
        );
        assert!(ev_c2.consumed);
        assert_eq!(ev_c2.actions, vec![WmAction::EqualizeSplits]);
        assert!(!drag.is_active());
        apply(&mut wm, &ev_c2);
        close(wm.windows[&w1].bounds.width, w1_before);
        close(wm.windows[&w2].bounds.width, w2_before);
        close(wm.windows[&w2].bounds.height, h2_before);
        close(wm.windows[&w3].bounds.height, h3_before);

        // 5. Floating window covering the gutter occludes gutter hover and press.
        let wf = wm
            .open_window(WindowSpec::new(SurfaceId(13), "float", "term"))
            .unwrap();
        wm.dispatch(WmAction::FocusWindow(wf));
        wm.dispatch(WmAction::ToggleFloating);
        wm.dispatch(WmAction::ResizeFloating {
            window: wf,
            x: v_mid.x - 120.0,
            y: v_mid.y - 80.0,
            width: 240.0,
            height: 160.0,
        });
        assert_eq!(
            drag.hover_cursor(out_id, v_mid, VP, &cam, &wm, &anim, &[], &tbs, 26.0),
            DragCursorHint::Default
        );
    }

    #[test]
    fn overview_and_perspective_drag_target_adjacent_grid_column_by_2d_distance() {
        let (mut wm, out_id, ws0, mut cam, w1, w2) = setup_wm();
        let grid_row0 = wm.workspace_grid(out_id)[0].clone();
        assert_eq!(grid_row0.len(), 2, "row 0 has (0,0) + trailing empty (0,1)");
        let ws_right = grid_row0[1];
        assert_ne!(ws0, ws_right);

        // Toggle Overview so both (0,0) and trailing empty (0,1) are reachable in 2D.
        wm.dispatch(WmAction::ToggleOverview);
        wm.snap_views();
        let wa = wm.working_area(out_id);
        let (ov_target, ov_zoom) =
            crate::camera_framing::compute_ortho_camera(&wm, out_id, VP, wa, true, 0.35);
        cam.projection = CameraProjection::Ortho;
        cam.target = ov_target;
        cam.zoom = ov_zoom;

        let project = |c: &StageCamera, world: glam::Vec3| -> Vec2 {
            let ndc = c.view_proj(VP).project_point3(world);
            Vec2::new((ndc.x + 1.0) * 0.5 * VP.0, (1.0 - ndc.y) * 0.5 * VP.1)
        };

        // Press on w2's titlebar, drag horizontally right into empty viewport (0, 1).
        let w2_tl = wm.windows[&w2].pose.translation;
        let press_px = project(&cam, w2_tl + glam::Vec3::new(80.0, -10.0, 0.0));
        let ws_right_origin = wm.workspaces[&ws_right].world_origin;
        let drop_world = ws_right_origin + glam::Vec3::new(wa.width * 0.5, -wa.height * 0.5, 0.0);
        let drop_px = project(&cam, drop_world);

        let mut drag = DragController::new();
        let anim = WindowAnimator::new();
        let tbs: HashMap<WindowId, UiDrawList> = HashMap::new();
        let ev_p = drag.on_mouse_press(
            out_id,
            press_px,
            VP,
            &cam,
            &wm,
            &anim,
            &[],
            &tbs,
            26.0,
            MouseButton::Left,
            Modifiers::default(),
            StageModKey::Super,
        );
        assert!(ev_p.consumed);
        let ev_m = drag.on_mouse_move(out_id, drop_px, VP, &cam, &wm);
        assert!(ev_m.consumed);

        // Drag hint must sit cleanly inside (0, 1) (not bleeding left into (0, 0)).
        let hint = drag
            .drag_hint_for_output(out_id, &wm)
            .expect("drag hint on empty (0,1)");
        assert!(
            hint.x >= ws_right_origin.x,
            "drag hint must sit inside (0,1): hint={hint:?} ws_right={ws_right_origin:?}"
        );
        let ev_r = drag.on_mouse_release(out_id, drop_px, VP, &cam, &wm, MouseButton::Left);
        apply(&mut wm, &ev_r);
        assert_eq!(
            wm.window_workspace.get(&w2),
            Some(&ws_right),
            "dropping in Overview onto (0, 1) must move w2 into (0, 1), not snap back to (0, 0)"
        );
        assert_eq!(wm.window_workspace.get(&w1), Some(&ws0));

        // Now verify 3D Perspective drag back from (0, 1) -> (0, 0) and across to new (0, 2).
        wm.dispatch(WmAction::ToggleOverview);
        wm.dispatch(WmAction::SetProjection(CameraProjection::Perspective));
        wm.snap_views();
        let p3_cam = crate::camera_framing::compute_perspective_landing(
            &wm,
            out_id,
            VP,
            wa,
            &crate::live_config::ComposeConfig::default(),
            StageCamera::default().fov_y,
        );
        let grid_after = wm.workspace_grid(out_id)[0].clone();
        let ws_col2 = grid_after[2];
        let ws_col2_origin = wm.workspaces[&ws_col2].world_origin;
        let col2_center_px = project(
            &p3_cam,
            ws_col2_origin + glam::Vec3::new(wa.width * 0.5, -wa.height * 0.5, 0.0),
        );
        let (picked_ws, _) = screen_to_workspace_strip(&wm, out_id, col2_center_px, VP, &p3_cam)
            .expect("3D pick on (0, 2)");
        assert_eq!(
            picked_ws, ws_col2,
            "3D Perspective 2D scoring must resolve (0, 2) cleanly"
        );

        // Even after opening a 260px sidebar while pinned in 3D Perspective (working_area !=
        // layout_area), split-gutter hit-testing via `screen_to_output_local` and workspace
        // picking via `screen_to_workspace_strip` stay aligned with the pinned `layout_area`.
        wm.dispatch(WmAction::FocusWindow(w1));
        wm.open_window(WindowSpec::new(SurfaceId(103), "c", "term"))
            .unwrap();
        wm.add_layer_surface(
            out_id,
            SurfaceId(9099),
            glyph_wm::LayerZ::Top,
            glyph_wm::LayerAnchor::LEFT_RAIL,
            (260.0, 0.0),
            [0.0; 4],
            260.0,
            glyph_wm::KeyboardInteractivity::None,
        );
        wm.snap_views();
        let wa_open = wm.working_area(out_id);
        let la_pinned = wm.layout_area(out_id);
        assert_ne!(wa_open, la_pinned);
        let p3_shifted = crate::camera_framing::compute_perspective_landing(
            &wm,
            out_id,
            VP,
            wa_open,
            &crate::live_config::ComposeConfig::default(),
            StageCamera::default().fov_y,
        );
        let gutter = wm
            .split_gutters(out_id)
            .into_iter()
            .next()
            .expect("column gutter between two panes on ws0");
        let ws0_origin = wm.workspaces[&ws0].world_origin;
        let gutter_world = ws0_origin
            + glam::Vec3::new(
                (gutter.rect.x + gutter.rect.width * 0.5) - la_pinned.x,
                -((gutter.rect.y + gutter.rect.height * 0.5) - la_pinned.y),
                0.0,
            );
        let gutter_px = project(&p3_shifted, gutter_world);
        assert!(
            hit_split_gutter(&wm, out_id, gutter_px, VP, &p3_shifted).is_some(),
            "split gutter in 3D with pinned layout_area != working_area must still hit cleanly"
        );
    }
}
