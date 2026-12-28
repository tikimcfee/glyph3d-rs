//! Generic managed window and configure/commit state.

use serde::{Deserialize, Serialize};

use crate::geom::{Bounds3D, ClipBox, Rect2D, Transform3D};
use crate::ids::{ConfigureSerial, SurfaceId, WindowId};

/// Size constraints declared by any surface (discrete terminal cells, continuous GUI, aspect video).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SizeConstraints {
    pub min_width: f32,
    pub min_height: f32,
    pub max_width: Option<f32>,
    pub max_height: Option<f32>,
    /// Optional discrete width step (e.g. terminal cell width in logical px).
    pub step_x: Option<f32>,
    /// Optional discrete height step (e.g. terminal cell height in logical px).
    pub step_y: Option<f32>,
    /// Optional preferred width/height aspect ratio.
    pub aspect_ratio: Option<f32>,
}

impl Default for SizeConstraints {
    fn default() -> Self {
        Self {
            min_width: 120.0,
            min_height: 80.0,
            max_width: None,
            max_height: None,
            step_x: None,
            step_y: None,
            aspect_ratio: None,
        }
    }
}

impl SizeConstraints {
    /// Clamp and optionally snap `(w, h)` to honor these constraints.
    #[must_use]
    pub fn clamp_size(self, width: f32, height: f32) -> (f32, f32) {
        self.clamp_size_with_chrome_inset(width, height, 0.0)
    }

    /// Clamp and optionally snap outer `(width, height)` while reserving `chrome_height` logical
    /// px of non-content vertical chrome (e.g. a window titlebar) so `min_height`, `max_height`,
    /// and `step_y` apply to content height (`height - chrome_height`) instead of the outer slab.
    #[must_use]
    pub fn clamp_size_with_chrome_inset(
        self,
        width: f32,
        height: f32,
        chrome_height: f32,
    ) -> (f32, f32) {
        let chrome = if chrome_height.is_finite() {
            chrome_height.max(0.0)
        } else {
            0.0
        };
        let mut w = width.max(self.min_width);
        let mut content_h = (height - chrome).max(self.min_height);
        if let Some(mw) = self.max_width {
            w = w.min(mw.max(self.min_width));
        }
        if let Some(mh) = self.max_height {
            content_h = content_h.min(mh.max(self.min_height));
        }
        if let Some(sx) = self.step_x.filter(|&s| s.is_finite() && s > 0.0) {
            let snapped = ((w / sx) + 1e-4).floor() * sx;
            w = snapped.max(self.min_width);
        }
        if let Some(sy) = self.step_y.filter(|&s| s.is_finite() && s > 0.0) {
            let snapped = ((content_h / sy) + 1e-4).floor() * sy;
            content_h = snapped.max(self.min_height);
        }
        (w, content_h + chrome)
    }
}

/// Logical state flags sent on every `Configure`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowStateFlags {
    pub focused: bool,
    pub maximized: bool,
    pub fullscreen: bool,
    pub floating: bool,
    /// When `floating` is true: `false` = visitor (follows the active viewport across workspaces),
    /// `true` = parked on its owning workspace.
    #[serde(default)]
    pub float_pinned: bool,
    pub urgent: bool,
    pub resizing: bool,
}

/// Wayland-style configure transaction emitted by the WM to a surface provider.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowConfigure {
    pub serial: ConfigureSerial,
    pub width: f32,
    pub height: f32,
    pub depth: f32,
    pub flags: WindowStateFlags,
}

/// One managed window slab in the 3D window manager.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub id: WindowId,
    pub surface: SurfaceId,
    pub title: String,
    pub app_id: String,
    pub constraints: SizeConstraints,
    pub pose: Transform3D,
    pub bounds: Bounds3D,
    pub clip: Option<ClipBox>,
    pub flags: WindowStateFlags,
    pub pending_configure: Option<WindowConfigure>,
    pub acked_serial: ConfigureSerial,
    pub committed_size: (f32, f32),
    pub floating_rect: Option<Rect2D>,
    pub opacity: f32,
    pub takes_key_focus: bool,
    /// False while the window is laid out but not drawn (an inactive tab of a tabbed column).
    pub visible: bool,
    /// Where the last layout put the window: strip coordinates for a tiled window, output-local
    /// for a floating or presented-fullscreen one (top-left origin, `+Y` down).
    pub local_rect: Rect2D,
    /// The last configure sent, so a relayout only configures what changed.
    pub configured: Option<WindowConfigure>,
    /// 0-based depth inside its pane's Z-stack (`0` = front layer or unstacked, `1..` = back layer).
    pub z_stack_depth: u16,
    /// Original anchor window when this window is a companion layer or was popped out side-by-side
    /// via `ToggleZStackPopOut`, allowing one-key re-stacking back behind its parent pane.
    pub z_stack_home: Option<WindowId>,
}

impl Window {
    #[must_use]
    pub fn new(
        id: WindowId,
        surface: SurfaceId,
        title: impl Into<String>,
        app_id: impl Into<String>,
        constraints: SizeConstraints,
        initial_depth: f32,
        takes_key_focus: bool,
    ) -> Self {
        Self {
            id,
            surface,
            title: title.into(),
            app_id: app_id.into(),
            constraints,
            pose: Transform3D::IDENTITY,
            bounds: Bounds3D::volume(640.0, 480.0, initial_depth.max(0.0)),
            clip: None,
            flags: WindowStateFlags::default(),
            pending_configure: None,
            acked_serial: ConfigureSerial(0),
            committed_size: (640.0, 480.0),
            floating_rect: None,
            opacity: 1.0,
            takes_key_focus,
            visible: true,
            local_rect: Rect2D::ZERO,
            configured: None,
            z_stack_depth: 0,
            z_stack_home: None,
        }
    }
}
