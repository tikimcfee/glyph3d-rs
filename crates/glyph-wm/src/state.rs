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
    Centering, Direction, FocusResult, LayoutEngine, LayoutInput, NavigationMode, PlacedWindow,
    SplitPlacement,
};
use crate::output::Output;
use crate::seat::{HitTarget, PointerHit, Seat};
use crate::store::{
    OutputSnapshot, StoreError, WindowSnapshot, WmSnapshot, WorkspaceSnapshot, STORE_VERSION,
};
use crate::strip::StripLayout;
use crate::surface::{SizeConstraints, Window, WindowConfigure};
use crate::workspace::Workspace;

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
            workspace_y_spacing: 120.0,
            fullscreen_z_lift: FULLSCREEN_Z_LIFT,
            floating_z_lift: FLOATING_Z_LIFT,
            floating_z_step: FLOATING_Z_STEP,
            view_ease_rate: VIEW_EASE_RATE,
            view_snap: VIEW_SNAP,
        }
    }
}

/// Upper bound for spacing and Z-lift knobs to prevent float overflow into `inf`/`NaN`.
const MAX_WM_SPACING: f32 = 1e5;
/// Upper bound for view easing rate and snap distance.
const MAX_WM_RATE: f32 = 1e4;

impl WmConfig {
    /// Reject non-finite values, negative spacing, non-positive easing rates/snap thresholds,
    /// and extreme magnitudes that would overflow layout coordinates into `inf`/`NaN`.
    pub fn validate(&self) -> Result<(), String> {
        let non_neg = [
            ("gap", self.gap),
            ("pad", self.pad),
            ("workspace_z_spacing", self.workspace_z_spacing),
            ("workspace_y_spacing", self.workspace_y_spacing),
            ("fullscreen_z_lift", self.fullscreen_z_lift),
            ("floating_z_lift", self.floating_z_lift),
            ("floating_z_step", self.floating_z_step),
        ];
        for (name, v) in non_neg {
            if !v.is_finite() || v < 0.0 || v > MAX_WM_SPACING {
                return Err(format!(
                    "wm.{name} must be finite and in [0, {MAX_WM_SPACING}] (got {v})"
                ));
            }
        }
        for (name, v) in [
            ("view_ease_rate", self.view_ease_rate),
            ("view_snap", self.view_snap),
        ] {
            if !v.is_finite() || v <= 0.0 || v > MAX_WM_RATE {
                return Err(format!(
                    "wm.{name} must be finite and in (0, {MAX_WM_RATE}] (got {v})"
                ));
            }
        }
        Ok(())
    }
}

/// Partial JSON patch for [`WmConfig`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WmConfigPatch {
    pub gap: Option<f32>,
    pub pad: Option<f32>,
    pub centering: Option<Centering>,
    pub navigation_mode: Option<NavigationMode>,
    pub workspace_z_spacing: Option<f32>,
    pub workspace_y_spacing: Option<f32>,
    pub fullscreen_z_lift: Option<f32>,
    pub floating_z_lift: Option<f32>,
    pub floating_z_step: Option<f32>,
    pub view_ease_rate: Option<f32>,
    pub view_snap: Option<f32>,
}

impl WmConfigPatch {
    /// Produce a validated [`WmConfig`] by merging present fields onto `base`.
    pub fn apply_to(&self, base: &WmConfig) -> Result<WmConfig, String> {
        let mut next = base.clone();
        if let Some(v) = self.gap {
            next.gap = v;
        }
        if let Some(v) = self.pad {
            next.pad = v;
        }
        if let Some(v) = self.centering {
            next.centering = v;
        }
        if let Some(v) = self.navigation_mode {
            next.navigation_mode = v;
        }
        if let Some(v) = self.workspace_z_spacing {
            next.workspace_z_spacing = v;
        }
        if let Some(v) = self.workspace_y_spacing {
            next.workspace_y_spacing = v;
        }
        if let Some(v) = self.fullscreen_z_lift {
            next.fullscreen_z_lift = v;
        }
        if let Some(v) = self.floating_z_lift {
            next.floating_z_lift = v;
        }
        if let Some(v) = self.floating_z_step {
            next.floating_z_step = v;
        }
        if let Some(v) = self.view_ease_rate {
            next.view_ease_rate = v;
        }
        if let Some(v) = self.view_snap {
            next.view_snap = v;
        }
        next.validate()?;
        Ok(next)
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

    /// The workspace holding the keyboard focus, else the active one.
    fn focus_workspace(&self) -> Option<WorkspaceId> {
        self.seat
            .keyboard_focus
            .and_then(|w| self.window_workspace.get(&w).copied())
            .or_else(|| self.active_workspace())
    }

    fn is_active_workspace(&self, ws: WorkspaceId) -> bool {
        self.workspaces
            .get(&ws)
            .and_then(|w| self.outputs.get(&w.output))
            .is_some_and(|o| o.active_workspace == ws)
    }

    fn is_floating(&self, id: WindowId) -> bool {
        self.is_floating_window(id)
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
        let hint = ws.layout.drag_hint_for(window, strip_pt, input)?;
        let scroll_x = match self.navigation_mode {
            NavigationMode::CameraPan => 0.0,
            NavigationMode::RowSlide => ws.view_offset,
        };
        Some(Rect2D::new(
            ws.world_origin.x - scroll_x + hint.local_rect.x,
            -ws.world_origin.y + hint.local_rect.y,
            hint.local_rect.width,
            hint.local_rect.height,
        ))
    }

    /// The working area of `output`: the output less visible layer surfaces' exclusive zones.
    #[must_use]
    pub fn working_area(&self, output: OutputId) -> Rect2D {
        self.layers_for_output(output).0
    }

    /// The layout input for workspaces on `output`.
    #[must_use]
    pub fn layout_input(&self, output: OutputId) -> LayoutInput {
        LayoutInput {
            working_area: self.working_area(output),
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
        let wa = self.working_area(output);
        Some((
            ws.id,
            Vec2::new(screen_px.x - wa.x + ws.view_offset, screen_px.y - wa.y),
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

    /// Current eased horizontal scroll offset (`view_offset`) of `output`'s active workspace.
    #[must_use]
    pub fn active_view_offset(&self, output: OutputId) -> f32 {
        self.outputs
            .get(&output)
            .and_then(|o| self.workspaces.get(&o.active_workspace))
            .map_or(0.0, |ws| ws.view_offset)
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
        let ws_id = WorkspaceId(self.alloc_id());
        let ws = Workspace::new(ws_id, "1", out_id, Vec3::ZERO, Box::new(StripLayout::new()));
        let output = Output::new(out_id, name, logical_size, scale_factor.max(0.25), ws_id);
        self.workspaces.insert(ws_id, ws);
        self.outputs.insert(out_id, output);
        if self.seat.active_output.is_none() {
            self.seat.active_output = Some(out_id);
        }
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

        let target_out = self.outputs.keys().next().copied();
        if let Some(target_id) = target_out {
            // Migrate non-empty workspaces before target_out's trailing empty workspace.
            for ws_id in removed_out.workspaces {
                let is_empty = self
                    .workspaces
                    .get(&ws_id)
                    .is_none_or(|ws| ws.layout.is_empty() && ws.floating.is_empty());
                if is_empty {
                    self.workspaces.remove(&ws_id);
                    continue;
                }
                if let Some(ws) = self.workspaces.get_mut(&ws_id) {
                    ws.output = target_id;
                }
                if let Some(target) = self.outputs.get_mut(&target_id) {
                    let pos = target.workspaces.len().saturating_sub(1);
                    target.workspaces.insert(pos, ws_id);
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
            self.set_focus(None);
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
                    .and_then(|ws| {
                        ws.layout
                            .active_window()
                            .or_else(|| ws.floating.last().copied())
                    });
                self.set_focus(next_focus);
            }
        }
        self.relayout_all();
        true
    }

    fn new_workspace(&mut self, output: OutputId, name: String, named: bool) -> WorkspaceId {
        let id = WorkspaceId(self.alloc_id());
        let mut ws = Workspace::new(id, name, output, Vec3::ZERO, Box::new(StripLayout::new()));
        ws.named = named;
        self.workspaces.insert(id, ws);
        id
    }

    /// A new workspace on `output`, named `name` (empty: unnamed), placed before the trailing
    /// empty workspace. It is not switched to.
    pub fn create_workspace(&mut self, output: OutputId, name: &str) -> Option<WorkspaceId> {
        let list = self.outputs.get(&output)?.workspaces.clone();
        let label = if name.is_empty() {
            (list.len() + 1).to_string()
        } else {
            name.to_owned()
        };
        let id = self.new_workspace(output, label, !name.is_empty());
        let at = match list.last() {
            Some(last)
                if self
                    .workspaces
                    .get(last)
                    .is_some_and(|w| w.is_empty() && !w.named) =>
            {
                list.len() - 1
            }
            _ => list.len(),
        };
        if let Some(out) = self.outputs.get_mut(&output) {
            out.workspaces.insert(at, id);
        }
        Some(id)
    }

    /// Keep `output`'s workspaces dynamic: unnamed, empty, inactive workspaces that are not last
    /// go, and an empty unnamed workspace is kept at the end.
    fn normalize_workspaces(&mut self, output: OutputId) {
        let Some(out) = self.outputs.get(&output) else {
            return;
        };
        let active = out.active_workspace;
        let list = out.workspaces.clone();
        let last = list.len().saturating_sub(1);
        let mut keep = Vec::with_capacity(list.len() + 1);
        for (i, id) in list.iter().copied().enumerate() {
            let Some(ws) = self.workspaces.get(&id) else {
                continue;
            };
            if i == last || id == active || ws.named || !ws.is_empty() {
                keep.push(id);
            } else {
                self.workspaces.remove(&id);
            }
        }
        let needs_trailing = keep
            .last()
            .and_then(|id| self.workspaces.get(id))
            .is_none_or(|ws| ws.named || !ws.is_empty());
        if needs_trailing {
            let label = (keep.len() + 1).to_string();
            keep.push(self.new_workspace(output, label, false));
        }
        if let Some(out) = self.outputs.get_mut(&output) {
            out.workspaces = keep;
        }
    }

    /// Make `ws` its output's active workspace and the seat's output, focusing what it last
    /// focused.
    pub fn switch_workspace(&mut self, ws: WorkspaceId) -> bool {
        let Some(output) = self.workspaces.get(&ws).map(|w| w.output) else {
            return false;
        };
        let Some(out) = self.outputs.get_mut(&output) else {
            return false;
        };
        let changed = out.active_workspace != ws;
        out.active_workspace = ws;
        self.seat.active_output = Some(output);
        let focus = self.workspaces.get(&ws).and_then(|w| {
            w.layout
                .active_window()
                .or_else(|| w.floating.last().copied())
        });
        self.set_focus(focus);
        if changed {
            self.effects.push(WmEffect::WorkspaceChanged {
                output,
                workspace: ws,
            });
        }
        self.normalize_workspaces(output);
        self.relayout_all();
        true
    }

    /// The workspace `delta` rows from `ws` on its output.
    fn neighbour_workspace(&self, ws: WorkspaceId, up: bool) -> Option<WorkspaceId> {
        let out = self.outputs.get(&self.workspaces.get(&ws)?.output)?;
        let i = out.workspaces.iter().position(|&w| w == ws)?;
        if up {
            i.checked_sub(1)
                .and_then(|j| out.workspaces.get(j))
                .copied()
        } else {
            out.workspaces.get(i + 1).copied()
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
            .filter(|&w| self.window_workspace.get(&w).copied() == Some(ws_id));
        let effective_split = if split != SplitPlacement::Default {
            if self
                .workspaces
                .get(&ws_id)
                .is_some_and(|ws| ws.fullscreen_window.is_some())
            {
                self.exit_fullscreen(ws_id);
            }
            if focused_on_ws.is_some_and(|f| self.is_floating(f)) {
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
        if spec.takes_key_focus && self.is_active_workspace(ws_id) {
            self.set_focus(Some(win_id));
        }
        self.after_change(ws_id, true);
        Some(win_id)
    }

    /// Record a surface's commit acknowledgement and actual committed size.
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
        if let Some(serial) = ack_configure {
            let max_valid = win
                .configured
                .map(|c| c.serial)
                .unwrap_or(ConfigureSerial(0));
            if serial <= max_valid {
                if serial >= win.acked_serial {
                    win.acked_serial = serial;
                }
                if win.pending_configure.is_some_and(|c| c.serial <= serial) {
                    win.pending_configure = None;
                }
            }
        }
        win.committed_size = committed_size;
        if let Some(ws_id) = self.window_workspace.get(&win_id).copied() {
            if let Some(ws) = self.workspaces.get(&ws_id) {
                self.effects.push(WmEffect::Damage { output: ws.output });
            }
        }
        true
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
        if self.seat.keyboard_focus == Some(id) {
            let next = ws_id
                .filter(|ws| self.is_active_workspace(*ws))
                .and_then(|ws| self.workspaces.get(&ws))
                .and_then(|ws| {
                    ws.layout
                        .active_window()
                        .or_else(|| ws.floating.last().copied())
                });
            self.set_focus(next);
        }
        match ws_id {
            Some(ws) => self.after_change(ws, true),
            None => self.relayout_all(),
        }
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
        if let Some(ws) = self.workspaces.get_mut(&ws_id) {
            ws.layout.remove_window(id);
            ws.floating.retain(|&w| w != id);
        }
        if let Some(win) = self.windows.get_mut(&id) {
            win.flags.floating = false;
        }
    }

    /// Move window `id` into workspace `to`'s strip (beside its active window, and active there).
    fn move_window_to_workspace(&mut self, id: WindowId, to: WorkspaceId) -> bool {
        let Some(from) = self.window_workspace.get(&id).copied() else {
            return false;
        };
        if from == to || !self.workspaces.contains_key(&to) {
            return false;
        }
        self.detach_from_workspace(id, from);
        if let Some(ws) = self.workspaces.get_mut(&to) {
            let near = ws.layout.active_window();
            ws.layout.insert_window(id, near, true);
        }
        self.window_workspace.insert(id, to);
        self.update_view_target(from);
        true
    }

    // --- focus ---

    /// Point the seat's keyboard focus at `focus`, announcing a change.
    fn set_focus(&mut self, focus: Option<WindowId>) {
        let previous = self.seat.keyboard_focus;
        if previous == focus {
            return;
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
        self.effects.push(WmEffect::FocusChanged {
            previous,
            current: focus,
        });
    }

    /// The seat's focus follows `ws`'s layout's active window.
    fn focus_layout_active(&mut self, ws: WorkspaceId) {
        if let Some(active) = self
            .workspaces
            .get(&ws)
            .and_then(|w| w.layout.active_window())
        {
            self.set_focus(Some(active));
        }
    }

    /// Focus window `id` wherever it is, switching to its workspace.
    fn focus_window_anywhere(&mut self, id: WindowId) -> bool {
        let Some(ws_id) = self.window_workspace.get(&id).copied() else {
            return false;
        };
        if let Some(ws) = self.workspaces.get_mut(&ws_id) {
            if !ws.floating.contains(&id) {
                ws.layout.focus_window(id);
            }
        }
        if !self.is_active_workspace(ws_id) {
            if let Some(output) = self.workspaces.get(&ws_id).map(|w| w.output) {
                if let Some(out) = self.outputs.get_mut(&output) {
                    out.active_workspace = ws_id;
                }
                self.effects.push(WmEffect::WorkspaceChanged {
                    output,
                    workspace: ws_id,
                });
            }
        }
        self.set_focus(Some(id));
        self.after_change(ws_id, true);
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
        let Some(ws_id) = self.window_workspace.get(&id).copied() else {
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
        if self.is_floating(id) {
            self.set_floating(id, false);
        }
        let Some(ws) = self.workspaces.get_mut(&ws_id) else {
            return;
        };
        ws.layout.isolate_window(id);
        ws.layout.focus_window(id);
        ws.saved_view_offset = Some(ws.target_view_offset);
        ws.fullscreen_window = Some(id);
        if self.is_active_workspace(ws_id) {
            self.set_focus(Some(id));
        }
        self.after_change(ws_id, true);
    }

    /// Maximize (full column width) or un-maximize `id` idempotently.
    pub fn set_window_maximized(&mut self, id: WindowId, maximized: bool) {
        let Some(ws_id) = self.window_workspace.get(&id).copied() else {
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
        if maximized && self.is_floating(id) {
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
        let Some(ws_id) = self.window_workspace.get(&id).copied() else {
            return;
        };
        let Some(output) = self.workspaces.get(&ws_id).map(|w| w.output) else {
            return;
        };
        let wa = self.working_area(output);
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
            ws.layout.remove_window(id);
            ws.floating.push(id);
            if let Some(win) = self.windows.get_mut(&id) {
                win.flags.floating = true;
                if win.floating_rect.is_none() {
                    let w = win.bounds.width.min(wa.width * FLOAT_MAX_SHARE);
                    let h = win.bounds.height.min(wa.height * FLOAT_MAX_SHARE);
                    let c = wa.center();
                    win.floating_rect = Some(Rect2D::new(c.x - w / 2.0, c.y - h / 2.0, w, h));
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
            ws.layout.insert_window(id, near, true);
            if let Some(win) = self.windows.get_mut(&id) {
                win.flags.floating = false;
            }
        }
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
        let Some(ws_id) = self.window_workspace.get(&id).copied() else {
            return;
        };
        let Some(output) = self.workspaces.get(&ws_id).map(|w| w.output) else {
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
        let input = self.layout_input(output);
        self.place_workspace(ws_id, input, false);
        self.effects.push(WmEffect::Damage { output });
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
        let Some(ws_id) = self.window_workspace.get(&id).copied() else {
            return;
        };
        let Some(output) = self.workspaces.get(&ws_id).map(|w| w.output) else {
            return;
        };
        let Some(out_size) = self.outputs.get(&output).map(|o| o.logical_size) else {
            return;
        };
        let wa = self.working_area(output);
        let out_max_w = out_size.0.max(FLOAT_MIN_WIDTH);
        let out_max_h = out_size.1.max(FLOAT_MIN_HEIGHT);
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        let req_w = width.clamp(FLOAT_MIN_WIDTH, out_max_w);
        let req_h = height.clamp(FLOAT_MIN_HEIGHT, out_max_h);
        let (cw, ch) = win.constraints.clamp_size(req_w, req_h);
        let final_w = cw.clamp(FLOAT_MIN_WIDTH.min(out_max_w), out_max_w);
        let final_h = ch.clamp(FLOAT_MIN_HEIGHT.min(out_max_h), out_max_h);
        let (cx, cy) = Self::clamp_floating_origin(x, y, final_w, final_h, wa);
        win.floating_rect = Some(Rect2D::new(cx, cy, final_w, final_h));
        let input = self.layout_input(output);
        self.place_workspace(ws_id, input, true);
        self.effects.push(WmEffect::Damage { output });
    }

    fn raise_floating(&mut self, id: WindowId) {
        if !self.is_floating_window(id) {
            return;
        }
        let Some(ws_id) = self.window_workspace.get(&id).copied() else {
            return;
        };
        let Some(output) = self.workspaces.get(&ws_id).map(|w| w.output) else {
            return;
        };
        if let Some(ws) = self.workspaces.get_mut(&ws_id) {
            ws.floating.retain(|&w| w != id);
            ws.floating.push(id);
        }
        let mut switched = false;
        if !self.is_active_workspace(ws_id) {
            if let Some(out) = self.outputs.get_mut(&output) {
                out.active_workspace = ws_id;
            }
            switched = true;
            self.effects.push(WmEffect::WorkspaceChanged {
                output,
                workspace: ws_id,
            });
        }
        self.set_focus(Some(id));
        if switched {
            self.normalize_workspaces(output);
        }
        let input = self.layout_input(output);
        self.place_workspace(ws_id, input, true);
        self.effects.push(WmEffect::Damage { output });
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

    /// Re-fit `output`'s active workspace view after its working area may have changed.
    fn after_output_change(&mut self, output: OutputId) {
        match self.outputs.get(&output).map(|o| o.active_workspace) {
            Some(ws) => self.after_change(ws, true),
            None => self.relayout_all(),
        }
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
                self.focus_layout_active(ws_id);
                self.after_change(ws_id, true);
            }
            WmAction::MoveDir(dir) => self.move_dir(dir),
            WmAction::ConsumeOrExpel(side) => {
                self.with_focused_layout(|ws, _| ws.layout.consume_or_expel(side));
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
                let floating = !self.is_floating(id);
                self.set_floating(id, floating);
                if let Some(ws) = self.window_workspace.get(&id).copied() {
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
            WmAction::ToggleOverview => {
                let Some(output) = self.seat.active_output else {
                    return;
                };
                if let Some(out) = self.outputs.get_mut(&output) {
                    if !out.overview || out.overview_fit_all {
                        out.overview = true;
                        out.overview_fit_all = false;
                    } else {
                        out.overview = false;
                        out.overview_fit_all = false;
                    }
                    let overview = out.overview;
                    self.effects
                        .push(WmEffect::OverviewChanged { output, overview });
                    self.effects.push(WmEffect::Damage { output });
                }
            }
            WmAction::ToggleFitAllOverview => {
                let Some(output) = self.seat.active_output else {
                    return;
                };
                if let Some(out) = self.outputs.get_mut(&output) {
                    if !out.overview || !out.overview_fit_all {
                        out.overview = true;
                        out.overview_fit_all = true;
                    } else {
                        out.overview = false;
                        out.overview_fit_all = false;
                    }
                    let overview = out.overview;
                    self.effects
                        .push(WmEffect::OverviewChanged { output, overview });
                    self.effects.push(WmEffect::Damage { output });
                }
            }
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
                    .and_then(|o| o.workspaces.get(i))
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

    fn set_projection(&mut self, p: CameraProjection) {
        self.projection = p;
        if let Some(output) = self.seat.active_output {
            self.effects.push(WmEffect::ProjectionChanged {
                output,
                projection: p,
            });
            self.effects.push(WmEffect::Damage { output });
        }
    }

    /// Run `edit` on the focused workspace's layout; when it changed anything, focus follows the
    /// layout's active window and the view refits.
    fn with_focused_layout(&mut self, edit: impl FnOnce(&mut Workspace, LayoutInput) -> bool) {
        let Some(ws_id) = self.focus_workspace() else {
            return;
        };
        let Some(output) = self.workspaces.get(&ws_id).map(|w| w.output) else {
            return;
        };
        let input = self.layout_input(output);
        let Some(ws) = self.workspaces.get_mut(&ws_id) else {
            return;
        };
        if edit(ws, input) {
            if !self
                .seat
                .keyboard_focus
                .is_some_and(|f| self.is_floating(f))
            {
                self.focus_layout_active(ws_id);
            }
            self.after_change(ws_id, true);
        }
    }

    fn focus_dir(&mut self, dir: Direction) {
        let Some(ws_id) = self.focus_workspace() else {
            return;
        };
        // From a floating window, any direction returns to the strip's active window.
        if let Some(f) = self.seat.keyboard_focus.filter(|&f| self.is_floating(f)) {
            let active = self
                .workspaces
                .get(&ws_id)
                .and_then(|w| w.layout.active_window());
            if let Some(active) = active.filter(|&a| a != f) {
                self.set_focus(Some(active));
                self.after_change(ws_id, false);
                return;
            }
        }
        let Some(ws) = self.workspaces.get_mut(&ws_id) else {
            return;
        };
        match ws.layout.focus_dir(dir) {
            FocusResult::Moved(id) => {
                self.set_focus(Some(id));
                self.after_change(ws_id, true);
            }
            FocusResult::AtEdge(Direction::Up | Direction::Down) | FocusResult::Empty
                if matches!(dir, Direction::Up | Direction::Down) =>
            {
                if let Some(to) = self.neighbour_workspace(ws_id, dir == Direction::Up) {
                    self.switch_workspace(to);
                }
            }
            FocusResult::AtEdge(_) | FocusResult::Empty => {}
        }
    }

    fn move_dir(&mut self, dir: Direction) {
        let Some(id) = self.seat.keyboard_focus else {
            return;
        };
        let Some(ws_id) = self.window_workspace.get(&id).copied() else {
            return;
        };
        if self.is_floating(id) {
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
        if matches!(dir, Direction::Up | Direction::Down) {
            if let Some(to) = self.neighbour_workspace(ws_id, dir == Direction::Up) {
                if self.move_window_to_workspace(id, to) {
                    self.switch_workspace(to);
                    self.set_focus(Some(id));
                    self.after_change(to, true);
                }
            }
        }
    }

    fn drop_window(&mut self, id: WindowId, to: WorkspaceId, pt: Vec2) {
        if !self.windows.contains_key(&id) {
            return;
        }
        let Some(output) = self.workspaces.get(&to).map(|w| w.output) else {
            return;
        };
        let from = self.window_workspace.get(&id).copied();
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
            if let Some(from_out) = self.workspaces.get(&from).map(|w| w.output) {
                if from_out != output {
                    self.normalize_workspaces(from_out);
                }
            }
        }
        if !self.is_active_workspace(to) {
            self.switch_workspace(to);
        }
        self.set_focus(Some(id));
        self.after_change(to, true);
    }

    // --- layout passes ---

    /// After a change to `ws`: refit its view (`follow_view`), keep its output's workspaces
    /// dynamic, and relayout.
    fn after_change(&mut self, ws: WorkspaceId, follow_view: bool) {
        if follow_view {
            self.update_view_target(ws);
        }
        if let Some(output) = self.workspaces.get(&ws).map(|w| w.output) {
            self.normalize_workspaces(output);
        }
        self.relayout_all();
    }

    /// Point `ws`'s target view offset at its active column by the centering rule.
    fn update_view_target(&mut self, ws_id: WorkspaceId) {
        let Some(output) = self.workspaces.get(&ws_id).map(|w| w.output) else {
            return;
        };
        let input = self.layout_input(output);
        if let Some(ws) = self.workspaces.get_mut(&ws_id) {
            ws.target_view_offset = ws.layout.view_target(input, ws.target_view_offset);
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
            workspace_y_spacing: self.workspace_y_spacing,
            fullscreen_z_lift: self.fullscreen_z_lift,
            floating_z_lift: self.floating_z_lift,
            floating_z_step: self.floating_z_step,
            view_ease_rate: self.view_ease_rate,
            view_snap: self.view_snap,
        }
    }

    /// Validate and atomically apply a [`WmConfig`], relayouting all workspaces.
    pub fn apply_config(&mut self, cfg: WmConfig) -> Result<(), String> {
        cfg.validate()?;
        self.gap = cfg.gap;
        self.pad = cfg.pad;
        self.centering = cfg.centering;
        self.navigation_mode = cfg.navigation_mode;
        self.workspace_z_spacing = cfg.workspace_z_spacing;
        self.workspace_y_spacing = cfg.workspace_y_spacing;
        self.fullscreen_z_lift = cfg.fullscreen_z_lift;
        self.floating_z_lift = cfg.floating_z_lift;
        self.floating_z_step = cfg.floating_z_step;
        self.view_ease_rate = cfg.view_ease_rate;
        self.view_snap = cfg.view_snap;
        self.relayout_all();
        Ok(())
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
            let input = self.layout_input(output);
            self.place_workspace(ws, input, false);
            self.effects.push(WmEffect::Damage { output });
        }
        any
    }

    /// Ease every workspace's view offset toward its target by `dt_secs`, re-placing the windows
    /// that scrolled (no configures: sizes are unchanged). Whether any view is still moving.
    pub fn tick(&mut self, dt_secs: f32) -> bool {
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
        let mut moved = Vec::new();
        let mut animating = false;
        for ws in self.workspaces.values_mut() {
            let diff = ws.target_view_offset - ws.view_offset;
            if diff == 0.0 {
                continue;
            }
            if diff.abs() <= snap {
                ws.view_offset = ws.target_view_offset;
            } else {
                ws.view_offset += diff * k;
                if (ws.target_view_offset - ws.view_offset).abs() <= snap {
                    ws.view_offset = ws.target_view_offset;
                } else {
                    animating = true;
                }
            }
            moved.push((ws.id, ws.output));
        }
        for (ws, output) in moved {
            let input = self.layout_input(output);
            self.place_workspace(ws, input, false);
            self.effects.push(WmEffect::Damage { output });
        }
        animating
    }

    /// Compute working area and placed layer surfaces for `output`.
    #[must_use]
    pub fn layers_for_output(&self, output: OutputId) -> (Rect2D, Vec<PlacedLayer>) {
        let Some(out) = self.outputs.get(&output) else {
            return (Rect2D::ZERO, Vec::new());
        };
        let mut matching: Vec<&LayerSurface> = self
            .layers
            .values()
            .filter(|ls| ls.output == output)
            .collect();
        matching.sort_by_key(|ls| (ls.layer, ls.id));
        arrange_layers(out.logical_size, &matching)
    }

    /// Recompute layout poses, clip boxes, and `Configure` effects (for windows whose size or
    /// state changed) for all workspaces, announcing changed working areas.
    pub fn relayout_all(&mut self) {
        let out_ids: Vec<OutputId> = self.outputs.keys().copied().collect();
        for out_id in out_ids {
            let input = self.layout_input(out_id);
            let working_area = input.working_area;
            if self.working_areas.get(&out_id) != Some(&working_area) {
                let first = !self.working_areas.contains_key(&out_id);
                self.working_areas.insert(out_id, working_area);
                if !first {
                    self.effects.push(WmEffect::WorkingAreaChanged {
                        output: out_id,
                        working_area,
                    });
                }
            }
            let Some(out) = self.outputs.get(&out_id) else {
                continue;
            };
            let (ox, oy) = out.position;
            let ws_ids = out.workspaces.clone();
            for (row_idx, ws_id) in ws_ids.into_iter().enumerate() {
                let row_y = -(row_idx as f32) * (working_area.height + self.workspace_y_spacing);
                let row_z = -(row_idx as f32) * self.workspace_z_spacing;
                if let Some(ws) = self.workspaces.get_mut(&ws_id) {
                    ws.world_origin =
                        Vec3::new(ox + working_area.x, -oy - working_area.y + row_y, row_z);
                }
                self.place_workspace(ws_id, input, true);
            }
            self.effects.push(WmEffect::Damage { output: out_id });
        }
    }

    /// Where `ws`'s output's top-left sits in world space on `ws`'s row.
    fn output_anchor(&self, ws: &Workspace, input: LayoutInput) -> Vec3 {
        ws.world_origin + Vec3::new(-input.working_area.x, input.working_area.y, 0.0)
    }

    /// Place `ws_id`'s windows: the strip scrolled by its view offset, its floating layer, and a
    /// presented fullscreen window; send configures for changed sizes or states when `configure`.
    fn place_workspace(&mut self, ws_id: WorkspaceId, input: LayoutInput, configure: bool) {
        let Some(ws) = self.workspaces.get(&ws_id) else {
            return;
        };
        let Some(out_size) = self.outputs.get(&ws.output).map(|o| o.logical_size) else {
            return;
        };
        let depths: BTreeMap<WindowId, f32> = self
            .windows
            .iter()
            .map(|(&id, w)| (id, w.bounds.depth))
            .collect();
        let depth_of = |id: WindowId| depths.get(&id).copied().unwrap_or(0.0);
        let (scrolled, viewport_x_offset) = match self.navigation_mode {
            NavigationMode::CameraPan => (ws.world_origin, ws.view_offset),
            NavigationMode::RowSlide => {
                (ws.world_origin - Vec3::new(ws.view_offset, 0.0, 0.0), 0.0)
            }
        };
        let mut placed = ws.layout.layout(input, scrolled, &depth_of);
        let anchor = self.output_anchor(ws, input);
        let presented = ws
            .fullscreen_window
            .filter(|&f| ws.layout.active_window() == Some(f));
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
            let Some(rect) = self.windows.get(&id).and_then(|w| w.floating_rect) else {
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
        let focus = self.seat.keyboard_focus;
        let maximized_set: BTreeSet<WindowId> = placed
            .iter()
            .filter(|p| {
                presented != Some(p.id)
                    && !ws.floating.contains(&p.id)
                    && ws.layout.is_window_full_width(p.id)
            })
            .map(|p| p.id)
            .collect();
        for p in placed {
            let serial_needed = {
                let Some(win) = self.windows.get_mut(&p.id) else {
                    continue;
                };
                let (cw, ch) = win.constraints.clamp_size(p.bounds.width, p.bounds.height);
                win.pose = p.pose;
                win.bounds = Bounds3D::volume(cw, ch, p.bounds.depth);
                // Clip to the layout slot so oversized min-width constraints never bleed over neighbors.
                let clip_bounds = Bounds3D::volume(
                    p.bounds.width.min(cw),
                    p.bounds.height.min(ch),
                    p.bounds.depth,
                );
                win.clip = Some(ClipBox::from_slab(win.pose, clip_bounds));
                win.visible = p.shown;
                win.local_rect = p.local_rect;
                win.flags.focused = focus == Some(p.id);
                win.flags.fullscreen = presented == Some(p.id);
                win.flags.maximized = maximized_set.contains(&p.id);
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
    }

    // --- hit testing ---

    /// The workspaces a pointer can reach on `out`: all of them in overview or perspective, else
    /// the active one.
    fn reachable_workspaces(&self, out: &Output) -> Vec<WorkspaceId> {
        if out.overview || self.projection == CameraProjection::Perspective {
            out.workspaces.clone()
        } else {
            vec![out.active_workspace]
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
        for ws_id in self.reachable_workspaces(out) {
            let Some(ws) = self.workspaces.get(&ws_id) else {
                continue;
            };
            let presented = ws
                .fullscreen_window
                .filter(|&f| ws.layout.active_window() == Some(f));
            let candidates = ws.floating.iter().map(|&id| (id, HitTier::Floating)).chain(
                ws.layout.windows().into_iter().map(|id| {
                    if presented == Some(id) {
                        (id, HitTier::Fullscreen)
                    } else {
                        (id, HitTier::Tiled)
                    }
                }),
            );
            for (id, tier) in candidates {
                let Some(win) = self.windows.get(&id).filter(|w| w.visible) else {
                    continue;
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
                let Some((distance, local_pos)) = ray.intersect_slab_front(win.pose, hit_bounds)
                else {
                    continue;
                };
                let slot = &mut tiers[tier as usize];
                if slot.is_none_or(|b| distance < b.distance) {
                    *slot = Some(PointerHit {
                        target: HitTarget::Window(id),
                        local_pos,
                        distance,
                    });
                }
            }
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
    #[must_use]
    pub fn hit_test_screen(&self, output: OutputId, screen_px: Vec2, ray: Ray3D) -> PointerHit {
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
    /// `window_remap`.
    ///
    /// Live windows not referenced by `window_remap` are kept safely placed on the active
    /// workspace; missing saved windows are filtered out, and corrupt/inconsistent `layout_state`
    /// JSON falls back cleanly to inserting remapped windows in order without panicking.
    pub fn restore_snapshot(
        &mut self,
        snap: &WmSnapshot,
        window_remap: &BTreeMap<WindowId, WindowId>,
    ) -> bool {
        if snap.version != STORE_VERSION || self.outputs.is_empty() {
            return false;
        }
        let Some(primary_out) = self
            .seat
            .active_output
            .filter(|o| self.outputs.contains_key(o))
            .or_else(|| self.outputs.keys().next().copied())
        else {
            return false;
        };

        // Keep only remappings whose target window is currently alive.
        let valid_remap: BTreeMap<WindowId, WindowId> = window_remap
            .iter()
            .filter(|(_, live)| self.windows.contains_key(live))
            .map(|(&saved, &live)| (saved, live))
            .collect();

        let prev_projection = self.projection;
        let prev_active_ws: BTreeMap<OutputId, WorkspaceId> = self
            .outputs
            .iter()
            .map(|(&id, o)| (id, o.active_workspace))
            .collect();
        let prev_overview: BTreeMap<OutputId, bool> = self
            .outputs
            .iter()
            .map(|(&id, o)| (id, o.overview))
            .collect();
        let all_live_windows: Vec<WindowId> = self.windows.keys().copied().collect();
        let live_output_ids: Vec<OutputId> = self.outputs.keys().copied().collect();

        // Map saved outputs to live outputs (exact name match first, else primary output).
        let mut output_map: BTreeMap<OutputId, OutputId> = BTreeMap::new();
        let mut used_live_outputs: BTreeSet<OutputId> = BTreeSet::new();
        for saved_out in &snap.outputs {
            if let Some((&live_id, _)) = self
                .outputs
                .iter()
                .find(|(&id, o)| o.name == saved_out.name && !used_live_outputs.contains(&id))
            {
                output_map.insert(saved_out.id, live_id);
                used_live_outputs.insert(live_id);
            }
        }
        for saved_out in &snap.outputs {
            output_map.entry(saved_out.id).or_insert(primary_out);
        }

        // Remember each live output's saved active workspace and overview flag (first mapped wins).
        let mut saved_active_for_live: BTreeMap<OutputId, WorkspaceId> = BTreeMap::new();
        let mut saved_overview_for_live: BTreeMap<OutputId, bool> = BTreeMap::new();
        let mut saved_active_set: BTreeSet<WorkspaceId> = BTreeSet::new();
        for saved_out in &snap.outputs {
            saved_active_set.insert(saved_out.active_workspace);
            let live_out = output_map
                .get(&saved_out.id)
                .copied()
                .unwrap_or(primary_out);
            saved_active_for_live
                .entry(live_out)
                .or_insert(saved_out.active_workspace);
            saved_overview_for_live
                .entry(live_out)
                .or_insert(saved_out.overview);
        }

        let saved_ws_by_id: BTreeMap<WorkspaceId, &WorkspaceSnapshot> =
            snap.workspaces.iter().map(|ws| (ws.id, ws)).collect();
        let saved_win_by_id: BTreeMap<WindowId, &WindowSnapshot> =
            snap.windows.iter().map(|w| (w.id, w)).collect();

        // Preserve saved output workspace ordering, then append any straggler snapshots.
        let mut ordered_saved_ws: Vec<WorkspaceId> = Vec::with_capacity(snap.workspaces.len());
        let mut seen_saved_ws: BTreeSet<WorkspaceId> = BTreeSet::new();
        for saved_out in &snap.outputs {
            for &ws_id in &saved_out.workspaces {
                if seen_saved_ws.insert(ws_id) {
                    ordered_saved_ws.push(ws_id);
                }
            }
        }
        for ws in &snap.workspaces {
            if seen_saved_ws.insert(ws.id) {
                ordered_saved_ws.push(ws.id);
            }
        }

        // Clear existing workspaces and window placements before reconstructing.
        self.workspaces.clear();
        self.window_workspace.clear();
        for out in self.outputs.values_mut() {
            out.workspaces.clear();
        }
        for win in self.windows.values_mut() {
            win.flags.floating = false;
            win.flags.fullscreen = false;
        }

        let mut claimed: BTreeSet<WindowId> = BTreeSet::new();
        let mut ws_id_map: BTreeMap<WorkspaceId, WorkspaceId> = BTreeMap::new();

        for saved_ws_id in ordered_saved_ws {
            let Some(&saved_ws) = saved_ws_by_id.get(&saved_ws_id) else {
                continue;
            };
            let target_out = output_map
                .get(&saved_ws.output)
                .copied()
                .unwrap_or(primary_out);

            let mut strip = StripLayout::new();
            if let Some(st) = &saved_ws.layout_state {
                let _ = strip.load_state_remapped(st, &valid_remap, &mut claimed);
            }
            // Fallback or gap-fill: insert any remapped tiled windows listed in `saved_ws.windows`
            // that weren't already restored from `layout_state`.
            for &saved_wid in &saved_ws.windows {
                if let Some(&live_id) = valid_remap.get(&saved_wid) {
                    if claimed.insert(live_id) {
                        strip.add_column(
                            live_id,
                            strip.default_width,
                            Some(strip.columns.len()),
                            true,
                        );
                    }
                }
            }

            let mut floating_pairs: Vec<(WindowId, WindowId)> = Vec::new();
            for &saved_wid in &saved_ws.floating {
                if let Some(&live_id) = valid_remap.get(&saved_wid) {
                    if claimed.insert(live_id) {
                        floating_pairs.push((saved_wid, live_id));
                    }
                }
            }

            let is_occupied = !strip.is_empty() || !floating_pairs.is_empty();
            if !saved_ws.named && !is_occupied && !saved_active_set.contains(&saved_ws.id) {
                continue;
            }

            let new_ws_id = WorkspaceId(self.alloc_id());
            ws_id_map.insert(saved_ws.id, new_ws_id);

            let name = if saved_ws.name.is_empty() {
                let count = self
                    .outputs
                    .get(&target_out)
                    .map_or(0, |o| o.workspaces.len());
                (count + 1).to_string()
            } else {
                saved_ws.name.clone()
            };
            let view_offset = if saved_ws.view_offset.is_finite() {
                saved_ws.view_offset.max(0.0)
            } else {
                0.0
            };
            let fullscreen_window = saved_ws
                .fullscreen_window
                .and_then(|sw| valid_remap.get(&sw).copied())
                .filter(|lw| strip.find(*lw).is_some());
            if let Some(fs) = fullscreen_window {
                strip.isolate_window(fs);
                strip.focus_window(fs);
            }

            let tiled_windows = strip.windows();
            let mut ws = Workspace::new(new_ws_id, name, target_out, Vec3::ZERO, Box::new(strip));
            ws.named = saved_ws.named;
            ws.tags = saved_ws.tags.clone();
            ws.view_offset = view_offset;
            ws.target_view_offset = view_offset;
            ws.fullscreen_window = fullscreen_window;
            if fullscreen_window.is_some() {
                ws.saved_view_offset = Some(view_offset);
            }
            ws.floating = floating_pairs.iter().map(|&(_, live)| live).collect();

            self.workspaces.insert(new_ws_id, ws);
            if let Some(out) = self.outputs.get_mut(&target_out) {
                out.workspaces.push(new_ws_id);
            }

            for live_id in tiled_windows {
                self.window_workspace.insert(live_id, new_ws_id);
            }

            let wa = self.working_area(target_out);
            let out_size = self
                .outputs
                .get(&target_out)
                .map_or((1280.0, 800.0), |o| o.logical_size);
            let out_max_w = out_size.0.max(FLOAT_MIN_WIDTH);
            let out_max_h = out_size.1.max(FLOAT_MIN_HEIGHT);

            for (saved_wid, live_id) in floating_pairs {
                self.window_workspace.insert(live_id, new_ws_id);
                if let Some(win) = self.windows.get_mut(&live_id) {
                    win.flags.floating = true;
                    let candidate = saved_win_by_id
                        .get(&saved_wid)
                        .map(|sw| sw.local_rect)
                        .filter(|r| {
                            r.x.is_finite()
                                && r.y.is_finite()
                                && r.width.is_finite()
                                && r.height.is_finite()
                                && r.width > 0.0
                                && r.height > 0.0
                        })
                        .or(win.floating_rect);
                    let rect = if let Some(r) = candidate {
                        let req_w = r.width.clamp(FLOAT_MIN_WIDTH, out_max_w);
                        let req_h = r.height.clamp(FLOAT_MIN_HEIGHT, out_max_h);
                        let (cw, ch) = win.constraints.clamp_size(req_w, req_h);
                        let w = cw.clamp(FLOAT_MIN_WIDTH.min(out_max_w), out_max_w);
                        let h = ch.clamp(FLOAT_MIN_HEIGHT.min(out_max_h), out_max_h);
                        let (cx, cy) = Self::clamp_floating_origin(r.x, r.y, w, h, wa);
                        Rect2D::new(cx, cy, w, h)
                    } else {
                        let req_w = win
                            .bounds
                            .width
                            .min(wa.width * FLOAT_MAX_SHARE)
                            .clamp(FLOAT_MIN_WIDTH, out_max_w);
                        let req_h = win
                            .bounds
                            .height
                            .min(wa.height * FLOAT_MAX_SHARE)
                            .clamp(FLOAT_MIN_HEIGHT, out_max_h);
                        let (cw, ch) = win.constraints.clamp_size(req_w, req_h);
                        let w = cw.clamp(FLOAT_MIN_WIDTH.min(out_max_w), out_max_w);
                        let h = ch.clamp(FLOAT_MIN_HEIGHT.min(out_max_h), out_max_h);
                        let c = wa.center();
                        let (cx, cy) =
                            Self::clamp_floating_origin(c.x - w / 2.0, c.y - h / 2.0, w, h, wa);
                        Rect2D::new(cx, cy, w, h)
                    };
                    win.floating_rect = Some(rect);
                }
            }
        }

        // Ensure every live output has at least one workspace and restore its active workspace.
        for &out_id in &live_output_ids {
            let empty = self
                .outputs
                .get(&out_id)
                .is_some_and(|o| o.workspaces.is_empty());
            if empty {
                let fresh = self.new_workspace(out_id, "1".to_owned(), false);
                if let Some(out) = self.outputs.get_mut(&out_id) {
                    out.workspaces.push(fresh);
                }
            }
            let mapped_active = saved_active_for_live
                .get(&out_id)
                .and_then(|saved_ws| ws_id_map.get(saved_ws).copied())
                .filter(|ws_id| {
                    self.outputs
                        .get(&out_id)
                        .is_some_and(|o| o.workspaces.contains(ws_id))
                });
            if let Some(out) = self.outputs.get_mut(&out_id) {
                out.active_workspace = mapped_active.unwrap_or(out.workspaces[0]);
                if let Some(&ov) = saved_overview_for_live.get(&out_id) {
                    out.overview = ov;
                    out.overview_fit_all = false;
                }
            }
        }

        // Keep any unmapped live windows safely placed on the primary output's active workspace.
        let fallback_ws = self.outputs[&primary_out].active_workspace;
        for live_id in all_live_windows {
            if claimed.insert(live_id) {
                if let Some(ws) = self.workspaces.get_mut(&fallback_ws) {
                    let near = ws.layout.active_window();
                    let activate = ws.layout.is_empty();
                    ws.layout.insert_window(live_id, near, activate);
                }
                self.window_workspace.insert(live_id, fallback_ws);
            }
        }

        // Resolve focus before announcing workspace/focus changes so focus and active workspace stay aligned.
        let restored_focus = snap
            .focused_window
            .and_then(|sw| valid_remap.get(&sw).copied())
            .filter(|lw| self.window_workspace.contains_key(lw));
        let target_focus = if let Some(focus_id) = restored_focus {
            if let Some(&ws_id) = self.window_workspace.get(&focus_id) {
                if let Some(ws) = self.workspaces.get_mut(&ws_id) {
                    if !ws.floating.contains(&focus_id) {
                        ws.layout.focus_window(focus_id);
                    }
                    let ws_out = ws.output;
                    if let Some(out) = self.outputs.get_mut(&ws_out) {
                        out.active_workspace = ws_id;
                    }
                    self.seat.active_output = Some(ws_out);
                }
            }
            Some(focus_id)
        } else {
            self.seat.active_output = Some(primary_out);
            self.workspaces.get(&fallback_ws).and_then(|ws| {
                ws.layout
                    .active_window()
                    .or_else(|| ws.floating.last().copied())
            })
        };

        self.projection = snap.projection;
        if self.projection != prev_projection {
            for &out_id in &live_output_ids {
                self.effects.push(WmEffect::ProjectionChanged {
                    output: out_id,
                    projection: self.projection,
                });
            }
        }
        for &out_id in &live_output_ids {
            if let Some(out) = self.outputs.get(&out_id) {
                if prev_overview.get(&out_id) != Some(&out.overview) {
                    self.effects.push(WmEffect::OverviewChanged {
                        output: out_id,
                        overview: out.overview,
                    });
                }
                if prev_active_ws.get(&out_id) != Some(&out.active_workspace) {
                    self.effects.push(WmEffect::WorkspaceChanged {
                        output: out_id,
                        workspace: out.active_workspace,
                    });
                }
            }
        }
        self.set_focus(target_focus);

        for &out_id in &live_output_ids {
            self.normalize_workspaces(out_id);
        }
        // Refit every restored workspace's view_offset so surviving windows are never scrolled
        // off-screen when ephemeral windows did not survive restart or output dimensions shrunk.
        let ws_ids: Vec<WorkspaceId> = self.workspaces.keys().copied().collect();
        for ws_id in ws_ids {
            self.update_view_target(ws_id);
            if let Some(ws) = self.workspaces.get_mut(&ws_id) {
                ws.view_offset = ws.target_view_offset;
            }
        }
        self.relayout_all();
        true
    }
}

/// Helper to build a default transform + bounds for tests.
#[must_use]
pub fn flat_slab(x: f32, y_down: f32, z: f32, width: f32, height: f32) -> (Transform3D, Bounds3D) {
    (
        Transform3D::from_translation(Vec3::new(x, -y_down, z)),
        Bounds3D::flat(width, height),
    )
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
