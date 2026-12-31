//! Zero-allocation-on-clean post-encode layout auditor for [`UiDrawList`].
//!
//! Adapted from `anomalyco/blood` (`pkg/ui/inspect/audit.blood`, MIT License — see `NOTICE`) to
//! validate emitted `glyph-ui` draw primitives (`rects`, `texts`, `hit_boxes`, `clips`) for
//! non-finite coordinates, degenerate zero-size draws, viewport clip spills, single-line text
//! overflow, offscreen hit boxes, duplicate hit IDs, and unintended hit-box overlaps.
//!
//! Clean draw lists trigger **zero** heap allocations when `out` is reused by the caller.

use serde::{Deserialize, Serialize};

use crate::draw::{intersect_rects, rect_contains_pt, text_width, UiDrawList, UiRect, UiText};
use crate::theme::{Color, ThemeTokens, DEFAULT_UI_CHAR_ASPECT};

/// Minimum alpha for a fill or border channel to be considered visually drawn.
const VISIBLE_ALPHA_EPS: f32 = 0.004;
/// Default WCAG AA primary text contrast floor (`4.5:1`).
pub const DEFAULT_PRIMARY_CONTRAST_MIN: f32 = 4.5;
/// Default muted/secondary text contrast floor (`2.8:1`, passing all 12 curated presets).
pub const DEFAULT_MUTED_CONTRAST_MIN: f32 = 2.8;
/// Default minimum text alpha audited for contrast (skips intentionally dimmed disabled labels).
pub const DEFAULT_MIN_CONTRAST_ALPHA: f32 = 0.55;
/// Maximum translucent rects composited above the topmost opaque base per text run (stack-allocated).
const MAX_CONTRAST_OVERLAYS: usize = 8;

/// Layout defect categories detected over an emitted [`UiDrawList`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditKind {
    NonFiniteDraw,
    ZeroSizeDraw,
    ClipViolation,
    TextOverflow,
    OffscreenHitBox,
    DuplicateHitId,
    InteractiveOverlap,
    LowContrast,
}

impl AuditKind {
    /// Canonical stable snake_case identifier for diagnostics and logs.
    #[inline]
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::NonFiniteDraw => "non_finite_draw",
            Self::ZeroSizeDraw => "zero_size_draw",
            Self::ClipViolation => "clip_violation",
            Self::TextOverflow => "text_overflow",
            Self::OffscreenHitBox => "offscreen_hit_box",
            Self::DuplicateHitId => "duplicate_hit_id",
            Self::InteractiveOverlap => "interactive_overlap",
            Self::LowContrast => "low_contrast",
        }
    }
}

/// One detected layout warning naming the offending primitive or hit box and its bounds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuditWarning {
    pub kind: AuditKind,
    pub target: String,
    pub detail: String,
    pub rect: [f32; 4],
    pub limit_rect: [f32; 4],
}

/// Tolerance and opt-in check configuration for [`audit_draw_list`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuditConfig {
    /// Allowed subpixel tolerance (px) outside surface bounds before reporting
    /// [`AuditKind::ClipViolation`] or [`AuditKind::OffscreenHitBox`].
    pub clip_tol: f32,
    /// Allowed advance excess (px) past `UiText::max_width` before reporting
    /// [`AuditKind::TextOverflow`].
    pub text_overflow_tol: f32,
    /// Minimum intersection area (px²) before reporting [`AuditKind::InteractiveOverlap`].
    pub overlap_area_tol: f32,
    /// When `true`, compare estimated single-line display width against `UiText::max_width`.
    pub check_text_overflow: bool,
    /// When `true`, report overlapping pairs of non-nested hit boxes whose intersection exceeds
    /// `overlap_area_tol`.
    pub check_hit_overlap: bool,
    /// Advance of one column of the font the list is drawn with, in em: what a text's width is
    /// estimated with ([`crate::ThemeTokens::char_aspect`] of the theme it was built with).
    #[serde(default = "default_char_aspect")]
    pub char_aspect: f32,
    /// When `true`, check visible text runs against resolved background contrast
    /// ([`AuditKind::LowContrast`]). Defaults to `false` on both [`Self::default`] and
    /// [`Self::strict`] so existing Stage tests remain untouched.
    #[serde(default)]
    pub check_contrast: bool,
    /// Optional fallback sRGB canvas background color used when no opaque rect covers a text run.
    #[serde(default)]
    pub canvas_bg: Option<[f32; 4]>,
    /// Minimum WCAG 2.1 contrast ratio required for primary text runs (default `4.5`).
    #[serde(default = "default_primary_contrast_min")]
    pub primary_contrast_min: f32,
    /// Minimum WCAG 2.1 contrast ratio required for muted text runs matching [`Self::muted_color`]
    /// (default `2.8`).
    #[serde(default = "default_muted_contrast_min")]
    pub muted_contrast_min: f32,
    /// Minimum text alpha audited for contrast (default `0.55`; skips intentionally dimmed runs).
    #[serde(default = "default_min_contrast_alpha")]
    pub min_contrast_alpha: f32,
    /// Theme muted text RGBA recorded by [`Self::for_theme`] to select the muted contrast tier.
    #[serde(default)]
    pub muted_color: Option<[f32; 4]>,
}

fn default_char_aspect() -> f32 {
    DEFAULT_UI_CHAR_ASPECT
}

fn default_primary_contrast_min() -> f32 {
    DEFAULT_PRIMARY_CONTRAST_MIN
}

fn default_muted_contrast_min() -> f32 {
    DEFAULT_MUTED_CONTRAST_MIN
}

fn default_min_contrast_alpha() -> f32 {
    DEFAULT_MIN_CONTRAST_ALPHA
}

impl Default for AuditConfig {
    fn default() -> Self {
        Self {
            clip_tol: 0.5,
            text_overflow_tol: 1.5,
            overlap_area_tol: 1.0,
            check_text_overflow: false,
            check_hit_overlap: false,
            char_aspect: DEFAULT_UI_CHAR_ASPECT,
            check_contrast: false,
            canvas_bg: None,
            primary_contrast_min: DEFAULT_PRIMARY_CONTRAST_MIN,
            muted_contrast_min: DEFAULT_MUTED_CONTRAST_MIN,
            min_contrast_alpha: DEFAULT_MIN_CONTRAST_ALPHA,
            muted_color: None,
        }
    }
}

impl AuditConfig {
    /// Strict configuration enabling text-overflow and hit-box overlap checks in addition to
    /// geometry/clip/duplicate checks. Contrast auditing remains opt-in ([`Self::with_contrast_audit`]).
    #[must_use]
    pub const fn strict() -> Self {
        Self {
            clip_tol: 0.5,
            text_overflow_tol: 1.5,
            overlap_area_tol: 1.0,
            check_text_overflow: true,
            check_hit_overlap: true,
            char_aspect: DEFAULT_UI_CHAR_ASPECT,
            check_contrast: false,
            canvas_bg: None,
            primary_contrast_min: DEFAULT_PRIMARY_CONTRAST_MIN,
            muted_contrast_min: DEFAULT_MUTED_CONTRAST_MIN,
            min_contrast_alpha: DEFAULT_MIN_CONTRAST_ALPHA,
            muted_color: None,
        }
    }

    /// This configuration for a list built with `theme`: text is measured as `theme` measures,
    /// `muted_color` is set to `theme.text_muted`, and `canvas_bg` defaults to `theme.bg_bar` if
    /// not already specified via [`Self::with_canvas_bg`].
    #[must_use]
    pub fn for_theme(mut self, theme: &ThemeTokens) -> Self {
        self.char_aspect = theme.effective_char_aspect();
        self.muted_color = Some(theme.text_muted.0);
        if self.canvas_bg.is_none() {
            self.canvas_bg = Some(theme.bg_bar.0);
        }
        self
    }

    /// Enable the opt-in two-tier WCAG contrast audit ([`AuditKind::LowContrast`]).
    #[must_use]
    pub const fn with_contrast_audit(mut self) -> Self {
        self.check_contrast = true;
        self
    }

    /// Enable the contrast audit with explicit primary and muted WCAG contrast thresholds.
    #[must_use]
    pub const fn with_contrast_thresholds(mut self, primary: f32, muted: f32) -> Self {
        self.check_contrast = true;
        self.primary_contrast_min = primary;
        self.muted_contrast_min = muted;
        self
    }

    /// Set the explicit sRGB canvas clear color used as fallback background for contrast checks.
    #[must_use]
    pub const fn with_canvas_bg(mut self, bg: [f32; 4]) -> Self {
        self.canvas_bg = Some(bg);
        self
    }
}

#[inline]
fn rect_finite(r: [f32; 4]) -> bool {
    r[0].is_finite() && r[1].is_finite() && r[2].is_finite() && r[3].is_finite()
}

#[inline]
fn color_finite(c: [f32; 4]) -> bool {
    c[0].is_finite() && c[1].is_finite() && c[2].is_finite() && c[3].is_finite()
}

#[inline]
fn rect_violates(r: [f32; 4], lim: [f32; 4], tol: f32) -> bool {
    if !rect_finite(r) || !rect_finite(lim) {
        return true;
    }
    // A zero-area surface/limit cannot contain any positive-size primitive.
    if lim[2] <= 0.0 || lim[3] <= 0.0 {
        return r[2] > 0.0 || r[3] > 0.0;
    }
    r[0] < lim[0] - tol
        || r[1] < lim[1] - tol
        || r[0] + r[2] > lim[0] + lim[2] + tol
        || r[1] + r[3] > lim[1] + lim[3] + tol
}

#[inline]
fn rect_visible(r: &UiRect) -> bool {
    r.fill[3] > VISIBLE_ALPHA_EPS || (r.border_width > 0.0 && r.border[3] > VISIBLE_ALPHA_EPS)
}

#[inline]
fn rect_contains(outer: [f32; 4], inner: [f32; 4], tol: f32) -> bool {
    inner[0] >= outer[0] - tol
        && inner[1] >= outer[1] - tol
        && inner[0] + inner[2] <= outer[0] + outer[2] + tol
        && inner[1] + inner[3] <= outer[1] + outer[3] + tol
}

#[derive(Clone, Copy)]
struct PrimRef {
    clip: Option<usize>,
    prefix: &'static str,
    index: usize,
}

#[cold]
fn push_indexed(
    out: &mut Vec<AuditWarning>,
    kind: AuditKind,
    prim: PrimRef,
    detail: &str,
    rect: [f32; 4],
    limit_rect: [f32; 4],
) {
    let target = match prim.clip {
        Some(ci) => format!("clip:{ci}/{}:{}", prim.prefix, prim.index),
        None => format!("{}:{}", prim.prefix, prim.index),
    };
    out.push(AuditWarning {
        kind,
        target,
        detail: detail.to_owned(),
        rect,
        limit_rect,
    });
}

#[cold]
fn push_named(
    out: &mut Vec<AuditWarning>,
    kind: AuditKind,
    target: &str,
    detail: String,
    rect: [f32; 4],
    limit_rect: [f32; 4],
) {
    out.push(AuditWarning {
        kind,
        target: target.to_owned(),
        detail,
        rect,
        limit_rect,
    });
}

fn check_ui_rect(
    r: &UiRect,
    clip_index: Option<usize>,
    index: usize,
    limit: [f32; 4],
    cfg: &AuditConfig,
    out: &mut Vec<AuditWarning>,
) {
    let finite = rect_finite(r.rect)
        && color_finite(r.fill)
        && color_finite(r.border)
        && r.border_width.is_finite()
        && r.radius.is_finite()
        && r.z.is_finite();
    let prim = PrimRef {
        clip: clip_index,
        prefix: "rect",
        index,
    };
    if !finite {
        push_indexed(
            out,
            AuditKind::NonFiniteDraw,
            prim,
            "non-finite rect geometry, color, border, radius, or z",
            r.rect,
            limit,
        );
        return;
    }
    if !rect_visible(r) {
        return;
    }
    if r.rect[2] <= 0.0 || r.rect[3] <= 0.0 {
        push_indexed(
            out,
            AuditKind::ZeroSizeDraw,
            prim,
            "visible rect has non-positive width or height",
            r.rect,
            limit,
        );
        return;
    }
    if clip_index.is_some() {
        // A rect inside a clip region may straddle the clip edges (smooth scrolling), but one
        // with zero intersection against its enclosing clip is wholly invisible by mistake.
        if intersect_rects(r.rect, limit).is_none() {
            push_indexed(
                out,
                AuditKind::ClipViolation,
                prim,
                "clipped rect lies completely outside its clip viewport",
                r.rect,
                limit,
            );
        }
    } else if rect_violates(r.rect, limit, cfg.clip_tol) {
        push_indexed(
            out,
            AuditKind::ClipViolation,
            prim,
            "unclipped visible rect spills outside surface bounds",
            r.rect,
            limit,
        );
    }
}

#[inline]
fn composite_srgb_over(fg: [f32; 4], bg: [f32; 4]) -> [f32; 4] {
    let a = if fg[3].is_finite() {
        fg[3].clamp(0.0, 1.0)
    } else {
        0.0
    };
    let inv = 1.0 - a;
    [
        (fg[0] * a + bg[0] * inv).clamp(0.0, 1.0),
        (fg[1] * a + bg[1] * inv).clamp(0.0, 1.0),
        (fg[2] * a + bg[2] * inv).clamp(0.0, 1.0),
        1.0,
    ]
}

#[inline]
fn z_order_gt(a: (f32, usize), b: (f32, usize)) -> bool {
    a.0 > b.0 || (a.0 == b.0 && a.1 > b.1)
}

#[inline]
fn z_order_ge(a: (f32, usize), b: (f32, usize)) -> bool {
    a.0 > b.0 || (a.0 == b.0 && a.1 >= b.1)
}

fn insert_overlay(
    buf: &mut [((f32, usize), [f32; 4]); MAX_CONTRAST_OVERLAYS],
    len: &mut usize,
    key: (f32, usize),
    fill: [f32; 4],
) {
    if *len == MAX_CONTRAST_OVERLAYS {
        if !z_order_gt(key, buf[0].0) {
            return;
        }
        buf.copy_within(1..MAX_CONTRAST_OVERLAYS, 0);
        *len -= 1;
    }
    let mut pos = *len;
    while pos > 0 && z_order_gt(buf[pos - 1].0, key) {
        buf[pos] = buf[pos - 1];
        pos -= 1;
    }
    buf[pos] = (key, fill);
    *len += 1;
}

/// Zero-heap-allocation background resolver for contrast auditing at point `(px, py)` underneath
/// depth `text_z`, compositing up to 8 translucent overlays in ascending `z` order over the
/// topmost opaque covering rect (or `cfg.canvas_bg`).
fn resolve_text_background(
    dl: &UiDrawList,
    clip_index: Option<usize>,
    px: f32,
    py: f32,
    text_z: f32,
    cfg: &AuditConfig,
) -> [f32; 4] {
    let default_bg = cfg.canvas_bg.unwrap_or([0.05, 0.06, 0.09, 1.0]);
    let mut opaque_base = composite_srgb_over(default_bg, [0.0, 0.0, 0.0, 1.0]);
    let mut opaque_key: Option<(f32, usize)> = None;

    let top_len = dl.rects.len();
    let clip_rects: &[UiRect] = clip_index
        .and_then(|ci| dl.clips.get(ci))
        .map_or(&[], |c| c.rects.as_slice());

    // Pass 1: find highest-(z, order) opaque rect covering (px, py) with r.z <= text_z.
    for (i, r) in dl.rects.iter().enumerate() {
        if r.z.is_finite()
            && r.z <= text_z
            && color_finite(r.fill)
            && r.fill[3] >= 0.99
            && rect_contains_pt(r.rect, px, py)
        {
            let key = (r.z, i);
            if opaque_key.is_none_or(|cur| z_order_ge(key, cur)) {
                opaque_key = Some(key);
                opaque_base = [
                    r.fill[0].clamp(0.0, 1.0),
                    r.fill[1].clamp(0.0, 1.0),
                    r.fill[2].clamp(0.0, 1.0),
                    1.0,
                ];
            }
        }
    }
    for (i, r) in clip_rects.iter().enumerate() {
        if r.z.is_finite()
            && r.z <= text_z
            && color_finite(r.fill)
            && r.fill[3] >= 0.99
            && rect_contains_pt(r.rect, px, py)
        {
            let key = (r.z, top_len + i);
            if opaque_key.is_none_or(|cur| z_order_ge(key, cur)) {
                opaque_key = Some(key);
                opaque_base = [
                    r.fill[0].clamp(0.0, 1.0),
                    r.fill[1].clamp(0.0, 1.0),
                    r.fill[2].clamp(0.0, 1.0),
                    1.0,
                ];
            }
        }
    }

    // Pass 2: collect up to 8 translucent overlays strictly above `opaque_key` in stack buffer.
    let mut overlays = [((0.0_f32, 0_usize), [0.0_f32; 4]); MAX_CONTRAST_OVERLAYS];
    let mut n_overlays = 0usize;

    for (i, r) in dl.rects.iter().enumerate() {
        if r.z.is_finite()
            && r.z <= text_z
            && color_finite(r.fill)
            && r.fill[3] > VISIBLE_ALPHA_EPS
            && r.fill[3] < 0.99
            && rect_contains_pt(r.rect, px, py)
        {
            let key = (r.z, i);
            if opaque_key.is_none_or(|cur| z_order_gt(key, cur)) {
                insert_overlay(&mut overlays, &mut n_overlays, key, r.fill);
            }
        }
    }
    for (i, r) in clip_rects.iter().enumerate() {
        if r.z.is_finite()
            && r.z <= text_z
            && color_finite(r.fill)
            && r.fill[3] > VISIBLE_ALPHA_EPS
            && r.fill[3] < 0.99
            && rect_contains_pt(r.rect, px, py)
        {
            let key = (r.z, top_len + i);
            if opaque_key.is_none_or(|cur| z_order_gt(key, cur)) {
                insert_overlay(&mut overlays, &mut n_overlays, key, r.fill);
            }
        }
    }

    let mut bg = opaque_base;
    for &(_, fill) in &overlays[..n_overlays] {
        bg = composite_srgb_over(fill, bg);
    }
    bg
}

#[cold]
fn push_low_contrast(
    out: &mut Vec<AuditWarning>,
    prim: PrimRef,
    ratio: f32,
    min_ratio: f32,
    is_muted: bool,
    text_rect: [f32; 4],
    limit: [f32; 4],
) {
    let target = match prim.clip {
        Some(ci) => format!("clip:{ci}/{}:{}", prim.prefix, prim.index),
        None => format!("{}:{}", prim.prefix, prim.index),
    };
    let tier = if is_muted { "muted" } else { "primary" };
    out.push(AuditWarning {
        kind: AuditKind::LowContrast,
        target,
        detail: format!("contrast ratio {ratio:.2}:1 below {min_ratio:.2}:1 ({tier} tier)"),
        rect: text_rect,
        limit_rect: limit,
    });
}

fn check_ui_text(
    dl: &UiDrawList,
    t: &UiText,
    clip_index: Option<usize>,
    index: usize,
    limit: [f32; 4],
    cfg: &AuditConfig,
    out: &mut Vec<AuditWarning>,
) {
    let finite = t.pos[0].is_finite()
        && t.pos[1].is_finite()
        && color_finite(t.color)
        && t.font_px.is_finite()
        && t.z.is_finite()
        && t.max_width.is_none_or(f32::is_finite);
    let prim = PrimRef {
        clip: clip_index,
        prefix: "text",
        index,
    };
    if !finite {
        push_indexed(
            out,
            AuditKind::NonFiniteDraw,
            prim,
            "non-finite text position, color, font_px, max_width, or z",
            [t.pos[0], t.pos[1], t.max_width.unwrap_or(0.0), t.font_px],
            limit,
        );
        return;
    }
    if t.text.is_empty() || t.color[3] <= VISIBLE_ALPHA_EPS {
        return;
    }
    if t.font_px <= 0.0 {
        push_indexed(
            out,
            AuditKind::ZeroSizeDraw,
            prim,
            "visible text run has non-positive font_px",
            [t.pos[0], t.pos[1], t.max_width.unwrap_or(0.0), t.font_px],
            limit,
        );
        return;
    }

    let adv = text_width(&t.text, t.font_px, cfg.char_aspect);
    let box_w = match t.max_width {
        Some(max_w) if max_w > 0.0 => adv.min(max_w),
        _ => adv,
    };
    let text_rect = [t.pos[0], t.pos[1], box_w.max(1e-3), t.font_px];
    if clip_index.is_some() {
        if intersect_rects(text_rect, limit).is_none() {
            push_indexed(
                out,
                AuditKind::ClipViolation,
                prim,
                "clipped text run lies completely outside its clip viewport",
                text_rect,
                limit,
            );
        }
    } else if limit[2] <= 0.0
        || limit[3] <= 0.0
        || t.pos[0] < limit[0] - cfg.clip_tol
        || t.pos[1] < limit[1] - cfg.clip_tol
        || t.pos[0] >= limit[0] + limit[2] + cfg.clip_tol
        || t.pos[1] >= limit[1] + limit[3] + cfg.clip_tol
    {
        push_indexed(
            out,
            AuditKind::ClipViolation,
            prim,
            "unclipped visible text anchor falls outside surface bounds",
            text_rect,
            limit,
        );
    }

    if cfg.check_text_overflow {
        if let Some(max_w) = t.max_width {
            if max_w > 0.0 && adv > max_w + cfg.text_overflow_tol {
                push_indexed(
                    out,
                    AuditKind::TextOverflow,
                    prim,
                    "estimated text width exceeds max_width",
                    [t.pos[0], t.pos[1], adv, t.font_px],
                    [t.pos[0], t.pos[1], max_w, t.font_px],
                );
            }
        }
    }

    if cfg.check_contrast
        && t.color[3] >= cfg.min_contrast_alpha
        && t.text.chars().any(|c| !c.is_whitespace())
    {
        let sample = if clip_index.is_some() {
            intersect_rects(text_rect, limit).unwrap_or(text_rect)
        } else {
            text_rect
        };
        let px = sample[0] + sample[2] * 0.5;
        let py = sample[1] + sample[3] * 0.5;
        let bg = resolve_text_background(dl, clip_index, px, py, t.z, cfg);
        let fg_eff = composite_srgb_over(t.color, bg);
        let is_muted = cfg.muted_color.is_some_and(|mc| {
            (t.color[0] - mc[0]).abs() <= 1e-3
                && (t.color[1] - mc[1]).abs() <= 1e-3
                && (t.color[2] - mc[2]).abs() <= 1e-3
        });
        let min_ratio = if is_muted {
            cfg.muted_contrast_min
        } else {
            cfg.primary_contrast_min
        };
        let ratio = Color(fg_eff).contrast_ratio(Color(bg));
        if ratio < min_ratio {
            push_low_contrast(out, prim, ratio, min_ratio, is_muted, text_rect, limit);
        }
    }
}

/// Audit all emitted primitives in `dl`, appending any detected [`AuditWarning`]s into `out`.
///
/// Guarantees **zero heap allocations** whenever `dl` produces zero warnings.
pub fn audit_draw_list(dl: &UiDrawList, cfg: &AuditConfig, out: &mut Vec<AuditWarning>) {
    let (w, h) = dl.size;
    if !w.is_finite() || !h.is_finite() || w < 0.0 || h < 0.0 {
        push_named(
            out,
            AuditKind::NonFiniteDraw,
            "surface",
            "surface size is non-finite or negative".to_owned(),
            [0.0, 0.0, w, h],
            [0.0, 0.0, 0.0, 0.0],
        );
        return;
    }
    let viewport = [0.0, 0.0, w, h];

    for (i, r) in dl.rects.iter().enumerate() {
        check_ui_rect(r, None, i, viewport, cfg, out);
    }
    for (i, t) in dl.texts.iter().enumerate() {
        check_ui_text(dl, t, None, i, viewport, cfg, out);
    }

    for (ci, clip) in dl.clips.iter().enumerate() {
        let clip_prim = PrimRef {
            clip: None,
            prefix: "clip",
            index: ci,
        };
        if !rect_finite(clip.rect) {
            push_indexed(
                out,
                AuditKind::NonFiniteDraw,
                clip_prim,
                "non-finite clip viewport coordinate",
                clip.rect,
                viewport,
            );
            continue;
        }
        if clip.rect[2] <= 0.0 || clip.rect[3] <= 0.0 {
            push_indexed(
                out,
                AuditKind::ZeroSizeDraw,
                clip_prim,
                "degenerate zero-size clip region",
                clip.rect,
                viewport,
            );
            continue;
        }
        if rect_violates(clip.rect, viewport, cfg.clip_tol) {
            push_indexed(
                out,
                AuditKind::ClipViolation,
                clip_prim,
                "clip region escapes surface bounds",
                clip.rect,
                viewport,
            );
        }
        for (ri, r) in clip.rects.iter().enumerate() {
            check_ui_rect(r, Some(ci), ri, clip.rect, cfg, out);
        }
        for (ti, t) in clip.texts.iter().enumerate() {
            check_ui_text(dl, t, Some(ci), ti, clip.rect, cfg, out);
        }
    }

    for hb in &dl.hit_boxes {
        if !rect_finite(hb.rect) {
            push_named(
                out,
                AuditKind::NonFiniteDraw,
                &hb.id,
                "non-finite hit box coordinate".to_owned(),
                hb.rect,
                viewport,
            );
            continue;
        }
        if hb.rect[2] <= 0.0 || hb.rect[3] <= 0.0 {
            push_named(
                out,
                AuditKind::ZeroSizeDraw,
                &hb.id,
                "degenerate zero-size hit box".to_owned(),
                hb.rect,
                viewport,
            );
            continue;
        }
        if rect_violates(hb.rect, viewport, cfg.clip_tol) {
            push_named(
                out,
                AuditKind::OffscreenHitBox,
                &hb.id,
                "hit box extends outside surface bounds".to_owned(),
                hb.rect,
                viewport,
            );
        }
    }

    for i in 0..dl.hit_boxes.len() {
        let a = &dl.hit_boxes[i];
        let a_valid = rect_finite(a.rect) && a.rect[2] > 0.0 && a.rect[3] > 0.0;
        let already_reported_dup =
            !a.id.is_empty() && dl.hit_boxes[..i].iter().any(|prev| prev.id == a.id);
        let mut emitted_dup_for_i = false;
        for b in &dl.hit_boxes[(i + 1)..] {
            if !a.id.is_empty() && !already_reported_dup && !emitted_dup_for_i && a.id == b.id {
                emitted_dup_for_i = true;
                push_named(
                    out,
                    AuditKind::DuplicateHitId,
                    &a.id,
                    "duplicate hit box id in draw list".to_owned(),
                    a.rect,
                    b.rect,
                );
            }
            if cfg.check_hit_overlap && a_valid {
                if let Some(inter) = intersect_rects(a.rect, b.rect) {
                    if inter[2] * inter[3] > cfg.overlap_area_tol
                        && !rect_contains(a.rect, b.rect, cfg.clip_tol)
                        && !rect_contains(b.rect, a.rect, cfg.clip_tol)
                    {
                        push_named(
                            out,
                            AuditKind::InteractiveOverlap,
                            &a.id,
                            format!("hit box overlaps '{}'", b.id),
                            inter,
                            b.rect,
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draw::{UiClipRegion, UiHitBox};

    #[test]
    fn counterfactual_auditor_catches_every_defect_kind() {
        let mut out = Vec::new();
        let strict = AuditConfig::strict();

        // 1. Clean draw list -> 0 warnings.
        let mut clean = UiDrawList::new(200.0, 100.0);
        clean.rects.push(UiRect {
            rect: [4.0, 4.0, 192.0, 92.0],
            fill: [0.1, 0.1, 0.1, 1.0],
            border: [0.3, 0.3, 0.3, 1.0],
            border_width: 1.0,
            radius: 4.0,
            corners: 0,
            z: 0.0,
        });
        clean.texts.push(UiText::plain(
            [10.0, 10.0],
            "ok",
            [1.0, 1.0, 1.0, 1.0],
            12.0,
            Some(80.0),
            0.1,
        ));
        clean.hit_boxes.push(UiHitBox {
            id: "btn:a".to_owned(),
            rect: [10.0, 10.0, 50.0, 24.0],
        });
        clean.hit_boxes.push(UiHitBox {
            id: "btn:b".to_owned(),
            rect: [70.0, 10.0, 50.0, 24.0],
        });
        audit_draw_list(&clean, &strict, &mut out);
        assert!(out.is_empty(), "clean frame had warnings: {out:?}");

        // 2. NonFiniteDraw
        let mut bad = clean.clone();
        bad.rects[0].rect[0] = f32::NAN;
        audit_draw_list(&bad, &strict, &mut out);
        assert!(out.iter().any(|w| w.kind == AuditKind::NonFiniteDraw));
        out.clear();

        // 3. ZeroSizeDraw
        let mut bad = clean.clone();
        bad.rects[0].rect[2] = 0.0;
        audit_draw_list(&bad, &strict, &mut out);
        assert!(out.iter().any(|w| w.kind == AuditKind::ZeroSizeDraw));
        out.clear();

        // 4. ClipViolation (rect, clip region, offscreen text, wholly-outside clip child, zero-size surface)
        let mut bad = clean.clone();
        bad.rects[0].rect = [180.0, 4.0, 40.0, 20.0];
        bad.texts[0].pos = [5000.0, -900.0];
        bad.clips.push(UiClipRegion {
            rect: [0.0, 0.0, 250.0, 50.0],
            rects: vec![UiRect {
                rect: [9000.0, 9000.0, 20.0, 20.0],
                fill: [1.0, 1.0, 1.0, 1.0],
                border: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                corners: 0,
                z: 0.0,
            }],
            texts: Vec::new(),
            ..UiClipRegion::default()
        });
        audit_draw_list(&bad, &strict, &mut out);
        assert_eq!(
            out.iter()
                .filter(|w| w.kind == AuditKind::ClipViolation)
                .count(),
            4,
            "expected rect, text, clip region, and off-clip child violations: {out:?}"
        );
        assert!(
            out.iter().any(|w| w.target == "clip:0/rect:0"),
            "clip child target must include clip index: {out:?}"
        );
        out.clear();

        // Zero-area surface with visible primitives must NOT skip bounds checks.
        let mut zero_surf = clean.clone();
        zero_surf.size = (0.0, 100.0);
        audit_draw_list(&zero_surf, &strict, &mut out);
        assert!(
            out.iter().any(|w| w.kind == AuditKind::ClipViolation)
                && out.iter().any(|w| w.kind == AuditKind::OffscreenHitBox),
            "zero-area surface must report violations: {out:?}"
        );
        out.clear();

        // 5. TextOverflow
        let mut bad = clean.clone();
        bad.texts[0].text = "this single line definitely overflows".to_owned();
        bad.texts[0].max_width = Some(20.0);
        audit_draw_list(&bad, &strict, &mut out);
        assert!(out.iter().any(|w| w.kind == AuditKind::TextOverflow));
        out.clear();

        // 6. OffscreenHitBox
        let mut bad = clean.clone();
        bad.hit_boxes[0].rect = [190.0, 10.0, 30.0, 24.0];
        audit_draw_list(&bad, &strict, &mut out);
        assert!(out.iter().any(|w| w.kind == AuditKind::OffscreenHitBox));
        out.clear();

        // 7. DuplicateHitId — three identical IDs emit exactly ONE deduplicated warning.
        let mut bad = clean.clone();
        bad.hit_boxes[1].id = "btn:a".to_owned();
        bad.hit_boxes.push(UiHitBox {
            id: "btn:a".to_owned(),
            rect: [130.0, 10.0, 50.0, 24.0],
        });
        audit_draw_list(&bad, &strict, &mut out);
        assert_eq!(
            out.iter()
                .filter(|w| w.kind == AuditKind::DuplicateHitId)
                .count(),
            1,
            "duplicate id should be reported once per unique id: {out:?}"
        );
        out.clear();

        // 8. InteractiveOverlap (partial sibling overlap caught; full containment allowed)
        let mut bad = clean.clone();
        bad.hit_boxes[1].rect = [40.0, 10.0, 50.0, 24.0];
        audit_draw_list(&bad, &strict, &mut out);
        assert!(out.iter().any(|w| w.kind == AuditKind::InteractiveOverlap));
        out.clear();

        // Full containment (e.g. close button nested inside titlebar drag bar) is NOT flagged.
        let mut nested = clean;
        nested.hit_boxes[0].rect = [0.0, 0.0, 200.0, 24.0];
        nested.hit_boxes[1].rect = [176.0, 2.0, 20.0, 20.0];
        audit_draw_list(&nested, &strict, &mut out);
        assert!(
            out.is_empty(),
            "nested button inside parent bar must not trigger overlap: {out:?}"
        );
    }

    #[test]
    fn contrast_audit_is_opt_in_and_passes_all_12_presets_two_tier() {
        assert!(!AuditConfig::default().check_contrast);
        assert!(!AuditConfig::strict().check_contrast);
        assert_eq!(AuditKind::LowContrast.slug(), "low_contrast");

        // Low-contrast text produces ZERO warnings under default() and strict() (Stage-neutral).
        let mut bad = UiDrawList::new(200.0, 60.0);
        bad.rects.push(UiRect {
            rect: [0.0, 0.0, 200.0, 60.0],
            fill: [0.10, 0.10, 0.12, 1.0],
            border: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            corners: 0,
            z: 0.0,
        });
        bad.texts.push(UiText::plain(
            [10.0, 10.0],
            "muddy",
            [0.16, 0.16, 0.18, 1.0],
            14.0,
            Some(180.0),
            0.1,
        ));
        let mut out = Vec::new();
        audit_draw_list(&bad, &AuditConfig::default(), &mut out);
        assert!(out.is_empty());
        audit_draw_list(&bad, &AuditConfig::strict(), &mut out);
        assert!(out.is_empty());

        // Enabling opt-in contrast audit catches the muddy text immediately.
        audit_draw_list(&bad, &AuditConfig::strict().with_contrast_audit(), &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind, AuditKind::LowContrast);
        out.clear();

        // All 12 curated presets pass two-tier (4.5 primary / 2.8 muted) on bg_panel and bg_raised.
        for preset in crate::theme::THEME_PRESETS {
            let tokens = (preset.build_tokens)();
            let cfg = AuditConfig::strict()
                .for_theme(&tokens)
                .with_canvas_bg(preset.clear_color)
                .with_contrast_audit();
            assert_eq!(cfg.muted_color, Some(tokens.text_muted.0));

            let mut dl = UiDrawList::new(400.0, 160.0);
            dl.rects.push(UiRect {
                rect: [0.0, 0.0, 400.0, 80.0],
                fill: tokens.bg_panel.0,
                border: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                corners: 0,
                z: 0.04,
            });
            dl.rects.push(UiRect {
                rect: [0.0, 80.0, 400.0, 80.0],
                fill: tokens.bg_raised.0,
                border: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                corners: 0,
                z: 0.04,
            });
            dl.texts.push(UiText::plain(
                [12.0, 12.0],
                "Primary on panel",
                tokens.text_primary.0,
                13.0,
                Some(360.0),
                0.14,
            ));
            dl.texts.push(UiText::plain(
                [12.0, 42.0],
                "Muted on panel",
                tokens.text_muted.0,
                13.0,
                Some(360.0),
                0.14,
            ));
            dl.texts.push(UiText::plain(
                [12.0, 92.0],
                "Primary on raised",
                tokens.text_primary.0,
                13.0,
                Some(360.0),
                0.14,
            ));
            dl.texts.push(UiText::plain(
                [12.0, 122.0],
                "Muted on raised",
                tokens.text_muted.0,
                13.0,
                Some(360.0),
                0.14,
            ));
            audit_draw_list(&dl, &cfg, &mut out);
            assert!(
                out.is_empty(),
                "preset {} failed two-tier contrast audit: {out:?}",
                preset.name
            );
        }
    }

    #[test]
    fn contrast_audit_handles_two_tiers_translucent_stack_clips_and_alpha_skip() {
        let muted = [0.46, 0.46, 0.50, 1.0]; // ~3.2:1 over black: passes muted (2.8), fails primary (4.5)
        let cfg = AuditConfig::strict()
            .with_canvas_bg([0.05, 0.05, 0.06, 1.0])
            .with_contrast_audit();
        let mut cfg_with_muted = cfg;
        cfg_with_muted.muted_color = Some(muted);

        let mut dl = UiDrawList::new(300.0, 200.0);
        // 1. Text matching `muted_color` at ~3.2:1 passes muted tier, fails primary tier.
        dl.texts.push(UiText::plain(
            [10.0, 10.0],
            "muted ok",
            muted,
            13.0,
            Some(200.0),
            0.1,
        ));
        // 2. Dimmed text (alpha < 0.55) is intentionally skipped.
        dl.texts.push(UiText::plain(
            [10.0, 40.0],
            "disabled",
            [0.2, 0.2, 0.2, 0.40],
            13.0,
            Some(200.0),
            0.1,
        ));
        let mut out = Vec::new();
        audit_draw_list(&dl, &cfg_with_muted, &mut out);
        assert!(out.is_empty(), "muted + dimmed should pass: {out:?}");
        // Without muted_color, the same ~3.2:1 text fails primary 4.5:1 tier.
        audit_draw_list(&dl, &cfg, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind, AuditKind::LowContrast);
        out.clear();

        // 3. Stack of translucent light overlays washes out white text and triggers LowContrast.
        let mut wash = UiDrawList::new(300.0, 120.0);
        wash.rects.push(UiRect {
            rect: [0.0, 0.0, 300.0, 120.0],
            fill: [0.02, 0.02, 0.03, 1.0],
            border: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            corners: 0,
            z: 0.01,
        });
        // Push 10 translucent white layers (exceeding 8-entry stack buffer) to test overflow safety.
        for i in 0..10 {
            wash.rects.push(UiRect {
                rect: [0.0, 0.0, 300.0, 120.0],
                fill: [1.0, 1.0, 1.0, 0.25],
                border: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                corners: 0,
                z: 0.02 + i as f32 * 0.005,
            });
        }
        wash.texts.push(UiText::plain(
            [10.0, 20.0],
            "washed out",
            [1.0, 1.0, 1.0, 1.0],
            14.0,
            Some(200.0),
            0.2,
        ));
        audit_draw_list(&wash, &cfg, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind, AuditKind::LowContrast);
        out.clear();

        // 4. Clipped text inside UiClipRegion composites unclipped card + clipped row fills.
        let mut clipped = UiDrawList::new(300.0, 120.0);
        clipped.rects.push(UiRect {
            rect: [0.0, 0.0, 300.0, 120.0],
            fill: [0.95, 0.95, 0.95, 1.0],
            border: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            corners: 0,
            z: 0.01,
        });
        clipped.clips.push(UiClipRegion {
            rect: [10.0, 10.0, 280.0, 100.0],
            rects: Vec::new(),
            texts: vec![UiText::plain(
                [20.0, 20.0],
                "white on white card",
                [0.98, 0.98, 0.98, 1.0],
                14.0,
                Some(200.0),
                0.2,
            )],
            ..UiClipRegion::default()
        });
        audit_draw_list(&clipped, &cfg, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind, AuditKind::LowContrast);
        assert_eq!(out[0].target, "clip:0/text:0");
    }
}
