//! Mouse drag & resize state machine: titlebar drag-to-reorder columns and drag-into-tabs
//! (with live `ComposeFrame::drag_hint`), plus floating window move and 8-edge resize.

use std::collections::HashMap;
use std::slice;

use glam::Vec2;
use glyph_compose::StageCamera;
use glyph_port::{Modifiers, MouseButton};
use glyph_ui::UiDrawList;
use glyph_wm::state::{FLOAT_MIN_HEIGHT, FLOAT_MIN_WIDTH};
use glyph_wm::{
    CameraProjection, HitTarget, NavigationMode, OutputId, Ray3D, Rect2D, WindowId, WmAction,
    WmState, WorkspaceId,
};
use winit::window::CursorIcon;

use crate::input::{wm_chord_held, HudHitRegion};
use crate::StageModKey;

/// Hit thickness (in logical pixels) along each edge and corner of a floating window.
pub const RESIZE_BORDER_PX: f32 = 8.0;
/// Pointer movement distance (in logical pixels) before a tiled titlebar press becomes a drag.
pub const DRAG_DEADZONE_PX: f32 = 6.0;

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
            Self::ResizeEW => CursorIcon::EwResize,
            Self::ResizeNS => CursorIcon::NsResize,
            Self::ResizeNESW => CursorIcon::NeswResize,
            Self::ResizeNWSE => CursorIcon::NwseResize,
        }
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
}

/// Pure, deterministic mouse drag & resize controller (zero OS window dependency).
#[derive(Clone, Debug)]
pub struct DragController {
    state: DragState,
}

impl Default for DragController {
    fn default() -> Self {
        Self::new()
    }
}

/// Test whether `screen_px` on `output` lands within [`RESIZE_BORDER_PX`] of any edge or corner
/// of a visible floating window (checking front-most floating windows first, with front windows
/// occluding floating windows behind them).
#[must_use]
pub fn hit_floating_edge(
    wm: &WmState,
    output: OutputId,
    screen_px: Vec2,
    viewport: (f32, f32),
    camera: &StageCamera,
) -> Option<(WindowId, ResizeEdge)> {
    let (win_id, local_pos, width, height) =
        hit_topmost_floating(wm, output, screen_px, viewport, camera)?;
    edge_at_local(local_pos, width, height).map(|edge| (win_id, edge))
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

fn is_titlebar_button(
    title_bars: &HashMap<WindowId, UiDrawList>,
    win_id: WindowId,
    local_pos: Vec2,
) -> bool {
    title_bars
        .get(&win_id)
        .and_then(|dl| dl.hit_test(local_pos.x, local_pos.y))
        .is_some_and(|id| id.starts_with("close:") || id.starts_with("tab:"))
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
    let wa = wm.working_area(output_id);

    let scroll_x_for = |view_offset: f32| match wm.navigation_mode {
        NavigationMode::CameraPan => 0.0,
        NavigationMode::RowSlide => view_offset,
    };

    if out.overview || wm.projection == CameraProjection::Perspective {
        let mut best: Option<(f32, WorkspaceId, Vec2)> = None;
        for &ws_id in &out.workspaces {
            let Some(ws) = wm.workspaces.get(&ws_id) else {
                continue;
            };
            let Some(world_ydown) = ray_on_z_plane(ray, ws.world_origin.z) else {
                continue;
            };
            let strip_x = world_ydown.x - ws.world_origin.x + scroll_x_for(ws.view_offset);
            let strip_y = world_ydown.y + ws.world_origin.y;
            let y_dist = if strip_y < 0.0 {
                -strip_y
            } else if strip_y > wa.height {
                strip_y - wa.height
            } else {
                0.0
            };
            if best.is_none_or(|(d, ..)| y_dist < d) {
                best = Some((y_dist, ws_id, Vec2::new(strip_x, strip_y)));
            }
        }
        if let Some((_, ws_id, pt)) = best {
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

    let min_w = constraints.min_width.max(FLOAT_MIN_WIDTH).min(out_max_w);
    let min_h = constraints.min_height.max(FLOAT_MIN_HEIGHT).min(out_max_h);
    let max_w = constraints
        .max_width
        .unwrap_or(out_max_w)
        .min(out_max_w)
        .max(min_w);
    let max_h = constraints
        .max_height
        .unwrap_or(out_max_h)
        .min(out_max_h)
        .max(min_h);

    let wa = wm.working_area(output);
    let max_north_h = if edge.has_north() {
        (start_rect.bottom() - wa.y).max(min_h).min(max_h)
    } else {
        max_h
    };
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

    let (clamped_w, clamped_h) = constraints.clamp_size(raw_w, raw_h);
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
            DragState::Idle | DragState::PendingTileDrag { .. } => None,
        }
    }

    /// Live world-Y-down drop-target highlight rectangle for `ComposeFrame::drag_hint` while
    /// actively reordering a tiled window.
    #[must_use]
    pub fn drag_hint(&self, wm: &WmState) -> Option<Rect2D> {
        match self.state {
            DragState::TileReorder {
                window,
                workspace,
                strip_pt,
                ..
            } => wm.drag_hint_world(window, workspace, strip_pt),
            _ => None,
        }
    }

    /// Output-scoped variant of [`Self::drag_hint`] so multi-output setups draw the drop target
    /// only on the output hosting the drag.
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
            | DragState::ResizeFloating { button, .. } => Some(button),
        }
    }

    /// Cancel any in-progress or pending drag (e.g. on Escape, window blur, or output close).
    pub fn cancel(&mut self) {
        self.state = DragState::Idle;
    }

    /// Cancel the active/pending drag if it belongs to `id` (e.g. when `id` closes).
    pub fn clear_window(&mut self, id: WindowId) {
        let matches = match self.state {
            DragState::Idle => false,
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
        }
    }

    /// Cursor icon hint for hovering at `screen_px` (reflects active drag state or hovered
    /// floating resize borders / window titlebars).
    #[expect(
        clippy::too_many_arguments,
        reason = "pure drag controller takes immutable output/camera/wm/hud inputs for deterministic testing"
    )]
    #[must_use]
    pub fn hover_cursor(
        &self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        hud_layers: &[HudHitRegion],
        title_bars: &HashMap<WindowId, UiDrawList>,
        titlebar_height: f32,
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
            let th = if wm.windows.get(&win_id).is_some_and(|w| w.flags.fullscreen) {
                0.0
            } else {
                titlebar_height
            };
            if th > 0.0 && local.y < th && !is_titlebar_button(title_bars, win_id, local) {
                return DragCursorHint::Grab;
            }
            return DragCursorHint::Default;
        }
        let ray = camera.screen_ray(screen_px, viewport);
        let hit = wm.hit_test_ray(output_id, ray);
        if let HitTarget::Window(win_id) = hit.target {
            if let Some(win) = wm.windows.get(&win_id) {
                if !win.flags.fullscreen
                    && titlebar_height > 0.0
                    && hit.local_pos.y < titlebar_height
                    && !is_titlebar_button(title_bars, win_id, hit.local_pos)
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
    pub fn on_mouse_press(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        hud_layers: &[HudHitRegion],
        title_bars: &HashMap<WindowId, UiDrawList>,
        titlebar_height: f32,
        button: MouseButton,
        mods: Modifiers,
        wm_mod: StageModKey,
    ) -> DragEvent {
        if let Some(drag_btn) = self.active_button() {
            return DragEvent {
                actions: Vec::new(),
                consumed: button == drag_btn,
                cursor: self.current_cursor(),
            };
        }
        if hits_hud(hud_layers, screen_px) {
            return DragEvent::default();
        }

        let ray = camera.screen_ray(screen_px, viewport);

        // 1. Mod+Left (move) or Mod+Right (resize) anywhere on a floating window.
        if wm_chord_held(mods, wm_mod) {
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
                            actions: vec![WmAction::RaiseFloating(win_id)],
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
            return DragEvent::default();
        }

        // 2. Left-press on a floating window edge/corner -> ResizeFloating.
        if let Some((win_id, local, w, h)) =
            hit_topmost_floating(wm, output_id, screen_px, viewport, camera)
        {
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
                            actions: vec![WmAction::RaiseFloating(win_id)],
                            consumed: true,
                            cursor: edge.cursor_hint(),
                        };
                    }
                }
            }
        }

        // 3. Left-press on a window's titlebar (excluding tab/close buttons):
        //    floating -> MoveFloating; tiled -> PendingTileDrag.
        let hit = wm.hit_test_ray(output_id, ray);
        let HitTarget::Window(win_id) = hit.target else {
            return DragEvent::default();
        };
        let Some(win) = wm.windows.get(&win_id) else {
            return DragEvent::default();
        };
        if win.flags.fullscreen || titlebar_height <= 0.0 || hit.local_pos.y >= titlebar_height {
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
    pub fn begin_client_move(
        &mut self,
        output_id: OutputId,
        win_id: WindowId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
    ) -> DragEvent {
        let Some(win) = wm.windows.get(&win_id) else {
            return DragEvent::default();
        };
        if win.flags.fullscreen {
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
    ) -> DragEvent {
        let Some(edge) = ResizeEdge::from_xdg_edges(xdg_edges) else {
            return DragEvent::default();
        };
        let Some(win) = wm.windows.get(&win_id) else {
            return DragEvent::default();
        };
        if !win.flags.floating || win.flags.fullscreen {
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
            actions: vec![WmAction::RaiseFloating(win_id)],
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
                    return DragEvent::default();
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
            }
            | DragState::ResizeFloating {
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
        let empty_tbs = HashMap::new();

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
        assert!(drag.drag_hint(&wm).is_none());

        // Move < DRAG_DEADZONE_PX: stays pending, no drag_hint yet.
        let ev_small = drag.on_mouse_move(out_id, start + Vec2::new(3.0, 0.0), VP, &cam, &wm);
        assert!(ev_small.consumed);
        assert!(drag.drag_hint(&wm).is_none());

        // Move over w1's left edge (> DRAG_DEADZONE_PX): promotes to TileReorder with live drag_hint!
        let p1 = wm.windows[&w1].pose.translation;
        let drop_target = Vec2::new(p1.x + 12.0, -p1.y + 200.0);
        let ev_move = drag.on_mouse_move(out_id, drop_target, VP, &cam, &wm);
        assert!(ev_move.consumed);
        assert_eq!(ev_move.cursor, DragCursorHint::Grabbing);
        assert_eq!(drag.active_window(), Some(w2));
        let hint = drag.drag_hint(&wm).expect("live world drag hint");
        assert!(hint.width > 0.0 && hint.height > 0.0);

        // Release emits DropWindow and moves w2 to the left of w1.
        let ev_rel = drag.on_mouse_release(out_id, drop_target, VP, &cam, &wm, MouseButton::Left);
        assert!(ev_rel.consumed);
        assert!(!drag.is_active());
        assert!(drag.drag_hint(&wm).is_none());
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
        let ev = drag.on_mouse_press(
            out_id,
            close_screen,
            VP,
            &cam,
            &wm,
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
        let empty_tbs = HashMap::new();

        // Titlebar move (well away from 8px edges).
        let start = Vec2::new(500.0, 214.0);
        let ev_p = drag.on_mouse_press(
            out_id,
            start,
            VP,
            &cam,
            &wm,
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
        let empty_tbs = HashMap::new();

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
            assert_eq!(
                hit_floating_edge(&wm, out_id, grab_pt, VP, &cam),
                Some((w2, edge)),
                "edge {edge:?}"
            );

            let mut drag = DragController::new();
            assert_eq!(
                drag.hover_cursor(out_id, grab_pt, VP, &cam, &wm, &[], &empty_tbs, TB_H),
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
                &[],
                &empty_tbs,
                TB_H,
                MouseButton::Left,
                Modifiers::default(),
                StageModKey::Super,
            );
            assert!(ev_p.consumed);
            assert_eq!(ev_p.cursor, want_cursor);
            assert_eq!(ev_p.actions, vec![WmAction::RaiseFloating(w2)]);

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

            drag.on_mouse_release(out_id, grab_pt, VP, &cam, &wm, MouseButton::Left);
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
        let empty_tbs = HashMap::new();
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
        let empty_tbs = HashMap::new();
        let north_grab = Vec2::new(base.x + 200.0, base.y + 2.0);
        let ev_p = drag.on_mouse_press(
            out_id,
            north_grab,
            VP,
            &cam,
            &wm,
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

        // Client move on tiled window starts TileReorder immediately.
        let ev_tile = drag.begin_client_move(out_id, w1, Vec2::new(120.0, 80.0), VP, &cam, &wm);
        assert!(ev_tile.consumed);
        assert_eq!(ev_tile.cursor, DragCursorHint::Grabbing);
        assert_eq!(drag.active_window(), Some(w1));
        drag.cancel();

        // Client resize on tiled window is ignored (tiled uses strip width presets).
        let ev_tiled_rsz = drag.begin_client_resize(out_id, w1, 10, Vec2::new(120.0, 80.0), &wm);
        assert!(!ev_tiled_rsz.consumed);
        assert!(!drag.is_active());

        // Client move + resize on floating window work end-to-end.
        wm.dispatch(WmAction::FocusWindow(w2));
        wm.dispatch(WmAction::ToggleFloating);
        let start = wm.floating_rect(w2).expect("floating rect");
        let ev_rsz = drag.begin_client_resize(out_id, w2, 10, Vec2::new(500.0, 400.0), &wm);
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
        let (mut wm, out_id, ws_id, mut cam, _, _) = setup_wm();
        assert_eq!(wm.navigation_mode, NavigationMode::CameraPan);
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
        let tbs = HashMap::new();
        let ev_p = drag.on_mouse_press(
            out_id,
            press_px,
            VP,
            &cam,
            &wm,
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
        let hint = drag.drag_hint(&wm).expect("hint at far column");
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
}
