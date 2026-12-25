//! Layout constants, frame/viewport metrics, and visible-link hit resolution for Guide / Viewer.

use super::model::{GuideLayoutMetrics, GuideModel, RenderedGuideLink};
use crate::layout::clean_non_neg;
use crate::markdown::{
    content_source_gutter_width, GuideLineKind, WrappedLinkSpan, CONTENT_MAX_FONT_PX,
    CONTENT_MIN_FONT_PX,
};
use crate::scroll::SCROLLBAR_GUTTER_PX;
use crate::theme::ThemeTokens;

/// Baseline UI font size (px) corresponding to the historical `20 px` line pitch and `46 px`
/// source-line gutter.
pub(super) const BASE_GUIDE_FONT_PX: f32 = 13.0;

pub(super) const HEADER_H: f32 = 36.0;
pub(super) const FOOTER_H: f32 = 38.0;
pub(super) const CONTENT_PAD: f32 = 12.0;
pub(super) const CONTENT_GAP: f32 = 7.0;
pub(super) const SEARCH_BAR_H: f32 = 30.0;
pub(super) const SECTION_HEADER_H: f32 = 26.0;
pub(super) const SIDEBAR_PAD: f32 = 8.0;
pub(super) const SIDEBAR_TAB_H: f32 = 28.0;
pub(super) const SIDEBAR_TAB_GAP: f32 = 4.0;
pub(super) const SIDEBAR_HINT_RESERVE: f32 = 54.0;

/// Shared outer chrome dimensions used by both `guide_layout_metrics_for` and `build_guide`.
#[derive(Clone, Copy)]
pub(super) struct GuideFrame {
    pub(super) header_h: f32,
    pub(super) footer_h: f32,
    pub(super) show_sidebar: bool,
    pub(super) sidebar_w: f32,
}

impl GuideFrame {
    pub(super) fn compute(w: f32, h: f32, model: &GuideModel) -> Self {
        let show_sidebar = model.sidebar_visible();
        Self {
            header_h: HEADER_H.min(h * 0.2),
            footer_h: FOOTER_H.min(h * 0.2),
            show_sidebar,
            sidebar_w: if show_sidebar {
                guide_sidebar_width(w)
            } else {
                0.0
            },
        }
    }
}

impl GuideLayoutMetrics {
    /// Content-local `(y0, y1)` vertical span for left TOC tab `index`.
    #[must_use]
    pub fn sidebar_tab_span(index: usize) -> (f32, f32) {
        let pitch = SIDEBAR_TAB_H + SIDEBAR_TAB_GAP;
        let y0 = SIDEBAR_PAD + index as f32 * pitch;
        (y0, y0 + SIDEBAR_TAB_H)
    }
}

/// Compute the scaled visual row height (px) for Guide / File Viewer content at `content_font_px`
/// (`20.0 px` exact parity at `13.0 px`).
#[must_use]
pub fn guide_line_height(content_font_px: f32) -> f32 {
    let px = clean_non_neg(content_font_px).clamp(CONTENT_MIN_FONT_PX, CONTENT_MAX_FONT_PX);
    (px * (20.0 / BASE_GUIDE_FONT_PX)).round().max(12.0)
}

/// Compute the scaled source-line gutter width (px) for `content_font_px` (`46.0 px` at `13.0 px`).
#[must_use]
pub fn guide_source_gutter_width(content_font_px: f32) -> f32 {
    content_source_gutter_width(content_font_px)
}

fn guide_sidebar_width(window_w: f32) -> f32 {
    (window_w * 0.24).clamp(160.0, 214.0).min(window_w * 0.42)
}

/// Compute the right-pane text budget in pixels for a guide/viewer window of `size` with or
/// without the left section rail.
#[must_use]
pub fn guide_content_width_px_for(size: (f32, f32), show_sidebar: bool) -> f32 {
    let w = clean_non_neg(size.0);
    let sidebar_w = if show_sidebar {
        guide_sidebar_width(w)
    } else {
        0.0
    };
    let pane_w = (w - sidebar_w).max(0.0);
    (pane_w - CONTENT_PAD * 2.0 - SCROLLBAR_GUTTER_PX).max(80.0)
}

/// Compute the right-pane text budget in pixels for a two-pane guide window of `size`.
#[must_use]
pub fn guide_content_width_px(size: (f32, f32)) -> f32 {
    guide_content_width_px_for(size, true)
}

/// Compute how many wrapped visual lines fit inside the content viewport for `size` at the
/// default `13 px` content font size.
#[must_use]
pub fn guide_visible_lines(size: (f32, f32)) -> usize {
    guide_visible_lines_for(size, BASE_GUIDE_FONT_PX)
}

/// Compute how many wrapped visual lines fit inside the content viewport for `size` at
/// `content_font_px`.
#[must_use]
pub fn guide_visible_lines_for(size: (f32, f32), content_font_px: f32) -> usize {
    let view_h = body_viewport_height(size);
    (view_h / guide_line_height(content_font_px)).floor() as usize
}

fn body_viewport_height(size: (f32, f32)) -> f32 {
    let h = clean_non_neg(size.1);
    let header_h = HEADER_H.min(h * 0.2);
    let footer_h = FOOTER_H.min(h * 0.2);
    let body_h = (h - header_h - footer_h).max(0.0);
    (body_h - CONTENT_PAD * 2.0 - SEARCH_BAR_H - CONTENT_GAP - SECTION_HEADER_H - CONTENT_GAP)
        .max(0.0)
}

fn sidebar_content_height(tab_count: usize) -> f32 {
    if tab_count == 0 {
        0.0
    } else {
        SIDEBAR_PAD * 2.0
            + tab_count as f32 * SIDEBAR_TAB_H
            + (tab_count.saturating_sub(1)) as f32 * SIDEBAR_TAB_GAP
    }
}

pub(super) fn clean_scroll(raw: f32, max_scroll: f32) -> f32 {
    if raw.is_finite() {
        raw.clamp(0.0, max_scroll.max(0.0))
    } else {
        0.0
    }
}

/// Compute shared pixel scroll metrics for both the document body and left TOC rail.
#[must_use]
pub fn guide_layout_metrics(
    model: &GuideModel,
    size: (f32, f32),
    theme: &ThemeTokens,
) -> GuideLayoutMetrics {
    let content_px = model.effective_content_font_px(theme.font_px);
    guide_layout_metrics_for(model, size, content_px)
}

pub(super) fn guide_layout_metrics_for(
    model: &GuideModel,
    size: (f32, f32),
    content_font_px: f32,
) -> GuideLayoutMetrics {
    let (w, h) = (clean_non_neg(size.0), clean_non_neg(size.1));
    let line_height = guide_line_height(content_font_px);
    if w < 120.0 || h < 120.0 {
        return GuideLayoutMetrics {
            line_height,
            ..GuideLayoutMetrics::default()
        };
    }
    let frame = GuideFrame::compute(w, h, model);
    let body_h = (h - frame.header_h - frame.footer_h).max(0.0);

    let pane_x = frame.sidebar_w;
    let pane_w = (w - frame.sidebar_w).max(0.0);
    let x = pane_x + CONTENT_PAD;
    let inner_w = (pane_w - CONTENT_PAD * 2.0).max(0.0);
    let mut y = frame.header_h + CONTENT_PAD;
    let bottom = frame.header_h + body_h - CONTENT_PAD;
    let mut chrome_fits = false;
    if y + SEARCH_BAR_H <= bottom && inner_w > 40.0 {
        y += SEARCH_BAR_H + CONTENT_GAP;
        if y + SECTION_HEADER_H <= bottom && inner_w > 20.0 {
            y += SECTION_HEADER_H + CONTENT_GAP;
            chrome_fits = true;
        }
    }
    let vp_h = if chrome_fits {
        (bottom - y).max(0.0)
    } else {
        0.0
    };
    let body_viewport = if inner_w > 4.0 && vp_h >= line_height {
        [x, y, inner_w, vp_h]
    } else {
        [0.0; 4]
    };
    let body_content_height = model.lines.len() as f32 * line_height;
    let body_max_scroll_px = (body_content_height - body_viewport[3]).max(0.0);

    let sidebar_content_height = if frame.show_sidebar {
        sidebar_content_height(model.tabs.len())
    } else {
        0.0
    };
    let sidebar_viewport = if frame.show_sidebar && frame.sidebar_w > 1.0 && body_h > 0.0 {
        // Reserve footer hints at the bottom of the rail only when all tabs fit above them.
        let show_hints =
            frame.sidebar_w > 100.0 && sidebar_content_height + SIDEBAR_HINT_RESERVE <= body_h;
        let rail_vp_h = if show_hints {
            (body_h - SIDEBAR_HINT_RESERVE).max(0.0)
        } else {
            body_h
        };
        [
            0.0,
            frame.header_h,
            (frame.sidebar_w - 1.0).max(0.0),
            rail_vp_h,
        ]
    } else {
        [0.0; 4]
    };
    let sidebar_max_scroll_px = (sidebar_content_height - sidebar_viewport[3]).max(0.0);

    GuideLayoutMetrics {
        body_viewport,
        body_content_height,
        body_max_scroll_px,
        line_height,
        sidebar_viewport,
        sidebar_content_height,
        sidebar_max_scroll_px,
    }
}

/// Exact `[start, end)` line slice that [`build_guide`](super::build_guide) renders inside its
/// clipped viewport for `model` at `size` and `content_font_px` (returns `(0, 0)` when the
/// viewport cannot show a line).
pub(super) fn rendered_line_range_for(
    model: &GuideModel,
    size: (f32, f32),
    content_font_px: f32,
) -> (usize, usize) {
    let metrics = guide_layout_metrics_for(model, size, content_font_px);
    let vp_h = metrics.body_viewport[3];
    let total = model.lines.len();
    if total == 0 || vp_h < metrics.line_height || metrics.body_viewport[2] <= 4.0 {
        return (0, 0);
    }
    let scroll = clean_scroll(model.scroll_px, metrics.body_max_scroll_px);
    let line_h = metrics.line_height;
    let first = ((scroll / line_h).floor().max(0.0) as usize).min(total);
    let end = (((scroll + vp_h) / line_h).ceil().max(0.0) as usize)
        .min(total)
        .max(first);
    (first, end)
}

/// Whether line rendering emits clickable `guide:link:<idx>` hit boxes for this line kind.
fn line_kind_supports_links(kind: &GuideLineKind) -> bool {
    matches!(
        kind,
        GuideLineKind::Subheading
            | GuideLineKind::Paragraph
            | GuideLineKind::Bullet { .. }
            | GuideLineKind::Code { .. }
            | GuideLineKind::SourceLine { .. }
            | GuideLineKind::TableRow { .. }
    )
}

fn rendered_line_range(model: &GuideModel, size: (f32, f32)) -> (usize, usize) {
    let content_px = model.effective_content_font_px(BASE_GUIDE_FONT_PX);
    rendered_line_range_for(model, size, content_px)
}

/// Parse a `"guide:link:<idx>"` hit-box ID into its rendered link index.
#[must_use]
pub fn parse_guide_link_hit(hit_id: &str) -> Option<usize> {
    hit_id.strip_prefix("guide:link:")?.parse::<usize>().ok()
}

/// Enumerate all clickable links rendered in the visible viewport of
/// [`build_guide`](super::build_guide) in exact `"guide:link:<index>"` order.
#[must_use]
pub fn guide_rendered_links(model: &GuideModel, size: (f32, f32)) -> Vec<RenderedGuideLink> {
    let (start, end) = rendered_line_range(model, size);
    let mut out = Vec::new();
    let mut next_idx = 0usize;
    for (rel, line) in model.lines[start..end].iter().enumerate() {
        if !line_kind_supports_links(&line.kind) {
            continue;
        }
        for span in &line.links {
            out.push(RenderedGuideLink {
                index: next_idx,
                line_index: start + rel,
                span: span.clone(),
            });
            next_idx += 1;
        }
    }
    out
}

/// Look up the [`WrappedLinkSpan`] corresponding to `"guide:link:<index>"` in
/// [`build_guide`](super::build_guide).
#[must_use]
pub fn guide_link_at(
    model: &GuideModel,
    size: (f32, f32),
    index: usize,
) -> Option<WrappedLinkSpan> {
    let (start, end) = rendered_line_range(model, size);
    let mut next_idx = 0usize;
    for line in &model.lines[start..end] {
        if !line_kind_supports_links(&line.kind) {
            continue;
        }
        if index < next_idx + line.links.len() {
            return Some(line.links[index - next_idx].clone());
        }
        next_idx += line.links.len();
    }
    None
}
