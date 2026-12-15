//! Pluggable workspace layout engine trait and shared layout types.

use std::collections::{BTreeMap, BTreeSet};

use glam::{Vec2, Vec3};
use serde::{Deserialize, Serialize};

use crate::geom::{Bounds3D, ClipBox, Rect2D, Transform3D};
use crate::ids::WindowId;

/// Named workspace layout mode.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LayoutMode {
    /// Clean-room niri-style scrolling strip of stacked/tabbed columns.
    #[default]
    Strip,
    /// Freeform 2D/3D spatial placement.
    Freeform,
    /// Extension point for user/plugin layout modes.
    Custom(String),
}

/// Cardinal navigation / move direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

/// Horizontal side for consume/expel operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Side {
    Left,
    Right,
}

/// How a newly opened window should split relative to the active/focused window in its workspace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitPlacement {
    /// Standard layout insertion (new column beside active at default width).
    #[default]
    Default,
    /// Vertical divider (side-by-side): new column immediately right of focused, fitting both in view.
    Vertical,
    /// Horizontal divider (stacked top/bottom): new pane inside the focused column below focused.
    Horizontal,
}

/// Scrolling view centering rule (clean-room niri semantics).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Centering {
    Never,
    Always,
    #[default]
    OnOverflow,
}

/// How horizontal workspace navigation (`Mod+Left`/`Right`) moves focus across columns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NavigationMode {
    /// Default: windows stay pinned at fixed world X coordinates across all rows while the camera
    /// pans smoothly across the spatial grid to focus the active window/viewport.
    #[default]
    CameraPan,
    /// Per-row sliding strip: each workspace slides its own windows horizontally by `-view_offset`
    /// while the camera stays anchored to the viewport origin.
    RowSlide,
}

/// Result of directional focus navigation inside a workspace layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusResult {
    Moved(WindowId),
    AtEdge(Direction),
    Empty,
}

/// Inputs passed to [`LayoutEngine::layout`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayoutInput {
    /// Working area inside the output (after layer-shell exclusive zones).
    pub working_area: Rect2D,
    /// Gap between neighboring columns and panes.
    pub gap: f32,
    /// Outer padding inside the workspace view.
    pub pad: f32,
    /// Centering policy for strip scrolling.
    pub centering: Centering,
}

impl Default for LayoutInput {
    fn default() -> Self {
        Self {
            working_area: Rect2D::new(0.0, 0.0, 1280.0, 800.0),
            gap: 8.0,
            pad: 8.0,
            centering: Centering::OnOverflow,
        }
    }
}

/// Output placement for one window in 3D world space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlacedWindow {
    pub id: WindowId,
    /// Workspace-local 2D rectangle (top-left origin, +Y down) for hit-testing/minimap.
    pub local_rect: Rect2D,
    /// 3D world pose of the window slab.
    pub pose: Transform3D,
    /// 3D extents (`depth` preserved from the window's preferred depth).
    pub bounds: Bounds3D,
    /// Oriented 3D clip box matching `(pose, bounds)`.
    pub clip: ClipBox,
    /// False for hidden inactive tabs in a tabbed column.
    pub shown: bool,
    /// If part of a tabbed column, `(active_tab_idx, total_tabs)`.
    pub tab_info: Option<(usize, usize)>,
}

/// Visual drop target hint emitted during pointer drag.
#[derive(Clone, Debug, PartialEq)]
pub struct LayoutHint {
    pub local_rect: Rect2D,
    pub label: String,
}

/// Pluggable workspace layout engine contract.
///
/// Implementations own the topological structure of tiled windows inside a single workspace
/// and emit 3D world poses + local rects without knowing anything about GPUs or terminals.
pub trait LayoutEngine: std::fmt::Debug + Send + Sync {
    fn mode(&self) -> LayoutMode;
    fn insert_window(&mut self, id: WindowId, near: Option<WindowId>, activate: bool);
    /// Insert `id` relative to `near` using explicit [`SplitPlacement`] semantics (side-by-side
    /// vertical split or stacked top/bottom horizontal split). Layouts without split semantics
    /// fall back to [`Self::insert_window`].
    fn insert_split_window(
        &mut self,
        id: WindowId,
        near: Option<WindowId>,
        _split: SplitPlacement,
        _input: LayoutInput,
        _current_view_offset: f32,
        activate: bool,
    ) {
        self.insert_window(id, near, activate);
    }
    fn remove_window(&mut self, id: WindowId) -> bool;
    fn focus_window(&mut self, id: WindowId) -> bool;
    fn active_window(&self) -> Option<WindowId>;
    fn focus_dir(&mut self, dir: Direction) -> FocusResult;
    fn focus_first(&mut self) -> Option<WindowId>;
    fn focus_last(&mut self) -> Option<WindowId>;
    fn move_dir(&mut self, dir: Direction) -> bool;
    fn consume_or_expel(&mut self, side: Side) -> bool;
    fn cycle_width_preset(&mut self, forward: bool, input: LayoutInput) -> bool;
    fn cycle_height_preset(&mut self, forward: bool, input: LayoutInput) -> bool;
    fn toggle_full_width(&mut self) -> bool;
    /// Whether `id`'s column/slot is currently maximized to full width.
    fn is_window_full_width(&self, _id: WindowId) -> bool {
        false
    }
    /// Set `id`'s column/slot full-width state idempotently; returns `true` if changed.
    fn set_window_full_width(&mut self, _id: WindowId, _full: bool) -> bool {
        false
    }
    fn toggle_tabbed(&mut self) -> bool;
    fn layout(
        &self,
        input: LayoutInput,
        workspace_origin: Vec3,
        depth_of: &dyn Fn(WindowId) -> f32,
    ) -> Vec<PlacedWindow>;
    fn view_target(&self, input: LayoutInput, current_offset: f32) -> f32;
    fn drag_hint(&self, local_pt: Vec2, input: LayoutInput) -> Option<LayoutHint>;
    /// Compute the drag drop hint as if `dragged` were already removed from the layout,
    /// matching [`LayoutEngine::drop_window`] exactly.
    fn drag_hint_for(
        &self,
        _dragged: WindowId,
        local_pt: Vec2,
        input: LayoutInput,
    ) -> Option<LayoutHint> {
        self.drag_hint(local_pt, input)
    }
    fn drop_window(&mut self, id: WindowId, local_pt: Vec2, input: LayoutInput) -> bool;
    /// If `id` belongs to a tabbed group with 2+ panes, return all sibling window IDs in tab order.
    fn tab_siblings(&self, _id: WindowId) -> Vec<WindowId> {
        Vec::new()
    }
    fn windows(&self) -> Vec<WindowId>;
    fn is_empty(&self) -> bool {
        self.windows().is_empty()
    }
    /// Give `id` a slot of its own (e.g. before fullscreen): a stacked multi-window column
    /// expels it. Whether the structure changed. Layouts without shared slots keep the default.
    fn isolate_window(&mut self, _id: WindowId) -> bool {
        false
    }
    /// The engine's structure as JSON for the v1 store (`None`: nothing beyond
    /// [`Self::windows`] to keep).
    fn save_state(&self) -> Option<serde_json::Value> {
        None
    }
    /// Restore a structure [`Self::save_state`] produced. Whether it was understood.
    fn load_state(&mut self, _state: &serde_json::Value) -> bool {
        false
    }
    /// Restore a structure [`Self::save_state`] produced while remapping saved [`WindowId`]s to
    /// live IDs through `remap` and skipping any IDs already present in `claimed` (inserting each
    /// placed live ID into `claimed`). Returns `true` when `state` was understood.
    fn load_state_remapped(
        &mut self,
        _state: &serde_json::Value,
        _remap: &BTreeMap<WindowId, WindowId>,
        _claimed: &mut BTreeSet<WindowId>,
    ) -> bool {
        false
    }
}
