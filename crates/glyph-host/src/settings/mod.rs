//! Pure state machine for the native floating two-pane Stage Settings window.
//!
//! Coordinates category tabs (`Keybindings`, `Colors & Theme`, `Fonts & Text`, `Layout & 3D`,
//! `Behavior & Dock`), floating header drag & viewport clamping, pixel-smooth GPU-clipped
//! scrolling via [`ScrollState`], live keybinding recording via [`LiveKeyRecorder`], typed
//! property editing, per-item/tab/global resets, and atomic Save via [`StageLiveConfig`].

use std::path::Path;

use glam::Vec2;
use glyph_port::{Modifiers, MouseButton};
use glyph_ui::{
    build_settings, settings_list_metrics, ScrollState, SettingsKeybindRow, SettingsListMetrics,
    SettingsModel, SettingsPaneContent, SettingsPropertyRow, SettingsRecorderModel,
    SettingsSearchItem, SettingsSearchModel, SettingsStatusTone, SettingsTabItem, ThemeTokens,
    UiDrawList, SETTINGS_DEFAULT_SIZE,
};
use glyph_wm::Rect2D;
use winit::keyboard::{Key, KeyCode, NamedKey};
use winit::window::CursorIcon;

use crate::input::VerticalWheel;
use crate::keybinds::{KeyChord, KeybindAction, KeybindRegistry, LiveKeyRecorder, RecorderStep};
use crate::live_config::StageLiveConfig;
use crate::StageModKey;

/// Category tabs shown in the left pane of the floating Settings window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SettingsTab {
    #[default]
    Keybindings,
    Colors,
    Fonts,
    Geometry,
    Behavior,
}

impl SettingsTab {
    /// All tabs in sidebar display order.
    pub const ALL: [Self; 5] = [
        Self::Keybindings,
        Self::Colors,
        Self::Fonts,
        Self::Geometry,
        Self::Behavior,
    ];

    /// Stable identifier used in hit-box IDs and `ControlCommand::SetSettingsWindow`.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Keybindings => "keybindings",
            Self::Colors => "colors",
            Self::Fonts => "fonts",
            Self::Geometry => "geometry",
            Self::Behavior => "behavior",
        }
    }

    /// Sidebar tab label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Keybindings => "Keybindings",
            Self::Colors => "Colors & Theme",
            Self::Fonts => "Fonts & Text",
            Self::Geometry => "Layout & 3D",
            Self::Behavior => "Behavior & Dock",
        }
    }

    /// Right-pane header title.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Keybindings => "Keybindings",
            Self::Colors => "Colors & Theme",
            Self::Fonts => "Fonts & Text",
            Self::Geometry => "Layout & 3D",
            Self::Behavior => "Behavior & Dock",
        }
    }

    /// Right-pane subtitle explaining how to interact with this category.
    #[must_use]
    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::Keybindings => {
                "Click any shortcut badge to record with Ctrl, Alt, Shift, or Super live"
            }
            Self::Colors => "Theme preset, canvas clear color, surfaces, borders, and text colors",
            Self::Fonts => {
                "Terminal, viewer, and UI font sizes plus optical weight, gamma, and anti-aliasing"
            }
            Self::Geometry => {
                "Column gaps, chrome sizing, workspace Z depth, and 3D camera framing"
            }
            Self::Behavior => "Dock sidebar, input & terminal behavior, navigation, and easing",
        }
    }

    /// Parse a tab name or alias (case-insensitive) for `SetSettingsWindow` or hit IDs.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "keybindings" | "keybinds" | "keys" | "shortcuts" => Some(Self::Keybindings),
            "colors" | "color" | "theme" | "appearance" => Some(Self::Colors),
            "fonts" | "font" | "text" | "typography" => Some(Self::Fonts),
            "geometry" | "geom" | "layout" | "wm" | "3d" => Some(Self::Geometry),
            "behavior" | "behaviour" | "anim" | "animation" | "dock" | "stage" | "terminal" => {
                Some(Self::Behavior)
            }
            _ => None,
        }
    }

    /// Short category badge shown beside property rows inside unified search results.
    #[must_use]
    pub const fn short_badge(self) -> &'static str {
        match self {
            Self::Keybindings => "Keybind",
            Self::Colors => "Colors",
            Self::Fonts => "Fonts",
            Self::Geometry => "Layout",
            Self::Behavior => "Behavior",
        }
    }

    /// Concise category tags matched only by prefix (length >= 3) so category queries like
    /// `"keybind"`, `"color"`, `"theme"`, `"fonts"`, `"layout"`, or `"behavior"` work without
    /// introducing cross-word fuzzy subsequence noise into unrelated searches.
    #[must_use]
    const fn category_tags(self) -> &'static [&'static str] {
        match self {
            Self::Keybindings => &["keybindings", "keybinds"],
            Self::Colors => &["colors", "theme"],
            Self::Fonts => &["fonts", "typography"],
            Self::Geometry => &["geometry", "layout"],
            Self::Behavior => &["behavior"],
        }
    }

    fn item_count(self) -> usize {
        match self {
            Self::Keybindings => KeybindAction::ALL.len(),
            Self::Colors | Self::Fonts | Self::Geometry | Self::Behavior => {
                Setting::for_tab(self).count()
            }
        }
    }

    fn total_searchable_count() -> usize {
        Self::ALL.into_iter().map(Self::item_count).sum()
    }
}

mod input;
mod model;
mod search;
pub(crate) mod table;
#[cfg(test)]
mod tests;

use search::*;
use table::{Setting, WM_MOD_KEY};

#[derive(Clone, Debug)]
struct TextEditState {
    prop: &'static Setting,
    buffer: String,
    has_error: bool,
}

/// Host action requested by [`SettingsWindow`] after handling an input event.
#[derive(Clone, Debug, PartialEq)]
pub enum SettingsOutcome {
    /// Event was ignored (no redraw needed).
    Ignored,
    /// Visual state inside Settings changed (redraw needed).
    Redraw,
    /// Settings window closed cleanly.
    Closed,
    /// Apply updated [`StageLiveConfig`] live (`persist: false`) or write to disk (`persist: true`).
    ApplyConfig {
        next: Box<StageLiveConfig>,
        persist: bool,
        /// Clear any boot-time CLI `--stage-mod` override (set only when the user explicitly
        /// changed/reset `Primary Modifier`, `Reset Tab` on `Behavior`, or `Reset All`).
        clear_cli_wm_mod: bool,
    },
}

const MAX_SEARCH_QUERY_CHARS: usize = 64;
const SETTINGS_WHEEL_STEP_PX: f32 = 58.0;

pub(super) fn rgb_to_hsv(r: f32, g: f32, b: f32) -> [f32; 3] {
    let unit = |v: f32| {
        if v.is_finite() {
            v.clamp(0.0, 1.0)
        } else {
            0.0
        }
    };
    let (r, g, b) = (unit(r), unit(g), unit(b));
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let h = if d <= 1e-6 {
        0.0
    } else if (max - r).abs() <= 1e-6 {
        60.0 * (((g - b) / d).rem_euclid(6.0))
    } else if (max - g).abs() <= 1e-6 {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    let s = if max <= 1e-6 { 0.0 } else { d / max };
    [h, s, max]
}

pub(super) fn hsv_to_rgb(h_deg: f32, s: f32, v: f32) -> [f32; 3] {
    let h_deg = if h_deg.is_finite() { h_deg } else { 0.0 };
    let h = h_deg.rem_euclid(360.0) / 60.0;
    let s = if s.is_finite() {
        s.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let v = if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let c = v * s;
    let x = c * (1.0 - ((h % 2.0) - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    [r + m, g + m, b + m]
}

/// Pure, headless-testable state machine for the native floating two-pane Settings window.
#[derive(Clone, Debug)]
pub struct SettingsWindow {
    open: bool,
    tab: SettingsTab,
    origin: Option<Vec2>,
    drag_offset: Option<Vec2>,
    captured_buttons: Vec<MouseButton>,
    scroll: ScrollState,
    last_metrics: SettingsListMetrics,
    search_query: String,
    search_focused: bool,
    search_scope_all: bool,
    recorder: Option<LiveKeyRecorder>,
    editing: Option<TextEditState>,
    color_picker: Option<(String, [f32; 3])>,
    dragging_color: Option<(String, char, [f32; 4])>,
    dirty: bool,
    status_text: String,
    status_tone: SettingsStatusTone,
    last_draw: Option<UiDrawList>,
}

impl Default for SettingsWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsWindow {
    /// Create a closed Settings window with default category (`Keybindings`).
    #[must_use]
    pub fn new() -> Self {
        Self {
            open: false,
            tab: SettingsTab::Keybindings,
            origin: None,
            drag_offset: None,
            captured_buttons: Vec::new(),
            scroll: ScrollState::with_line_height(SETTINGS_WHEEL_STEP_PX),
            last_metrics: SettingsListMetrics::default(),
            search_query: String::new(),
            search_focused: false,
            search_scope_all: true,
            recorder: None,
            editing: None,
            color_picker: None,
            dragging_color: None,
            dirty: false,
            status_text: String::new(),
            status_tone: SettingsStatusTone::Muted,
            last_draw: None,
        }
    }

    /// Advance discrete/keyboard scroll ease by `dt_secs`, returning `(moved, still_animating)`.
    /// Whether the settings scroll ease is currently animating.
    #[must_use]
    pub fn is_scroll_animating(&self) -> bool {
        self.open && self.scroll.is_animating()
    }

    pub fn step_scroll(&mut self, dt_secs: f32) -> (bool, bool) {
        if !self.open {
            return (false, false);
        }
        self.scroll.step_with_change(dt_secs)
    }

    /// Snap any in-flight scroll ease immediately (used when `anim.enabled == false`).
    pub fn snap_scroll(&mut self) -> bool {
        self.scroll.snap()
    }

    /// Current pixel scroll offset for tests.
    #[cfg(test)]
    pub(crate) fn scroll_px(&self) -> f32 {
        self.scroll.offset_px()
    }

    /// Whether the floating Settings window is currently visible.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open
    }

    /// Currently active left-pane category tab.
    #[must_use]
    pub const fn active_tab(&self) -> SettingsTab {
        self.tab
    }

    /// Whether a keybinding is actively being recorded (captures all keyboard events before WM binds).
    #[must_use]
    pub const fn is_recording(&self) -> bool {
        self.open && self.recorder.is_some()
    }

    /// Whether an inline numeric/hex property text editor is currently active.
    #[must_use]
    pub const fn is_editing_text(&self) -> bool {
        self.open && self.editing.is_some()
    }

    /// Whether a floating window header drag is currently active.
    #[must_use]
    pub const fn is_dragging(&self) -> bool {
        self.open && self.drag_offset.is_some()
    }

    /// Whether Settings currently holds an active pointer button capture or header drag.
    #[must_use]
    pub fn has_pointer_capture(&self) -> bool {
        !self.captured_buttons.is_empty() || self.drag_offset.is_some()
    }

    /// Whether unsaved live edits exist since the last successful disk Save.
    #[cfg(test)]
    pub(crate) const fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Current active text buffer (inline property editor when editing, else focused search query).
    #[must_use]
    pub fn active_text(&self) -> Option<&str> {
        if let Some(ed) = self.editing.as_ref().filter(|_| self.open) {
            Some(&ed.buffer)
        } else if self.is_search_focused() {
            Some(&self.search_query)
        } else {
            None
        }
    }

    /// Clear the active text buffer (inline editor or focused search box, for Cut / `Cmd+Backspace`).
    pub fn clear_active_text(&mut self) -> SettingsOutcome {
        if !self.open || self.is_recording() {
            return SettingsOutcome::Ignored;
        }
        if let Some(ed) = self.editing.as_mut() {
            if ed.buffer.is_empty() {
                return SettingsOutcome::Ignored;
            }
            ed.buffer.clear();
            ed.has_error = false;
            return SettingsOutcome::Redraw;
        }
        if self.is_search_focused() && !self.search_query.is_empty() {
            self.search_query.clear();
            self.search_scope_all = true;
            self.scroll.reset();
            return SettingsOutcome::Redraw;
        }
        SettingsOutcome::Ignored
    }

    /// Current fuzzy search query text.
    #[cfg(test)]
    pub(crate) fn search_query(&self) -> &str {
        &self.search_query
    }

    /// Whether the search input box currently has active focus.
    #[must_use]
    pub const fn is_search_focused(&self) -> bool {
        self.open && self.search_focused && self.recorder.is_none() && self.editing.is_none()
    }

    /// Whether a non-empty fuzzy search query is currently active.
    #[must_use]
    pub fn has_search_query(&self) -> bool {
        !self.search_query.trim().is_empty()
    }

    /// Whether a key press while Settings is open should be routed to Settings search
    /// (without leaking into the terminal behind Settings).
    #[must_use]
    pub fn handles_search_key(
        &self,
        code: Option<KeyCode>,
        logical: &Key,
        text: Option<&str>,
        mods: Modifiers,
    ) -> bool {
        if !self.open || self.is_recording() || self.is_editing_text() {
            return false;
        }
        if mods.ctrl && !mods.alt && !mods.super_key {
            return matches!(code, Some(KeyCode::KeyF | KeyCode::KeyU));
        }
        if mods.ctrl || mods.alt || mods.super_key {
            return false;
        }
        if code == Some(KeyCode::Backspace)
            || matches!(logical, Key::Named(NamedKey::Backspace))
            || code == Some(KeyCode::Escape)
            || matches!(logical, Key::Named(NamedKey::Escape))
            || matches!(
                code,
                Some(KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End)
            )
            || matches!(
                logical,
                Key::Named(NamedKey::PageUp | NamedKey::PageDown | NamedKey::Home | NamedKey::End)
            )
        {
            return true;
        }
        crate::input::typed_text(logical, text).is_some()
    }

    /// Open the Settings window (keeping current tab & clamped position, ready to type search).
    pub fn open(&mut self) {
        self.open = true;
        self.search_focused = true;
    }

    /// Open the Settings window directly on `tab` (clearing any stale query, ready to type search).
    pub fn open_tab(&mut self, tab: SettingsTab) {
        self.open = true;
        self.search_focused = true;
        let had_query = !self.search_query.is_empty();
        self.search_query.clear();
        self.search_scope_all = true;
        if self.tab != tab || had_query {
            self.tab = tab;
            self.scroll.reset();
            self.recorder = None;
            self.editing = None;
            self.color_picker = None;
            self.dragging_color = None;
        }
    }

    /// Close the Settings window and clear transient recording/editing/search/drag state.
    pub fn close(&mut self) {
        self.open = false;
        self.drag_offset = None;
        self.captured_buttons.clear();
        self.search_query.clear();
        self.search_focused = false;
        self.search_scope_all = true;
        self.scroll.reset();
        self.last_metrics = SettingsListMetrics::default();
        self.recorder = None;
        self.editing = None;
        self.color_picker = None;
        self.dragging_color = None;
        self.last_draw = None;
    }

    /// Close via a pointer click on the close button, keeping the left button latched until the
    /// matching mouse release so no orphan button-up leaks to windows underneath.
    fn close_from_pointer(&mut self) {
        self.open = false;
        self.drag_offset = None;
        if !self.captured_buttons.contains(&MouseButton::Left) {
            self.captured_buttons.push(MouseButton::Left);
        }
        self.search_query.clear();
        self.search_focused = false;
        self.search_scope_all = true;
        self.scroll.reset();
        self.last_metrics = SettingsListMetrics::default();
        self.recorder = None;
        self.editing = None;
        self.color_picker = None;
        self.dragging_color = None;
        self.last_draw = None;
    }

    /// Toggle visibility of the Settings window.
    pub fn toggle(&mut self) {
        if self.open {
            self.close();
        } else {
            self.open();
        }
    }

    /// Clear transient drag, pointer capture, search focus, and live key recording on OS blur.
    /// Returns `true` when visible state changed.
    pub fn on_blur(&mut self) -> bool {
        let mut changed = false;
        self.drag_offset = None;
        self.dragging_color = None;
        self.captured_buttons.clear();
        if self.search_focused {
            self.search_focused = false;
            changed = true;
        }
        if self.recorder.take().is_some() {
            self.set_status(
                "Recording cancelled (window unfocused)",
                SettingsStatusTone::Muted,
            );
            changed = true;
        }
        changed
    }

    /// Yield focus to a higher-priority overlay (such as the floating User Guide): clears drag,
    /// pointer capture, search focus, live key recording, and any active inline text editor.
    pub fn yield_to_overlay(&mut self) -> bool {
        let mut changed = self.on_blur();
        if self.editing.take().is_some() {
            self.set_status("Edit cancelled", SettingsStatusTone::Muted);
            changed = true;
        }
        changed
    }

    /// Record the outcome of an explicit Save (`apply_live_config(next, true)`).
    pub fn on_save_result(&mut self, result: Result<u64, String>, path: Option<&Path>) {
        match result {
            Ok(_) => {
                self.dirty = false;
                let dest = path
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("stage.json");
                self.set_status(format!("Saved to {dest}"), SettingsStatusTone::Success);
            }
            Err(err) => {
                self.set_status(format!("Save failed: {err}"), SettingsStatusTone::Error);
            }
        }
    }

    fn set_status(&mut self, text: impl Into<String>, tone: SettingsStatusTone) {
        self.status_text = text.into();
        self.status_tone = tone;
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
        let w = SETTINGS_DEFAULT_SIZE.0.min((vw - 40.0).max(240.0)).min(vw);
        let h = SETTINGS_DEFAULT_SIZE.1.min((vh - 56.0).max(220.0)).min(vh);
        let max_x = (vw - w).max(0.0);
        let max_y = (vh - h).max(0.0);
        let (x, y) = match self.origin {
            Some(pos) => (pos.x.clamp(0.0, max_x), pos.y.clamp(0.0, max_y)),
            None => (((vw - w) * 0.5).max(0.0), ((vh - h) * 0.5).max(0.0)),
        };
        Rect2D::new(x, y, w, h)
    }
}
