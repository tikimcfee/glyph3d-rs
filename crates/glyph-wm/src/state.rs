//! Top-level [`WmState`] coordinating outputs, workspaces, windows, layer surfaces, seat focus,
//! layout passes, and the typed [`WmEffect`] outbox.
//!
//! World placement: an output's top-left sits at world `(position.x, -position.y)`; its
//! workspaces stack downward as rows `workspace_y_spacing` apart (and `workspace_z_spacing`
//! back). A workspace's strip starts at the working area's top-left and scrolls left by its
//! `view_offset`. Floating windows sit [`FLOATING_Z_LIFT`] in front of the strip, a presented
//! fullscreen window [`FULLSCREEN_Z_LIFT`] in front of it, at output-local rects that do not
//! scroll.

use std::collections::{BTreeMap, BTreeSet};

use glam::{Vec2, Vec3};
use serde::{Deserialize, Serialize};

use crate::actions::{CameraProjection, WmAction, WmEffect};
use crate::geom::{Bounds3D, ClipBox, Ray3D, Rect2D, Transform3D};
use crate::ids::{ConfigureSerial, LayerSurfaceId, OutputId, SurfaceId, WindowId, WorkspaceId};
use crate::layer::{
    arrange_layers, KeyboardInteractivity, LayerAnchor, LayerSurface, LayerZ, PlacedLayer,
};
use crate::layout::{
    Centering, Direction, FocusResult, LayoutEngine, LayoutInput, NavigationMode, PivotOutcome,
    PlacedWindow, Side, SplitGutter, SplitPlacement,
};
use crate::output::Output;
use crate::seat::{HitTarget, PointerHit, Seat};
use crate::store::{
    OutputSnapshot, StoreError, WindowSnapshot, WmSnapshot, WorkspaceSnapshot, STORE_VERSION,
};
use crate::strip::StripLayout;
use crate::surface::{SizeConstraints, Window, WindowConfigure};
use crate::workspace::{FullWidthRestore, FullscreenRestore, Workspace};

mod dispatch;
mod floating;
mod layers;
mod placement;
mod restore;
mod windows;
mod workspaces;

use floating::ResizeDragState;
use layers::LayerCache;
use restore::Restore;

/// How far in front of its strip a presented fullscreen window sits (world units).
pub const FULLSCREEN_Z_LIFT: f32 = 4.0;
/// How far in front of its strip the floating layer starts (world units).
pub const FLOATING_Z_LIFT: f32 = 8.0;
/// Spacing between stacked floating windows (front-most last).
pub const FLOATING_Z_STEP: f32 = 1.0;
/// Default `-Z` spacing between layers of a pane's Z-stack in 3D Perspective mode (world units).
/// Exceeds `Pop3d` closing-ghost Z dip so closing the front layer never clips layer 1.
pub const Z_STACK_STEP_DEFAULT: f32 = 72.0;
/// Exponential easing rate (per second) of a workspace's view offset toward its target.
pub const VIEW_EASE_RATE: f32 = 14.0;
/// Within this distance (logical units) the view offset snaps to its target.
pub const VIEW_SNAP: f32 = 0.5;
/// How far `MoveDir` nudges a floating window (logical units).
pub const FLOAT_NUDGE: f32 = 32.0;
/// Minimum floating window width enforced by [`WmAction::ResizeFloating`] (logical units).
pub const FLOAT_MIN_WIDTH: f32 = 160.0;
/// Minimum floating window height enforced by [`WmAction::ResizeFloating`] (logical units).
pub const FLOAT_MIN_HEIGHT: f32 = 100.0;
/// Minimum portion of a floating window kept visible inside the working area (logical units).
pub const FLOAT_MIN_VISIBLE_PX: f32 = 64.0;
/// Initial floating width proportion of the working area when floating a window for the first time.
pub const FLOAT_DEFAULT_WIDTH_SHARE: f32 = 0.65;
/// Initial floating height proportion of the working area when floating a window for the first time.
pub const FLOAT_DEFAULT_HEIGHT_SHARE: f32 = 0.70;

/// Live-patchable layout & motion configuration for [`WmState`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WmConfig {
    pub gap: f32,
    pub pad: f32,
    pub centering: Centering,
    pub navigation_mode: NavigationMode,
    pub workspace_z_spacing: f32,
    pub workspace_x_spacing: f32,
    pub workspace_y_spacing: f32,
    pub fullscreen_z_lift: f32,
    pub floating_z_lift: f32,
    pub floating_z_step: f32,
    pub z_stack_step: f32,
    pub view_ease_rate: f32,
    pub view_snap: f32,
}

impl Default for WmConfig {
    fn default() -> Self {
        Self {
            gap: 8.0,
            pad: 8.0,
            centering: Centering::OnOverflow,
            navigation_mode: NavigationMode::CameraPan,
            workspace_z_spacing: 0.0,
            workspace_x_spacing: 120.0,
            workspace_y_spacing: 120.0,
            fullscreen_z_lift: FULLSCREEN_Z_LIFT,
            floating_z_lift: FLOATING_Z_LIFT,
            floating_z_step: FLOATING_Z_STEP,
            z_stack_step: Z_STACK_STEP_DEFAULT,
            view_ease_rate: VIEW_EASE_RATE,
            view_snap: VIEW_SNAP,
        }
    }
}

/// Specification for opening a new managed window in [`WmState::open_window`].
#[derive(Clone, Debug, PartialEq)]
pub struct WindowSpec {
    pub surface: SurfaceId,
    pub title: String,
    pub app_id: String,
    pub constraints: SizeConstraints,
    pub initial_depth: f32,
    pub takes_key_focus: bool,
    pub workspace: Option<WorkspaceId>,
}

impl WindowSpec {
    #[must_use]
    pub fn new(surface: SurfaceId, title: impl Into<String>, app_id: impl Into<String>) -> Self {
        Self {
            surface,
            title: title.into(),
            app_id: app_id.into(),
            constraints: SizeConstraints::default(),
            initial_depth: 0.0,
            takes_key_focus: true,
            workspace: None,
        }
    }
}

/// Monotonic generator for WM entity IDs and configure serials.
struct IdAllocator {
    next_id: u64,
    next_serial: ConfigureSerial,
}

impl IdAllocator {
    const fn new() -> Self {
        Self {
            next_id: 1,
            next_serial: ConfigureSerial(1),
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn alloc_serial(&mut self) -> ConfigureSerial {
        let s = self.next_serial;
        self.next_serial = self.next_serial.next();
        s
    }
}

/// Pure-data 3D window manager state machine.
pub struct WmState {
    ids: IdAllocator,
    pub projection: CameraProjection,
    pub gap: f32,
    pub pad: f32,
    pub centering: Centering,
    pub navigation_mode: NavigationMode,
    pub workspace_z_spacing: f32,
    pub workspace_x_spacing: f32,
    pub workspace_y_spacing: f32,
    pub fullscreen_z_lift: f32,
    pub floating_z_lift: f32,
    pub floating_z_step: f32,
    pub z_stack_step: f32,
    pub view_ease_rate: f32,
    pub view_snap: f32,
    pub outputs: BTreeMap<OutputId, Output>,
    pub workspaces: BTreeMap<WorkspaceId, Workspace>,
    pub windows: BTreeMap<WindowId, Window>,
    pub window_workspace: BTreeMap<WindowId, WorkspaceId>,
    pub surface_window: BTreeMap<SurfaceId, WindowId>,
    pub layers: BTreeMap<LayerSurfaceId, LayerSurface>,
    pub seat: Seat,
    /// Per-output arranged layer cache and last announced working areas.
    layer_cache: LayerCache,
    /// Reusable scratch buffer for `place_workspace` so ticks and relayouts do not allocate.
    place_scratch: Vec<PlacedWindow>,
    /// Windows currently undergoing an interactive live resize drag (`flags.resizing = true`).
    resize_drag: ResizeDragState,
    /// Host-reported vertical chrome inset (e.g. titlebar height in logical px) reserved above
    /// non-fullscreen floating window content when snapping `SizeConstraints::step_y`.
    pub(super) titlebar_height: f32,
    effects: Vec<WmEffect>,
}

impl Default for WmState {
    fn default() -> Self {
        Self::new()
    }
}

impl WmState {
    #[must_use]
    pub fn new() -> Self {
        let cfg = WmConfig::default();
        Self {
            ids: IdAllocator::new(),
            projection: CameraProjection::Ortho,
            gap: cfg.gap,
            pad: cfg.pad,
            centering: cfg.centering,
            navigation_mode: cfg.navigation_mode,
            workspace_z_spacing: cfg.workspace_z_spacing,
            workspace_x_spacing: cfg.workspace_x_spacing,
            workspace_y_spacing: cfg.workspace_y_spacing,
            fullscreen_z_lift: cfg.fullscreen_z_lift,
            floating_z_lift: cfg.floating_z_lift,
            floating_z_step: cfg.floating_z_step,
            z_stack_step: cfg.z_stack_step,
            view_ease_rate: cfg.view_ease_rate,
            view_snap: cfg.view_snap,
            outputs: BTreeMap::new(),
            workspaces: BTreeMap::new(),
            windows: BTreeMap::new(),
            window_workspace: BTreeMap::new(),
            surface_window: BTreeMap::new(),
            layers: BTreeMap::new(),
            seat: Seat::default(),
            layer_cache: LayerCache::new(),
            place_scratch: Vec::new(),
            resize_drag: ResizeDragState::new(),
            titlebar_height: 0.0,
            effects: Vec::new(),
        }
    }

    fn alloc_id(&mut self) -> u64 {
        self.ids.alloc_id()
    }

    fn alloc_serial(&mut self) -> ConfigureSerial {
        self.ids.alloc_serial()
    }

    // --- lookups ---

    /// The output the seat acts on.
    #[must_use]
    pub fn active_output(&self) -> Option<OutputId> {
        self.seat.active_output
    }

    /// The active workspace of the active output.
    #[must_use]
    pub fn active_workspace(&self) -> Option<WorkspaceId> {
        self.seat
            .active_output
            .and_then(|o| self.outputs.get(&o))
            .map(|o| o.active_workspace)
    }

    /// Whether the active output's active viewport has zero tiled and zero floating windows
    /// (for example when stepping onto a row's `+1` trailing empty viewport or the bottom `+1`
    /// empty row).
    #[must_use]
    pub fn active_viewport_is_empty(&self) -> bool {
        self.active_workspace()
            .and_then(|ws| self.workspaces.get(&ws))
            .is_some_and(Workspace::is_empty)
    }

    /// 0-based `(grid_row, grid_col)` position of `output`'s active viewport in its 2D growing
    /// grid.
    #[must_use]
    pub fn active_grid_pos(&self, output: OutputId) -> Option<(usize, usize)> {
        let out = self.outputs.get(&output)?;
        self.grid_pos(out.active_workspace)
    }

    /// 0-based `(grid_row, grid_col)` position of `workspace` in its output's 2D growing grid.
    #[must_use]
    pub fn grid_pos(&self, workspace: WorkspaceId) -> Option<(usize, usize)> {
        let ws = self.workspaces.get(&workspace)?;
        Some((ws.grid_row, ws.grid_col))
    }

    /// 2D growing grid of viewports (`grid[row][col]`) hosted on `output`.
    #[must_use]
    pub fn workspace_grid(&self, output: OutputId) -> &[Vec<WorkspaceId>] {
        self.outputs
            .get(&output)
            .map_or(&[], |o| o.workspace_grid.as_slice())
    }

    /// The workspace holding the keyboard focus, else the active one.
    fn focus_workspace(&self) -> Option<WorkspaceId> {
        self.seat
            .keyboard_focus
            .and_then(|w| self.workspace_of(w))
            .or_else(|| self.active_workspace())
    }

    fn is_active_workspace(&self, ws: WorkspaceId) -> bool {
        self.workspaces
            .get(&ws)
            .and_then(|w| self.outputs.get(&w.output))
            .is_some_and(|o| o.active_workspace == ws)
    }

    fn workspace_of(&self, id: WindowId) -> Option<WorkspaceId> {
        self.window_workspace.get(&id).copied()
    }

    fn output_of(&self, ws: WorkspaceId) -> Option<OutputId> {
        self.workspaces.get(&ws).map(|w| w.output)
    }

    /// The window the seat's keyboard focus is on.
    #[must_use]
    pub fn focused_window(&self) -> Option<WindowId> {
        self.seat.keyboard_focus
    }

    /// World-space top-left anchor of `output`'s active workspace row (without `working_area`
    /// inset or `view_offset`), so a display host can frame the output consistently.
    #[must_use]
    pub fn active_output_anchor(&self, output: OutputId) -> Option<Vec3> {
        let out = self.outputs.get(&output)?;
        let ws = self.workspaces.get(&out.active_workspace)?;
        let input = self.layout_input(output);
        Some(self.output_anchor(ws, input))
    }

    /// Target horizontal scroll offset (`target_view_offset`) of `output`'s active workspace.
    #[must_use]
    pub fn active_target_view_offset(&self, output: OutputId) -> f32 {
        self.outputs
            .get(&output)
            .and_then(|o| self.workspaces.get(&o.active_workspace))
            .map_or(0.0, |ws| ws.target_view_offset)
    }

    /// Return the tab sibling window IDs if `window` sits in a tabbed column with 2+ panes.
    #[must_use]
    pub fn tab_siblings(&self, window: WindowId) -> Vec<WindowId> {
        self.window_workspace
            .get(&window)
            .and_then(|ws| self.workspaces.get(ws))
            .map(|ws| ws.layout.tab_siblings(window))
            .unwrap_or_default()
    }

    /// Whether `window` sits in a tabbed column with 2+ panes and is NOT the active tab.
    #[must_use]
    pub fn is_inactive_tab(&self, window: WindowId) -> bool {
        self.window_workspace
            .get(&window)
            .and_then(|ws| self.workspaces.get(ws))
            .is_some_and(|ws| ws.layout.is_inactive_tab(window))
    }

    // --- configuration & outbox ---

    /// Snapshot the current live-patchable WM configuration knobs.
    #[must_use]
    pub fn config(&self) -> WmConfig {
        WmConfig {
            gap: self.gap,
            pad: self.pad,
            centering: self.centering,
            navigation_mode: self.navigation_mode,
            workspace_z_spacing: self.workspace_z_spacing,
            workspace_x_spacing: self.workspace_x_spacing,
            workspace_y_spacing: self.workspace_y_spacing,
            fullscreen_z_lift: self.fullscreen_z_lift,
            floating_z_lift: self.floating_z_lift,
            floating_z_step: self.floating_z_step,
            z_stack_step: self.z_stack_step,
            view_ease_rate: self.view_ease_rate,
            view_snap: self.view_snap,
        }
    }

    /// Apply a [`WmConfig`] (already validated by its owner), relayouting all workspaces.
    pub fn apply_config(&mut self, cfg: WmConfig) {
        self.gap = cfg.gap;
        self.pad = cfg.pad;
        self.centering = cfg.centering;
        self.navigation_mode = cfg.navigation_mode;
        self.workspace_z_spacing = cfg.workspace_z_spacing;
        self.workspace_x_spacing = cfg.workspace_x_spacing;
        self.workspace_y_spacing = cfg.workspace_y_spacing;
        self.fullscreen_z_lift = cfg.fullscreen_z_lift;
        self.floating_z_lift = cfg.floating_z_lift;
        self.floating_z_step = cfg.floating_z_step;
        self.z_stack_step = cfg.z_stack_step;
        self.view_ease_rate = cfg.view_ease_rate;
        self.view_snap = cfg.view_snap;
        let ws_ids: Vec<WorkspaceId> = self.workspaces.keys().copied().collect();
        for ws_id in ws_ids {
            self.update_view_target(ws_id);
        }
        self.relayout_all();
    }

    /// Host-reported vertical chrome height (e.g. titlebar height in logical px) reserved above
    /// non-fullscreen floating window content when snapping `SizeConstraints::step_y`.
    #[must_use]
    pub fn titlebar_height(&self) -> f32 {
        self.titlebar_height
    }

    /// Update the host-reported vertical chrome height (e.g. `theme.titlebar_height`) used when
    /// snapping floating window heights to `SizeConstraints::step_y`, re-clamping floating windows
    /// and forcing a fresh configure on every window when the height changes.
    pub fn set_titlebar_height(&mut self, height: f32) {
        let next = if height.is_finite() {
            height.max(0.0)
        } else {
            0.0
        };
        if (self.titlebar_height - next).abs() <= 1e-4 {
            return;
        }
        self.titlebar_height = next;
        self.force_reconfigure_all();
    }

    /// Force every managed window to emit a fresh `ConfigureWindow` effect on the next layout pass
    /// (used when host-side chrome dimensions such as `titlebar_height` change live).
    pub fn force_reconfigure_all(&mut self) {
        for win in self.windows.values_mut() {
            win.configured = None;
        }
        self.relayout_all();
    }

    /// Drain all pending host effects since the last drain.
    pub fn drain_effects(&mut self) -> Vec<WmEffect> {
        std::mem::take(&mut self.effects)
    }

    // --- store ---

    /// Ordered Z-stack layers `[front, ..back]` for the pane containing `id`, or `[id]` when
    /// unstacked/floating.
    #[must_use]
    pub fn z_stack_siblings(&self, id: WindowId) -> Vec<WindowId> {
        self.window_workspace
            .get(&id)
            .and_then(|ws| self.workspaces.get(ws))
            .map_or_else(|| vec![id], |ws| ws.layout.z_stack_siblings(id))
    }

    /// Front layer window of the pane containing `id` (`Some(id)` when unstacked or floating).
    #[must_use]
    pub fn z_stack_front_of(&self, id: WindowId) -> Option<WindowId> {
        if !self.windows.contains_key(&id) {
            return None;
        }
        self.window_workspace
            .get(&id)
            .and_then(|ws| self.workspaces.get(ws))
            .and_then(|ws| ws.layout.z_stack_front_of(id))
            .or(Some(id))
    }

    /// 0-based Z-stack depth of `id` (`0` = front/unstacked, `1..` = back layer behind front).
    #[must_use]
    pub fn z_stack_depth_of(&self, id: WindowId) -> u16 {
        self.windows.get(&id).map_or(0, |w| w.z_stack_depth)
    }

    /// Whether `id` is the front-most layer of its pane (always `true` for floating/unstacked).
    #[must_use]
    pub fn is_z_stack_front(&self, id: WindowId) -> bool {
        self.z_stack_depth_of(id) == 0
    }

    // --- store ---

    /// Build a serializable v1 snapshot of the current WM state.
    #[must_use]
    pub fn snapshot(&self) -> WmSnapshot {
        let outputs = self
            .outputs
            .values()
            .map(|o| OutputSnapshot {
                id: o.id,
                name: o.name.clone(),
                logical_size: o.logical_size,
                scale_factor: o.scale_factor,
                active_workspace: o.active_workspace,
                workspaces: o.workspaces.clone(),
                overview: o.overview,
                working_area: self.working_area(o.id),
            })
            .collect();
        let workspaces = self
            .workspaces
            .values()
            .map(|ws| WorkspaceSnapshot {
                id: ws.id,
                name: ws.name.clone(),
                output: ws.output,
                layout_mode: ws.layout_mode(),
                view_offset: ws.view_offset,
                fullscreen_window: ws.fullscreen_window,
                windows: ws.layout.windows(),
                floating: ws.floating.clone(),
                tags: ws.tags.clone(),
                named: ws.named,
                grid_row: Some(ws.grid_row),
                grid_col: Some(ws.grid_col),
                layout_state: ws.layout.save_state(),
            })
            .collect();
        let windows = self
            .windows
            .values()
            .map(|w| WindowSnapshot {
                id: w.id,
                surface: w.surface,
                workspace: self
                    .window_workspace
                    .get(&w.id)
                    .copied()
                    .unwrap_or_default(),
                title: w.title.clone(),
                app_id: w.app_id.clone(),
                local_rect: w.local_rect,
                depth: w.bounds.depth,
                focused: w.flags.focused,
                fullscreen: w.flags.fullscreen,
                floating: w.flags.floating,
                float_pinned: w.flags.float_pinned,
                urgent: w.flags.urgent,
                z_stack_home: w.z_stack_home,
            })
            .collect();
        WmSnapshot {
            version: STORE_VERSION,
            projection: self.projection,
            focused_window: self.seat.keyboard_focus,
            outputs,
            workspaces,
            windows,
        }
    }

    /// The v1 snapshot as JSON.
    pub fn save_json(&self) -> Result<String, StoreError> {
        self.snapshot().to_json()
    }

    /// Restore workspaces, strip structure, floating rectangles, projection, and focus from a
    /// saved v1 [`WmSnapshot`], mapping saved [`WindowId`]s to already-opened live windows via
    /// `window_remap`. Whether it was restored; a snapshot of another version changes nothing.
    ///
    /// A damaged snapshot costs only what it got wrong: an unreadable `layout_state` falls back
    /// to its windows in order, saved windows that are gone are skipped, and live windows the
    /// snapshot does not place go on the active workspace.
    pub fn restore_snapshot(
        &mut self,
        snap: &WmSnapshot,
        window_remap: &BTreeMap<WindowId, WindowId>,
    ) -> bool {
        let Some(mut restore) = Restore::validate(self, snap, window_remap) else {
            return false;
        };
        restore.rebuild();
        restore.normalise();
        true
    }
}

#[cfg(test)]
mod multi_output_tests;
#[cfg(test)]
mod restore_tests;
#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
