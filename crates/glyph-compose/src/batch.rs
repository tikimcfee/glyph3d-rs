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
use glyph_ui::{UiDrawList, UiRect, UiShadow};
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
/// `ShapeInstance::style[3]`: a soft drop shadow (`glyph_ui::UiShadow`): the rounded box fades
/// from its fill at the edge to nothing `style[0]` (the blur) px outside it.
pub const SHAPE_MODE_SHADOW: f32 = 5.0;
/// `ShapeInstance::style[3]`: a tapered world-space cursor comet trail (`CursorTrailDraw`)
/// stretching from `draw.rect` (head cursor rect) to `draw.aux.xy` (tail tip) with analytic AA.
pub const SHAPE_MODE_COMET: f32 = 6.0;
/// `ShapeInstance::style[3]`: a border-only luminous empty-slot perimeter glow with smooth
/// vertical gradient falloff and zero interior fill.
pub const SHAPE_MODE_EMPTY_GLOW: f32 = 7.0;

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

/// `CellInstance::kind`: one cached monochrome glyph tile from the coverage atlas.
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
    /// [`SHAPE_MODE_HAZARD`] caution-stripe warning overlay, [`SHAPE_MODE_HARD_RECT`] hard rect,
    /// [`SHAPE_MODE_SHADOW`] soft shadow with its blur in place of the border width).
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

    /// Convert a `glyph-ui` drop shadow, offset by `(dx, dy)` and lifted by `z_base`
    /// ([`SHAPE_MODE_SHADOW`]: the blur rides in `style[0]`, no border).
    #[must_use]
    pub fn from_shadow(s: &UiShadow, dx: f32, dy: f32, z_base: f32) -> Self {
        let [x, y, w, h] = s.rect;
        Self {
            rect: [x + dx, y + dy, w, h],
            fill: s.color,
            border: [0.0; 4],
            style: [
                s.blur.max(0.0),
                s.radius.max(0.0),
                z_base + s.z * z::UI_SCALE,
                SHAPE_MODE_SHADOW,
            ],
            corners: 0,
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
    /// [`KIND_GLYPH`] (cached coverage glyph tile).
    pub kind: u32,
    /// Local z bias.
    pub z: f32,
}

impl CellInstance {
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

/// Append a `glyph-ui` list's rects and drop shadows (offset by `(dx, dy)`) to `out`, in the
/// one draw the rects take.
///
/// Each shadow goes in just before the first rect whose `z` is at least its own: after what is
/// under its card (a scrim), so it darkens that, and before the card, so the card's anti-aliased
/// edge blends over the shadow rather than the shadow being depth-tested away under it. HUD
/// shapes write depth, so this order is what makes both hold.
pub fn push_ui_rects(
    list: &UiDrawList,
    dx: f32,
    dy: f32,
    z_base: f32,
    out: &mut Vec<ShapeInstance>,
) {
    out.reserve(list.rects.len() + list.shadows.len());
    let mut shadows = list.shadows.iter().peekable();
    for r in &list.rects {
        while let Some(s) = shadows.next_if(|s| s.z <= r.z) {
            out.push(ShapeInstance::from_shadow(s, dx, dy, z_base));
        }
        out.push(ShapeInstance::from_ui(r, dx, dy, z_base));
    }
    out.extend(shadows.map(|s| ShapeInstance::from_shadow(s, dx, dy, z_base)));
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

    let mut last_style_idx = 0u16;
    let mut style = screen.style(0);

    for (col, cell) in cells.iter().enumerate() {
        if cell.style != last_style_idx {
            last_style_idx = cell.style;
            style = screen.style(last_style_idx);
        }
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
        } else if style.bg >> 24 != 0 && style.bg != default_bg_opaque {
            if !(cell.width == 0 && fill_end > col && fill_color == style.bg) {
                if fill_end == col && fill_color == style.bg {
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
                    fill_color = style.bg;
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
            sel_fg.unwrap_or(style.fg)
        } else {
            style.fg
        };
        let cell_attrs = style.attrs;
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
                    style.ul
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

/// Map optional `glyph-ui` [`TextStyle`] to the corresponding [`glyph_font::Face`] variant
/// (`None` maps bit-identically to [`glyph_font::Face::Regular`]).
#[inline]
#[must_use]
pub(crate) fn face_for_ui_style(style: Option<glyph_ui::TextStyle>) -> glyph_font::Face {
    let Some(style) = style else {
        return glyph_font::Face::Regular;
    };
    let bold = style.weight.as_u16() >= 600;
    match (bold, style.italic) {
        (false, false) => glyph_font::Face::Regular,
        (true, false) => glyph_font::Face::Bold,
        (false, true) => glyph_font::Face::Italic,
        (true, true) => glyph_font::Face::BoldItalic,
    }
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
        glyph_font::Face::Regular,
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
/// allocation per text run and resolving glyphs in `face` (`Regular`, `Bold`, `Italic`, `BoldItalic`).
#[expect(
    clippy::too_many_arguments,
    reason = "a text run's full placement, font face, item lane, optional cache partition, and reusable glyph scratch"
)]
pub(crate) fn push_text_unified_with_scratch(
    atlas: &mut FontAtlas,
    metrics: &StageFontMetrics,
    face: glyph_font::Face,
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
    let _ = atlas.resolve_text_into(metrics.family, face, text, glyphs_scratch);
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
    /// [`glyph_gpu::SharedGlyphAtlas`].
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

    /// Advance of one monospace column at `font_px` line height.
    #[must_use]
    pub fn advance(&self, font_px: f32) -> f32 {
        font_px * self.aspect
    }

    /// Width in px of `text` at `font_px` using grapheme-cluster display columns (matching
    /// [`push_text_unified`] and terminal wide/ZWJ/VS16/combining width rules).
    #[must_use]
    pub fn measure(&self, text: &str, font_px: f32) -> f32 {
        text_display_cols(text) as f32 * self.advance(font_px)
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
    fn shadow_shape_carries_blur_radius_and_mode_5() {
        let sh = UiShadow {
            rect: [4.0, 10.0, 200.0, 120.0],
            color: [0.0, 0.0, 0.0, 0.44],
            radius: 9.0,
            blur: 24.0,
            z: 0.04,
        };
        let s = ShapeInstance::from_shadow(&sh, 100.0, 50.0, 2.0);
        assert_eq!(s.rect, [104.0, 60.0, 200.0, 120.0]);
        assert_eq!(s.fill, [0.0, 0.0, 0.0, 0.44]);
        assert_eq!(s.border, [0.0; 4]);
        assert_eq!(s.style[0], 24.0);
        assert_eq!(s.style[1], 9.0);
        assert!((s.style[2] - (2.0 + 0.04 * z::UI_SCALE)).abs() < 1e-6);
        assert_eq!(s.style[3], SHAPE_MODE_SHADOW);
        assert_eq!(s.corners, 0);
        // A negative blur or radius never widens or inverts the quad.
        let neg = ShapeInstance::from_shadow(
            &UiShadow {
                blur: -8.0,
                radius: -2.0,
                ..sh
            },
            0.0,
            0.0,
            0.0,
        );
        assert_eq!((neg.style[0], neg.style[1]), (0.0, 0.0));
    }

    #[test]
    fn the_shader_and_the_batch_agree_on_every_shape_mode() {
        let src = crate::shaders::STAGE_SHAPES_WGSL;
        for (name, mode) in [
            ("MODE_GRID", SHAPE_MODE_GRID),
            ("MODE_HAZARD", SHAPE_MODE_HAZARD),
            ("MODE_HARD_RECT", SHAPE_MODE_HARD_RECT),
            ("MODE_SHADOW", SHAPE_MODE_SHADOW),
            ("MODE_COMET", SHAPE_MODE_COMET),
            ("MODE_EMPTY_GLOW", SHAPE_MODE_EMPTY_GLOW),
        ] {
            let decl = format!("const {name}: f32 = {mode:.1};");
            assert!(src.contains(&decl), "stage_shapes.wgsl lacks `{decl}`");
        }
    }

    #[test]
    fn a_shadow_is_drawn_over_the_scrim_and_under_its_card_in_one_list() {
        let rect = |z: f32, fill: f32| UiRect {
            rect: [0.0, 0.0, 10.0, 10.0],
            fill: [fill; 4],
            border: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            corners: 0,
            z,
        };
        let mut list = UiDrawList::new(100.0, 100.0);
        // Scrim, card, a row on the card.
        list.rects = vec![rect(0.0, 0.1), rect(0.10, 0.2), rect(0.16, 0.3)];
        list.push_shadow(
            [0.0, 6.0, 10.0, 10.0],
            [0.0, 0.0, 0.0, 0.44],
            2.0,
            24.0,
            0.04,
        );
        // A second card's shadow at its card's own depth goes before that card too.
        list.rects.push(rect(0.5, 0.4));
        list.push_shadow(
            [20.0, 20.0, 10.0, 10.0],
            [0.0, 0.0, 0.0, 0.4],
            2.0,
            18.0,
            0.5,
        );
        let mut out = Vec::new();
        push_ui_rects(&list, 0.0, 0.0, 0.0, &mut out);
        let modes: Vec<f32> = out.iter().map(|s| s.style[3]).collect();
        let fills: Vec<f32> = out.iter().map(|s| s.fill[0]).collect();
        assert_eq!(
            modes,
            [0.0, SHAPE_MODE_SHADOW, 0.0, 0.0, SHAPE_MODE_SHADOW, 0.0]
        );
        assert_eq!(fills, [0.1, 0.0, 0.2, 0.3, 0.0, 0.4]);

        // With nothing above it, a shadow still lands, at the end.
        let mut lone = UiDrawList::new(10.0, 10.0);
        lone.rects.push(rect(0.0, 0.1));
        lone.push_shadow([0.0, 0.0, 5.0, 5.0], [0.0, 0.0, 0.0, 0.5], 1.0, 4.0, 0.2);
        let mut out = Vec::new();
        push_ui_rects(&lone, 0.0, 0.0, 0.0, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].style[3], SHAPE_MODE_SHADOW);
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
    fn terminal_row_unified_insets_outlines_and_keeps_sprites_full_cell() {
        let dir = crate::fonts::find_bundled_fonts_dir().expect("bundled fonts");
        let mut font = crate::fonts::load_stage_font(Some(&dir)).expect("load stage font");
        let metrics = font.metrics();
        let mut screen = Screen::new(4, 1);
        screen.row_mut(0)[0].content = 'H' as u32;
        screen.row_mut(0)[1].content = '│' as u32;
        screen.row_mut(0)[2].content = '█' as u32;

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
            (9.0, 20.0),
            None,
            None,
            &mut fills,
            &mut lines,
            &mut slots,
            Some((&mut cache, 1.0, &mut cached)),
        );
        assert_eq!(stats.cached_glyphs, 3, "H + box-drawing │ + block █");
        assert_eq!(stats.field_slots, 0, "all 3 fit in CachedAtlas");
        assert_eq!(cached[0].kind, KIND_GLYPH);
        assert_eq!(cached[1].kind, KIND_GLYPH);
        assert_eq!(cached[2].kind, KIND_GLYPH);

        // Outline glyph 'H' fits naturally inside the 20px cell with symmetric breathing room.
        let h_rect = cached[0].rect;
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
        assert_eq!(cached[1].rect, [1.0, 0.0, 1.0, 1.0]);
        assert_eq!(cached[2].rect, [2.0, 0.0, 1.0, 1.0]);

        // Analytic mode emits all 3 glyphs into fixed-grid DerivedSlots.
        let analytic = build_terminal_row_unified(
            &mut font.atlas,
            &metrics,
            &screen,
            0,
            (9.0, 20.0),
            None,
            None,
            &mut fills,
            &mut lines,
            &mut slots,
            None,
        );
        assert_eq!(analytic.field_slots, 3);
        assert_ne!(slots[0].glyph_id(), BLANK_SLOT);
        assert_ne!(slots[1].glyph_id(), BLANK_SLOT);
        assert_ne!(slots[2].glyph_id(), BLANK_SLOT);
        assert_eq!(slots[3].glyph_id(), BLANK_SLOT);
    }

    #[test]
    fn push_text_unified_and_measure_support_emoji_zwj_cjk_and_cache_overflow() {
        let dir = crate::fonts::find_bundled_fonts_dir().expect("bundled fonts");
        let mut font = crate::fonts::load_stage_font(Some(&dir)).expect("load stage font");
        let metrics = font.metrics();
        assert!(font.emoji_source().is_some(), "bundled emoji sheet wired");

        // Cluster-aware measure + push_text_unified: "A"(1) + "🔥"(2) + "漢"(2) + "👨‍👩‍👧"(2) + "👍🏽"(2) = 9 cols.
        let sample = "A🔥漢👨\u{200D}👩\u{200D}👧👍🏽";
        let font_px = 20.0;
        let adv = font.advance(font_px);
        assert_eq!(glyph_font::text_display_cols(sample), 9);
        assert!((font.measure(sample, font_px) - 9.0 * adv).abs() < 1e-3);

        // Analytic mode: all 5 clusters emit non-overlapping DerivedSlots with exact column spans.
        let mut slots = Vec::new();
        let n = push_text_unified(
            &mut font.atlas,
            &metrics,
            sample,
            10.0,
            30.0,
            font_px,
            [1.0; 4],
            None,
            0.5,
            7,
            &mut slots,
            None,
        );
        assert_eq!(n, 5, "five clusters emit five glyph slots: {slots:?}");
        assert_eq!(slots.len(), 5);
        assert!(!font.atlas.is_bitmap_slot(slots[0].glyph_id()), "A outline");
        assert!(font.atlas.is_bitmap_slot(slots[1].glyph_id()), "🔥 bitmap");
        assert!(
            !font.atlas.is_bitmap_slot(slots[2].glyph_id()),
            "漢 outline"
        );
        assert!(font.atlas.is_bitmap_slot(slots[3].glyph_id()), "👨‍👩‍👧 bitmap");
        assert!(font.atlas.is_bitmap_slot(slots[4].glyph_id()), "👍🏽 bitmap");
        assert_eq!(
            slots.iter().map(DerivedSlot::span_cols).collect::<Vec<_>>(),
            vec![1, 2, 2, 2, 2]
        );
        for pair in slots.windows(2) {
            let right = pair[0].x + pair[0].span_cols() as f32 * adv;
            assert!(
                right <= pair[1].x + 1e-3,
                "adjacent glyphs overlapped: {:?} vs {:?}",
                pair[0],
                pair[1]
            );
        }

        // CachedAtlas mode: monochrome outlines ("A", "漢") land in `cached_out`, while
        // colour-emoji bitmaps ("🔥", "👨‍👩‍👧", "👍🏽") route into `slots` overflow.
        slots.clear();
        let mut cache = GlyphCacheAtlas::new(512, 512);
        let mut cached_out = Vec::new();
        let n_cached = push_text_unified(
            &mut font.atlas,
            &metrics,
            sample,
            10.0,
            30.0,
            font_px,
            [1.0; 4],
            None,
            0.5,
            7,
            &mut slots,
            Some((&mut cache, 1.0, &mut cached_out)),
        );
        assert_eq!(n_cached, 5);
        assert_eq!(cached_out.len(), 2, "A and 漢 cached as monochrome tiles");
        assert_eq!(
            slots.len(),
            3,
            "3 colour-emoji clusters route to field overflow"
        );
        assert!(slots
            .iter()
            .all(|s| font.atlas.is_bitmap_slot(s.glyph_id())));
    }

    #[test]
    fn terminal_row_unified_routes_wide_emoji_to_field_overflow() {
        let dir = crate::fonts::find_bundled_fonts_dir().expect("bundled fonts");
        let mut font = crate::fonts::load_stage_font(Some(&dir)).expect("load stage font");
        let metrics = font.metrics();
        assert!(font.emoji_source().is_some(), "bundled emoji sheet wired");

        let mut screen = Screen::new(6, 1);
        let white = screen.push_resolved_style(term_cells::rgb(255, 255, 255), 0, 0, 0);
        screen.row_mut(0)[0].content = 'A' as u32;
        screen.row_mut(0)[1] = term_cells::Cell {
            content: '🔥' as u32,
            width: 2,
            style: white,
            ..term_cells::Cell::BLANK
        };
        screen.row_mut(0)[2] = term_cells::Cell {
            content: 0,
            width: 0,
            style: white,
            ..term_cells::Cell::BLANK
        };

        let cell = (12.0f32, 22.0f32);
        let mut fills = Vec::new();
        let mut lines = Vec::new();
        let mut slots = Vec::new();
        let mut cache = GlyphCacheAtlas::new(512, 512);
        let mut cached = Vec::new();

        // CachedAtlas mode: outline 'A' caches in `cached[0]`, wide bitmap '🔥' routes to `slots[1]`.
        let stats = build_terminal_row_unified(
            &mut font.atlas,
            &metrics,
            &screen,
            0,
            cell,
            None,
            None,
            &mut fills,
            &mut lines,
            &mut slots,
            Some((&mut cache, 1.0, &mut cached)),
        );
        assert_eq!(stats.cached_glyphs, 1);
        assert_eq!(stats.field_slots, 1);
        assert_eq!(cached[0].kind, KIND_GLYPH);
        assert_eq!(cached[1], CellInstance::zeroed());
        assert_eq!(slots[0].glyph_id(), BLANK_SLOT);
        assert!(font.atlas.is_bitmap_slot(slots[1].glyph_id()));
        assert_eq!(slots[1].span_cols(), 2);
        assert!((slots[1].x - cell.0).abs() < 1e-4);

        // Analytic mode: both 'A' and '🔥' emit DerivedSlots with exact column spans.
        let analytic = build_terminal_row_unified(
            &mut font.atlas,
            &metrics,
            &screen,
            0,
            cell,
            None,
            None,
            &mut fills,
            &mut lines,
            &mut slots,
            None,
        );
        assert_eq!(analytic.field_slots, 2);
        assert_eq!(slots[0].span_cols(), 1);
        assert_eq!(slots[1].span_cols(), 2);
        assert!(font.atlas.is_bitmap_slot(slots[1].glyph_id()));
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
        let fg_a = term_cells::rgb(230, 236, 244);
        let fg_b = term_cells::rgb(200, 240, 200);
        let ul_single = attrs::UNDERLINE_SINGLE << attrs::UNDERLINE_SHIFT;
        let style_a = screen.push_resolved_style(fg_a, bg_a, 0, 0);
        let style_a_ul = screen.push_resolved_style(fg_a, bg_a, 0, ul_single);
        let style_b = screen.push_resolved_style(fg_b, bg_b, 0, 0);
        let style_b_ul =
            screen.push_resolved_style(fg_b, bg_b, ul_custom, ul_single | attrs::UNDERLINE_COLOR);
        let style_b_ul_st = screen.push_resolved_style(
            fg_b,
            bg_b,
            ul_custom,
            ul_single | attrs::UNDERLINE_COLOR | attrs::STRIKE,
        );
        let style_b_st = screen.push_resolved_style(fg_b, bg_b, 0, attrs::STRIKE);
        let row = screen.row_mut(0);

        // Band 1: cols 0..30 (includes wide CJK at cols 10..12) in bg_a, with underline on 2..14.
        for (c, cell) in row.iter_mut().enumerate().take(30) {
            cell.content = b'A' as u32;
            cell.style = if (2..14).contains(&c) {
                style_a_ul
            } else {
                style_a
            };
        }
        row[10].content = '漢' as u32;
        row[10].width = 2;
        row[11] = term_cells::Cell {
            content: 0,
            width: 0,
            style: 0,
            ..term_cells::Cell::BLANK
        };

        // Band 2: cols 40..70 in bg_b with custom underline color on 42..50 and strike on 45..60.
        for (c, cell) in row.iter_mut().enumerate().take(70).skip(40) {
            cell.content = b'B' as u32;
            cell.style = match ((42..50).contains(&c), (45..60).contains(&c)) {
                (true, true) => style_b_ul_st,
                (true, false) => style_b_ul,
                (false, true) => style_b_st,
                (false, false) => style_b,
            };
        }

        // Band 3: cols 90..120 in bg_a again (separate non-adjacent band).
        for cell in row.iter_mut().skip(90) {
            cell.content = b'C' as u32;
            cell.style = style_a;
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

    #[test]
    fn build_terminal_row_unified_handles_style_dim_conceal_cursor_inversion_and_wide_tail_style() {
        let dir = crate::fonts::find_bundled_fonts_dir().expect("bundled fonts");
        let mut font = crate::fonts::load_stage_font(Some(&dir)).expect("load stage font");
        let metrics = StageFontMetrics::from_atlas(&font.atlas, font.family, None);

        let mut screen = Screen::new(8, 1);
        let default_bg = term_cells::rgb(12, 16, 22);
        screen.default_bg = default_bg;
        let fg = term_cells::rgb(200, 220, 240);
        let bg = term_cells::rgb(40, 80, 120);
        let st_plain = screen.push_resolved_style(fg, bg, 0, 0);
        let st_dim = screen.push_resolved_style(fg, bg, 0, attrs::DIM);
        let st_conceal = screen.push_resolved_style(fg, bg, 0, attrs::CONCEAL);

        {
            let row = screen.row_mut(0);
            row[0] = term_cells::Cell {
                content: 'A' as u32,
                style: st_plain,
                width: 1,
                _pad: 0,
            };
            row[1] = term_cells::Cell {
                content: 'B' as u32,
                style: st_dim,
                width: 1,
                _pad: 0,
            };
            row[2] = term_cells::Cell {
                content: 'C' as u32,
                style: st_conceal,
                width: 1,
                _pad: 0,
            };
            // Wide head + tail carrying the same style index merge smoothly into the single fill band.
            row[3] = term_cells::Cell {
                content: '漢' as u32,
                style: st_plain,
                width: 2,
                _pad: 0,
            };
            row[4] = term_cells::Cell {
                content: 0,
                style: st_plain,
                width: 0,
                _pad: 0,
            };
            row[5] = term_cells::Cell {
                content: 'D' as u32,
                style: st_plain,
                width: 1,
                _pad: 0,
            };
        }

        let mut fills = Vec::new();
        let mut lines = Vec::new();
        let mut slots = Vec::new();
        let stats = build_terminal_row_unified(
            &mut font.atlas,
            &metrics,
            &screen,
            0,
            (10.0, 20.0),
            Some(0),
            None,
            &mut fills,
            &mut lines,
            &mut slots,
            None,
        );

        // Cols 0..6 all share `bg` across plain, dim, conceal, wide head+tail, and trailing cell -> 1 fill rect.
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].rect, [0.0, 0.0, 60.0, 20.0]);
        // Concealed col 2 emits no glyph slot -> 4 visible glyphs (cols 0, 1, 3, 5).
        assert_eq!(stats.field_slots, 4);
        assert_eq!(slots[2].glyph_id(), BLANK_SLOT);
        // Col 0 under solid block cursor has inverted fg == default_bg_opaque.
        assert_eq!(slots[0].color, default_bg | 0xFF00_0000);
        // Col 1 with DIM has halved alpha (255 / 2 = 127).
        assert_eq!(slots[1].color, term_cells::rgba(200, 220, 240, 127));
        // Col 3 & col 5 have full un-inverted fg.
        assert_eq!(slots[3].color, fg);
        assert_eq!(slots[5].color, fg);

        // With `block_cursor_col == None` (e.g. BlockHollow), col 0 keeps its normal fg.
        let _ = build_terminal_row_unified(
            &mut font.atlas,
            &metrics,
            &screen,
            0,
            (10.0, 20.0),
            None,
            None,
            &mut fills,
            &mut lines,
            &mut slots,
            None,
        );
        assert_eq!(slots[0].color, fg);
    }

    #[test]
    fn ui_text_style_maps_to_distinct_bold_and_italic_font_faces() {
        use glyph_font::Face;
        use glyph_ui::{FontWeight, TextStyle};

        assert_eq!(face_for_ui_style(None), Face::Regular);
        assert_eq!(
            face_for_ui_style(Some(TextStyle::monospace(14.0))),
            Face::Regular
        );
        assert_eq!(
            face_for_ui_style(Some(
                TextStyle::monospace(14.0).with_weight(FontWeight::Bold)
            )),
            Face::Bold
        );
        assert_eq!(
            face_for_ui_style(Some(TextStyle::monospace(14.0).with_italic(true))),
            Face::Italic
        );
        assert_eq!(
            face_for_ui_style(Some(
                TextStyle::monospace(14.0)
                    .with_weight(FontWeight::SemiBold)
                    .with_italic(true)
            )),
            Face::BoldItalic
        );

        let dir = crate::fonts::find_bundled_fonts_dir().expect("bundled fonts");
        let mut font = crate::fonts::load_stage_font(Some(&dir)).expect("load stage font");
        let metrics = font.metrics();
        let mut scratch = Vec::new();
        let mut resolve_ids = |face: Face| -> Vec<u32> {
            let mut slots = Vec::new();
            let n = push_text_unified_with_scratch(
                &mut font.atlas,
                &metrics,
                face,
                "Ag",
                0.0,
                0.0,
                16.0,
                [1.0; 4],
                None,
                0.5,
                1,
                &mut slots,
                None,
                &mut scratch,
            );
            assert_eq!(n, 2);
            slots.iter().map(DerivedSlot::glyph_id).collect()
        };
        let reg = resolve_ids(Face::Regular);
        let bold = resolve_ids(Face::Bold);
        let italic = resolve_ids(Face::Italic);
        let bold_italic = resolve_ids(Face::BoldItalic);
        assert_ne!(reg, bold, "Bold face must resolve distinct glyph slots");
        assert_ne!(reg, italic, "Italic face must resolve distinct glyph slots");
        assert_ne!(
            bold, italic,
            "Bold and Italic must resolve distinct glyph slots"
        );
        assert_ne!(
            bold, bold_italic,
            "BoldItalic must resolve distinct glyph slots from Bold"
        );
    }
}
