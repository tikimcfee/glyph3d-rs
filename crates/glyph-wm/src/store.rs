//! Clean v1 serializable snapshot & persistence schema for `glyph-wm`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::actions::CameraProjection;
use crate::geom::Rect2D;
use crate::ids::{OutputId, SurfaceId, WindowId, WorkspaceId};
use crate::layout::LayoutMode;

pub const STORE_VERSION: u32 = 1;

/// Serializable summary of one window for persistence and `ControlPort` inspection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowSnapshot {
    pub id: WindowId,
    pub surface: SurfaceId,
    pub workspace: WorkspaceId,
    pub title: String,
    pub app_id: String,
    pub local_rect: Rect2D,
    pub depth: f32,
    pub focused: bool,
    pub fullscreen: bool,
    pub floating: bool,
    pub urgent: bool,
}

/// Serializable summary of one workspace.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceSnapshot {
    pub id: WorkspaceId,
    pub name: String,
    pub output: OutputId,
    pub layout_mode: LayoutMode,
    pub view_offset: f32,
    pub fullscreen_window: Option<WindowId>,
    pub windows: Vec<WindowId>,
    pub floating: Vec<WindowId>,
    pub tags: BTreeMap<String, String>,
}

/// Serializable summary of one display output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutputSnapshot {
    pub id: OutputId,
    pub name: String,
    pub logical_size: (f32, f32),
    pub scale_factor: f32,
    pub active_workspace: WorkspaceId,
    pub workspaces: Vec<WorkspaceId>,
    pub overview: bool,
    pub working_area: Rect2D,
}

/// Complete v1 snapshot of [`crate::state::WmState`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WmSnapshot {
    pub version: u32,
    pub projection: CameraProjection,
    pub focused_window: Option<WindowId>,
    pub outputs: Vec<OutputSnapshot>,
    pub workspaces: Vec<WorkspaceSnapshot>,
    pub windows: Vec<WindowSnapshot>,
}
