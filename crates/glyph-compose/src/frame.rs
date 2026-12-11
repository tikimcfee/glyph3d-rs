//! Frame description submitted to `glyph-compose` for one output render.

use glyph_ui::UiDrawList;
use glyph_wm::{Bounds3D, ClipBox, LayerSurfaceId, OutputId, Rect2D, Transform3D, WindowId};
use term_cells::Screen;

use crate::camera::StageCamera;

/// Renderable content payload inside one 3D window slab.
pub enum WindowContent<'a> {
    /// Live character cell grid rendered with the native Slug terminal shader.
    Terminal {
        screen: &'a Screen,
        cell_size: (f32, f32),
        cursor_visible: bool,
    },
    /// Registered GPU texture (e.g. live `glyph-engine` 3D Repo render target or external surface).
    Texture {
        texture_id: u64,
        size_px: (u32, u32),
        expect_px: (u32, u32),
        premultiplied: bool,
    },
    /// Native `glyph-ui` draw list rendered in-world on the window slab.
    Ui(&'a UiDrawList),
    /// Solid placeholder card while a surface initializes.
    Placeholder { color: [f32; 4], label: &'a str },
}

/// One window slab submitted to the 3D compositor.
pub struct WindowDraw<'a> {
    pub id: WindowId,
    pub transform: Transform3D,
    pub bounds: Bounds3D,
    pub clip: Option<ClipBox>,
    pub focused: bool,
    pub urgent: bool,
    pub opacity: f32,
    pub title_bar: Option<&'a UiDrawList>,
    pub content: WindowContent<'a>,
}

impl WindowDraw<'_> {
    /// Slab-local content rect (top-left origin, `+Y` down): the full slab below the title bar,
    /// when there is one. The compositor draws `content` here; hosts map pointer hits with it.
    #[must_use]
    pub fn content_rect(&self) -> Rect2D {
        let title_h = self
            .title_bar
            .map_or(0.0, |t| t.size.1.clamp(0.0, self.bounds.height));
        Rect2D::new(
            0.0,
            title_h,
            self.bounds.width,
            (self.bounds.height - title_h).max(0.0),
        )
    }
}

/// One screen-space HUD/chrome layer surface drawn above the 3D world.
pub struct HudLayerDraw<'a> {
    pub layer_id: LayerSurfaceId,
    pub rect: Rect2D,
    pub draw_list: &'a UiDrawList,
}

/// Complete frame input for one output target.
pub struct ComposeFrame<'a> {
    pub output_id: OutputId,
    pub camera: StageCamera,
    pub clear_color: [f32; 4],
    pub windows: &'a [WindowDraw<'a>],
    pub hud_layers: &'a [HudLayerDraw<'a>],
    pub drag_hint: Option<Rect2D>,
}
