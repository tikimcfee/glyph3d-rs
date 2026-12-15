//! Display outputs (monitors or host OS windows) managed by the WM.

use serde::{Deserialize, Serialize};

use crate::ids::{OutputId, WorkspaceId};

/// One display output belonging to the compositor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Output {
    pub id: OutputId,
    pub name: String,
    /// Output size in logical pixels.
    pub logical_size: (f32, f32),
    /// Device pixel ratio (`physical = logical * scale_factor`).
    pub scale_factor: f32,
    /// Position of this output in the virtual multi-output layout.
    pub position: (f32, f32),
    /// Currently active workspace on this output.
    pub active_workspace: WorkspaceId,
    /// Ordered list of workspaces hosted by this output.
    pub workspaces: Vec<WorkspaceId>,
    /// Whether this output is currently in zoomed-out overview mode.
    pub overview: bool,
    /// Whether an active overview should use dynamic Fit-All / Fit-Most framing (`Mod+G`) rather
    /// than fixed local overview zoom (`Mod+O`).
    #[serde(default)]
    pub overview_fit_all: bool,
}

impl Output {
    #[must_use]
    pub fn new(
        id: OutputId,
        name: impl Into<String>,
        logical_size: (f32, f32),
        scale_factor: f32,
        initial_workspace: WorkspaceId,
    ) -> Self {
        Self {
            id,
            name: name.into(),
            logical_size,
            scale_factor: scale_factor.max(0.25),
            position: (0.0, 0.0),
            active_workspace: initial_workspace,
            workspaces: vec![initial_workspace],
            overview: false,
            overview_fit_all: false,
        }
    }
}
