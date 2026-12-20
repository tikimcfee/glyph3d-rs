//! Pure, headless-testable state machine for the native floating Stage User Guide window.
//!
//! Embeds `docs/stage-guide.md` directly at compile time via [`STAGE_GUIDE_MARKDOWN`], renders
//! through `glyph_ui::build_guide`, supports left-pane section navigation, cross-section search,
//! keyboard/wheel scrolling, draggable header positioning, and clean pointer capture.

pub mod docs;

use glam::Vec2;
use glyph_port::{Modifiers, MouseButton};
use glyph_ui::{
    build_guide, guide_content_width_px, guide_link_at, guide_visible_lines_for,
    layout_guide_section_with_aspect, parse_guide_link_hit, parse_guide_markdown, slugify_heading,
    GuideDisplayLine, GuideLineKind, GuideModel, GuideSection, GuideTabItem, LinkKind, ThemeTokens,
    UiDrawList, CONTENT_MAX_FONT_PX, CONTENT_MIN_FONT_PX, GUIDE_DEFAULT_SIZE,
};
use glyph_wm::Rect2D;
use winit::keyboard::{Key, KeyCode, NamedKey};
use winit::window::CursorIcon;

/// Compiled-in Stage User Guide Markdown (`docs/stage-guide.md`).
pub const STAGE_GUIDE_MARKDOWN: &str = include_str!("../../../../docs/stage-guide.md");

const MAX_SEARCH_QUERY_CHARS: usize = 64;
const WHEEL_SCROLL_LINES: usize = 3;

/// Host action requested by [`GuideWindow`] after handling an input event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuideOutcome {
    /// Event was ignored (no redraw needed).
    Ignored,
    /// Visual state inside Guide changed (redraw needed).
    Redraw,
    /// Guide window closed cleanly.
    Closed,
    /// User clicked a hyperlink or file reference inside the Guide document.
    OpenLink { target: LinkKind, raw: String },
}

/// Pure state machine for the native floating Stage User Guide window.
#[derive(Clone, Debug)]
pub struct GuideWindow {
    open: bool,
    sections: Vec<GuideSection>,
    active_section: usize,
    origin: Option<Vec2>,
    drag_offset: Option<Vec2>,
    captured_buttons: Vec<MouseButton>,
    scroll_offset: usize,
    search_query: String,
    search_focused: bool,
    last_draw: Option<UiDrawList>,
    last_viewport: (f32, f32),
    last_font_px: f32,
    default_text_scale: f32,
    content_font_override: Option<f32>,
    char_aspect: f32,
}

impl Default for GuideWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl GuideWindow {
    /// Create a closed Guide window preloaded from the compiled-in `docs/stage-guide.md`.
    #[must_use]
    pub fn new() -> Self {
        Self::from_markdown(STAGE_GUIDE_MARKDOWN)
    }

    /// Create a closed Guide window parsed from arbitrary Markdown (deterministic for tests).
    #[must_use]
    pub fn from_markdown(markdown: &str) -> Self {
        Self {
            open: false,
            sections: parse_guide_markdown(markdown),
            active_section: 0,
            origin: None,
            drag_offset: None,
            captured_buttons: Vec::new(),
            scroll_offset: 0,
            search_query: String::new(),
            search_focused: false,
            last_draw: None,
            last_viewport: GUIDE_DEFAULT_SIZE,
            last_font_px: ThemeTokens::dark().font_px,
            default_text_scale: crate::live_config::DEFAULT_VIEWER_TEXT_SCALE,
            content_font_override: None,
            char_aspect: glyph_ui::guide::DEFAULT_CHAR_ASPECT,
        }
    }

    /// Update the live monospace character aspect ratio (`StageFont::aspect`) so inline link
    /// underlines and `"guide:link:<idx>"` hit-boxes align sub-pixel-exact with rendered text.
    pub fn set_char_aspect(&mut self, aspect: f32) {
        if aspect.is_finite() && aspect > 0.1 && aspect <= 2.0 {
            self.char_aspect = aspect;
        }
    }

    /// Update the configured default viewer/guide content scale multiplier (`viewer.text_scale`).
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

    /// Set (or clear with `None`) the Guide window's per-pane font-size override, re-anchoring
    /// scroll position proportionally. Setting an override equal to the current default clears it
    /// back to `None` so Settings `viewer.text_scale` continues scaling this pane.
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
        let old_total = self
            .build_model(self.last_viewport, theme_font_px)
            .lines
            .len();
        let old_scroll = self.scroll_offset;
        self.content_font_override = normalized;
        let new_eff = self.effective_font_px(theme_font_px);
        if (new_eff - old_eff).abs() > 1e-3 {
            let win_size = self.window_size(self.last_viewport);
            let new_total = self
                .build_model(self.last_viewport, theme_font_px)
                .lines
                .len();
            let new_visible = guide_visible_lines_for(win_size, new_eff).max(1);
            let new_max = new_total.saturating_sub(new_visible);
            self.scroll_offset = if old_total > 0 {
                let frac = (old_scroll as f32 / old_total as f32).clamp(0.0, 1.0);
                ((frac * new_total as f32).round() as usize).min(new_max)
            } else {
                0
            };
            self.last_draw = None;
            return true;
        }
        if override_changed {
            self.last_draw = None;
        }
        override_changed
    }

    /// Step the Guide window's content font size by `delta_px` (e.g. `+2.0` / `-2.0`).
    pub fn step_font_size(&mut self, delta_px: f32, theme_font_px: f32) -> (bool, f32) {
        let cur = self.effective_font_px(theme_font_px);
        let next = (cur + delta_px)
            .clamp(CONTENT_MIN_FONT_PX, CONTENT_MAX_FONT_PX)
            .round();
        let changed = self.set_font_px_override(Some(next), theme_font_px);
        (changed, self.effective_font_px(theme_font_px))
    }

    /// Reset the Guide window's content font size back to the Settings default.
    pub fn reset_font_size(&mut self, theme_font_px: f32) -> (bool, f32) {
        let changed = self.set_font_px_override(None, theme_font_px);
        (changed, self.effective_font_px(theme_font_px))
    }

    /// Whether the floating Guide window is currently visible.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open
    }

    /// Whether a floating header drag is currently active.
    #[must_use]
    pub const fn is_dragging(&self) -> bool {
        self.open && self.drag_offset.is_some()
    }

    /// Whether Guide currently holds an active pointer button capture or header drag.
    #[must_use]
    pub fn has_pointer_capture(&self) -> bool {
        !self.captured_buttons.is_empty() || self.drag_offset.is_some()
    }

    /// Whether the search input box currently has active text focus.
    #[must_use]
    pub const fn is_search_focused(&self) -> bool {
        self.open && self.search_focused
    }

    /// Stable slug ID of the active top-level section.
    #[must_use]
    pub fn active_section_id(&self) -> Option<&str> {
        self.sections
            .get(self.active_section)
            .map(|s| s.id.as_str())
    }

    /// Ordered list of available section slug IDs.
    #[must_use]
    pub fn section_ids(&self) -> Vec<&str> {
        self.sections.iter().map(|s| s.id.as_str()).collect()
    }

    /// Open the Guide window at its current section and clamped position.
    pub fn open(&mut self) {
        self.open = true;
        self.search_focused = false;
    }

    /// Open the Guide window jumped directly to a section matched by slug, title, or keyword.
    pub fn open_section(&mut self, query: &str) -> Result<String, String> {
        let Some(idx) = self.find_section_index(query) else {
            let available = self.section_ids().join(", ");
            return Err(format!(
                "unknown guide section '{query}' (available: {available})"
            ));
        };
        self.open = true;
        self.active_section = idx;
        self.scroll_offset = 0;
        self.search_query.clear();
        self.search_focused = false;
        self.last_draw = None;
        Ok(self.sections[idx].id.clone())
    }

    /// Open or close the Guide window (optionally jumping to `section`), ready for `ControlPort`.
    pub fn set_open(
        &mut self,
        open: bool,
        section: Option<&str>,
    ) -> Result<Option<String>, String> {
        if !open {
            self.close();
            return Ok(None);
        }
        match section.map(str::trim).filter(|s| !s.is_empty()) {
            Some(sec) => self.open_section(sec).map(Some),
            None => {
                self.open();
                Ok(self.active_section_id().map(str::to_owned))
            }
        }
    }

    /// Close the Guide window and clear transient drag, pointer capture, and search state.
    pub fn close(&mut self) {
        self.open = false;
        self.drag_offset = None;
        self.captured_buttons.clear();
        self.search_query.clear();
        self.search_focused = false;
        self.scroll_offset = 0;
        self.last_draw = None;
    }

    /// Close via pointer click on the `×` button, keeping the left button latched until release
    /// so no orphan button-up leaks to windows underneath.
    fn close_from_pointer(&mut self) {
        self.open = false;
        self.drag_offset = None;
        if !self.captured_buttons.contains(&MouseButton::Left) {
            self.captured_buttons.push(MouseButton::Left);
        }
        self.search_query.clear();
        self.search_focused = false;
        self.scroll_offset = 0;
        self.last_draw = None;
    }

    /// Toggle visibility of the Guide window.
    pub fn toggle(&mut self) {
        if self.open {
            self.close();
        } else {
            self.open();
        }
    }

    /// Clear transient drag, pointer capture, and search focus on OS blur or palette open.
    /// Returns `true` when visible state changed.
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

    fn find_section_index(&self, raw: &str) -> Option<usize> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        let slug = slugify_heading(trimmed);
        // 1. Exact ID or title match.
        if let Some(i) = self
            .sections
            .iter()
            .position(|s| s.id == lower || s.id == slug || s.title.to_ascii_lowercase() == lower)
        {
            return Some(i);
        }
        // 2. Common short aliases and prefix/substring match.
        let alias = match lower.as_str() {
            "keybinds" | "keys" | "shortcuts" => "keybindings",
            "flags" => "cli-flags",
            "config" => "settings-reference",
            "ctl" => "stagectl",
            other => other,
        };
        if let Some(i) = self.sections.iter().position(|s| {
            s.id.starts_with(alias) || s.title.to_ascii_lowercase().starts_with(alias)
        }) {
            return Some(i);
        }
        self.sections
            .iter()
            .position(|s| s.id.contains(alias) || s.title.to_ascii_lowercase().contains(alias))
    }

    /// Current floating window rectangle clamped inside `viewport`.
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

    /// Whether a key press while Guide is open should be routed to Guide (and swallowed so its
    /// release/repeats never leak into the focused terminal or Wayland window).
    #[must_use]
    pub fn handles_key(
        &self,
        code: Option<KeyCode>,
        logical: &Key,
        text: Option<&str>,
        mods: Modifiers,
    ) -> bool {
        if !self.open {
            return false;
        }
        if mods.ctrl && !mods.alt && !mods.super_key {
            return matches!(code, Some(KeyCode::KeyF | KeyCode::KeyU));
        }
        if mods.ctrl || mods.alt || mods.super_key {
            return false;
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
        if let Some(t) = crate::input::typed_text(logical, text) {
            if t == "/" {
                return true;
            }
            if self.search_focused {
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

    /// Handle one keyboard press while Guide is open.
    pub fn handle_key_event(
        &mut self,
        code: Option<KeyCode>,
        logical: &Key,
        text: Option<&str>,
        mods: Modifiers,
        viewport: (f32, f32),
        theme: &ThemeTokens,
    ) -> GuideOutcome {
        if !self.open {
            return GuideOutcome::Ignored;
        }
        self.last_viewport = viewport;
        self.last_font_px = theme.font_px;

        // Bare Escape: clear search query first, then unfocus/close Guide.
        if (code == Some(KeyCode::Escape) || matches!(logical, Key::Named(NamedKey::Escape)))
            && !mods.ctrl
            && !mods.alt
            && !mods.shift
            && !mods.super_key
        {
            if !self.search_query.is_empty() {
                self.search_query.clear();
                self.scroll_offset = 0;
                self.search_focused = false;
                return GuideOutcome::Redraw;
            }
            self.close();
            return GuideOutcome::Closed;
        }

        // Ctrl+F focuses search; Ctrl+U clears search.
        if mods.ctrl && !mods.alt && !mods.super_key {
            if code == Some(KeyCode::KeyF) {
                self.search_focused = true;
                return GuideOutcome::Redraw;
            }
            if code == Some(KeyCode::KeyU) {
                self.search_focused = true;
                if !self.search_query.is_empty() {
                    self.search_query.clear();
                    self.scroll_offset = 0;
                }
                return GuideOutcome::Redraw;
            }
            return GuideOutcome::Ignored;
        }
        if mods.ctrl || mods.alt || mods.super_key {
            return GuideOutcome::Ignored;
        }

        // Tab / Shift+Tab switches sections cleanly.
        if code == Some(KeyCode::Tab) || matches!(logical, Key::Named(NamedKey::Tab)) {
            if self.sections.is_empty() {
                return GuideOutcome::Ignored;
            }
            if mods.shift {
                self.step_section(-1);
            } else {
                self.step_section(1);
            }
            return GuideOutcome::Redraw;
        }

        // Scroll navigation keys.
        let win_size = self.window_size(viewport);
        let eff_px = self.effective_font_px(theme.font_px);
        let visible = guide_visible_lines_for(win_size, eff_px).max(1);
        let page = visible.saturating_sub(2).max(1);
        let max_s = self.max_scroll_for(viewport, theme.font_px);
        let prev_scroll = self.scroll_offset;

        if code == Some(KeyCode::ArrowUp) || matches!(logical, Key::Named(NamedKey::ArrowUp)) {
            self.scroll_offset = self.scroll_offset.saturating_sub(1);
            return if self.scroll_offset != prev_scroll {
                GuideOutcome::Redraw
            } else {
                GuideOutcome::Ignored
            };
        }
        if code == Some(KeyCode::ArrowDown) || matches!(logical, Key::Named(NamedKey::ArrowDown)) {
            self.scroll_offset = (self.scroll_offset + 1).min(max_s);
            return if self.scroll_offset != prev_scroll {
                GuideOutcome::Redraw
            } else {
                GuideOutcome::Ignored
            };
        }
        if code == Some(KeyCode::PageUp) || matches!(logical, Key::Named(NamedKey::PageUp)) {
            self.scroll_offset = self.scroll_offset.saturating_sub(page);
            return if self.scroll_offset != prev_scroll {
                GuideOutcome::Redraw
            } else {
                GuideOutcome::Ignored
            };
        }
        if code == Some(KeyCode::PageDown) || matches!(logical, Key::Named(NamedKey::PageDown)) {
            self.scroll_offset = (self.scroll_offset + page).min(max_s);
            return if self.scroll_offset != prev_scroll {
                GuideOutcome::Redraw
            } else {
                GuideOutcome::Ignored
            };
        }
        if code == Some(KeyCode::Home) || matches!(logical, Key::Named(NamedKey::Home)) {
            self.scroll_offset = 0;
            return if self.scroll_offset != prev_scroll {
                GuideOutcome::Redraw
            } else {
                GuideOutcome::Ignored
            };
        }
        if code == Some(KeyCode::End) || matches!(logical, Key::Named(NamedKey::End)) {
            self.scroll_offset = max_s;
            return if self.scroll_offset != prev_scroll {
                GuideOutcome::Redraw
            } else {
                GuideOutcome::Ignored
            };
        }

        // Search input controls.
        if self.search_focused
            && (matches!(code, Some(KeyCode::Enter | KeyCode::NumpadEnter))
                || matches!(logical, Key::Named(NamedKey::Enter)))
        {
            self.search_focused = false;
            return GuideOutcome::Redraw;
        }
        if self.search_focused
            && (code == Some(KeyCode::Backspace)
                || matches!(logical, Key::Named(NamedKey::Backspace)))
        {
            if self.search_query.pop().is_some() {
                self.scroll_offset = 0;
                return GuideOutcome::Redraw;
            }
            return GuideOutcome::Ignored;
        }
        if let Some(t) = crate::input::typed_text(logical, text) {
            if t == "/" && !self.search_focused {
                self.search_focused = true;
                return GuideOutcome::Redraw;
            }
            if self.search_focused {
                return self.append_search_text(&t);
            }
        }

        GuideOutcome::Ignored
    }

    /// Current search query text (for Copy/Cut when search is focused).
    #[must_use]
    pub fn search_query(&self) -> &str {
        &self.search_query
    }

    /// Clear the active search query (for Cut / `Cmd+Backspace`).
    pub fn clear_search_query(&mut self) -> GuideOutcome {
        if !self.is_search_focused() || self.search_query.is_empty() {
            return GuideOutcome::Ignored;
        }
        self.search_query.clear();
        self.scroll_offset = 0;
        GuideOutcome::Redraw
    }

    /// Append committed IME text into the search box when search is focused.
    pub fn handle_text(&mut self, text: &str) -> GuideOutcome {
        if !self.open || !self.search_focused {
            return GuideOutcome::Ignored;
        }
        self.append_search_text(text)
    }

    fn append_search_text(&mut self, text: &str) -> GuideOutcome {
        let mut added = false;
        let mut char_count = self.search_query.chars().count();
        for ch in text.chars() {
            if ch.is_control() || char_count >= MAX_SEARCH_QUERY_CHARS {
                continue;
            }
            self.search_query.push(ch);
            char_count += 1;
            added = true;
        }
        if added {
            self.search_focused = true;
            self.scroll_offset = 0;
            GuideOutcome::Redraw
        } else {
            GuideOutcome::Ignored
        }
    }

    fn step_section(&mut self, delta: isize) {
        if self.sections.is_empty() {
            return;
        }
        let next = if delta < 0 {
            self.active_section.saturating_sub(delta.unsigned_abs())
        } else {
            (self.active_section + delta as usize).min(self.sections.len() - 1)
        };
        if next != self.active_section || !self.search_query.is_empty() {
            self.active_section = next;
            self.search_query.clear();
            self.search_focused = false;
            self.scroll_offset = 0;
        }
    }

    fn window_size(&self, viewport: (f32, f32)) -> (f32, f32) {
        let r = self.rect(viewport);
        (r.width, r.height)
    }

    fn build_model(&self, viewport: (f32, f32), font_px: f32) -> GuideModel {
        let eff_px = self.effective_font_px(font_px);
        let win_size = self.window_size(viewport);
        let content_w = guide_content_width_px(win_size);
        let query = self.search_query.trim();

        if query.is_empty() {
            let active = self.sections.get(self.active_section);
            let lines = active
                .map(|s| layout_guide_section_with_aspect(s, content_w, eff_px, self.char_aspect))
                .unwrap_or_default();
            let tabs = self
                .sections
                .iter()
                .enumerate()
                .map(|(i, s)| GuideTabItem {
                    id: s.id.clone(),
                    title: s.title.clone(),
                    active: i == self.active_section,
                    match_count: None,
                })
                .collect();
            let visible = guide_visible_lines_for(win_size, eff_px).max(1);
            let scroll_offset = self.scroll_offset.min(lines.len().saturating_sub(visible));
            return GuideModel {
                char_aspect: self.char_aspect,
                content_font_px: Some(eff_px),
                tabs,
                active_title: active.map_or_else(|| "Guide".to_owned(), |s| s.title.clone()),
                active_index: self.active_section,
                section_count: self.sections.len(),
                search_query: self.search_query.clone(),
                search_focused: self.search_focused,
                search_match_count: 0,
                lines,
                scroll_offset,
                ..GuideModel::default()
            };
        }

        let tokens: Vec<String> = query
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .collect();
        let mut lines: Vec<GuideDisplayLine> = Vec::new();
        let mut tabs: Vec<GuideTabItem> = Vec::with_capacity(self.sections.len());
        let mut total_matches = 0usize;

        for (idx, sec) in self.sections.iter().enumerate() {
            let sec_lines =
                layout_guide_section_with_aspect(sec, content_w, eff_px, self.char_aspect);
            let matched: Vec<GuideDisplayLine> = sec_lines
                .into_iter()
                .filter(|line| {
                    if matches!(line.kind, GuideLineKind::Blank | GuideLineKind::Rule)
                        || line.text.is_empty()
                    {
                        return false;
                    }
                    let hay = format!("{} {}", sec.title, line.text).to_ascii_lowercase();
                    tokens.iter().all(|tok| hay.contains(tok.as_str()))
                })
                .collect();
            let count = matched.len();
            total_matches += count;
            tabs.push(GuideTabItem {
                id: sec.id.clone(),
                title: sec.title.clone(),
                active: idx == self.active_section,
                match_count: Some(count),
            });
            if count > 0 {
                if !lines.is_empty() {
                    lines.push(GuideDisplayLine::new(GuideLineKind::Blank, String::new()));
                }
                lines.push(GuideDisplayLine::new(
                    GuideLineKind::SearchSectionHeader {
                        section_id: sec.id.clone(),
                    },
                    format!("{} ({count}) — click to open section", sec.title),
                ));
                lines.extend(matched);
            }
        }

        if lines.is_empty() {
            lines.push(GuideDisplayLine::new(
                GuideLineKind::EmptyNotice,
                format!("No matches for \"{query}\". Press Esc or Ctrl+U to clear search."),
            ));
        }

        let visible = guide_visible_lines_for(win_size, eff_px).max(1);
        let scroll_offset = self.scroll_offset.min(lines.len().saturating_sub(visible));
        GuideModel {
            char_aspect: self.char_aspect,
            content_font_px: Some(eff_px),
            tabs,
            active_title: self
                .sections
                .get(self.active_section)
                .map_or_else(|| "Guide".to_owned(), |s| s.title.clone()),
            active_index: self.active_section,
            section_count: self.sections.len(),
            search_query: self.search_query.clone(),
            search_focused: self.search_focused,
            search_match_count: total_matches,
            lines,
            scroll_offset,
            ..GuideModel::default()
        }
    }

    fn max_scroll_for(&self, viewport: (f32, f32), font_px: f32) -> usize {
        let eff_px = self.effective_font_px(font_px);
        let model = self.build_model(viewport, font_px);
        let visible = guide_visible_lines_for(self.window_size(viewport), eff_px).max(1);
        model.lines.len().saturating_sub(visible)
    }

    /// Build the floating Guide window draw list and cache it for hit-testing.
    pub fn build_draw_list(
        &mut self,
        viewport: (f32, f32),
        theme: &ThemeTokens,
    ) -> (Rect2D, UiDrawList) {
        self.last_viewport = viewport;
        self.last_font_px = theme.font_px;
        let rect = self.rect(viewport);
        let model = self.build_model(viewport, theme.font_px);
        self.scroll_offset = model.scroll_offset;
        let dl = build_guide(&model, (rect.width, rect.height), theme);
        self.last_draw = Some(dl.clone());
        (rect, dl)
    }

    /// Handle a mouse button press at output-local `pt`.
    /// Returns `(consumed, outcome)`.
    pub fn handle_mouse_press(
        &mut self,
        pt: Vec2,
        viewport: (f32, f32),
        button: MouseButton,
        theme: &ThemeTokens,
    ) -> (bool, GuideOutcome) {
        if !self.open {
            return (false, GuideOutcome::Ignored);
        }
        let rect = self.rect(viewport);
        if !rect.contains(pt) {
            if self.search_focused {
                self.search_focused = false;
                return (false, GuideOutcome::Redraw);
            }
            return (false, GuideOutcome::Ignored);
        }

        if !self.captured_buttons.contains(&button) {
            self.captured_buttons.push(button);
        }
        if button != MouseButton::Left {
            return (true, GuideOutcome::Ignored);
        }

        if self.last_draw.is_none() {
            let _ = self.build_draw_list(viewport, theme);
        }
        let hit = self
            .last_draw
            .as_ref()
            .and_then(|dl| dl.hit_test(pt.x - rect.x, pt.y - rect.y).map(str::to_owned));
        let Some(hit_id) = hit else {
            if self.search_focused {
                self.search_focused = false;
                return (true, GuideOutcome::Redraw);
            }
            return (true, GuideOutcome::Ignored);
        };

        let outcome = match hit_id.as_str() {
            "guide:close" => {
                self.close_from_pointer();
                GuideOutcome::Closed
            }
            "guide:header" => {
                self.drag_offset = Some(pt - Vec2::new(rect.x, rect.y));
                self.search_focused = false;
                GuideOutcome::Redraw
            }
            "guide:search:input" => {
                self.search_focused = true;
                GuideOutcome::Redraw
            }
            "guide:search:clear" => {
                self.search_query.clear();
                self.scroll_offset = 0;
                self.search_focused = true;
                GuideOutcome::Redraw
            }
            "guide:scroll_up" => {
                let prev = self.scroll_offset;
                self.scroll_offset = self.scroll_offset.saturating_sub(WHEEL_SCROLL_LINES);
                if self.scroll_offset != prev {
                    GuideOutcome::Redraw
                } else {
                    GuideOutcome::Ignored
                }
            }
            "guide:scroll_down" => {
                let prev = self.scroll_offset;
                let max_s = self.max_scroll_for(viewport, theme.font_px);
                self.scroll_offset = (self.scroll_offset + WHEEL_SCROLL_LINES).min(max_s);
                if self.scroll_offset != prev {
                    GuideOutcome::Redraw
                } else {
                    GuideOutcome::Ignored
                }
            }
            "guide:prev_section" => {
                let prev = self.active_section;
                let had_q = !self.search_query.is_empty();
                self.step_section(-1);
                if self.active_section != prev || had_q {
                    GuideOutcome::Redraw
                } else {
                    GuideOutcome::Ignored
                }
            }
            "guide:next_section" => {
                let prev = self.active_section;
                let had_q = !self.search_query.is_empty();
                self.step_section(1);
                if self.active_section != prev || had_q {
                    GuideOutcome::Redraw
                } else {
                    GuideOutcome::Ignored
                }
            }
            other => {
                if let Some(link_idx) = parse_guide_link_hit(other) {
                    let win_size = self.window_size(viewport);
                    let model = self.build_model(viewport, theme.font_px);
                    if let Some(span) = guide_link_at(&model, win_size, link_idx) {
                        GuideOutcome::OpenLink {
                            target: span.target,
                            raw: span.raw,
                        }
                    } else {
                        GuideOutcome::Ignored
                    }
                } else if let Some(sec_id) = other
                    .strip_prefix("guide:tab:")
                    .or_else(|| other.strip_prefix("guide:jump:"))
                {
                    if let Some(idx) = self.sections.iter().position(|s| s.id == sec_id) {
                        self.active_section = idx;
                        self.search_query.clear();
                        self.search_focused = false;
                        self.scroll_offset = 0;
                        GuideOutcome::Redraw
                    } else {
                        GuideOutcome::Ignored
                    }
                } else {
                    GuideOutcome::Ignored
                }
            }
        };
        (true, outcome)
    }

    /// Handle cursor motion while Guide is open.
    /// Returns `(consumed, cursor_icon, needs_redraw)`.
    pub fn handle_mouse_move(
        &mut self,
        pt: Vec2,
        viewport: (f32, f32),
    ) -> (bool, CursorIcon, bool) {
        if !self.open {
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
                    || id == "guide:scroll_up"
                    || id == "guide:scroll_down"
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

    /// Handle mouse button release; returns `true` when Guide consumed the release.
    pub fn handle_mouse_release(&mut self, button: MouseButton) -> bool {
        let mut consumed = false;
        if let Some(pos) = self.captured_buttons.iter().position(|&b| b == button) {
            self.captured_buttons.swap_remove(pos);
            consumed = true;
        }
        if button == MouseButton::Left && self.drag_offset.take().is_some() {
            consumed = true;
        }
        if !self.open && self.captured_buttons.is_empty() {
            self.drag_offset = None;
        }
        consumed
    }

    /// Handle scroll wheel inside the Guide window; returns `(consumed, needs_redraw)`.
    pub fn handle_scroll(
        &mut self,
        pt: Vec2,
        viewport: (f32, f32),
        dy: f32,
        theme: &ThemeTokens,
    ) -> (bool, bool) {
        if !self.open {
            return (false, false);
        }
        let rect = self.rect(viewport);
        if !rect.contains(pt) {
            return (false, false);
        }
        let max_s = self.max_scroll_for(viewport, theme.font_px);
        let prev = self.scroll_offset;
        if dy < 0.0 {
            self.scroll_offset = (self.scroll_offset + WHEEL_SCROLL_LINES).min(max_s);
        } else if dy > 0.0 {
            self.scroll_offset = self.scroll_offset.saturating_sub(WHEEL_SCROLL_LINES);
        }
        (true, self.scroll_offset != prev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vp() -> (f32, f32) {
        (1600.0, 1000.0)
    }

    fn hit_center(rect: Rect2D, dl: &UiDrawList, id: &str) -> Vec2 {
        let hb = dl
            .hit_boxes
            .iter()
            .rev()
            .find(|h| h.id == id)
            .unwrap_or_else(|| panic!("missing hit box '{id}'"));
        Vec2::new(
            rect.x + hb.rect[0] + hb.rect[2] * 0.5,
            rect.y + hb.rect[1] + hb.rect[3] * 0.5,
        )
    }

    #[test]
    fn compiled_stage_guide_loads_all_sections_and_supports_open_section_aliases() {
        let mut g = GuideWindow::new();
        assert!(!g.is_open());
        assert_eq!(g.section_ids().len(), 12);
        assert_eq!(g.active_section_id(), Some("overview-groups"));

        assert_eq!(g.open_section("keybinds").unwrap(), "keybindings-reference");
        assert!(g.is_open());
        assert_eq!(g.active_section_id(), Some("keybindings-reference"));

        assert_eq!(
            g.set_open(true, Some("stagectl")).unwrap().as_deref(),
            Some("stagectl-reference")
        );
        assert_eq!(g.set_open(false, None).unwrap(), None);
        assert!(!g.is_open());
        assert!(g.open_section("nonexistent-topic").is_err());
    }

    #[test]
    fn keyboard_scroll_section_nav_search_and_escape_cascade() {
        let theme = ThemeTokens::dark();
        let mut g = GuideWindow::new();
        g.open_section("settings-reference").unwrap();
        let _ = g.build_draw_list(vp(), &theme);

        // Down / PageDown / End / Home / Up scrolling.
        assert_eq!(
            g.handle_key_event(
                Some(KeyCode::ArrowDown),
                &Key::Named(NamedKey::ArrowDown),
                None,
                Modifiers::default(),
                vp(),
                &theme,
            ),
            GuideOutcome::Redraw
        );
        assert_eq!(g.scroll_offset, 1);

        assert_eq!(
            g.handle_key_event(
                Some(KeyCode::PageDown),
                &Key::Named(NamedKey::PageDown),
                None,
                Modifiers::default(),
                vp(),
                &theme,
            ),
            GuideOutcome::Redraw
        );
        assert!(g.scroll_offset > 5);

        assert_eq!(
            g.handle_key_event(
                Some(KeyCode::End),
                &Key::Named(NamedKey::End),
                None,
                Modifiers::default(),
                vp(),
                &theme,
            ),
            GuideOutcome::Redraw
        );
        let at_end = g.scroll_offset;
        assert!(at_end > 10);

        assert_eq!(
            g.handle_key_event(
                Some(KeyCode::Home),
                &Key::Named(NamedKey::Home),
                None,
                Modifiers::default(),
                vp(),
                &theme,
            ),
            GuideOutcome::Redraw
        );
        assert_eq!(g.scroll_offset, 0);

        // `/` focuses search; typing filters across all sections.
        assert_eq!(
            g.handle_key_event(
                Some(KeyCode::Slash),
                &Key::Character("/".into()),
                Some("/"),
                Modifiers::default(),
                vp(),
                &theme,
            ),
            GuideOutcome::Redraw
        );
        assert!(g.is_search_focused());
        assert_eq!(g.handle_text("stagectl"), GuideOutcome::Redraw);
        let model = g.build_model(vp(), theme.font_px);
        assert!(model.search_match_count > 0);
        assert!(model
            .lines
            .iter()
            .any(|l| matches!(l.kind, GuideLineKind::SearchSectionHeader { .. })));

        // First Escape clears search query while staying open.
        assert_eq!(
            g.handle_key_event(
                Some(KeyCode::Escape),
                &Key::Named(NamedKey::Escape),
                None,
                Modifiers::default(),
                vp(),
                &theme,
            ),
            GuideOutcome::Redraw
        );
        assert!(g.is_open());
        assert!(g.search_query.is_empty());

        // Second Escape closes Guide.
        assert_eq!(
            g.handle_key_event(
                Some(KeyCode::Escape),
                &Key::Named(NamedKey::Escape),
                None,
                Modifiers::default(),
                vp(),
                &theme,
            ),
            GuideOutcome::Closed
        );
        assert!(!g.is_open());
    }

    #[test]
    fn pointer_drag_tab_click_wheel_and_close_latch_work() {
        let theme = ThemeTokens::dark();
        let mut g = GuideWindow::new();
        g.open();
        let (rect, dl) = g.build_draw_list(vp(), &theme);

        // Click a left-pane tab to jump sections.
        let tab_pt = hit_center(rect, &dl, "guide:tab:keybindings-reference");
        let (consumed, outcome) = g.handle_mouse_press(tab_pt, vp(), MouseButton::Left, &theme);
        assert!(consumed);
        assert_eq!(outcome, GuideOutcome::Redraw);
        assert_eq!(g.active_section_id(), Some("keybindings-reference"));
        assert!(g.handle_mouse_release(MouseButton::Left));

        // Scroll wheel inside Guide scrolls; outside returns (false, false).
        let (w_in, redraw) = g.handle_scroll(tab_pt, vp(), -1.0, &theme);
        assert!(w_in && redraw);
        assert_eq!(g.scroll_offset, WHEEL_SCROLL_LINES);
        let (w_out, _) = g.handle_scroll(Vec2::new(2.0, 2.0), vp(), -1.0, &theme);
        assert!(!w_out);

        // Header drag clamps inside viewport.
        let (rect, dl) = g.build_draw_list(vp(), &theme);
        let hdr_pt = hit_center(rect, &dl, "guide:header");
        let (consumed, _) = g.handle_mouse_press(hdr_pt, vp(), MouseButton::Left, &theme);
        assert!(consumed && g.is_dragging());
        let (m_consumed, cursor, moved) = g.handle_mouse_move(Vec2::new(5000.0, 5000.0), vp());
        assert!(m_consumed && moved && cursor == CursorIcon::Grabbing);
        let moved_rect = g.rect(vp());
        assert!(moved_rect.x + moved_rect.width <= vp().0 + 0.1);
        assert!(moved_rect.y + moved_rect.height <= vp().1 + 0.1);
        assert!(g.handle_mouse_release(MouseButton::Left));
        assert!(!g.is_dragging());

        // Clicking × closes and latches left button until release so button-up never leaks.
        let (rect, dl) = g.build_draw_list(vp(), &theme);
        let close_pt = hit_center(rect, &dl, "guide:close");
        let (consumed, outcome) = g.handle_mouse_press(close_pt, vp(), MouseButton::Left, &theme);
        assert!(consumed && outcome == GuideOutcome::Closed);
        assert!(!g.is_open());
        assert!(g.has_pointer_capture());
        assert!(g.handle_mouse_release(MouseButton::Left));
        assert!(!g.has_pointer_capture());
    }

    #[test]
    fn handles_key_search_jump_outside_click_and_palette_entry() {
        let theme = ThemeTokens::dark();
        let mut g = GuideWindow::new();
        g.open();
        let _ = g.build_draw_list(vp(), &theme);

        // Navigation keys are handled; plain letters pass through until search is focused.
        assert!(g.handles_key(
            Some(KeyCode::ArrowDown),
            &Key::Named(NamedKey::ArrowDown),
            None,
            Modifiers::default()
        ));
        assert!(!g.handles_key(
            Some(KeyCode::KeyA),
            &Key::Character("a".into()),
            Some("a"),
            Modifiers::default()
        ));
        assert!(g.handles_key(
            Some(KeyCode::Slash),
            &Key::Character("/".into()),
            Some("/"),
            Modifiers::default()
        ));
        // Modified chords (e.g. Super+K) are never intercepted by Guide.
        assert!(!g.handles_key(
            Some(KeyCode::KeyK),
            &Key::Character("k".into()),
            Some("k"),
            Modifiers {
                super_key: true,
                ..Modifiers::default()
            }
        ));

        // Focus search via Ctrl+F, type query, then click a jump header in results.
        assert_eq!(
            g.handle_key_event(
                Some(KeyCode::KeyF),
                &Key::Character("f".into()),
                Some("f"),
                Modifiers {
                    ctrl: true,
                    ..Modifiers::default()
                },
                vp(),
                &theme,
            ),
            GuideOutcome::Redraw
        );
        assert!(g.is_search_focused());
        assert!(g.handles_key(
            Some(KeyCode::KeyA),
            &Key::Character("a".into()),
            Some("a"),
            Modifiers::default()
        ));
        assert_eq!(g.handle_text("tinytab"), GuideOutcome::Redraw);
        let (rect, dl) = g.build_draw_list(vp(), &theme);
        let jump_pt = hit_center(rect, &dl, "guide:jump:companion-tinytab");
        let (consumed, outcome) = g.handle_mouse_press(jump_pt, vp(), MouseButton::Left, &theme);
        assert!(consumed && outcome == GuideOutcome::Redraw);
        assert_eq!(g.active_section_id(), Some("companion-tinytab"));
        assert!(g.search_query.is_empty());
        assert!(g.handle_mouse_release(MouseButton::Left));

        // Clicking outside Guide yields search focus without swallowing the click.
        let (rect, dl) = g.build_draw_list(vp(), &theme);
        let search_pt = hit_center(rect, &dl, "guide:search:input");
        let _ = g.handle_mouse_press(search_pt, vp(), MouseButton::Left, &theme);
        let _ = g.handle_mouse_release(MouseButton::Left);
        assert!(g.is_search_focused());
        let (consumed_out, out_outcome) =
            g.handle_mouse_press(Vec2::new(1.0, 1.0), vp(), MouseButton::Left, &theme);
        assert!(!consumed_out && out_outcome == GuideOutcome::Redraw);
        assert!(!g.is_search_focused());

        // on_blur clears drag and pointer capture cleanly.
        let (rect, dl) = g.build_draw_list(vp(), &theme);
        let hdr_pt = hit_center(rect, &dl, "guide:header");
        let _ = g.handle_mouse_press(hdr_pt, vp(), MouseButton::Left, &theme);
        assert!(g.is_dragging() && g.has_pointer_capture());
        let _ = g.on_blur();
        assert!(!g.is_dragging() && !g.has_pointer_capture());

        // Command Palette lists "Open User Guide" -> HostKeyCommand::ToggleGuide.
        let cmds = crate::palette::builtin_commands(crate::StageModKey::Super);
        assert!(cmds.iter().any(|c| {
            c.label == "Open User Guide" && c.command == crate::input::HostKeyCommand::ToggleGuide
        }));
    }

    #[test]
    fn clicking_rendered_guide_link_emits_open_link_and_hover_uses_pointer_cursor() {
        let theme = ThemeTokens::dark();
        let mut g = GuideWindow::from_markdown(
            "## Links\n\nSee [Architecture](docs/stage.md) and https://example.org/docs.\n",
        );
        g.open();
        let (rect, dl) = g.build_draw_list(vp(), &theme);
        let link0_pt = hit_center(rect, &dl, "guide:link:0");
        let (consumed_mv, cursor, _) = g.handle_mouse_move(link0_pt, vp());
        assert!(consumed_mv);
        assert_eq!(cursor, CursorIcon::Pointer);

        let (consumed, outcome) = g.handle_mouse_press(link0_pt, vp(), MouseButton::Left, &theme);
        assert!(consumed);
        assert!(matches!(
            outcome,
            GuideOutcome::OpenLink {
                target: LinkKind::FileRef(ref f),
                ..
            } if f.path == "docs/stage.md"
        ));
        assert!(g.handle_mouse_release(MouseButton::Left));

        let link1_pt = hit_center(rect, &dl, "guide:link:1");
        let (consumed2, outcome2) = g.handle_mouse_press(link1_pt, vp(), MouseButton::Left, &theme);
        assert!(consumed2);
        assert_eq!(
            outcome2,
            GuideOutcome::OpenLink {
                target: LinkKind::WebUrl("https://example.org/docs".to_owned()),
                raw: "https://example.org/docs".to_owned(),
            }
        );
    }

    #[test]
    fn guide_zoom_scaling_reanchors_scroll_and_respects_default_scale() {
        let theme = ThemeTokens::dark();
        let mut md = String::from("## Long Guide\n\n");
        for i in 1..=80 {
            md.push_str(&format!(
                "- Bullet item {i} describing Stage content scaling and readability.\n"
            ));
        }
        let mut g = GuideWindow::from_markdown(&md);
        g.open();
        let _ = g.build_draw_list(vp(), &theme);
        g.scroll_offset = 25;
        let _ = g.build_draw_list(vp(), &theme);

        for px in [10.0_f32, 13.0, 24.0, 36.0] {
            let _ = g.set_font_px_override(Some(px), theme.font_px);
            assert_eq!(g.effective_font_px(theme.font_px), px);
            let (_rect, dl) = g.build_draw_list(vp(), &theme);
            let (_, body_px, _) = glyph_ui::content_font_sizes(px);
            assert!(
                dl.texts.iter().any(|t| (t.font_px - body_px).abs() < 0.05),
                "guide body must render at {body_px}px for base {px}px"
            );
            assert!(
                g.scroll_offset > 0,
                "proportional scroll re-anchor must stay scrolled into doc at {px}px"
            );
        }

        // Settings default scale leaves explicit override intact until reset.
        g.set_default_text_scale(1.4);
        assert_eq!(g.effective_font_px(theme.font_px), 36.0);
        let (changed, reset_px) = g.reset_font_size(theme.font_px);
        assert!(changed);
        assert_eq!(g.font_px_override(), None);
        assert!((reset_px - 18.2).abs() < 0.05);
    }
}
