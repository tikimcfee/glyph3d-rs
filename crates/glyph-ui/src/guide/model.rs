//! View-model types, defaults, and serde definitions for the Stage User Guide / File Viewer.

use serde::{Deserialize, Serialize};

use crate::layout::clean_non_neg;
use crate::markdown::{
    GuideDisplayLine, WrappedLinkSpan, CONTENT_MAX_FONT_PX, CONTENT_MIN_FONT_PX,
};

/// Default logical window size `(width, height)` for the floating Stage User Guide / File Viewer.
pub const GUIDE_DEFAULT_SIZE: (f32, f32) = (860.0, 620.0);
/// Default monospace cell aspect ratio (`advance / font_px`) used when a host does not pass live
/// font metrics into [`GuideModel::char_aspect`].
pub const DEFAULT_CHAR_ASPECT: f32 = 0.6;

fn default_char_aspect() -> f32 {
    DEFAULT_CHAR_ASPECT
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

/// Complete view model rendered by [`build_guide`](super::build_guide).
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

/// Shared layout metrics for [`build_guide`](super::build_guide) and
/// [`ScrollState`](crate::scroll::ScrollState) covering both the document body and the left
/// section/TOC sidebar rail.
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

/// One clickable link rendered inside the visible viewport, paired with its `"guide:link:<index>"`
/// hit-box index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedGuideLink {
    pub index: usize,
    pub line_index: usize,
    pub span: WrappedLinkSpan,
}
