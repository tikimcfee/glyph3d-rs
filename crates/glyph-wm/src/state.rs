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
use std::slice;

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
use crate::workspace::Workspace;

mod restore;

use restore::Restore;

/// How far in front of its strip a presented fullscreen window sits (world units).
pub const FULLSCREEN_Z_LIFT: f32 = 4.0;
/// How far in front of its strip the floating layer starts (world units).
pub const FLOATING_Z_LIFT: f32 = 8.0;
/// Spacing between stacked floating windows (front-most last).
pub const FLOATING_Z_STEP: f32 = 1.0;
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
/// A floating window's default size, as a share of the working area at most.
const FLOAT_MAX_SHARE: f32 = 0.8;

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

/// Cached per-output arranged layers and resulting live working area, invalidated whenever
/// layer surfaces or output geometry change.
struct OutputLayerCache {
    output_size: (f32, f32),
    working_area: Rect2D,
    placed: Vec<PlacedLayer>,
}

/// Pure-data 3D window manager state machine.
pub struct WmState {
    next_id: u64,
    next_serial: ConfigureSerial,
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
    pub view_ease_rate: f32,
    pub view_snap: f32,
    pub outputs: BTreeMap<OutputId, Output>,
    pub workspaces: BTreeMap<WorkspaceId, Workspace>,
    pub windows: BTreeMap<WindowId, Window>,
    pub window_workspace: BTreeMap<WindowId, WorkspaceId>,
    pub surface_window: BTreeMap<SurfaceId, WindowId>,
    pub layers: BTreeMap<LayerSurfaceId, LayerSurface>,
    pub seat: Seat,
    /// The working area last announced per output (`WorkingAreaChanged` fires on a change).
    working_areas: BTreeMap<OutputId, Rect2D>,
    /// Cached arranged layers & live working area per output.
    layer_cache: BTreeMap<OutputId, OutputLayerCache>,
    /// Reusable scratch buffer for `place_workspace` so ticks and relayouts do not allocate.
    place_scratch: Vec<PlacedWindow>,
    /// Windows currently undergoing an interactive live resize drag (`flags.resizing = true`).
    pub(super) resizing_windows: BTreeSet<WindowId>,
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

/// Which pass of [`WmState::hit_test_ray`] a window belongs to: floating first, then a
/// presented fullscreen window, then the tiled strip.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HitTier {
    Floating,
    Fullscreen,
    Tiled,
}

impl WmState {
    #[must_use]
    pub fn new() -> Self {
        let cfg = WmConfig::default();
        Self {
            next_id: 1,
            next_serial: ConfigureSerial(1),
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
            view_ease_rate: cfg.view_ease_rate,
            view_snap: cfg.view_snap,
            outputs: BTreeMap::new(),
            workspaces: BTreeMap::new(),
            windows: BTreeMap::new(),
            window_workspace: BTreeMap::new(),
            surface_window: BTreeMap::new(),
            layers: BTreeMap::new(),
            seat: Seat::default(),
            working_areas: BTreeMap::new(),
            layer_cache: BTreeMap::new(),
            place_scratch: Vec::new(),
            resizing_windows: BTreeSet::new(),
            titlebar_height: 0.0,
            effects: Vec::new(),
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

    /// Deterministic output-local hit/hover rectangles for every draggable split divider on
    /// `output`'s active viewport (empty while in overview, fullscreen, or on an empty viewport).
    #[must_use]
    pub fn split_gutters(&self, output: OutputId) -> Vec<SplitGutter> {
        let Some(out) = self.outputs.get(&output) else {
            return Vec::new();
        };
        if out.overview {
            return Vec::new();
        }
        let Some(ws) = self.workspaces.get(&out.active_workspace) else {
            return Vec::new();
        };
        if ws.is_empty() || ws.presented().is_some() {
            return Vec::new();
        }
        let input = self.layout_input(output);
        ws.layout.split_gutters(input, ws.view_offset)
    }

    /// Hit-test `screen_px` (output-local logical pixels) against `output`'s visible split
    /// gutters. Returns `None` if a floating window covers `screen_px` or no gutter matches.
    #[must_use]
    pub fn hit_test_split_gutter(&self, output: OutputId, screen_px: Vec2) -> Option<SplitGutter> {
        let out = self.outputs.get(&output)?;
        if out.overview {
            return None;
        }
        let ws = self.workspaces.get(&out.active_workspace)?;
        if ws.is_empty() || ws.presented().is_some() {
            return None;
        }
        for &fid in &ws.floating {
            if self
                .windows
                .get(&fid)
                .and_then(|w| w.floating_rect)
                .is_some_and(|r| r.contains(screen_px))
            {
                return None;
            }
        }
        let input = self.layout_input(output);
        ws.layout
            .hit_test_split_gutter(input, ws.view_offset, screen_px)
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

    /// Whether `id` currently sits in its workspace's floating layer.
    #[must_use]
    pub fn is_floating_window(&self, id: WindowId) -> bool {
        self.window_workspace
            .get(&id)
            .and_then(|ws| self.workspaces.get(ws))
            .is_some_and(|ws| ws.floating.contains(&id))
    }

    /// Output-local floating rectangle of `id` when it is currently floating.
    #[must_use]
    pub fn floating_rect(&self, id: WindowId) -> Option<Rect2D> {
        if !self.is_floating_window(id) {
            return None;
        }
        self.windows.get(&id).and_then(|w| w.floating_rect)
    }

    /// Compute the world-Y-down drag drop target rectangle for dragging `window` to strip
    /// coordinate `strip_pt` on `workspace`.
    ///
    /// Coordinates match `glyph-compose`'s `ComposeFrame::drag_hint` convention
    /// (`model = scale(1, -1, 1)`): `(x, y)` maps directly to world `(x, -y)`.
    #[must_use]
    pub fn drag_hint_world(
        &self,
        window: WindowId,
        workspace: WorkspaceId,
        strip_pt: Vec2,
    ) -> Option<Rect2D> {
        let ws = self.workspaces.get(&workspace)?;
        let input = self.layout_input(ws.output);
        let local_rect = ws.layout.drag_hint_rect_for(window, strip_pt, input)?;
        let scroll_x = match self.navigation_mode {
            NavigationMode::CameraPan => 0.0,
            NavigationMode::RowSlide => ws.view_offset,
        };
        Some(Rect2D::new(
            ws.world_origin.x - scroll_x + local_rect.x,
            -ws.world_origin.y + local_rect.y,
            local_rect.width,
            local_rect.height,
        ))
    }

    /// The live unobscured screen working area of `output`: the output less visible layer
    /// surfaces' exclusive zones.
    #[must_use]
    pub fn working_area(&self, output: OutputId) -> Rect2D {
        let Some(out) = self.outputs.get(&output) else {
            return Rect2D::ZERO;
        };
        if let Some(cached) = self.layer_cache.get(&output) {
            if cached.output_size == out.logical_size {
                return cached.working_area;
            }
        }
        self.compute_working_area_uncached(output, out.logical_size)
    }

    /// Compute `working_area` directly without heap allocations when `layer_cache` is absent or
    /// invalidated by an out-of-band output resize.
    fn compute_working_area_uncached(&self, output: OutputId, output_size: (f32, f32)) -> Rect2D {
        let (mut left, mut right, mut top, mut bottom) = (0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32);
        for ls in self.layers.values() {
            if ls.output != output || !ls.visible || ls.exclusive_zone <= 0.0 {
                continue;
            }
            let [mt, mr, mb, ml] = ls.margin;
            if ls.anchor.top && !ls.anchor.bottom {
                top += ls.exclusive_zone + mt;
            } else if ls.anchor.bottom && !ls.anchor.top {
                bottom += ls.exclusive_zone + mb;
            } else if ls.anchor.left && !ls.anchor.right {
                left += ls.exclusive_zone + ml;
            } else if ls.anchor.right && !ls.anchor.left {
                right += ls.exclusive_zone + mr;
            }
        }
        Rect2D::new(
            left,
            top,
            (output_size.0 - left - right).max(0.0),
            (output_size.1 - top - bottom).max(0.0),
        )
    }

    /// Compute non-negative exclusive-zone insets `[left, right, top, bottom]` from an output's
    /// logical size and live working area.
    fn exclusive_insets(logical_size: (f32, f32), wa: Rect2D) -> [f32; 4] {
        let (ow, oh) = (logical_size.0.max(0.0), logical_size.1.max(0.0));
        [
            wa.x.max(0.0),
            (ow - wa.right()).max(0.0),
            wa.y.max(0.0),
            (oh - wa.bottom()).max(0.0),
        ]
    }

    /// The area used to size and lay out tiled workspaces on `output`.
    ///
    /// Equals [`Self::working_area`] in normal 2D Ortho (`!overview && Ortho`). While `output` is
    /// in Overview or 3D Perspective, applies [`Output::pinned_layout_insets`] to
    /// `output.logical_size` so opening/closing/dragging a sidebar translates the camera without
    /// resizing tiled panes or PTYs, while OS window resizes (`ResizeOutput`) still scale cleanly.
    #[must_use]
    pub fn layout_area(&self, output: OutputId) -> Rect2D {
        let Some(out) = self.outputs.get(&output) else {
            return Rect2D::ZERO;
        };
        let Some([left, right, top, bottom]) = out.pinned_layout_insets else {
            return self.working_area(output);
        };
        let (ow, oh) = (out.logical_size.0.max(1.0), out.logical_size.1.max(1.0));
        let x = left.clamp(0.0, (ow - 1.0).max(0.0));
        let y = top.clamp(0.0, (oh - 1.0).max(0.0));
        let width = (ow - x - right.max(0.0)).max(1.0);
        let height = (oh - y - bottom.max(0.0)).max(1.0);
        Rect2D::new(x, y, width, height)
    }

    /// Synchronize `output.pinned_layout_insets` with its current `(overview, projection)` mode.
    ///
    /// - Entering Overview or 3D Perspective (when `pinned_layout_insets` is `None`): snapshots
    ///   live exclusive-zone insets so subsequent sidebar toggles/drags do not resize tiled panes.
    /// - Switching Overview <-> 3D Perspective (already pinned): keeps existing frozen insets.
    /// - Returning to normal 2D Ortho (`!overview && Ortho`): clears `pinned_layout_insets` and
    ///   returns `true` if `layout_area` changed relative to live `working_area`.
    pub(super) fn sync_pinned_layout_insets(&mut self, output: OutputId) -> bool {
        let Some(out) = self.outputs.get(&output) else {
            return false;
        };
        let should_pin = out.overview || self.projection == CameraProjection::Perspective;
        if should_pin {
            if out.pinned_layout_insets.is_none() {
                let wa = self.working_area(output);
                let insets = Self::exclusive_insets(out.logical_size, wa);
                if let Some(out_mut) = self.outputs.get_mut(&output) {
                    out_mut.pinned_layout_insets = Some(insets);
                }
            }
            false
        } else {
            let before = self.layout_area(output);
            let was_pinned = self
                .outputs
                .get_mut(&output)
                .and_then(|o| o.pinned_layout_insets.take())
                .is_some();
            was_pinned && before != self.working_area(output)
        }
    }

    /// The layout input for tiled workspaces on `output` (uses [`Self::layout_area`]).
    #[must_use]
    pub fn layout_input(&self, output: OutputId) -> LayoutInput {
        LayoutInput {
            working_area: self.layout_area(output),
            gap: self.gap,
            pad: self.pad,
            centering: self.centering,
        }
    }

    /// The window the seat's keyboard focus is on.
    #[must_use]
    pub fn focused_window(&self) -> Option<WindowId> {
        self.seat.keyboard_focus
    }

    /// Strip coordinates under screen pixel `screen_px` of `output`'s active workspace (the
    /// space `DropWindow` and `drag_hint` take), assuming the ortho camera frames the output.
    #[must_use]
    pub fn screen_to_strip(
        &self,
        output: OutputId,
        screen_px: Vec2,
    ) -> Option<(WorkspaceId, Vec2)> {
        let out = self.outputs.get(&output)?;
        let ws = self.workspaces.get(&out.active_workspace)?;
        let la = self.layout_area(output);
        Some((
            ws.id,
            Vec2::new(screen_px.x - la.x + ws.view_offset, screen_px.y - la.y),
        ))
    }

    // --- outputs, workspaces ---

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

    /// Add a display output with one initial scrolling-strip workspace.
    pub fn add_output(
        &mut self,
        name: impl Into<String>,
        logical_size: (f32, f32),
        scale_factor: f32,
    ) -> (OutputId, WorkspaceId) {
        let out_id = OutputId(self.alloc_id());
        let ws_id = self.new_workspace(out_id, "1".to_owned(), false);
        let output = Output::new(out_id, name, logical_size, scale_factor, ws_id);
        self.outputs.insert(out_id, output);
        self.rebuild_layer_cache_for(out_id);
        if self.seat.active_output.is_none() {
            self.seat.active_output = Some(out_id);
        }
        self.sync_pinned_layout_insets(out_id);
        self.relayout_all();
        (out_id, ws_id)
    }

    /// Remove an output cleanly, migrating non-empty workspaces to a surviving output (or
    /// closing all of its windows when it was the last output) and dropping its layer surfaces.
    pub fn remove_output(&mut self, output: OutputId) -> bool {
        let Some(removed_out) = self.outputs.remove(&output) else {
            return false;
        };
        self.working_areas.remove(&output);
        self.layer_cache.remove(&output);

        // Drop all layer surfaces belonging to this output.
        let removed_layers: Vec<LayerSurfaceId> = self
            .layers
            .iter()
            .filter_map(|(&id, ls)| (ls.output == output).then_some(id))
            .collect();
        for lid in removed_layers {
            self.layers.remove(&lid);
            if self.seat.keyboard_layer == Some(lid) {
                self.seat.keyboard_layer = None;
            }
            if self.seat.pointer_hover == Some(HitTarget::Layer(lid)) {
                self.seat.pointer_hover = None;
            }
            if self.seat.pointer_capture == Some(HitTarget::Layer(lid)) {
                self.seat.pointer_capture = None;
            }
        }

        // Clear any active resize drag that involved windows hosted on the removed output.
        if self.resizing_windows.iter().any(|w| {
            self.window_workspace
                .get(w)
                .is_some_and(|ws| removed_out.workspaces.contains(ws))
        }) {
            self.resizing_windows.clear();
        }

        let mut focus_fx = None;
        let target_out = self.outputs.keys().next().copied();
        if let Some(target_id) = target_out {
            // Migrate non-empty rows before target_out's trailing empty row, preserving 2D grid rows.
            let removed_rows: Vec<Vec<WorkspaceId>> = if removed_out.workspace_grid.is_empty() {
                removed_out
                    .workspaces
                    .iter()
                    .copied()
                    .map(|id| vec![id])
                    .collect()
            } else {
                removed_out.workspace_grid
            };
            for row in removed_rows {
                let mut migrated_row = Vec::new();
                for ws_id in row {
                    let is_empty = self.workspaces.get(&ws_id).is_none_or(|ws| ws.is_empty());
                    if is_empty {
                        self.workspaces.remove(&ws_id);
                        continue;
                    }
                    if let Some(ws) = self.workspaces.get_mut(&ws_id) {
                        ws.output = target_id;
                    }
                    migrated_row.push(ws_id);
                }
                if !migrated_row.is_empty() {
                    if let Some(target) = self.outputs.get_mut(&target_id) {
                        let pos = target.workspace_grid.len().saturating_sub(1);
                        target.workspace_grid.insert(pos, migrated_row);
                    }
                }
            }
            if self.seat.active_output == Some(output) {
                self.seat.active_output = Some(target_id);
            }
            self.normalize_workspaces(target_id);
        } else {
            // Last output removed: close all windows and drop all workspaces cleanly.
            for ws_id in removed_out.workspaces {
                let win_ids: Vec<WindowId> = self
                    .workspaces
                    .get(&ws_id)
                    .map(|ws| {
                        let mut ids = ws.layout.windows();
                        ids.extend(ws.floating.iter().copied());
                        ids
                    })
                    .unwrap_or_default();
                for wid in win_ids {
                    self.window_workspace.remove(&wid);
                    if let Some(win) = self.windows.remove(&wid) {
                        self.surface_window.remove(&win.surface);
                        self.effects.push(WmEffect::CloseSurface {
                            window: wid,
                            surface: win.surface,
                        });
                    }
                    self.seat.focus_history.retain(|&w| w != wid);
                }
                self.workspaces.remove(&ws_id);
            }
            self.seat.active_output = None;
            focus_fx = self.update_focus_state(None);
        }

        if let Some(focused) = self.seat.keyboard_focus {
            let still_on_active_ws = self.windows.contains_key(&focused)
                && self
                    .window_workspace
                    .get(&focused)
                    .is_some_and(|&ws| self.is_active_workspace(ws));
            if !still_on_active_ws {
                let next_focus = target_out
                    .and_then(|o| self.outputs.get(&o))
                    .and_then(|o| self.workspaces.get(&o.active_workspace))
                    .and_then(Workspace::focus_target);
                focus_fx = self.update_focus_state(next_focus);
            }
        }
        self.relayout_all();
        self.push_effect_opt(focus_fx);
        true
    }

    fn new_workspace(&mut self, output: OutputId, name: String, named: bool) -> WorkspaceId {
        let id = WorkspaceId(self.alloc_id());
        let mut ws = Workspace::new(id, name, output, Vec3::ZERO, Box::new(StripLayout::new()));
        ws.named = named;
        self.workspaces.insert(id, ws);
        id
    }

    /// A new workspace row on `output`, named `name` (empty: unnamed), placed before the trailing
    /// empty row. It is not switched to.
    pub fn create_workspace(&mut self, output: OutputId, name: &str) -> Option<WorkspaceId> {
        let grid_len = self.outputs.get(&output)?.workspace_grid.len();
        let last_is_trailing_empty = self
            .outputs
            .get(&output)?
            .workspace_grid
            .last()
            .is_some_and(|row| {
                row.len() == 1
                    && self
                        .workspaces
                        .get(&row[0])
                        .is_some_and(|w| w.is_empty() && !w.named)
            });
        let id = self.new_workspace(output, name.to_owned(), !name.is_empty());
        let at = if last_is_trailing_empty {
            grid_len.saturating_sub(1)
        } else {
            grid_len
        };
        if let Some(out) = self.outputs.get_mut(&output) {
            out.workspace_grid.insert(at, vec![id]);
        }
        self.sync_output_grid_metadata(output);
        self.relayout_all();
        Some(id)
    }

    /// Stamp `(grid_row, grid_col)` on every workspace of `output`, rebuild its flattened
    /// row-major `workspaces` list, and label unnamed viewports (`"1"`, `"1.2"`, `"2"`, ...).
    fn sync_output_grid_metadata(&mut self, output: OutputId) {
        let Some(grid) = self.outputs.get(&output).map(|o| o.workspace_grid.clone()) else {
            return;
        };
        let mut flat = Vec::new();
        for (r, row) in grid.iter().enumerate() {
            for (c, &id) in row.iter().enumerate() {
                if let Some(ws) = self.workspaces.get_mut(&id) {
                    ws.grid_row = r;
                    ws.grid_col = c;
                    if !ws.named {
                        ws.name = if c == 0 {
                            (r + 1).to_string()
                        } else {
                            format!("{}.{}", r + 1, c + 1)
                        };
                    }
                }
                flat.push(id);
            }
        }
        if let Some(out) = self.outputs.get_mut(&output) {
            out.workspaces = flat;
            if !out.workspaces.contains(&out.active_workspace) {
                if let Some(&first) = out.workspaces.first() {
                    out.active_workspace = first;
                }
            }
        }
    }

    /// Keep `output`'s 2D growing grid dynamic:
    /// - Within each row, inactive unnamed empty intermediate viewports collapse cleanly.
    /// - Every row containing at least one window keeps a trailing `+1` empty unnamed viewport
    ///   to its right (reusing an existing trailing empty ID to stay idempotent).
    /// - Vertically, inactive unnamed empty rows collapse unless they are the trailing row, and
    ///   the output always ends with a single-cell empty unnamed row below (`+1` below).
    fn normalize_workspaces(&mut self, output: OutputId) {
        let Some(out) = self.outputs.get(&output) else {
            return;
        };
        let active = out.active_workspace;
        let grid: Vec<Vec<WorkspaceId>> =
            if out.workspace_grid.is_empty() && !out.workspaces.is_empty() {
                out.workspaces.iter().copied().map(|id| vec![id]).collect()
            } else {
                out.workspace_grid.clone()
            };

        let mut kept_grid: Vec<Vec<WorkspaceId>> = Vec::with_capacity(grid.len() + 1);
        for row in grid {
            let mut kept_row: Vec<WorkspaceId> = Vec::with_capacity(row.len() + 1);
            let mut reusable_trailing: Option<WorkspaceId> = None;
            let mut dropped: Vec<WorkspaceId> = Vec::new();
            for id in row {
                let Some(ws) = self.workspaces.get(&id) else {
                    continue;
                };
                if id == active || ws.named || !ws.is_empty() {
                    kept_row.push(id);
                } else if let Some(prev) = reusable_trailing.replace(id) {
                    dropped.push(prev);
                }
            }

            let row_has_windows = kept_row
                .iter()
                .any(|id| self.workspaces.get(id).is_some_and(|ws| !ws.is_empty()));
            let row_has_named = kept_row
                .iter()
                .any(|id| self.workspaces.get(id).is_some_and(|ws| ws.named));
            let row_has_active = kept_row.contains(&active);

            if row_has_windows {
                // Non-empty row: guarantee a trailing +1 empty unnamed viewport to the right
                // (unless the rightmost kept cell is already an empty unnamed viewport, e.g. the
                // active one after stepping onto or emptying the rightmost slot).
                let ends_with_empty_unnamed = kept_row
                    .last()
                    .and_then(|id| self.workspaces.get(id))
                    .is_some_and(|ws| ws.is_empty() && !ws.named);
                if !ends_with_empty_unnamed {
                    let trailing = reusable_trailing
                        .take()
                        .unwrap_or_else(|| self.new_workspace(output, String::new(), false));
                    kept_row.push(trailing);
                }
                if let Some(unused) = reusable_trailing.take() {
                    dropped.push(unused);
                }
                kept_grid.push(kept_row);
            } else if row_has_named || row_has_active {
                // Empty row that survives because it holds a named or active viewport: keep it
                // as a clean single-row entry without an adjacent duplicate empty viewport.
                if let Some(unused) = reusable_trailing.take() {
                    dropped.push(unused);
                }
                kept_grid.push(kept_row);
            } else if let Some(candidate) = reusable_trailing.take() {
                // Inactive unnamed empty row: pass one cell to the vertical pass so the bottom
                // trailing empty row keeps its WorkspaceId across relayouts.
                kept_grid.push(vec![candidate]);
            }

            for id in dropped {
                self.workspaces.remove(&id);
            }
        }

        // Vertical pass: drop inactive empty unnamed rows that are not needed as the bottom row,
        // and guarantee the output ends with a single-cell empty unnamed row.
        let mut final_grid: Vec<Vec<WorkspaceId>> = Vec::with_capacity(kept_grid.len() + 1);
        let mut reusable_bottom: Option<WorkspaceId> = None;
        for row in kept_grid {
            let is_empty_inactive_row = row.len() == 1
                && row[0] != active
                && self
                    .workspaces
                    .get(&row[0])
                    .is_some_and(|ws| ws.is_empty() && !ws.named);
            if is_empty_inactive_row {
                if let Some(prev) = reusable_bottom.replace(row[0]) {
                    self.workspaces.remove(&prev);
                }
            } else {
                final_grid.push(row);
            }
        }

        let ends_with_empty_unnamed_row = final_grid.last().is_some_and(|row| {
            row.len() == 1
                && self
                    .workspaces
                    .get(&row[0])
                    .is_some_and(|ws| ws.is_empty() && !ws.named)
        });
        if !ends_with_empty_unnamed_row {
            let bottom = reusable_bottom
                .take()
                .unwrap_or_else(|| self.new_workspace(output, String::new(), false));
            final_grid.push(vec![bottom]);
        } else if let Some(unused) = reusable_bottom.take() {
            self.workspaces.remove(&unused);
        }

        if let Some(out) = self.outputs.get_mut(&output) {
            out.workspace_grid = final_grid;
        }
        self.sync_output_grid_metadata(output);
    }

    /// Make `ws` its output's active workspace and the seat's output, focusing what it last
    /// focused.
    pub fn switch_workspace(&mut self, ws: WorkspaceId) -> bool {
        let Some(output) = self.output_of(ws) else {
            return false;
        };
        let Some(out) = self.outputs.get_mut(&output) else {
            return false;
        };
        let changed = out.active_workspace != ws;
        out.active_workspace = ws;
        self.seat.active_output = Some(output);
        let focus = self.workspaces.get(&ws).and_then(Workspace::focus_target);
        let focus_fx = self.update_focus_state(focus);
        if changed {
            self.effects.push(WmEffect::WorkspaceChanged {
                output,
                workspace: ws,
            });
        }
        self.update_view_target(ws);
        self.normalize_workspaces(output);
        self.relayout_all();
        self.push_effect_opt(focus_fx);
        true
    }

    /// Make `ws` its output's active workspace, leaving the focus alone. Whether it was not.
    fn show_workspace(&mut self, ws: WorkspaceId) -> bool {
        if self.is_active_workspace(ws) {
            return false;
        }
        let Some(output) = self.output_of(ws) else {
            return false;
        };
        if let Some(out) = self.outputs.get_mut(&output) {
            out.active_workspace = ws;
        }
        self.effects.push(WmEffect::WorkspaceChanged {
            output,
            workspace: ws,
        });
        true
    }

    /// The neighbouring viewport of `ws` in `dir` on its output's 2D growing grid.
    fn neighbour_workspace_dir(&self, ws: WorkspaceId, dir: Direction) -> Option<WorkspaceId> {
        let w = self.workspaces.get(&ws)?;
        let out = self.outputs.get(&w.output)?;
        let (r, c) = out
            .workspace_grid
            .iter()
            .enumerate()
            .find_map(|(ri, row)| row.iter().position(|&id| id == ws).map(|ci| (ri, ci)))?;
        match dir {
            Direction::Left => c
                .checked_sub(1)
                .and_then(|nc| out.workspace_grid[r].get(nc))
                .copied(),
            Direction::Right => out.workspace_grid[r].get(c + 1).copied(),
            Direction::Up => r.checked_sub(1).and_then(|nr| {
                let row = &out.workspace_grid[nr];
                row.get(c.min(row.len().saturating_sub(1))).copied()
            }),
            Direction::Down => out
                .workspace_grid
                .get(r + 1)
                .and_then(|row| row.get(c.min(row.len().saturating_sub(1))).copied()),
        }
    }

    /// True when moving `id` from `from` into `to` along `dir` would merely vacate the sole
    /// window of an unnamed viewport into the trailing unnamed empty viewport, causing `from` to
    /// collapse right back into the same position (preventing no-op workspace ID churn).
    fn is_sole_window_move_to_trailing_empty(
        &self,
        id: WindowId,
        from: WorkspaceId,
        to: WorkspaceId,
        dir: Direction,
    ) -> bool {
        let Some(from_ws) = self.workspaces.get(&from) else {
            return false;
        };
        let Some(to_ws) = self.workspaces.get(&to) else {
            return false;
        };
        if !to_ws.is_empty() || to_ws.named || from_ws.named {
            return false;
        }
        let from_only_has_id =
            from_ws.floating.is_empty() && from_ws.layout.windows().as_slice() == [id];
        if !from_only_has_id {
            return false;
        }
        match dir {
            Direction::Right => true,
            Direction::Down => {
                // Only a churn no-op if `from` is the sole populated/named cell in its entire row.
                let Some(out) = self.outputs.get(&from_ws.output) else {
                    return false;
                };
                out.workspace_grid.get(from_ws.grid_row).is_some_and(|row| {
                    row.iter().all(|&cell| {
                        cell == from
                            || self
                                .workspaces
                                .get(&cell)
                                .is_some_and(|w| w.is_empty() && !w.named)
                    })
                })
            }
            Direction::Left | Direction::Up => false,
        }
    }

    // --- windows ---

    /// Register a new window bound to `spec.surface` on `spec.workspace` (or the active
    /// workspace). It takes the keyboard focus when it asks to and its workspace is active.
    pub fn open_window(&mut self, spec: WindowSpec) -> Option<WindowId> {
        self.open_window_split(spec, SplitPlacement::Default)
    }

    /// Register a new window using explicit [`SplitPlacement`] semantics (`Vertical` = side-by-side
    /// column fitted in view, `Horizontal` = stacked pane inside the focused column).
    pub fn open_window_split(
        &mut self,
        spec: WindowSpec,
        split: SplitPlacement,
    ) -> Option<WindowId> {
        let ws_id = spec.workspace.or_else(|| self.active_workspace())?;
        let output = self.workspaces.get(&ws_id)?.output;
        let focused_on_ws = self
            .seat
            .keyboard_focus
            .filter(|&w| self.workspace_of(w) == Some(ws_id));
        let effective_split = if split != SplitPlacement::Default {
            if self
                .workspaces
                .get(&ws_id)
                .is_some_and(|ws| ws.fullscreen_window.is_some())
            {
                self.exit_fullscreen(ws_id);
            }
            if focused_on_ws.is_some_and(|f| self.is_floating_window(f)) {
                SplitPlacement::Default
            } else {
                split
            }
        } else {
            SplitPlacement::Default
        };

        let input = self.layout_input(output);
        let win_id = WindowId(self.alloc_id());
        let win = Window::new(
            win_id,
            spec.surface,
            spec.title,
            spec.app_id,
            spec.constraints,
            spec.initial_depth,
            spec.takes_key_focus,
        );
        self.windows.insert(win_id, win);
        self.window_workspace.insert(win_id, ws_id);
        self.surface_window.insert(spec.surface, win_id);
        if let Some(ws) = self.workspaces.get_mut(&ws_id) {
            let near = focused_on_ws
                .filter(|f| !ws.floating.contains(f))
                .or_else(|| ws.layout.active_window());
            let current_view_offset = ws.target_view_offset;
            ws.layout.insert_split_window(
                win_id,
                near,
                effective_split,
                input,
                current_view_offset,
                spec.takes_key_focus,
            );
        }
        let focus_fx = if spec.takes_key_focus && self.is_active_workspace(ws_id) {
            self.update_focus_state(Some(win_id))
        } else {
            None
        };
        self.after_change(ws_id, true);
        self.push_effect_opt(focus_fx);
        Some(win_id)
    }

    /// Record a surface's commit acknowledgement and actual committed size. Returns whether an
    /// output has to be drawn again for it, and pushes that output's [`WmEffect::Damage`].
    ///
    /// New contents of a window no output shows ([`Self::window_shown`]: another workspace, a
    /// tab behind another) damage nothing: a terminal printing there used to redraw the shown
    /// workspace at its own rate, each frame the same as the last. Its size or an acknowledged
    /// configure still counts, because layout reads those.
    pub fn commit_surface(
        &mut self,
        surface: SurfaceId,
        ack_configure: Option<ConfigureSerial>,
        committed_size: (f32, f32),
    ) -> bool {
        let Some(&win_id) = self.surface_window.get(&surface) else {
            return false;
        };
        let Some(win) = self.windows.get_mut(&win_id) else {
            return false;
        };
        let mut layout_input_changed = win.committed_size != committed_size;
        if let Some(serial) = ack_configure {
            let max_valid = win
                .configured
                .map(|c| c.serial)
                .unwrap_or(ConfigureSerial(0));
            if serial <= max_valid {
                if serial >= win.acked_serial {
                    layout_input_changed |= serial != win.acked_serial;
                    win.acked_serial = serial;
                }
                if win.pending_configure.is_some_and(|c| c.serial <= serial) {
                    win.pending_configure = None;
                    layout_input_changed = true;
                }
            }
        }
        win.committed_size = committed_size;
        if !layout_input_changed && !self.window_shown(win_id) {
            return false;
        }
        if let Some(ws_id) = self.workspace_of(win_id) {
            if let Some(ws) = self.workspaces.get(&ws_id) {
                self.effects.push(WmEffect::Damage { output: ws.output });
            }
        }
        true
    }

    /// Whether some output draws `win_id` now: it is not a tab behind another, and its workspace
    /// is one its output shows (the active one, or any in overview and perspective: the
    /// workspaces a pointer can reach there).
    pub fn window_shown(&self, win_id: WindowId) -> bool {
        let Some(win) = self.windows.get(&win_id) else {
            return false;
        };
        if !win.visible {
            return false;
        }
        let Some(ws_id) = self.workspace_of(win_id) else {
            return false;
        };
        self.workspaces
            .get(&ws_id)
            .and_then(|ws| self.outputs.get(&ws.output))
            .is_some_and(|out| self.reachable_workspaces(out).contains(&ws_id))
    }

    /// Update a window's title, app id or urgency (each `None` keeps it). Whether it exists.
    pub fn update_window_meta(
        &mut self,
        id: WindowId,
        title: Option<String>,
        app_id: Option<String>,
        urgent: Option<bool>,
    ) -> bool {
        let Some(win) = self.windows.get_mut(&id) else {
            return false;
        };
        if let Some(t) = title {
            win.title = t;
        }
        if let Some(a) = app_id {
            win.app_id = a;
        }
        let urgency_changed = urgent.is_some_and(|u| u != win.flags.urgent);
        if let Some(u) = urgent {
            win.flags.urgent = u;
        }
        if urgency_changed {
            self.relayout_all();
        } else if let Some(output) = self
            .window_workspace
            .get(&id)
            .and_then(|ws| self.workspaces.get(ws))
            .map(|ws| ws.output)
        {
            self.effects.push(WmEffect::Damage { output });
        }
        true
    }

    /// Update a window's [`SizeConstraints`]. When the window is currently floating and the
    /// constraints changed, re-clamps its floating rectangle and emits any resulting configure.
    /// Returns `true` if the window exists.
    pub fn set_window_constraints(&mut self, id: WindowId, constraints: SizeConstraints) -> bool {
        let Some(win) = self.windows.get_mut(&id) else {
            return false;
        };
        if win.constraints == constraints {
            return true;
        }
        win.constraints = constraints;
        if self.is_floating_window(id) {
            if let Some(ws_id) = self.workspace_of(id) {
                if let Some(output) = self.output_of(ws_id) {
                    self.place_again(ws_id, output, true);
                }
            }
        }
        true
    }

    /// Close window `id`: emit `CloseSurface`, take it out of its layout, floating layer and
    /// fullscreen slot, and, when it had the keyboard focus, give the focus to what its layout
    /// activates next. Whether it existed.
    pub fn close_window(&mut self, id: WindowId) -> bool {
        let Some(win) = self.windows.remove(&id) else {
            return false;
        };
        self.surface_window.remove(&win.surface);
        self.effects.push(WmEffect::CloseSurface {
            window: id,
            surface: win.surface,
        });
        if self.resizing_windows.contains(&id) {
            self.resizing_windows.clear();
        }
        let ws_id = self.window_workspace.remove(&id);
        if let Some(ws_id) = ws_id {
            self.detach_from_workspace(id, ws_id);
        }
        self.seat.focus_history.retain(|&w| w != id);
        for slot in [&mut self.seat.pointer_hover, &mut self.seat.pointer_capture] {
            if matches!(slot, Some(HitTarget::Window(w) | HitTarget::Chrome(w, _)) if *w == id) {
                *slot = None;
            }
        }
        let focus_fx = if self.seat.keyboard_focus == Some(id) {
            let next = ws_id
                .filter(|ws| self.is_active_workspace(*ws))
                .and_then(|ws| self.workspaces.get(&ws))
                .and_then(Workspace::focus_target);
            self.update_focus_state(next)
        } else {
            None
        };
        match ws_id {
            Some(ws) => self.after_change(ws, true),
            None => self.relayout_all(),
        }
        self.push_effect_opt(focus_fx);
        true
    }

    /// Take `id` out of workspace `ws_id`'s layout, floating layer and fullscreen slot.
    fn detach_from_workspace(&mut self, id: WindowId, ws_id: WorkspaceId) {
        if self
            .workspaces
            .get(&ws_id)
            .is_some_and(|ws| ws.fullscreen_window == Some(id))
        {
            self.exit_fullscreen(ws_id);
        }
        let input = self.output_of(ws_id).map(|o| self.layout_input(o));
        if let Some(ws) = self.workspaces.get_mut(&ws_id) {
            let removed = ws.layout.remove_window(id);
            if removed {
                if let Some(inp) = input {
                    ws.layout.reflow_to_fill(inp);
                }
            }
            ws.floating.retain(|&w| w != id);
        }
        if let Some(win) = self.windows.get_mut(&id) {
            win.flags.floating = false;
        }
    }

    /// Move window `id` into workspace `to`'s viewport (at `edge` when moving horizontally
    /// across viewports, or beside its active window for vertical moves), subdividing cleanly to
    /// fill 100% of usable width.
    fn move_window_to_workspace_edge(
        &mut self,
        id: WindowId,
        to: WorkspaceId,
        edge: Option<Side>,
    ) -> bool {
        let Some(from) = self.workspace_of(id) else {
            return false;
        };
        if from == to || !self.workspaces.contains_key(&to) {
            return false;
        }
        let Some(to_out) = self.output_of(to) else {
            return false;
        };
        let to_input = self.layout_input(to_out);
        self.detach_from_workspace(id, from);
        if let Some(ws) = self.workspaces.get_mut(&to) {
            let view_offset = ws.target_view_offset;
            match edge {
                Some(side) => ws
                    .layout
                    .insert_at_edge(id, side, to_input, view_offset, true),
                None => {
                    let near = ws.layout.active_window();
                    ws.layout.insert_split_window(
                        id,
                        near,
                        SplitPlacement::Default,
                        to_input,
                        view_offset,
                        true,
                    );
                }
            }
        }
        self.window_workspace.insert(id, to);
        self.update_view_target(from);
        self.update_view_target(to);
        true
    }

    /// Move `id` from `from` into the adjacent 2D grid viewport in `dir`, guarding against
    /// sole-window trailing-empty churn, switching focus/active viewport to the destination, and
    /// normalizing/relayouting cleanly in a single pass.
    fn move_window_across_grid(&mut self, id: WindowId, from: WorkspaceId, dir: Direction) -> bool {
        let Some(to) = self.neighbour_workspace_dir(from, dir) else {
            return false;
        };
        if self.is_sole_window_move_to_trailing_empty(id, from, to, dir) {
            return false;
        }
        let entry_edge = match dir {
            Direction::Left => Some(Side::Right),
            Direction::Right => Some(Side::Left),
            Direction::Up | Direction::Down => None,
        };
        if !self.move_window_to_workspace_edge(id, to, entry_edge) {
            return false;
        }
        self.show_workspace(to);
        if let Some(to_out) = self.output_of(to) {
            self.seat.active_output = Some(to_out);
        }
        let focus_fx = self.update_focus_state(Some(id));
        self.after_change(to, true);
        self.push_effect_opt(focus_fx);
        true
    }

    // --- focus ---

    /// Point the seat's keyboard focus at `focus` and return the pending [`WmEffect::FocusChanged`]
    /// without pushing it yet, so callers can run layout (`ConfigureWindow` with updated
    /// `flags.focused` and geometry) strictly before announcing `FocusChanged`.
    #[must_use]
    pub(super) fn update_focus_state(&mut self, focus: Option<WindowId>) -> Option<WmEffect> {
        let previous = self.seat.keyboard_focus;
        if previous == focus {
            return None;
        }
        if focus.is_some() {
            self.seat.set_keyboard_focus(focus);
        } else {
            self.seat.keyboard_focus = None;
        }
        if let Some(output) = focus
            .and_then(|w| self.window_workspace.get(&w))
            .and_then(|ws| self.workspaces.get(ws))
            .map(|ws| ws.output)
        {
            self.seat.active_output = Some(output);
        }
        Some(WmEffect::FocusChanged {
            previous,
            current: focus,
        })
    }

    pub(super) fn push_effect_opt(&mut self, effect: Option<WmEffect>) {
        if let Some(fx) = effect {
            self.effects.push(fx);
        }
    }

    /// Update the seat's focus to `ws`'s layout's active window and return any deferred
    /// `FocusChanged` effect to emit after relayout.
    #[must_use]
    fn focus_layout_active_deferred(&mut self, ws: WorkspaceId) -> Option<WmEffect> {
        self.workspaces
            .get(&ws)
            .and_then(|w| w.layout.active_window())
            .and_then(|active| self.update_focus_state(Some(active)))
    }

    /// Focus window `id` wherever it is, switching to its workspace.
    fn focus_window_anywhere(&mut self, id: WindowId) -> bool {
        let Some(ws_id) = self.workspace_of(id) else {
            return false;
        };
        if let Some(ws) = self.workspaces.get_mut(&ws_id) {
            if !ws.floating.contains(&id) {
                ws.layout.focus_window(id);
            }
        }
        self.show_workspace(ws_id);
        let focus_fx = self.update_focus_state(Some(id));
        self.after_change(ws_id, true);
        self.push_effect_opt(focus_fx);
        true
    }

    // --- fullscreen ---

    /// Leave fullscreen on `ws`, restoring the view offset saved on entering it.
    fn exit_fullscreen(&mut self, ws_id: WorkspaceId) {
        let Some(ws) = self.workspaces.get_mut(&ws_id) else {
            return;
        };
        let Some(id) = ws.fullscreen_window.take() else {
            return;
        };
        if let Some(saved) = ws.saved_view_offset.take() {
            ws.target_view_offset = saved;
        }
        if let Some(win) = self.windows.get_mut(&id) {
            win.flags.fullscreen = false;
        }
    }

    fn toggle_fullscreen(&mut self) {
        let Some(id) = self.seat.keyboard_focus else {
            return;
        };
        let is_fs = self
            .window_workspace
            .get(&id)
            .and_then(|ws_id| self.workspaces.get(ws_id))
            .is_some_and(|ws| ws.fullscreen_window == Some(id));
        self.set_window_fullscreen(id, !is_fs);
    }

    /// Enter or exit fullscreen for `id` idempotently (e.g. from Wayland `xdg_toplevel` requests).
    pub fn set_window_fullscreen(&mut self, id: WindowId, fullscreen: bool) {
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        let Some(ws) = self.workspaces.get(&ws_id) else {
            return;
        };
        let already = ws.fullscreen_window == Some(id);
        if already == fullscreen {
            return;
        }
        if !fullscreen {
            self.exit_fullscreen(ws_id);
            self.after_change(ws_id, false);
            return;
        }
        if ws.fullscreen_window.is_some() {
            self.exit_fullscreen(ws_id);
        }
        if self
            .resizing_windows
            .iter()
            .any(|&w| self.workspace_of(w) == Some(ws_id))
        {
            self.resizing_windows.clear();
        }
        if self.is_floating_window(id) {
            self.set_floating(id, false);
        }
        let Some(ws) = self.workspaces.get_mut(&ws_id) else {
            return;
        };
        ws.layout.isolate_window(id);
        ws.layout.focus_window(id);
        ws.saved_view_offset = Some(ws.target_view_offset);
        ws.fullscreen_window = Some(id);
        let focus_fx = if self.is_active_workspace(ws_id) {
            self.update_focus_state(Some(id))
        } else {
            None
        };
        self.after_change(ws_id, true);
        self.push_effect_opt(focus_fx);
    }

    /// Maximize (full column width) or un-maximize `id` idempotently.
    pub fn set_window_maximized(&mut self, id: WindowId, maximized: bool) {
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        let exited_fs = if maximized
            && self
                .workspaces
                .get(&ws_id)
                .is_some_and(|ws| ws.fullscreen_window == Some(id))
        {
            self.exit_fullscreen(ws_id);
            true
        } else {
            false
        };
        if maximized && self.is_floating_window(id) {
            self.set_floating(id, false);
        }
        let changed = self
            .workspaces
            .get_mut(&ws_id)
            .is_some_and(|ws| ws.layout.set_window_full_width(id, maximized));
        if changed || exited_fs || maximized {
            self.after_change(ws_id, true);
        }
    }

    // --- floating ---

    /// Move `id` between its workspace's strip and its floating layer.
    fn set_floating(&mut self, id: WindowId, floating: bool) {
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        let input = self.layout_input(output);
        let wa = self.working_area(output);
        if self.resizing_windows.contains(&id) {
            self.resizing_windows.clear();
        }
        if floating {
            if self
                .workspaces
                .get(&ws_id)
                .is_some_and(|w| w.fullscreen_window == Some(id))
            {
                self.exit_fullscreen(ws_id);
            }
            let Some(ws) = self.workspaces.get_mut(&ws_id) else {
                return;
            };
            if ws.floating.contains(&id) {
                return;
            }
            if ws.layout.remove_window(id) {
                ws.layout.reflow_to_fill(input);
            }
            ws.floating.push(id);
            let out_size = self
                .outputs
                .get(&output)
                .map_or((wa.width, wa.height), |o| o.logical_size);
            let titlebar_height = self.titlebar_height;
            if let Some(win) = self.windows.get_mut(&id) {
                win.flags.floating = true;
                if win.floating_rect.is_none() {
                    let (w, h) = Self::fit_floating_size(
                        win.constraints,
                        win.bounds.width.min(wa.width * FLOAT_MAX_SHARE),
                        win.bounds.height.min(wa.height * FLOAT_MAX_SHARE),
                        out_size,
                        titlebar_height,
                    );
                    let c = wa.center();
                    let (x, y) =
                        Self::clamp_floating_origin(c.x - w / 2.0, c.y - h / 2.0, w, h, wa);
                    win.floating_rect = Some(Rect2D::new(x, y, w, h));
                }
            }
        } else {
            let Some(ws) = self.workspaces.get_mut(&ws_id) else {
                return;
            };
            if !ws.floating.contains(&id) {
                return;
            }
            ws.floating.retain(|&w| w != id);
            let near = ws.layout.active_window();
            let vo = ws.target_view_offset;
            ws.layout
                .insert_split_window(id, near, SplitPlacement::Default, input, vo, true);
            if let Some(win) = self.windows.get_mut(&id) {
                win.flags.floating = false;
            }
        }
    }

    /// The size a floating window gets on an output of `out_size` when it asks for
    /// `width` x `height`: what its constraints allow, between the floating minimum and the output,
    /// accounting for `chrome_height` (e.g. titlebar height) when snapping `step_y`.
    pub(super) fn fit_floating_size(
        constraints: SizeConstraints,
        width: f32,
        height: f32,
        out_size: (f32, f32),
        chrome_height: f32,
    ) -> (f32, f32) {
        let chrome = if chrome_height.is_finite() {
            chrome_height.max(0.0)
        } else {
            0.0
        };
        let max_w = out_size.0.max(FLOAT_MIN_WIDTH);
        let max_h = out_size.1.max(FLOAT_MIN_HEIGHT);
        let (w, mut h) = constraints.clamp_size_with_chrome_inset(
            width.clamp(FLOAT_MIN_WIDTH, max_w),
            height.clamp(FLOAT_MIN_HEIGHT, max_h),
            chrome,
        );
        if h < FLOAT_MIN_HEIGHT {
            if let Some(sy) = constraints.step_y.filter(|&s| s.is_finite() && s > 0.0) {
                let needed_content = (FLOAT_MIN_HEIGHT - chrome).max(constraints.min_height);
                let snapped_up = (needed_content / sy).ceil() * sy;
                let within_max = constraints
                    .max_height
                    .is_none_or(|mh| snapped_up <= mh.max(constraints.min_height));
                if within_max && snapped_up + chrome <= max_h {
                    h = snapped_up + chrome;
                }
            }
        }
        (
            w.clamp(FLOAT_MIN_WIDTH, max_w),
            h.clamp(FLOAT_MIN_HEIGHT, max_h),
        )
    }

    /// Clamp a floating window's origin so at least [`FLOAT_MIN_VISIBLE_PX`] (or the window/area
    /// extent when smaller) stays reachable inside `working_area`, and its top edge never hides
    /// behind a top exclusive-zone bar.
    fn clamp_floating_origin(
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        working_area: Rect2D,
    ) -> (f32, f32) {
        let min_vis_x = FLOAT_MIN_VISIBLE_PX.min(width).min(working_area.width);
        let min_vis_y = FLOAT_MIN_VISIBLE_PX.min(height).min(working_area.height);
        let min_x = working_area.x + min_vis_x - width;
        let max_x = (working_area.right() - min_vis_x).max(min_x);
        let min_y = working_area.y;
        let max_y = (working_area.bottom() - min_vis_y).max(min_y);
        (x.clamp(min_x, max_x), y.clamp(min_y, max_y))
    }

    fn move_floating(&mut self, id: WindowId, x: f32, y: f32) {
        if !x.is_finite() || !y.is_finite() || !self.is_floating_window(id) {
            return;
        }
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        let wa = self.working_area(output);
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        let Some(mut rect) = win.floating_rect else {
            return;
        };
        let (cx, cy) = Self::clamp_floating_origin(x, y, rect.width, rect.height, wa);
        rect.x = cx;
        rect.y = cy;
        win.floating_rect = Some(rect);
        self.place_again(ws_id, output, false);
    }

    fn resize_floating(&mut self, id: WindowId, x: f32, y: f32, width: f32, height: f32) {
        if !x.is_finite()
            || !y.is_finite()
            || !width.is_finite()
            || !height.is_finite()
            || !self.is_floating_window(id)
        {
            return;
        }
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        let Some(out_size) = self.outputs.get(&output).map(|o| o.logical_size) else {
            return;
        };
        let wa = self.working_area(output);
        let titlebar_height = self.titlebar_height;
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        let (final_w, final_h) =
            Self::fit_floating_size(win.constraints, width, height, out_size, titlebar_height);
        let (cx, cy) = Self::clamp_floating_origin(x, y, final_w, final_h, wa);
        win.floating_rect = Some(Rect2D::new(cx, cy, final_w, final_h));
        self.place_again(ws_id, output, true);
    }

    fn raise_floating(&mut self, id: WindowId) {
        if !self.is_floating_window(id) {
            return;
        }
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        if let Some(ws) = self.workspaces.get_mut(&ws_id) {
            ws.floating.retain(|&w| w != id);
            ws.floating.push(id);
        }
        let switched = self.show_workspace(ws_id);
        let focus_fx = self.update_focus_state(Some(id));
        if switched {
            self.normalize_workspaces(output);
        }
        self.place_again(ws_id, output, true);
        self.push_effect_opt(focus_fx);
    }

    // --- interactive resize drag state ---

    /// Replace the set of actively resizing windows and re-configure all affected workspaces so
    /// newly resizing windows receive `flags.resizing = true` and ended ones receive
    /// `flags.resizing = false` (even when bounds are unchanged).
    fn set_resizing_windows(&mut self, next: BTreeSet<WindowId>) -> bool {
        if self.resizing_windows == next {
            return !next.is_empty();
        }
        let mut affected: BTreeSet<(WorkspaceId, OutputId)> = BTreeSet::new();
        for &id in self.resizing_windows.iter().chain(next.iter()) {
            if let Some(ws_id) = self.workspace_of(id) {
                if let Some(output) = self.output_of(ws_id) {
                    affected.insert((ws_id, output));
                }
            }
        }
        self.resizing_windows = next;
        for (ws_id, output) in affected {
            self.place_again(ws_id, output, true);
        }
        true
    }

    /// Begin an interactive live column-seam resize drag between `left_col` and `left_col + 1` on
    /// the active workspace, marking every coupled window with `WindowStateFlags::resizing = true`.
    pub fn begin_resize_column_seam(&mut self, left_col: usize) -> bool {
        let Some(ws_id) = self.active_workspace() else {
            return false;
        };
        let Some(ws) = self.workspaces.get(&ws_id) else {
            return false;
        };
        if ws.presented().is_some() {
            return false;
        }
        let ids: BTreeSet<WindowId> = ws
            .layout
            .column_seam_windows(left_col)
            .into_iter()
            .collect();
        if ids.is_empty() {
            return false;
        }
        self.set_resizing_windows(ids)
    }

    /// Begin an interactive live stack-seam resize drag between stacked panes `top_idx` and
    /// `top_idx + 1` in column `col` on the active workspace, marking both panes with
    /// `WindowStateFlags::resizing = true`.
    pub fn begin_resize_stack_seam(&mut self, col: usize, top_idx: usize) -> bool {
        let Some(ws_id) = self.active_workspace() else {
            return false;
        };
        let Some(ws) = self.workspaces.get(&ws_id) else {
            return false;
        };
        if ws.presented().is_some() {
            return false;
        }
        let ids: BTreeSet<WindowId> = ws
            .layout
            .stack_seam_windows(col, top_idx)
            .into_iter()
            .collect();
        if ids.is_empty() {
            return false;
        }
        self.set_resizing_windows(ids)
    }

    /// Begin an interactive live edge/corner resize drag on floating `window`, marking it with
    /// `WindowStateFlags::resizing = true`.
    pub fn begin_resize_floating(&mut self, window: WindowId) -> bool {
        if !self.is_floating_window(window) || !self.windows.contains_key(&window) {
            return false;
        }
        let mut ids = BTreeSet::new();
        ids.insert(window);
        self.set_resizing_windows(ids)
    }

    /// Finish an active interactive resize drag, clearing `WindowStateFlags::resizing` and
    /// emitting a final `ConfigureWindow { resizing: false, ... }` for every resized window even
    /// if its bounds did not change on release. Returns `true` if a drag was active.
    pub fn finish_resize_drag(&mut self) -> bool {
        if self.resizing_windows.is_empty() {
            return false;
        }
        self.set_resizing_windows(BTreeSet::new())
    }

    /// Cancel an active interactive resize drag (e.g. on Escape, blur, or output close),
    /// clearing `WindowStateFlags::resizing` and emitting a final `ConfigureWindow { resizing: false, ... }`
    /// for every resized window. Returns `true` if a drag was active.
    pub fn cancel_resize_drag(&mut self) -> bool {
        self.finish_resize_drag()
    }

    /// Whether `window` is currently participating in an active live resize drag.
    #[must_use]
    pub fn is_window_resizing(&self, window: WindowId) -> bool {
        self.resizing_windows.contains(&window)
    }

    /// Whether any interactive resize drag is currently active.
    #[must_use]
    pub fn has_active_resize_drag(&self) -> bool {
        !self.resizing_windows.is_empty()
    }

    // --- layer surfaces ---

    /// Add a layer surface to `output` (visible). An `Exclusive` keyboard surface takes the
    /// seat's layer focus.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors the fields of WmAction::AddLayerSurface"
    )]
    pub fn add_layer_surface(
        &mut self,
        output: OutputId,
        surface: SurfaceId,
        layer: LayerZ,
        anchor: LayerAnchor,
        size: (f32, f32),
        margin: [f32; 4],
        exclusive_zone: f32,
        keyboard: KeyboardInteractivity,
    ) -> Option<LayerSurfaceId> {
        if !self.outputs.contains_key(&output) {
            return None;
        }
        let id = LayerSurfaceId(self.alloc_id());
        self.layers.insert(
            id,
            LayerSurface {
                id,
                surface,
                output,
                layer,
                anchor,
                size,
                margin,
                exclusive_zone,
                keyboard,
                visible: true,
            },
        );
        if keyboard == KeyboardInteractivity::Exclusive {
            self.seat.keyboard_layer = Some(id);
        }
        self.after_output_change(output);
        Some(id)
    }

    /// Remove a layer surface. Whether it existed.
    pub fn remove_layer_surface(&mut self, id: LayerSurfaceId) -> bool {
        let Some(ls) = self.layers.remove(&id) else {
            return false;
        };
        if self.seat.keyboard_layer == Some(id) {
            self.seat.keyboard_layer = None;
        }
        self.after_output_change(ls.output);
        true
    }

    fn set_layer_visible(&mut self, id: LayerSurfaceId, visible: bool) {
        let Some(ls) = self.layers.get_mut(&id) else {
            return;
        };
        if ls.visible == visible {
            return;
        }
        ls.visible = visible;
        let output = ls.output;
        if !visible && self.seat.keyboard_layer == Some(id) {
            self.seat.keyboard_layer = None;
        }
        self.after_output_change(output);
    }

    /// Re-fit all workspaces on `output` after its working area or size changed.
    fn after_output_change(&mut self, output: OutputId) {
        self.rebuild_layer_cache_for(output);
        let ws_ids = self
            .outputs
            .get(&output)
            .map(|o| o.workspaces.clone())
            .unwrap_or_default();
        for ws in ws_ids {
            self.update_view_target(ws);
        }
        self.normalize_workspaces(output);
        self.relayout_all();
    }

    // --- dispatch ---

    /// Execute a [`WmAction`] and emit resulting [`WmEffect`]s.
    pub fn dispatch(&mut self, action: WmAction) {
        match action {
            WmAction::FocusDir(dir) => self.focus_dir(dir),
            WmAction::FocusWindow(id) => {
                self.focus_window_anywhere(id);
            }
            WmAction::FocusFirst | WmAction::FocusLast => {
                let Some(ws_id) = self.active_workspace() else {
                    return;
                };
                if let Some(ws) = self.workspaces.get_mut(&ws_id) {
                    if action == WmAction::FocusFirst {
                        ws.layout.focus_first();
                    } else {
                        ws.layout.focus_last();
                    }
                }
                let focus_fx = self.focus_layout_active_deferred(ws_id);
                self.after_change(ws_id, true);
                self.push_effect_opt(focus_fx);
            }
            WmAction::MoveDir(dir) => self.move_dir(dir),
            WmAction::ConsumeOrExpel(side) => {
                self.with_focused_layout(|ws, _| ws.layout.consume_or_expel(side));
            }
            WmAction::PivotWindow { dir } => self.pivot_window(dir),
            WmAction::ResizeColumnSeam { left_col, delta_px } => {
                self.with_active_layout_unpresented(|ws, input| {
                    ws.layout.resize_column_seam(left_col, delta_px, input)
                });
            }
            WmAction::ResizeStackSeam {
                col,
                top_idx,
                delta_px,
            } => {
                self.with_active_layout_unpresented(|ws, input| {
                    ws.layout.resize_stack_seam(col, top_idx, delta_px, input)
                });
            }
            WmAction::BeginResizeColumnSeam { left_col } => {
                self.begin_resize_column_seam(left_col);
            }
            WmAction::BeginResizeStackSeam { col, top_idx } => {
                self.begin_resize_stack_seam(col, top_idx);
            }
            WmAction::BeginResizeFloating(window) => {
                self.begin_resize_floating(window);
            }
            WmAction::EndResizeDrag => {
                self.finish_resize_drag();
            }
            WmAction::ResizeFocusedCoupled { dx_px, dy_px } => {
                self.resize_focused_coupled(dx_px, dy_px);
            }
            WmAction::EqualizeSplits => {
                self.with_active_layout_unpresented(|ws, input| ws.layout.equalize_splits(input));
            }
            WmAction::CycleWidthPreset { forward } => {
                self.with_focused_layout(|ws, input| ws.layout.cycle_width_preset(forward, input));
            }
            WmAction::CycleHeightPreset { forward } => {
                self.with_focused_layout(|ws, input| ws.layout.cycle_height_preset(forward, input));
            }
            WmAction::ToggleFullWidth => {
                self.with_focused_layout(|ws, _| ws.layout.toggle_full_width());
            }
            WmAction::ToggleTabbed => {
                self.with_focused_layout(|ws, _| ws.layout.toggle_tabbed());
            }
            WmAction::ToggleFullscreen => self.toggle_fullscreen(),
            WmAction::ToggleFloating => {
                let Some(id) = self.seat.keyboard_focus else {
                    return;
                };
                let floating = !self.is_floating_window(id);
                self.set_floating(id, floating);
                if let Some(ws) = self.workspace_of(id) {
                    self.after_change(ws, true);
                }
            }
            WmAction::MoveFloating { window, x, y } => self.move_floating(window, x, y),
            WmAction::ResizeFloating {
                window,
                x,
                y,
                width,
                height,
            } => self.resize_floating(window, x, y, width, height),
            WmAction::RaiseFloating(window) => self.raise_floating(window),
            WmAction::ToggleOverview => self.toggle_overview(false),
            WmAction::ToggleFitAllOverview => self.toggle_overview(true),
            WmAction::ToggleProjection => {
                let next = match self.projection {
                    CameraProjection::Ortho => CameraProjection::Perspective,
                    CameraProjection::Perspective => CameraProjection::Ortho,
                };
                self.set_projection(next);
            }
            WmAction::SetProjection(p) => self.set_projection(p),
            WmAction::SwitchWorkspace(ws) => {
                self.switch_workspace(ws);
            }
            WmAction::SwitchWorkspaceIndex(i) => {
                let target = self
                    .seat
                    .active_output
                    .and_then(|o| self.outputs.get(&o))
                    .and_then(|o| o.workspace_grid.get(i).and_then(|row| row.first()))
                    .copied();
                if let Some(ws) = target {
                    self.switch_workspace(ws);
                }
            }
            WmAction::CreateWorkspace { output, name } => {
                if let Some(ws) = self.create_workspace(output, &name) {
                    self.switch_workspace(ws);
                }
            }
            WmAction::CloseFocused => {
                if let Some(id) = self.seat.keyboard_focus {
                    self.close_window(id);
                }
            }
            WmAction::CloseWindow(id) => {
                self.close_window(id);
            }
            WmAction::SetWorkspaceTag {
                workspace,
                key,
                value,
            } => {
                if let Some(ws) = self.workspaces.get_mut(&workspace) {
                    if value.is_empty() {
                        ws.tags.remove(&key);
                    } else {
                        ws.tags.insert(key, value);
                    }
                    let output = ws.output;
                    self.effects.push(WmEffect::Damage { output });
                }
            }
            WmAction::AddLayerSurface {
                output,
                surface,
                layer,
                anchor,
                size,
                margin,
                exclusive_zone,
                keyboard,
            } => {
                self.add_layer_surface(
                    output,
                    surface,
                    layer,
                    anchor,
                    size,
                    margin,
                    exclusive_zone,
                    keyboard,
                );
            }
            WmAction::RemoveLayerSurface(id) => {
                self.remove_layer_surface(id);
            }
            WmAction::SetLayerVisible { id, visible } => self.set_layer_visible(id, visible),
            WmAction::ResizeOutput {
                output,
                logical_size,
                scale_factor,
            } => {
                if let Some(out) = self.outputs.get_mut(&output) {
                    out.logical_size = logical_size;
                    out.scale_factor = scale_factor.max(0.25);
                    self.after_output_change(output);
                }
            }
            WmAction::RemoveOutput(output) => {
                self.remove_output(output);
            }
            WmAction::DropWindow {
                window,
                workspace,
                local_x,
                local_y,
            } => self.drop_window(window, workspace, Vec2::new(local_x, local_y)),
        }
    }

    fn toggle_overview(&mut self, fit_all: bool) {
        let Some(output) = self.seat.active_output else {
            return;
        };
        let Some(out) = self.outputs.get_mut(&output) else {
            return;
        };
        if !out.overview || out.overview_fit_all != fit_all {
            out.overview = true;
            out.overview_fit_all = fit_all;
        } else {
            out.overview = false;
            out.overview_fit_all = false;
        }
        let overview = out.overview;
        self.effects
            .push(WmEffect::OverviewChanged { output, overview });
        if self.sync_pinned_layout_insets(output) {
            self.after_output_change(output);
        } else {
            self.effects.push(WmEffect::Damage { output });
        }
    }

    fn set_projection(&mut self, p: CameraProjection) {
        self.projection = p;
        let out_ids: Vec<OutputId> = self.outputs.keys().copied().collect();
        let mut reconciled = Vec::new();
        for out_id in out_ids {
            if self.sync_pinned_layout_insets(out_id) {
                reconciled.push(out_id);
            }
        }
        if let Some(output) = self.seat.active_output {
            self.effects.push(WmEffect::ProjectionChanged {
                output,
                projection: p,
            });
            if !reconciled.contains(&output) {
                self.effects.push(WmEffect::Damage { output });
            }
        }
        for out_id in reconciled {
            self.after_output_change(out_id);
        }
    }

    /// Run `edit` on the focused workspace's layout; when it changed anything, focus follows the
    /// layout's active window and the view refits.
    fn with_focused_layout(&mut self, edit: impl FnOnce(&mut Workspace, LayoutInput) -> bool) {
        let Some(ws_id) = self.focus_workspace() else {
            return;
        };
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        let focused = self
            .seat
            .keyboard_focus
            .filter(|&f| !self.is_floating_window(f));
        let input = self.layout_input(output);
        let Some(ws) = self.workspaces.get_mut(&ws_id) else {
            return;
        };
        if let Some(id) = focused {
            ws.layout.focus_window(id);
        }
        if edit(ws, input) {
            let focus_fx = if !self
                .seat
                .keyboard_focus
                .is_some_and(|f| self.is_floating_window(f))
            {
                self.focus_layout_active_deferred(ws_id)
            } else {
                None
            };
            self.after_change(ws_id, true);
            self.push_effect_opt(focus_fx);
        }
    }

    /// Run `edit` on the active workspace's layout when no fullscreen window covers it
    /// (preserving current keyboard focus).
    fn with_active_layout_unpresented(
        &mut self,
        edit: impl FnOnce(&mut Workspace, LayoutInput) -> bool,
    ) {
        let Some(ws_id) = self.active_workspace() else {
            return;
        };
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        let input = self.layout_input(output);
        let Some(ws) = self.workspaces.get_mut(&ws_id) else {
            return;
        };
        if ws.presented().is_some() {
            return;
        }
        if edit(ws, input) {
            self.after_change(ws_id, true);
        }
    }

    fn resize_focused_coupled(&mut self, dx_px: f32, dy_px: f32) {
        let Some(id) = self.seat.keyboard_focus else {
            return;
        };
        if self.is_floating_window(id) {
            return;
        }
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        let input = self.layout_input(output);
        let Some(ws) = self.workspaces.get_mut(&ws_id) else {
            return;
        };
        if ws.presented().is_some() {
            return;
        }
        ws.layout.focus_window(id);
        if ws.layout.resize_focused_coupled(dx_px, dy_px, input) {
            self.after_change(ws_id, true);
        }
    }

    fn pivot_window(&mut self, dir: Side) {
        let Some(id) = self.seat.keyboard_focus else {
            return;
        };
        if self.is_floating_window(id) {
            return;
        }
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        if self
            .workspaces
            .get(&ws_id)
            .is_some_and(|ws| ws.fullscreen_window == Some(id))
        {
            self.exit_fullscreen(ws_id);
        }
        let input = self.layout_input(output);
        let outcome = {
            let Some(ws) = self.workspaces.get_mut(&ws_id) else {
                return;
            };
            ws.layout.focus_window(id);
            ws.layout.pivot_window(dir, input)
        };
        match outcome {
            PivotOutcome::Pivoted => {
                let focus_fx = self.update_focus_state(Some(id));
                self.after_change(ws_id, true);
                self.push_effect_opt(focus_fx);
            }
            PivotOutcome::AtEdge(side) => {
                let grid_dir = match side {
                    Side::Left => Direction::Left,
                    Side::Right => Direction::Right,
                };
                self.move_window_across_grid(id, ws_id, grid_dir);
            }
            PivotOutcome::NoOp => {}
        }
    }

    fn focus_dir(&mut self, dir: Direction) {
        let Some(ws_id) = self.focus_workspace() else {
            return;
        };
        // From a floating window, any direction returns to the strip's active window when one
        // exists on this workspace; otherwise fall through to 2D grid navigation.
        if let Some(f) = self
            .seat
            .keyboard_focus
            .filter(|&f| self.is_floating_window(f))
        {
            let active = self
                .workspaces
                .get(&ws_id)
                .and_then(|w| w.layout.active_window());
            if let Some(active) = active.filter(|&a| a != f) {
                let focus_fx = self.update_focus_state(Some(active));
                self.after_change(ws_id, false);
                self.push_effect_opt(focus_fx);
                return;
            }
        }
        let focused_tiled = self
            .seat
            .keyboard_focus
            .filter(|&f| !self.is_floating_window(f));
        let Some(ws) = self.workspaces.get_mut(&ws_id) else {
            return;
        };
        if let Some(id) = focused_tiled {
            ws.layout.focus_window(id);
        }
        match ws.layout.focus_dir(dir) {
            FocusResult::Moved(id) => {
                let focus_fx = self.update_focus_state(Some(id));
                self.after_change(ws_id, true);
                self.push_effect_opt(focus_fx);
            }
            FocusResult::AtEdge(_) | FocusResult::Empty => {
                if let Some(to) = self.neighbour_workspace_dir(ws_id, dir) {
                    if let Some(to_ws) = self.workspaces.get_mut(&to) {
                        match dir {
                            Direction::Right => {
                                to_ws.layout.focus_first();
                            }
                            Direction::Left => {
                                to_ws.layout.focus_last();
                            }
                            Direction::Up | Direction::Down => {}
                        }
                    }
                    self.switch_workspace(to);
                }
            }
        }
    }

    fn move_dir(&mut self, dir: Direction) {
        let Some(id) = self.seat.keyboard_focus else {
            return;
        };
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        if self.is_floating_window(id) {
            if let Some(rect) = self
                .windows
                .get_mut(&id)
                .and_then(|w| w.floating_rect.as_mut())
            {
                match dir {
                    Direction::Left => rect.x -= FLOAT_NUDGE,
                    Direction::Right => rect.x += FLOAT_NUDGE,
                    Direction::Up => rect.y -= FLOAT_NUDGE,
                    Direction::Down => rect.y += FLOAT_NUDGE,
                }
            }
            self.after_change(ws_id, false);
            return;
        }
        let Some(ws) = self.workspaces.get_mut(&ws_id) else {
            return;
        };
        ws.layout.focus_window(id);
        if ws.layout.move_dir(dir) {
            self.after_change(ws_id, true);
            return;
        }
        self.move_window_across_grid(id, ws_id, dir);
    }

    fn drop_window(&mut self, id: WindowId, to: WorkspaceId, pt: Vec2) {
        if !self.windows.contains_key(&id) {
            return;
        }
        let Some(output) = self.output_of(to) else {
            return;
        };
        self.resizing_windows.clear();
        let from = self.workspace_of(id);
        if let Some(from) = from {
            self.detach_from_workspace(id, from);
        }
        let input = self.layout_input(output);
        if let Some(ws) = self.workspaces.get_mut(&to) {
            ws.layout.drop_window(id, pt, input);
        }
        self.window_workspace.insert(id, to);
        if let Some(from) = from.filter(|&f| f != to) {
            self.update_view_target(from);
            if let Some(from_out) = self.output_of(from) {
                if from_out != output {
                    self.normalize_workspaces(from_out);
                }
            }
        }
        if !self.is_active_workspace(to) {
            self.show_workspace(to);
            self.seat.active_output = Some(output);
        }
        let focus_fx = self.update_focus_state(Some(id));
        self.after_change(to, true);
        self.push_effect_opt(focus_fx);
    }

    // --- layout passes ---

    /// After a change to `ws`: refit its view (`follow_view`), keep its output's workspaces
    /// dynamic, and relayout.
    fn after_change(&mut self, ws: WorkspaceId, follow_view: bool) {
        if follow_view {
            self.update_view_target(ws);
        }
        if let Some(output) = self.output_of(ws) {
            self.normalize_workspaces(output);
        }
        self.relayout_all();
    }

    /// Point `ws`'s target view offset at its active column by the centering rule, immediately
    /// zeroing offsets on empty workspaces and clamping stale overhanging `view_offset` values
    /// when a strip shrinks or `working_area` widens.
    fn update_view_target(&mut self, ws_id: WorkspaceId) {
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        let input = self.layout_input(output);
        if let Some(ws) = self.workspaces.get_mut(&ws_id) {
            if ws.layout.is_empty() {
                ws.target_view_offset = 0.0;
                ws.view_offset = 0.0;
                return;
            }
            ws.target_view_offset = ws.layout.view_target(input, ws.target_view_offset);
            if self.centering != Centering::Always {
                let max_offset = ws.layout.max_view_offset(input);
                ws.view_offset = ws.view_offset.clamp(0.0, max_offset);
            }
        }
    }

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

    /// Snap every workspace's `view_offset` straight to its `target_view_offset` (no easing),
    /// re-placing any workspace that moved. Returns `true` if any workspace snapped.
    pub fn snap_views(&mut self) -> bool {
        let mut moved = Vec::new();
        for ws in self.workspaces.values_mut() {
            if ws.view_offset != ws.target_view_offset {
                ws.view_offset = ws.target_view_offset;
                moved.push((ws.id, ws.output));
            }
        }
        let any = !moved.is_empty();
        for (ws, output) in moved {
            self.place_again(ws, output, false);
        }
        any
    }

    /// Snap the `view_offset` of every workspace belonging to `output` straight to its
    /// `target_view_offset` (no easing), re-placing any workspace that moved while leaving
    /// workspaces on other outputs untouched. Returns `true` if any workspace snapped.
    pub fn snap_views_for_output(&mut self, output: OutputId) -> bool {
        let mut moved = Vec::new();
        for ws in self.workspaces.values_mut() {
            if ws.output == output && ws.view_offset != ws.target_view_offset {
                ws.view_offset = ws.target_view_offset;
                moved.push(ws.id);
            }
        }
        let any = !moved.is_empty();
        for ws in moved {
            self.place_again(ws, output, false);
        }
        any
    }

    /// Ease every workspace's view offset toward its target by `dt_secs`, re-placing the windows
    /// that scrolled (no configures: sizes are unchanged). Whether any view is still moving.
    pub fn tick(&mut self, dt_secs: f32) -> bool {
        self.tick_workspaces(None, dt_secs)
    }

    /// Ease only `output`'s workspaces' view offsets toward their targets by `dt_secs`, re-placing
    /// scrolled windows on `output` alone so mixed-rate multi-output hosts never wake or double-step
    /// sibling outputs. Returns whether any workspace on `output` is still moving.
    pub fn tick_output(&mut self, output: OutputId, dt_secs: f32) -> bool {
        self.tick_workspaces(Some(output), dt_secs)
    }

    /// Whether any workspace owned by `output` currently has an unsettled `view_offset` animation.
    #[must_use]
    pub fn has_pending_view_animation(&self, output: OutputId) -> bool {
        self.workspaces
            .values()
            .any(|ws| ws.output == output && (ws.target_view_offset - ws.view_offset) != 0.0)
    }

    fn tick_workspaces(&mut self, filter_output: Option<OutputId>, dt_secs: f32) -> bool {
        let ease = if self.view_ease_rate.is_finite() && self.view_ease_rate > 0.0 {
            self.view_ease_rate
        } else {
            VIEW_EASE_RATE
        };
        let snap = if self.view_snap.is_finite() && self.view_snap > 0.0 {
            self.view_snap
        } else {
            VIEW_SNAP
        };
        let k = 1.0 - (-ease * dt_secs.max(0.0)).exp();
        const STACK_MOVED: usize = 8;
        let mut moved_stack = [(WorkspaceId(0), OutputId(0)); STACK_MOVED];
        let mut moved_len = 0usize;
        let mut moved_overflow = Vec::new();
        let mut animating = false;
        for ws in self.workspaces.values_mut() {
            if filter_output.is_some_and(|out| ws.output != out) {
                continue;
            }
            let diff = ws.target_view_offset - ws.view_offset;
            if diff == 0.0 {
                continue;
            }
            if diff.abs() <= snap {
                ws.view_offset = ws.target_view_offset;
            } else {
                let prev = ws.view_offset;
                let next = prev + diff * k;
                if (dt_secs > 0.0 && next == prev) || (ws.target_view_offset - next).abs() <= snap {
                    ws.view_offset = ws.target_view_offset;
                } else {
                    ws.view_offset = next;
                    animating = true;
                }
            }
            if moved_len < STACK_MOVED {
                moved_stack[moved_len] = (ws.id, ws.output);
                moved_len += 1;
            } else {
                moved_overflow.push((ws.id, ws.output));
            }
        }
        for &(ws, output) in &moved_stack[..moved_len] {
            self.place_again(ws, output, false);
        }
        for (ws, output) in moved_overflow {
            self.place_again(ws, output, false);
        }
        animating
    }

    /// Arrange `output`'s layer surfaces into `(working_area, placed)` without caching.
    fn compute_layers_for_output(
        &self,
        output: OutputId,
        output_size: (f32, f32),
    ) -> (Rect2D, Vec<PlacedLayer>) {
        const STACK_CAP: usize = 16;
        let mut stack: [Option<&LayerSurface>; STACK_CAP] = [None; STACK_CAP];
        let mut count = 0usize;
        let mut overflow: Vec<&LayerSurface> = Vec::new();
        for ls in self.layers.values() {
            if ls.output != output {
                continue;
            }
            if overflow.is_empty() && count < STACK_CAP {
                stack[count] = Some(ls);
                count += 1;
            } else {
                if overflow.is_empty() {
                    overflow.reserve(STACK_CAP + 4);
                    for s in stack[..count].iter().flatten() {
                        overflow.push(s);
                    }
                }
                overflow.push(ls);
            }
        }
        if overflow.is_empty() {
            let mut refs: [&LayerSurface; STACK_CAP] = match stack[0] {
                Some(first) => [first; STACK_CAP],
                None => return arrange_layers(output_size, &[]),
            };
            for i in 1..count {
                if let Some(s) = stack[i] {
                    refs[i] = s;
                }
            }
            let slice = &mut refs[..count];
            slice.sort_by_key(|ls| (ls.layer, ls.id));
            arrange_layers(output_size, slice)
        } else {
            overflow.sort_by_key(|ls| (ls.layer, ls.id));
            arrange_layers(output_size, &overflow)
        }
    }

    /// Recompute and store cached `(working_area, placed)` for `output`.
    fn rebuild_layer_cache_for(&mut self, output: OutputId) {
        let Some(output_size) = self.outputs.get(&output).map(|o| o.logical_size) else {
            self.layer_cache.remove(&output);
            return;
        };
        let (working_area, placed) = self.compute_layers_for_output(output, output_size);
        self.layer_cache.insert(
            output,
            OutputLayerCache {
                output_size,
                working_area,
                placed,
            },
        );
    }

    /// Borrow the cached `(working_area, &[PlacedLayer])` for `output` with zero allocations.
    ///
    /// Returns `(Rect2D::ZERO, &[])` when `output` is unknown or has not been laid out yet.
    #[must_use]
    pub fn layers_for_output_cached(&self, output: OutputId) -> (Rect2D, &[PlacedLayer]) {
        let Some(out) = self.outputs.get(&output) else {
            return (Rect2D::ZERO, &[]);
        };
        if let Some(cached) = self.layer_cache.get(&output) {
            if cached.output_size == out.logical_size {
                return (cached.working_area, &cached.placed);
            }
        }
        (
            self.compute_working_area_uncached(output, out.logical_size),
            &[],
        )
    }

    /// Compute working area and placed layer surfaces for `output`.
    #[must_use]
    pub fn layers_for_output(&self, output: OutputId) -> (Rect2D, Vec<PlacedLayer>) {
        let Some(out) = self.outputs.get(&output) else {
            return (Rect2D::ZERO, Vec::new());
        };
        if let Some(cached) = self.layer_cache.get(&output) {
            if cached.output_size == out.logical_size {
                return (cached.working_area, cached.placed.clone());
            }
        }
        self.compute_layers_for_output(output, out.logical_size)
    }

    /// Compute cumulative world-X offsets (`col_x[grid_col]`) for `out`'s 2D growing grid into
    /// caller-provided `offsets` slice so common grids avoid heap allocation.
    fn fill_grid_column_offsets(&self, out: &Output, input: LayoutInput, offsets: &mut [f32]) {
        let max_cols = offsets.len();
        if max_cols == 0 {
            return;
        }
        let wa = input.working_area;
        let base_cell_w = out.logical_size.0.max(wa.x + wa.width).max(1.0);
        let spacing = self.workspace_x_spacing.max(0.0);

        const STACK_COLS: usize = 16;
        let mut compute = |col_right: &mut [f32], col_left_overhang: &mut [f32]| {
            for row in &out.workspace_grid {
                for (c, &ws_id) in row.iter().enumerate() {
                    let Some(ws) = self.workspaces.get(&ws_id) else {
                        continue;
                    };
                    let strip_w = ws.layout.content_width(input).max(0.0);
                    let active_scroll = ws.view_offset.max(ws.target_view_offset).max(0.0);
                    match self.navigation_mode {
                        NavigationMode::CameraPan => {
                            let right = (wa.x + strip_w).max(base_cell_w + active_scroll);
                            col_right[c] = col_right[c].max(right);
                        }
                        NavigationMode::RowSlide => {
                            let right = (wa.x + strip_w).max(base_cell_w);
                            col_right[c] = col_right[c].max(right);
                            if c > 0 {
                                let overhang = (active_scroll - wa.x).max(0.0);
                                col_left_overhang[c] = col_left_overhang[c].max(overhang);
                            }
                        }
                    }
                }
            }
            let mut x = 0.0f32;
            for c in 0..max_cols {
                if c > 0 {
                    x += col_right[c - 1] + spacing + col_left_overhang[c];
                }
                offsets[c] = x;
            }
        };

        if max_cols <= STACK_COLS {
            let mut col_right = [base_cell_w; STACK_COLS];
            let mut col_left_overhang = [0.0f32; STACK_COLS];
            compute(
                &mut col_right[..max_cols],
                &mut col_left_overhang[..max_cols],
            );
        } else {
            let mut col_right = vec![base_cell_w; max_cols];
            let mut col_left_overhang = vec![0.0f32; max_cols];
            compute(&mut col_right, &mut col_left_overhang);
        }
    }

    /// Recompute layout poses, clip boxes, and `Configure` effects (for windows whose size or
    /// state changed) for all workspaces, announcing changed live working areas.
    pub fn relayout_all(&mut self) {
        const STACK_OUTS: usize = 4;
        if self.outputs.len() <= STACK_OUTS {
            let mut out_buf = [OutputId(0); STACK_OUTS];
            let mut n = 0usize;
            for &id in self.outputs.keys() {
                out_buf[n] = id;
                n += 1;
            }
            for &out_id in &out_buf[..n] {
                self.relayout_output(out_id);
            }
        } else {
            let out_ids: Vec<OutputId> = self.outputs.keys().copied().collect();
            for out_id in out_ids {
                self.relayout_output(out_id);
            }
        }
    }

    fn relayout_output(&mut self, out_id: OutputId) {
        // Refresh cached layer geometry first so direct `wm.layers` edits followed by
        // `relayout_all()` always observe up-to-date `working_area` and `placed` rects.
        self.rebuild_layer_cache_for(out_id);
        let live_working_area = self.working_area(out_id);
        if self.working_areas.get(&out_id) != Some(&live_working_area) {
            let first = !self.working_areas.contains_key(&out_id);
            self.working_areas.insert(out_id, live_working_area);
            if !first {
                self.effects.push(WmEffect::WorkingAreaChanged {
                    output: out_id,
                    working_area: live_working_area,
                });
            }
        }
        let input = self.layout_input(out_id);
        let layout_area = input.working_area;
        let Some(out) = self.outputs.get(&out_id) else {
            return;
        };
        let (ox, oy) = out.position;
        let max_cols = out.workspace_grid.iter().map(Vec::len).max().unwrap_or(0);
        let row_stride = out.logical_size.1.max(layout_area.y + layout_area.height)
            + self.workspace_y_spacing.max(0.0);
        let fallback_stride = out.logical_size.0.max(layout_area.x + layout_area.width)
            + self.workspace_x_spacing.max(0.0);

        const STACK_COLS: usize = 16;
        let mut stack_offsets = [0.0f32; STACK_COLS];
        let mut heap_offsets = Vec::new();
        let col_offsets: &[f32] = if max_cols <= STACK_COLS {
            self.fill_grid_column_offsets(out, input, &mut stack_offsets[..max_cols]);
            &stack_offsets[..max_cols]
        } else {
            heap_offsets.resize(max_cols, 0.0);
            self.fill_grid_column_offsets(out, input, &mut heap_offsets);
            &heap_offsets
        };

        const STACK_WS: usize = 16;
        let mut ws_stack = [WorkspaceId(0); STACK_WS];
        let ws_heap: Vec<WorkspaceId>;
        let ws_len = out.workspaces.len();
        let ws_ids: &[WorkspaceId] = if ws_len <= STACK_WS {
            ws_stack[..ws_len].copy_from_slice(&out.workspaces);
            &ws_stack[..ws_len]
        } else {
            ws_heap = out.workspaces.clone();
            &ws_heap
        };

        for &ws_id in ws_ids {
            if let Some(ws) = self.workspaces.get_mut(&ws_id) {
                let col_x = col_offsets
                    .get(ws.grid_col)
                    .copied()
                    .unwrap_or((ws.grid_col as f32) * fallback_stride);
                let row_y = -(ws.grid_row as f32) * row_stride;
                let row_z = -(ws.grid_row as f32) * self.workspace_z_spacing;
                ws.world_origin = Vec3::new(
                    ox + layout_area.x + col_x,
                    -oy - layout_area.y + row_y,
                    row_z,
                );
            }
            self.place_workspace(ws_id, input, true);
        }
        self.effects.push(WmEffect::Damage { output: out_id });
    }

    /// Place `ws`'s windows again after a scroll or a floating change, and have `output` redrawn.
    fn place_again(&mut self, ws: WorkspaceId, output: OutputId, configure: bool) {
        let input = self.layout_input(output);
        self.place_workspace(ws, input, configure);
        self.effects.push(WmEffect::Damage { output });
    }

    /// Where `ws`'s output's top-left sits in world space on `ws`'s row.
    fn output_anchor(&self, ws: &Workspace, input: LayoutInput) -> Vec3 {
        ws.world_origin + Vec3::new(-input.working_area.x, input.working_area.y, 0.0)
    }

    /// Place `ws_id`'s windows: the strip scrolled by its view offset, its floating layer, and a
    /// presented fullscreen window; send configures for changed sizes or states when `configure`.
    fn place_workspace(&mut self, ws_id: WorkspaceId, input: LayoutInput, configure: bool) {
        let mut placed = std::mem::take(&mut self.place_scratch);
        placed.clear();

        let (presented, tiled_count, out_size) = {
            let Some(ws) = self.workspaces.get(&ws_id) else {
                self.place_scratch = placed;
                return;
            };
            let Some(out_size) = self.outputs.get(&ws.output).map(|o| o.logical_size) else {
                self.place_scratch = placed;
                return;
            };
            let windows = &self.windows;
            let depth_of = |id: WindowId| windows.get(&id).map_or(0.0, |w| w.bounds.depth);
            let (scrolled, viewport_x_offset) = match self.navigation_mode {
                NavigationMode::CameraPan => (ws.world_origin, ws.view_offset),
                NavigationMode::RowSlide => {
                    (ws.world_origin - Vec3::new(ws.view_offset, 0.0, 0.0), 0.0)
                }
            };
            ws.layout
                .layout_into(input, scrolled, &depth_of, &mut placed);
            let tiled_count = placed.len();
            let anchor = self.output_anchor(ws, input);
            let presented = ws.presented();
            if let Some(fs) = presented {
                if let Some(p) = placed.iter_mut().find(|p| p.id == fs) {
                    let local_rect = Rect2D::new(0.0, 0.0, out_size.0, out_size.1);
                    p.local_rect = local_rect;
                    p.pose = Transform3D::from_translation(
                        anchor + Vec3::new(viewport_x_offset, 0.0, self.fullscreen_z_lift),
                    );
                    p.bounds = Bounds3D::volume(out_size.0, out_size.1, depth_of(fs));
                    p.clip = ClipBox::from_slab(p.pose, p.bounds);
                    p.shown = true;
                }
            }
            for (i, &id) in ws.floating.iter().enumerate() {
                let Some(rect) = windows.get(&id).and_then(|w| w.floating_rect) else {
                    continue;
                };
                let pose = Transform3D::from_translation(
                    anchor
                        + Vec3::new(
                            rect.x + viewport_x_offset,
                            -rect.y,
                            self.floating_z_lift + i as f32 * self.floating_z_step,
                        ),
                );
                let bounds = Bounds3D::volume(rect.width, rect.height, depth_of(id));
                placed.push(PlacedWindow {
                    id,
                    local_rect: rect,
                    pose,
                    bounds,
                    clip: ClipBox::from_slab(pose, bounds),
                    shown: true,
                    tab_info: None,
                });
            }
            (presented, tiled_count, out_size)
        };

        let focus = self.seat.keyboard_focus;
        let titlebar_height = self.titlebar_height;
        for (idx, p) in placed.iter().copied().enumerate() {
            let is_floating = idx >= tiled_count
                || self
                    .workspaces
                    .get(&ws_id)
                    .is_some_and(|ws| ws.floating.contains(&p.id));
            let is_fullscreen = presented == Some(p.id);
            let is_maximized = !is_fullscreen
                && !is_floating
                && self
                    .workspaces
                    .get(&ws_id)
                    .is_some_and(|ws| ws.layout.is_window_full_width(p.id));
            let serial_needed = {
                let Some(win) = self.windows.get_mut(&p.id) else {
                    continue;
                };
                // Floating windows always clamp & snap to their `SizeConstraints` (accounting for
                // `titlebar_height` so `step_y` snaps content height rather than outer height).
                // Tiled and fullscreen windows with discrete cell-step constraints (e.g. terminals)
                // keep their allocated slot bounds fixed so live font-size zoom reflows `cols × rows`
                // inside a steady tiled frame and never clips rightmost columns in narrow splits.
                let discrete_stepped =
                    win.constraints.step_x.is_some() || win.constraints.step_y.is_some();
                let (cw, ch) = if is_floating {
                    Self::fit_floating_size(
                        win.constraints,
                        p.bounds.width,
                        p.bounds.height,
                        out_size,
                        titlebar_height,
                    )
                } else if is_fullscreen || discrete_stepped {
                    let mut w = p.bounds.width.max(1.0);
                    let mut h = p.bounds.height.max(1.0);
                    if !is_fullscreen {
                        if let Some(mw) = win.constraints.max_width {
                            w = w.min(mw.max(win.constraints.min_width));
                        }
                        if let Some(mh) = win.constraints.max_height {
                            h = h.min(mh.max(win.constraints.min_height));
                        }
                    }
                    (w, h)
                } else {
                    win.constraints.clamp_size(p.bounds.width, p.bounds.height)
                };
                win.pose = p.pose;
                win.bounds = Bounds3D::volume(cw, ch, p.bounds.depth);
                if is_floating {
                    let rect = Rect2D::new(p.local_rect.x, p.local_rect.y, cw, ch);
                    win.floating_rect = Some(rect);
                    win.local_rect = rect;
                    win.clip = Some(if cw == p.bounds.width && ch == p.bounds.height {
                        p.clip
                    } else {
                        ClipBox::from_slab(win.pose, win.bounds)
                    });
                } else {
                    // Clip to the layout slot so oversized min-width constraints never bleed over neighbors.
                    let clip_bounds = Bounds3D::volume(
                        p.bounds.width.min(cw),
                        p.bounds.height.min(ch),
                        p.bounds.depth,
                    );
                    win.clip = Some(if clip_bounds == p.bounds {
                        p.clip
                    } else {
                        ClipBox::from_slab(win.pose, clip_bounds)
                    });
                    win.local_rect = p.local_rect;
                }
                win.visible = p.shown;
                win.flags.focused = focus == Some(p.id);
                win.flags.fullscreen = is_fullscreen;
                win.flags.maximized = is_maximized;
                win.flags.resizing = self.resizing_windows.contains(&p.id);
                configure
                    && win.configured.is_none_or(|c| {
                        c.width != cw
                            || c.height != ch
                            || c.depth != p.bounds.depth
                            || c.flags != win.flags
                    })
            };
            if !serial_needed {
                continue;
            }
            let serial = self.alloc_serial();
            if let Some(win) = self.windows.get_mut(&p.id) {
                let cfg = WindowConfigure {
                    serial,
                    width: win.bounds.width,
                    height: win.bounds.height,
                    depth: win.bounds.depth,
                    flags: win.flags,
                };
                win.pending_configure = Some(cfg);
                win.configured = Some(cfg);
                self.effects.push(WmEffect::ConfigureWindow {
                    window: p.id,
                    surface: win.surface,
                    configure: cfg,
                });
            }
        }
        self.place_scratch = placed;
    }

    // --- hit testing ---

    /// The workspaces a pointer can reach on `out`: all of them in overview or perspective, else
    /// the active one (zero allocations).
    fn reachable_workspaces<'a>(&self, out: &'a Output) -> &'a [WorkspaceId] {
        if out.overview || self.projection == CameraProjection::Perspective {
            &out.workspaces
        } else {
            slice::from_ref(&out.active_workspace)
        }
    }

    /// Ray-hit test against the visible windows on `output`'s reachable workspaces: floating
    /// windows first, then a presented fullscreen window, then the tiled strip; the nearest hit
    /// of the first pass that hits wins.
    #[must_use]
    pub fn hit_test_ray(&self, output: OutputId, ray: Ray3D) -> PointerHit {
        let Some(out) = self.outputs.get(&output) else {
            return PointerHit::empty();
        };
        let mut tiers: [Option<PointerHit>; 3] = [None, None, None];
        let windows = &self.windows;
        let mut test_window = |id: WindowId, tier: HitTier| {
            let Some(win) = windows.get(&id).filter(|w| w.visible) else {
                return;
            };
            // Intersect against the slot-clipped extents so hit-testing agrees with `win.clip`.
            let hit_bounds = if win.local_rect.width > 0.0 && win.local_rect.height > 0.0 {
                Bounds3D::volume(
                    win.bounds.width.min(win.local_rect.width),
                    win.bounds.height.min(win.local_rect.height),
                    win.bounds.depth,
                )
            } else {
                win.bounds
            };
            let Some((distance, local_pos)) = ray.intersect_slab_front(win.pose, hit_bounds) else {
                return;
            };
            let slot = &mut tiers[tier as usize];
            if slot.is_none_or(|b| distance < b.distance) {
                *slot = Some(PointerHit {
                    target: HitTarget::Window(id),
                    local_pos,
                    distance,
                });
            }
        };
        for &ws_id in self.reachable_workspaces(out) {
            let Some(ws) = self.workspaces.get(&ws_id) else {
                continue;
            };
            let presented = ws.presented();
            for &id in &ws.floating {
                test_window(id, HitTier::Floating);
            }
            ws.layout.for_each_window(&mut |id| {
                let tier = if presented == Some(id) {
                    HitTier::Fullscreen
                } else {
                    HitTier::Tiled
                };
                test_window(id, tier);
            });
        }
        tiers
            .into_iter()
            .flatten()
            .next()
            .unwrap_or_else(PointerHit::empty)
    }

    /// Full pointer pick for `output`: visible `Overlay` and `Top` layer surfaces under
    /// `screen_px` (front-most first), then windows along `ray` ([`Self::hit_test_ray`]), then
    /// `Bottom` and `Background` layer surfaces.
    #[cfg(test)]
    pub(crate) fn hit_test_screen(
        &self,
        output: OutputId,
        screen_px: Vec2,
        ray: Ray3D,
    ) -> PointerHit {
        let (_, placed) = self.layers_for_output(output);
        let layer_hit = |zs: &[LayerZ]| {
            zs.iter().find_map(|z| {
                placed
                    .iter()
                    .rev()
                    .filter(|p| p.layer == *z)
                    .find(|p| p.rect.contains(screen_px))
                    .map(|p| PointerHit {
                        target: HitTarget::Layer(p.id),
                        local_pos: screen_px - Vec2::new(p.rect.x, p.rect.y),
                        distance: 0.0,
                    })
            })
        };
        if let Some(hit) = layer_hit(&[LayerZ::Overlay, LayerZ::Top]) {
            return hit;
        }
        let hit = self.hit_test_ray(output, ray);
        if hit.target != HitTarget::Empty {
            return hit;
        }
        layer_hit(&[LayerZ::Bottom, LayerZ::Background]).unwrap_or(hit)
    }

    /// Drain all pending host effects since the last drain.
    pub fn drain_effects(&mut self) -> Vec<WmEffect> {
        std::mem::take(&mut self.effects)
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
                urgent: w.flags.urgent,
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
mod restore_tests;
#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
