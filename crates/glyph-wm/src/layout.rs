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

/// Result of a pivot-rotate operation ([`crate::actions::WmAction::PivotWindow`]) inside one
/// workspace layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PivotOutcome {
    /// Window pivoted cleanly within the workspace (stacked into a neighbor column or expelled
    /// into a new adjacent column).
    Pivoted,
    /// Window is already alone at the outer edge of the viewport on `Side`: the WM should move
    /// it into the adjacent grid viewport on that side when one exists.
    AtEdge(Side),
    /// No tiled window was available to pivot.
    NoOp,
}

/// Orientation of a draggable split divider gutter between adjacent tiled panes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GutterOrientation {
    /// Vertical divider line between side-by-side columns `col` and `col + 1` (`row == None`).
    /// Dragged horizontally (`ColResize` cursor / [`crate::actions::WmAction::ResizeColumnSeam`]).
    Vertical,
    /// Horizontal divider line between stacked panes `row` and `row + 1` inside column `col`
    /// (`row == Some(top_idx)`). Dragged vertically (`RowResize` cursor /
    /// [`crate::actions::WmAction::ResizeStackSeam`]).
    Horizontal,
}

/// Deterministic hit/hover band for one draggable split divider in output-local logical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SplitGutter {
    /// Whether this gutter is a vertical column seam or a horizontal stacked-pane seam.
    pub orientation: GutterOrientation,
    /// Left column index for [`GutterOrientation::Vertical`], or containing column index for
    /// [`GutterOrientation::Horizontal`].
    pub col: usize,
    /// Top pane index inside `col` for [`GutterOrientation::Horizontal`]; `None` for
    /// [`GutterOrientation::Vertical`].
    pub row: Option<usize>,
    /// Output-local logical pixel rectangle (same frame as `working_area` and
    /// [`crate::layer::PlacedLayer::rect`]), centered on the divider midpoint.
    pub rect: Rect2D,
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
    /// When `Some(step)` (3D Perspective mode), back layers of a pane's Z-stack are emitted
    /// back-to-front at `origin.z - depth * step` with `shown = true`; when `None` (Flat Ortho),
    /// back layers compress behind the front pane with `shown = false`.
    pub z_stack_step: Option<f32>,
}

impl Default for LayoutInput {
    fn default() -> Self {
        Self {
            working_area: Rect2D::new(0.0, 0.0, 1280.0, 800.0),
            gap: 8.0,
            pad: 8.0,
            centering: Centering::OnOverflow,
            z_stack_step: None,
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
    /// False for hidden inactive tabs in a tabbed column or compressed Flat Z-stack back layers.
    pub shown: bool,
    /// If part of a tabbed column, `(active_tab_idx, total_tabs)`.
    pub tab_info: Option<(usize, usize)>,
    /// 0-based depth inside its pane's Z-stack (`0` = front layer, `1..` = stacked behind front).
    pub z_stack_depth: u16,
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
    /// Reflow under-filled viewport columns proportionally to 100% of `input.working_area.width`
    /// (called after removing a window from this workspace).
    fn reflow_to_fill(&mut self, _input: LayoutInput) {}
    fn focus_window(&mut self, id: WindowId) -> bool;
    fn active_window(&self) -> Option<WindowId>;
    fn focus_dir(&mut self, dir: Direction) -> FocusResult;
    fn focus_first(&mut self) -> Option<WindowId>;
    fn focus_last(&mut self) -> Option<WindowId>;
    fn move_dir(&mut self, dir: Direction) -> bool;
    fn consume_or_expel(&mut self, side: Side) -> bool;
    /// Pivot-rotate the active tiled window on `side` within this workspace, or report
    /// [`PivotOutcome::AtEdge`] when it is alone at the outer edge.
    fn pivot_window(&mut self, _side: Side, _input: LayoutInput) -> PivotOutcome {
        PivotOutcome::NoOp
    }
    /// Insert `id` at the left (`Side::Left`) or right (`Side::Right`) edge of the viewport
    /// (used when a window moves across adjacent viewports in the 2D grid).
    fn insert_at_edge(
        &mut self,
        id: WindowId,
        _edge: Side,
        input: LayoutInput,
        current_view_offset: f32,
        activate: bool,
    ) {
        self.insert_split_window(
            id,
            None,
            SplitPlacement::Default,
            input,
            current_view_offset,
            activate,
        );
    }
    /// Insert `id` as a new tiled column at the horizontal slot corresponding to `strip_center_x`
    /// (`0..=columns.len()` comparing `strip_center_x` against existing column centers in strip
    /// coordinates), used when settling a floating window back into the tiled strip.
    fn insert_column_at_x(
        &mut self,
        id: WindowId,
        _strip_center_x: f32,
        input: LayoutInput,
        current_view_offset: f32,
        activate: bool,
    ) {
        let near = self.active_window();
        self.insert_split_window(
            id,
            near,
            SplitPlacement::Default,
            input,
            current_view_offset,
            activate,
        );
    }
    /// Coupled horizontal drag of the seam between columns `left_col` and `left_col + 1`.
    fn resize_column_seam(
        &mut self,
        _left_col: usize,
        _delta_px: f32,
        _input: LayoutInput,
    ) -> bool {
        false
    }
    /// Coupled vertical drag of the seam between stacked panes `top_idx` and `top_idx + 1` in `col`.
    fn resize_stack_seam(
        &mut self,
        _col: usize,
        _top_idx: usize,
        _delta_px: f32,
        _input: LayoutInput,
    ) -> bool {
        false
    }
    /// Windows whose width is coupled to the vertical seam between `left_col` and `left_col + 1`.
    fn column_seam_windows(&self, _left_col: usize) -> Vec<WindowId> {
        Vec::new()
    }
    /// Windows whose height is coupled to the horizontal seam between stacked panes `top_idx` and
    /// `top_idx + 1` inside column `col`.
    fn stack_seam_windows(&self, _col: usize, _top_idx: usize) -> Vec<WindowId> {
        Vec::new()
    }
    /// Coupled keyboard resize of the active tiled window's adjacent seam(s).
    fn resize_focused_coupled(&mut self, _dx_px: f32, _dy_px: f32, _input: LayoutInput) -> bool {
        false
    }
    /// Equalize all column widths and stacked pane heights inside the viewport.
    fn equalize_splits(&mut self, _input: LayoutInput) -> bool {
        false
    }
    /// Deterministic output-local hit/hover rectangles for every visible split divider.
    fn split_gutters(&self, _input: LayoutInput, _view_offset: f32) -> Vec<SplitGutter> {
        Vec::new()
    }
    /// Streaming hit-test for `screen_px` against visible split dividers without allocating a
    /// `Vec<SplitGutter>` on layouts that support it.
    fn hit_test_split_gutter(
        &self,
        input: LayoutInput,
        view_offset: f32,
        screen_px: Vec2,
    ) -> Option<SplitGutter> {
        self.split_gutters(input, view_offset)
            .into_iter()
            .find(|g| g.rect.contains(screen_px))
    }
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
    /// Append laid-out windows into caller-supplied `out`, allowing `WmState` to reuse scratch
    /// capacity across ticks and relayouts.
    fn layout_into(
        &self,
        input: LayoutInput,
        workspace_origin: Vec3,
        depth_of: &dyn Fn(WindowId) -> f32,
        out: &mut Vec<PlacedWindow>,
    ) {
        out.extend(self.layout(input, workspace_origin, depth_of));
    }
    fn view_target(&self, input: LayoutInput, current_offset: f32) -> f32;
    /// Total horizontal span of all tiled windows in workspace-local strip coordinates (including
    /// outer `pad` at both ends), used by `WmState` to place adjacent 2D grid columns without
    /// overlap even when a workspace overflows `working_area.width`.
    fn content_width(&self, input: LayoutInput) -> f32 {
        input.working_area.width
    }
    /// Maximum non-negative horizontal scroll offset keeping the strip's right edge within
    /// `working_area.width`.
    fn max_view_offset(&self, input: LayoutInput) -> f32 {
        (self.content_width(input) - input.working_area.width).max(0.0)
    }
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
    /// Compute only the workspace-local drop hint rectangle for `dragged` at `local_pt`, avoiding
    /// layout cloning and unused label allocations on pointer-drag hot paths.
    fn drag_hint_rect_for(
        &self,
        dragged: WindowId,
        local_pt: Vec2,
        input: LayoutInput,
    ) -> Option<Rect2D> {
        self.drag_hint_for(dragged, local_pt, input)
            .map(|h| h.local_rect)
    }
    fn drop_window(&mut self, id: WindowId, local_pt: Vec2, input: LayoutInput) -> bool;
    /// If `id` belongs to a tabbed group with 2+ panes, return all sibling window IDs in tab order.
    fn tab_siblings(&self, _id: WindowId) -> Vec<WindowId> {
        Vec::new()
    }
    /// Whether `id` sits in a tabbed group with 2+ panes and is NOT that group's active tab.
    fn is_inactive_tab(&self, _id: WindowId) -> bool {
        false
    }
    /// Ordered Z-stack layers `[front, ..back]` for the pane containing `id`, or `[id]` if unstacked.
    fn z_stack_siblings(&self, id: WindowId) -> Vec<WindowId> {
        vec![id]
    }
    /// Front window of the pane containing `id` (`None` if `id` is not in this layout).
    fn z_stack_front_of(&self, _id: WindowId) -> Option<WindowId> {
        None
    }
    /// Insert a new window `layer` into `target`'s pane Z-stack (behind `target`, or promoted to
    /// front when `promote` is true).
    fn insert_z_stack_layer(
        &mut self,
        _target: WindowId,
        _layer: WindowId,
        _promote: bool,
    ) -> bool {
        false
    }
    /// Cycle the active pane's Z-stack forward (`true`) or backward (`false`), returning the new
    /// front window when the pane has `>= 2` layers.
    fn cycle_z_stack(&mut self, _forward: bool) -> Option<WindowId> {
        None
    }
    /// Promote `id` from its pane's back stack to front (and focus its column/pane).
    fn promote_z_stack_layer(&mut self, _id: WindowId) -> bool {
        false
    }
    /// Reorder the active pane's front layer one step deeper (`forward: true`) or shallower
    /// (`forward: false`) within its Z-stack.
    fn swap_z_stack_layer(&mut self, _forward: bool) -> bool {
        false
    }
    /// Pop `layer` out of its pane's Z-stack into a new column immediately right of that pane's
    /// column, keeping the remaining layer(s) anchored in place.
    fn pop_out_z_stack(
        &mut self,
        _layer: WindowId,
        _input: LayoutInput,
        _view_offset: f32,
    ) -> bool {
        false
    }
    /// Move an existing tiled window `layer` from elsewhere in this layout into `target`'s pane
    /// Z-stack (appending behind `target`, or promoting when `promote` is true).
    fn attach_to_z_stack(&mut self, _target: WindowId, _layer: WindowId, _promote: bool) -> bool {
        false
    }
    fn windows(&self) -> Vec<WindowId>;
    /// Visit every tiled window in layout order without heap-allocating a `Vec<WindowId>`.
    fn for_each_window(&self, f: &mut dyn FnMut(WindowId)) {
        for id in self.windows() {
            f(id);
        }
    }
    fn is_empty(&self) -> bool {
        self.windows().is_empty()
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
