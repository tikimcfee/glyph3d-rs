//! Workspaces: each workspace owns a 3D world anchor, a pluggable layout engine,
//! a floating window layer, optional fullscreen window, and generic string tags.

use std::collections::BTreeMap;

use glam::Vec3;

use crate::ids::{OutputId, WindowId, WorkspaceId};
use crate::layout::{LayoutEngine, LayoutMode};

/// One workspace hosted on an [`crate::output::Output`].
pub struct Workspace {
    pub id: WorkspaceId,
    pub name: String,
    pub output: OutputId,
    /// 0-based vertical row index in its output's 2D growing grid.
    pub grid_row: usize,
    /// 0-based horizontal column index within `grid_row` in its output's 2D growing grid.
    pub grid_col: usize,
    /// 3D world anchor of this workspace's top-left origin.
    pub world_origin: Vec3,
    /// Pluggable tiling layout engine (default: [`crate::strip::StripLayout`]).
    pub layout: Box<dyn LayoutEngine>,
    /// Whether the user named it: named workspaces survive empty; unnamed empty inactive ones
    /// that are not last on their output are removed (dynamic workspaces).
    pub named: bool,
    /// Current horizontal strip scroll offset: the view's left edge in strip coordinates.
    /// Tiled windows are placed scrolled left by it.
    pub view_offset: f32,
    /// Target scroll offset for smooth camera interpolation.
    pub target_view_offset: f32,
    /// Optional single window filling the output view (ignores struts) while it is the
    /// workspace's active window.
    pub fullscreen_window: Option<WindowId>,
    /// The target view offset saved on entering fullscreen, restored on leaving it.
    pub saved_view_offset: Option<f32>,
    /// Floating windows layered above the tiled strip (front-most last).
    pub floating: Vec<WindowId>,
    /// Generic metadata tags (e.g. set by optional upper plugins without polluting WM core).
    pub tags: BTreeMap<String, String>,
}

impl std::fmt::Debug for Workspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workspace")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("output", &self.output)
            .field("grid_row", &self.grid_row)
            .field("grid_col", &self.grid_col)
            .field("world_origin", &self.world_origin)
            .field("layout_mode", &self.layout.mode())
            .field("named", &self.named)
            .field("view_offset", &self.view_offset)
            .field("fullscreen_window", &self.fullscreen_window)
            .field("floating", &self.floating)
            .field("tags", &self.tags)
            .finish()
    }
}

impl Workspace {
    #[must_use]
    pub fn new(
        id: WorkspaceId,
        name: impl Into<String>,
        output: OutputId,
        world_origin: Vec3,
        layout: Box<dyn LayoutEngine>,
    ) -> Self {
        Self {
            id,
            name: name.into(),
            output,
            grid_row: 0,
            grid_col: 0,
            world_origin,
            layout,
            named: false,
            view_offset: 0.0,
            target_view_offset: 0.0,
            fullscreen_window: None,
            saved_view_offset: None,
            floating: Vec::new(),
            tags: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn layout_mode(&self) -> LayoutMode {
        self.layout.mode()
    }

    /// The window that takes the focus when this workspace does: the strip's active one, else the
    /// front-most floating one.
    pub(crate) fn focus_target(&self) -> Option<WindowId> {
        let tiled = self.layout.active_window();
        tiled.or_else(|| self.floating.last().copied())
    }

    /// The fullscreen window, while it is the strip's active one and so covers the output.
    pub(crate) fn presented(&self) -> Option<WindowId> {
        self.fullscreen_window
            .filter(|&f| self.layout.active_window() == Some(f))
    }

    /// No tiled and no floating windows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.layout.is_empty() && self.floating.is_empty()
    }
}
