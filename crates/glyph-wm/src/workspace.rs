//! Workspaces: each workspace owns a 3D world anchor, a pluggable layout engine,
//! a floating window layer, optional fullscreen window, and generic string tags.

use std::collections::BTreeMap;

use glam::Vec3;

use crate::ids::{OutputId, WindowId, WorkspaceId};
use crate::layout::{LayoutEngine, LayoutMode};

/// State saved when a window enters fullscreen on a [`Workspace`], restored when leaving it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FullscreenRestore {
    /// Target strip view offset saved before entering fullscreen.
    pub saved_view_offset: f32,
    /// Whether the window was floating before entering fullscreen so leaving fullscreen restores
    /// it to the floating layer at its preserved rectangle instead of permanently tiling it.
    pub was_floating: bool,
    /// Whether the floating window was parked (`float_pinned == true`) before entering fullscreen.
    pub was_float_pinned: bool,
    /// Whether exiting presented fullscreen must ensure the active column still fits on screen
    /// (true whenever the window started in view, floated, or replaced another presented
    /// fullscreen window; false only when an off-screen client requested fullscreen while the
    /// user was viewing another part of the strip).
    pub keep_active_visible: bool,
}

/// Pre-full-width strip view offset saved when toggling a column to full width (`Cmd+F`),
/// restored when collapsing that same column back out of full width.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FullWidthRestore {
    /// Window in the column that was expanded to full width.
    pub window: WindowId,
    /// Target strip view offset before expanding to full width.
    pub saved_view_offset: f32,
}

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
    /// Saved pre-fullscreen view offset and floating state, restored on leaving fullscreen.
    pub fullscreen_restore: Option<FullscreenRestore>,
    /// Saved pre-full-width view offset for reversible `Cmd+F` zoom-in / zoom-out.
    pub full_width_restore: Option<FullWidthRestore>,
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
            .field("fullscreen_restore", &self.fullscreen_restore)
            .field("full_width_restore", &self.full_width_restore)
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
            fullscreen_restore: None,
            full_width_restore: None,
            floating: Vec::new(),
            tags: BTreeMap::new(),
        }
    }

    /// Pre-fullscreen view offset recorded when [`Self::fullscreen_window`] entered fullscreen.
    #[must_use]
    pub fn saved_view_offset(&self) -> Option<f32> {
        self.fullscreen_restore.map(|r| r.saved_view_offset)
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
