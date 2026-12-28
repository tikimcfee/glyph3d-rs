//! Pure WM command actions and host-drained side-effect outbox.

use serde::{Deserialize, Serialize};

use crate::geom::Rect2D;
use crate::ids::{LayerSurfaceId, OutputId, SurfaceId, WindowId, WorkspaceId};
use crate::layer::{KeyboardInteractivity, LayerAnchor, LayerZ};
use crate::layout::{Direction, Side};
use crate::surface::WindowConfigure;

/// Camera projection preference tracked by the WM.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CameraProjection {
    #[default]
    Ortho,
    Perspective,
}

/// Command verb executed against [`crate::state::WmState`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum WmAction {
    FocusDir(Direction),
    FocusWindow(WindowId),
    FocusOutput(OutputId),
    FocusNextOutput {
        forward: bool,
    },
    FocusFirst,
    FocusLast,
    MoveDir(Direction),
    MoveWindowToOutput {
        window: WindowId,
        output: OutputId,
    },
    MoveFocusedToOutput {
        forward: bool,
    },
    ConsumeOrExpel(Side),
    /// Pivot-rotate the focused tiled window left or right:
    /// - Alone in a column with a neighbor on `dir`: stacks vertically into that neighbor column.
    /// - Stacked in a multi-pane column: pivots out to a new column immediately on `dir`.
    /// - Alone at the outer edge of the viewport: moves into the adjacent grid viewport on `dir`
    ///   (or cleanly no-ops at the outer boundary).
    PivotWindow {
        dir: Side,
    },
    /// Coupled horizontal drag of the vertical seam between columns `left_col` and `left_col + 1`
    /// on the active viewport: grows `left_col` by `+delta_px` and shrinks `left_col + 1` by
    /// `-delta_px` (clamped by `MIN_SPLIT_COL_PX`, keeping total width locked to 100%).
    ResizeColumnSeam {
        left_col: usize,
        delta_px: f32,
    },
    /// Coupled vertical drag of the horizontal seam between stacked panes `top_idx` and
    /// `top_idx + 1` inside column `col` on the active viewport: grows `top_idx` by `+delta_px`
    /// and shrinks `top_idx + 1` by `-delta_px` (clamped by `MIN_STACK_ROW_PX`, total height 100%).
    ResizeStackSeam {
        col: usize,
        top_idx: usize,
        delta_px: f32,
    },
    /// Begin an interactive live column-seam resize drag between `left_col` and `left_col + 1` on
    /// the active viewport, setting `WindowStateFlags::resizing = true` on coupled windows.
    BeginResizeColumnSeam {
        left_col: usize,
    },
    /// Begin an interactive live stack-seam resize drag between panes `top_idx` and `top_idx + 1`
    /// inside column `col` on the active viewport, setting `WindowStateFlags::resizing = true` on
    /// coupled windows.
    BeginResizeStackSeam {
        col: usize,
        top_idx: usize,
    },
    /// Begin an interactive live edge/corner resize drag on floating `window`, setting
    /// `WindowStateFlags::resizing = true`.
    BeginResizeFloating(WindowId),
    /// End or cancel any active interactive resize drag, clearing `WindowStateFlags::resizing`
    /// and emitting final `ConfigureWindow { resizing: false, ... }` effects.
    EndResizeDrag,
    /// Coupled keyboard resize of the focused tiled window's adjacent column/stack seam(s).
    ResizeFocusedCoupled {
        dx_px: f32,
        dy_px: f32,
    },
    /// Reset all column widths and stacked pane heights in the active viewport to equal shares.
    EqualizeSplits,
    CycleWidthPreset {
        forward: bool,
    },
    CycleHeightPreset {
        forward: bool,
    },
    ToggleFullWidth,
    ToggleTabbed,
    /// Cycle the focused pane's Z-stack forward (`true`) or backward (`false`), promoting the
    /// next stacked companion layer to the front and focusing it.
    CycleZStack {
        forward: bool,
    },
    /// Promote `WindowId` from behind its pane's Z-stack to the front layer and focus it.
    PromoteZStackLayer(WindowId),
    /// Reorder the active front layer inside its pane's Z-stack without leaving the slot:
    /// `forward: true` swaps front with `back[0]` (one step deeper); `forward: false` wrap-swaps
    /// front with `back.last()` (the deepest layer).
    SwapZStackLayer {
        forward: bool,
    },
    /// Toggle popping a companion layer out side-by-side into its own column (remembering its
    /// `z_stack_home`) or tucking a popped-out companion pane cleanly back into its home Z-stack.
    ToggleZStackPopOut,
    /// Attach existing window `layer` into `target`'s pane Z-stack (general primitive supporting
    /// both re-stacking popped-out companions and stacking arbitrary panes).
    AttachToZStack {
        target: WindowId,
        layer: WindowId,
    },
    ToggleFullscreen,
    ToggleFloating,
    /// Toggle whether a floating window is parked on its current workspace (`float_pinned = true`)
    /// or rides along as a visitor across viewports (`float_pinned = false`).
    ToggleFloatPin(WindowId),
    MoveFloating {
        window: WindowId,
        x: f32,
        y: f32,
    },
    /// Move floating `window` to output-local `(x, y)` on `workspace` (e.g. dragging across
    /// viewports in Overview or 3D).
    MoveFloatingToWorkspace {
        window: WindowId,
        workspace: WorkspaceId,
        x: f32,
        y: f32,
    },
    ResizeFloating {
        window: WindowId,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
    },
    RaiseFloating(WindowId),
    ToggleOverview,
    ToggleFitAllOverview,
    ToggleProjection,
    SetProjection(CameraProjection),
    SwitchWorkspace(WorkspaceId),
    SwitchWorkspaceIndex(usize),
    CreateWorkspace {
        output: OutputId,
        name: String,
    },
    CloseFocused,
    CloseWindow(WindowId),
    SetWorkspaceTag {
        workspace: WorkspaceId,
        key: String,
        value: String,
    },
    AddLayerSurface {
        output: OutputId,
        surface: SurfaceId,
        layer: LayerZ,
        anchor: LayerAnchor,
        size: (f32, f32),
        margin: [f32; 4],
        exclusive_zone: f32,
        keyboard: KeyboardInteractivity,
    },
    RemoveLayerSurface(LayerSurfaceId),
    SetLayerVisible {
        id: LayerSurfaceId,
        visible: bool,
    },
    ResizeOutput {
        output: OutputId,
        logical_size: (f32, f32),
        scale_factor: f32,
    },
    RemoveOutput(OutputId),
    DropWindow {
        window: WindowId,
        workspace: WorkspaceId,
        local_x: f32,
        local_y: f32,
    },
}

/// Typed host effect emitted by [`crate::state::WmState`] when state mutates.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum WmEffect {
    ConfigureWindow {
        window: WindowId,
        surface: SurfaceId,
        configure: WindowConfigure,
    },
    CloseSurface {
        window: WindowId,
        surface: SurfaceId,
    },
    FocusChanged {
        previous: Option<WindowId>,
        current: Option<WindowId>,
    },
    WorkspaceChanged {
        output: OutputId,
        workspace: WorkspaceId,
    },
    ProjectionChanged {
        output: OutputId,
        projection: CameraProjection,
    },
    OverviewChanged {
        output: OutputId,
        overview: bool,
    },
    WorkingAreaChanged {
        output: OutputId,
        working_area: Rect2D,
    },
    /// Existing workspace `world_origin` coordinates on `output` shifted uniformly by `delta`
    /// (`[dx, dy, dz]`) after prepending a column or row at index 0; hosts apply the same delta
    /// to live camera targets and animator poses so stationary panes never jump visually.
    WorldOriginShift {
        output: OutputId,
        delta: [f32; 3],
    },
    Damage {
        output: OutputId,
    },
}
