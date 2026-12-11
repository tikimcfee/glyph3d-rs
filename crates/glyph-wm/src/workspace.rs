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
    /// 3D world anchor of this workspace's top-left origin.
    pub world_origin: Vec3,
    /// Pluggable tiling layout engine (default: [`crate::strip::StripLayout`]).
    pub layout: Box<dyn LayoutEngine>,
    /// Current horizontal strip scroll offset (workspace-local units).
    pub view_offset: f32,
    /// Target scroll offset for smooth camera interpolation.
    pub target_view_offset: f32,
    /// Optional single window filling the output view (ignores struts).
    pub fullscreen_window: Option<WindowId>,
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
            .field("world_origin", &self.world_origin)
            .field("layout_mode", &self.layout.mode())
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
            world_origin,
            layout,
            view_offset: 0.0,
            target_view_offset: 0.0,
            fullscreen_window: None,
            floating: Vec::new(),
            tags: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn layout_mode(&self) -> LayoutMode {
        self.layout.mode()
    }
}
