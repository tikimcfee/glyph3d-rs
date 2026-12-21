//! Pure, headless-testable state machine for the native floating File / Markdown Viewer modal.
//!
//! Reuses `glyph_ui::guide` + `glyph_ui::markdown` directly:
//! - Renders `.md`/`.markdown`/`.mdx` in [`DocumentMode::Markdown`] (with auto-sidebar when
//!   multiple `##` sections exist) and other text/source files in [`DocumentMode::PlainText`]
//!   (single pane, line-number gutter, optional `:line` highlight and initial scroll centering).
//! - Maintains a bounded `< Back` navigation history stack (`guide:nav:back`) so clicking relative
//!   file links inside Markdown or source files opens them in-place with one-click back navigation.
//! - Surfaces clicked links via [`ViewerOutcome::OpenLink`] (handling both local and remote
//!   origins cleanly without coupling to OS commands or network I/O).

use std::path::{Path, PathBuf};
use std::time::Instant;

use glam::Vec2;
use glyph_port::{Modifiers, MouseButton};
use glyph_ui::{
    build_guide, guide_content_width_px_for, guide_layout_metrics, guide_link_at, layout_document,
    layout_guide_section_with_aspect, layout_plain_text_with_aspect, parse_guide_link_hit,
    DocumentMode, GuideDisplayLine, GuideLayoutMetrics, GuideLineKind, GuideModel, GuideSection,
    GuideTabItem, LinkKind, ScrollState, ThemeTokens, UiDrawList, CONTENT_MAX_FONT_PX,
    CONTENT_MIN_FONT_PX, GUIDE_DEFAULT_SIZE,
};
use glyph_wm::Rect2D;
use winit::keyboard::{Key, KeyCode, NamedKey};
use winit::window::CursorIcon;

use crate::input::VerticalWheel;
use crate::links::{load_local_viewer_file, LinkOrigin, LoadedViewerFile};

const MAX_SEARCH_QUERY_CHARS: usize = 64;
const MAX_HISTORY_DEPTH: usize = 64;
const DEFAULT_BODY_WHEEL_STEP_PX: f32 = 60.0;
const SIDEBAR_WHEEL_STEP_PX: f32 = 48.0;
/// Step size (logical px) for File Viewer interactive content zoom.
pub const VIEWER_ZOOM_STEP_PX: f32 = 2.0;

/// Pending confirmation to load a remote file larger than the default 2 MiB preview cap
/// (still bounded by `OP_READ_FILE`'s 8 MiB ceiling).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LargeRemoteConfirm {
    pub host: String,
    pub path: String,
    pub line: Option<u32>,
    pub size: u64,
    pub push_history: bool,
}

/// Host action requested by [`FileViewerWindow`] after handling an input event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ViewerOutcome {
    /// Event was ignored (no redraw needed).
    Ignored,
    /// Visual state inside the viewer changed (redraw needed).
    Redraw,
    /// Viewer modal closed cleanly.
    Closed,
    /// User clicked a clickable link inside the currently displayed document.
    OpenLink {
        target: LinkKind,
        raw: String,
        base_dir: Option<PathBuf>,
        origin: LinkOrigin,
    },
    /// User confirmed loading a large remote file up to the bus read ceiling.
    ConfirmLargeRemote(LargeRemoteConfirm),
}

/// What laying a document out costs to redo: its wrapped lines, and with a search query the
/// tabs and match counts that come out of the same pass. [`FileViewerWindow`] keeps the last one
/// and reuses it for as long as [`LayoutKey`] is unchanged, so a frame that only scrolls, or is
/// drawn because a terminal behind the viewer printed, wraps nothing (measured 2026-12-19 on a
/// 250 KB source file: 5.3 ms to lay out, 0.23 ms to hand the kept lines to a model).
#[derive(Debug)]
struct LaidOut {
    key: LayoutKey,
    lines: Vec<GuideDisplayLine>,
    /// `Some` under a search query: the tabs with their match counts, and the total.
    search: Option<(Vec<GuideTabItem>, usize)>,
}

/// Everything the layout of a document reads.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LayoutKey {
    doc: u64,
    active_section: usize,
    query: String,
    content_w: u32,
    eff_px: u32,
    char_aspect: u32,
}

/// A number no other loaded document has: what a kept layout is checked against.
fn next_doc_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

#[derive(Clone, Debug)]
struct ViewerDoc {
    /// Unique to this load of the file ([`next_doc_id`]): the text and sections never change
    /// after it.
    id: u64,
    path: PathBuf,
    origin: LinkOrigin,
    mode: DocumentMode,
    title: String,
    subtitle: String,
    sections: Vec<GuideSection>,
    /// Preserved raw text for `PlainText` re-layout on window resize.
    plain_text: Option<String>,
    active_section: usize,
    focus_line: Option<u32>,
    scroll: ScrollState,
    sidebar_scroll: ScrollState,
    /// One-shot line number to center once the live viewport dimensions are known.
    pending_center_line: Option<u32>,
    /// Present when this document is a large-remote-file confirmation prompt.
    large_confirm: Option<LargeRemoteConfirm>,
}

/// Pure state machine for the native floating File / Markdown Viewer modal.
#[derive(Clone, Debug)]
pub struct FileViewerWindow {
    open: bool,
    current: Option<ViewerDoc>,
    history: Vec<ViewerDoc>,
    origin: Option<Vec2>,
    drag_offset: Option<Vec2>,
    captured_buttons: Vec<MouseButton>,
    search_query: String,
    search_focused: bool,
    last_draw: Option<UiDrawList>,
    last_viewport: (f32, f32),
    last_font_px: f32,
    default_text_scale: f32,
    content_font_override: Option<f32>,
    char_aspect: f32,
    /// The last layout ([`LaidOut`]), kept while its key holds.
    laid_out: std::cell::RefCell<Option<std::rc::Rc<LaidOut>>>,
}

impl Default for FileViewerWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl FileViewerWindow {
    /// Create a closed File Viewer window.
    #[must_use]
    pub fn new() -> Self {
        Self {
            open: false,
            current: None,
            history: Vec::new(),
            origin: None,
            drag_offset: None,
            captured_buttons: Vec::new(),
            search_query: String::new(),
            search_focused: false,
            last_draw: None,
            last_viewport: GUIDE_DEFAULT_SIZE,
            last_font_px: ThemeTokens::dark().font_px,
            default_text_scale: crate::live_config::DEFAULT_VIEWER_TEXT_SCALE,
            content_font_override: None,
            char_aspect: glyph_ui::guide::DEFAULT_CHAR_ASPECT,
            laid_out: std::cell::RefCell::new(None),
        }
    }

    /// Update the live monospace character aspect ratio (`StageFont::aspect`) so inline link
    /// underlines and `"guide:link:<idx>"` hit-boxes align sub-pixel-exact with rendered text.
    pub fn set_char_aspect(&mut self, aspect: f32) {
        if aspect.is_finite() && aspect > 0.1 && aspect <= 2.0 {
            self.char_aspect = aspect;
        }
    }

    /// Update the configured default viewer content scale multiplier (`viewer.text_scale`).
    pub fn set_default_text_scale(&mut self, scale: f32) {
        if scale.is_finite() && scale > 0.0 {
            self.default_text_scale = scale.clamp(
                crate::live_config::MIN_VIEWER_TEXT_SCALE,
                crate::live_config::MAX_VIEWER_TEXT_SCALE,
            );
            if self.content_font_override.is_none() {
                self.last_draw = None;
            }
        }
    }

    /// Configured default content font size (`theme_font_px * default_text_scale`, clamped).
    #[must_use]
    pub fn default_font_px(&self, theme_font_px: f32) -> f32 {
        let base = if theme_font_px.is_finite() && theme_font_px > 0.0 {
            theme_font_px
        } else {
            ThemeTokens::dark().font_px
        };
        (base * self.default_text_scale).clamp(CONTENT_MIN_FONT_PX, CONTENT_MAX_FONT_PX)
    }

    /// Effective content font size in logical pixels for `theme_font_px`: per-pane override when
    /// set, else [`Self::default_font_px`].
    #[must_use]
    pub fn effective_font_px(&self, theme_font_px: f32) -> f32 {
        let raw = self
            .content_font_override
            .unwrap_or_else(|| self.default_font_px(theme_font_px));
        raw.clamp(CONTENT_MIN_FONT_PX, CONTENT_MAX_FONT_PX)
    }

    /// Per-pane saved font-size override (logical px), or `None` when following Settings default.
    #[must_use]
    pub const fn font_px_override(&self) -> Option<f32> {
        self.content_font_override
    }

    /// Set (or clear with `None`) the File Viewer's per-pane font-size override, re-anchoring
    /// scroll position cleanly to the current source line or proportional document offset.
    /// Setting an override equal to the current default clears it back to `None` so Settings
    /// `viewer.text_scale` continues scaling this pane.
    pub fn set_font_px_override(&mut self, override_px: Option<f32>, theme_font_px: f32) -> bool {
        let default_px = self.default_font_px(theme_font_px).round();
        let normalized = override_px
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(CONTENT_MIN_FONT_PX, CONTENT_MAX_FONT_PX).round())
            .filter(|&v| (v - default_px).abs() >= 0.01);
        let old_eff = self.effective_font_px(theme_font_px);
        let override_changed = match (self.content_font_override, normalized) {
            (Some(a), Some(b)) => (a - b).abs() > 1e-3,
            (None, None) => false,
            _ => true,
        };
        let mut theme_probe = ThemeTokens::dark();
        theme_probe.font_px = theme_font_px;
        let win_size = self.window_size(self.last_viewport);
        let old_anchor = self.current.as_ref().map(|doc| {
            let old_model = self.build_model(self.last_viewport, theme_font_px);
            let old_metrics = guide_layout_metrics(&old_model, win_size, &theme_probe);
            let top_idx = (doc.scroll.offset_px() / old_metrics.line_height.max(1.0))
                .floor()
                .max(0.0) as usize;
            let top_src_line = old_model.lines.get(top_idx).and_then(|l| l.source_line);
            (
                doc.scroll.offset_px(),
                old_metrics.body_content_height,
                top_src_line,
            )
        });
        self.content_font_override = normalized;
        let new_eff = self.effective_font_px(theme_font_px);
        if (new_eff - old_eff).abs() > 1e-3 {
            if let Some((old_scroll_px, old_content_h, top_src_line)) = old_anchor {
                let new_model = self.build_model(self.last_viewport, theme_font_px);
                let new_metrics = guide_layout_metrics(&new_model, win_size, &theme_probe);
                let anchored_px = if let Some(src_line) = top_src_line {
                    new_model
                        .lines
                        .iter()
                        .position(|l| l.source_line.is_some_and(|n| n >= src_line))
                        .map_or(new_metrics.body_max_scroll_px, |idx| {
                            idx as f32 * new_metrics.line_height
                        })
                } else if old_content_h > 0.0 {
                    let frac = (old_scroll_px / old_content_h).clamp(0.0, 1.0);
                    frac * new_metrics.body_content_height
                } else {
                    0.0
                }
                .clamp(0.0, new_metrics.body_max_scroll_px);
                if let Some(doc) = self.current.as_mut() {
                    doc.scroll.set_line_height(new_metrics.line_height * 3.0);
                    doc.scroll.set_bounds(
                        new_metrics.body_content_height,
                        new_metrics.body_viewport[3],
                    );
                    doc.scroll.set_offset_px(anchored_px);
                }
            }
            self.last_draw = None;
            return true;
        }
        if override_changed {
            self.last_draw = None;
        }
        override_changed
    }

    /// Step the File Viewer's content font size by `delta_px` (e.g. `+2.0` / `-2.0`).
    pub fn step_font_size(&mut self, delta_px: f32, theme_font_px: f32) -> (bool, f32) {
        let cur = self.effective_font_px(theme_font_px);
        let next = (cur + delta_px)
            .clamp(CONTENT_MIN_FONT_PX, CONTENT_MAX_FONT_PX)
            .round();
        let changed = self.set_font_px_override(Some(next), theme_font_px);
        (changed, self.effective_font_px(theme_font_px))
    }

    /// Reset the File Viewer's content font size back to the Settings default.
    pub fn reset_font_size(&mut self, theme_font_px: f32) -> (bool, f32) {
        let changed = self.set_font_px_override(None, theme_font_px);
        (changed, self.effective_font_px(theme_font_px))
    }

    /// Whether the floating File Viewer modal is currently visible.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open && self.current.is_some()
    }

    /// Whether a floating header drag is currently active.
    #[must_use]
    pub const fn is_dragging(&self) -> bool {
        self.is_open() && self.drag_offset.is_some()
    }

    /// Whether the viewer currently holds an active pointer button capture or header drag.
    #[must_use]
    pub fn has_pointer_capture(&self) -> bool {
        !self.captured_buttons.is_empty() || self.drag_offset.is_some()
    }

    /// Whether the search input box currently has active text focus.
    #[must_use]
    pub const fn is_search_focused(&self) -> bool {
        self.is_open() && self.search_focused
    }

    /// Whether `< Back` history navigation is available.
    #[must_use]
    pub fn can_go_back(&self) -> bool {
        !self.history.is_empty()
    }

    /// Path of the currently displayed file, if open.
    #[must_use]
    pub fn active_path(&self) -> Option<&Path> {
        self.current.as_ref().map(|d| d.path.as_path())
    }

    /// Active document mode (`"markdown"` or `"plain_text"`), if open.
    #[must_use]
    pub fn active_mode_str(&self) -> Option<&'static str> {
        self.current.as_ref().map(|d| match d.mode {
            DocumentMode::Markdown => "markdown",
            DocumentMode::PlainText => "plain_text",
        })
    }

    /// Active 1-based highlighted source line, if any.
    #[must_use]
    pub fn focus_line(&self) -> Option<u32> {
        self.current.as_ref().and_then(|d| d.focus_line)
    }

    /// Open a validated local file from disk, optionally pushing the previous document onto the
    /// `< Back` history stack and centering/highlighting `line` (1-based).
    pub fn open_local_file(
        &mut self,
        path: &Path,
        line: Option<u32>,
        push_history: bool,
    ) -> Result<LoadedViewerFile, String> {
        let loaded = load_local_viewer_file(path)?;
        self.open_loaded(loaded.clone(), LinkOrigin::Local, line, push_history);
        Ok(loaded)
    }

    /// Open already-loaded document content (local or fetched from a remote host).
    pub fn open_loaded(
        &mut self,
        loaded: LoadedViewerFile,
        origin: LinkOrigin,
        line: Option<u32>,
        push_history: bool,
    ) {
        if push_history {
            if let Some(mut prev) = self.current.take() {
                // Settle any in-flight smooth-scroll animation before archiving so `< Back`
                // restores the exact destination without resuming a stale glide.
                let body_target = prev.scroll.target_px();
                prev.scroll.set_offset_px(body_target);
                let sb_target = prev.sidebar_scroll.target_px();
                prev.sidebar_scroll.set_offset_px(sb_target);
                if self.history.len() >= MAX_HISTORY_DEPTH {
                    self.history.remove(0);
                }
                self.history.push(prev);
            }
        } else if self
            .current
            .as_ref()
            .is_none_or(|d| d.large_confirm.is_none())
        {
            self.history.clear();
        }
        let subtitle = match &origin {
            LinkOrigin::Local => loaded.subtitle,
            LinkOrigin::Remote { host } => format!("{host}:{}", loaded.subtitle),
        };
        let win_size = self.window_size(self.last_viewport);
        let probe_w = guide_content_width_px_for(win_size, false);
        let (sections, _) = layout_document(
            loaded.mode,
            &loaded.title,
            &loaded.text,
            probe_w,
            self.last_font_px,
        );
        let clean_line = line.filter(|&n| n >= 1);
        let doc = ViewerDoc {
            id: next_doc_id(),
            path: loaded.path,
            origin,
            mode: loaded.mode,
            title: loaded.title,
            subtitle,
            sections,
            plain_text: (loaded.mode == DocumentMode::PlainText).then_some(loaded.text),
            active_section: 0,
            focus_line: clean_line,
            scroll: ScrollState::with_line_height(DEFAULT_BODY_WHEEL_STEP_PX),
            sidebar_scroll: ScrollState::with_line_height(SIDEBAR_WHEEL_STEP_PX),
            pending_center_line: clean_line,
            large_confirm: None,
        };
        self.current = Some(doc);
        self.open = true;
        self.search_query.clear();
        self.search_focused = false;
        self.last_draw = None;
    }

    /// Open a confirmation prompt for a remote file larger than `max_bytes` (and within
    /// `ceiling_bytes`). Pressing `Enter` or clicking the link emits
    /// [`ViewerOutcome::ConfirmLargeRemote`].
    pub fn open_large_remote_confirm(
        &mut self,
        confirm: LargeRemoteConfirm,
        max_bytes: u64,
        ceiling_bytes: u64,
    ) {
        let size_s = glyph_ui::links::format_byte_size(confirm.size);
        let cap_s = glyph_ui::links::format_byte_size(max_bytes);
        let ceil_s = glyph_ui::links::format_byte_size(ceiling_bytes);
        let md = format!(
            "# Large Remote File\n\n\
             **Host:** `{host}`\n\
             **Path:** `{path}`\n\
             **Size:** {size_s} (default preview cap is {cap_s}; bus ceiling is {ceil_s})\n\n\
             [Load full file ({size_s})]({path})\n\n\
             Press **Enter** or click the link above to fetch the full file, or **Esc** to cancel.\n",
            host = confirm.host,
            path = confirm.path,
        );
        let path = PathBuf::from(&confirm.path);
        let title = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Large File")
            .to_owned();
        let loaded = LoadedViewerFile {
            path,
            title,
            subtitle: confirm.path.clone(),
            mode: DocumentMode::Markdown,
            text: md,
        };
        let origin = LinkOrigin::Remote {
            host: confirm.host.clone(),
        };
        self.open_loaded(loaded, origin, None, confirm.push_history);
        if let Some(doc) = self.current.as_mut() {
            doc.large_confirm = Some(confirm);
        }
    }

    /// Pop the `< Back` history stack and restore the previous document, returning `true` when
    /// history had an entry.
    pub fn go_back(&mut self) -> bool {
        let Some(prev) = self.history.pop() else {
            return false;
        };
        self.current = Some(prev);
        self.search_query.clear();
        self.search_focused = false;
        self.last_draw = None;
        true
    }

    /// Close the File Viewer modal and clear transient drag, capture, search, and history state.
    pub fn close(&mut self) {
        self.open = false;
        self.current = None;
        self.history.clear();
        self.drag_offset = None;
        self.captured_buttons.clear();
        self.search_query.clear();
        self.search_focused = false;
        self.last_draw = None;
    }

    fn close_from_pointer(&mut self) {
        self.open = false;
        self.current = None;
        self.history.clear();
        self.drag_offset = None;
        if !self.captured_buttons.contains(&MouseButton::Left) {
            self.captured_buttons.push(MouseButton::Left);
        }
        self.search_query.clear();
        self.search_focused = false;
        self.last_draw = None;
    }

    /// Whether body or TOC sidebar smooth scroll is currently animating.
    #[must_use]
    pub fn is_scroll_animating(&self) -> bool {
        self.current
            .as_ref()
            .is_some_and(|doc| doc.scroll.is_animating() || doc.sidebar_scroll.is_animating())
    }

    /// Advance body and TOC sidebar smooth-scroll animations by `dt_secs`.
    /// Returns `(moved, still_animating)`.
    pub fn step_scroll(&mut self, dt_secs: f32) -> (bool, bool) {
        let Some(doc) = self.current.as_mut() else {
            return (false, false);
        };
        let (m1, a1) = doc.scroll.step_with_change(dt_secs);
        let (m2, a2) = doc.sidebar_scroll.step_with_change(dt_secs);
        (m1 || m2, a1 || a2)
    }

    /// Immediately settle body and TOC sidebar smooth-scroll animations (when animations are off).
    pub fn snap_scroll(&mut self) -> bool {
        let Some(doc) = self.current.as_mut() else {
            return false;
        };
        doc.scroll.snap() | doc.sidebar_scroll.snap()
    }

    /// Clear transient drag, pointer capture, and search focus on OS blur or palette open.
    pub fn on_blur(&mut self) -> bool {
        let mut changed = false;
        self.drag_offset = None;
        self.captured_buttons.clear();
        if self.search_focused {
            self.search_focused = false;
            changed = true;
        }
        changed
    }

    /// Current floating viewer rectangle clamped inside `viewport`.
    #[must_use]
    pub fn rect(&self, viewport: (f32, f32)) -> Rect2D {
        let vw = if viewport.0.is_finite() {
            viewport.0.max(1.0)
        } else {
            1.0
        };
        let vh = if viewport.1.is_finite() {
            viewport.1.max(1.0)
        } else {
            1.0
        };
        let w = GUIDE_DEFAULT_SIZE.0.min((vw - 40.0).max(260.0)).min(vw);
        let h = GUIDE_DEFAULT_SIZE.1.min((vh - 56.0).max(240.0)).min(vh);
        let max_x = (vw - w).max(0.0);
        let max_y = (vh - h).max(0.0);
        let (x, y) = match self.origin {
            Some(pos) => (pos.x.clamp(0.0, max_x), pos.y.clamp(0.0, max_y)),
            None => (((vw - w) * 0.5).max(0.0), ((vh - h) * 0.5).max(0.0)),
        };
        Rect2D::new(x, y, w, h)
    }

    fn window_size(&self, viewport: (f32, f32)) -> (f32, f32) {
        let r = self.rect(viewport);
        (r.width, r.height)
    }

    fn apply_pending_center(&mut self, viewport: (f32, f32), theme: &ThemeTokens) {
        let Some(target_line) = self.current.as_ref().and_then(|d| d.pending_center_line) else {
            return;
        };
        let rect = self.rect(viewport);
        let model = self.build_model(viewport, theme.font_px);
        let metrics = guide_layout_metrics(&model, (rect.width, rect.height), theme);
        let hit_idx = model
            .lines
            .iter()
            .position(|l| l.source_line == Some(target_line))
            .unwrap_or_else(|| {
                // For Markdown (no 1:1 source gutter), estimate proportionally by line number.
                let approx_max_idx =
                    (metrics.body_max_scroll_px / metrics.line_height.max(1.0)).ceil() as usize;
                (target_line.saturating_sub(1) as usize).min(approx_max_idx)
            });
        let target_px = (hit_idx as f32 * metrics.line_height - metrics.body_viewport[3] / 3.0)
            .clamp(0.0, metrics.body_max_scroll_px);
        if let Some(doc) = self.current.as_mut() {
            doc.scroll.set_line_height(metrics.line_height * 3.0);
            doc.scroll
                .set_bounds(metrics.body_content_height, metrics.body_viewport[3]);
            doc.scroll.set_offset_px(target_px);
            doc.pending_center_line = None;
        }
    }

    /// The document laid out for this width, font and query: the kept one when nothing it reads
    /// has changed ([`LayoutKey`]), else a new one, which is kept.
    fn laid_out(&self, doc: &ViewerDoc, content_w: f32, eff_px: f32) -> std::rc::Rc<LaidOut> {
        let query = self.search_query.trim();
        let key = LayoutKey {
            doc: doc.id,
            active_section: doc.active_section,
            query: query.to_owned(),
            content_w: content_w.to_bits(),
            eff_px: eff_px.to_bits(),
            char_aspect: self.char_aspect.to_bits(),
        };
        if let Some(kept) = self.laid_out.borrow().as_ref().filter(|l| l.key == key) {
            return std::rc::Rc::clone(kept);
        }

        let make_plain_lines = || {
            doc.plain_text
                .as_deref()
                .map(|src| layout_plain_text_with_aspect(src, content_w, eff_px, self.char_aspect))
                .unwrap_or_default()
        };
        let (lines, search) = if query.is_empty() {
            let lines = match doc.mode {
                DocumentMode::PlainText => make_plain_lines(),
                DocumentMode::Markdown => doc
                    .sections
                    .get(doc.active_section)
                    .map(|s| {
                        layout_guide_section_with_aspect(s, content_w, eff_px, self.char_aspect)
                    })
                    .unwrap_or_default(),
            };
            (lines, None)
        } else {
            let tokens: Vec<String> = query
                .split_whitespace()
                .map(str::to_ascii_lowercase)
                .collect();
            let mut lines: Vec<GuideDisplayLine> = Vec::new();
            let mut tabs: Vec<GuideTabItem> = Vec::with_capacity(doc.sections.len());
            let mut total_matches = 0usize;

            match doc.mode {
                DocumentMode::PlainText => {
                    let matched: Vec<GuideDisplayLine> = make_plain_lines()
                        .into_iter()
                        .filter(|line| {
                            let hay = line.text.to_ascii_lowercase();
                            tokens.iter().all(|tok| hay.contains(tok.as_str()))
                        })
                        .collect();
                    total_matches = matched.len();
                    lines.extend(matched);
                    if let Some(sec) = doc.sections.first() {
                        tabs.push(GuideTabItem {
                            id: sec.id.clone(),
                            title: sec.title.clone(),
                            active: true,
                            match_count: Some(total_matches),
                        });
                    }
                }
                DocumentMode::Markdown => {
                    for (idx, sec) in doc.sections.iter().enumerate() {
                        let sec_lines = layout_guide_section_with_aspect(
                            sec,
                            content_w,
                            eff_px,
                            self.char_aspect,
                        );
                        let matched: Vec<GuideDisplayLine> = sec_lines
                            .into_iter()
                            .filter(|line| {
                                if matches!(line.kind, GuideLineKind::Blank | GuideLineKind::Rule)
                                    || line.text.is_empty()
                                {
                                    return false;
                                }
                                let hay =
                                    format!("{} {}", sec.title, line.text).to_ascii_lowercase();
                                tokens.iter().all(|tok| hay.contains(tok.as_str()))
                            })
                            .collect();
                        let count = matched.len();
                        total_matches += count;
                        tabs.push(GuideTabItem {
                            id: sec.id.clone(),
                            title: sec.title.clone(),
                            active: idx == doc.active_section,
                            match_count: Some(count),
                        });
                        if count > 0 {
                            if !lines.is_empty() {
                                lines.push(GuideDisplayLine::new(GuideLineKind::Blank, ""));
                            }
                            if doc.sections.len() > 1 {
                                lines.push(GuideDisplayLine::new(
                                    GuideLineKind::SearchSectionHeader {
                                        section_id: sec.id.clone(),
                                    },
                                    format!("{} ({count}) — click to open section", sec.title),
                                ));
                            }
                            lines.extend(matched);
                        }
                    }
                }
            }

            if lines.is_empty() {
                lines.push(GuideDisplayLine::new(
                    GuideLineKind::EmptyNotice,
                    format!("No matches for \"{query}\". Press Esc or Ctrl+U to clear search."),
                ));
            }
            (lines, Some((tabs, total_matches)))
        };

        let laid = std::rc::Rc::new(LaidOut { key, lines, search });
        *self.laid_out.borrow_mut() = Some(std::rc::Rc::clone(&laid));
        laid
    }

    fn build_model(&self, viewport: (f32, f32), font_px: f32) -> GuideModel {
        let Some(doc) = self.current.as_ref() else {
            return GuideModel::default();
        };
        let eff_px = self.effective_font_px(font_px);
        let win_size = self.window_size(viewport);
        let show_sidebar = doc.mode == DocumentMode::Markdown && doc.sections.len() > 1;
        let content_w = guide_content_width_px_for(win_size, show_sidebar);
        let laid = self.laid_out(doc, content_w, eff_px);
        let lines = laid.lines.clone();

        let (tabs, active_title, search_match_count) = match &laid.search {
            None => {
                let tabs = doc
                    .sections
                    .iter()
                    .enumerate()
                    .map(|(i, s)| GuideTabItem {
                        id: s.id.clone(),
                        title: s.title.clone(),
                        active: i == doc.active_section,
                        match_count: None,
                    })
                    .collect();
                let active_title = match doc.mode {
                    DocumentMode::PlainText => doc.title.clone(),
                    DocumentMode::Markdown => doc
                        .sections
                        .get(doc.active_section)
                        .map_or_else(|| doc.title.clone(), |s| s.title.clone()),
                };
                (tabs, active_title, 0)
            }
            Some((tabs, total_matches)) => (tabs.clone(), doc.title.clone(), *total_matches),
        };
        GuideModel {
            window_title: doc.title.clone(),
            subtitle: doc.subtitle.clone(),
            show_sidebar: Some(show_sidebar),
            can_go_back: !self.history.is_empty(),
            focus_line: doc.focus_line,
            char_aspect: self.char_aspect,
            content_font_px: Some(eff_px),
            tabs,
            active_title,
            active_index: doc.active_section,
            section_count: doc.sections.len(),
            search_query: self.search_query.clone(),
            search_focused: self.search_focused,
            search_match_count,
            lines,
            scroll_px: doc.scroll.offset_px(),
            sidebar_scroll_px: doc.sidebar_scroll.offset_px(),
        }
    }

    fn sync_scroll_bounds(
        &mut self,
        viewport: (f32, f32),
        theme: &ThemeTokens,
    ) -> (Rect2D, GuideModel, GuideLayoutMetrics) {
        self.last_viewport = viewport;
        self.last_font_px = theme.font_px;
        let rect = self.rect(viewport);
        let mut model = self.build_model(viewport, theme.font_px);
        let metrics = guide_layout_metrics(&model, (rect.width, rect.height), theme);
        if let Some(doc) = self.current.as_mut() {
            doc.scroll.set_line_height(metrics.line_height * 3.0);
            doc.scroll
                .set_bounds(metrics.body_content_height, metrics.body_viewport[3]);
            doc.sidebar_scroll
                .set_bounds(metrics.sidebar_content_height, metrics.sidebar_viewport[3]);
            model.scroll_px = doc.scroll.offset_px();
            model.sidebar_scroll_px = doc.sidebar_scroll.offset_px();
        }
        (rect, model, metrics)
    }

    fn step_section(&mut self, delta: isize) {
        let Some(doc) = self.current.as_mut() else {
            return;
        };
        if doc.sections.len() <= 1 {
            return;
        }
        let next = if delta < 0 {
            doc.active_section.saturating_sub(delta.unsigned_abs())
        } else {
            (doc.active_section + delta as usize).min(doc.sections.len() - 1)
        };
        if next != doc.active_section || !self.search_query.is_empty() {
            doc.active_section = next;
            doc.scroll.reset();
            let (y0, y1) = GuideLayoutMetrics::sidebar_tab_span(next);
            doc.sidebar_scroll.ensure_visible(y0, y1, 12.0, true);
            self.search_query.clear();
            self.search_focused = false;
        }
    }

    /// Whether a key press while the File Viewer is open should be routed to it.
    #[must_use]
    pub fn handles_key(
        &self,
        code: Option<KeyCode>,
        logical: &Key,
        text: Option<&str>,
        mods: Modifiers,
    ) -> bool {
        if !self.is_open() {
            return false;
        }
        if mods.ctrl && !mods.alt && !mods.super_key {
            return matches!(code, Some(KeyCode::KeyF | KeyCode::KeyU));
        }
        if mods.alt && !mods.ctrl && !mods.super_key {
            return code == Some(KeyCode::ArrowLeft)
                || matches!(logical, Key::Named(NamedKey::ArrowLeft));
        }
        if mods.ctrl || mods.alt || mods.super_key {
            return false;
        }
        if !self.search_focused
            && self
                .current
                .as_ref()
                .is_some_and(|d| d.large_confirm.is_some())
            && (matches!(code, Some(KeyCode::Enter | KeyCode::NumpadEnter))
                || matches!(logical, Key::Named(NamedKey::Enter)))
        {
            return true;
        }
        let is_nav = matches!(
            code,
            Some(
                KeyCode::ArrowUp
                    | KeyCode::ArrowDown
                    | KeyCode::PageUp
                    | KeyCode::PageDown
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::Tab
                    | KeyCode::Escape
            )
        ) || matches!(
            logical,
            Key::Named(
                NamedKey::ArrowUp
                    | NamedKey::ArrowDown
                    | NamedKey::PageUp
                    | NamedKey::PageDown
                    | NamedKey::Home
                    | NamedKey::End
                    | NamedKey::Tab
                    | NamedKey::Escape
            )
        );
        if is_nav {
            return true;
        }
        if !self.search_focused
            && self.can_go_back()
            && (code == Some(KeyCode::Backspace)
                || matches!(logical, Key::Named(NamedKey::Backspace)))
        {
            return true;
        }
        if let Some(t) = crate::input::typed_text(logical, text) {
            if t == "/" || self.search_focused {
                return true;
            }
        }
        if self.search_focused
            && (matches!(
                code,
                Some(KeyCode::Backspace | KeyCode::Enter | KeyCode::NumpadEnter)
            ) || matches!(logical, Key::Named(NamedKey::Backspace | NamedKey::Enter)))
        {
            return true;
        }
        false
    }

    /// Handle one keyboard press while the File Viewer is open.
    pub fn handle_key_event(
        &mut self,
        code: Option<KeyCode>,
        logical: &Key,
        text: Option<&str>,
        mods: Modifiers,
        viewport: (f32, f32),
        theme: &ThemeTokens,
    ) -> ViewerOutcome {
        if !self.is_open() {
            return ViewerOutcome::Ignored;
        }
        self.last_viewport = viewport;
        self.last_font_px = theme.font_px;

        // Bare Escape: clear search query first, then close viewer.
        if (code == Some(KeyCode::Escape) || matches!(logical, Key::Named(NamedKey::Escape)))
            && !mods.ctrl
            && !mods.alt
            && !mods.shift
            && !mods.super_key
        {
            if !self.search_query.is_empty() {
                self.search_query.clear();
                if let Some(doc) = self.current.as_mut() {
                    doc.scroll.reset();
                }
                self.search_focused = false;
                return ViewerOutcome::Redraw;
            }
            self.close();
            return ViewerOutcome::Closed;
        }

        // Alt+Left navigates back in viewer history.
        if mods.alt && !mods.ctrl && !mods.super_key {
            if code == Some(KeyCode::ArrowLeft)
                || matches!(logical, Key::Named(NamedKey::ArrowLeft))
            {
                return if self.go_back() {
                    ViewerOutcome::Redraw
                } else {
                    ViewerOutcome::Ignored
                };
            }
            return ViewerOutcome::Ignored;
        }

        // Ctrl+F focuses search; Ctrl+U clears search.
        if mods.ctrl && !mods.alt && !mods.super_key {
            if code == Some(KeyCode::KeyF) {
                self.search_focused = true;
                return ViewerOutcome::Redraw;
            }
            if code == Some(KeyCode::KeyU) {
                self.search_focused = true;
                if !self.search_query.is_empty() {
                    self.search_query.clear();
                    if let Some(doc) = self.current.as_mut() {
                        doc.scroll.reset();
                    }
                }
                return ViewerOutcome::Redraw;
            }
            return ViewerOutcome::Ignored;
        }
        if mods.ctrl || mods.alt || mods.super_key {
            return ViewerOutcome::Ignored;
        }

        // Backspace outside search navigates back in history.
        if !self.search_focused
            && (code == Some(KeyCode::Backspace)
                || matches!(logical, Key::Named(NamedKey::Backspace)))
        {
            return if self.go_back() {
                ViewerOutcome::Redraw
            } else {
                ViewerOutcome::Ignored
            };
        }

        if code == Some(KeyCode::Tab) || matches!(logical, Key::Named(NamedKey::Tab)) {
            let prev = self.current.as_ref().map(|d| d.active_section);
            let _ = self.sync_scroll_bounds(viewport, theme);
            self.step_section(if mods.shift { -1 } else { 1 });
            return if self.current.as_ref().map(|d| d.active_section) != prev {
                ViewerOutcome::Redraw
            } else {
                ViewerOutcome::Ignored
            };
        }

        // Scroll navigation.
        let is_up =
            code == Some(KeyCode::ArrowUp) || matches!(logical, Key::Named(NamedKey::ArrowUp));
        let is_down =
            code == Some(KeyCode::ArrowDown) || matches!(logical, Key::Named(NamedKey::ArrowDown));
        let is_pgup =
            code == Some(KeyCode::PageUp) || matches!(logical, Key::Named(NamedKey::PageUp));
        let is_pgdn =
            code == Some(KeyCode::PageDown) || matches!(logical, Key::Named(NamedKey::PageDown));
        let is_home = code == Some(KeyCode::Home) || matches!(logical, Key::Named(NamedKey::Home));
        let is_end = code == Some(KeyCode::End) || matches!(logical, Key::Named(NamedKey::End));
        if is_up || is_down || is_pgup || is_pgdn || is_home || is_end {
            let (_, _, metrics) = self.sync_scroll_bounds(viewport, theme);
            let moved = if let Some(doc) = self.current.as_mut() {
                let step_px = doc.scroll.config().line_height_px.max(1.0);
                let line_delta = metrics.line_height / step_px;
                let page_px =
                    (metrics.body_viewport[3] - metrics.line_height * 2.0).max(metrics.line_height);
                let page_delta = page_px / step_px;
                let now = Instant::now();
                if is_up {
                    doc.scroll.on_line_delta(-line_delta, now)
                } else if is_down {
                    doc.scroll.on_line_delta(line_delta, now)
                } else if is_pgup {
                    doc.scroll.on_line_delta(-page_delta, now)
                } else if is_pgdn {
                    doc.scroll.on_line_delta(page_delta, now)
                } else if is_home {
                    doc.scroll.set_offset_px(0.0)
                } else {
                    doc.scroll.set_offset_px(doc.scroll.max_scroll_px())
                }
            } else {
                false
            };
            return if moved {
                ViewerOutcome::Redraw
            } else {
                ViewerOutcome::Ignored
            };
        }

        if !self.search_focused
            && (matches!(code, Some(KeyCode::Enter | KeyCode::NumpadEnter))
                || matches!(logical, Key::Named(NamedKey::Enter)))
        {
            if let Some(confirm) = self.current.as_ref().and_then(|d| d.large_confirm.clone()) {
                return ViewerOutcome::ConfirmLargeRemote(confirm);
            }
        }
        if self.search_focused
            && (matches!(code, Some(KeyCode::Enter | KeyCode::NumpadEnter))
                || matches!(logical, Key::Named(NamedKey::Enter)))
        {
            self.search_focused = false;
            return ViewerOutcome::Redraw;
        }
        if self.search_focused
            && (code == Some(KeyCode::Backspace)
                || matches!(logical, Key::Named(NamedKey::Backspace)))
        {
            if self.search_query.pop().is_some() {
                if let Some(doc) = self.current.as_mut() {
                    doc.scroll.reset();
                }
                return ViewerOutcome::Redraw;
            }
            return ViewerOutcome::Ignored;
        }

        if let Some(t) = crate::input::typed_text(logical, text) {
            if !self.search_focused && t == "/" {
                self.search_focused = true;
                return ViewerOutcome::Redraw;
            }
            if self.search_focused {
                return self.handle_text(&t);
            }
        }
        ViewerOutcome::Ignored
    }

    /// Current search query text (for Copy/Cut when search is focused).
    #[must_use]
    pub fn search_query(&self) -> &str {
        &self.search_query
    }

    /// Clear the active search query (for Cut / `Cmd+Backspace`).
    pub fn clear_search_query(&mut self) -> ViewerOutcome {
        if !self.is_search_focused() || self.search_query.is_empty() {
            return ViewerOutcome::Ignored;
        }
        self.search_query.clear();
        if let Some(doc) = self.current.as_mut() {
            doc.scroll.reset();
        }
        ViewerOutcome::Redraw
    }

    /// Append committed text / IME input into the active viewer search bar.
    pub fn handle_text(&mut self, text: &str) -> ViewerOutcome {
        if !self.is_search_focused() || text.is_empty() {
            return ViewerOutcome::Ignored;
        }
        let mut changed = false;
        for ch in text.chars() {
            if ch.is_control() {
                continue;
            }
            if self.search_query.chars().count() >= MAX_SEARCH_QUERY_CHARS {
                break;
            }
            self.search_query.push(ch);
            changed = true;
        }
        if changed {
            if let Some(doc) = self.current.as_mut() {
                doc.scroll.reset();
            }
            ViewerOutcome::Redraw
        } else {
            ViewerOutcome::Ignored
        }
    }

    /// Build the floating File Viewer draw list and cache it for hit-testing.
    pub fn build_draw_list(
        &mut self,
        viewport: (f32, f32),
        theme: &ThemeTokens,
    ) -> (Rect2D, UiDrawList) {
        self.last_viewport = viewport;
        self.last_font_px = theme.font_px;
        self.apply_pending_center(viewport, theme);
        let (rect, model, _) = self.sync_scroll_bounds(viewport, theme);
        let dl = build_guide(&model, (rect.width, rect.height), theme);
        self.last_draw = Some(dl.clone());
        (rect, dl)
    }

    /// Handle a mouse button press at output-local `pt`.
    pub fn handle_mouse_press(
        &mut self,
        pt: Vec2,
        viewport: (f32, f32),
        button: MouseButton,
        theme: &ThemeTokens,
    ) -> (bool, ViewerOutcome) {
        if !self.is_open() {
            return (false, ViewerOutcome::Ignored);
        }
        let rect = self.rect(viewport);
        if !rect.contains(pt) {
            if self.search_focused {
                self.search_focused = false;
                return (false, ViewerOutcome::Redraw);
            }
            return (false, ViewerOutcome::Ignored);
        }

        if !self.captured_buttons.contains(&button) {
            self.captured_buttons.push(button);
        }
        if button != MouseButton::Left {
            return (true, ViewerOutcome::Ignored);
        }

        if self.last_draw.is_none() {
            let _ = self.build_draw_list(viewport, theme);
        }
        let hit = self
            .last_draw
            .as_ref()
            .and_then(|dl| dl.hit_test(pt.x - rect.x, pt.y - rect.y).map(str::to_owned));
        let Some(hit_id) = hit.filter(|id| id != "guide:body" && id != "guide:sidebar") else {
            if self.search_focused {
                self.search_focused = false;
                return (true, ViewerOutcome::Redraw);
            }
            return (true, ViewerOutcome::Ignored);
        };

        let outcome = match hit_id.as_str() {
            "guide:close" => {
                self.close_from_pointer();
                ViewerOutcome::Closed
            }
            "guide:nav:back" => {
                if self.go_back() {
                    ViewerOutcome::Redraw
                } else {
                    ViewerOutcome::Ignored
                }
            }
            "guide:header" => {
                self.drag_offset = Some(pt - Vec2::new(rect.x, rect.y));
                self.search_focused = false;
                ViewerOutcome::Redraw
            }
            "guide:search:input" => {
                self.search_focused = true;
                ViewerOutcome::Redraw
            }
            "guide:search:clear" => {
                self.search_query.clear();
                if let Some(doc) = self.current.as_mut() {
                    doc.scroll.reset();
                }
                self.search_focused = true;
                ViewerOutcome::Redraw
            }
            "guide:prev_section" => {
                let prev = self.current.as_ref().map(|d| d.active_section);
                let had_q = !self.search_query.is_empty();
                let _ = self.sync_scroll_bounds(viewport, theme);
                self.step_section(-1);
                if self.current.as_ref().map(|d| d.active_section) != prev || had_q {
                    ViewerOutcome::Redraw
                } else {
                    ViewerOutcome::Ignored
                }
            }
            "guide:next_section" => {
                let prev = self.current.as_ref().map(|d| d.active_section);
                let had_q = !self.search_query.is_empty();
                let _ = self.sync_scroll_bounds(viewport, theme);
                self.step_section(1);
                if self.current.as_ref().map(|d| d.active_section) != prev || had_q {
                    ViewerOutcome::Redraw
                } else {
                    ViewerOutcome::Ignored
                }
            }
            other => {
                if let Some(link_idx) = parse_guide_link_hit(other) {
                    if let Some(confirm) =
                        self.current.as_ref().and_then(|d| d.large_confirm.clone())
                    {
                        ViewerOutcome::ConfirmLargeRemote(confirm)
                    } else {
                        let win_size = self.window_size(viewport);
                        let model = self.build_model(viewport, theme.font_px);
                        if let Some(span) = guide_link_at(&model, win_size, link_idx) {
                            let base_dir = self
                                .current
                                .as_ref()
                                .and_then(|d| d.path.parent().map(Path::to_path_buf));
                            let origin = self
                                .current
                                .as_ref()
                                .map_or(LinkOrigin::Local, |d| d.origin.clone());
                            ViewerOutcome::OpenLink {
                                target: span.target,
                                raw: span.raw,
                                base_dir,
                                origin,
                            }
                        } else {
                            ViewerOutcome::Ignored
                        }
                    }
                } else if let Some(sec_id) = other
                    .strip_prefix("guide:tab:")
                    .or_else(|| other.strip_prefix("guide:jump:"))
                {
                    let _ = self.sync_scroll_bounds(viewport, theme);
                    if let Some(doc) = self.current.as_mut() {
                        if let Some(idx) = doc.sections.iter().position(|s| s.id == sec_id) {
                            doc.active_section = idx;
                            doc.scroll.reset();
                            let (y0, y1) = GuideLayoutMetrics::sidebar_tab_span(idx);
                            doc.sidebar_scroll.ensure_visible(y0, y1, 12.0, true);
                            self.search_query.clear();
                            self.search_focused = false;
                            ViewerOutcome::Redraw
                        } else {
                            ViewerOutcome::Ignored
                        }
                    } else {
                        ViewerOutcome::Ignored
                    }
                } else {
                    ViewerOutcome::Ignored
                }
            }
        };
        (true, outcome)
    }

    /// Handle cursor motion while the File Viewer is open.
    pub fn handle_mouse_move(
        &mut self,
        pt: Vec2,
        viewport: (f32, f32),
    ) -> (bool, CursorIcon, bool) {
        if !self.is_open() {
            return (false, CursorIcon::Default, false);
        }
        if let Some(offset) = self.drag_offset {
            let rect = self.rect(viewport);
            let max_x = (viewport.0 - rect.width).max(0.0);
            let max_y = (viewport.1 - rect.height).max(0.0);
            let next_pos = Vec2::new(
                (pt.x - offset.x).clamp(0.0, max_x),
                (pt.y - offset.y).clamp(0.0, max_y),
            );
            let changed = self
                .origin
                .is_none_or(|old| (old - next_pos).length() > 0.1);
            self.origin = Some(next_pos);
            return (true, CursorIcon::Grabbing, changed);
        }
        if !self.captured_buttons.is_empty() {
            return (true, CursorIcon::Default, false);
        }
        let rect = self.rect(viewport);
        if !rect.contains(pt) {
            return (false, CursorIcon::Default, false);
        }
        let hit = self
            .last_draw
            .as_ref()
            .and_then(|dl| dl.hit_test(pt.x - rect.x, pt.y - rect.y));
        let cursor = match hit {
            Some("guide:header") => CursorIcon::Grab,
            Some("guide:search:input") => CursorIcon::Text,
            Some(id)
                if id == "guide:close"
                    || id == "guide:nav:back"
                    || id == "guide:search:clear"
                    || id == "guide:prev_section"
                    || id == "guide:next_section"
                    || id.starts_with("guide:link:")
                    || id.starts_with("guide:tab:")
                    || id.starts_with("guide:jump:") =>
            {
                CursorIcon::Pointer
            }
            _ => CursorIcon::Default,
        };
        (true, cursor, false)
    }

    /// Handle mouse button release; returns `true` when the viewer consumed the release.
    pub fn handle_mouse_release(&mut self, button: MouseButton) -> bool {
        let mut consumed = false;
        if let Some(pos) = self.captured_buttons.iter().position(|&b| b == button) {
            self.captured_buttons.swap_remove(pos);
            consumed = true;
        }
        if button == MouseButton::Left && self.drag_offset.take().is_some() {
            consumed = true;
        }
        if !self.is_open() && self.captured_buttons.is_empty() {
            self.drag_offset = None;
        }
        consumed
    }

    /// Handle scroll wheel or trackpad inside the File Viewer window (independent left TOC rail
    /// when overflowing, otherwise document body).
    pub fn handle_scroll(
        &mut self,
        pt: Vec2,
        viewport: (f32, f32),
        wheel: VerticalWheel,
        now: Instant,
        theme: &ThemeTokens,
    ) -> (bool, bool) {
        if !self.is_open() {
            return (false, false);
        }
        let rect = self.rect(viewport);
        if !rect.contains(pt) {
            return (false, false);
        }
        let (_, _, metrics) = self.sync_scroll_bounds(viewport, theme);
        let local_x = pt.x - rect.x;
        let local_y = pt.y - rect.y;
        let sb = metrics.sidebar_viewport;
        let in_scrollable_sidebar = metrics.sidebar_max_scroll_px > 0.5
            && sb[2] > 0.0
            && sb[3] > 0.0
            && local_x >= sb[0]
            && local_x <= sb[0] + sb[2]
            && local_y >= sb[1]
            && local_y <= sb[1] + sb[3];
        let Some(doc) = self.current.as_mut() else {
            return (true, false);
        };
        let moved = if in_scrollable_sidebar {
            wheel.apply(&mut doc.sidebar_scroll, now)
        } else {
            wheel.apply(&mut doc.scroll, now)
        };
        (true, moved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glyph_ui::validate_draw_list;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "glyph-host-viewer-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn hit_center(rect: Rect2D, dl: &UiDrawList, id: &str) -> Vec2 {
        let hb = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == id)
            .unwrap_or_else(|| panic!("missing hit box {id}"));
        Vec2::new(
            rect.x + hb.rect[0] + hb.rect[2] * 0.5,
            rect.y + hb.rect[1] + hb.rect[3] * 0.5,
        )
    }

    #[test]
    fn viewer_opens_markdown_and_plain_text_centers_line_and_navigates_links_with_back_history() {
        let dir = unique_dir("nav");
        let md_path = dir.join("README.md");
        let rs_path = dir.join("lib.rs");
        fs::write(
            &md_path,
            "# Notes\n\nSee [Library](lib.rs:45) and [Site](https://example.org/docs).\n",
        )
        .expect("write md");
        let rs_src: String = (1..=80).map(|i| format!("let line_{i} = {i};\n")).collect();
        fs::write(&rs_path, rs_src).expect("write rs");

        let theme = ThemeTokens::dark();
        let vp = (1600.0, 1000.0);
        let mut viewer = FileViewerWindow::new();
        viewer
            .open_local_file(&md_path, None, false)
            .expect("open md");
        assert!(viewer.is_open());
        assert_eq!(viewer.active_mode_str(), Some("markdown"));
        assert!(!viewer.can_go_back());

        let (rect, dl) = viewer.build_draw_list(vp, &theme);
        validate_draw_list(&dl).expect("valid viewer markdown draw list");
        let link0 = hit_center(rect, &dl, "guide:link:0");
        let (consumed, outcome) = viewer.handle_mouse_press(link0, vp, MouseButton::Left, &theme);
        assert!(consumed);
        let ViewerOutcome::OpenLink {
            target: LinkKind::FileRef(fref),
            base_dir,
            ..
        } = outcome
        else {
            panic!("expected OpenLink FileRef, got {outcome:?}");
        };
        assert_eq!(fref.path, "lib.rs");
        assert_eq!(fref.line, Some(45));
        assert!(viewer.handle_mouse_release(MouseButton::Left));

        // Open linked file pushing README.md onto history stack.
        let next_path = base_dir.expect("base_dir").join(&fref.path);
        viewer
            .open_local_file(&next_path, fref.line, true)
            .expect("open lib.rs");
        assert_eq!(viewer.active_mode_str(), Some("plain_text"));
        assert_eq!(viewer.focus_line(), Some(45));
        assert!(viewer.can_go_back());

        let (rect2, dl2) = viewer.build_draw_list(vp, &theme);
        validate_draw_list(&dl2).expect("valid viewer plain_text draw list");
        // Verify scroll auto-centered around line 45 (not stuck at 0).
        let scroll_px = viewer.current.as_ref().expect("doc").scroll.offset_px();
        assert!(
            scroll_px > 200.0 && scroll_px < 900.0,
            "expected centered pixel scroll, got {scroll_px}"
        );

        // Click `< Back` button to return to README.md.
        let back_pt = hit_center(rect2, &dl2, "guide:nav:back");
        let (consumed, outcome) = viewer.handle_mouse_press(back_pt, vp, MouseButton::Left, &theme);
        assert!(consumed);
        assert_eq!(outcome, ViewerOutcome::Redraw);
        assert_eq!(viewer.active_mode_str(), Some("markdown"));
        assert!(!viewer.can_go_back());

        // Pending `:line` centering must defer until `build_draw_list` runs with the live
        // viewport & font_px (not prematurely consume using default 860x620 / 13px).
        let mut small_viewer = FileViewerWindow::new();
        small_viewer
            .open_local_file(&rs_path, Some(45), false)
            .expect("open lib.rs");
        assert_eq!(
            small_viewer
                .current
                .as_ref()
                .and_then(|d| d.pending_center_line),
            Some(45),
            "pending_center_line must stay deferred until live build_draw_list"
        );
        let mut big_font_theme = ThemeTokens::dark();
        big_font_theme.font_px = 16.0;
        let small_vp = (520.0, 380.0);
        let (_sr, sdl) = small_viewer.build_draw_list(small_vp, &big_font_theme);
        validate_draw_list(&sdl).expect("valid small-viewport draw list");
        assert_eq!(
            small_viewer
                .current
                .as_ref()
                .and_then(|d| d.pending_center_line),
            None
        );
        let eff_small = small_viewer.effective_font_px(big_font_theme.font_px);
        let line_h_small = glyph_ui::guide_line_height(eff_small);
        let scroll_small_px = small_viewer
            .current
            .as_ref()
            .expect("doc")
            .scroll
            .offset_px();
        let vp_small_h = small_viewer
            .current
            .as_ref()
            .expect("doc")
            .scroll
            .viewport_height();
        let line45_y = 44.0 * line_h_small;
        assert!(
            line45_y >= scroll_small_px && line45_y < scroll_small_px + vp_small_h,
            "line 45 (y={line45_y}) must be inside visible pixel window {scroll_small_px}..{}",
            scroll_small_px + vp_small_h
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn large_remote_confirm_triggers_on_enter_and_preserves_history_on_load() {
        let mut viewer = FileViewerWindow::new();
        let theme = ThemeTokens::dark();
        let vp = (1280.0, 800.0);
        viewer.open_loaded(
            LoadedViewerFile {
                path: PathBuf::from("/tmp/origin.md"),
                title: "Origin".into(),
                subtitle: "/tmp/origin.md".into(),
                mode: DocumentMode::Markdown,
                text: "# Origin\n".into(),
            },
            LinkOrigin::Local,
            None,
            false,
        );
        let confirm = LargeRemoteConfirm {
            host: "remote-a".into(),
            path: "/var/log/huge.txt".into(),
            line: Some(12),
            size: 5 * 1024 * 1024,
            push_history: true,
        };
        viewer.open_large_remote_confirm(confirm.clone(), 2 * 1024 * 1024, 8 * 1024 * 1024);
        assert!(viewer.can_go_back());
        let outcome = viewer.handle_key_event(
            Some(KeyCode::Enter),
            &Key::Named(NamedKey::Enter),
            None,
            Modifiers::default(),
            vp,
            &theme,
        );
        assert_eq!(outcome, ViewerOutcome::ConfirmLargeRemote(confirm));

        // Replacing the confirm prompt with the fetched document keeps `< Back` history intact.
        viewer.open_loaded(
            LoadedViewerFile {
                path: PathBuf::from("/var/log/huge.txt"),
                title: "huge.txt".into(),
                subtitle: "/var/log/huge.txt".into(),
                mode: DocumentMode::PlainText,
                text: "loaded\n".into(),
            },
            LinkOrigin::Remote {
                host: "remote-a".into(),
            },
            Some(12),
            false,
        );
        assert!(viewer.can_go_back());
        assert!(viewer.go_back());
        assert_eq!(viewer.active_path(), Some(Path::new("/tmp/origin.md")));
    }

    fn plain_file(name: &str, lines: usize) -> LoadedViewerFile {
        LoadedViewerFile {
            path: PathBuf::from(format!("/tmp/{name}")),
            title: name.into(),
            subtitle: format!("/tmp/{name}"),
            mode: DocumentMode::PlainText,
            text: (1..=lines)
                .map(|i| format!("{name} line {i}: some text that is long enough to wrap when the window is narrow\n"))
                .collect(),
        }
    }

    /// The layout the viewer keeps, as an address: the same one means nothing was laid out.
    fn kept(viewer: &FileViewerWindow) -> *const LaidOut {
        std::rc::Rc::as_ptr(viewer.laid_out.borrow().as_ref().expect("a kept layout"))
    }

    #[test]
    fn the_layout_is_kept_until_something_it_reads_changes() {
        let theme = ThemeTokens::dark();
        let vp = (1400.0, 900.0);
        let mut viewer = FileViewerWindow::new();
        viewer.open_loaded(plain_file("a.txt", 400), LinkOrigin::Local, None, false);
        let (_, first) = viewer.build_draw_list(vp, &theme);
        let layout = kept(&viewer);

        // Drawn again, and scrolled: the same layout, and what a viewer that lays out afresh
        // draws.
        let (_, again) = viewer.build_draw_list(vp, &theme);
        assert_eq!(again, first);
        assert_eq!(kept(&viewer), layout);
        viewer.current.as_mut().unwrap().scroll.set_offset_px(740.0);
        let (_, scrolled) = viewer.build_draw_list(vp, &theme);
        assert_eq!(
            kept(&viewer),
            layout,
            "a scroll laid the document out again"
        );
        assert_ne!(scrolled, first);
        let mut afresh = FileViewerWindow::new();
        afresh.open_loaded(plain_file("a.txt", 400), LinkOrigin::Local, None, false);
        let _ = afresh.build_draw_list(vp, &theme);
        afresh.current.as_mut().unwrap().scroll.set_offset_px(740.0);
        assert_eq!(afresh.build_draw_list(vp, &theme).1, scrolled);

        // Each of these changes what the layout reads, and the drawing follows it.
        let narrow = (700.0, 900.0);
        let (_, narrowed) = viewer.build_draw_list(narrow, &theme);
        assert_ne!(kept(&viewer), layout, "a narrower window kept the old wrap");
        assert_eq!(afresh.build_draw_list(narrow, &theme).1, narrowed);

        let layout = kept(&viewer);
        let _ = viewer.set_font_px_override(Some(24.0), theme.font_px);
        let _ = viewer.build_draw_list(narrow, &theme);
        assert_ne!(kept(&viewer), layout, "a new font size kept the old wrap");

        let layout = kept(&viewer);
        viewer.search_query = "line 399".into();
        let (_, searched) = viewer.build_draw_list(narrow, &theme);
        assert_ne!(kept(&viewer), layout, "a search kept the unfiltered lines");
        assert!(searched
            .texts
            .iter()
            .chain(searched.clips.iter().flat_map(|c| c.texts.iter()))
            .any(|t| t.text.contains("line 399")));
        assert!(!searched
            .texts
            .iter()
            .chain(searched.clips.iter().flat_map(|c| c.texts.iter()))
            .any(|t| t.text.contains("line 12:")));

        // Another document, then back: each is laid out as itself.
        let layout = kept(&viewer);
        viewer.search_query.clear();
        viewer.open_loaded(plain_file("b.txt", 50), LinkOrigin::Local, None, true);
        let (_, other) = viewer.build_draw_list(narrow, &theme);
        assert_ne!(kept(&viewer), layout);
        assert!(other
            .texts
            .iter()
            .chain(other.clips.iter().flat_map(|c| c.texts.iter()))
            .any(|t| t.text.contains("b.txt line 1:")));
        assert!(!other
            .texts
            .iter()
            .chain(other.clips.iter().flat_map(|c| c.texts.iter()))
            .any(|t| t.text.contains("a.txt line")));
    }

    #[test]
    fn viewer_zoom_scaling_reanchors_scroll_and_respects_default_scale() {
        let theme = ThemeTokens::dark();
        let vp = (1400.0, 900.0);
        let mut viewer = FileViewerWindow::new();
        let source: String = (1..=120)
            .map(|i| format!("let line_{i} = \"sample source content for wrapping\";\n"))
            .collect();
        viewer.open_loaded(
            LoadedViewerFile {
                path: PathBuf::from("/tmp/sample.rs"),
                title: "sample.rs".into(),
                subtitle: "/tmp/sample.rs".into(),
                mode: DocumentMode::PlainText,
                text: source,
            },
            LinkOrigin::Local,
            Some(60),
            false,
        );
        let _ = viewer.build_draw_list(vp, &theme);
        assert_eq!(viewer.effective_font_px(theme.font_px), 13.0);
        let scroll_at_13 = viewer.current.as_ref().expect("doc").scroll.offset_px();
        assert!(
            scroll_at_13 > 0.0,
            "focus_line=60 must scroll into document"
        );

        // Scale across 10px, 13px, 24px, 36px: zero panic, draw lists emit scaled text, and
        // scroll stays anchored near source line 60.
        for px in [10.0_f32, 13.0, 24.0, 36.0] {
            let _ = viewer.set_font_px_override(Some(px), theme.font_px);
            assert_eq!(viewer.effective_font_px(theme.font_px), px);
            let (_rect, dl) = viewer.build_draw_list(vp, &theme);
            let (_, _, code_px) = glyph_ui::content_font_sizes(px);
            assert!(
                dl.texts
                    .iter()
                    .chain(dl.clips.iter().flat_map(|c| c.texts.iter()))
                    .any(|t| (t.font_px - code_px).abs() < 0.05),
                "viewer source lines must render at {code_px}px for base {px}px"
            );
            assert!(
                viewer.current.as_ref().expect("doc").scroll.offset_px() > 0.0,
                "scroll must stay re-anchored in document at {px}px"
            );
        }

        // Changing default_text_scale does NOT overwrite an explicit per-pane override.
        viewer.set_default_text_scale(1.5);
        assert_eq!(viewer.effective_font_px(theme.font_px), 36.0);
        // Reset clears override back to theme.font_px * default_text_scale (13 * 1.5 = 19.5).
        let (changed, reset_px) = viewer.reset_font_size(theme.font_px);
        assert!(changed);
        assert_eq!(viewer.font_px_override(), None);
        assert!((reset_px - 19.5).abs() < 0.01);
        let (_rect, dl) = viewer.build_draw_list(vp, &theme);
        assert!(!dl.texts.is_empty());
    }

    #[test]
    fn viewer_smooth_wheel_trackpad_and_back_history_preserve_per_doc_scroll() {
        let theme = ThemeTokens::dark();
        let vp = (1400.0, 900.0);
        let mut viewer = FileViewerWindow::new();
        viewer.open_loaded(plain_file("first.rs", 200), LinkOrigin::Local, None, false);
        let (rect, dl) = viewer.build_draw_list(vp, &theme);
        let body_pt = hit_center(rect, &dl, "guide:body");
        let now = Instant::now();

        let (c, r) = viewer.handle_scroll(body_pt, vp, VerticalWheel::Lines(2.0), now, &theme);
        assert!(c && r);
        for _ in 0..40 {
            let (_, anim) = viewer.step_scroll(1.0 / 120.0);
            if !anim {
                break;
            }
        }
        let settled = viewer.current.as_ref().expect("doc").scroll.offset_px();
        assert!((settled - 120.0).abs() < 0.5);

        let (c2, r2) = viewer.handle_scroll(body_pt, vp, VerticalWheel::Pixels(23.5), now, &theme);
        assert!(c2 && r2);
        let after_trackpad = viewer.current.as_ref().expect("doc").scroll.offset_px();
        assert!((after_trackpad - 143.5).abs() < 0.5);

        // Trigger a discrete wheel scroll WITHOUT settling, push a second doc onto history,
        // then go `< Back`: first doc must land settled at its destination with no stale glide!
        let (c3, r3) = viewer.handle_scroll(
            body_pt,
            vp,
            VerticalWheel::Lines(1.0),
            now + std::time::Duration::from_secs(1),
            &theme,
        );
        assert!(c3 && r3);
        let expected_target = viewer.current.as_ref().expect("doc").scroll.target_px();
        assert!(viewer.current.as_ref().expect("doc").scroll.is_animating());

        viewer.open_loaded(plain_file("second.rs", 120), LinkOrigin::Local, None, true);
        let (rect2, dl2) = viewer.build_draw_list(vp, &theme);
        assert_eq!(
            viewer.current.as_ref().expect("doc").scroll.offset_px(),
            0.0
        );

        // Focusing search then clicking non-link body space must blur search immediately.
        let search_pt = hit_center(rect2, &dl2, "guide:search:input");
        let _ = viewer.handle_mouse_press(search_pt, vp, MouseButton::Left, &theme);
        let _ = viewer.handle_mouse_release(MouseButton::Left);
        assert!(viewer.is_search_focused());
        let body_hb = dl2
            .hit_boxes
            .iter()
            .find(|h| h.id == "guide:body")
            .expect("guide:body");
        let blank_body_pt = Vec2::new(
            rect2.x + body_hb.rect[0] + body_hb.rect[2] - 24.0,
            rect2.y + body_hb.rect[1] + body_hb.rect[3] - 12.0,
        );
        let (consumed_body, body_outcome) =
            viewer.handle_mouse_press(blank_body_pt, vp, MouseButton::Left, &theme);
        assert!(consumed_body && body_outcome == ViewerOutcome::Redraw);
        assert!(!viewer.is_search_focused());
        let _ = viewer.handle_mouse_release(MouseButton::Left);

        assert!(viewer.go_back());
        let restored = viewer.current.as_ref().expect("doc");
        assert!(
            !restored.scroll.is_animating(),
            "in-flight scroll animation must settle before history archive"
        );
        assert!((restored.scroll.offset_px() - expected_target).abs() < 0.5);
    }
}
