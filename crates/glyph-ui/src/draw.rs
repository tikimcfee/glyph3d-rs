//! Pure GPU-ready UI draw IR consumed by `glyph-compose`.

use serde::{Deserialize, Serialize};

use std::borrow::Cow;

use crate::display_width::{display_width, truncate_with_ellipsis};
use crate::layout::clean_non_neg;
use crate::text_measure::TextStyle;
use crate::theme::{Color, ThemeTokens, DEFAULT_UI_CHAR_ASPECT};

/// Instanced rounded/bordered rectangle emitted by `glyph-ui`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiRect {
    /// `[x, y, width, height]` in surface-local logical pixels (top-left origin, +Y down).
    pub rect: [f32; 4],
    /// sRGB RGBA fill color (`0..1`).
    pub fill: [f32; 4],
    /// sRGB RGBA border color (`0..1`).
    pub border: [f32; 4],
    pub border_width: f32,
    pub radius: f32,
    /// Corner mask: `0` = all four; bits `1=BL, 2=BR, 4=TR, 8=TL`.
    pub corners: u32,
    /// Local sub-layer depth bias (`larger = nearer`).
    pub z: f32,
}

/// Soft drop shadow under a floating card, drawn by `glyph-compose`'s shape shader in its
/// shadow mode: the rounded box `rect` (corner `radius`) fades from `color` at its edge to
/// nothing `blur` px outside it.
///
/// A shadow paints before the first rect of its list whose `z` is at least its own, so it lies
/// over what is under the card (a scrim) and under the card itself.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiShadow {
    /// `[x, y, width, height]` of the shadow's box (usually the card, a few px lower).
    pub rect: [f32; 4],
    /// sRGB RGBA colour at the box's edge (`0..1`).
    pub color: [f32; 4],
    pub radius: f32,
    /// How far outside `rect` the shadow fades to nothing, in logical px.
    pub blur: f32,
    /// Local sub-layer depth bias (`larger = nearer`), as [`UiRect::z`].
    pub z: f32,
}

/// Strictly paint-only per-run GPU text parameters (`TextFxCapability`).
///
/// Never alters glyph advances, line wrapping, or caret positions. `None` on standard runs omits
/// the field on the wire for zero runtime cost and 100% output neutrality.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UiTextFx {
    /// Per-run Slug coverage dilation in logical px (`-0.5..=1.5`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dilate_px: Option<f32>,
    /// Per-run AA reconstruction filter scale (`0.8..=2.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub softness: Option<f32>,
    /// Per-run perceptual coverage gamma (`0.5..=2.5`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gamma: Option<f32>,
    /// Paint-only sub-pixel offset `[dx, dy]` in logical px (`-16.0..=16.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_px: Option<[f32; 2]>,
}

/// Opt-in Tier-2 host-local scroll physics metadata attached to a [`UiClipRegion`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ScrollViewportMeta {
    /// Surface-local identifier for this scrollable viewport.
    pub scroll_id: u32,
    /// Producer's committed scroll offset `[x, y]` already baked into `rects`/`texts`.
    pub committed_offset: [f32; 2],
    /// Full virtual content extent `[w, h]` in logical px.
    pub content_size: [f32; 2],
    /// Extra logical px pre-rendered above/below the clip viewport for local host translation.
    pub prebuffer_px: [f32; 2],
    /// Allowed scroll axes bitmask (`1 = X`, `2 = Y`).
    pub axes: u8,
}

/// Surface-local custom shader handle (`1..=65_535`; `0` reserved).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ShaderId(pub u32);

/// Blend mode for a sandboxed custom fragment shader pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomBlendMode {
    /// Premultiplied alpha (`One / OneMinusSrcAlpha`), matching `stage_shapes.wgsl`.
    #[default]
    PremulAlpha,
    /// Additive glow (`One / One`), always drawn with depth-write disabled.
    Additive,
}

/// Ordering of a [`UiCustomPass`] relative to text rendering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomPassOrder {
    /// Drawn after `UiRect`s and before `UiText` (e.g. background effects, block cursors).
    #[default]
    BeforeText,
    /// Drawn after `UiText` with depth-write disabled so translucent/additive effects blend cleanly.
    AfterText,
}

/// Sandboxed WGSL fragment shader definition registered via `SurfaceAction::RegisterShader`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomShaderDef {
    pub id: ShaderId,
    /// Straight-line WGSL snippet (`<= 16 KiB`) defining ONLY pure helper functions and
    /// `eval_custom(uv, local_px, size_px, u) -> vec4<f32>`. Loops are forbidden.
    pub wgsl_body: String,
    #[serde(default)]
    pub blend: CustomBlendMode,
}

/// One sandboxed custom fragment shader invocation inside [`UiDrawList::custom_passes`] or
/// [`UiClipRegion::custom_passes`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiCustomPass {
    pub shader_id: ShaderId,
    /// Bounding quad `[x, y, width, height]` in surface-local logical px.
    pub rect: [f32; 4],
    /// Local sub-layer depth bias (`-4000.0..=4000.0`, same space as [`UiRect::z`]).
    pub z: f32,
    #[serde(default)]
    pub order: CustomPassOrder,
    /// Fixed 64-byte uniform payload (`4 x vec4<f32>`), all finite floats.
    pub params: [[f32; 4]; 4],
    /// Declarative SDF fallback (`0..=4` [`UiRect`]s) rendered automatically when custom shaders
    /// are unsupported, compiling off-frame, or invalidated.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_rects: Vec<UiRect>,
}

#[inline]
fn is_false(v: &bool) -> bool {
    !*v
}

/// Text run emitted by `glyph-ui` (rendered via `glyph-compose`'s Slug font pipeline).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UiText {
    /// Top-left anchor `[x, y]` in surface-local logical pixels.
    pub pos: [f32; 2],
    pub text: String,
    pub color: [f32; 4],
    pub font_px: f32,
    pub max_width: Option<f32>,
    pub z: f32,
    /// Layout-affecting typography (`None` == upright regular monospace at [`Self::font_px`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<TextStyle>,
    /// When `true` and [`Self::max_width`] is `Some(w)`, host truncates on a grapheme boundary
    /// with a trailing `…` instead of silently dropping overflow glyphs.
    #[serde(default, skip_serializing_if = "is_false")]
    pub ellipsize: bool,
    /// Strictly paint-only GPU text parameters (never alters glyph advances or wrapping).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fx: Option<UiTextFx>,
}

impl UiText {
    /// Construct a plain upright monospace [`UiText`] run with default optional fields.
    #[inline]
    #[must_use]
    pub fn plain(
        pos: [f32; 2],
        text: impl Into<String>,
        color: [f32; 4],
        font_px: f32,
        max_width: Option<f32>,
        z: f32,
    ) -> Self {
        Self {
            pos,
            text: text.into(),
            color,
            font_px,
            max_width,
            z,
            style: None,
            ellipsize: false,
            fx: None,
        }
    }

    /// Return the [`TextStyle`] represented by this text run (`self.style` when set, otherwise
    /// upright regular monospace at [`Self::font_px`]).
    #[inline]
    #[must_use]
    pub const fn text_style(&self) -> TextStyle {
        match self.style {
            Some(style) => style,
            None => TextStyle::monospace(self.font_px),
        }
    }
}

/// Named hit region inside a UI surface (buttons, tabs, minimap workspaces, palette items).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiHitBox {
    pub id: String,
    pub rect: [f32; 4],
}

/// Axis-aligned GPU-clipped sub-region inside a [`UiDrawList`] for pixel-smooth scrolling.
///
/// Shapes in `rects` and text runs in `texts` are rendered in surface-local logical coordinates
/// and hardware-clipped by the compositor's fragment shader strictly to `rect`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UiClipRegion {
    /// Clip viewport `[x, y, width, height]` in surface-local logical pixels (top-left origin, +Y down).
    pub rect: [f32; 4],
    #[serde(default)]
    pub rects: Vec<UiRect>,
    #[serde(default)]
    pub texts: Vec<UiText>,
    /// Opt-in Tier-2 host-local scroll physics metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll_meta: Option<ScrollViewportMeta>,
    /// Optional sandboxed custom fragment shader passes clipped to [`Self::rect`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_passes: Vec<UiCustomPass>,
}

/// Complete retained/emitted draw list for one `glyph-ui` surface.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UiDrawList {
    pub size: (f32, f32),
    pub rects: Vec<UiRect>,
    pub texts: Vec<UiText>,
    pub hit_boxes: Vec<UiHitBox>,
    /// Optional GPU-clipped scroll viewports drawn atop unclipped `rects`/`texts`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clips: Vec<UiClipRegion>,
    /// Soft drop shadows under floating cards, in `z` order (see [`UiShadow`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shadows: Vec<UiShadow>,
    /// Optional sandboxed custom fragment shader passes drawn on this surface.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_passes: Vec<UiCustomPass>,
}

impl UiDrawList {
    #[must_use]
    pub fn new(width: f32, height: f32) -> Self {
        Self {
            size: (width, height),
            rects: Vec::new(),
            texts: Vec::new(),
            hit_boxes: Vec::new(),
            clips: Vec::new(),
            shadows: Vec::new(),
            custom_passes: Vec::new(),
        }
    }

    /// Construct a draw list with pre-reserved backing capacities to avoid per-frame geometric
    /// `Vec` reallocations in hot chrome and dock builders.
    #[must_use]
    pub fn with_capacity(
        width: f32,
        height: f32,
        rects: usize,
        texts: usize,
        hit_boxes: usize,
    ) -> Self {
        Self {
            size: (width, height),
            rects: Vec::with_capacity(rects),
            texts: Vec::with_capacity(texts),
            hit_boxes: Vec::with_capacity(hit_boxes),
            clips: Vec::new(),
            shadows: Vec::new(),
            custom_passes: Vec::new(),
        }
    }

    /// Add a soft drop shadow: the rounded box `rect` fading from `color` to nothing `blur` px
    /// outside it. Non-finite or empty input, or a transparent colour, adds nothing.
    pub fn push_shadow(&mut self, rect: [f32; 4], color: [f32; 4], radius: f32, blur: f32, z: f32) {
        let color = clean_color(color);
        if rect.iter().any(|v| !v.is_finite())
            || rect[2] <= 0.0
            || rect[3] <= 0.0
            || color[3] <= 0.0
            || !z.is_finite()
        {
            return;
        }
        self.shadows.push(UiShadow {
            rect,
            color,
            radius: clean_non_neg(radius).min(rect[2] * 0.5).min(rect[3] * 0.5),
            blur: clean_non_neg(blur),
            z,
        });
    }

    /// Return the topmost hit box id containing surface-local `(x, y)`.
    #[must_use]
    pub fn hit_test(&self, x: f32, y: f32) -> Option<&str> {
        self.hit_boxes.iter().rev().find_map(|hb| {
            let [rx, ry, rw, rh] = hb.rect;
            (x >= rx && x <= rx + rw && y >= ry && y <= ry + rh).then_some(hb.id.as_str())
        })
    }

    /// Intersect `rect` with `clip` (and surface bounds) before pushing a hit box.
    ///
    /// Keeps scrolled items outside their visible clip viewport from intercepting clicks on
    /// headers, footers, or surrounding chrome.
    pub fn push_clipped_hit_box(&mut self, id: impl Into<String>, rect: [f32; 4], clip: [f32; 4]) {
        if let Some(inter) = intersect_rects(rect, clip) {
            if let Some(bounded) = clip_to_bounds(inter, self.size) {
                self.hit_boxes.push(UiHitBox {
                    id: id.into(),
                    rect: bounded,
                });
            }
        }
    }
}

/// Intersection of two axis-aligned `[x, y, width, height]` rectangles; `None` if empty or invalid.
#[must_use]
pub fn intersect_rects(a: [f32; 4], b: [f32; 4]) -> Option<[f32; 4]> {
    if a.iter().any(|v| !v.is_finite()) || b.iter().any(|v| !v.is_finite()) {
        return None;
    }
    if a[2] <= 0.0 || a[3] <= 0.0 || b[2] <= 0.0 || b[3] <= 0.0 {
        return None;
    }
    let x0 = a[0].max(b[0]);
    let y0 = a[1].max(b[1]);
    let x1 = (a[0] + a[2]).min(b[0] + b[2]);
    let y1 = (a[1] + a[3]).min(b[1] + b[3]);
    let w = x1 - x0;
    let h = y1 - y0;
    (w > 0.0 && h > 0.0 && x0.is_finite() && y0.is_finite() && w.is_finite() && h.is_finite())
        .then_some([x0, y0, w, h])
}

/// Whether point `(x, y)` lies inside `[r[0]..=r[0]+r[2]] × [r[1]..=r[1]+r[3]]`.
///
/// Returns `false` for non-finite coordinates or non-positive width/height.
#[inline]
#[must_use]
pub fn rect_contains_pt(r: [f32; 4], x: f32, y: f32) -> bool {
    r[2] > 0.0
        && r[3] > 0.0
        && x.is_finite()
        && y.is_finite()
        && r[0].is_finite()
        && r[1].is_finite()
        && r[2].is_finite()
        && r[3].is_finite()
        && x >= r[0]
        && x <= r[0] + r[2]
        && y >= r[1]
        && y <= r[1] + r[3]
}

// Geometry helpers shared by the builders (chrome, dock, settings, templates).

/// Width of `cols` display columns at `font_px` in a font that advances `char_aspect` em a
/// column.
#[inline]
pub(crate) fn cols_width(cols: usize, font_px: f32, char_aspect: f32) -> f32 {
    cols as f32 * clean_non_neg(font_px) * char_aspect
}

/// Width of `text` at `font_px`, measured in Unicode display columns of `char_aspect` em.
#[inline]
pub(crate) fn text_width(text: &str, font_px: f32, char_aspect: f32) -> f32 {
    cols_width(display_width(text), font_px, char_aspect)
}

/// `text` as it fits `max_width` at `font_px`: whole when it does, else cut on a grapheme
/// boundary to the whole columns that fit, the last of them an ellipsis (and no space before
/// it). The one fit for text a builder does not control: a title, a cwd, a label.
#[must_use]
pub(crate) fn fit_text(text: &str, max_width: f32, font_px: f32, char_aspect: f32) -> Cow<'_, str> {
    let advance = cols_width(1, font_px, char_aspect);
    if advance <= 0.0 || !max_width.is_finite() {
        return Cow::Borrowed(text);
    }
    // A hair of slack, so a width computed from N columns holds N columns.
    let cols = ((max_width.max(0.0) + 0.01) / advance) as usize;
    match truncate_with_ellipsis(text, cols) {
        Cow::Owned(cut) => {
            let kept = cut.trim_end_matches('…');
            let trimmed = kept.trim_end();
            if trimmed.len() == kept.len() || trimmed.is_empty() {
                Cow::Owned(cut)
            } else {
                Cow::Owned(join_prefix_str(trimmed, "…"))
            }
        }
        whole => whole,
    }
}

/// Format an unsigned integer into a stack ASCII decimal buffer and return the valid slice.
#[inline]
fn fmt_u64_buf(mut value: u64, buf: &mut [u8; 20]) -> &str {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    // SAFETY: `buf[i..]` contains only ASCII decimal digits (`b'0'..=b'9'`).
    std::str::from_utf8(&buf[i..]).expect("ASCII decimal digits are valid UTF-8")
}

/// Exact decimal digit count of `n` (`>= 1`).
#[inline]
pub(crate) fn decimal_digits(mut n: usize) -> usize {
    let mut digits = 1;
    while n >= 10 {
        n /= 10;
        digits += 1;
    }
    digits
}

/// Concatenate `prefix` and `suffix` with a single exact-capacity allocation (zero reallocs).
#[inline]
pub(crate) fn join_prefix_str(prefix: &str, suffix: &str) -> String {
    let mut out = String::with_capacity(prefix.len() + suffix.len());
    out.push_str(prefix);
    out.push_str(suffix);
    out
}

/// Concatenate `prefix` and decimal `value` with a single exact-capacity allocation (zero reallocs).
#[inline]
pub(crate) fn join_prefix_u64(prefix: &str, value: u64) -> String {
    let mut buf = [0u8; 20];
    let digits = fmt_u64_buf(value, &mut buf);
    let mut out = String::with_capacity(prefix.len() + digits.len());
    out.push_str(prefix);
    out.push_str(digits);
    out
}

/// Concatenate decimal `value` and `suffix` with a single exact-capacity allocation (zero reallocs).
#[inline]
pub(crate) fn join_u64_suffix(value: u64, suffix: &str) -> String {
    let mut buf = [0u8; 20];
    let digits = fmt_u64_buf(value, &mut buf);
    let mut out = String::with_capacity(digits.len() + suffix.len());
    out.push_str(digits);
    out.push_str(suffix);
    out
}

/// `v`, or `0.0` when it is not finite.
#[inline]
#[must_use]
pub fn clean_finite(v: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

/// `c` with every channel clamped to `0..=1` (non-finite channels become `0`).
#[inline]
#[must_use]
pub fn clean_color(c: [f32; 4]) -> [f32; 4] {
    c.map(|v| {
        if v.is_finite() {
            v.clamp(0.0, 1.0)
        } else {
            0.0
        }
    })
}

/// Clip `rect` to `[0..bounds.0, 0..bounds.1]`; `None` when empty or non-finite.
#[must_use]
pub fn clip_to_bounds(rect: [f32; 4], bounds: (f32, f32)) -> Option<[f32; 4]> {
    let bw = clean_non_neg(bounds.0);
    let bh = clean_non_neg(bounds.1);
    if bw <= 0.0 || bh <= 0.0 {
        return None;
    }
    let x0 = clean_finite(rect[0]).clamp(0.0, bw);
    let y0 = clean_finite(rect[1]).clamp(0.0, bh);
    let x1 = (clean_finite(rect[0]) + clean_non_neg(rect[2])).clamp(0.0, bw);
    let y1 = (clean_finite(rect[1]) + clean_non_neg(rect[3])).clamp(0.0, bh);
    let w = x1 - x0;
    let h = y1 - y0;
    if w > 0.0 && h > 0.0 && w.is_finite() && h.is_finite() {
        Some([x0, y0, w, h])
    } else {
        None
    }
}

/// Top of a `font_px` line centered vertically in `rect`.
#[inline]
#[must_use]
pub fn text_y_centered(rect: [f32; 4], font_px: f32) -> f32 {
    rect[1] + ((rect[3] - clean_non_neg(font_px)).max(0.0) * 0.5)
}

/// `radius`, at most half of `rect`'s smaller side.
#[inline]
#[must_use]
pub fn safe_radius(radius: f32, rect: [f32; 4]) -> f32 {
    clean_non_neg(radius).min(rect[2] * 0.5).min(rect[3] * 0.5)
}

/// `border_width`, at most half of `rect`'s smaller side.
#[inline]
#[must_use]
pub fn safe_border(border_width: f32, rect: [f32; 4]) -> f32 {
    clean_non_neg(border_width)
        .min(rect[2] * 0.5)
        .min(rect[3] * 0.5)
}

/// Shared stateful builder for emitting primitives into a [`UiDrawList`] with an optional
/// hardware-clipped scroll region ([`UiClipRegion`]).
///
/// Consolidates the clip-stack, rect/text/hit-box routing, and scrollbar painting shared by the
/// dock sidebar, Settings window, User Guide / File Viewer, and Fleet Spawn modal.
pub(crate) struct UiCanvas {
    pub dl: UiDrawList,
    active_clip: Option<UiClipRegion>,
    /// The advance in em text is fitted with ([`Self::measuring`]).
    char_aspect: f32,
}

impl UiCanvas {
    #[must_use]
    pub fn new(width: f32, height: f32) -> Self {
        Self {
            dl: UiDrawList::new(width, height),
            active_clip: None,
            char_aspect: DEFAULT_UI_CHAR_ASPECT,
        }
    }

    #[must_use]
    pub fn with_capacity(
        width: f32,
        height: f32,
        rects: usize,
        texts: usize,
        hit_boxes: usize,
    ) -> Self {
        Self {
            dl: UiDrawList::with_capacity(width, height, rects, texts, hit_boxes),
            active_clip: None,
            char_aspect: DEFAULT_UI_CHAR_ASPECT,
        }
    }

    /// This canvas fitting text as `theme` measures it.
    #[must_use]
    pub fn measuring(mut self, theme: &ThemeTokens) -> Self {
        self.char_aspect = theme.effective_char_aspect();
        self
    }

    #[inline]
    #[must_use]
    pub fn bounds(&self) -> (f32, f32) {
        self.dl.size
    }

    /// Open a hardware-clipped scroll viewport so subsequent shapes and text runs route into a
    /// [`UiClipRegion`] and hit boxes are clipped strictly to `rect`.
    pub fn begin_clip(&mut self, rect: [f32; 4], rects_cap: usize, texts_cap: usize) {
        debug_assert!(self.active_clip.is_none());
        self.active_clip = Some(UiClipRegion {
            rect,
            rects: Vec::with_capacity(rects_cap),
            texts: Vec::with_capacity(texts_cap),
            scroll_meta: None,
            custom_passes: Vec::new(),
        });
    }

    /// Close the active scroll viewport and append it to `dl.clips` when non-empty.
    pub fn end_clip(&mut self) {
        if let Some(clip) = self.active_clip.take() {
            if !clip.rects.is_empty() || !clip.texts.is_empty() || !clip.custom_passes.is_empty() {
                self.dl.clips.push(clip);
            }
        }
    }

    /// Clip `rect` to canvas bounds when unclipped, or preserve full widget geometry inside an
    /// active [`UiClipRegion`] so GPU scissor clips rounded borders cleanly.
    #[must_use]
    pub fn clip(&self, rect: [f32; 4]) -> Option<[f32; 4]> {
        if self.active_clip.is_some() {
            (rect.iter().all(|v| v.is_finite()) && rect[2] > 0.0 && rect[3] > 0.0).then_some(rect)
        } else {
            clip_to_bounds(rect, self.dl.size)
        }
    }

    /// Emit a sanitized [`UiRect`] directly (caller already clipped `rect`).
    pub fn outlined_raw(
        &mut self,
        rect: [f32; 4],
        fill: Color,
        (border, border_width): (Color, f32),
        radius: f32,
        z: f32,
    ) {
        let prim = UiRect {
            rect,
            fill: clean_color(fill.0),
            border: clean_color(border.0),
            border_width: safe_border(border_width, rect),
            radius: safe_radius(radius, rect),
            corners: 0,
            z,
        };
        if let Some(clip) = self.active_clip.as_mut() {
            clip.rects.push(prim);
        } else {
            self.dl.rects.push(prim);
        }
    }

    /// Emit a borderless [`UiRect`] directly (caller already clipped `rect`).
    pub fn flat_raw(&mut self, rect: [f32; 4], fill: Color, radius: f32, z: f32) {
        self.outlined_raw(rect, fill, (Color([0.0; 4]), 0.0), radius, z);
    }

    /// Clip `rect` via [`Self::clip`] and emit a sanitized [`UiRect`], returning the clipped rect.
    pub fn boxed(
        &mut self,
        rect: [f32; 4],
        fill: Color,
        border: (Color, f32),
        radius: f32,
        z: f32,
    ) -> Option<[f32; 4]> {
        let r = self.clip(rect)?;
        self.outlined_raw(r, fill, border, radius, z);
        Some(r)
    }

    /// Update the `corners` mask on the most recently pushed rect (active clip or top-level).
    pub fn set_last_rect_corners(&mut self, corners: u32) {
        if let Some(clip) = self.active_clip.as_mut() {
            if let Some(last) = clip.rects.last_mut() {
                last.corners = corners;
            }
        } else if let Some(last) = self.dl.rects.last_mut() {
            last.corners = corners;
        }
    }

    /// Emit a header/footer bar rounded only on the specified `corners`.
    pub fn bar(&mut self, rect: [f32; 4], fill: Color, theme: &ThemeTokens, corners: u32) {
        self.outlined_raw(
            rect,
            fill.with_alpha(1.0),
            (theme.border_subtle, 1.0),
            theme.radius_md,
            0.05,
        );
        self.set_last_rect_corners(corners);
    }

    /// Emit a [`UiText`] run routed to the active clip region or top-level draw list. A text
    /// wider than `max_width` ends in an ellipsis ([`fit_text`]).
    pub fn text(
        &mut self,
        pos: [f32; 2],
        text: impl Into<String>,
        color: Color,
        font_px: f32,
        max_width: f32,
        z: f32,
    ) {
        let mut text: String = text.into();
        if max_width > 0.0 {
            if let Cow::Owned(cut) = fit_text(&text, max_width, font_px, self.char_aspect) {
                text = cut;
            }
        }
        let prim = UiText {
            pos,
            text,
            color: clean_color(color.0),
            font_px,
            max_width: Some(clean_non_neg(max_width)),
            z,
            style: None,
            ellipsize: false,
            fx: None,
        };
        if let Some(clip) = self.active_clip.as_mut() {
            clip.texts.push(prim);
        } else {
            self.dl.texts.push(prim);
        }
    }

    /// Emit a hit box, intersecting it with the active clip viewport when inside a clip region.
    pub fn hit(&mut self, id: impl Into<String>, rect: [f32; 4]) {
        if let Some(clip) = &self.active_clip {
            self.dl.push_clipped_hit_box(id, rect, clip.rect);
        } else {
            self.dl.hit_boxes.push(UiHitBox {
                id: id.into(),
                rect,
            });
        }
    }

    /// Paint Stage's shared slim rounded scrollbar thumb on the canvas's draw list.
    pub fn paint_scrollbar(
        &mut self,
        viewport: [f32; 4],
        content_height: f32,
        offset_px: f32,
        theme: &ThemeTokens,
        z: f32,
    ) -> bool {
        let bounds = self.dl.size;
        crate::scroll::paint_scrollbar(
            &mut self.dl,
            viewport,
            content_height,
            offset_px,
            bounds,
            theme,
            z,
        )
    }

    /// Close any open clip region and return the built [`UiDrawList`].
    #[must_use]
    pub fn finish(mut self) -> UiDrawList {
        self.end_clip();
        self.dl
    }
}

enum FitAction {
    Keep,
    Clear,
    TruncateEllipsis(usize),
}

fn compute_fit_action(text: &str, max_width: f32, font_px: f32, char_aspect: f32) -> FitAction {
    let advance = cols_width(1, font_px, char_aspect);
    if advance <= 0.0 || !max_width.is_finite() {
        return FitAction::Keep;
    }
    let cols = ((max_width.max(0.0) + 0.01) / advance) as usize;
    let keep_end_byte = if text.bytes().all(|b| (0x20..0x7F).contains(&b)) {
        if text.len() <= cols {
            return FitAction::Keep;
        }
        if cols == 0 {
            return FitAction::Clear;
        }
        cols - 1
    } else {
        let base_ptr = text.as_ptr() as usize;
        let keep_budget = cols.saturating_sub(1);
        let mut used = 0usize;
        let mut keep_end = 0usize;
        let mut overflowed = false;
        for (cluster, width) in crate::display_width::grapheme_clusters(text) {
            if used + width > cols {
                overflowed = true;
                break;
            }
            used += width;
            if used <= keep_budget {
                keep_end = (cluster.as_ptr() as usize - base_ptr) + cluster.len();
            }
        }
        if !overflowed {
            return FitAction::Keep;
        }
        if cols == 0 {
            return FitAction::Clear;
        }
        keep_end
    };
    let prefix = &text[..keep_end_byte];
    let kept = prefix.trim_end_matches('…');
    let trimmed = kept.trim_end();
    let final_len = if trimmed.len() == kept.len() || trimmed.is_empty() {
        prefix.len()
    } else {
        trimmed.len()
    };
    FitAction::TruncateEllipsis(final_len)
}

/// Write `text` fitted to `max_width` into `out` (clearing `out` first), producing byte-identical
/// output to [`fit_text`] without allocating when `out` already has sufficient capacity.
pub(crate) fn fit_text_into(
    text: &str,
    max_width: f32,
    font_px: f32,
    char_aspect: f32,
    out: &mut String,
) {
    out.clear();
    match compute_fit_action(text, max_width, font_px, char_aspect) {
        FitAction::Keep => out.push_str(text),
        FitAction::Clear => {}
        FitAction::TruncateEllipsis(len) => {
            out.push_str(&text[..len]);
            out.push('…');
        }
    }
}

/// Fit `buf` to `max_width` in place (truncating and appending `'…'` when needed), matching
/// [`fit_text`] without allocating when `buf` already has sufficient capacity.
pub(crate) fn fit_text_in_place(buf: &mut String, max_width: f32, font_px: f32, char_aspect: f32) {
    match compute_fit_action(buf.as_str(), max_width, font_px, char_aspect) {
        FitAction::Keep => {}
        FitAction::Clear => buf.clear(),
        FitAction::TruncateEllipsis(len) => {
            buf.truncate(len);
            buf.push('…');
        }
    }
}

impl UiDrawList {
    /// Clear all emitted primitives while retaining outer `Vec` capacities for zero-allocation
    /// frame reuse.
    ///
    /// To also recycle per-item [`UiText::text`] and [`UiHitBox::id`] `String` buffers and inner
    /// [`UiClipRegion`] storage across frames, emit through [`Self::reuse_writer`].
    pub fn reset_for_reuse(&mut self, width: f32, height: f32) {
        self.size = (width, height);
        self.rects.clear();
        self.texts.clear();
        self.hit_boxes.clear();
        self.clips.clear();
        self.shadows.clear();
        self.custom_passes.clear();
    }

    /// Begin an in-place reuse pass that overwrites existing slots in `self` (recycling existing
    /// `Vec` and `String` capacities across warm frames) and truncates any surplus tail on finish.
    #[must_use]
    pub fn reuse_writer(&mut self, width: f32, height: f32) -> UiDrawListWriter<'_> {
        UiDrawListWriter::new(self, width, height)
    }
}

/// Cursor-based in-place writer for a single [`UiClipRegion`] inside [`UiDrawListWriter`],
/// recycling inner `rects`, `texts`, and `UiText::text` `String` capacities across warm frames.
pub struct UiClipWriter<'a> {
    clip: &'a mut UiClipRegion,
    text_len: usize,
    finished: bool,
}

impl<'a> UiClipWriter<'a> {
    fn new(clip: &'a mut UiClipRegion, rect: [f32; 4]) -> Self {
        clip.rect = rect;
        clip.rects.clear();
        clip.scroll_meta = None;
        clip.custom_passes.clear();
        Self {
            clip,
            text_len: 0,
            finished: false,
        }
    }

    /// Ensure at least `rects` and `texts` capacity without shrinking existing reservations.
    pub fn reserve(&mut self, rects: usize, texts: usize) {
        if self.clip.rects.capacity() < rects {
            self.clip
                .rects
                .reserve(rects.saturating_sub(self.clip.rects.len()));
        }
        if self.clip.texts.capacity() < texts {
            self.clip
                .texts
                .reserve(texts.saturating_sub(self.clip.texts.len()));
        }
    }

    /// Append a [`UiRect`] into this clip region.
    #[inline]
    pub fn push_rect(&mut self, rect: UiRect) {
        self.clip.rects.push(rect);
    }

    /// Emit a [`UiText`] run by writing into a recycled `String` buffer in place.
    pub fn push_text_with(
        &mut self,
        pos: [f32; 2],
        color: [f32; 4],
        font_px: f32,
        max_width: Option<f32>,
        z: f32,
        write_text: impl FnOnce(&mut String),
    ) {
        if self.text_len < self.clip.texts.len() {
            let slot = &mut self.clip.texts[self.text_len];
            slot.pos = pos;
            slot.text.clear();
            write_text(&mut slot.text);
            slot.color = color;
            slot.font_px = font_px;
            slot.max_width = max_width;
            slot.z = z;
            slot.style = None;
            slot.ellipsize = false;
            slot.fx = None;
        } else {
            let mut text = String::with_capacity(48);
            write_text(&mut text);
            if text.capacity().saturating_sub(text.len()) < 12 {
                text.reserve(12);
            }
            self.clip
                .texts
                .push(UiText::plain(pos, text, color, font_px, max_width, z));
        }
        self.text_len += 1;
    }

    /// Emit a [`UiText`] run copied from `text` into a recycled `String` buffer.
    #[inline]
    pub fn push_text_str(
        &mut self,
        pos: [f32; 2],
        text: &str,
        color: [f32; 4],
        font_px: f32,
        max_width: Option<f32>,
        z: f32,
    ) {
        if self.text_len < self.clip.texts.len() {
            let slot = &mut self.clip.texts[self.text_len];
            slot.pos = pos;
            slot.text.clear();
            slot.text.push_str(text);
            slot.color = color;
            slot.font_px = font_px;
            slot.max_width = max_width;
            slot.z = z;
            slot.style = None;
            slot.ellipsize = false;
            slot.fx = None;
        } else {
            self.clip.texts.push(UiText::plain(
                pos,
                text.to_owned(),
                color,
                font_px,
                max_width,
                z,
            ));
        }
        self.text_len += 1;
    }

    /// Emit a formatted [`UiText`] run directly into a recycled `String` buffer.
    #[inline]
    pub fn push_text_fmt(
        &mut self,
        pos: [f32; 2],
        color: [f32; 4],
        font_px: f32,
        max_width: Option<f32>,
        z: f32,
        args: std::fmt::Arguments<'_>,
    ) {
        self.push_text_with(pos, color, font_px, max_width, z, |buf| {
            let _ = std::fmt::Write::write_fmt(buf, args);
        });
    }

    /// Finalize this clip region, truncating any unused text tail slots.
    pub fn finish(mut self) {
        self.finalize();
    }

    fn finalize(&mut self) {
        if !self.finished {
            self.clip.texts.truncate(self.text_len);
            self.finished = true;
        }
    }
}

impl Drop for UiClipWriter<'_> {
    fn drop(&mut self) {
        self.finalize();
    }
}

/// Cursor-based in-place writer over a [`UiDrawList`] that recycles existing `Vec`,
/// [`UiClipRegion`], [`UiText::text`], and [`UiHitBox::id`] `String` allocations across warm
/// frames for strictly zero-allocation steady-state rebuilds.
pub struct UiDrawListWriter<'a> {
    dl: &'a mut UiDrawList,
    text_len: usize,
    hit_len: usize,
    clip_len: usize,
    finished: bool,
}

impl<'a> UiDrawListWriter<'a> {
    /// Start overwriting `dl` in place for a `(width, height)` logical-pixel surface.
    #[must_use]
    pub fn new(dl: &'a mut UiDrawList, width: f32, height: f32) -> Self {
        dl.size = (width, height);
        dl.rects.clear();
        dl.shadows.clear();
        dl.custom_passes.clear();
        Self {
            dl,
            text_len: 0,
            hit_len: 0,
            clip_len: 0,
            finished: false,
        }
    }

    /// Ensure minimum backing capacities for rects, texts, and hit boxes without reallocating when
    /// capacities already suffice.
    pub fn reserve(&mut self, rects: usize, texts: usize, hit_boxes: usize) {
        if self.dl.rects.capacity() < rects {
            self.dl
                .rects
                .reserve(rects.saturating_sub(self.dl.rects.len()));
        }
        if self.dl.texts.capacity() < texts {
            self.dl
                .texts
                .reserve(texts.saturating_sub(self.dl.texts.len()));
        }
        if self.dl.hit_boxes.capacity() < hit_boxes {
            self.dl
                .hit_boxes
                .reserve(hit_boxes.saturating_sub(self.dl.hit_boxes.len()));
        }
    }

    /// Append a [`UiRect`].
    #[inline]
    pub fn push_rect(&mut self, rect: UiRect) {
        self.dl.rects.push(rect);
    }

    /// Append a sanitized [`UiShadow`] (identical filtering to [`UiDrawList::push_shadow`]).
    #[inline]
    pub fn push_shadow(&mut self, rect: [f32; 4], color: [f32; 4], radius: f32, blur: f32, z: f32) {
        self.dl.push_shadow(rect, color, radius, blur, z);
    }

    /// Emit a [`UiText`] run by writing directly into a recycled `String` slot.
    pub fn push_text_with(
        &mut self,
        pos: [f32; 2],
        color: [f32; 4],
        font_px: f32,
        max_width: Option<f32>,
        z: f32,
        write_text: impl FnOnce(&mut String),
    ) {
        if self.text_len < self.dl.texts.len() {
            let slot = &mut self.dl.texts[self.text_len];
            slot.pos = pos;
            slot.text.clear();
            write_text(&mut slot.text);
            slot.color = color;
            slot.font_px = font_px;
            slot.max_width = max_width;
            slot.z = z;
            slot.style = None;
            slot.ellipsize = false;
            slot.fx = None;
        } else {
            let mut text = String::with_capacity(48);
            write_text(&mut text);
            if text.capacity().saturating_sub(text.len()) < 12 {
                text.reserve(12);
            }
            self.dl
                .texts
                .push(UiText::plain(pos, text, color, font_px, max_width, z));
        }
        self.text_len += 1;
    }

    /// Emit a [`UiText`] run copied from `text` into a recycled `String` slot.
    #[inline]
    pub fn push_text_str(
        &mut self,
        pos: [f32; 2],
        text: &str,
        color: [f32; 4],
        font_px: f32,
        max_width: Option<f32>,
        z: f32,
    ) {
        if self.text_len < self.dl.texts.len() {
            let slot = &mut self.dl.texts[self.text_len];
            slot.pos = pos;
            slot.text.clear();
            slot.text.push_str(text);
            slot.color = color;
            slot.font_px = font_px;
            slot.max_width = max_width;
            slot.z = z;
            slot.style = None;
            slot.ellipsize = false;
            slot.fx = None;
        } else {
            self.dl.texts.push(UiText::plain(
                pos,
                text.to_owned(),
                color,
                font_px,
                max_width,
                z,
            ));
        }
        self.text_len += 1;
    }

    /// Emit a formatted [`UiText`] run directly into a recycled `String` slot.
    #[inline]
    pub fn push_text_fmt(
        &mut self,
        pos: [f32; 2],
        color: [f32; 4],
        font_px: f32,
        max_width: Option<f32>,
        z: f32,
        args: std::fmt::Arguments<'_>,
    ) {
        self.push_text_with(pos, color, font_px, max_width, z, |buf| {
            let _ = std::fmt::Write::write_fmt(buf, args);
        });
    }

    /// Fit `text` to `max_width` into a recycled `String` slot and emit it at `pos`.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors UiText fields plus fitting parameters directly"
    )]
    pub(crate) fn push_fitted_text(
        &mut self,
        pos: [f32; 2],
        text: &str,
        max_width: f32,
        font_px: f32,
        char_aspect: f32,
        color: [f32; 4],
        z: f32,
    ) {
        self.push_text_with(pos, color, font_px, Some(max_width), z, |buf| {
            fit_text_into(text, max_width, font_px, char_aspect, buf);
        });
    }

    /// Fit `text` to `max_width` into a recycled `String` slot, compute its anchor position from
    /// the fitted string via `place`, and optionally omit the run if the fitted result is empty.
    #[expect(
        clippy::too_many_arguments,
        reason = "carries text, fitting parameters, styling, and placement callback"
    )]
    pub(crate) fn push_fitted_text_aligned(
        &mut self,
        text: &str,
        max_width: f32,
        font_px: f32,
        char_aspect: f32,
        color: [f32; 4],
        z: f32,
        skip_if_empty: bool,
        place: impl FnOnce(&str) -> [f32; 2],
    ) {
        if self.text_len < self.dl.texts.len() {
            let slot = &mut self.dl.texts[self.text_len];
            fit_text_into(text, max_width, font_px, char_aspect, &mut slot.text);
            if skip_if_empty && slot.text.is_empty() {
                return;
            }
            slot.pos = place(slot.text.as_str());
            slot.color = color;
            slot.font_px = font_px;
            slot.max_width = Some(max_width);
            slot.z = z;
            slot.style = None;
            slot.ellipsize = false;
            slot.fx = None;
        } else {
            let mut buf = String::new();
            fit_text_into(text, max_width, font_px, char_aspect, &mut buf);
            if skip_if_empty && buf.is_empty() {
                return;
            }
            let pos = place(buf.as_str());
            self.dl
                .texts
                .push(UiText::plain(pos, buf, color, font_px, Some(max_width), z));
        }
        self.text_len += 1;
    }

    /// Compose a raw string via `write_raw` directly into a recycled `String` slot, fit it in
    /// place to `max_width`, compute its anchor via `place`, and emit it.
    #[expect(
        clippy::too_many_arguments,
        reason = "carries fitting parameters, styling, writer callback, and placement callback"
    )]
    pub(crate) fn push_composed_fitted_text_aligned(
        &mut self,
        max_width: f32,
        font_px: f32,
        char_aspect: f32,
        color: [f32; 4],
        z: f32,
        skip_if_empty: bool,
        write_raw: impl FnOnce(&mut String),
        place: impl FnOnce(&str) -> [f32; 2],
    ) {
        if self.text_len < self.dl.texts.len() {
            let slot = &mut self.dl.texts[self.text_len];
            slot.text.clear();
            write_raw(&mut slot.text);
            fit_text_in_place(&mut slot.text, max_width, font_px, char_aspect);
            if skip_if_empty && slot.text.is_empty() {
                return;
            }
            slot.pos = place(slot.text.as_str());
            slot.color = color;
            slot.font_px = font_px;
            slot.max_width = Some(max_width);
            slot.z = z;
            slot.style = None;
            slot.ellipsize = false;
            slot.fx = None;
        } else {
            let mut buf = String::new();
            write_raw(&mut buf);
            fit_text_in_place(&mut buf, max_width, font_px, char_aspect);
            if skip_if_empty && buf.is_empty() {
                return;
            }
            let pos = place(buf.as_str());
            self.dl
                .texts
                .push(UiText::plain(pos, buf, color, font_px, Some(max_width), z));
        }
        self.text_len += 1;
    }

    /// Emit a [`UiHitBox`] by writing its id directly into a recycled `String` slot.
    pub fn push_hit_with(&mut self, rect: [f32; 4], write_id: impl FnOnce(&mut String)) {
        if self.hit_len < self.dl.hit_boxes.len() {
            let slot = &mut self.dl.hit_boxes[self.hit_len];
            slot.id.clear();
            write_id(&mut slot.id);
            slot.rect = rect;
        } else {
            let mut id = String::with_capacity(32);
            write_id(&mut id);
            self.dl.hit_boxes.push(UiHitBox { id, rect });
        }
        self.hit_len += 1;
    }

    /// Emit a [`UiHitBox`] copied from `id` into a recycled `String` slot.
    #[inline]
    pub fn push_hit_str(&mut self, id: &str, rect: [f32; 4]) {
        if self.hit_len < self.dl.hit_boxes.len() {
            let slot = &mut self.dl.hit_boxes[self.hit_len];
            slot.id.clear();
            slot.id.push_str(id);
            slot.rect = rect;
        } else {
            self.dl.hit_boxes.push(UiHitBox {
                id: id.to_owned(),
                rect,
            });
        }
        self.hit_len += 1;
    }

    /// Emit a [`UiHitBox`] with id `"{prefix}{value}"` directly into a recycled `String` slot,
    /// reserving enough digits on cold push so growing `u64` ids never reallocate on warm frames.
    pub fn push_hit_prefix_u64(&mut self, prefix: &str, value: u64, rect: [f32; 4]) {
        let mut digits_buf = [0u8; 20];
        let digits = fmt_u64_buf(value, &mut digits_buf);
        if self.hit_len < self.dl.hit_boxes.len() {
            let slot = &mut self.dl.hit_boxes[self.hit_len];
            slot.id.clear();
            slot.id.push_str(prefix);
            slot.id.push_str(digits);
            slot.rect = rect;
        } else {
            let mut id = String::with_capacity(prefix.len() + 20);
            id.push_str(prefix);
            id.push_str(digits);
            self.dl.hit_boxes.push(UiHitBox { id, rect });
        }
        self.hit_len += 1;
    }

    /// Intersect `rect` with `clip` and surface bounds before emitting a recycled [`UiHitBox`].
    pub fn push_clipped_hit_str(&mut self, id: &str, rect: [f32; 4], clip: [f32; 4]) {
        if let Some(inter) = intersect_rects(rect, clip) {
            if let Some(bounded) = clip_to_bounds(inter, self.dl.size) {
                self.push_hit_str(id, bounded);
            }
        }
    }

    /// Populate a hardware-clipped [`UiClipRegion`] in place (recycling existing `Vec` and
    /// `String` capacities), retaining the clip region only when non-empty.
    pub fn push_clip_with(&mut self, rect: [f32; 4], fill: impl FnOnce(&mut UiClipWriter<'_>)) {
        if self.clip_len < self.dl.clips.len() {
            let clip = &mut self.dl.clips[self.clip_len];
            {
                let mut writer = UiClipWriter::new(clip, rect);
                fill(&mut writer);
                writer.finish();
            }
            if !clip.rects.is_empty() || !clip.texts.is_empty() {
                self.clip_len += 1;
            }
        } else {
            self.dl.clips.push(UiClipRegion {
                rect,
                rects: Vec::new(),
                texts: Vec::new(),
                scroll_meta: None,
                custom_passes: Vec::new(),
            });
            let idx = self.dl.clips.len() - 1;
            {
                let mut writer = UiClipWriter::new(&mut self.dl.clips[idx], rect);
                fill(&mut writer);
                writer.finish();
            }
            if self.dl.clips[idx].rects.is_empty() && self.dl.clips[idx].texts.is_empty() {
                self.dl.clips.pop();
            } else {
                self.clip_len += 1;
            }
        }
    }

    /// Finalize the draw list, truncating any surplus tail slots from a larger previous frame.
    pub fn finish(mut self) {
        self.finalize();
    }

    fn finalize(&mut self) {
        if !self.finished {
            self.dl.texts.truncate(self.text_len);
            self.dl.hit_boxes.truncate(self.hit_len);
            self.dl.clips.truncate(self.clip_len);
            self.finished = true;
        }
    }
}

impl Drop for UiDrawListWriter<'_> {
    fn drop(&mut self) {
        self.finalize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approx_text_width_uses_display_columns() {
        let px = 14.0;
        let theme = ThemeTokens::dark();
        let col = theme.text_width("a", px);
        assert!((col - px * crate::theme::DEFAULT_UI_CHAR_ASPECT).abs() < 1e-5);
        // A font with a wider advance measures wider, by exactly that much.
        let wide = ThemeTokens::dark().with_char_aspect(0.6);
        assert!((wide.text_width("abc", px) - 3.0 * px * 0.6).abs() < 1e-5);
        assert_eq!(wide.cols_in(wide.cols_width(7, px), px), 7);
        assert_eq!(theme.cols_in(theme.cols_width(7, px) - 0.5, px), 6);
        assert!((theme.text_width("漢", px) - 2.0 * col).abs() < 1e-5);
        assert!((theme.text_width("🔥", px) - 2.0 * col).abs() < 1e-5);
        assert!((theme.text_width("👨‍👩‍👧", px) - 2.0 * col).abs() < 1e-5);
        assert!((theme.text_width("👍🏽", px) - 2.0 * col).abs() < 1e-5);
        assert!((theme.text_width("❤️", px) - 2.0 * col).abs() < 1e-5);
        assert!((theme.text_width("❤︎", px) - col).abs() < 1e-5);
        assert!((theme.text_width("🇺🇸", px) - 2.0 * col).abs() < 1e-5);
        assert!((theme.text_width("e\u{0301}", px) - col).abs() < 1e-5);
    }

    #[test]
    fn fit_text_cuts_on_a_cell_boundary_and_ends_in_an_ellipsis() {
        let px = 10.0;
        let theme = ThemeTokens::dark().with_char_aspect(0.5);
        let room = |cols: f32| cols * 5.0;
        // What fits is borrowed, untouched.
        assert!(matches!(
            theme.fit("abcdef", room(6.0), px),
            Cow::Borrowed("abcdef")
        ));
        assert_eq!(theme.fit("abcdef", room(5.9), px), "abcd…");
        assert_eq!(theme.fit("abcdef", room(1.0), px), "…");
        assert_eq!(theme.fit("abcdef", room(0.9), px), "");
        assert_eq!(theme.fit("abcdef", 0.0, px), "");
        // No space is left hanging before the ellipsis.
        assert_eq!(theme.fit("ab cdef", room(4.0), px), "ab…");
        assert_eq!(theme.fit("ab  cdef", room(5.0), px), "ab…");
        // A wide character or a cluster is kept whole or dropped whole.
        assert_eq!(theme.fit("漢字漢字", room(5.0), px), "漢字…");
        assert_eq!(theme.fit("漢字漢字", room(4.0), px), "漢…");
        assert_eq!(theme.fit("a👨‍👩‍👧b👨‍👩‍👧", room(4.0), px), "a👨‍👩‍👧…");
        assert_eq!(
            theme.fit("e\u{0301}e\u{0301}e\u{0301}", room(2.0), px),
            "e\u{0301}…"
        );
        // The result never measures wider than its room.
        for cols in 0..12 {
            for text in [
                "plain ascii text",
                "漢字 mixed 👍🏽 text",
                "  spaces  inside  ",
            ] {
                let fitted = theme.fit(text, room(cols as f32), px);
                assert!(
                    theme.text_width(&fitted, px) <= room(cols as f32) + 0.01,
                    "{fitted:?}"
                );
            }
        }
        // A canvas fits what it is given the same way.
        let mut c = UiCanvas::new(100.0, 20.0).measuring(&theme);
        c.text(
            [0.0, 0.0],
            "abcdefgh",
            theme.text_primary,
            px,
            room(4.0),
            0.0,
        );
        c.text([0.0, 0.0], "abcd", theme.text_primary, px, room(4.0), 0.0);
        let dl = c.finish();
        assert_eq!(dl.texts[0].text, "abc…");
        assert_eq!(dl.texts[1].text, "abcd");
    }

    #[test]
    fn push_clipped_hit_box_intersects_with_clip_and_drops_outside_rows() {
        let mut dl = UiDrawList::new(400.0, 300.0);
        let clip = [20.0, 60.0, 360.0, 180.0];
        // Fully above clip -> dropped.
        dl.push_clipped_hit_box("above", [20.0, 10.0, 360.0, 30.0], clip);
        // Half-clipped across top edge -> clamped to [60..75].
        dl.push_clipped_hit_box("top_half", [20.0, 45.0, 360.0, 30.0], clip);
        // Half-clipped across bottom edge -> clamped to [225..240].
        dl.push_clipped_hit_box("bottom_half", [20.0, 225.0, 360.0, 30.0], clip);
        // Fully below clip -> dropped.
        dl.push_clipped_hit_box("below", [20.0, 250.0, 360.0, 30.0], clip);

        assert_eq!(dl.hit_boxes.len(), 2);
        assert_eq!(dl.hit_boxes[0].id, "top_half");
        assert_eq!(dl.hit_boxes[0].rect, [20.0, 60.0, 360.0, 15.0]);
        assert_eq!(dl.hit_boxes[1].id, "bottom_half");
        assert_eq!(dl.hit_boxes[1].rect, [20.0, 225.0, 360.0, 15.0]);
        // Clicks just outside clip never hit scrolled items.
        assert_eq!(dl.hit_test(100.0, 55.0), None);
        assert_eq!(dl.hit_test(100.0, 65.0), Some("top_half"));
        assert_eq!(dl.hit_test(100.0, 235.0), Some("bottom_half"));
        assert_eq!(dl.hit_test(100.0, 245.0), None);

        // Empty `clips` omits the field on JSON serialization, keeping wire output compact.
        let json = serde_json::to_string(&dl).expect("serialize");
        assert!(!json.contains("\"clips\""));
        assert!(!json.contains("\"shadows\""));
        let back: UiDrawList = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, dl);
    }

    #[test]
    fn push_shadow_keeps_what_can_be_drawn_and_round_trips() {
        let mut dl = UiDrawList::new(400.0, 300.0);
        dl.push_shadow(
            [10.0, 16.0, 200.0, 100.0],
            [0.0, 0.0, 0.0, 0.44],
            300.0,
            24.0,
            0.04,
        );
        // Nothing to draw: empty, non-finite, transparent, or at no depth.
        dl.push_shadow([0.0, 0.0, 0.0, 10.0], [0.0, 0.0, 0.0, 0.5], 4.0, 8.0, 0.0);
        dl.push_shadow(
            [f32::NAN, 0.0, 10.0, 10.0],
            [0.0, 0.0, 0.0, 0.5],
            4.0,
            8.0,
            0.0,
        );
        dl.push_shadow([0.0, 0.0, 10.0, 10.0], [0.0, 0.0, 0.0, 0.0], 4.0, 8.0, 0.0);
        dl.push_shadow([0.0, 0.0, 10.0, 10.0], [0.0; 4], 4.0, 8.0, f32::INFINITY);
        assert_eq!(dl.shadows.len(), 1);
        let s = dl.shadows[0];
        // The radius is at most half the box's smaller side; the colour is clean.
        assert_eq!((s.radius, s.blur, s.z), (50.0, 24.0, 0.04));
        assert_eq!(s.color, [0.0, 0.0, 0.0, 0.44]);
        dl.push_shadow(
            [0.0, 0.0, 10.0, 10.0],
            [2.0, -1.0, 0.5, 0.5],
            -3.0,
            -9.0,
            0.0,
        );
        assert_eq!(dl.shadows[1].color, [1.0, 0.0, 0.5, 0.5]);
        assert_eq!((dl.shadows[1].radius, dl.shadows[1].blur), (0.0, 0.0));

        let json = serde_json::to_string(&dl).expect("serialize");
        assert!(json.contains("\"shadows\""));
        let back: UiDrawList = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, dl);
    }

    #[test]
    fn ui_canvas_routes_clips_corners_and_hit_boxes() {
        let theme = ThemeTokens::dark();
        let mut c = UiCanvas::new(300.0, 200.0);
        c.bar([0.0, 0.0, 300.0, 32.0], theme.bg_raised, &theme, 4 | 8);
        assert_eq!(c.dl.rects.len(), 1);
        assert_eq!(c.dl.rects[0].corners, 4 | 8);

        // Clip region preserves full widget geometry and clips hit boxes against viewport.
        let vp = [10.0, 40.0, 280.0, 120.0];
        c.begin_clip(vp, 4, 4);
        let kept = c.boxed(
            [10.0, 25.0, 280.0, 30.0],
            theme.bg_panel,
            (Color([0.0; 4]), 0.0),
            4.0,
            0.1,
        );
        assert_eq!(kept, Some([10.0, 25.0, 280.0, 30.0]));
        c.set_last_rect_corners(1 | 2);
        c.text([14.0, 30.0], "row", theme.text_primary, 13.0, 200.0, 0.2);
        c.hit("row:0", [10.0, 25.0, 280.0, 30.0]);
        c.end_clip();

        let dl = c.finish();
        assert_eq!(dl.clips.len(), 1);
        assert_eq!(dl.clips[0].rects.len(), 1);
        assert_eq!(dl.clips[0].rects[0].corners, 1 | 2);
        assert_eq!(dl.clips[0].texts.len(), 1);
        assert_eq!(dl.hit_boxes.len(), 1);
        assert_eq!(dl.hit_boxes[0].rect, [10.0, 40.0, 280.0, 15.0]);
    }

    #[test]
    fn ui_canvas_drops_empty_clips_and_clips_unclipped_boxes_to_bounds() {
        let mut c = UiCanvas::with_capacity(100.0, 80.0, 2, 2, 2);
        let clipped = c.boxed(
            [-10.0, 10.0, 50.0, 40.0],
            Color([1.0; 4]),
            (Color([0.0; 4]), 0.0),
            2.0,
            0.0,
        );
        assert_eq!(clipped, Some([0.0, 10.0, 40.0, 40.0]));
        // Empty clip region is dropped on finish.
        c.begin_clip([0.0, 0.0, 100.0, 80.0], 2, 2);
        let dl = c.finish();
        assert!(dl.clips.is_empty());
        assert_eq!(dl.rects.len(), 1);
    }

    #[test]
    fn rect_contains_pt_handles_edges_empty_and_non_finite() {
        let r = [10.0, 20.0, 100.0, 50.0];
        assert!(rect_contains_pt(r, 10.0, 20.0));
        assert!(rect_contains_pt(r, 110.0, 70.0));
        assert!(rect_contains_pt(r, 60.0, 45.0));
        assert!(!rect_contains_pt(r, 9.99, 45.0));
        assert!(!rect_contains_pt(r, 110.01, 45.0));
        assert!(!rect_contains_pt(r, 60.0, 19.99));
        assert!(!rect_contains_pt(r, 60.0, 70.01));
        assert!(!rect_contains_pt([10.0, 20.0, 0.0, 50.0], 10.0, 20.0));
        assert!(!rect_contains_pt([10.0, 20.0, -5.0, 50.0], 8.0, 25.0));
        assert!(!rect_contains_pt(r, f32::NAN, 30.0));
        assert!(!rect_contains_pt(
            [f32::INFINITY, 0.0, 10.0, 10.0],
            5.0,
            5.0
        ));
    }

    #[test]
    fn draw_ir_extensions_are_backward_compatible_and_round_trip() {
        use crate::text_measure::{FontRole, FontWeight};

        // Plain draw list omits all optional new fields on wire serialization.
        let mut plain = UiDrawList::new(200.0, 100.0);
        plain.texts.push(UiText::plain(
            [4.0, 6.0],
            "hello",
            [1.0; 4],
            13.0,
            Some(120.0),
            0.1,
        ));
        plain.clips.push(UiClipRegion {
            rect: [0.0, 0.0, 200.0, 100.0],
            rects: Vec::new(),
            texts: Vec::new(),
            scroll_meta: None,
            custom_passes: Vec::new(),
        });
        let plain_json = serde_json::to_string(&plain).expect("serialize plain");
        assert!(!plain_json.contains("\"style\""));
        assert!(!plain_json.contains("\"ellipsize\""));
        assert!(!plain_json.contains("\"fx\""));
        assert!(!plain_json.contains("\"scroll_meta\""));
        assert!(!plain_json.contains("\"custom_passes\""));
        let plain_back: UiDrawList = serde_json::from_str(&plain_json).expect("deserialize plain");
        assert_eq!(plain_back, plain);
        assert_eq!(plain.texts[0].text_style(), TextStyle::monospace(13.0));

        // Populated optional IR fields round-trip cleanly.
        let style = TextStyle::proportional_sans(16.0)
            .with_weight(FontWeight::SemiBold)
            .with_italic(true);
        let fx = UiTextFx {
            dilate_px: Some(0.25),
            softness: Some(1.4),
            gamma: Some(0.85),
            offset_px: Some([0.5, -0.25]),
        };
        let pass = UiCustomPass {
            shader_id: ShaderId(7),
            rect: [10.0, 12.0, 80.0, 24.0],
            z: 0.3,
            order: CustomPassOrder::AfterText,
            params: [[1.0, 2.0, 3.0, 4.0]; 4],
            fallback_rects: vec![UiRect {
                rect: [10.0, 12.0, 2.0, 24.0],
                fill: [0.4, 0.7, 1.0, 1.0],
                border: [0.0; 4],
                border_width: 0.0,
                radius: 1.0,
                corners: 0,
                z: 0.3,
            }],
        };
        let mut rich = UiDrawList::new(320.0, 200.0);
        rich.texts.push(UiText {
            pos: [8.0, 8.0],
            text: "Styled".into(),
            color: [1.0; 4],
            font_px: 16.0,
            max_width: Some(100.0),
            z: 0.2,
            style: Some(style),
            ellipsize: true,
            fx: Some(fx),
        });
        assert_eq!(rich.texts[0].text_style(), style);
        assert_eq!(rich.texts[0].text_style().role, FontRole::ProportionalSans);
        rich.custom_passes.push(pass.clone());
        rich.clips.push(UiClipRegion {
            rect: [0.0, 40.0, 320.0, 160.0],
            rects: Vec::new(),
            texts: Vec::new(),
            scroll_meta: Some(ScrollViewportMeta {
                scroll_id: 3,
                committed_offset: [0.0, 48.0],
                content_size: [320.0, 1200.0],
                prebuffer_px: [0.0, 160.0],
                axes: 2,
            }),
            custom_passes: vec![pass],
        });
        let rich_json = serde_json::to_string(&rich).expect("serialize rich");
        let rich_back: UiDrawList = serde_json::from_str(&rich_json).expect("deserialize rich");
        assert_eq!(rich_back, rich);
    }
}
