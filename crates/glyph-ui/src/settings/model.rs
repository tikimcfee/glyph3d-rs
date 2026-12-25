//! View-model types, defaults, and serde definitions for the Stage Settings window.

use serde::{Deserialize, Serialize};

/// Default logical window size `(width, height)` for the floating Stage Settings window.
pub const SETTINGS_DEFAULT_SIZE: (f32, f32) = (780.0, 580.0);

/// One left-pane category tab entry in [`SettingsModel`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsTabItem {
    pub id: String,
    pub label: String,
    pub count: usize,
    pub active: bool,
}

/// Live held-keys banner displayed while recording a Stage keybinding.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsRecorderModel {
    pub action_id: String,
    pub action_label: String,
    pub ctrl_held: bool,
    pub alt_held: bool,
    pub shift_held: bool,
    pub super_held: bool,
    pub key_label: Option<String>,
    pub live_preview: String,
    pub can_confirm: bool,
}

/// One keybinding row displayed inside the Keybindings category tab.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsKeybindRow {
    pub action_id: String,
    pub group: String,
    pub label: String,
    pub description: String,
    pub binding: String,
    pub modified: bool,
    pub recording: bool,
    pub conflict_label: Option<String>,
}

/// Typed inline input value for one Stage configurable property row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SettingsPropertyValue {
    Bool {
        value: bool,
    },
    Enum {
        value: String,
    },
    Float {
        display: String,
        unit: String,
        editing: bool,
        has_error: bool,
    },
    Color {
        rgba: [f32; 4],
        hex: String,
        editing: bool,
        has_error: bool,
    },
}

impl SettingsPropertyValue {
    /// `(editing, has_error)` of a typed field; toggles and choices have neither.
    pub(super) fn edit_state(&self) -> (bool, bool) {
        match *self {
            Self::Float {
                editing, has_error, ..
            }
            | Self::Color {
                editing, has_error, ..
            } => (editing, has_error),
            Self::Bool { .. } | Self::Enum { .. } => (false, false),
        }
    }
}

/// One configurable Stage property row (label, plain-English description, inline control).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingsPropertyRow {
    pub key: String,
    /// Optional subsection heading grouping related properties inside a tab (e.g. `"Font Sizes"`).
    #[serde(default)]
    pub section: String,
    pub label: String,
    pub description: String,
    pub value: SettingsPropertyValue,
    pub modified: bool,
}

/// Search bar state displayed at the top of the Settings right pane.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsSearchModel {
    pub query: String,
    pub focused: bool,
    /// `true` when searching across all categories; `false` when scoped to the active left tab.
    pub scope_all: bool,
    /// Number of matching items currently displayed.
    pub match_count: usize,
    /// Total searchable items across all categories (keybindings + properties).
    pub total_count: usize,
}

/// One interactive row inside unified cross-category search results.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SettingsSearchItem {
    Keybind(SettingsKeybindRow),
    Property {
        /// Short category badge shown beside the property label (e.g. `"Colors"`, `"Fonts"`, `"Layout"`, `"Behavior"`).
        category: String,
        row: SettingsPropertyRow,
    },
}

/// Active right-pane content for [`SettingsModel`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SettingsPaneContent {
    Keybindings {
        recorder: Option<SettingsRecorderModel>,
        rows: Vec<SettingsKeybindRow>,
    },
    Properties {
        rows: Vec<SettingsPropertyRow>,
    },
    SearchResults {
        recorder: Option<SettingsRecorderModel>,
        rows: Vec<SettingsSearchItem>,
    },
}

/// Visual tone for the footer status line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SettingsStatusTone {
    #[default]
    Muted,
    Success,
    Error,
}

/// Active inline HSV+A color picker expanded beneath one color property row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingsColorPickerModel {
    pub key: String,
    pub rgba: [f32; 4],
    /// `[hue_deg (0..=360), sat (0..=1), val (0..=1)]`.
    pub hsv: [f32; 3],
}

/// Complete view model rendered by [`build_settings`](super::build_settings).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingsModel {
    pub tabs: Vec<SettingsTabItem>,
    pub active_title: String,
    pub active_subtitle: String,
    #[serde(default)]
    pub search: SettingsSearchModel,
    pub pane: SettingsPaneContent,
    /// Optional expanded inline color picker for one `SettingsPropertyValue::Color` row.
    #[serde(default)]
    pub color_picker: Option<SettingsColorPickerModel>,
    /// Vertical pixel scroll offset inside the right-pane viewport (`0.0..=max_scroll_px`).
    #[serde(default)]
    pub scroll_px: f32,
    pub dirty: bool,
    pub status_text: String,
    pub status_tone: SettingsStatusTone,
}

/// Shared layout geometry for [`build_settings`](super::build_settings) and
/// [`ScrollState`](crate::scroll::ScrollState).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SettingsListMetrics {
    /// Scrollable clip viewport `[x, y, width, height]` inside the Settings window.
    pub viewport_rect: [f32; 4],
    /// Total vertical content height of all subsection headers + rows + padding in logical px.
    pub content_height: f32,
    /// Maximum vertical scroll offset `(content_height - viewport_rect[3]).max(0.0)`.
    pub max_scroll_px: f32,
}
