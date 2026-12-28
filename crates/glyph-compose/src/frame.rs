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

/// Cell-coordinate text selection highlight for one terminal window.
///
/// - Stream (`block == false`): `(start_row, start_col)..(end_row, end_col)` (`end_col`
///   exclusive), selecting full rows `0..cols` on interior rows.
/// - Column block (`block == true`): rows `start_row..=end_row` and columns `start_col..end_col`
///   on every row.
/// - `bg` replaces each selected cell's fill (`term_cells::rgba` packing; alpha 0 promoted to
///   opaque `0xFF`). `fg` optionally replaces each selected cell's text colour (`None` keeps cell
///   foreground).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CellSelection {
    pub start_row: u16,
    pub start_col: u16,
    pub end_row: u16,
    pub end_col: u16,
    pub block: bool,
    pub bg: u32,
    pub fg: Option<u32>,
}

/// Per-row selected column span and highlight colours passed into [`crate::batch::build_terminal_row_unified`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RowSelection {
    pub start_col: u16,
    pub end_col: u16,
    pub bg: u32,
    pub fg: Option<u32>,
}

impl CellSelection {
    /// True when this selection covers zero cells.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        if self.block {
            self.start_row > self.end_row || self.start_col >= self.end_col
        } else {
            self.start_row > self.end_row
                || (self.start_row == self.end_row && self.start_col >= self.end_col)
        }
    }

    /// Selected column span `[lo, hi)` on `row` for a grid of `cols` columns (`None` when `row`
    /// has no selected cells).
    #[must_use]
    pub fn row_span(self, row: u16, cols: u16) -> Option<(u16, u16)> {
        if self.is_empty() || row < self.start_row || row > self.end_row {
            return None;
        }
        let lo = if self.block || row == self.start_row {
            self.start_col.min(cols)
        } else {
            0
        };
        let hi = if self.block || row == self.end_row {
            self.end_col.min(cols)
        } else {
            cols
        };
        (hi > lo).then_some((lo, hi))
    }

    /// Per-row highlight descriptor for `row`, or `None` if no cells on `row` are selected.
    #[must_use]
    pub fn row_selection(self, row: u16, cols: u16) -> Option<RowSelection> {
        let (start_col, end_col) = self.row_span(row, cols)?;
        Some(RowSelection {
            start_col,
            end_col,
            bg: self.bg,
            fg: self.fg,
        })
    }
}

/// Expand a non-empty column span `(lo, hi)` on `row` so neither boundary cuts a 2-column wide
/// character (`width == 2` head + `width == 0` tail) in half.
#[must_use]
pub fn snap_row_span_to_wide(row: &[term_cells::Cell], span: (u16, u16)) -> Option<(u16, u16)> {
    let cols = row.len().min(usize::from(u16::MAX)) as u16;
    let mut lo = span.0.min(cols);
    let mut hi = span.1.min(cols);
    if hi <= lo {
        return None;
    }
    if lo > 0 && row[usize::from(lo)].width == 0 && row[usize::from(lo - 1)].width == 2 {
        lo -= 1;
    }
    if hi < cols && row[usize::from(hi - 1)].width == 2 && row[usize::from(hi)].width == 0 {
        hi += 1;
    }
    (hi > lo).then_some((lo, hi))
}

/// Renderable content payload inside one 3D window slab.
pub enum WindowContent<'a> {
    /// Live character cell grid rendered with the native Slug terminal shader.
    Terminal {
        screen: &'a Screen,
        cell_size: (f32, f32),
        cursor_visible: bool,
        /// True when this terminal pane holds keyboard focus; when `false` and `cursor_visible`
        /// is `true`, the renderer draws a crisp hollow outlined cursor box (`BlockHollow`).
        cursor_focused: bool,
        selection: Option<CellSelection>,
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

/// One world-space empty-slot visual cue rendered where a new content pane will land
/// (visible across Flat, Overview, and 3D views).
#[derive(Clone, Debug, PartialEq)]
pub struct WorldEmptySlot {
    pub workspace_id: u64,
    /// World-space top-left origin `(x, y, z)` (`+X` right, `+Y` up) of the slot's landing rect.
    pub origin: glam::Vec3,
    /// Logical `(width, height)` of the landing rect where a newly spawned pane appears.
    pub size: (f32, f32),
    /// Short cell coordinate or name tag (e.g. `"1.2"` or `"2"`).
    pub label: String,
    /// True when this slot belongs to the output's active workspace.
    pub active: bool,
    /// True when the pointer hovers this slot (e.g. in Overview).
    pub hovered: bool,
    /// True when rendered in an overview or 3D zoomed-out view (elevates corner tag legibility).
    pub zoomed_out: bool,
    /// Animated opacity multiplier in `0.0..=1.0`.
    pub opacity: f32,
}

/// One world-space tapered comet trail drawn above window slabs when the active terminal cursor
/// jumps across panes or by `>= 2` cells inside a pane.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CursorTrailDraw {
    /// Top-left world origin `(x, y, z)` (`+X` right, `+Y` up) of the leading cursor rectangle.
    pub head_origin: glam::Vec3,
    /// Logical `(width, height)` of the leading cursor rectangle.
    pub head_size: (f32, f32),
    /// World-space center `(x, y, z)` of the trailing tail tip (`+X` right, `+Y` up).
    pub tail_center: glam::Vec3,
    /// Tail width fraction relative to head directional radius (`0.0..=1.0`, e.g. `0.08`).
    pub tail_scale: f32,
    /// sRGB RGBA cursor trail color.
    pub color: [f32; 4],
    /// Animated opacity multiplier in `0.0..=1.0`.
    pub opacity: f32,
    /// Optional soft outer glow halo width in logical px (`0.0` = crisp AA edge).
    pub glow_px: f32,
}

/// One window slab submitted to the 3D compositor.
pub struct WindowDraw<'a> {
    pub id: WindowId,
    pub transform: Transform3D,
    pub bounds: Bounds3D,
    pub clip: Option<ClipBox>,
    pub focused: bool,
    pub urgent: bool,
    /// True when this window floats above the tiled plane (eligible for elevated SDF drop shadow).
    pub floating: bool,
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
