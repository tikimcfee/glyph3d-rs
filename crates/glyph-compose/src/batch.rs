//! CPU-side GPU records and builders for `glyph-compose` (no `wgpu`).
//!
//! Everything here is plain data the renderer uploads verbatim: the per-draw uniform
//! ([`DrawUniform`], one 256-byte slot per draw), instanced SDF/hard-rect shapes
//! ([`ShapeInstance`], `stage_shapes.wgsl`), cached-atlas glyph instances ([`CellInstance`],
//! `stage_cells_cached.wgsl`), and unified `DerivedSlot` + `ItemParamsGpu` builders for
//! `glyph-field-derived`. Keeping these off the GPU side makes them unit-testable and lets
//! `--no-default-features` builds share them.

use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use glam::{Mat4, Vec3};
use glyph_field_derived::DerivedSlot;
use glyph_font::{
    text_display_cols, EmojiSource, FamilyId, FontAtlas, GlyphCacheAtlas, GlyphCacheKey, BLANK_SLOT,
};
use glyph_text::SparseEmojiSource;
use glyph_ui::{UiDrawList, UiRect};
use glyph_wm::{ClipBox, Transform3D};
use term_cells::{attrs, Screen};

use crate::frame::{snap_row_span_to_wide, RowSelection};

/// Shader flag bit: the draw's oriented clip box is active.
pub const FLAG_CLIP: u32 = 1;
/// Shader flag bit: the colour target is an sRGB format (shaders output linear).
pub const FLAG_TARGET_SRGB: u32 = 2;
/// Shader flag bit (`stage_quad.wgsl`): the texture stores sRGB-encoded values in a non-sRGB format.
pub const FLAG_TEXTURE_SRGB_VALUES: u32 = 4;
/// Shader flag bit (`stage_quad_nv12.wgsl`): NV12 planes use BT.709 full range (`[0..255]`)
/// instead of video/limited range (`[16..235]` / `[16..240]`). Shares bit 2 with
/// [`FLAG_TEXTURE_SRGB_VALUES`] since NV12 uses its own pipeline.
pub const FLAG_NV12_FULL_RANGE: u32 = FLAG_TEXTURE_SRGB_VALUES;
/// Shader flag bit (`stage_quad.wgsl`): sampled texture RGB is already premultiplied by alpha.
pub const FLAG_PREMULTIPLIED: u32 = 8;
/// Shader flag bit (`stage_quad.wgsl`): force sampled alpha to `1.0` (e.g. Wayland `XRGB8888`).
pub const FLAG_FORCE_OPAQUE: u32 = 16;
/// Shader flag bit (`stage_quad.wgsl`): `aux` is a texel source crop stretched across the quad
/// (see [`DrawUniform::set_src_rect`]).
pub const FLAG_SRC_RECT: u32 = 32;
/// Shader flag bit (all three stage shaders): debug overdraw — every written fragment returns a
/// constant heat increment, drawn by the additive debug pipelines (`1 << 6`: bit 5 is
/// [`FLAG_SRC_RECT`]).
pub const FLAG_DEBUG_OVERDRAW: u32 = 64;
/// Shader flag bit (`glyph_field_derived.wgsl` glyph cache bake): encode baked scalar coverage as
/// `sqrt(cov)` in `R8Unorm` (decoded via `v * v` in `stage_cells_cached.wgsl`), preserving
/// sub-1% coverage precision under perceptual `text_gamma < 1.0`.
pub const FLAG_BAKE_SQRT: u32 = 128;

/// `ShapeInstance::style[3]`: draw the rect as a procedural floor grid.
pub const SHAPE_MODE_GRID: f32 = 1.0;
/// `ShapeInstance::style[3]`: draw the rect as a diagonal caution-stripe hazard warning overlay.
pub const SHAPE_MODE_HAZARD: f32 = 2.0;
/// `ShapeInstance::style[3]`: draw a zero-fringe hard solid rect (skips `AA_MARGIN` and
/// `sd_round_box` so adjacent translucent terminal selection cells tile with a 0-px seam).
pub const SHAPE_MODE_HARD_RECT: f32 = 4.0;

/// Primary diagonal caution-stripe sRGB RGBA colour (high-visibility warning amber-gold).
pub const HAZARD_STRIPE_AMBER: [f32; 4] = [1.0, 0.74, 0.06, 1.0];
/// Secondary diagonal caution-stripe sRGB RGBA colour (deep charcoal-crimson).
pub const HAZARD_STRIPE_DARK: [f32; 4] = [0.10, 0.04, 0.04, 1.0];
/// Accent sRGB RGBA colour for the hazard inner hairline and depleting countdown bar.
pub const HAZARD_ACCENT_RED: [f32; 4] = [1.0, 0.24, 0.12, 0.98];
/// Default logical-pixel period of one amber + dark diagonal caution-stripe cycle.
pub const HAZARD_STRIPE_PERIOD_PX: f32 = 24.0;
/// Default outer caution-stripe border frame thickness in logical pixels.
pub const HAZARD_BORDER_PX: f32 = 7.0;
/// Default height of the top/bottom depleting countdown bars in logical pixels.
pub const HAZARD_BAR_HEIGHT_PX: f32 = 3.5;
/// Default subtle translucent diagonal interior caution wash alpha (keeps text legible).
pub const HAZARD_WASH_ALPHA: f32 = 0.09;

/// `CellInstance::kind`: solid fill (panel, cell background, cursor, style line).
pub const KIND_FILL: u32 = 0;
/// `CellInstance::kind`: one Slug glyph from the font atlas.
pub const KIND_GLYPH: u32 = 1;

/// Default luminance-aware perceptual gamma applied to glyph coverage on sRGB targets
/// (`1.0` = pure linear; `0.75` pairs full optical presence with Stage's `1.6x` AA filter).
pub const DEFAULT_TEXT_GAMMA: f32 = 0.75;
/// Default reconstruction filter width multiplier (`1.0` = 1 px box; `1.6` = smooth wide AA).
pub const DEFAULT_TEXT_SOFTNESS: f32 = 1.6;

/// Live-tunable text rendering parameters consumed by `StageCompositor` and `stage_cells*.wgsl`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextRenderConfig {
    /// Perceptual coverage gamma (`1.0` = pure linear; `> 1.0` softens light-on-dark glare and
    /// strengthens dark-on-light strokes). Clamped to `[0.5, 2.5]`.
    pub gamma: f32,
    /// Reconstruction filter footprint scale (`1.0` = exact 1 px; `> 1.0` widens anti-aliasing).
    /// Clamped to `[0.8, 2.0]`.
    pub softness: f32,
    /// Monaspace Neon variable-font optical weight (`wght` in `[200.0, 800.0]`).
    pub font_weight: f32,
}

impl Default for TextRenderConfig {
    fn default() -> Self {
        Self {
            gamma: DEFAULT_TEXT_GAMMA,
            softness: DEFAULT_TEXT_SOFTNESS,
            font_weight: crate::fonts::DEFAULT_STAGE_FONT_WEIGHT,
        }
    }
}

impl TextRenderConfig {
    /// Clamp every field to its valid rendering range (non-finite inputs fall back to defaults).
    #[must_use]
    pub fn sanitized(self) -> Self {
        let gamma = if self.gamma.is_finite() {
            self.gamma.clamp(0.5, 2.5)
        } else {
            DEFAULT_TEXT_GAMMA
        };
        let softness = if self.softness.is_finite() {
            self.softness.clamp(0.8, 2.0)
        } else {
            DEFAULT_TEXT_SOFTNESS
        };
        let font_weight = crate::fonts::clamp_stage_font_weight(self.font_weight);
        Self {
            gamma,
            softness,
            font_weight,
        }
    }
}

/// Local-z layers of one window slab (local units toward the viewer; larger = nearer).
pub mod z {
    /// The window's backing panel.
    pub const PANEL: f32 = 0.0;
    /// Window content (terminal grid, texture, UI list, placeholder card).
    pub const CONTENT: f32 = 0.2;
    /// The native title bar.
    pub const TITLE: f32 = 0.6;
    /// The focus/urgent border frame, above everything on the slab.
    pub const FRAME: f32 = 0.9;
    /// Armed permanent-kill hazard-stripe warning overlay, above the frame and below popups.
    pub const HAZARD: f32 = 0.95;
    /// Terminal sub-layers inside [`CONTENT`].
    pub const TERM_PANEL: f32 = 0.0;
    pub const TERM_FILL: f32 = 0.02;
    pub const TERM_CURSOR: f32 = 0.03;
    pub const TERM_LINES: f32 = 0.035;
    pub const TERM_INK: f32 = 0.04;
    /// Scale applied to `UiRect::z` / `UiText::z` sub-layer biases.
    pub const UI_SCALE: f32 = 0.1;
    /// Extra bias lifting text above rects of the same `z`.
    pub const UI_TEXT_BIAS: f32 = 0.004;
}

/// Per-draw uniform shared by all three stage shaders (one dynamic-offset slot per draw).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct DrawUniform {
    pub view_proj: [[f32; 4]; 4],
    pub model: [[f32; 4]; 4],
    pub clip_box: [[f32; 4]; 4],
    /// Draw-specific rect (quad: slab rect; cells: grid origin in `xy`).
    pub rect: [f32; 4],
    /// Draw-specific values (quad: `tex_px`, `expect_px`, or with [`FLAG_SRC_RECT`] the source
    /// crop `[x, y, w, h]` in texels; cells: px per grid unit).
    pub aux: [f32; 4],
    /// Draw-specific colour (quad: margin panel colour, sRGB).
    pub color: [f32; 4],
    /// `x`: opacity, `y`: local z base, `z`: flag bits as `f32`, `w`: unused.
    pub params: [f32; 4],
}

/// Size in bytes of one [`DrawUniform`] (the dynamic-offset stride before device alignment).
pub const DRAW_UNIFORM_SIZE: u64 = std::mem::size_of::<DrawUniform>() as u64;

impl DrawUniform {
    /// A draw with `view_proj` and `model`, the given clip box (if any), opacity and z base.
    #[must_use]
    pub fn new(
        view_proj: Mat4,
        model: Mat4,
        clip: Option<&ClipBox>,
        opacity: f32,
        z_base: f32,
        target_srgb: bool,
    ) -> Self {
        let mut flags = 0;
        if clip.is_some() {
            flags |= FLAG_CLIP;
        }
        if target_srgb {
            flags |= FLAG_TARGET_SRGB;
        }
        Self {
            view_proj: view_proj.to_cols_array_2d(),
            model: model.to_cols_array_2d(),
            clip_box: clip.map_or(Mat4::IDENTITY.to_cols_array_2d(), ClipBox::to_cols_array_2d),
            rect: [0.0; 4],
            aux: [1.0, 1.0, 0.0, 0.0],
            color: [0.0; 4],
            params: [opacity, z_base, flags as f32, 0.0],
        }
    }

    /// Flag bits carried in `params.z`.
    #[must_use]
    pub fn flags(&self) -> u32 {
        self.params[2] as u32
    }

    /// Set extra flag bits.
    pub fn add_flags(&mut self, bits: u32) {
        self.params[2] = (self.flags() | bits) as f32;
    }

    /// Make a quad sample only the texel region `src` (`[x, y, w, h]`, already clamped with
    /// [`clamp_src_rect`]) stretched across its whole `rect`, sampling half a texel inside the
    /// region so linear filtering never reads past it (the shader normalizes by the bound
    /// texture's own size). The caller sizes `rect` to the area the crop covers
    /// ([`src_rect_coverage`]).
    pub fn set_src_rect(&mut self, src: [f32; 4]) {
        self.aux = src;
        self.add_flags(FLAG_SRC_RECT);
    }
}

/// `src` (`[x, y, w, h]` in texels) intersected with a `size_px` texture; `None` when a value is
/// not finite or nothing of positive area is left.
#[must_use]
pub fn clamp_src_rect(src: [f32; 4], size_px: (u32, u32)) -> Option<[f32; 4]> {
    if !src.iter().all(|v| v.is_finite()) || src[2] <= 0.0 || src[3] <= 0.0 {
        return None;
    }
    let (tw, th) = (size_px.0 as f32, size_px.1 as f32);
    let x0 = src[0].clamp(0.0, tw);
    let y0 = src[1].clamp(0.0, th);
    let x1 = (src[0] + src[2]).clamp(0.0, tw);
    let y1 = (src[1] + src[3]).clamp(0.0, th);
    (x1 > x0 && y1 > y0).then_some([x0, y0, x1 - x0, y1 - y0])
}

/// The fraction `[fx, fy]` of a window's content rect a source crop covers under `expect_px`
/// anchoring: the content rect shows `expect_px` texels at the crop's scale, the crop sits at its
/// top-left, so it covers `src.wh / expect_px` (at most all of it; a zero `expect_px` axis
/// means the whole axis).
#[must_use]
pub fn src_rect_coverage(src: [f32; 4], expect_px: (u32, u32)) -> [f32; 2] {
    let f = |s: f32, e: u32| {
        if e == 0 {
            1.0
        } else {
            (s / e as f32).min(1.0)
        }
    };
    [f(src[2], expect_px.0), f(src[3], expect_px.1)]
}

/// One instanced SDF rounded/bordered rect (`stage_shapes.wgsl`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable)]
pub struct ShapeInstance {
    /// `[x, y, w, h]` in surface-local px (top-left origin, `+Y` down).
    pub rect: [f32; 4],
    /// sRGB RGBA fill.
    pub fill: [f32; 4],
    /// sRGB RGBA border.
    pub border: [f32; 4],
    /// `[border_width, radius, local_z, mode]` (mode `0` rect, [`SHAPE_MODE_GRID`] grid,
    /// [`SHAPE_MODE_HAZARD`] caution-stripe warning overlay).
    pub style: [f32; 4],
    /// Corner mask: `0` = all; bits `1=BL, 2=BR, 4=TR, 8=TL`.
    pub corners: u32,
}

impl ShapeInstance {
    /// A rect with fill, border, radius and local z.
    #[must_use]
    pub fn new(
        rect: [f32; 4],
        fill: [f32; 4],
        border: [f32; 4],
        border_width: f32,
        radius: f32,
        z: f32,
    ) -> Self {
        Self {
            rect,
            fill,
            border,
            style: [border_width, radius, z, 0.0],
            corners: 0,
        }
    }

    /// A zero-fringe hard solid rect (`SHAPE_MODE_HARD_RECT`) for terminal panels, per-cell
    /// backgrounds, cursors, and underline/strikethrough rules.
    #[must_use]
    pub const fn hard_rect(rect: [f32; 4], fill: [f32; 4], z: f32) -> Self {
        Self {
            rect,
            fill,
            border: [0.0; 4],
            style: [0.0, 0.0, z, SHAPE_MODE_HARD_RECT],
            corners: 0,
        }
    }

    /// Convert a `glyph-ui` rect, offset by `(dx, dy)` and lifted by `z_base`.
    #[must_use]
    pub fn from_ui(r: &UiRect, dx: f32, dy: f32, z_base: f32) -> Self {
        let [x, y, w, h] = r.rect;
        Self {
            rect: [x + dx, y + dy, w, h],
            fill: r.fill,
            border: r.border,
            style: [r.border_width, r.radius, z_base + r.z * z::UI_SCALE, 0.0],
            corners: r.corners,
        }
    }
}

/// One instanced fill or cached glyph (`stage_cells_cached.wgsl`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable)]
pub struct CellInstance {
    /// `[x, y, w, h]` in grid units (top-left origin, `+Y` down).
    pub rect: [f32; 4],
    /// Atlas slot for glyphs (`0` for fills).
    pub slot: u32,
    /// sRGB RGBA8 colour, red in the low byte (`term_cells::rgba` packing).
    pub color: u32,
    /// [`KIND_FILL`] or [`KIND_GLYPH`].
    pub kind: u32,
    /// Local z bias.
    pub z: f32,
}

impl CellInstance {
    #[must_use]
    pub const fn fill(rect: [f32; 4], color: u32, z: f32) -> Self {
        Self {
            rect,
            slot: 0,
            color,
            kind: KIND_FILL,
            z,
        }
    }

    #[must_use]
    pub const fn glyph(rect: [f32; 4], slot: u32, color: u32, z: f32) -> Self {
        Self {
            rect,
            slot,
            color,
            kind: KIND_GLYPH,
            z,
        }
    }
}

/// Camera uniform matching `struct Camera` at `@group(0) @binding(0)` of
/// `glyph_field_derived.wgsl` (exact 96 B = `6 × vec4`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable)]
pub struct FieldCameraUniform {
    pub view_proj: [[f32; 4]; 4],
    pub eye: [f32; 3],
    pub _pad0: f32,
    pub viewport: [f32; 2],
    pub px_scale: f32,
    pub time: f32,
}

impl FieldCameraUniform {
    /// Construct a `Camera` uniform block from `view_proj`, physical `viewport_px`, and `scale`.
    #[must_use]
    pub fn new(view_proj: Mat4, eye: Vec3, viewport_px: (f32, f32), px_scale: f32) -> Self {
        Self {
            view_proj: view_proj.to_cols_array_2d(),
            eye: eye.to_array(),
            _pad0: 0.0,
            viewport: [viewport_px.0.max(1.0), viewport_px.1.max(1.0)],
            px_scale: if px_scale.is_finite() && px_scale > 0.0 {
                px_scale
            } else {
                1.0
            },
            time: 0.0,
        }
    }
}

/// Pack a `[0, 1]` sRGB RGBA float colour into `term_cells::rgba` layout.
#[must_use]
pub fn pack_rgba(c: [f32; 4]) -> u32 {
    let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    term_cells::rgba(q(c[0]), q(c[1]), q(c[2]), q(c[3]))
}

/// Unpack a `term_cells::rgba` colour into `[0, 1]` sRGB RGBA floats.
#[must_use]
pub fn unpack_rgba(c: u32) -> [f32; 4] {
    let ch = |s: u32| ((c >> s) & 0xFF) as f32 / 255.0;
    [ch(0), ch(8), ch(16), ch(24)]
}

/// Model matrix of a window slab whose surface-local content is top-left origin, `+Y` down:
/// local `(x, y, z)` lands at slab point `(x, -y, z)` (`Transform3D` is `+Y` up).
#[must_use]
pub fn slab_model(transform: Transform3D) -> Mat4 {
    transform.to_mat4() * Mat4::from_scale(Vec3::new(1.0, -1.0, 1.0))
}

/// Screen-space HUD projection for a logical viewport: `(x, y)` px, top-left origin, `+Y` down,
/// to NDC; local z maps to reverse-Z depth `0.5 + z / 8000` (larger = nearer).
#[must_use]
pub fn hud_view_proj(viewport: (f32, f32)) -> Mat4 {
    let w = viewport.0.max(1.0);
    let h = viewport.1.max(1.0);
    Mat4::from_cols(
        glam::Vec4::new(2.0 / w, 0.0, 0.0, 0.0),
        glam::Vec4::new(0.0, -2.0 / h, 0.0, 0.0),
        glam::Vec4::new(0.0, 0.0, 1.0 / 8000.0, 0.0),
        glam::Vec4::new(-1.0, 1.0, 0.5, 1.0),
    )
}

/// `+Y up` screen-space HUD orthographic projection for the unified `glyph_field_derived` shader:
/// `(0, 0)` maps to top-left NDC `(-1, +1)` and `(w, -h)` maps to bottom-right NDC `(+1, -1)`,
/// matching [`hud_view_proj`]'s reverse-Z depth (`0.5 + z / 8000`) and keeping `glyph_uv.y`
/// right-side-up without a negative-Y matrix flip.
#[must_use]
pub fn hud_view_proj_y_up(viewport: (f32, f32)) -> Mat4 {
    let w = viewport.0.max(1.0);
    let h = viewport.1.max(1.0);
    Mat4::from_cols(
        glam::Vec4::new(2.0 / w, 0.0, 0.0, 0.0),
        glam::Vec4::new(0.0, 2.0 / h, 0.0, 0.0),
        glam::Vec4::new(0.0, 0.0, 1.0 / 8000.0, 0.0),
        glam::Vec4::new(-1.0, 1.0, 0.5, 1.0),
    )
}

/// Append a `glyph-ui` list's rects (offset by `(dx, dy)`) to `out`.
pub fn push_ui_rects(
    list: &UiDrawList,
    dx: f32,
    dy: f32,
    z_base: f32,
    out: &mut Vec<ShapeInstance>,
) {
    out.extend(
        list.rects
            .iter()
            .map(|r| ShapeInstance::from_ui(r, dx, dy, z_base)),
    );
}

/// Default fraction of cell height occupied by a colour-emoji bitmap (matching
/// `EmojiRasterWorker.js` and commit `70c4cb89`'s ~8% top/bottom breathing room).
const EMOJI_HEIGHT_FRAC: f32 = 0.84;

/// Fit a bitmap of native aspect ratio `tex_aspect` (`width / height`) centered and aspect-true
/// inside `[box_x, box_y, box_w, box_h]`, preserving vertical breathing room without overflowing
/// horizontally or vertically.
#[must_use]
fn fit_bitmap_rect_in_box(
    box_x: f32,
    box_y: f32,
    box_w: f32,
    box_h: f32,
    tex_aspect: f32,
) -> [f32; 4] {
    let aspect = if tex_aspect.is_finite() && tex_aspect > 0.0 {
        tex_aspect
    } else {
        1.0
    };
    let max_h = (box_h * EMOJI_HEIGHT_FRAC).max(0.0);
    let fit_h = max_h.min(box_w / aspect).max(0.0);
    let fit_w = fit_h * aspect;
    let dx = 0.5 * (box_w - fit_w);
    let dy = 0.5 * (box_h - fit_h);
    [box_x + dx, box_y + dy, fit_w, fit_h]
}

/// Extract `(aspect, underline, strike)` cell metrics for `family` from `atlas`.
fn family_layout_metrics(atlas: &FontAtlas, family: FamilyId) -> (f32, (f32, f32), (f32, f32)) {
    let m = atlas.family_metrics(family);
    let aspect = if m.aspect.is_finite() && m.aspect > 0.0 {
        m.aspect
    } else {
        0.6
    };
    let (underline, strike) = match m.lines {
        Some(l) => (
            (
                (1.0 - l.underline_y - 0.5 * l.thickness).clamp(0.0, 1.0),
                l.thickness.max(0.04),
            ),
            (
                (1.0 - l.strike_y - 0.5 * l.strike_thickness).clamp(0.0, 1.0),
                l.strike_thickness.max(0.04),
            ),
        ),
        None => ((0.9, 0.06), (0.55, 0.06)),
    };
    (aspect, underline, strike)
}

/// Quantize a glyph cell's physical pixel dimensions using round-half-to-even so the CPU atlas
/// key matches `stage_cells_cached.wgsl`'s `round(abs(inst.rect.zw * draw.aux.xy) * scale)`.
#[must_use]
pub(crate) fn quantize_glyph_px(
    rect_w: f32,
    rect_h: f32,
    aux_x: f32,
    aux_y: f32,
    scale: f32,
) -> Option<(u16, u16)> {
    if !(rect_w.is_finite()
        && rect_h.is_finite()
        && aux_x.is_finite()
        && aux_y.is_finite()
        && rect_w > 0.0
        && rect_h > 0.0
        && aux_x > 0.0
        && aux_y > 0.0)
    {
        return None;
    }
    let s = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let wf = ((rect_w * aux_x).abs() * s).round_ties_even().max(1.0);
    let hf = ((rect_h * aux_y).abs() * s).round_ties_even().max(1.0);
    if !wf.is_finite() || !hf.is_finite() || wf > f32::from(u16::MAX) || hf > f32::from(u16::MAX) {
        return None;
    }
    Some((wf as u16, hf as u16))
}

/// Active family metrics and optional sparse emoji handle cached alongside a shared
/// `SharedGlyphAtlas` so measuring text and computing cell fitting never needs a mutex lock.
#[derive(Clone)]
pub struct StageFontMetrics {
    pub family: FamilyId,
    /// Cell aspect (advance / line height) of `family`.
    pub aspect: f32,
    /// Underline `(top, thickness)` in cell units from the top.
    pub underline: (f32, f32),
    /// Strikethrough `(top, thickness)` in cell units from the top.
    pub strike: (f32, f32),
    emoji_source: Option<Arc<SparseEmojiSource>>,
}

impl StageFontMetrics {
    /// Extract layout metrics for `family` from `atlas`.
    #[must_use]
    pub fn from_atlas(
        atlas: &FontAtlas,
        family: FamilyId,
        emoji_source: Option<Arc<SparseEmojiSource>>,
    ) -> Self {
        let (aspect, underline, strike) = family_layout_metrics(atlas, family);
        Self {
            family,
            aspect,
            underline,
            strike,
            emoji_source,
        }
    }

    /// Shared sparse colour-emoji source wired into the atlas, if any.
    #[must_use]
    pub fn emoji_source(&self) -> Option<&Arc<SparseEmojiSource>> {
        self.emoji_source.as_ref()
    }

    /// Lightweight copy of the numeric layout metrics without cloning `Arc<SparseEmojiSource>`.
    #[cfg(feature = "wgpu")]
    #[must_use]
    pub(crate) fn layout_copy(&self) -> Self {
        Self {
            family: self.family,
            aspect: self.aspect,
            underline: self.underline,
            strike: self.strike,
            emoji_source: None,
        }
    }

    /// Advance of one monospace column at `font_px` line height.
    #[must_use]
    pub fn advance(&self, font_px: f32) -> f32 {
        font_px * self.aspect
    }

    /// Width in px of `text` at `font_px` using grapheme-cluster display columns.
    #[must_use]
    pub fn measure(&self, text: &str, font_px: f32) -> f32 {
        text_display_cols(text) as f32 * self.advance(font_px)
    }

    /// Integer-pixel-snapped vertical inset `(glyph_y_off_px, glyph_h_px)` inside `cell_size` for
    /// non-sprite outline glyphs so letters preserve their natural aspect without vertical stretch
    /// while sprites span full `cell_size.1`.
    #[must_use]
    pub fn fitted_outline_px(&self, cell_size: (f32, f32)) -> (f32, f32) {
        let (cw, ch) = cell_size;
        if cw > 0.5 && ch > 0.5 && self.aspect > 0.0 {
            let nat_h = (cw / self.aspect).round().clamp(1.0, ch);
            if nat_h + 0.5 < ch {
                let y_off_px = ((ch - nat_h) * 0.5).floor();
                (y_off_px, nat_h)
            } else {
                (0.0, ch)
            }
        } else {
            (0.0, ch.max(0.0))
        }
    }
}

/// Result counts returned by [`build_terminal_row_unified`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerminalRowBuildStats {
    /// Non-blank glyph slots emitted into `slots_out` (all ink in `AnalyticSlug`, or
    /// `MODE_BITMAP` color emojis + oversized outlines in `CachedAtlas`).
    pub field_slots: u32,
    /// Cached monochrome glyph instances appended to `cached_ink_out` (0 in `AnalyticSlug`).
    pub cached_glyphs: u32,
}

/// Build one terminal row into RLE-merged hard-rect fill shapes (`fills_out`, `lines_out`),
/// fixed-grid `cols`-long `DerivedSlot`s (`slots_out`, blank cells set to [`DerivedSlot::blank`]),
/// and (when `cached` is `Some`) fixed-grid `cols`-long cached-atlas monochrome glyphs
/// (`cached_ink_out`, blank cells set to [`CellInstance::zeroed`]).
///
/// In `AnalyticSlug` (`cached = None`), every visible glyph writes into `slots_out[col]`.
/// In `CachedAtlas` (`cached = Some(...)`), `MODE_BITMAP` colour emojis and oversized glyphs
/// (> tile cap) write into `slots_out[col]` as analytic overflow while cached monochrome outlines
/// and sprites write into `cached_ink_out[col]` and leave `slots_out[col] = DerivedSlot::blank()`.
#[expect(
    clippy::too_many_arguments,
    reason = "reusable per-row scratch slices avoid heap allocations on dirty terminal updates"
)]
pub fn build_terminal_row_unified(
    atlas: &mut FontAtlas,
    metrics: &StageFontMetrics,
    screen: &Screen,
    row: usize,
    cell_size: (f32, f32),
    block_cursor_col: Option<usize>,
    selection: Option<RowSelection>,
    fills_out: &mut Vec<ShapeInstance>,
    lines_out: &mut Vec<ShapeInstance>,
    slots_out: &mut Vec<DerivedSlot>,
    mut cached: Option<(&mut GlyphCacheAtlas, f32, &mut Vec<CellInstance>)>,
) -> TerminalRowBuildStats {
    let cols = usize::from(screen.cols);
    slots_out.clear();
    slots_out.resize(cols, DerivedSlot::blank());
    fills_out.clear();
    lines_out.clear();
    if let Some((_, _, ref mut cached_out)) = cached {
        cached_out.clear();
        cached_out.resize(cols, CellInstance::zeroed());
    }

    let (cw, ch) = (cell_size.0.max(0.0), cell_size.1.max(0.0));
    let (glyph_y_off_px, glyph_h_px) = metrics.fitted_outline_px((cw, ch));
    let (glyph_y_off_frac, glyph_h_frac) = if ch > 0.0 {
        (glyph_y_off_px / ch, glyph_h_px / ch)
    } else {
        (0.0, 1.0)
    };
    let q_cache = cached.as_ref().map(|(_, scale, _)| {
        let s = *scale;
        [
            [
                quantize_glyph_px(1.0, glyph_h_frac, cw, ch, s),
                quantize_glyph_px(1.0, 1.0, cw, ch, s),
            ],
            [
                quantize_glyph_px(2.0, glyph_h_frac, cw, ch, s),
                quantize_glyph_px(2.0, 1.0, cw, ch, s),
            ],
        ]
    });

    let default_bg_opaque = screen.default_bg | 0xFF00_0000;
    let cells = screen
        .cells
        .get(row * cols..(row + 1) * cols)
        .unwrap_or(&[]);
    let sel_span = selection.and_then(|s| {
        let (lo, hi) = snap_row_span_to_wide(cells, (s.start_col, s.end_col))?;
        let bg = if (s.bg >> 24) == 0 {
            s.bg | 0xFF00_0000
        } else {
            s.bg
        };
        let fg =
            s.fg.map(|c| if (c >> 24) == 0 { c | 0xFF00_0000 } else { c });
        Some((usize::from(lo), usize::from(hi), bg, fg))
    });

    let y_grid = row as f32;
    let y_px = y_grid * ch;
    let (ul_top, ul_h) = metrics.underline;
    let ul_y = y_px + glyph_y_off_px + ul_top * glyph_h_px;
    let ul_height = ul_h * glyph_h_px;
    let (st_top, st_h) = metrics.strike;
    let st_y = y_px + glyph_y_off_px + st_top * glyph_h_px;
    let st_height = st_h * glyph_h_px;

    let (sel_lo, sel_hi, sel_bg, sel_fg) = match sel_span {
        Some((lo, hi, bg, fg)) => (lo, hi, bg, fg),
        None => (0, 0, 0, None),
    };
    let has_sel = sel_lo < sel_hi;

    #[inline(never)]
    fn push_span_rect(
        out: &mut Vec<ShapeInstance>,
        start: usize,
        end: usize,
        cw: f32,
        y: f32,
        h: f32,
        color: u32,
        z: f32,
    ) {
        let x0 = start as f32 * cw;
        let x1 = end as f32 * cw;
        out.push(ShapeInstance::hard_rect(
            [x0, y, x1 - x0, h],
            unpack_rgba(color),
            z,
        ));
    }

    let mut fill_start = 0usize;
    let mut fill_end = 0usize;
    let mut fill_color = 0u32;
    let mut ul_start = 0usize;
    let mut ul_end = 0usize;
    let mut ul_color = 0u32;
    let mut st_start = 0usize;
    let mut st_end = 0usize;
    let mut st_color = 0u32;
    let mut stats = TerminalRowBuildStats::default();

    for (col, cell) in cells.iter().enumerate() {
        let x_grid = col as f32;
        let x_px = x_grid * cw;
        let span_u8 = cell.width.max(1);
        let span_usize = usize::from(span_u8);
        let selected = has_sel && col >= sel_lo && col < sel_hi;

        if selected {
            if cell.width != 0 {
                if fill_end == col && fill_color == sel_bg {
                    fill_end = col + span_usize;
                } else {
                    if fill_end != 0 {
                        push_span_rect(
                            fills_out,
                            fill_start,
                            fill_end,
                            cw,
                            y_px,
                            ch,
                            fill_color,
                            z::TERM_FILL,
                        );
                    }
                    fill_start = col;
                    fill_end = col + span_usize;
                    fill_color = sel_bg;
                }
            } else if fill_end != 0 && fill_end <= col {
                push_span_rect(
                    fills_out,
                    fill_start,
                    fill_end,
                    cw,
                    y_px,
                    ch,
                    fill_color,
                    z::TERM_FILL,
                );
                fill_end = 0;
            }
        } else if cell.bg >> 24 != 0 && cell.bg != default_bg_opaque {
            if !(cell.width == 0 && fill_end > col && fill_color == cell.bg) {
                if fill_end == col && fill_color == cell.bg {
                    fill_end = col + span_usize;
                } else {
                    if fill_end != 0 {
                        push_span_rect(
                            fills_out,
                            fill_start,
                            fill_end,
                            cw,
                            y_px,
                            ch,
                            fill_color,
                            z::TERM_FILL,
                        );
                    }
                    fill_start = col;
                    fill_end = col + span_usize;
                    fill_color = cell.bg;
                }
            }
        } else if fill_end != 0 && !(cell.width == 0 && fill_end > col) {
            push_span_rect(
                fills_out,
                fill_start,
                fill_end,
                cw,
                y_px,
                ch,
                fill_color,
                z::TERM_FILL,
            );
            fill_end = 0;
        }

        if cell.width == 0 {
            continue;
        }

        let mut fg = if selected {
            sel_fg.unwrap_or(cell.fg)
        } else {
            cell.fg
        };
        let cell_attrs = cell.attrs;
        if block_cursor_col == Some(col) {
            // Ink under a block cursor reads inverted.
            fg = default_bg_opaque;
        } else if cell_attrs & attrs::DIM != 0 && !(selected && sel_fg.is_some()) {
            let a = (fg >> 24) / 2;
            fg = (fg & 0x00FF_FFFF) | (a << 24);
        }

        if cell_attrs != 0 || (ul_end | st_end) != 0 {
            if attrs::underline(cell_attrs) != attrs::UNDERLINE_NONE {
                let color = if cell_attrs & attrs::UNDERLINE_COLOR != 0 {
                    cell.ul
                } else {
                    fg
                };
                if ul_end == col && ul_color == color {
                    ul_end = col + span_usize;
                } else {
                    if ul_end != 0 {
                        push_span_rect(
                            lines_out,
                            ul_start,
                            ul_end,
                            cw,
                            ul_y,
                            ul_height,
                            ul_color,
                            z::TERM_LINES,
                        );
                    }
                    ul_start = col;
                    ul_end = col + span_usize;
                    ul_color = color;
                }
            } else if ul_end != 0 {
                push_span_rect(
                    lines_out,
                    ul_start,
                    ul_end,
                    cw,
                    ul_y,
                    ul_height,
                    ul_color,
                    z::TERM_LINES,
                );
                ul_end = 0;
            }
            if cell_attrs & attrs::STRIKE != 0 {
                if st_end == col && st_color == fg {
                    st_end = col + span_usize;
                } else {
                    if st_end != 0 {
                        push_span_rect(
                            lines_out,
                            st_start,
                            st_end,
                            cw,
                            st_y,
                            st_height,
                            st_color,
                            z::TERM_LINES,
                        );
                    }
                    st_start = col;
                    st_end = col + span_usize;
                    st_color = fg;
                }
            } else if st_end != 0 {
                push_span_rect(
                    lines_out,
                    st_start,
                    st_end,
                    cw,
                    st_y,
                    st_height,
                    st_color,
                    z::TERM_LINES,
                );
                st_end = 0;
            }
            if cell_attrs & attrs::CONCEAL != 0 {
                continue;
            }
        }
        let resolved = atlas.resolve_cell(metrics.family, screen, cell);
        if resolved.slot == BLANK_SLOT {
            continue;
        }
        let span_cols = u32::from(resolved.span_cols.max(1));
        if let Some((ref mut cache_atlas, scale, ref mut cached_out)) = cached {
            if !atlas.is_bitmap_slot(resolved.slot) {
                let w_grid = span_cols as f32;
                let is_sprite = atlas.is_sprite_slot(resolved.slot);
                let (rect_y, rect_h) = if is_sprite {
                    (y_grid, 1.0)
                } else {
                    (y_grid + glyph_y_off_frac, glyph_h_frac)
                };
                let quantized = if span_cols <= 2 {
                    q_cache.expect("cached implies q_cache")[(span_cols - 1) as usize]
                        [usize::from(is_sprite)]
                } else {
                    quantize_glyph_px(w_grid, rect_h, cw, ch, scale)
                };
                if let Some((width_px, height_px)) = quantized {
                    let key = GlyphCacheKey {
                        slot: resolved.slot,
                        width_px,
                        height_px,
                    };
                    if let Some(entry) = cache_atlas.get_or_insert(key) {
                        cached_out[col] = CellInstance::glyph(
                            [x_grid, rect_y, w_grid, rect_h],
                            entry.pack_xy(),
                            fg,
                            z::TERM_INK,
                        );
                        stats.cached_glyphs += 1;
                        continue;
                    }
                }
            }
        }
        slots_out[col] = DerivedSlot::cell(x_px, row as u32, resolved.slot, span_cols, fg, 0);
        stats.field_slots += 1;
    }

    if fill_end != 0 {
        push_span_rect(
            fills_out,
            fill_start,
            fill_end,
            cw,
            y_px,
            ch,
            fill_color,
            z::TERM_FILL,
        );
    }
    if ul_end != 0 {
        push_span_rect(
            lines_out,
            ul_start,
            ul_end,
            cw,
            ul_y,
            ul_height,
            ul_color,
            z::TERM_LINES,
        );
    }
    if st_end != 0 {
        push_span_rect(
            lines_out,
            st_start,
            st_end,
            cw,
            st_y,
            st_height,
            st_color,
            z::TERM_LINES,
        );
    }

    stats
}

/// Resolve one `UiText` run into unified [`DerivedSlot`]s (relative to `ItemParamsGpu`'s
/// `(origin_x = x, origin_y = -y, cell_w = adv, glyph_h = font_px)`) and, when `cached` is
/// `Some`, monochrome cached-atlas [`CellInstance`]s while routing `MODE_BITMAP` colour emojis
/// and oversized glyphs straight into `slots_out`.
#[expect(
    clippy::too_many_arguments,
    reason = "a text run's full placement, item lane, and optional cache partition outputs"
)]
pub fn push_text_unified(
    atlas: &mut FontAtlas,
    metrics: &StageFontMetrics,
    text: &str,
    x: f32,
    y: f32,
    font_px: f32,
    color: [f32; 4],
    max_width: Option<f32>,
    z: f32,
    item_idx: u32,
    slots_out: &mut Vec<DerivedSlot>,
    cached: Option<(&mut GlyphCacheAtlas, f32, &mut Vec<CellInstance>)>,
) -> usize {
    let mut glyphs_scratch = Vec::new();
    push_text_unified_with_scratch(
        atlas,
        metrics,
        text,
        x,
        y,
        font_px,
        color,
        max_width,
        z,
        item_idx,
        slots_out,
        cached,
        &mut glyphs_scratch,
    )
}

/// Like [`push_text_unified`], reusing a caller-owned `glyphs_scratch` buffer to avoid a heap
/// allocation per text run.
#[expect(
    clippy::too_many_arguments,
    reason = "a text run's full placement, item lane, optional cache partition, and reusable glyph scratch"
)]
pub(crate) fn push_text_unified_with_scratch(
    atlas: &mut FontAtlas,
    metrics: &StageFontMetrics,
    text: &str,
    x: f32,
    y: f32,
    font_px: f32,
    color: [f32; 4],
    max_width: Option<f32>,
    z: f32,
    item_idx: u32,
    slots_out: &mut Vec<DerivedSlot>,
    mut cached: Option<(&mut GlyphCacheAtlas, f32, &mut Vec<CellInstance>)>,
    glyphs_scratch: &mut Vec<glyph_font::ResolvedTextGlyph>,
) -> usize {
    if font_px <= 0.0 || text.is_empty() {
        return 0;
    }
    let adv = metrics.advance(font_px);
    let packed_color = pack_rgba(color);
    let q_cache = cached.as_ref().map(|(_, scale, _)| {
        let s = *scale;
        [
            quantize_glyph_px(adv, font_px, 1.0, 1.0, s),
            quantize_glyph_px(2.0 * adv, font_px, 1.0, 1.0, s),
        ]
    });
    glyphs_scratch.clear();
    let _ = atlas.resolve_text_into(
        metrics.family,
        glyph_font::Face::Regular,
        text,
        glyphs_scratch,
    );
    let mut n = 0;
    for g in glyphs_scratch.iter() {
        let span_cols = u32::from(g.span_cols.max(1));
        let col_x = g.col_offset as f32 * adv;
        let span_w = span_cols as f32 * adv;
        if max_width.is_some_and(|m| col_x + span_w > m + 0.01) {
            break;
        }
        if let Some((ref mut cache_atlas, scale, ref mut cached_out)) = cached {
            if !g.is_bitmap {
                let quantized = if span_cols <= 2 {
                    q_cache.expect("cached implies q_cache")[(span_cols - 1) as usize]
                } else {
                    quantize_glyph_px(span_w, font_px, 1.0, 1.0, scale)
                };
                if let Some((width_px, height_px)) = quantized {
                    let key = GlyphCacheKey {
                        slot: g.slot,
                        width_px,
                        height_px,
                    };
                    if let Some(entry) = cache_atlas.get_or_insert(key) {
                        cached_out.push(CellInstance::glyph(
                            [x + col_x, y, span_w, font_px],
                            entry.pack_xy(),
                            packed_color,
                            z,
                        ));
                        n += 1;
                        continue;
                    }
                }
            }
        }
        slots_out.push(DerivedSlot::cell(
            col_x,
            0,
            g.slot,
            span_cols,
            packed_color,
            item_idx,
        ));
        n += 1;
    }
    n
}

/// The font a compositor draws text and terminals with: an atlas, its active family, and an
/// optional shared [`SparseEmojiSource`].
pub struct StageFont {
    pub atlas: FontAtlas,
    pub family: FamilyId,
    /// Cell aspect (advance / line height) of `family`.
    pub aspect: f32,
    /// Underline `(top, thickness)` and strike `(top, thickness)` in cell units from the top.
    pub underline: (f32, f32),
    pub strike: (f32, f32),
    emoji_source: Option<Arc<SparseEmojiSource>>,
}

impl StageFont {
    /// Wrap a loaded atlas without an attached sparse emoji source, reading the metrics of
    /// `family`.
    #[must_use]
    pub fn new(atlas: FontAtlas, family: FamilyId) -> Self {
        Self::with_emoji_source(atlas, family, None)
    }

    /// Wrap a loaded atlas alongside its optional shared [`SparseEmojiSource`], reading the
    /// metrics of `family`.
    #[must_use]
    pub fn with_emoji_source(
        atlas: FontAtlas,
        family: FamilyId,
        emoji_source: Option<Arc<SparseEmojiSource>>,
    ) -> Self {
        let (aspect, underline, strike) = family_layout_metrics(&atlas, family);
        Self {
            atlas,
            family,
            aspect,
            underline,
            strike,
            emoji_source,
        }
    }

    /// Consume this [`StageFont`] into `(atlas, active_family, emoji_source)` for wiring into a
    /// [`glyph_text::SharedGlyphAtlas`].
    #[must_use]
    pub fn into_parts(self) -> (FontAtlas, FamilyId, Option<Arc<SparseEmojiSource>>) {
        (self.atlas, self.family, self.emoji_source)
    }

    /// Snapshot this font's active family metrics and optional sparse emoji handle.
    #[must_use]
    pub fn metrics(&self) -> StageFontMetrics {
        StageFontMetrics {
            family: self.family,
            aspect: self.aspect,
            underline: self.underline,
            strike: self.strike,
            emoji_source: self.emoji_source.clone(),
        }
    }

    /// Shared sparse colour-emoji source wired into [`Self::atlas`], if any.
    #[must_use]
    pub fn emoji_source(&self) -> Option<&Arc<SparseEmojiSource>> {
        self.emoji_source.as_ref()
    }

    /// Replace or clear the sparse colour-emoji source wired into [`Self::atlas`].
    pub fn set_emoji_source(&mut self, source: Option<Arc<SparseEmojiSource>>) {
        self.atlas.set_emoji_source(
            source
                .as_ref()
                .map(|s| Arc::clone(s) as Arc<dyn EmojiSource>),
        );
        self.emoji_source = source;
    }

    /// Swap the active primary family without rebuilding the atlas, fallbacks, or emoji source,
    /// refreshing [`Self::aspect`], [`Self::underline`], and [`Self::strike`].
    pub fn set_family(&mut self, family: FamilyId) {
        self.family = family;
        let (aspect, underline, strike) = family_layout_metrics(&self.atlas, family);
        self.aspect = aspect;
        self.underline = underline;
        self.strike = strike;
    }

    /// Swap the active primary family by registered family id (e.g. `"monaspace-neon"`,
    /// `"cousine"`, `"monaspace-argon"`). Returns `true` when found and switched.
    pub fn set_family_by_name(&mut self, name: &str) -> bool {
        let Some(id) = self.atlas.family_id(name) else {
            return false;
        };
        self.set_family(id);
        true
    }

    /// Native width/height aspect ratio of emoji bitmap cells (`1.0` without an emoji source).
    #[must_use]
    fn emoji_aspect(&self) -> f32 {
        self.emoji_source
            .as_ref()
            .map(|s| s.cell_dims())
            .filter(|&(w, h)| w > 0 && h > 0)
            .map_or(1.0, |(w, h)| w as f32 / h as f32)
    }

    /// Advance of one monospace column at `font_px` line height.
    #[must_use]
    pub fn advance(&self, font_px: f32) -> f32 {
        font_px * self.aspect
    }

    /// Width in px of `text` at `font_px` using grapheme-cluster display columns (matching
    /// [`Self::push_text`] and terminal wide/ZWJ/VS16/combining width rules).
    #[must_use]
    pub fn measure(&self, text: &str, font_px: f32) -> f32 {
        text_display_cols(text) as f32 * self.advance(font_px)
    }

    /// Append Slug / colour-emoji glyph instances for a text run with its top-left at `(x, y)` px,
    /// in grid units of one px. Uses grapheme-cluster shaping (`FontAtlas::resolve_text`) so UI
    /// chrome renders emojis, ZWJ/VS16/skin-tone/flag clusters, combining marks, and wide CJK
    /// identically to terminals. Clusters past `max_width` are dropped. Returns the glyph count.
    #[expect(
        clippy::too_many_arguments,
        reason = "a text run's full placement: position, size, colour, clip width and layer"
    )]
    pub fn push_text(
        &mut self,
        text: &str,
        x: f32,
        y: f32,
        font_px: f32,
        color: [f32; 4],
        max_width: Option<f32>,
        z: f32,
        out: &mut Vec<CellInstance>,
    ) -> usize {
        if font_px <= 0.0 || text.is_empty() {
            return 0;
        }
        let adv = self.advance(font_px);
        let color = pack_rgba(color);
        let tex_aspect = self.emoji_aspect();
        let glyphs = self
            .atlas
            .resolve_text(self.family, glyph_font::Face::Regular, text);
        let mut n = 0;
        for g in glyphs {
            let col_x = g.col_offset as f32 * adv;
            let span_w = f32::from(g.span_cols.max(1)) * adv;
            if max_width.is_some_and(|m| col_x + span_w > m + 0.01) {
                break;
            }
            let rect = if g.is_bitmap {
                fit_bitmap_rect_in_box(x + col_x, y, span_w, font_px, tex_aspect)
            } else {
                [x + col_x, y, span_w, font_px]
            };
            out.push(CellInstance::glyph(rect, g.slot, color, z));
            n += 1;
        }
        n
    }

    /// Append all texts of a `glyph-ui` list, offset by `(dx, dy)` and lifted by `z_base`.
    pub fn push_ui_texts(
        &mut self,
        list: &UiDrawList,
        dx: f32,
        dy: f32,
        z_base: f32,
        out: &mut Vec<CellInstance>,
    ) {
        for t in &list.texts {
            self.push_text(
                &t.text,
                t.pos[0] + dx,
                t.pos[1] + dy,
                t.font_px,
                t.color,
                t.max_width,
                z_base + t.z * z::UI_SCALE + z::UI_TEXT_BIAS,
                out,
            );
        }
    }

    /// Build a single terminal row's instances in grid units (cell fills, underline/strike lines,
    /// and Slug ink — excluding the whole-panel background and cursor fill).
    ///
    /// Pass `block_cursor_col = Some(col)` when a visible block cursor sits on `row` so the glyph
    /// underneath reads inverted against `screen.default_bg`, and `selection` when cells on `row`
    /// carry an active text-selection highlight.
    pub fn build_terminal_row(
        &mut self,
        screen: &Screen,
        row: usize,
        block_cursor_col: Option<usize>,
        selection: Option<RowSelection>,
        out: &mut Vec<CellInstance>,
    ) {
        self.build_terminal_row_fitted(screen, row, None, block_cursor_col, selection, out);
    }

    /// Like [`Self::build_terminal_row`], optionally fitting non-sprite outline glyphs to their
    /// integer-pixel-snapped natural aspect ratio inside `cell_size` (preserving airy vertical
    /// breathing room without stretching letters, while keeping box-drawing/block sprites full-cell
    /// so adjacent rows tile seamlessly).
    pub fn build_terminal_row_fitted(
        &mut self,
        screen: &Screen,
        row: usize,
        cell_size: Option<(f32, f32)>,
        block_cursor_col: Option<usize>,
        selection: Option<RowSelection>,
        out: &mut Vec<CellInstance>,
    ) {
        // Compute vertical inset `(y_off, h_frac)` in cell units for non-sprite outline glyphs.
        // Snapping height and offset to integer logical pixels keeps `CachedAtlas` and
        // `AnalyticSlug` aligned pixel-for-pixel on integer cell grids.
        let (glyph_y_off, glyph_h) = match cell_size {
            Some((cw, ch)) if cw > 0.5 && ch > 0.5 && self.aspect > 0.0 => {
                let nat_h = (cw / self.aspect).round().clamp(1.0, ch);
                if nat_h + 0.5 < ch {
                    let y_off_px = ((ch - nat_h) * 0.5).floor();
                    (y_off_px / ch, nat_h / ch)
                } else {
                    (0.0, 1.0)
                }
            }
            _ => (0.0, 1.0),
        };

        let cols = usize::from(screen.cols);
        let default_bg_opaque = screen.default_bg | 0xFF00_0000;
        let cells = screen
            .cells
            .get(row * cols..(row + 1) * cols)
            .unwrap_or(&[]);
        let sel_span = selection.and_then(|s| {
            let (lo, hi) = snap_row_span_to_wide(cells, (s.start_col, s.end_col))?;
            let bg = if (s.bg >> 24) == 0 {
                s.bg | 0xFF00_0000
            } else {
                s.bg
            };
            let fg =
                s.fg.map(|c| if (c >> 24) == 0 { c | 0xFF00_0000 } else { c });
            Some((usize::from(lo), usize::from(hi), bg, fg))
        });
        let y = row as f32;
        for (col, cell) in cells.iter().enumerate() {
            let x = col as f32;
            let span = f32::from(cell.width.max(1));
            let selected = sel_span.is_some_and(|(lo, hi, _, _)| col >= lo && col < hi);
            if selected {
                if cell.width != 0 {
                    let (_, _, sel_bg, _) = sel_span.expect("selected implies Some");
                    out.push(CellInstance::fill([x, y, span, 1.0], sel_bg, z::TERM_FILL));
                }
            } else if cell.bg >> 24 != 0 && cell.bg != default_bg_opaque {
                out.push(CellInstance::fill([x, y, span, 1.0], cell.bg, z::TERM_FILL));
            }
            if cell.width == 0 {
                continue;
            }
            let mut fg = if selected {
                sel_span
                    .and_then(|(_, _, _, sel_fg)| sel_fg)
                    .unwrap_or(cell.fg)
            } else {
                cell.fg
            };
            let custom_sel_fg = selected && sel_span.is_some_and(|(_, _, _, f)| f.is_some());
            if !custom_sel_fg && cell.attrs & attrs::DIM != 0 {
                let a = (fg >> 24) / 2;
                fg = (fg & 0x00FF_FFFF) | (a << 24);
            }
            if block_cursor_col == Some(col) {
                // Ink under a block cursor reads inverted.
                fg = default_bg_opaque;
            }
            if attrs::underline(cell.attrs) != attrs::UNDERLINE_NONE {
                let color = if cell.attrs & attrs::UNDERLINE_COLOR != 0 {
                    cell.ul
                } else {
                    fg
                };
                let (top, h) = self.underline;
                out.push(CellInstance::fill(
                    [x, y + glyph_y_off + top * glyph_h, span, h * glyph_h],
                    color,
                    z::TERM_LINES,
                ));
            }
            if cell.attrs & attrs::STRIKE != 0 {
                let (top, h) = self.strike;
                out.push(CellInstance::fill(
                    [x, y + glyph_y_off + top * glyph_h, span, h * glyph_h],
                    fg,
                    z::TERM_LINES,
                ));
            }
            if cell.attrs & attrs::CONCEAL != 0 {
                continue;
            }
            let resolved = self.atlas.resolve_cell(self.family, screen, cell);
            if resolved.slot != BLANK_SLOT {
                let w = f32::from(resolved.span_cols.max(1));
                let rect = if self.atlas.is_bitmap_slot(resolved.slot) {
                    let (cw, ch) = cell_size
                        .filter(|(cw, ch)| *cw > 0.5 && *ch > 0.5)
                        .unwrap_or((self.aspect, 1.0));
                    let [fx, fy, fw, fh] =
                        fit_bitmap_rect_in_box(x * cw, y * ch, w * cw, ch, self.emoji_aspect());
                    [fx / cw, fy / ch, fw / cw, fh / ch]
                } else if self.atlas.is_sprite_slot(resolved.slot) {
                    [x, y, w, 1.0]
                } else {
                    [x, y + glyph_y_off, w, glyph_h]
                };
                out.push(CellInstance::glyph(rect, resolved.slot, fg, z::TERM_INK));
            }
        }
    }
}

/// Subtle perspective floor: one plane on the local XY plane of [`floor_model`] drawn by
/// `stage_shapes.wgsl`'s grid mode (procedural lines every `spacing`, `line` units wide).
#[must_use]
pub fn floor_grid(half_extent: f32, spacing: f32, line: f32, color: [f32; 4]) -> ShapeInstance {
    ShapeInstance {
        rect: [
            -half_extent,
            -half_extent,
            2.0 * half_extent,
            2.0 * half_extent,
        ],
        fill: color,
        border: [0.0; 4],
        style: [line, spacing.max(1.0), 0.0, SHAPE_MODE_GRID],
        corners: 0,
    }
}

/// Model placing [`floor_grid`]'s local XY plane on the world plane `y = floor_y`, centred on
/// `(center_x, center_z)` (local `+Y` down maps to world `+Z`).
#[must_use]
pub fn floor_model(center_x: f32, floor_y: f32, center_z: f32) -> Mat4 {
    Mat4::from_translation(Vec3::new(center_x, floor_y, center_z))
        * Mat4::from_rotation_x(std::f32::consts::FRAC_PI_2)
}

/// Armed permanent-kill warning overlay drawn by `stage_shapes.wgsl`'s [`SHAPE_MODE_HAZARD`] mode:
/// diagonal amber/dark caution-stripe border frame, subtle readable interior caution wash, and
/// depleting top/bottom countdown progress bars.
#[must_use]
pub fn hazard_overlay(rect: [f32; 4], border_width: f32, radius: f32, z: f32) -> ShapeInstance {
    ShapeInstance {
        rect,
        fill: HAZARD_STRIPE_AMBER,
        border: HAZARD_STRIPE_DARK,
        style: [border_width.max(0.0), radius.max(0.0), z, SHAPE_MODE_HAZARD],
        corners: 0,
    }
}

/// Clone `base` and populate `aux`/`color` for `stage_shapes.wgsl`'s [`SHAPE_MODE_HAZARD`] mode.
///
/// `progress` is clamped to `0.0..=1.0` (non-finite values become `0.0`), where `1.0` is freshly
/// armed and `0.0` is expired.
#[must_use]
pub fn hazard_draw_uniform(
    mut base: DrawUniform,
    progress: f32,
    stripe_period_px: f32,
    bar_height_px: f32,
    interior_wash_alpha: f32,
) -> DrawUniform {
    let clamped_progress = if progress.is_finite() {
        progress.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let period = if stripe_period_px.is_finite() {
        stripe_period_px.max(4.0)
    } else {
        HAZARD_STRIPE_PERIOD_PX
    };
    let bar_h = if bar_height_px.is_finite() {
        bar_height_px.max(0.0)
    } else {
        HAZARD_BAR_HEIGHT_PX
    };
    let wash = if interior_wash_alpha.is_finite() {
        interior_wash_alpha.clamp(0.0, 0.5)
    } else {
        HAZARD_WASH_ALPHA
    };
    base.aux = [clamped_progress, period, bar_h, wash];
    base.color = HAZARD_ACCENT_RED;
    base
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draw_uniform_is_one_256_byte_slot() {
        assert_eq!(DRAW_UNIFORM_SIZE, 256);
        assert_eq!(std::mem::size_of::<ShapeInstance>(), 68);
        assert_eq!(std::mem::size_of::<CellInstance>(), 32);
        assert_eq!(std::mem::size_of::<FieldCameraUniform>(), 96);
    }

    #[test]
    fn hud_y_up_projection_matches_hud_view_proj_corners_and_depth() {
        let vp_down = hud_view_proj((800.0, 600.0));
        let vp_up = hud_view_proj_y_up((800.0, 600.0));
        for (x, y, z) in [
            (0.0_f32, 0.0_f32, 0.0_f32),
            (800.0, 600.0, 0.0),
            (123.5, 456.25, 3.5),
        ] {
            let a = vp_down.project_point3(Vec3::new(x, y, z));
            let b = vp_up.project_point3(Vec3::new(x, -y, z));
            assert!(
                (a - b).length() < 1e-6,
                "({x}, {y}, {z}): down={a:?} vs up={b:?}"
            );
        }
    }

    #[test]
    fn hard_rect_shape_sets_mode_4_and_zero_border_radius() {
        let s = ShapeInstance::hard_rect([10.0, 20.0, 30.0, 40.0], [1.0, 0.5, 0.2, 0.9], 0.02);
        assert_eq!(s.rect, [10.0, 20.0, 30.0, 40.0]);
        assert_eq!(s.fill, [1.0, 0.5, 0.2, 0.9]);
        assert_eq!(s.style, [0.0, 0.0, 0.02, SHAPE_MODE_HARD_RECT]);
        assert_eq!(s.corners, 0);
    }

    #[test]
    fn src_rect_clamps_into_the_texture_and_covers_by_expect_px() {
        assert_eq!(
            clamp_src_rect([32.0, 0.0, 32.0, 32.0], (64, 64)),
            Some([32.0, 0.0, 32.0, 32.0])
        );
        assert_eq!(
            clamp_src_rect([-8.0, 60.0, 16.0, 16.0], (64, 64)),
            Some([0.0, 60.0, 8.0, 4.0])
        );
        assert_eq!(clamp_src_rect([64.0, 0.0, 8.0, 8.0], (64, 64)), None);
        assert_eq!(clamp_src_rect([0.0, 0.0, 0.0, 8.0], (64, 64)), None);
        assert_eq!(clamp_src_rect([0.0, f32::NAN, 8.0, 8.0], (64, 64)), None);

        let src = [32.0, 0.0, 32.0, 32.0];
        assert_eq!(src_rect_coverage(src, (32, 32)), [1.0, 1.0]);
        assert_eq!(src_rect_coverage(src, (64, 128)), [0.5, 0.25]);
        assert_eq!(src_rect_coverage(src, (16, 0)), [1.0, 1.0]);

        let mut d = DrawUniform::new(Mat4::IDENTITY, Mat4::IDENTITY, None, 1.0, 0.0, true);
        d.set_src_rect(src);
        assert_eq!(d.aux, src);
        assert_eq!(d.flags(), FLAG_TARGET_SRGB | FLAG_SRC_RECT);
    }

    #[test]
    fn slab_model_flips_local_y_down_onto_slab_y_up() {
        let t = Transform3D::from_translation(Vec3::new(100.0, 50.0, 0.0));
        let m = slab_model(t);
        // Local (10, 20) px, 20 px down from the top-left, lands 20 units below the anchor.
        let p = m.transform_point3(Vec3::new(10.0, 20.0, 0.0));
        assert!((p - Vec3::new(110.0, 30.0, 0.0)).length() < 1e-4, "{p}");
        // Local +Z stays toward the viewer.
        let q = m.transform_point3(Vec3::new(0.0, 0.0, 1.0));
        assert!((q.z - 1.0).abs() < 1e-5);
    }

    #[test]
    fn hud_projection_maps_top_left_px_to_ndc_corners() {
        let vp = hud_view_proj((800.0, 600.0));
        let tl = vp.project_point3(Vec3::ZERO);
        let br = vp.project_point3(Vec3::new(800.0, 600.0, 0.0));
        assert!((tl - Vec3::new(-1.0, 1.0, 0.5)).length() < 1e-6, "{tl}");
        assert!((br - Vec3::new(1.0, -1.0, 0.5)).length() < 1e-6, "{br}");
        // Larger local z is nearer under reverse-Z.
        assert!(vp.project_point3(Vec3::new(0.0, 0.0, 1.0)).z > tl.z);
    }

    #[test]
    fn pack_rgba_matches_term_cells_layout() {
        assert_eq!(pack_rgba([1.0, 0.0, 0.0, 1.0]), term_cells::rgb(255, 0, 0));
        assert_eq!(
            pack_rgba([0.0, 0.5, 1.0, 0.0]),
            term_cells::rgba(0, 128, 255, 0)
        );
    }

    #[test]
    fn ui_rect_offsets_and_scales_z() {
        let r = UiRect {
            rect: [1.0, 2.0, 3.0, 4.0],
            fill: [1.0; 4],
            border: [0.0; 4],
            border_width: 1.0,
            radius: 2.0,
            corners: 8,
            z: 2.0,
        };
        let s = ShapeInstance::from_ui(&r, 10.0, 20.0, 0.6);
        assert_eq!(s.rect, [11.0, 22.0, 3.0, 4.0]);
        assert!((s.style[2] - (0.6 + 2.0 * z::UI_SCALE)).abs() < 1e-6);
        assert_eq!(s.corners, 8);
    }

    #[test]
    fn hazard_overlay_and_uniform_clamp_and_preserve_abi() {
        let inst = hazard_overlay([0.0, 0.0, 320.0, 240.0], 7.0, 6.0, z::HAZARD);
        assert_eq!(inst.rect, [0.0, 0.0, 320.0, 240.0]);
        assert_eq!(inst.fill, HAZARD_STRIPE_AMBER);
        assert_eq!(inst.border, HAZARD_STRIPE_DARK);
        assert_eq!(inst.style, [7.0, 6.0, z::HAZARD, SHAPE_MODE_HAZARD]);
        assert_eq!(inst.corners, 0);
        // Negative inputs clamp safely.
        let clamped_inst = hazard_overlay([1.0, 2.0, 40.0, 30.0], -5.0, -2.0, z::HAZARD);
        assert_eq!(clamped_inst.style[0], 0.0);
        assert_eq!(clamped_inst.style[1], 0.0);

        let base = DrawUniform::new(Mat4::IDENTITY, Mat4::IDENTITY, None, 0.85, 0.0, true);
        let u = hazard_draw_uniform(base, 0.75, 24.0, 3.5, 0.09);
        assert_eq!(u.aux, [0.75, 24.0, 3.5, 0.09]);
        assert_eq!(u.color, HAZARD_ACCENT_RED);
        assert_eq!(u.params, base.params);
        assert_eq!(u.flags(), base.flags());

        let nan_u = hazard_draw_uniform(base, f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 9.0);
        assert_eq!(
            nan_u.aux,
            [0.0, HAZARD_STRIPE_PERIOD_PX, HAZARD_BAR_HEIGHT_PX, 0.5]
        );

        let over_u = hazard_draw_uniform(base, 2.5, 1.0, -3.0, -1.0);
        assert_eq!(over_u.aux, [1.0, 4.0, 0.0, 0.0]);
    }

    #[test]
    fn cell_selection_row_spans_and_wide_char_snapping() {
        use crate::frame::CellSelection;
        use term_cells::Cell;

        let stream = CellSelection {
            start_row: 1,
            start_col: 3,
            end_row: 3,
            end_col: 5,
            block: false,
            bg: term_cells::rgb(56, 77, 115),
            fg: Some(term_cells::rgb(255, 255, 255)),
        };
        assert_eq!(stream.row_span(0, 10), None);
        assert_eq!(stream.row_span(1, 10), Some((3, 10)));
        assert_eq!(stream.row_span(2, 10), Some((0, 10)));
        assert_eq!(stream.row_span(3, 10), Some((0, 5)));
        assert_eq!(stream.row_span(4, 10), None);

        let block = CellSelection {
            block: true,
            ..stream
        };
        assert_eq!(block.row_span(1, 10), Some((3, 5)));
        assert_eq!(block.row_span(2, 10), Some((3, 5)));
        assert_eq!(block.row_span(3, 10), Some((3, 5)));

        // Row with wide char at cols 2..4 (`width=2` at 2, `width=0` at 3).
        let mut row = vec![Cell::BLANK; 6];
        row[2] = Cell {
            content: '中' as u32,
            width: 2,
            ..Cell::BLANK
        };
        row[3] = Cell {
            content: 0,
            width: 0,
            ..Cell::BLANK
        };
        // Starting on tail (col 3) widens left to 2; ending on head (col 3) widens right to 4.
        assert_eq!(snap_row_span_to_wide(&row, (3, 5)), Some((2, 5)));
        assert_eq!(snap_row_span_to_wide(&row, (1, 3)), Some((1, 4)));
    }

    #[test]
    fn terminal_row_fitted_insets_outlines_and_keeps_sprites_full_cell() {
        let dir = crate::fonts::find_bundled_fonts_dir().expect("bundled fonts");
        let mut font = crate::fonts::load_stage_font(Some(&dir)).expect("load stage font");
        let mut screen = Screen::new(4, 1);
        screen.row_mut(0)[0].content = 'H' as u32;
        screen.row_mut(0)[1].content = '│' as u32;
        screen.row_mut(0)[2].content = '█' as u32;

        let mut out = Vec::new();
        font.build_terminal_row_fitted(&screen, 0, Some((9.0, 20.0)), None, None, &mut out);
        let glyphs: Vec<&CellInstance> = out.iter().filter(|c| c.kind == KIND_GLYPH).collect();
        assert_eq!(glyphs.len(), 3, "H + box-drawing │ + block █");

        // Outline glyph 'H' fits naturally inside the 20px cell with symmetric breathing room.
        let h_rect = glyphs[0].rect;
        assert!(
            h_rect[1] > 0.0 && h_rect[3] < 1.0,
            "outline rect {h_rect:?}"
        );
        // Integer pixel snapped: rect.y * 20 and rect.h * 20 are integers.
        let y_px = h_rect[1] * 20.0;
        let h_px = h_rect[3] * 20.0;
        assert!((y_px - y_px.round()).abs() < 1e-4, "y_px={y_px}");
        assert!((h_px - h_px.round()).abs() < 1e-4, "h_px={h_px}");

        // Box-drawing & block sprites stay full-cell [x, 0, 1, 1] so rows join with zero seams.
        assert_eq!(glyphs[1].rect, [1.0, 0.0, 1.0, 1.0]);
        assert_eq!(glyphs[2].rect, [2.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn push_text_and_measure_support_emoji_zwj_cjk_and_aspect_true_centering() {
        let dir = crate::fonts::find_bundled_fonts_dir().expect("bundled fonts");
        let mut font = crate::fonts::load_stage_font(Some(&dir)).expect("load stage font");
        let emoji = font
            .emoji_source()
            .expect("bundled emoji sheet wired")
            .cell_dims();
        let emoji_aspect = emoji.0 as f32 / emoji.1 as f32;

        // Pure helper checks: wide box keeps EMOJI_HEIGHT_FRAC height; narrow box clamps to width.
        let wide = fit_bitmap_rect_in_box(10.0, 20.0, 24.0, 22.0, emoji_aspect);
        assert!((wide[3] - 22.0 * EMOJI_HEIGHT_FRAC).abs() < 1e-4);
        assert!((wide[2] / wide[3] - emoji_aspect).abs() < 1e-4);
        let dx_l = wide[0] - 10.0;
        let dx_r = (10.0 + 24.0) - (wide[0] + wide[2]);
        let dy_t = wide[1] - 20.0;
        let dy_b = (20.0 + 22.0) - (wide[1] + wide[3]);
        assert!((dx_l - dx_r).abs() < 1e-4 && dx_l > 0.5);
        assert!((dy_t - dy_b).abs() < 1e-4 && dy_t > 1.0);

        let narrow = fit_bitmap_rect_in_box(0.0, 0.0, 10.0, 22.0, emoji_aspect);
        assert!((narrow[2] - 10.0).abs() < 1e-4);
        assert!((narrow[2] / narrow[3] - emoji_aspect).abs() < 1e-4);
        assert!(narrow[0].abs() < 1e-4 && narrow[1] > 0.0);

        // Cluster-aware measure + push_text: "A"(1) + "🔥"(2) + "漢"(2) + "👨‍👩‍👧"(2) + "👍🏽"(2) = 9 cols.
        let sample = "A🔥漢👨\u{200D}👩\u{200D}👧👍🏽";
        let font_px = 20.0;
        let adv = font.advance(font_px);
        assert_eq!(glyph_font::text_display_cols(sample), 9);
        assert!((font.measure(sample, font_px) - 9.0 * adv).abs() < 1e-3);

        let mut out = Vec::new();
        let n = font.push_text(sample, 10.0, 30.0, font_px, [1.0; 4], None, 0.5, &mut out);
        assert_eq!(n, 5, "five clusters emit five glyph instances: {out:?}");
        assert!(!font.atlas.is_bitmap_slot(out[0].slot), "A is outline");
        assert!(font.atlas.is_bitmap_slot(out[1].slot), "🔥 is bitmap");
        assert!(!font.atlas.is_bitmap_slot(out[2].slot), "漢 is outline");
        assert!(font.atlas.is_bitmap_slot(out[3].slot), "👨‍👩‍👧 is bitmap");
        assert!(font.atlas.is_bitmap_slot(out[4].slot), "👍🏽 is bitmap");

        // Every glyph stays strictly inside its column span and never overlaps the next cluster.
        for pair in out.windows(2) {
            let right = pair[0].rect[0] + pair[0].rect[2];
            assert!(
                right <= pair[1].rect[0] + 1e-3,
                "adjacent glyphs overlapped: {:?} vs {:?}",
                pair[0].rect,
                pair[1].rect
            );
        }
        // Bitmap glyphs preserve native aspect ratio and vertical breathing room.
        for idx in [1usize, 3, 4] {
            let r = out[idx].rect;
            assert!(
                (r[2] / r[3] - emoji_aspect).abs() < 1e-4,
                "bitmap {idx} distorted: {r:?} (want aspect {emoji_aspect})"
            );
            assert!(r[1] > 30.0 + 0.5 && r[1] + r[3] < 30.0 + font_px - 0.5);
        }
    }

    #[test]
    fn terminal_row_fitted_centers_emoji_aspect_true() {
        let dir = crate::fonts::find_bundled_fonts_dir().expect("bundled fonts");
        let mut font = crate::fonts::load_stage_font(Some(&dir)).expect("load stage font");
        let emoji = font
            .emoji_source()
            .expect("bundled emoji sheet wired")
            .cell_dims();
        let emoji_aspect = emoji.0 as f32 / emoji.1 as f32;

        let mut screen = Screen::new(6, 1);
        screen.row_mut(0)[0].content = 'A' as u32;
        screen.row_mut(0)[1] = term_cells::Cell {
            content: '🔥' as u32,
            width: 2,
            fg: term_cells::rgb(255, 255, 255),
            ..term_cells::Cell::BLANK
        };
        screen.row_mut(0)[2] = term_cells::Cell {
            content: 0,
            width: 0,
            ..term_cells::Cell::BLANK
        };

        let cell = (12.0f32, 22.0f32);
        let mut out = Vec::new();
        font.build_terminal_row_fitted(&screen, 0, Some(cell), None, None, &mut out);
        let fire = out
            .iter()
            .find(|c| c.kind == KIND_GLYPH && font.atlas.is_bitmap_slot(c.slot))
            .expect("🔥 bitmap glyph emitted");
        let px_w = fire.rect[2] * cell.0;
        let px_h = fire.rect[3] * cell.1;
        assert!(
            (px_w / px_h - emoji_aspect).abs() < 1e-4,
            "pixel aspect {} != {}",
            px_w / px_h,
            emoji_aspect
        );
        // Symmetric top/bottom margin (~8% each) and centered horizontally across cols 1..3.
        assert!(fire.rect[1] > 0.05 && fire.rect[1] + fire.rect[3] < 0.95);
        let left_margin = fire.rect[0] - 1.0;
        let right_margin = 3.0 - (fire.rect[0] + fire.rect[2]);
        assert!((left_margin - right_margin).abs() < 1e-4 && left_margin > 0.05);
    }

    #[test]
    fn build_terminal_row_unified_rle_merges_fills_selection_and_lines() {
        let dir = crate::fonts::find_bundled_fonts_dir().expect("bundled fonts");
        let mut font = crate::fonts::load_stage_font(Some(&dir)).expect("load stage font");
        let metrics = StageFontMetrics::from_atlas(&font.atlas, font.family, None);

        let mut screen = Screen::new(120, 1);
        screen.default_bg = term_cells::rgb(12, 16, 22);
        screen.default_fg = term_cells::rgb(230, 236, 244);
        let bg_a = term_cells::rgb(40, 60, 90);
        let bg_b = term_cells::rgb(90, 45, 55);
        let ul_custom = term_cells::rgb(255, 190, 60);
        let row = screen.row_mut(0);

        // Band 1: cols 0..30 (includes wide CJK at cols 10..12) in bg_a, with underline on 2..14.
        for (c, cell) in row.iter_mut().enumerate().take(30) {
            cell.content = b'A' as u32;
            cell.fg = term_cells::rgb(230, 236, 244);
            cell.bg = bg_a;
            if (2..14).contains(&c) {
                cell.attrs |= attrs::UNDERLINE_SINGLE << attrs::UNDERLINE_SHIFT;
            }
        }
        row[10].content = '漢' as u32;
        row[10].width = 2;
        row[11] = term_cells::Cell {
            content: 0,
            width: 0,
            bg: 0,
            ..term_cells::Cell::BLANK
        };

        // Band 2: cols 40..70 in bg_b with custom underline color on 42..50 and strike on 45..60.
        for (c, cell) in row.iter_mut().enumerate().take(70).skip(40) {
            cell.content = b'B' as u32;
            cell.fg = term_cells::rgb(200, 240, 200);
            cell.bg = bg_b;
            if (42..50).contains(&c) {
                cell.attrs |=
                    (attrs::UNDERLINE_SINGLE << attrs::UNDERLINE_SHIFT) | attrs::UNDERLINE_COLOR;
                cell.ul = ul_custom;
            }
            if (45..60).contains(&c) {
                cell.attrs |= attrs::STRIKE;
            }
        }

        // Band 3: cols 90..120 in bg_a again (separate non-adjacent band).
        for cell in row.iter_mut().skip(90) {
            cell.content = b'C' as u32;
            cell.fg = term_cells::rgb(230, 236, 244);
            cell.bg = bg_a;
        }

        let cw = 9.0f32;
        let ch = 18.0f32;
        let mut fills = Vec::new();
        let mut lines = Vec::new();
        let mut slots = Vec::new();
        let mut cache = GlyphCacheAtlas::new(512, 512);
        let mut cached = Vec::new();

        let stats = build_terminal_row_unified(
            &mut font.atlas,
            &metrics,
            &screen,
            0,
            (cw, ch),
            None,
            None,
            &mut fills,
            &mut lines,
            &mut slots,
            Some((&mut cache, 1.0, &mut cached)),
        );

        // 90 coloured background cells collapse into exact 3 merged rects (bridging wide spacer!).
        assert_eq!(fills.len(), 3, "expected 3 merged bg bands, got {fills:?}");
        assert_eq!(fills[0].rect, [0.0, 0.0, 30.0 * cw, ch]);
        assert_eq!(fills[1].rect, [40.0 * cw, 0.0, 30.0 * cw, ch]);
        assert_eq!(fills[2].rect, [90.0 * cw, 0.0, 30.0 * cw, ch]);

        // 2 underline runs (cols 2..14 and cols 42..50) + 1 strike run (cols 45..60) = 3 lines.
        assert_eq!(lines.len(), 3, "expected 3 merged lines, got {lines:?}");
        assert_eq!(lines[0].rect[0], 2.0 * cw);
        assert_eq!(lines[0].rect[2], 12.0 * cw);
        assert_eq!(lines[1].rect[0], 42.0 * cw);
        assert_eq!(lines[1].rect[2], 8.0 * cw);
        assert_eq!(lines[2].rect[0], 45.0 * cw);
        assert_eq!(lines[2].rect[2], 15.0 * cw);

        // Fixed-grid cached_out has exact `cols` slots with blank cols zeroed.
        assert_eq!(cached.len(), 120);
        assert_eq!(stats.cached_glyphs, 89); // 90 cells minus 1 trailing wide spacer
        assert_eq!(cached[35], CellInstance::zeroed());
        assert_eq!(cached[11], CellInstance::zeroed());
        assert!(cached[0].rect[2] > 0.0 && cached[10].rect[2] == 2.0);

        // Full-row translucent selection collapses all 120 cells into 1 single fill rect.
        let sel = RowSelection {
            start_col: 0,
            end_col: 120,
            bg: term_cells::rgba(70, 130, 220, 140),
            fg: None,
        };
        let _ = build_terminal_row_unified(
            &mut font.atlas,
            &metrics,
            &screen,
            0,
            (cw, ch),
            None,
            Some(sel),
            &mut fills,
            &mut lines,
            &mut slots,
            None,
        );
        assert_eq!(
            fills.len(),
            1,
            "full-row selection must merge into 1 rect: {fills:?}"
        );
        assert_eq!(fills[0].rect, [0.0, 0.0, 120.0 * cw, ch]);
    }
}
