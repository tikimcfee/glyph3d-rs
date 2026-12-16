//! Frame description submitted to `glyph-compose` for one output render.

use glyph_ui::UiDrawList;
use glyph_wm::{Bounds3D, ClipBox, LayerSurfaceId, OutputId, Rect2D, Transform3D, WindowId};
use serde::{Deserialize, Serialize};
use term_cells::Screen;

use crate::camera::StageCamera;

/// How `glyph-compose` evaluates glyph coverage for terminals and UI text.
///
/// Controlled explicitly by the caller on `StageCompositor`, [`ComposeFrame`], and
/// [`WindowDraw`] (there is no implicit 2D-vs-3D camera switching).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GlyphRenderMode {
    /// Always evaluate analytic 4×4 banded Slug per fragment (default; crisp at any 3D tilt/scale).
    #[default]
    AnalyticSlug,
    /// Render via the shared Slug-baked `R8Unorm` glyph coverage atlas (fast 1-sample path for
    /// flat/2D surfaces). Only individual glyphs whose physical pixel box exceeds the atlas max
    /// tile cap (`>128 px` width or `>64 px` height) fall back safely to analytic Slug so
    /// oversized glyphs never clip.
    CachedAtlas,
}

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
        /// Optional buffer-pixel source crop `[x, y, width, height]` (`wp_viewport.set_source`);
        /// `None` uses the full texture with `expect_px` top-left anchoring.
        src_rect: Option<[f32; 4]>,
    },
    /// Native `glyph-ui` draw list rendered in-world on the window slab.
    Ui(&'a UiDrawList),
    /// Solid placeholder card while a surface initializes.
    Placeholder { color: [f32; 4], label: &'a str },
}

/// One child textured overlay drawn relative to a window's content area (e.g. a Wayland
/// `wl_subsurface` or `xdg_popup` dropdown menu).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SurfaceOverlay {
    pub texture_id: u64,
    /// Top-left offset relative to the parent window's content rect (logical px, `+Y` down).
    pub offset: (f32, f32),
    /// Logical draw size `(width, height)` in window-local coordinates.
    pub size: (f32, f32),
    /// Backing texture dimensions in physical pixels.
    pub size_px: (u32, u32),
    /// Optional buffer-pixel source crop `[x, y, width, height]` (`wp_viewport.set_source`);
    /// `None` samples the full backing texture.
    pub src_rect: Option<[f32; 4]>,
    /// Whether RGB channels are already premultiplied by alpha.
    pub premultiplied: bool,
    /// `true` for subsurfaces clipped to the parent slab; `false` for `xdg_popup` menus
    /// that may extend outside the parent window's bounds.
    pub clipped_to_parent: bool,
    /// Relative z-layer (`< 0` behind main content, `>= 0` in front of main content).
    pub z_order: i32,
}

/// One window slab submitted to the 3D compositor.
pub struct WindowDraw<'a> {
    pub id: WindowId,
    pub transform: Transform3D,
    pub bounds: Bounds3D,
    pub clip: Option<ClipBox>,
    pub focused: bool,
    pub urgent: bool,
    /// Remaining fraction of the permanent-kill confirmation window in `0.0..=1.0`
    /// (`0.0` = unarmed / strictly output-neutral; `1.0` = freshly armed, depleting toward `0.0`).
    pub kill_arm_progress: f32,
    pub opacity: f32,
    pub title_bar: Option<&'a UiDrawList>,
    pub content: WindowContent<'a>,
    /// Optional child surface overlays (`wl_subsurface` and `xdg_popup` layers).
    pub overlays: &'a [SurfaceOverlay],
    /// Optional per-window override for glyph evaluation (`None` inherits the frame/compositor
    /// default [`GlyphRenderMode`]).
    pub glyph_mode: Option<GlyphRenderMode>,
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
    /// Optional per-frame override for [`GlyphRenderMode`] (`None` inherits
    /// `StageCompositor::glyph_mode`).
    pub glyph_mode: Option<GlyphRenderMode>,
}
