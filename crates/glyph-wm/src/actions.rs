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
    FocusFirst,
    FocusLast,
    MoveDir(Direction),
    ConsumeOrExpel(Side),
    CycleWidthPreset {
        forward: bool,
    },
    CycleHeightPreset {
        forward: bool,
    },
    ToggleFullWidth,
    ToggleTabbed,
    ToggleFullscreen,
    ToggleFloating,
    MoveFloating {
        window: WindowId,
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
    Damage {
        output: OutputId,
    },
}
