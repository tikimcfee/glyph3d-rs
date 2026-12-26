//! Mouse drag & resize state machine: titlebar drag-to-reorder columns and drag-into-tabs
//! (with live `ComposeFrame::drag_hint`), plus floating window move and 8-edge resize.

mod geometry;
mod motion;
mod press;
mod types;

#[cfg(test)]
mod tests;

use glyph_port::MouseButton;
use glyph_wm::{OutputId, Rect2D, WindowId, WmState, WorkspaceId};

#[cfg(test)]
use self::geometry::{hit_split_gutter, screen_to_workspace_strip};
pub use self::types::*;
use self::types::{DragState, GutterClick};

/// Pure, deterministic mouse drag & resize controller (zero OS window dependency).
#[derive(Clone, Debug)]
pub struct DragController {
    pub(self) state: DragState,
    pub(self) last_gutter_click: Option<GutterClick>,
}

impl Default for DragController {
    fn default() -> Self {
        Self::new()
    }
}

impl DragController {
    /// Create an idle drag controller.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: DragState::Idle,
            last_gutter_click: None,
        }
    }

    /// Whether a pointer gesture (pending or active drag/resize) is currently owned by this
    /// controller.
    #[must_use]
    pub fn is_active(&self) -> bool {
        !matches!(self.state, DragState::Idle)
    }

    /// The output that owns the currently active or pending drag gesture, if any.
    #[must_use]
    pub fn active_output(&self) -> Option<OutputId> {
        match self.state {
            DragState::Idle => None,
            DragState::PendingTileDrag { output, .. }
            | DragState::TileReorder { output, .. }
            | DragState::MoveFloating { output, .. }
            | DragState::ResizeFloating { output, .. }
            | DragState::ResizeColumnSeam { output, .. }
            | DragState::ResizeStackSeam { output, .. } => Some(output),
        }
    }

    /// The window currently undergoing direct move, resize, or tile reorder (passed as
    /// `direct_drag_window` to [`crate::anim::WindowAnimator::sync_and_step`]).
    #[must_use]
    pub fn active_window(&self) -> Option<WindowId> {
        match self.state {
            DragState::MoveFloating { window, .. }
            | DragState::ResizeFloating { window, .. }
            | DragState::TileReorder { window, .. } => Some(window),
            DragState::Idle
            | DragState::PendingTileDrag { .. }
            | DragState::ResizeColumnSeam { .. }
            | DragState::ResizeStackSeam { .. } => None,
        }
    }

    /// Active workspace undergoing direct coupled split-divider resize so all adjacent tiled
    /// panes snap 1:1 with the pointer without animation lag.
    #[must_use]
    pub fn direct_snap_workspace(&self) -> Option<WorkspaceId> {
        match self.state {
            DragState::ResizeColumnSeam { workspace, .. }
            | DragState::ResizeStackSeam { workspace, .. } => Some(workspace),
            _ => None,
        }
    }

    /// Whether a live interactive resize drag (floating edge/corner or coupled split seam) is
    /// currently underway.
    #[must_use]
    pub fn is_resizing(&self) -> bool {
        matches!(
            self.state,
            DragState::ResizeFloating { .. }
                | DragState::ResizeColumnSeam { .. }
                | DragState::ResizeStackSeam { .. }
        )
    }

    /// The drop-target rectangle (world, Y down) while a tiled window is being reordered, on the
    /// output hosting the drag only.
    #[must_use]
    pub fn drag_hint_for_output(&self, output_id: OutputId, wm: &WmState) -> Option<Rect2D> {
        match self.state {
            DragState::TileReorder {
                window,
                workspace,
                output,
                strip_pt,
                ..
            } if output == output_id => wm.drag_hint_world(window, workspace, strip_pt),
            _ => None,
        }
    }

    pub(self) fn active_button(&self) -> Option<MouseButton> {
        match self.state {
            DragState::Idle => None,
            DragState::PendingTileDrag { button, .. }
            | DragState::TileReorder { button, .. }
            | DragState::MoveFloating { button, .. }
            | DragState::ResizeFloating { button, .. }
            | DragState::ResizeColumnSeam { button, .. }
            | DragState::ResizeStackSeam { button, .. } => Some(button),
        }
    }

    /// Cancel any in-progress or pending drag (e.g. on Escape, window blur, or output close).
    pub fn cancel(&mut self) {
        self.state = DragState::Idle;
    }

    /// Cancel the active/pending drag if it belongs to `id` (e.g. when `id` closes).
    pub fn clear_window(&mut self, id: WindowId) {
        let matches = match self.state {
            DragState::Idle
            | DragState::ResizeColumnSeam { .. }
            | DragState::ResizeStackSeam { .. } => false,
            DragState::PendingTileDrag { window, .. }
            | DragState::TileReorder { window, .. }
            | DragState::MoveFloating { window, .. }
            | DragState::ResizeFloating { window, .. } => window == id,
        };
        if matches {
            self.state = DragState::Idle;
        }
    }

    pub(self) fn current_cursor(&self) -> DragCursorHint {
        match self.state {
            DragState::Idle => DragCursorHint::Default,
            DragState::PendingTileDrag { .. } => DragCursorHint::Grab,
            DragState::TileReorder { .. } | DragState::MoveFloating { .. } => {
                DragCursorHint::Grabbing
            }
            DragState::ResizeFloating { edge, .. } => edge.cursor_hint(),
            DragState::ResizeColumnSeam { .. } => DragCursorHint::ColResize,
            DragState::ResizeStackSeam { .. } => DragCursorHint::RowResize,
        }
    }
}
