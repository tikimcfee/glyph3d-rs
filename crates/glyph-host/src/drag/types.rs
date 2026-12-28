//! Public drag/resize types, constants, cursor hints, and internal state definitions.

use std::time::{Duration, Instant};

use glam::Vec2;
use glyph_port::MouseButton;
use glyph_wm::{GutterOrientation, OutputId, Rect2D, SplitGutter, WindowId, WmAction, WorkspaceId};
use winit::window::CursorIcon;

/// Hit thickness (in logical pixels) along each edge and corner of a floating window.
pub const RESIZE_BORDER_PX: f32 = 8.0;
/// Thin top (North) resize lip over a floating window's titlebar so clicking anywhere inside the
/// titlebar body cleanly starts a move drag instead of stealing clicks as a North resize.
pub const TOP_RESIZE_BORDER_PX: f32 = 4.0;
/// Pointer movement distance (in logical pixels) before a tiled titlebar press becomes a drag.
pub const DRAG_DEADZONE_PX: f32 = 6.0;
/// Maximum elapsed interval between two left clicks on a split gutter to trigger `EqualizeSplits`.
pub const GUTTER_DOUBLE_CLICK_TIMEOUT: Duration = Duration::from_millis(350);
/// Maximum pointer travel between two clicks on a split gutter to count as a double-click.
pub const GUTTER_DOUBLE_CLICK_MAX_DIST_PX: f32 = 8.0;

/// Which edge or corner of a floating window is being resized.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResizeEdge {
    N,
    S,
    E,
    W,
    NE,
    NW,
    SE,
    SW,
}

impl ResizeEdge {
    /// Whether this edge/corner moves the top (North) boundary.
    #[must_use]
    pub const fn has_north(self) -> bool {
        matches!(self, Self::N | Self::NE | Self::NW)
    }

    /// Whether this edge/corner moves the bottom (South) boundary.
    #[must_use]
    pub const fn has_south(self) -> bool {
        matches!(self, Self::S | Self::SE | Self::SW)
    }

    /// Whether this edge/corner moves the right (East) boundary.
    #[must_use]
    pub const fn has_east(self) -> bool {
        matches!(self, Self::E | Self::NE | Self::SE)
    }

    /// Whether this edge/corner moves the left (West) boundary.
    #[must_use]
    pub const fn has_west(self) -> bool {
        matches!(self, Self::W | Self::NW | Self::SW)
    }

    /// Matching cursor hint for this resize direction.
    #[must_use]
    pub const fn cursor_hint(self) -> DragCursorHint {
        match self {
            Self::E | Self::W => DragCursorHint::ResizeEW,
            Self::N | Self::S => DragCursorHint::ResizeNS,
            Self::NE | Self::SW => DragCursorHint::ResizeNESW,
            Self::NW | Self::SE => DragCursorHint::ResizeNWSE,
        }
    }

    /// Decode an `xdg_toplevel.resize` edge bitmask (`1=top, 2=bottom, 4=left, 8=right`).
    #[must_use]
    pub const fn from_xdg_edges(edges: u32) -> Option<Self> {
        let n = (edges & 1) != 0;
        let s = (edges & 2) != 0;
        let w = (edges & 4) != 0;
        let e = (edges & 8) != 0;
        if (n && s) || (w && e) {
            return None;
        }
        match (n, s, w, e) {
            (true, false, false, false) => Some(Self::N),
            (false, true, false, false) => Some(Self::S),
            (false, false, true, false) => Some(Self::W),
            (false, false, false, true) => Some(Self::E),
            (true, false, true, false) => Some(Self::NW),
            (true, false, false, true) => Some(Self::NE),
            (false, true, true, false) => Some(Self::SW),
            (false, true, false, true) => Some(Self::SE),
            _ => None,
        }
    }
}

/// Logical cursor icon hint returned by [`super::DragController`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DragCursorHint {
    #[default]
    Default,
    Grab,
    Grabbing,
    ColResize,
    RowResize,
    ResizeEW,
    ResizeNS,
    ResizeNESW,
    ResizeNWSE,
}

impl DragCursorHint {
    /// Convert this hint into a `winit` cursor icon.
    #[must_use]
    pub const fn to_winit_cursor(self) -> CursorIcon {
        match self {
            Self::Default => CursorIcon::Default,
            Self::Grab => CursorIcon::Grab,
            Self::Grabbing => CursorIcon::Grabbing,
            Self::ColResize => CursorIcon::ColResize,
            Self::RowResize => CursorIcon::RowResize,
            Self::ResizeEW => CursorIcon::EwResize,
            Self::ResizeNS => CursorIcon::NsResize,
            Self::ResizeNESW => CursorIcon::NeswResize,
            Self::ResizeNWSE => CursorIcon::NwseResize,
        }
    }
}

pub(super) const fn gutter_cursor(orientation: GutterOrientation) -> DragCursorHint {
    match orientation {
        GutterOrientation::Vertical => DragCursorHint::ColResize,
        GutterOrientation::Horizontal => DragCursorHint::RowResize,
    }
}

/// Outcome of feeding one mouse event to [`super::DragController`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DragEvent {
    pub actions: Vec<WmAction>,
    pub consumed: bool,
    pub cursor: DragCursorHint,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum DragState {
    Idle,
    PendingTileDrag {
        window: WindowId,
        workspace: WorkspaceId,
        output: OutputId,
        button: MouseButton,
        start_screen_px: Vec2,
    },
    TileReorder {
        window: WindowId,
        workspace: WorkspaceId,
        output: OutputId,
        button: MouseButton,
        strip_pt: Vec2,
    },
    MoveFloating {
        window: WindowId,
        output: OutputId,
        button: MouseButton,
        plane_z: f32,
        start_screen_px: Vec2,
        start_rect: Rect2D,
        grab_offset: Vec2,
    },
    ResizeFloating {
        window: WindowId,
        output: OutputId,
        button: MouseButton,
        edge: ResizeEdge,
        plane_z: f32,
        start_screen_px: Vec2,
        start_rect: Rect2D,
    },
    ResizeColumnSeam {
        output: OutputId,
        workspace: WorkspaceId,
        left_col: usize,
        button: MouseButton,
        grab_offset_x: f32,
        start_screen_px: Vec2,
    },
    ResizeStackSeam {
        output: OutputId,
        workspace: WorkspaceId,
        col: usize,
        top_idx: usize,
        button: MouseButton,
        grab_offset_y: f32,
        start_screen_px: Vec2,
    },
}

#[derive(Clone, Copy, Debug)]
pub(super) struct GutterClick {
    pub output: OutputId,
    pub workspace: WorkspaceId,
    pub orientation: GutterOrientation,
    pub col: usize,
    pub row: Option<usize>,
    pub at: Instant,
    pub screen_px: Vec2,
}

impl GutterClick {
    pub(super) fn matches_double_click(
        self,
        output: OutputId,
        workspace: WorkspaceId,
        gutter: SplitGutter,
        screen_px: Vec2,
        now: Instant,
    ) -> bool {
        self.output == output
            && self.workspace == workspace
            && self.orientation == gutter.orientation
            && self.col == gutter.col
            && self.row == gutter.row
            && now.saturating_duration_since(self.at) <= GUTTER_DOUBLE_CLICK_TIMEOUT
            && (screen_px - self.screen_px).length() <= GUTTER_DOUBLE_CLICK_MAX_DIST_PX
    }
}
