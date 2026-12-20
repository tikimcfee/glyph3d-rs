//! Native floating two-pane (or auto-single-pane) Stage User Guide & File/Markdown Viewer.
//!
//! Renders documents parsed by [`crate::markdown`] into a deterministic [`UiDrawList`] matching
//! Stage's opaque floating window aesthetic (zero `egui`, zero extra crate dependencies), with
//! optional left-pane section rail, custom header title/subtitle, `< Back` navigation, `:line`
//! focus highlighting, and clickable `"guide:link:<idx>"` hit boxes.

use serde::{Deserialize, Serialize};

use crate::display_width::display_width;
use crate::draw::{
    clean_color, clip_to_bounds, safe_border, safe_radius, text_y_centered, UiClipRegion,
    UiDrawList, UiHitBox, UiRect, UiText,
};
use crate::layout::clean_non_neg;
use crate::scroll::{paint_scrollbar, SCROLLBAR_GUTTER_PX};
use crate::theme::{Color, ThemeTokens};

pub use crate::markdown::{
    clean_inline_markdown, content_font_sizes, content_source_gutter_width, layout_document,
    layout_guide_section, layout_guide_section_with_aspect, layout_markdown_snippet,
    layout_plain_text, layout_plain_text_with_aspect, parse_guide_markdown, parse_inline_spans,
    slugify_heading, wrap_chars, wrap_text_with_links, DocumentMode, GuideBlock, GuideDisplayLine,
    GuideLineKind, GuideSection, InlineSpan, InlineStyle, WrappedLinkSpan, CONTENT_MAX_FONT_PX,
    CONTENT_MIN_FONT_PX,
};

/// Default logical window size `(width, height)` for the floating Stage User Guide / File Viewer.
pub const GUIDE_DEFAULT_SIZE: (f32, f32) = (860.0, 620.0);
/// Default monospace cell aspect ratio (`advance / font_px`) used when a host does not pass live
/// font metrics into [`GuideModel::char_aspect`].
pub const DEFAULT_CHAR_ASPECT: f32 = 0.6;
/// Baseline UI font size (px) corresponding to the historical `20 px` line pitch and `46 px`
/// source-line gutter.
const BASE_GUIDE_FONT_PX: f32 = 13.0;

fn default_char_aspect() -> f32 {
    DEFAULT_CHAR_ASPECT
}

const HEADER_H: f32 = 36.0;
const FOOTER_H: f32 = 38.0;
const CONTENT_PAD: f32 = 12.0;
const CONTENT_GAP: f32 = 7.0;
const SEARCH_BAR_H: f32 = 30.0;
const SECTION_HEADER_H: f32 = 26.0;
const SIDEBAR_PAD: f32 = 8.0;
const SIDEBAR_TAB_H: f32 = 28.0;
const SIDEBAR_TAB_GAP: f32 = 4.0;
const SIDEBAR_HINT_RESERVE: f32 = 54.0;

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

/// One left-pane navigation tab in [`GuideModel`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuideTabItem {
    pub id: String,
    pub title: String,
    pub active: bool,
    /// Optional match count badge shown while a search filter is active.
    pub match_count: Option<usize>,
}

/// Complete view model rendered by [`build_guide`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GuideModel {
    /// Header title; defaults to `"Stage User Guide"` when empty.
    #[serde(default)]
    pub window_title: String,
    /// Optional subtle header subtitle (for example a file path or `host:/path/to/file.md`).
    #[serde(default)]
    pub subtitle: String,
    /// Override whether the left section sidebar is shown (`None` = auto: `tabs.len() > 1`).
    #[serde(default)]
    pub show_sidebar: Option<bool>,
    /// Show a `< Back` history navigation button (`guide:nav:back`).
    #[serde(default)]
    pub can_go_back: bool,
    /// Optional 1-based source line number highlighted inside the viewport.
    #[serde(default)]
    pub focus_line: Option<u32>,
    /// Live monospace character aspect ratio (`advance / font_px`, matching `StageFont::aspect`).
    /// Defaults to [`DEFAULT_CHAR_ASPECT`] (`0.6`).
    #[serde(default = "default_char_aspect")]
    pub char_aspect: f32,
    /// Optional content font size override (logical px, clamped to `8..=48`). When `None`,
    /// document content inherits `theme.font_px`.
    #[serde(default)]
    pub content_font_px: Option<f32>,
    pub tabs: Vec<GuideTabItem>,
    pub active_title: String,
    pub active_index: usize,
    pub section_count: usize,
    pub search_query: String,
    pub search_focused: bool,
    pub search_match_count: usize,
    pub lines: Vec<GuideDisplayLine>,
    /// Vertical pixel scroll offset for the document body (`0.0..=body_max_scroll_px`).
    #[serde(default)]
    pub scroll_px: f32,
    /// Vertical pixel scroll offset for the left section/TOC rail (`0.0..=sidebar_max_scroll_px`).
    #[serde(default)]
    pub sidebar_scroll_px: f32,
}

impl Default for GuideModel {
    fn default() -> Self {
        Self {
            window_title: String::new(),
            subtitle: String::new(),
            show_sidebar: None,
            can_go_back: false,
            focus_line: None,
            char_aspect: DEFAULT_CHAR_ASPECT,
            content_font_px: None,
            tabs: Vec::new(),
            active_title: String::new(),
            active_index: 0,
            section_count: 0,
            search_query: String::new(),
            search_focused: false,
            search_match_count: 0,
            lines: Vec::new(),
            scroll_px: 0.0,
            sidebar_scroll_px: 0.0,
        }
    }
}

/// Shared layout metrics for [`build_guide`] and [`ScrollState`](crate::scroll::ScrollState)
/// covering both the document body and the left section/TOC sidebar rail.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GuideLayoutMetrics {
    /// Scrollable document body clip viewport `[x, y, width, height]`.
    pub body_viewport: [f32; 4],
    /// Total pixel content height of all wrapped lines.
    pub body_content_height: f32,
    /// Maximum vertical scroll offset for the document body.
    pub body_max_scroll_px: f32,
    /// Visual line pitch (px) at the active `content_font_px`.
    pub line_height: f32,
    /// Scrollable left TOC rail clip viewport `[x, y, width, height]` (`[0; 4]` when hidden).
    pub sidebar_viewport: [f32; 4],
    /// Total pixel content height of all left TOC tabs.
    pub sidebar_content_height: f32,
    /// Maximum vertical scroll offset for the left TOC rail.
    pub sidebar_max_scroll_px: f32,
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

impl GuideModel {
    /// Whether the left section rail is visible for this model.
    #[must_use]
    pub fn sidebar_visible(&self) -> bool {
        self.show_sidebar.unwrap_or(self.tabs.len() > 1)
    }

    /// Validated finite character aspect ratio in `(0.1..=2.0]`, falling back to
    /// [`DEFAULT_CHAR_ASPECT`] (`0.6`).
    #[must_use]
    pub fn effective_char_aspect(&self) -> f32 {
        if self.char_aspect.is_finite() && self.char_aspect > 0.1 && self.char_aspect <= 2.0 {
            self.char_aspect
        } else {
            DEFAULT_CHAR_ASPECT
        }
    }

    /// Effective clamped document content font size in logical pixels (`8..=48`), falling back to
    /// `fallback_px` when [`Self::content_font_px`] is `None` or non-finite.
    #[must_use]
    pub fn effective_content_font_px(&self, fallback_px: f32) -> f32 {
        let raw = self
            .content_font_px
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(fallback_px);
        clean_non_neg(raw).clamp(CONTENT_MIN_FONT_PX, CONTENT_MAX_FONT_PX)
    }
}

/// One clickable link rendered inside the visible viewport, paired with its `"guide:link:<index>"`
/// hit-box index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedGuideLink {
    pub index: usize,
    pub line_index: usize,
    pub span: WrappedLinkSpan,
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

fn clean_scroll(raw: f32, max_scroll: f32) -> f32 {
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

fn guide_layout_metrics_for(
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
    let header_h = HEADER_H.min(h * 0.2);
    let footer_h = FOOTER_H.min(h * 0.2);
    let show_sidebar = model.sidebar_visible();
    let sidebar_w = if show_sidebar {
        guide_sidebar_width(w)
    } else {
        0.0
    };
    let body_h = (h - header_h - footer_h).max(0.0);

    let pane_x = sidebar_w;
    let pane_w = (w - sidebar_w).max(0.0);
    let x = pane_x + CONTENT_PAD;
    let inner_w = (pane_w - CONTENT_PAD * 2.0).max(0.0);
    let mut y = header_h + CONTENT_PAD;
    let bottom = header_h + body_h - CONTENT_PAD;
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

    let sidebar_content_height = if show_sidebar {
        sidebar_content_height(model.tabs.len())
    } else {
        0.0
    };
    let sidebar_viewport = if show_sidebar && sidebar_w > 1.0 && body_h > 0.0 {
        // Reserve footer hints at the bottom of the rail only when all tabs fit above them.
        let show_hints =
            sidebar_w > 100.0 && sidebar_content_height + SIDEBAR_HINT_RESERVE <= body_h;
        let rail_vp_h = if show_hints {
            (body_h - SIDEBAR_HINT_RESERVE).max(0.0)
        } else {
            body_h
        };
        [0.0, header_h, (sidebar_w - 1.0).max(0.0), rail_vp_h]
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

/// Exact `[start, end)` line slice that [`build_guide`] renders inside its clipped viewport for
/// `model` at `size` and `content_font_px` (returns `(0, 0)` when the viewport cannot show a line).
fn rendered_line_range_for(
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

/// Whether [`Painter::draw_line`] emits clickable `guide:link:<idx>` hit boxes for this line kind.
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

/// Enumerate all clickable links rendered in the visible viewport of [`build_guide`] in exact
/// `"guide:link:<index>"` order.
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

/// Look up the [`WrappedLinkSpan`] corresponding to `"guide:link:<index>"` in [`build_guide`].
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

#[derive(Clone, Copy)]
struct Look {
    fill: Color,
    border: Color,
    border_width: f32,
    text: Color,
}

impl Look {
    const fn new(fill: Color, border: Color, border_width: f32, text: Color) -> Self {
        Self {
            fill,
            border,
            border_width,
            text,
        }
    }
}

/// Build the native floating Stage User Guide / File Viewer surface.
///
/// All geometry is deterministic, finite, clamped inside `(0..size.0, 0..size.1)`, and passes
/// [`crate::validate_draw_list`].
#[must_use]
pub fn build_guide(model: &GuideModel, size: (f32, f32), theme: &ThemeTokens) -> UiDrawList {
    let (w, h) = (clean_non_neg(size.0), clean_non_neg(size.1));
    let font_px = clean_non_neg(theme.font_px).clamp(9.0, 18.0);
    let (content_font_px, content_small_px, content_tiny_px) =
        content_font_sizes(model.effective_content_font_px(theme.font_px));
    let line_h = guide_line_height(content_font_px);
    let source_gutter_w = guide_source_gutter_width(content_font_px);
    let mut p = Painter {
        dl: UiDrawList::new(w, h),
        active_clip: None,
        theme,
        font_px,
        small_px: (font_px - 1.5).clamp(8.5, 15.0),
        tiny_px: (font_px - 2.5).clamp(8.0, 14.0),
        content_font_px,
        content_small_px,
        content_tiny_px,
        line_h,
        source_gutter_w,
        char_aspect: model.effective_char_aspect(),
        next_link_idx: 0,
    };
    let Some(card) = p.clip([0.0, 0.0, w, h]) else {
        return p.dl;
    };
    let roomy = w >= 120.0 && h >= 120.0;
    let outline = theme.border_width.max(if roomy { 1.5 } else { 0.0 });
    let panel = theme.bg_panel.with_alpha(1.0);
    p.outlined(
        card,
        panel,
        (theme.border_focused, outline),
        theme.radius_md,
        0.0,
    );
    if !roomy {
        return p.dl;
    }

    let header_h = HEADER_H.min(h * 0.2);
    let footer_h = FOOTER_H.min(h * 0.2);
    let show_sidebar = model.sidebar_visible();
    let sidebar_w = if show_sidebar {
        guide_sidebar_width(w)
    } else {
        0.0
    };
    let body_h = h - (header_h + footer_h);

    if let Some(rect) = p.clip([0.0, 0.0, w, header_h]) {
        p.header(rect, model);
    }
    if show_sidebar {
        if let Some(rect) = p.clip([0.0, header_h, sidebar_w, body_h]) {
            p.sidebar(rect, model);
        }
    }
    if let Some(rect) = p.clip([sidebar_w, header_h, w - sidebar_w, body_h]) {
        p.content(rect, model);
    }
    if let Some(rect) = p.clip([0.0, header_h + body_h, w, footer_h]) {
        p.footer(rect, model);
    }
    p.dl
}

struct Painter<'a> {
    dl: UiDrawList,
    active_clip: Option<UiClipRegion>,
    theme: &'a ThemeTokens,
    font_px: f32,
    small_px: f32,
    tiny_px: f32,
    content_font_px: f32,
    content_small_px: f32,
    content_tiny_px: f32,
    line_h: f32,
    source_gutter_w: f32,
    char_aspect: f32,
    next_link_idx: usize,
}

impl Painter<'_> {
    fn begin_clip(&mut self, rect: [f32; 4], est_rows: usize) {
        debug_assert!(self.active_clip.is_none());
        self.active_clip = Some(UiClipRegion {
            rect,
            rects: Vec::with_capacity(est_rows * 2),
            texts: Vec::with_capacity(est_rows * 2),
        });
    }

    fn end_clip(&mut self) {
        if let Some(clip) = self.active_clip.take() {
            if !clip.rects.is_empty() || !clip.texts.is_empty() {
                self.dl.clips.push(clip);
            }
        }
    }

    fn set_last_rect_corners(&mut self, corners: u32) {
        if let Some(clip) = self.active_clip.as_mut() {
            if let Some(last) = clip.rects.last_mut() {
                last.corners = corners;
            }
        } else if let Some(last) = self.dl.rects.last_mut() {
            last.corners = corners;
        }
    }

    fn text_width(&self, text: &str, font_px: f32) -> f32 {
        display_width(text) as f32 * font_px * self.char_aspect
    }

    fn clip(&self, rect: [f32; 4]) -> Option<[f32; 4]> {
        if self.active_clip.is_some() {
            if rect.iter().all(|v| v.is_finite()) && rect[2] > 0.0 && rect[3] > 0.0 {
                Some(rect)
            } else {
                None
            }
        } else {
            clip_to_bounds(rect, self.dl.size)
        }
    }

    fn outlined(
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

    fn flat(&mut self, rect: [f32; 4], fill: Color, radius: f32, z: f32) {
        self.outlined(rect, fill, (Color([0.0; 4]), 0.0), radius, z);
    }

    fn bar(&mut self, rect: [f32; 4], fill: Color, corners: u32) {
        let t = self.theme;
        self.outlined(
            rect,
            fill.with_alpha(1.0),
            (t.border_subtle, 1.0),
            t.radius_md,
            0.05,
        );
        self.set_last_rect_corners(corners);
    }

    fn text(
        &mut self,
        pos: [f32; 2],
        text: impl Into<String>,
        color: Color,
        font_px: f32,
        max_width: f32,
        z: f32,
    ) {
        let s = text.into();
        if s.is_empty() || max_width <= 0.0 {
            return;
        }
        let prim = UiText {
            pos,
            text: s,
            color: clean_color(color.0),
            font_px: font_px.clamp(7.0, CONTENT_MAX_FONT_PX),
            max_width: Some(clean_non_neg(max_width)),
            z,
        };
        if let Some(clip) = self.active_clip.as_mut() {
            clip.texts.push(prim);
        } else {
            self.dl.texts.push(prim);
        }
    }

    fn hit(&mut self, id: impl Into<String>, rect: [f32; 4]) {
        if let Some(clip) = &self.active_clip {
            self.dl.push_clipped_hit_box(id, rect, clip.rect);
        } else {
            self.dl.hit_boxes.push(UiHitBox {
                id: id.into(),
                rect,
            });
        }
    }

    fn button(&mut self, rect: [f32; 4], label: &str, id: &str, look: Look, font_px: f32, z: f32) {
        let Some(rect) = self.clip(rect) else {
            return;
        };
        let outline = (look.border, look.border_width);
        self.outlined(rect, look.fill, outline, self.theme.radius_sm, z);
        if rect[2] > 6.0 && !label.is_empty() {
            let pad = ((rect[2] - self.text_width(label, font_px)).max(0.0) * 0.5)
                .max(4.0)
                .min(rect[2] * 0.5);
            let pos = [rect[0] + pad, text_y_centered(rect, font_px)];
            let max_width = (rect[2] - 8.0).max(0.0);
            self.text(pos, label, look.text, font_px, max_width, z + 0.04);
        }
        self.hit(id, rect);
    }

    fn header(&mut self, bar: [f32; 4], model: &GuideModel) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        self.bar(bar, t.bg_raised, 4 | 8);
        // Header drag hit box is emitted before buttons so Back / Close win on overlap.
        self.hit("guide:header", bar);
        let accent = [bar[0] + 12.0, bar[1] + 9.0, 4.0, (bar[3] - 18.0).max(4.0)];
        if let Some(accent) = self.clip(accent) {
            self.flat(accent, t.accent, 2.0, 0.1);
        }

        let mut cursor_x = bar[0] + 24.0;
        let btn_size = (bar[3] - 12.0).clamp(18.0, 24.0);
        let close_x = bar[0] + bar[2] - btn_size - 8.0;

        if model.can_go_back && bar[2] >= 260.0 {
            let back_w = 56.0;
            let back_rect = [
                cursor_x,
                bar[1] + (bar[3] - btn_size) * 0.5,
                back_w,
                btn_size,
            ];
            let look = Look::new(t.bg_panel, t.border_subtle, 1.0, t.text_primary);
            self.button(back_rect, "< Back", "guide:nav:back", look, tiny_px, 0.14);
            cursor_x += back_w + 10.0;
        }

        let title = if model.window_title.trim().is_empty() {
            "Stage User Guide"
        } else {
            model.window_title.trim()
        };
        let title_px = (self.font_px + 1.0).clamp(10.0, 19.0);
        let hint_reserve = if bar[2] >= 520.0 && model.subtitle.is_empty() {
            116.0
        } else {
            12.0
        };
        let avail_for_title = (close_x - cursor_x - hint_reserve).max(24.0);
        self.text(
            [cursor_x, text_y_centered(bar, title_px)],
            title,
            t.text_primary,
            title_px,
            avail_for_title,
            0.12,
        );

        let title_w = self.text_width(title, title_px).min(avail_for_title);
        if !model.subtitle.is_empty() {
            let sub_x = cursor_x + title_w + 10.0;
            let sub_max = (close_x - sub_x - 12.0).max(0.0);
            if sub_max >= 40.0 {
                self.text(
                    [sub_x, text_y_centered(bar, tiny_px)],
                    &model.subtitle,
                    t.text_muted,
                    tiny_px,
                    sub_max,
                    0.12,
                );
            }
        } else if bar[2] >= 520.0 {
            let hint = "drag bar to move";
            let w = self.text_width(hint, tiny_px);
            let pos = [close_x - w - 12.0, text_y_centered(bar, tiny_px)];
            self.text(pos, hint, t.text_muted, tiny_px, w + 4.0, 0.12);
        }

        let close = [
            close_x,
            bar[1] + (bar[3] - btn_size) * 0.5,
            btn_size,
            btn_size,
        ];
        let look = Look::new(t.bg_panel, t.border_subtle, 1.0, t.text_primary);
        self.button(close, "×", "guide:close", look, self.font_px, 0.14);
    }

    fn sidebar(&mut self, rail: [f32; 4], model: &GuideModel) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        self.flat(rail, t.bg_bar.with_alpha(1.0), 0.0, 0.04);
        if let Some(divider) = self.clip([rail[0] + rail[2] - 1.0, rail[1], 1.0, rail[3]]) {
            self.flat(divider, t.border_subtle, 0.0, 0.08);
        }

        let metrics = guide_layout_metrics_for(model, self.dl.size, self.content_font_px);
        let Some(vp) = clip_to_bounds(metrics.sidebar_viewport, self.dl.size) else {
            return;
        };
        self.hit("guide:sidebar", vp);

        let total = model.tabs.len();
        let scroll = clean_scroll(model.sidebar_scroll_px, metrics.sidebar_max_scroll_px);
        let has_sb = metrics.sidebar_max_scroll_px > 0.5 && vp[2] > SCROLLBAR_GUTTER_PX + 40.0;
        let tab_w =
            (vp[2] - SIDEBAR_PAD * 2.0 - if has_sb { SCROLLBAR_GUTTER_PX } else { 0.0 }).max(0.0);

        if total > 0 && tab_w > 4.0 && vp[3] > 2.0 {
            let pitch = SIDEBAR_TAB_H + SIDEBAR_TAB_GAP;
            let first =
                (((scroll - SIDEBAR_PAD - 2.0) / pitch).floor().max(0.0) as usize).min(total);
            let end = (((scroll + vp[3] - SIDEBAR_PAD + 2.0) / pitch)
                .ceil()
                .max(0.0) as usize)
                .min(total)
                .max(first);
            self.begin_clip(vp, end.saturating_sub(first));
            for idx in first..end {
                let ty = vp[1] + SIDEBAR_PAD + idx as f32 * pitch - scroll;
                self.tab(
                    [vp[0] + SIDEBAR_PAD, ty, tab_w, SIDEBAR_TAB_H],
                    &model.tabs[idx],
                );
            }
            self.end_clip();
        }

        if has_sb {
            let bounds = self.dl.size;
            let _ = paint_scrollbar(
                &mut self.dl,
                vp,
                metrics.sidebar_content_height,
                scroll,
                bounds,
                self.theme,
                0.28,
            );
        }

        let show_hints =
            rail[2] > 100.0 && metrics.sidebar_content_height + SIDEBAR_HINT_RESERVE <= rail[3];
        if show_hints {
            let hint_y = rail[1] + rail[3] - 46.0;
            let max_width = (rail[2] - SIDEBAR_PAD * 2.0).max(0.0);
            let hints = ["/: search  Esc: close", "Up/Dn/PgUp/PgDn", "Wheel: scroll"];
            for (i, hint) in hints.into_iter().enumerate() {
                let pos = [rail[0] + SIDEBAR_PAD, hint_y + i as f32 * (tiny_px + 3.0)];
                self.text(
                    pos,
                    hint,
                    t.text_muted.with_alpha(0.72),
                    tiny_px,
                    max_width,
                    0.12,
                );
            }
        }
    }

    fn tab(&mut self, rect: [f32; 4], tab: &GuideTabItem) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        let (fill, outline, label_color) = if tab.active {
            (t.bg_selected, (t.border_focused, 1.5), t.text_primary)
        } else {
            (
                t.bg_raised.with_alpha(0.45),
                (t.border_subtle.with_alpha(0.45), 1.0),
                t.text_muted,
            )
        };
        self.outlined(rect, fill, outline, t.radius_sm, 0.1);
        if tab.active {
            let marker = [rect[0] + 2.0, rect[1] + 5.0, 3.0, (rect[3] - 10.0).max(4.0)];
            if let Some(marker) = self.clip(marker) {
                self.flat(marker, t.accent, 1.5, 0.14);
            }
        }

        let badge_reserve = if let Some(count) = tab.match_count {
            let s = count.to_string();
            let bw = self.text_width(&s, tiny_px) + 10.0;
            let bh = 16.0_f32.min(rect[3] - 6.0);
            let bx = rect[0] + rect[2] - bw - 5.0;
            let by = rect[1] + (rect[3] - bh) * 0.5;
            if let Some(badge) = self.clip([bx, by, bw, bh]) {
                self.flat(badge, t.bg_panel.with_alpha(0.8), t.radius_sm, 0.14);
                let tx = badge[0] + ((badge[2] - self.text_width(&s, tiny_px)).max(0.0) * 0.5);
                self.text(
                    [tx, text_y_centered(badge, tiny_px)],
                    s,
                    if count > 0 { t.accent } else { t.text_muted },
                    tiny_px,
                    (badge[2] - 4.0).max(0.0),
                    0.18,
                );
            }
            bw + 8.0
        } else {
            4.0
        };

        let pos = [rect[0] + 9.0, text_y_centered(rect, tiny_px)];
        let max_w = (rect[2] - badge_reserve - 12.0).max(12.0);
        self.text(pos, &tab.title, label_color, tiny_px, max_w, 0.16);
        self.hit(format!("guide:tab:{}", tab.id), rect);
    }

    fn content(&mut self, pane: [f32; 4], model: &GuideModel) {
        let t = self.theme;
        self.flat(pane, t.bg_panel.with_alpha(1.0), 0.0, 0.04);
        let x = pane[0] + CONTENT_PAD;
        let w = (pane[2] - CONTENT_PAD * 2.0).max(0.0);
        let mut y = pane[1] + CONTENT_PAD;
        let bottom = pane[1] + pane[3] - CONTENT_PAD;
        let total = model.lines.len();

        let mut chrome_fits = false;
        if y + SEARCH_BAR_H <= bottom && w > 40.0 {
            self.search_bar([x, y, w, SEARCH_BAR_H], model);
            y += SEARCH_BAR_H + CONTENT_GAP;
            if y + SECTION_HEADER_H <= bottom && w > 20.0 {
                self.section_header([x, y, w, SECTION_HEADER_H], model, total);
                y += SECTION_HEADER_H + CONTENT_GAP;
                chrome_fits = true;
            }
        }

        let view_h = if chrome_fits {
            (bottom - y).max(0.0)
        } else {
            0.0
        };
        let line_h = self.line_h;
        if view_h < line_h || w <= 4.0 {
            return;
        }
        let Some(vp) = clip_to_bounds([x, y, w, view_h], self.dl.size) else {
            return;
        };
        self.hit("guide:body", vp);

        let (start, end) = rendered_line_range_for(model, self.dl.size, self.content_font_px);
        if start >= end {
            return;
        }

        let content_h = total as f32 * line_h;
        let max_scroll = (content_h - vp[3]).max(0.0);
        let scroll = clean_scroll(model.scroll_px, max_scroll);
        let has_sb = max_scroll > 0.5 && vp[2] > SCROLLBAR_GUTTER_PX + 40.0;
        let text_w = (vp[2] - if has_sb { SCROLLBAR_GUTTER_PX } else { 0.0 }).max(20.0);

        self.begin_clip(vp, end - start);
        for (offset, line) in model.lines[start..end].iter().enumerate() {
            let line_idx = start + offset;
            let ly = vp[1] + line_idx as f32 * line_h - scroll;
            self.draw_line([vp[0], ly, text_w, line_h], line, model.focus_line);
        }
        self.end_clip();

        if has_sb {
            let bounds = self.dl.size;
            let _ = paint_scrollbar(
                &mut self.dl,
                vp,
                content_h,
                scroll,
                bounds,
                self.theme,
                0.28,
            );
        }
    }

    fn search_bar(&mut self, rect: [f32; 4], model: &GuideModel) {
        let t = self.theme;
        let has_query = !model.search_query.is_empty();
        let border = if model.search_focused {
            (t.border_focused, 1.5)
        } else {
            (t.border_subtle, 1.0)
        };
        let clear_w = if has_query { 24.0 } else { 0.0 };
        let input_w = (rect[2] - clear_w - if has_query { 6.0 } else { 0.0 }).max(20.0);
        if let Some(box_rect) = self.clip([rect[0], rect[1], input_w, rect[3]]) {
            self.outlined(box_rect, t.bg_raised, border, t.radius_sm, 0.08);
            self.hit("guide:search:input", box_rect);
            let label = if has_query {
                if model.search_focused {
                    format!("Search: {}|", model.search_query)
                } else {
                    format!("Search: {}", model.search_query)
                }
            } else if model.search_focused {
                "Type to filter...".to_owned()
            } else {
                "Press / or click to filter...".to_owned()
            };
            let color = if has_query {
                t.text_primary
            } else {
                t.text_muted
            };
            self.text(
                [box_rect[0] + 10.0, text_y_centered(box_rect, self.small_px)],
                label,
                color,
                self.small_px,
                (box_rect[2] - 20.0).max(0.0),
                0.14,
            );
        }
        if has_query {
            let clear_rect = [rect[0] + input_w + 6.0, rect[1], clear_w, rect[3]];
            let look = Look::new(t.bg_raised, t.border_subtle, 1.0, t.text_primary);
            self.button(
                clear_rect,
                "×",
                "guide:search:clear",
                look,
                self.small_px,
                0.12,
            );
        }
    }

    fn section_header(&mut self, rect: [f32; 4], model: &GuideModel, total: usize) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        let [x, y, w, h] = rect;
        let filtering = !model.search_query.trim().is_empty();
        let count_text = (!filtering && total > 0).then(|| {
            if total == 1 {
                "1 line".to_owned()
            } else {
                format!("{total} lines")
            }
        });
        let count_reserve = count_text
            .as_deref()
            .map_or(0.0, |c| self.text_width(c, tiny_px) + 14.0);
        let title_max = (w - count_reserve).max(40.0);
        let title = if !filtering {
            model.active_title.clone()
        } else {
            format!(
                "Search \"{}\" ({} matches)",
                model.search_query.trim(),
                model.search_match_count
            )
        };
        self.text(
            [x, text_y_centered(rect, self.font_px)],
            title,
            t.text_primary,
            self.font_px,
            title_max,
            0.12,
        );
        if let Some(rule) = self.clip([x, y + h - 1.0, w, 1.0]) {
            self.flat(rule, t.border_subtle.with_alpha(0.6), 0.0, 0.08);
        }
        if let Some(count) = count_text {
            let cw = self.text_width(&count, tiny_px);
            let cx = (x + w - cw).max(x);
            self.text(
                [cx, text_y_centered(rect, tiny_px)],
                count,
                t.text_muted.with_alpha(0.75),
                tiny_px,
                cw + 4.0,
                0.12,
            );
        }
    }

    fn emit_line_links(&mut self, rect: [f32; 4], font_px: f32, line: &GuideDisplayLine) {
        if line.links.is_empty() {
            return;
        }
        let [text_x, line_y, max_w, line_h] = rect;
        let adv = (font_px * self.char_aspect).max(1.0);
        let accent = self.theme.accent.with_alpha(0.75);
        for span in &line.links {
            let idx = self.next_link_idx;
            self.next_link_idx += 1;
            let (col_start, col_len) = link_span_columns(&line.text, span);
            let x0 = text_x + col_start as f32 * adv;
            let raw_w = (col_len as f32 * adv).max(adv);
            let clamped_w = raw_w.min((text_x + max_w - x0).max(0.0));
            if clamped_w <= 1.0 {
                continue;
            }
            if let Some(ul) = self.clip([x0, line_y + line_h - 2.0, clamped_w, 1.0]) {
                self.flat(ul, accent, 0.0, 0.16);
            }
            if let Some(hb) = self.clip([x0, line_y, clamped_w, line_h]) {
                self.hit(format!("guide:link:{idx}"), hb);
            }
        }
    }

    fn draw_line(&mut self, rect: [f32; 4], line: &GuideDisplayLine, focus_line: Option<u32>) {
        let (t, heading_px, small_px, tiny_px) = (
            self.theme,
            self.content_font_px,
            self.content_small_px,
            self.content_tiny_px,
        );
        let [x, y, w, h] = rect;
        let is_focused = focus_line.is_some() && line.source_line == focus_line;
        if is_focused {
            if let Some(bg) = self.clip([x, y, w, h]) {
                self.flat(bg, t.bg_selected.with_alpha(0.55), 2.0, 0.07);
            }
            if let Some(bar) = self.clip([x, y, 3.0, h]) {
                self.flat(bar, t.accent, 0.0, 0.11);
            }
        }

        match &line.kind {
            GuideLineKind::Blank => {}
            GuideLineKind::Subheading => {
                self.text(
                    [x, text_y_centered(rect, heading_px)],
                    &line.text,
                    t.accent,
                    heading_px,
                    w,
                    0.12,
                );
                if let Some(u) = self.clip([x, y + h - 2.0, (w * 0.35).min(180.0), 1.0]) {
                    self.flat(u, t.accent.with_alpha(0.35), 0.0, 0.1);
                }
                self.emit_line_links([x, y, w, h], heading_px, line);
            }
            GuideLineKind::Paragraph => {
                self.text(
                    [x, text_y_centered(rect, small_px)],
                    &line.text,
                    t.text_primary,
                    small_px,
                    w,
                    0.12,
                );
                self.emit_line_links([x, y, w, h], small_px, line);
            }
            GuideLineKind::Bullet {
                marker,
                indent,
                continuation,
            } => {
                let scale = (heading_px / BASE_GUIDE_FONT_PX).max(0.6);
                let indent_px = (f32::from(*indent) * 14.0 * scale).round();
                let marker_w = (18.0 * scale).round();
                let text_offset = indent_px + marker_w;
                if !continuation {
                    self.text(
                        [x + indent_px + 2.0, text_y_centered(rect, small_px)],
                        marker,
                        t.accent,
                        small_px,
                        (marker_w - 2.0).max(8.0),
                        0.12,
                    );
                }
                let text_w = (w - text_offset).max(0.0);
                self.text(
                    [x + text_offset, text_y_centered(rect, small_px)],
                    &line.text,
                    t.text_primary,
                    small_px,
                    text_w,
                    0.12,
                );
                self.emit_line_links([x + text_offset, y, text_w, h], small_px, line);
            }
            GuideLineKind::Code { first, last } => {
                let corners = match (*first, *last) {
                    (true, true) => 0,
                    (true, false) => 4 | 8,
                    (false, true) => 1 | 2,
                    (false, false) => 0,
                };
                if let Some(bg) = self.clip([x, y, w, h]) {
                    let radius = if *first || *last { 4.0 } else { 0.0 };
                    self.flat(bg, t.bg_bar.with_alpha(0.95), radius, 0.08);
                    self.set_last_rect_corners(corners);
                }
                if let Some(stripe) = self.clip([x, y, 3.0, h]) {
                    self.flat(stripe, t.accent.with_alpha(0.65), 0.0, 0.1);
                }
                let text_w = (w - 14.0).max(0.0);
                self.text(
                    [x + 10.0, text_y_centered(rect, tiny_px)],
                    &line.text,
                    t.text_primary,
                    tiny_px,
                    text_w,
                    0.14,
                );
                self.emit_line_links([x + 10.0, y, text_w, h], tiny_px, line);
            }
            GuideLineKind::SourceLine {
                line_no,
                continuation,
            } => {
                let gutter_w = self.source_gutter_w.min((w * 0.45).max(24.0));
                if !is_focused {
                    if let Some(gutter) = self.clip([x, y, gutter_w, h]) {
                        self.flat(gutter, t.bg_bar.with_alpha(0.55), 0.0, 0.08);
                    }
                }
                if let Some(div) = self.clip([x + gutter_w, y, 1.0, h]) {
                    self.flat(div, t.border_subtle.with_alpha(0.5), 0.0, 0.1);
                }
                if !continuation {
                    let num = line_no.to_string();
                    let nw = self.text_width(&num, tiny_px);
                    let nx = (x + gutter_w - nw - 6.0).max(x + 2.0);
                    let color = if is_focused { t.accent } else { t.text_muted };
                    self.text(
                        [nx, text_y_centered(rect, tiny_px)],
                        num,
                        color,
                        tiny_px,
                        (gutter_w - 6.0).max(0.0),
                        0.14,
                    );
                }
                let code_x = x + gutter_w + 8.0;
                let code_w = (w - gutter_w - 10.0).max(0.0);
                self.text(
                    [code_x, text_y_centered(rect, tiny_px)],
                    &line.text,
                    t.text_primary,
                    tiny_px,
                    code_w,
                    0.14,
                );
                self.emit_line_links([code_x, y, code_w, h], tiny_px, line);
            }
            GuideLineKind::TableHeader => {
                if let Some(bg) = self.clip([x, y, w, h]) {
                    self.flat(bg, t.bg_raised.with_alpha(0.85), 3.0, 0.08);
                }
                self.text(
                    [x + 8.0, text_y_centered(rect, tiny_px)],
                    &line.text,
                    t.accent,
                    tiny_px,
                    (w - 14.0).max(0.0),
                    0.14,
                );
            }
            GuideLineKind::TableRow { alt, lead } => {
                let alpha = if *alt { 0.38 } else { 0.16 };
                if let Some(bg) = self.clip([x, y, w, h]) {
                    self.flat(bg, t.bg_raised.with_alpha(alpha), 0.0, 0.08);
                }
                let (pad_x, color) = if *lead {
                    (8.0, t.text_primary)
                } else {
                    (16.0, t.text_muted)
                };
                let text_w = (w - pad_x - 6.0).max(0.0);
                self.text(
                    [x + pad_x, text_y_centered(rect, tiny_px)],
                    &line.text,
                    color,
                    tiny_px,
                    text_w,
                    0.14,
                );
                self.emit_line_links([x + pad_x, y, text_w, h], tiny_px, line);
            }
            GuideLineKind::Rule => {
                if let Some(r) = self.clip([x, y + h * 0.5, w, 1.0]) {
                    self.flat(r, t.border_subtle, 0.0, 0.1);
                }
            }
            GuideLineKind::SearchSectionHeader { section_id } => {
                if let Some(bg) = self.clip([x, y + 1.0, w, (h - 2.0).max(4.0)]) {
                    self.outlined(
                        bg,
                        t.bg_selected.with_alpha(0.7),
                        (t.border_focused.with_alpha(0.75), 1.0),
                        t.radius_sm,
                        0.09,
                    );
                    self.text(
                        [bg[0] + 8.0, text_y_centered(bg, tiny_px)],
                        &line.text,
                        t.text_primary,
                        tiny_px,
                        (bg[2] - 16.0).max(0.0),
                        0.15,
                    );
                    self.hit(format!("guide:jump:{section_id}"), bg);
                }
            }
            GuideLineKind::EmptyNotice => {
                self.text(
                    [x + 6.0, text_y_centered(rect, small_px)],
                    &line.text,
                    t.text_muted,
                    small_px,
                    (w - 12.0).max(0.0),
                    0.12,
                );
            }
        }
    }

    fn footer(&mut self, bar: [f32; 4], model: &GuideModel) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        self.bar(bar, t.bg_bar, 1 | 2);

        let show_section_nav = model.section_count > 1;
        let mut right_edge = bar[0] + bar[2] - 10.0;
        if show_section_nav {
            let btn_h = (bar[3] - 12.0).clamp(18.0, 24.0);
            let btn_y = bar[1] + (bar[3] - btn_h) * 0.5;
            let next_w = 72.0;
            let prev_w = 72.0;
            let next_x = right_edge - next_w;
            let prev_x = next_x - prev_w - 8.0;

            let has_prev = model.active_index > 0;
            let has_next = model.active_index + 1 < model.section_count;
            let prev_look = Look::new(
                t.bg_raised,
                t.border_subtle,
                1.0,
                if has_prev {
                    t.text_primary
                } else {
                    t.text_muted.with_alpha(0.45)
                },
            );
            let next_look = Look::new(
                t.bg_raised,
                t.border_subtle,
                1.0,
                if has_next {
                    t.text_primary
                } else {
                    t.text_muted.with_alpha(0.45)
                },
            );
            self.button(
                [prev_x, btn_y, prev_w, btn_h],
                "< Prev",
                "guide:prev_section",
                prev_look,
                tiny_px,
                0.14,
            );
            self.button(
                [next_x, btn_y, next_w, btn_h],
                "Next >",
                "guide:next_section",
                next_look,
                tiny_px,
                0.14,
            );
            right_edge = prev_x - 10.0;
        }

        let status = if model.section_count > 1 {
            format!(
                "Section {}/{}  ·  Up/Down/PgUp/PgDn scroll  ·  Esc close",
                model.active_index + 1,
                model.section_count
            )
        } else if let Some(focus) = model.focus_line {
            format!("Line {focus}  ·  Up/Down/PgUp/PgDn scroll  ·  Esc close")
        } else {
            "Up/Down/PgUp/PgDn scroll  ·  Esc close".to_owned()
        };
        let status_max = (right_edge - bar[0] - 12.0).max(0.0);
        self.text(
            [bar[0] + 12.0, text_y_centered(bar, tiny_px)],
            status,
            t.text_muted,
            tiny_px,
            status_max,
            0.12,
        );
    }
}

/// Maps a scalar-indexed [`WrappedLinkSpan`] on `line_text` to `(start_col, span_cols)` in
/// monospace display columns, so wide CJK/emoji and multi-scalar clusters align link underlines
/// and hit boxes with the rendered glyphs.
fn link_span_columns(line_text: &str, span: &WrappedLinkSpan) -> (usize, usize) {
    let mut byte_start = line_text.len();
    let mut byte_end = line_text.len();
    let mut total_chars = 0usize;
    for (idx, (byte_idx, _)) in line_text.char_indices().enumerate() {
        if idx == span.char_start {
            byte_start = byte_idx;
        }
        if idx == span.char_end {
            byte_end = byte_idx;
        }
        total_chars = idx + 1;
    }
    if span.char_start >= span.char_end || byte_end < byte_start {
        byte_end = byte_start;
    }
    let extra_start = span.char_start.saturating_sub(total_chars);
    let extra_end = span.char_end.saturating_sub(total_chars);
    let col_start = display_width(&line_text[..byte_start]) + extra_start;
    let col_len =
        display_width(&line_text[byte_start..byte_end]) + extra_end.saturating_sub(extra_start);
    (col_start, col_len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::links::LinkKind;
    use crate::validate_draw_list;

    #[test]
    fn parser_strips_html_comments_and_splits_h2_sections() {
        let md = "\
# Doc Title

<!-- leading comment -->

## Overview & Groups

Hello **Stage** with `Mod+K` and [docs](https://example.com).

<!-- BEGIN:stage-cli -->
| Flag | Description |
|---|---|
| `--stage-ns` | Namespace with \\| escaped pipe |
<!-- END:stage-cli -->

<!-- multi-line
comment
to strip -->

## Code & Rules

```sh
echo <!-- kept inside code -->
```

---

- First item
  - Nested item
1. Numbered item
";
        let sections = parse_guide_markdown(md);
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].id, "overview-groups");
        assert_eq!(sections[0].title, "Overview & Groups");
        assert!(matches!(
            &sections[0].blocks[0],
            GuideBlock::Paragraph(s) if s == "Hello Stage with Mod+K and docs."
        ));
        assert_eq!(sections[0].block_links[0].len(), 1);
        assert_eq!(
            sections[0].block_links[0][0].target,
            LinkKind::WebUrl("https://example.com".to_owned())
        );
        match &sections[0].blocks[1] {
            GuideBlock::Table { headers, rows } => {
                assert_eq!(headers, &["Flag", "Description"]);
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0][0], "--stage-ns");
                assert_eq!(rows[0][1], "Namespace with | escaped pipe");
            }
            other => panic!("expected table, got {other:?}"),
        }

        assert_eq!(sections[1].id, "code-rules");
        match &sections[1].blocks[0] {
            GuideBlock::CodeBlock { lang, lines } => {
                assert_eq!(lang, "sh");
                assert_eq!(lines, &["echo <!-- kept inside code -->"]);
            }
            other => panic!("expected code block, got {other:?}"),
        }
        assert!(matches!(sections[1].blocks[1], GuideBlock::Rule));
        assert!(matches!(
            &sections[1].blocks[2],
            GuideBlock::Bullet { marker, indent: 0, text } if marker == "•" && text == "First item"
        ));
        assert!(matches!(
            &sections[1].blocks[3],
            GuideBlock::Bullet { marker, indent: 1, text } if marker == "•" && text == "Nested item"
        ));
        assert!(matches!(
            &sections[1].blocks[4],
            GuideBlock::Bullet { marker, indent: 0, text } if marker == "1." && text == "Numbered item"
        ));

        let joined = format!("{:?}", sections[0]);
        assert!(!joined.contains("BEGIN:stage-cli"));
        assert!(!joined.contains("multi-line"));
    }

    #[test]
    fn clean_inline_markdown_handles_unclosed_markers_and_utf8() {
        assert_eq!(
            clean_inline_markdown("Unclosed `tick and **bold with ⌘🚀日本語"),
            "Unclosed `tick and **bold with ⌘🚀日本語"
        );
        assert_eq!(
            clean_inline_markdown("**Super+→** and `stagectl` — ok"),
            "Super+→ and stagectl — ok"
        );
    }

    #[test]
    fn wrap_chars_never_splits_multibyte_utf8() {
        let sample = "日本語テキスト🚀🚀🚀——Super+←→↑↓_superlongunbroken🚀token";
        for width in [1, 3, 5, 10, 24] {
            let wrapped = wrap_chars(sample, width);
            assert!(!wrapped.is_empty());
            for line in &wrapped {
                assert!(line.chars().count() <= width, "width={width}: {line:?}");
            }
        }
    }

    #[test]
    fn prose_only_markdown_without_h2_collects_into_overview_section() {
        let md = "# Standalone Guide\n\nFirst paragraph.\n\nSecond paragraph.\n";
        let sections = parse_guide_markdown(md);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].id, "overview");
        assert_eq!(sections[0].title, "Overview");
        assert_eq!(
            sections[0].blocks,
            vec![
                GuideBlock::Paragraph("First paragraph.".to_owned()),
                GuideBlock::Paragraph("Second paragraph.".to_owned()),
            ]
        );
    }

    #[test]
    fn single_pane_file_viewer_back_button_focus_line_and_clickable_links_validate() {
        let theme = ThemeTokens::dark();
        let src = "fn main() {\n    // See https://example.org/docs\n    println!(\"ok\");\n}\n";
        let w = guide_content_width_px_for(GUIDE_DEFAULT_SIZE, false);
        let (sections, lines) =
            layout_document(DocumentMode::PlainText, "main.rs", src, w, theme.font_px);
        let model = GuideModel {
            window_title: "main.rs".to_owned(),
            subtitle: "workstation:/repo/src/main.rs".to_owned(),
            show_sidebar: None, // Auto-hidden because sections.len() == 1
            can_go_back: true,
            focus_line: Some(2),
            tabs: vec![GuideTabItem {
                id: sections[0].id.clone(),
                title: sections[0].title.clone(),
                active: true,
                match_count: None,
            }],
            active_title: "main.rs".to_owned(),
            active_index: 0,
            section_count: 1,
            lines,
            ..GuideModel::default()
        };
        assert!(!model.sidebar_visible());
        let dl = build_guide(&model, GUIDE_DEFAULT_SIZE, &theme);
        validate_draw_list(&dl).expect("valid plain-text file viewer draw list");

        assert!(dl.hit_boxes.iter().any(|h| h.id == "guide:nav:back"));
        assert!(!dl.hit_boxes.iter().any(|h| h.id.starts_with("guide:tab:")));
        assert!(dl.hit_boxes.iter().any(|h| h.id == "guide:link:0"));
        assert_eq!(parse_guide_link_hit("guide:link:0"), Some(0));

        let links = guide_rendered_links(&model, GUIDE_DEFAULT_SIZE);
        assert_eq!(links.len(), 1);
        assert_eq!(
            guide_link_at(&model, GUIDE_DEFAULT_SIZE, 0)
                .expect("link 0")
                .target,
            LinkKind::WebUrl("https://example.org/docs".to_owned())
        );

        // On tiny windows where `build_guide` draws zero line rows, link enumeration stays empty.
        assert!(guide_rendered_links(&model, (100.0, 100.0)).is_empty());
        assert!(guide_link_at(&model, (100.0, 100.0), 0).is_none());
        assert!(guide_rendered_links(&model, (400.0, 140.0)).is_empty());
    }

    #[test]
    fn char_aspect_scales_link_underlines_and_hit_boxes_subpixel_exact() {
        let theme = ThemeTokens::dark();
        let md = "## Links\n\n\
                  Open [Guide](docs/stage.md) and https://example.org/docs now.\n\n\
                  - Bullet with [Rust](https://rust-lang.org) link.\n\n\
                  ```\n\
                  stagectl viewer open crates/glyph-ui/src/links.rs --line 240\n\
                  ```\n";
        let w = guide_content_width_px_for(GUIDE_DEFAULT_SIZE, false);
        let (sections, lines) =
            layout_document(DocumentMode::Markdown, "test.md", md, w, theme.font_px);

        let build_with_aspect = |aspect: f32| {
            let model = GuideModel {
                window_title: "test.md".to_owned(),
                show_sidebar: Some(false),
                char_aspect: aspect,
                tabs: vec![GuideTabItem {
                    id: sections[0].id.clone(),
                    title: sections[0].title.clone(),
                    active: true,
                    match_count: None,
                }],
                active_title: "Links".to_owned(),
                active_index: 0,
                section_count: 1,
                lines: lines.clone(),
                ..GuideModel::default()
            };
            let dl = build_guide(&model, GUIDE_DEFAULT_SIZE, &theme);
            validate_draw_list(&dl).expect("valid draw list");
            (model, dl)
        };

        let (_, dl_wide) = build_with_aspect(0.60);
        let (model_narrow, dl_narrow) = build_with_aspect(0.48);

        let hb_of = |dl: &UiDrawList, id: &str| -> [f32; 4] {
            dl.hit_boxes
                .iter()
                .find(|h| h.id == id)
                .unwrap_or_else(|| panic!("missing {id}"))
                .rect
        };
        let small_px = (theme.font_px - 1.5).clamp(8.5, 15.0);
        let tiny_px = (theme.font_px - 2.5).clamp(8.0, 14.0);
        let rendered = guide_rendered_links(&model_narrow, GUIDE_DEFAULT_SIZE);
        assert_eq!(rendered.len(), 4);

        let base_x = CONTENT_PAD;
        let expected_specs: [(f32, f32); 4] = [
            (base_x, small_px),        // "Guide" on paragraph
            (base_x, small_px),        // "https://example.org/docs" (2nd link on same line)
            (base_x + 18.0, small_px), // "Rust" on bullet (+18px)
            (base_x + 10.0, tiny_px),  // "crates/glyph-ui/src/links.rs" in code (+10px)
        ];
        for (idx, &(text_x, px)) in expected_specs.iter().enumerate() {
            let id = format!("guide:link:{idx}");
            let span = &rendered[idx].span;
            let chars = (span.char_end - span.char_start) as f32;
            let hb_n = hb_of(&dl_narrow, &id);
            let hb_w = hb_of(&dl_wide, &id);

            let exp_x_n = text_x + span.char_start as f32 * (px * 0.48);
            let exp_w_n = chars * (px * 0.48);
            assert!(
                (hb_n[0] - exp_x_n).abs() < 0.01 && (hb_n[2] - exp_w_n).abs() < 0.01,
                "link {idx} narrow mismatch: got {hb_n:?}, expected x={exp_x_n}, w={exp_w_n}"
            );
            assert!(
                hb_n[2] < hb_w[2] - 1.0,
                "narrow aspect must produce narrower hit-box than wide aspect for link {idx}"
            );
            assert!(
                dl_narrow
                    .rects
                    .iter()
                    .chain(dl_narrow.clips.iter().flat_map(|c| c.rects.iter()))
                    .any(|r| {
                        (r.rect[0] - hb_n[0]).abs() < 0.01
                            && (r.rect[2] - hb_n[2]).abs() < 0.01
                            && (r.rect[3] - 1.0).abs() < 0.01
                    }),
                "missing aligned underline rect for {id}"
            );
        }

        for bad in [0.0, -0.5, f32::NAN, f32::INFINITY, 10.0] {
            let (m, dl) = build_with_aspect(bad);
            assert_eq!(m.effective_char_aspect(), DEFAULT_CHAR_ASPECT);
            assert_eq!(hb_of(&dl, "guide:link:0"), hb_of(&dl_wide, "guide:link:0"));
        }
    }

    #[test]
    fn emoji_and_cjk_links_align_underlines_and_hit_boxes_by_display_columns() {
        let theme = ThemeTokens::dark();
        // "👨‍👩‍👧 " = 3 display cols (6 scalars); "漢語" = 4 display cols (2 scalars);
        // " é " = 3 display cols (4 scalars); "Docs" = 4 display cols.
        let md = "## Unicode\n\n👨‍👩‍👧 [漢語](https://example.org) e\u{0301} [Docs](https://example.org/d)\n";
        let w = guide_content_width_px_for(GUIDE_DEFAULT_SIZE, false);
        let (sections, lines) =
            layout_document(DocumentMode::Markdown, "u.md", md, w, theme.font_px);
        let model = GuideModel {
            window_title: "u.md".to_owned(),
            show_sidebar: Some(false),
            char_aspect: 0.5,
            tabs: vec![GuideTabItem {
                id: sections[0].id.clone(),
                title: sections[0].title.clone(),
                active: true,
                match_count: None,
            }],
            active_title: "Unicode".to_owned(),
            active_index: 0,
            section_count: 1,
            lines,
            ..GuideModel::default()
        };
        let dl = build_guide(&model, GUIDE_DEFAULT_SIZE, &theme);
        let small_px = (theme.font_px - 1.5).clamp(8.5, 15.0);
        let adv = small_px * 0.5;
        let hb0 = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == "guide:link:0")
            .unwrap()
            .rect;
        let hb1 = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == "guide:link:1")
            .unwrap()
            .rect;
        assert!((hb0[0] - (CONTENT_PAD + 3.0 * adv)).abs() < 0.01);
        assert!((hb0[2] - 4.0 * adv).abs() < 0.01);
        // Preceding "👨‍👩‍👧 漢語 é " = 2 + 1 + 4 + 1 + 1 + 1 = 10 display cols.
        assert!((hb1[0] - (CONTENT_PAD + 10.0 * adv)).abs() < 0.01);
        assert!((hb1[2] - 4.0 * adv).abs() < 0.01);
    }

    #[test]
    fn real_stage_guide_parses_and_validates_every_section() {
        let md = include_str!("../../../docs/stage-guide.md");
        let sections = parse_guide_markdown(md);
        assert_eq!(sections.len(), 12);
        let theme = ThemeTokens::dark();
        let content_w = guide_content_width_px(GUIDE_DEFAULT_SIZE);

        for (idx, sec) in sections.iter().enumerate() {
            let lines = layout_guide_section(sec, content_w, theme.font_px);
            assert!(
                !lines.is_empty(),
                "section {} ({}) laid out empty",
                sec.id,
                sec.title
            );
            for line in &lines {
                assert!(
                    !line.text.contains("<!-- BEGIN:") && !line.text.contains("<!-- END:"),
                    "marker leaked into section {}: {:?}",
                    sec.id,
                    line.text
                );
            }
            let tabs = sections
                .iter()
                .enumerate()
                .map(|(i, s)| GuideTabItem {
                    id: s.id.clone(),
                    title: s.title.clone(),
                    active: i == idx,
                    match_count: None,
                })
                .collect();
            let model = GuideModel {
                tabs,
                active_title: sec.title.clone(),
                active_index: idx,
                section_count: sections.len(),
                lines,
                ..GuideModel::default()
            };
            for size in [
                GUIDE_DEFAULT_SIZE,
                (520.0, 380.0),
                (140.0, 140.0),
                (60.0, 60.0),
                (0.0, 0.0),
                (f32::NAN, f32::INFINITY),
            ] {
                let dl = build_guide(&model, size, &theme);
                validate_draw_list(&dl).unwrap_or_else(|e| {
                    panic!("invalid draw list for {} at {size:?}: {e}", sec.id)
                });
            }
        }
    }

    #[test]
    fn guide_and_viewer_content_scale_cleanly_across_10px_13px_24px_and_36px() {
        let theme = ThemeTokens::dark();
        assert_eq!(guide_line_height(13.0), 20.0);
        assert_eq!(guide_source_gutter_width(13.0), 46.0);
        assert_eq!(
            guide_visible_lines(GUIDE_DEFAULT_SIZE),
            guide_visible_lines_for(GUIDE_DEFAULT_SIZE, 13.0)
        );

        let md = "## Zoom Check\n\n\
                  A long paragraph with [Stage Docs](https://example.org/stage) that should wrap \
                  narrower and render with larger font_px and taller non-overlapping rows as the \
                  content font size increases.\n\n\
                  - Bullet item with detail\n\n\
                  ```\n\
                  let x = 42;\n\
                  ```\n";
        let src: String = (1..=60)
            .map(|i| format!("let line_{i:04} = \"value_{i}_with_padding_for_wrap\";\n"))
            .collect();

        let sizes = [10.0_f32, 13.0, 24.0, 36.0];
        let mut prev_line_h = 0.0_f32;
        let mut prev_gutter = 0.0_f32;
        let mut prev_visible = usize::MAX;
        let mut prev_link_w = 0.0_f32;
        let mut prev_md_max_font = 0.0_f32;

        for &px in &sizes {
            let line_h = guide_line_height(px);
            let gutter = guide_source_gutter_width(px);
            let visible = guide_visible_lines_for(GUIDE_DEFAULT_SIZE, px);
            assert!(
                line_h > prev_line_h,
                "line_h must grow with font_px: {px} -> {line_h} vs {prev_line_h}"
            );
            assert!(
                gutter >= prev_gutter,
                "gutter must not shrink: {px} -> {gutter} vs {prev_gutter}"
            );
            assert!(
                visible < prev_visible,
                "visible lines must shrink at larger font_px: {px} -> {visible} vs {prev_visible}"
            );
            prev_line_h = line_h;
            prev_gutter = gutter;
            prev_visible = visible;

            // Markdown mode
            let w_md = guide_content_width_px_for(GUIDE_DEFAULT_SIZE, false);
            let sections = parse_guide_markdown(md);
            let md_lines = layout_guide_section_with_aspect(&sections[0], w_md, px, 0.54);
            let md_model = GuideModel {
                window_title: "zoom.md".to_owned(),
                show_sidebar: Some(false),
                char_aspect: 0.54,
                content_font_px: Some(px),
                tabs: vec![GuideTabItem {
                    id: sections[0].id.clone(),
                    title: sections[0].title.clone(),
                    active: true,
                    match_count: None,
                }],
                active_title: "Zoom Check".to_owned(),
                active_index: 0,
                section_count: 1,
                lines: md_lines,
                ..GuideModel::default()
            };
            let dl_md = build_guide(&md_model, GUIDE_DEFAULT_SIZE, &theme);
            validate_draw_list(&dl_md).expect("valid scaled markdown draw list");
            let max_body_font = dl_md
                .clips
                .iter()
                .flat_map(|c| c.texts.iter())
                .map(|t| t.font_px)
                .fold(0.0_f32, f32::max);
            assert!(
                max_body_font > prev_md_max_font,
                "rendered content font_px must grow at {px}: got {max_body_font} vs {prev_md_max_font}"
            );
            prev_md_max_font = max_body_font;

            // Link hit-box width scales up monotonically with content font_px.
            let link_hb = dl_md
                .hit_boxes
                .iter()
                .find(|h| h.id == "guide:link:0")
                .expect("link:0 visible")
                .rect;
            assert!(
                link_hb[2] > prev_link_w,
                "link hit-box width must grow at {px}: {} vs {prev_link_w}",
                link_hb[2]
            );
            prev_link_w = link_hb[2];

            // Plain-text source mode with line numbers & gutter
            let src_lines = layout_plain_text_with_aspect(&src, w_md, px, 0.54);
            let src_model = GuideModel {
                window_title: "zoom.rs".to_owned(),
                show_sidebar: Some(false),
                focus_line: Some(3),
                char_aspect: 0.54,
                content_font_px: Some(px),
                tabs: vec![GuideTabItem {
                    id: "zoom-rs".to_owned(),
                    title: "zoom.rs".to_owned(),
                    active: true,
                    match_count: None,
                }],
                active_title: "zoom.rs".to_owned(),
                active_index: 0,
                section_count: 1,
                lines: src_lines,
                ..GuideModel::default()
            };
            let dl_src = build_guide(&src_model, GUIDE_DEFAULT_SIZE, &theme);
            validate_draw_list(&dl_src).expect("valid scaled plain-text draw list");
            // Adjacent rendered source lines must be separated vertically by >= font_px (no overlap).
            let mut body_ys: Vec<f32> = dl_src
                .clips
                .iter()
                .flat_map(|c| c.texts.iter())
                .filter(|t| t.text.starts_with("let line_"))
                .map(|t| t.pos[1])
                .collect();
            body_ys.sort_by(f32::total_cmp);
            assert!(
                body_ys.len() >= 2,
                "expected >= 2 source lines visible at {px}px"
            );
            for pair in body_ys.windows(2) {
                let dy = pair[1] - pair[0];
                assert!(
                    dy >= line_h - 0.5,
                    "source lines overlapped at {px}px: dy={dy}, line_h={line_h}"
                );
            }
        }
    }

    #[test]
    fn guide_smooth_scroll_clips_body_and_overflowing_toc_sidebar_with_scrollbars() {
        let theme = ThemeTokens::dark();
        let size = (720.0, 380.0);
        let mut md = String::new();
        for s in 1..=22 {
            md.push_str(&format!("## Section {s:02}\n\n"));
            if s == 1 {
                for l in 1..=45 {
                    md.push_str(&format!(
                        "- Line {l:02} with [link {l}](https://example.org/{l}) in body.\n"
                    ));
                }
            } else {
                md.push_str(&format!("Details for section {s}.\n\n"));
            }
        }
        let sections = parse_guide_markdown(&md);
        assert_eq!(sections.len(), 22);
        let content_w = guide_content_width_px_for(size, true);
        let lines = layout_guide_section(&sections[0], content_w, theme.font_px);
        let tabs: Vec<GuideTabItem> = sections
            .iter()
            .enumerate()
            .map(|(i, s)| GuideTabItem {
                id: s.id.clone(),
                title: s.title.clone(),
                active: i == 0,
                match_count: None,
            })
            .collect();
        let mut model = GuideModel {
            tabs,
            active_title: sections[0].title.clone(),
            active_index: 0,
            section_count: sections.len(),
            lines,
            scroll_px: 37.5,
            sidebar_scroll_px: 52.5,
            ..GuideModel::default()
        };
        let metrics = guide_layout_metrics(&model, size, &theme);
        assert!(metrics.body_max_scroll_px > 100.0);
        assert!(metrics.sidebar_max_scroll_px > 100.0);

        let dl = build_guide(&model, size, &theme);
        validate_draw_list(&dl).expect("mid-scroll guide draw list must validate");
        assert_eq!(
            dl.clips.len(),
            2,
            "expected independent clip regions for left TOC rail and document body"
        );
        // No legacy pagination arrow hit boxes or `1-N / M` range text.
        assert!(!dl
            .hit_boxes
            .iter()
            .any(|h| h.id == "guide:scroll_up" || h.id == "guide:scroll_down"));
        assert!(
            dl.texts
                .iter()
                .any(|t| t.text == format!("{} lines", model.lines.len())),
            "section header should show clean total line count"
        );

        // Every sidebar tab hit box stays strictly inside sidebar_viewport, and every body link
        // hit box stays strictly inside body_viewport.
        let sb = metrics.sidebar_viewport;
        let body = metrics.body_viewport;
        let tab_hits: Vec<_> = dl
            .hit_boxes
            .iter()
            .filter(|h| h.id.starts_with("guide:tab:"))
            .collect();
        assert!(!tab_hits.is_empty());
        assert!(
            !tab_hits.iter().any(|h| h.id == "guide:tab:section-01"),
            "tab 0 should scroll above top of sidebar at sidebar_scroll_px=52.5"
        );
        for hb in &tab_hits {
            assert!(hb.rect[1] >= sb[1] - 0.01 && hb.rect[1] + hb.rect[3] <= sb[1] + sb[3] + 0.01);
        }

        let link_hits: Vec<_> = dl
            .hit_boxes
            .iter()
            .filter(|h| h.id.starts_with("guide:link:"))
            .collect();
        assert!(!link_hits.is_empty());
        let rendered_links = guide_rendered_links(&model, size);
        for hb in &link_hits {
            assert!(
                hb.rect[1] >= body[1] - 0.01 && hb.rect[1] + hb.rect[3] <= body[1] + body[3] + 0.01
            );
            let idx = parse_guide_link_hit(&hb.id).expect("valid link idx");
            assert_eq!(
                guide_link_at(&model, size, idx),
                rendered_links.get(idx).map(|r| r.span.clone()),
                "guide_link_at must match rendered link index mid-pixel-scroll"
            );
        }

        // Scroll to the bottom of both body and TOC rail: last tab & last line become visible.
        model.scroll_px = metrics.body_max_scroll_px;
        model.sidebar_scroll_px = metrics.sidebar_max_scroll_px;
        let dl_end = build_guide(&model, size, &theme);
        validate_draw_list(&dl_end).expect("bottom-scrolled guide draw list must validate");
        assert!(dl_end
            .hit_boxes
            .iter()
            .any(|h| h.id == "guide:tab:section-22"));
    }
}
