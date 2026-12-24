//! Zero-allocation-on-clean post-encode layout auditor for [`UiDrawList`].
//!
//! Adapted from `anomalyco/blood` (`pkg/ui/inspect/audit.blood`, MIT License) to validate emitted
//! `glyph-ui` draw primitives (`rects`, `texts`, `hit_boxes`, `clips`) for non-finite coordinates,
//! degenerate zero-size draws, viewport clip spills, single-line text overflow, offscreen hit
//! boxes, duplicate hit IDs, and unintended hit-box overlaps.
//!
//! Clean draw lists trigger **zero** heap allocations when `out` is reused by the caller.

use serde::{Deserialize, Serialize};

use crate::draw::{approx_text_width, intersect_rects, UiDrawList, UiRect, UiText};

/// Minimum alpha for a fill or border channel to be considered visually drawn.
const VISIBLE_ALPHA_EPS: f32 = 0.004;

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
    /// Allowed subpixel tolerance (px) outside surface bounds before reporting [`AuditKind::ClipViolation`]
    /// or [`AuditKind::OffscreenHitBox`].
    pub clip_tol: f32,
    /// Allowed advance excess (px) past `UiText::max_width` before reporting [`AuditKind::TextOverflow`].
    pub text_overflow_tol: f32,
    /// Minimum intersection area (px²) before reporting [`AuditKind::InteractiveOverlap`].
    pub overlap_area_tol: f32,
    /// When `true`, compare estimated single-line display width against `UiText::max_width`.
    pub check_text_overflow: bool,
    /// When `true`, report overlapping pairs of non-nested hit boxes whose intersection exceeds
    /// `overlap_area_tol`.
    pub check_hit_overlap: bool,
}

impl Default for AuditConfig {
    fn default() -> Self {
        Self {
            clip_tol: 0.5,
            text_overflow_tol: 1.5,
            overlap_area_tol: 1.0,
            check_text_overflow: false,
            check_hit_overlap: false,
        }
    }
}

impl AuditConfig {
    /// Strict configuration enabling text-overflow and hit-box overlap checks in addition to
    /// geometry/clip/duplicate checks.
    #[must_use]
    pub const fn strict() -> Self {
        Self {
            clip_tol: 0.5,
            text_overflow_tol: 1.5,
            overlap_area_tol: 1.0,
            check_text_overflow: true,
            check_hit_overlap: true,
        }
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
    if !rect_finite(r) {
        return true;
    }
    if lim[2] <= 0.0 || lim[3] <= 0.0 {
        return false;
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

#[cold]
fn push_indexed(
    out: &mut Vec<AuditWarning>,
    kind: AuditKind,
    prefix: &str,
    index: usize,
    detail: &str,
    rect: [f32; 4],
    limit_rect: [f32; 4],
) {
    out.push(AuditWarning {
        kind,
        target: format!("{prefix}:{index}"),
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
    prefix: &str,
    index: usize,
    viewport: [f32; 4],
    clipped: bool,
    cfg: &AuditConfig,
    out: &mut Vec<AuditWarning>,
) {
    let finite = rect_finite(r.rect)
        && color_finite(r.fill)
        && color_finite(r.border)
        && r.border_width.is_finite()
        && r.radius.is_finite()
        && r.z.is_finite();
    if !finite {
        push_indexed(
            out,
            AuditKind::NonFiniteDraw,
            prefix,
            index,
            "non-finite rect geometry, color, border, radius, or z",
            r.rect,
            viewport,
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
            prefix,
            index,
            "visible rect has non-positive width or height",
            r.rect,
            viewport,
        );
        return;
    }
    if !clipped && rect_violates(r.rect, viewport, cfg.clip_tol) {
        push_indexed(
            out,
            AuditKind::ClipViolation,
            prefix,
            index,
            "unclipped visible rect spills outside surface bounds",
            r.rect,
            viewport,
        );
    }
}

fn check_ui_text(
    t: &UiText,
    prefix: &str,
    index: usize,
    viewport: [f32; 4],
    cfg: &AuditConfig,
    out: &mut Vec<AuditWarning>,
) {
    let finite = t.pos[0].is_finite()
        && t.pos[1].is_finite()
        && color_finite(t.color)
        && t.font_px.is_finite()
        && t.z.is_finite()
        && t.max_width.is_none_or(f32::is_finite);
    if !finite {
        push_indexed(
            out,
            AuditKind::NonFiniteDraw,
            prefix,
            index,
            "non-finite text position, color, font_px, max_width, or z",
            [t.pos[0], t.pos[1], t.max_width.unwrap_or(0.0), t.font_px],
            viewport,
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
            prefix,
            index,
            "visible text run has non-positive font_px",
            [t.pos[0], t.pos[1], t.max_width.unwrap_or(0.0), t.font_px],
            viewport,
        );
        return;
    }
    if cfg.check_text_overflow {
        if let Some(max_w) = t.max_width {
            if max_w > 0.0 {
                let adv = approx_text_width(&t.text, t.font_px);
                if adv > max_w + cfg.text_overflow_tol {
                    push_indexed(
                        out,
                        AuditKind::TextOverflow,
                        prefix,
                        index,
                        "estimated text width exceeds max_width",
                        [t.pos[0], t.pos[1], adv, t.font_px],
                        [t.pos[0], t.pos[1], max_w, t.font_px],
                    );
                }
            }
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
        check_ui_rect(r, "rect", i, viewport, false, cfg, out);
    }
    for (i, t) in dl.texts.iter().enumerate() {
        check_ui_text(t, "text", i, viewport, cfg, out);
    }

    for (ci, clip) in dl.clips.iter().enumerate() {
        if !rect_finite(clip.rect) {
            push_indexed(
                out,
                AuditKind::NonFiniteDraw,
                "clip",
                ci,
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
                "clip",
                ci,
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
                "clip",
                ci,
                "clip region escapes surface bounds",
                clip.rect,
                viewport,
            );
        }
        for (ri, r) in clip.rects.iter().enumerate() {
            check_ui_rect(r, "clip_rect", ri, clip.rect, true, cfg, out);
        }
        for (ti, t) in clip.texts.iter().enumerate() {
            check_ui_text(t, "clip_text", ti, clip.rect, cfg, out);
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
        for b in &dl.hit_boxes[(i + 1)..] {
            if !a.id.is_empty() && a.id == b.id {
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
        clean.texts.push(UiText {
            pos: [10.0, 10.0],
            text: "ok".to_owned(),
            color: [1.0, 1.0, 1.0, 1.0],
            font_px: 12.0,
            max_width: Some(80.0),
            z: 0.1,
        });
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

        // 4. ClipViolation (both rect and clip region)
        let mut bad = clean.clone();
        bad.rects[0].rect = [180.0, 4.0, 40.0, 20.0];
        bad.clips.push(UiClipRegion {
            rect: [0.0, 0.0, 250.0, 50.0],
            rects: Vec::new(),
            texts: Vec::new(),
        });
        audit_draw_list(&bad, &strict, &mut out);
        assert_eq!(
            out.iter()
                .filter(|w| w.kind == AuditKind::ClipViolation)
                .count(),
            2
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

        // 7. DuplicateHitId
        let mut bad = clean.clone();
        bad.hit_boxes[1].id = "btn:a".to_owned();
        audit_draw_list(&bad, &strict, &mut out);
        assert!(out.iter().any(|w| w.kind == AuditKind::DuplicateHitId));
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
}
