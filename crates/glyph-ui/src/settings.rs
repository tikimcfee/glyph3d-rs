//! Native floating two-pane Stage Settings window builder (zero `egui`).
//!
//! Renders a draggable, closable floating window inside Stage's HUD pass with left-hand category
//! tabs (`Keybindings`, `Colors & Theme`, `Fonts & Text`, `Layout & 3D`, `Behavior & Dock`), a
//! GPU-clipped pixel-scrolled right-hand content pane with logical inline subsections, live
//! held-keys recording banner, typed property controls, slim rounded scrollbar, and footer bar.

use serde::{Deserialize, Serialize};

use crate::draw::{
    approx_text_width, clean_color, clip_to_bounds, safe_border, safe_radius, text_y_centered,
    UiClipRegion, UiDrawList, UiHitBox, UiRect, UiText,
};
use crate::layout::clean_non_neg;
use crate::scroll::{paint_scrollbar, SCROLLBAR_GUTTER_PX};
use crate::theme::{Color, ThemeTokens};

/// Default logical window size `(width, height)` for the floating Stage Settings window.
pub const SETTINGS_DEFAULT_SIZE: (f32, f32) = (780.0, 580.0);

const HEADER_H: f32 = 36.0;
const FOOTER_H: f32 = 42.0;
const CONTENT_PAD: f32 = 12.0;
const CONTENT_GAP: f32 = 7.0;
const SEARCH_BAR_H: f32 = 30.0;
const SECTION_HEADER_H: f32 = 28.0;
const RECORDER_BANNER_H: f32 = 76.0;
const LIST_PAD_Y: f32 = 4.0;
const SUBHEADER_H: f32 = 22.0;
const SUBHEADER_TOP_GAP: f32 = 10.0;
const KEYBIND_ROW_H: f32 = 48.0;
const PROPERTY_ROW_H: f32 = 52.0;
const COLOR_PICKER_H: f32 = 122.0;

fn hsv_to_rgb_ui(h_deg: f32, s: f32, v: f32) -> [f32; 3] {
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

fn parse_hex6_rgb(hex: &str) -> [f32; 3] {
    let b = hex.as_bytes();
    if b.len() != 6 {
        return [0.5, 0.5, 0.5];
    }
    let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).unwrap_or(128) as f32 / 255.0;
    [byte(0), byte(2), byte(4)]
}
const ROW_GAP: f32 = 6.0;
const ROW_PAD: f32 = 10.0;
const RESET_W: f32 = 42.0;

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

/// Complete view model rendered by [`build_settings`].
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

/// Shared layout geometry for [`build_settings`] and [`ScrollState`](crate::scroll::ScrollState).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SettingsListMetrics {
    /// Scrollable clip viewport `[x, y, width, height]` inside the Settings window.
    pub viewport_rect: [f32; 4],
    /// Total vertical content height of all subsection headers + rows + padding in logical px.
    pub content_height: f32,
    /// Maximum vertical scroll offset `(content_height - viewport_rect[3]).max(0.0)`.
    pub max_scroll_px: f32,
}

#[derive(Clone, Debug)]
enum LayoutEntry {
    Subheader(String),
    Row(usize),
}

#[derive(Clone, Debug)]
struct LayoutSpan {
    entry: LayoutEntry,
    y0: f32,
    y1: f32,
}

fn show_subsection_headers(model: &SettingsModel) -> bool {
    model.search.query.trim().is_empty()
        && matches!(
            model.pane,
            SettingsPaneContent::Keybindings { .. } | SettingsPaneContent::Properties { .. }
        )
}

fn layout_pane_entries(model: &SettingsModel) -> (Vec<LayoutSpan>, f32) {
    let grouped = show_subsection_headers(model);
    let mut spans = Vec::new();
    let mut y = LIST_PAD_Y;

    let push_subheader = |spans: &mut Vec<LayoutSpan>, y: &mut f32, title: &str| {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return;
        }
        if !spans.is_empty() {
            *y += SUBHEADER_TOP_GAP;
        }
        let y1 = *y + SUBHEADER_H;
        spans.push(LayoutSpan {
            entry: LayoutEntry::Subheader(trimmed.to_owned()),
            y0: *y,
            y1,
        });
        *y = y1 + ROW_GAP;
    };

    match &model.pane {
        SettingsPaneContent::Keybindings { rows, .. } => {
            if rows.is_empty() {
                return (spans, 0.0);
            }
            let mut last_group = "";
            for (idx, row) in rows.iter().enumerate() {
                if grouped && row.group.trim() != last_group {
                    last_group = row.group.trim();
                    push_subheader(&mut spans, &mut y, last_group);
                }
                let y1 = y + KEYBIND_ROW_H;
                spans.push(LayoutSpan {
                    entry: LayoutEntry::Row(idx),
                    y0: y,
                    y1,
                });
                y = y1 + ROW_GAP;
            }
        }
        SettingsPaneContent::Properties { rows } => {
            if rows.is_empty() {
                return (spans, 0.0);
            }
            let mut last_section = "";
            let picker_key = model.color_picker.as_ref().map(|p| p.key.as_str());
            for (idx, row) in rows.iter().enumerate() {
                if grouped && row.section.trim() != last_section {
                    last_section = row.section.trim();
                    push_subheader(&mut spans, &mut y, last_section);
                }
                let extra_h = if picker_key == Some(row.key.as_str()) {
                    COLOR_PICKER_H
                } else {
                    0.0
                };
                let y1 = y + PROPERTY_ROW_H + extra_h;
                spans.push(LayoutSpan {
                    entry: LayoutEntry::Row(idx),
                    y0: y,
                    y1,
                });
                y = y1 + ROW_GAP;
            }
        }
        SettingsPaneContent::SearchResults { rows, .. } => {
            if rows.is_empty() {
                return (spans, 0.0);
            }
            let picker_key = model.color_picker.as_ref().map(|p| p.key.as_str());
            for (idx, item) in rows.iter().enumerate() {
                let row_h = match item {
                    SettingsSearchItem::Keybind(_) => KEYBIND_ROW_H,
                    SettingsSearchItem::Property { row, .. } => {
                        if picker_key == Some(row.key.as_str()) {
                            PROPERTY_ROW_H + COLOR_PICKER_H
                        } else {
                            PROPERTY_ROW_H
                        }
                    }
                };
                let y1 = y + row_h;
                spans.push(LayoutSpan {
                    entry: LayoutEntry::Row(idx),
                    y0: y,
                    y1,
                });
                y = y1 + ROW_GAP;
            }
        }
    }

    let content_height = if spans.is_empty() {
        0.0
    } else {
        (y - ROW_GAP + LIST_PAD_Y).max(0.0)
    };
    (spans, content_height)
}

fn settings_viewport_rect(model: &SettingsModel, size: (f32, f32)) -> [f32; 4] {
    let (w, h) = (clean_non_neg(size.0), clean_non_neg(size.1));
    if w < 120.0 || h < 120.0 {
        return [0.0; 4];
    }
    let header_h = HEADER_H.min(h * 0.2);
    let footer_h = FOOTER_H.min(h * 0.2);
    let sidebar_w = (w * 0.23).clamp(124.0, 178.0).min(w * 0.42);
    let body_h = (h - header_h - footer_h).max(0.0);
    let pane_x = sidebar_w;
    let pane_w = (w - sidebar_w).max(0.0);

    let x = pane_x + CONTENT_PAD;
    let inner_w = (pane_w - CONTENT_PAD * 2.0).max(0.0);
    let mut y = header_h + CONTENT_PAD;
    let bottom = header_h + body_h - CONTENT_PAD;

    if y + SEARCH_BAR_H <= bottom && inner_w > 40.0 {
        y += SEARCH_BAR_H + CONTENT_GAP;
    }
    if y + SECTION_HEADER_H <= bottom && inner_w > 20.0 {
        y += SECTION_HEADER_H + CONTENT_GAP;
    }
    let has_recorder = matches!(
        &model.pane,
        SettingsPaneContent::Keybindings {
            recorder: Some(_),
            ..
        } | SettingsPaneContent::SearchResults {
            recorder: Some(_),
            ..
        }
    );
    if has_recorder && y + RECORDER_BANNER_H <= bottom && inner_w > 60.0 {
        y += RECORDER_BANNER_H + CONTENT_GAP;
    }

    [x, y, inner_w, (bottom - y).max(0.0)]
}

/// Compute exact shared layout metrics for the Settings scrollable right-hand viewport.
#[must_use]
pub fn settings_list_metrics(
    model: &SettingsModel,
    size: (f32, f32),
    _theme: &ThemeTokens,
) -> SettingsListMetrics {
    let viewport_rect = settings_viewport_rect(model, size);
    let (_, content_height) = layout_pane_entries(model);
    let max_scroll_px = (content_height - viewport_rect[3]).max(0.0);
    SettingsListMetrics {
        viewport_rect,
        content_height,
        max_scroll_px,
    }
}

impl SettingsPropertyValue {
    /// `(editing, has_error)` of a typed field; toggles and choices have neither.
    fn edit_state(&self) -> (bool, bool) {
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

/// Fill, outline and label colors of one control.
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

/// Build the native floating two-pane Stage Settings window surface.
///
/// All geometry is deterministic, finite, clamped inside `(0..size.0, 0..size.1)`, and renders
/// scrolled rows inside a hardware-clipped [`UiClipRegion`] with strictly clipped hit boxes.
#[must_use]
pub fn build_settings(model: &SettingsModel, size: (f32, f32), theme: &ThemeTokens) -> UiDrawList {
    let (w, h) = (clean_non_neg(size.0), clean_non_neg(size.1));
    let font_px = clean_non_neg(theme.font_px).clamp(9.0, 18.0);
    let mut p = Painter {
        dl: UiDrawList::new(w, h),
        active_clip: None,
        theme,
        font_px,
        small_px: (font_px - 1.5).clamp(8.5, 15.0),
        tiny_px: (font_px - 2.5).clamp(8.0, 14.0),
    };
    let Some(card) = p.clip([0.0, 0.0, w, h]) else {
        return p.dl;
    };
    let roomy = w >= 120.0 && h >= 120.0;
    let outline = theme.border_width.max(if roomy { 1.5 } else { 0.0 });
    // Fully opaque so bright Stage surfaces never bleed through.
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
    let sidebar_w = (w * 0.23).clamp(124.0, 178.0).min(w * 0.42);
    let body_h = h - (header_h + footer_h);
    if let Some(rect) = p.clip([0.0, 0.0, w, header_h]) {
        p.header(rect, model.dirty);
    }
    if let Some(rect) = p.clip([0.0, header_h, sidebar_w, body_h]) {
        p.sidebar(rect, &model.tabs);
    }
    if let Some(rect) = p.clip([sidebar_w, header_h, w - sidebar_w, body_h]) {
        p.content(rect, model);
    }
    if let Some(rect) = p.clip([0.0, header_h + body_h, w, footer_h]) {
        p.footer(rect, model);
    }
    p.dl
}

/// One Settings surface being drawn: the list so far, active clip region, theme, and type sizes.
struct Painter<'a> {
    dl: UiDrawList,
    active_clip: Option<UiClipRegion>,
    theme: &'a ThemeTokens,
    font_px: f32,
    small_px: f32,
    tiny_px: f32,
}

impl Painter<'_> {
    fn begin_clip(&mut self, rect: [f32; 4], est_rows: usize) {
        debug_assert!(self.active_clip.is_none());
        self.active_clip = Some(UiClipRegion {
            rect,
            rects: Vec::with_capacity(est_rows * 6),
            texts: Vec::with_capacity(est_rows * 6),
        });
    }

    fn end_clip(&mut self) {
        if let Some(clip) = self.active_clip.take() {
            if !clip.rects.is_empty() || !clip.texts.is_empty() {
                self.dl.clips.push(clip);
            }
        }
    }

    fn clip(&self, rect: [f32; 4]) -> Option<[f32; 4]> {
        if self.active_clip.is_some() {
            // Inside a hardware-clipped scroll viewport, preserve full widget geometry so
            // partially scrolled cards keep intact rounded corners and borders under GPU scissor.
            if rect.iter().all(|v| v.is_finite()) && rect[2] > 0.0 && rect[3] > 0.0 {
                Some(rect)
            } else {
                None
            }
        } else {
            clip_to_bounds(rect, self.dl.size)
        }
    }

    /// A box with a `(color, width)` outline.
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

    /// The header or footer bar, rounded only at the window's own `corners`.
    fn bar(&mut self, rect: [f32; 4], fill: Color, corners: u32) {
        let t = self.theme;
        self.outlined(
            rect,
            fill.with_alpha(1.0),
            (t.border_subtle, 1.0),
            t.radius_md,
            0.05,
        );
        if let Some(bar) = self.dl.rects.last_mut() {
            bar.corners = corners;
        }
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
        let prim = UiText {
            pos,
            text: text.into(),
            color: clean_color(color.0),
            font_px,
            max_width: Some(clean_non_neg(max_width)),
            z,
        };
        if let Some(clip) = self.active_clip.as_mut() {
            clip.texts.push(prim);
        } else {
            self.dl.texts.push(prim);
        }
    }

    /// Tiny text in the middle of `rect`, at least `margin` narrower than it.
    fn centered(&mut self, rect: [f32; 4], text: &str, color: Color, margin: f32, z: f32) {
        let px = self.tiny_px;
        let x = rect[0] + (rect[2] - approx_text_width(text, px)).max(0.0) * 0.5;
        let max_width = (rect[2] - margin).max(0.0);
        self.text(
            [x, text_y_centered(rect, px)],
            text,
            color,
            px,
            max_width,
            z,
        );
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
        let clean = |c: Color| Color(clean_color(c.0));
        let outline = (clean(look.border), look.border_width);
        self.outlined(rect, clean(look.fill), outline, self.theme.radius_sm, z);
        if rect[2] > 6.0 && !label.is_empty() {
            let pad = ((rect[2] - approx_text_width(label, font_px)).max(0.0) * 0.5)
                .max(4.0)
                .min(rect[2] * 0.5);
            let pos = [rect[0] + pad, text_y_centered(rect, font_px)];
            let max_width = (rect[2] - 8.0).max(0.0);
            self.text(pos, label, clean(look.text), font_px, max_width, z + 0.04);
        }
        self.hit(id, rect);
    }

    /// The `Rst` button a changed row shows at its right edge.
    fn reset_button(&mut self, rect: [f32; 4], id: &str) {
        let t = self.theme;
        let look = Look::new(t.bg_panel, t.border_subtle, 1.0, t.text_muted);
        self.button(rect, "Rst", id, look, self.tiny_px, 0.16);
    }

    /// A small category tag at `pos`; returns its width.
    fn badge(&mut self, [x, y]: [f32; 2], label: &str) -> f32 {
        let (t, px) = (self.theme, self.tiny_px);
        let w = approx_text_width(label, px) + 10.0;
        if let Some(tag) = self.clip([x, y, w, 16.0]) {
            self.outlined(
                tag,
                t.bg_bar,
                (t.border_subtle.with_alpha(0.6), 1.0),
                3.0,
                0.14,
            );
            let pos = [tag[0] + 5.0, text_y_centered(tag, px)];
            self.text(pos, label, t.text_muted, px, (tag[2] - 6.0).max(0.0), 0.18);
        }
        w
    }

    /// Draggable title bar: accent, title, unsaved pill, close button.
    fn header(&mut self, bar: [f32; 4], dirty: bool) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        self.bar(bar, t.bg_raised, 4 | 8);
        // The close button's hit box comes later, so it wins over the drag area.
        self.hit("settings:header", bar);
        let accent = [bar[0] + 12.0, bar[1] + 9.0, 4.0, (bar[3] - 18.0).max(4.0)];
        if let Some(accent) = self.clip(accent) {
            self.flat(accent, t.accent, 2.0, 0.1);
        }

        let title = "Stage Settings";
        let title_px = (self.font_px + 1.0).clamp(10.0, 19.0);
        let title_x = bar[0] + 24.0;
        let title_pos = [title_x, text_y_centered(bar, title_px)];
        let title_max = (bar[2] - 140.0).max(40.0);
        self.text(title_pos, title, t.text_primary, title_px, title_max, 0.12);

        if dirty && bar[2] > 280.0 {
            let x = title_x + approx_text_width(title, title_px) + 12.0;
            let w = approx_text_width("Unsaved", tiny_px) + 14.0;
            let h = (bar[3] - 14.0).max(16.0);
            if let Some(pill) = self.clip([x, bar[1] + (bar[3] - h) * 0.5, w, h]) {
                self.outlined(
                    pill,
                    t.accent.with_alpha(0.22),
                    (t.accent, 1.0),
                    t.radius_sm,
                    0.1,
                );
                let pos = [pill[0] + 7.0, text_y_centered(pill, tiny_px)];
                self.text(
                    pos,
                    "Unsaved",
                    t.accent,
                    tiny_px,
                    (pill[2] - 10.0).max(0.0),
                    0.14,
                );
            }
        }

        let size = (bar[3] - 12.0).clamp(18.0, 24.0);
        let close_x = bar[0] + bar[2] - size - 8.0;
        if bar[2] >= 460.0 {
            let hint = "drag bar to move";
            let w = approx_text_width(hint, tiny_px);
            let pos = [close_x - w - 12.0, text_y_centered(bar, tiny_px)];
            self.text(pos, hint, t.text_muted, tiny_px, w + 4.0, 0.12);
        }
        let close = [close_x, bar[1] + (bar[3] - size) * 0.5, size, size];
        let look = Look::new(t.bg_panel, t.border_subtle, 1.0, t.text_primary);
        self.button(close, "×", "settings:close", look, self.font_px, 0.14);
    }

    /// Category rail: a tab per category, then key hints where there is room.
    fn sidebar(&mut self, rail: [f32; 4], tabs: &[SettingsTabItem]) {
        const PAD: f32 = 10.0;
        const TAB_H: f32 = 38.0;
        let (t, tiny_px) = (self.theme, self.tiny_px);
        self.flat(rail, t.bg_bar.with_alpha(1.0), 0.0, 0.04);
        if let Some(divider) = self.clip([rail[0] + rail[2] - 1.0, rail[1], 1.0, rail[3]]) {
            self.flat(divider, t.border_subtle, 0.0, 0.08);
        }

        let mut y = rail[1] + PAD;
        let tab_w = (rail[2] - PAD * 2.0 - 1.0).max(0.0);
        for tab in tabs {
            if y + TAB_H > rail[1] + rail[3] - PAD {
                break;
            }
            if let Some(rect) = self.clip([rail[0] + PAD, y, tab_w, TAB_H]) {
                self.tab(rect, tab);
                y += TAB_H + 6.0;
            }
        }

        let hint_y = rail[1] + rail[3] - 48.0;
        if hint_y > y + 8.0 && rail[2] > 90.0 {
            let max_width = (rail[2] - PAD * 2.0).max(0.0);
            let hints = ["/: search", "Wheel: scroll", "Esc: clear/close"];
            for (i, hint) in hints.into_iter().enumerate() {
                let pos = [rail[0] + PAD, hint_y + i as f32 * (tiny_px + 4.0)];
                self.text(
                    pos,
                    hint,
                    t.text_muted.with_alpha(0.75),
                    tiny_px,
                    max_width,
                    0.12,
                );
            }
        }
    }

    /// One category tab: label, row count, and a marker when active.
    fn tab(&mut self, rect: [f32; 4], tab: &SettingsTabItem) {
        let (t, small_px) = (self.theme, self.small_px);
        let (fill, outline, label_color, count_color) = if tab.active {
            (
                t.bg_selected,
                (t.border_focused, 1.5),
                t.text_primary,
                t.accent,
            )
        } else {
            let outline = (t.border_subtle.with_alpha(0.5), 1.0);
            (
                t.bg_raised.with_alpha(0.55),
                outline,
                t.text_muted,
                t.text_muted,
            )
        };
        self.outlined(rect, fill, outline, t.radius_sm, 0.1);
        if tab.active {
            let marker = [rect[0] + 2.0, rect[1] + 6.0, 3.0, (rect[3] - 12.0).max(4.0)];
            if let Some(marker) = self.clip(marker) {
                self.flat(marker, t.accent, 1.5, 0.14);
            }
        }

        let count = tab.count.to_string();
        let count_w = approx_text_width(&count, self.tiny_px) + 10.0;
        let pos = [rect[0] + 10.0, text_y_centered(rect, small_px)];
        let label_max = (rect[2] - count_w - 18.0).max(16.0);
        self.text(pos, &tab.label, label_color, small_px, label_max, 0.16);
        let count_h = 18.0_f32.min(rect[3] - 8.0);
        let count_x = rect[0] + rect[2] - count_w - 6.0;
        let count_y = rect[1] + (rect[3] - count_h) * 0.5;
        if let Some(badge) = self.clip([count_x, count_y, count_w, count_h]) {
            self.flat(badge, t.bg_panel.with_alpha(0.75), t.radius_sm, 0.14);
            self.centered(badge, &count, count_color, 4.0, 0.18);
        }
        self.hit(format!("settings:tab:{}", tab.id), rect);
    }

    /// Right pane: search bar, section header, recorder, then GPU-clipped pixel-scrolled rows.
    fn content(&mut self, pane: [f32; 4], model: &SettingsModel) {
        self.flat(pane, self.theme.bg_panel.with_alpha(1.0), 0.0, 0.04);
        let x = pane[0] + CONTENT_PAD;
        let w = (pane[2] - CONTENT_PAD * 2.0).max(0.0);
        let mut y = pane[1] + CONTENT_PAD;
        let bottom = pane[1] + pane[3] - CONTENT_PAD;

        let (recorder, total) = match &model.pane {
            SettingsPaneContent::Keybindings { recorder, rows } => (recorder.as_ref(), rows.len()),
            SettingsPaneContent::Properties { rows } => (None, rows.len()),
            SettingsPaneContent::SearchResults { recorder, rows } => {
                (recorder.as_ref(), rows.len())
            }
        };
        let is_search = matches!(model.pane, SettingsPaneContent::SearchResults { .. });
        let grouped = show_subsection_headers(model);

        if y + SEARCH_BAR_H <= bottom && w > 40.0 {
            self.search_bar([x, y, w, SEARCH_BAR_H], &model.search);
            y += SEARCH_BAR_H + CONTENT_GAP;
        }
        if y + SECTION_HEADER_H <= bottom && w > 20.0 {
            self.section_header([x, y, w, SECTION_HEADER_H], model, total);
            y += SECTION_HEADER_H + CONTENT_GAP;
        }
        if let Some(recorder) = recorder {
            if y + RECORDER_BANNER_H <= bottom && w > 60.0 {
                self.recorder_banner([x, y, w, RECORDER_BANNER_H], recorder);
                y += RECORDER_BANNER_H + CONTENT_GAP;
            }
        }
        let vp_h = (bottom - y).max(0.0);
        if vp_h <= 2.0 || w <= 4.0 {
            return;
        }
        let Some(vp) = clip_to_bounds([x, y, w, vp_h], self.dl.size) else {
            return;
        };

        if total == 0 && (is_search || !model.search.query.trim().is_empty()) {
            self.no_matches(vp);
            return;
        }

        let (spans, content_height) = layout_pane_entries(model);
        let max_scroll = (content_height - vp[3]).max(0.0);
        let scroll = if model.scroll_px.is_finite() {
            model.scroll_px.clamp(0.0, max_scroll)
        } else {
            0.0
        };
        let has_scrollbar = max_scroll > 0.5 && vp[2] > SCROLLBAR_GUTTER_PX + 80.0;
        let row_w = (vp[2]
            - if has_scrollbar {
                SCROLLBAR_GUTTER_PX
            } else {
                0.0
            })
        .max(0.0);

        let first = spans.partition_point(|s| s.y1 <= scroll - 2.0);
        let max_y_local = scroll + vp[3] + 2.0;
        let end = first + spans[first..].partition_point(|s| s.y0 < max_y_local);
        let visible = &spans[first..end];

        self.begin_clip(vp, visible.len());
        for span in visible {
            let sy0 = vp[1] + span.y0 - scroll;
            let sh = (span.y1 - span.y0).max(0.0);
            let rect = [vp[0], sy0, row_w, sh];
            match &span.entry {
                LayoutEntry::Subheader(title) => {
                    self.subsection_header(rect, title);
                }
                LayoutEntry::Row(idx) => match &model.pane {
                    SettingsPaneContent::Keybindings { rows, .. } => {
                        self.keybind_row(rect, &rows[*idx], !grouped);
                    }
                    SettingsPaneContent::Properties { rows } => {
                        let row = &rows[*idx];
                        let picker = model.color_picker.as_ref().filter(|p| p.key == row.key);
                        self.property_row(rect, row, "", picker);
                    }
                    SettingsPaneContent::SearchResults { rows, .. } => match &rows[*idx] {
                        SettingsSearchItem::Keybind(row) => self.keybind_row(rect, row, true),
                        SettingsSearchItem::Property { category, row } => {
                            let picker = model.color_picker.as_ref().filter(|p| p.key == row.key);
                            self.property_row(rect, row, category, picker);
                        }
                    },
                },
            }
        }
        self.end_clip();

        if has_scrollbar {
            let bounds = self.dl.size;
            let _ = paint_scrollbar(
                &mut self.dl,
                vp,
                content_height,
                scroll,
                bounds,
                self.theme,
                0.28,
            );
        }
    }

    /// Calm uppercase muted subsection divider rendered inside the scrolled viewport.
    fn subsection_header(&mut self, rect: [f32; 4], title: &str) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        let heading = title.trim().to_ascii_uppercase();
        if heading.is_empty() || rect[2] <= 16.0 {
            return;
        }
        let label_w = approx_text_width(&heading, tiny_px);
        let max_w = (rect[2] - 8.0).max(0.0);
        self.text(
            [rect[0] + 2.0, text_y_centered(rect, tiny_px)],
            heading,
            t.text_muted.with_alpha(0.78),
            tiny_px,
            max_w,
            0.16,
        );
        let rule_x = rect[0] + label_w.min(max_w) + 10.0;
        let rule_w = (rect[0] + rect[2] - rule_x).max(0.0);
        if rule_w > 12.0 {
            let rule_y = rect[1] + rect[3] * 0.5;
            self.flat(
                [rule_x, rule_y, rule_w, 1.0],
                t.border_subtle.with_alpha(0.32),
                0.0,
                0.12,
            );
        }
    }

    /// Category title and subtitle, with a quiet right-aligned total item count when browsing.
    fn section_header(&mut self, rect: [f32; 4], model: &SettingsModel, total: usize) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        let [x, y, w, _] = rect;
        let filtering = !model.search.query.trim().is_empty();
        let count_text = (!filtering && total > 0).then(|| {
            if total == 1 {
                "1 item".to_owned()
            } else {
                format!("{total} items")
            }
        });
        let count_reserve = count_text
            .as_deref()
            .map_or(0.0, |c| approx_text_width(c, tiny_px) + 14.0);
        let title_max = (w - count_reserve).max(40.0);
        let title = &model.active_title;
        self.text(
            [x, y + 1.0],
            title,
            t.text_primary,
            self.font_px,
            title_max,
            0.12,
        );
        if !model.active_subtitle.is_empty() {
            let pos = [x, y + self.font_px + 3.0];
            self.text(
                pos,
                &model.active_subtitle,
                t.text_muted,
                tiny_px,
                title_max,
                0.12,
            );
        }
        if let Some(count) = count_text {
            let cw = approx_text_width(&count, tiny_px);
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

    /// Action bar: status line on the left, `Reset Tab`, `Reset All` and `Save` on the right.
    fn footer(&mut self, bar: [f32; 4], model: &SettingsModel) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        self.bar(bar, t.bg_bar, 1 | 2);
        let h = (bar[3] - 14.0).clamp(20.0, 28.0);
        let y = bar[1] + (bar[3] - h) * 0.5;
        let save_x = bar[0] + bar[2] - 72.0 - 12.0;
        let all_x = save_x - 84.0 - 8.0;
        let tab_x = all_x - 84.0 - 8.0;
        let quiet = Look::new(t.bg_raised, t.border_subtle, 1.0, t.text_muted);
        let save = Look::new(t.bg_selected, t.accent, 1.5, t.text_primary);
        self.button(
            [tab_x, y, 84.0, h],
            "Reset Tab",
            "settings:reset_tab",
            quiet,
            tiny_px,
            0.12,
        );
        self.button(
            [all_x, y, 84.0, h],
            "Reset All",
            "settings:reset_all",
            quiet,
            tiny_px,
            0.12,
        );
        self.button(
            [save_x, y, 72.0, h],
            "Save",
            "settings:save",
            save,
            self.small_px,
            0.12,
        );

        let status_max = (tab_x - bar[0] - 20.0).max(0.0);
        if status_max > 24.0 && !model.status_text.is_empty() {
            let color = match model.status_tone {
                SettingsStatusTone::Muted => t.text_muted,
                SettingsStatusTone::Success => t.accent,
                SettingsStatusTone::Error => t.border_urgent,
            };
            let pos = [bar[0] + 12.0, text_y_centered(bar, tiny_px)];
            self.text(pos, &model.status_text, color, tiny_px, status_max, 0.14);
        }
    }

    /// Search input with its clear and scope buttons and the match count.
    fn search_bar(&mut self, rect: [f32; 4], search: &SettingsSearchModel) {
        let Some(bar) = self.clip(rect) else {
            return;
        };
        let (t, small_px, tiny_px) = (self.theme, self.small_px, self.tiny_px);
        let outline = if search.focused {
            (t.border_focused, 1.5)
        } else {
            (t.border_subtle, 1.0)
        };
        self.outlined(bar, t.bg_bar.with_alpha(1.0), outline, t.radius_sm, 0.12);
        // The clear and scope buttons' hit boxes come later, so they win over the input.
        self.hit("settings:search:input", bar);

        let mut right = bar[0] + bar[2] - 6.0;
        let btn_h = (bar[3] - 8.0).clamp(16.0, 22.0);
        let btn_y = bar[1] + (bar[3] - btn_h) * 0.5;
        if !search.query.is_empty() {
            let look = Look::new(t.bg_raised, t.border_subtle, 1.0, t.text_primary);
            let clear = [right - btn_h, btn_y, btn_h, btn_h];
            self.button(clear, "×", "settings:search:clear", look, small_px, 0.18);
            right -= btn_h + 5.0;
        }
        let filtering = !search.query.trim().is_empty();
        if filtering {
            let look = if search.scope_all {
                Look::new(t.bg_selected, t.accent, 1.25, t.text_primary)
            } else {
                Look::new(t.bg_raised, t.border_subtle, 1.0, t.text_muted)
            };
            let scope = [right - 34.0, btn_y, 34.0, btn_h];
            self.button(
                scope,
                "All",
                "settings:search:scope_all",
                look,
                tiny_px,
                0.18,
            );
            right -= 34.0 + 8.0;
        }
        let (count, color, reserve) = if filtering {
            let none = search.match_count == 0;
            let count = format!("{} / {} matches", search.match_count, search.total_count);
            (count, if none { t.border_urgent } else { t.accent }, 90.0)
        } else {
            let count = format!("{} items", search.total_count);
            (count, t.text_muted.with_alpha(0.75), 180.0)
        };
        let count_w = approx_text_width(&count, tiny_px);
        if (filtering || search.total_count > 0) && right - count_w > bar[0] + reserve {
            let pos = [right - count_w, text_y_centered(bar, tiny_px)];
            self.text(pos, count, color, tiny_px, count_w + 4.0, 0.16);
            right -= count_w + 10.0;
        }
        self.search_input(bar, right, search);
    }

    /// The typed query with its caret, or the placeholder, ending before `right`.
    fn search_input(&mut self, bar: [f32; 4], right: f32, search: &SettingsSearchModel) {
        let (t, px) = (self.theme, self.small_px);
        let (mut x, y) = (bar[0] + 10.0, text_y_centered(bar, px));
        let room = (right - x - 4.0).max(0.0);
        if room <= 8.0 {
            return;
        }
        if !search.query.is_empty() {
            let caret = if search.focused { "|" } else { "" };
            let query = format!("{}{caret}", search.query);
            self.text([x, y], query, t.text_primary, px, room, 0.16);
            return;
        }
        if search.focused {
            self.text([x, y], "|", t.accent, px, 10.0, 0.16);
            x += 8.0;
        }
        let room = (right - x - 4.0).max(0.0);
        if room > 8.0 {
            let hint = "Search settings & keybindings... (/)";
            self.text([x, y], hint, t.text_muted, px, room, 0.16);
        }
    }

    /// Card shown in place of rows when a search finds nothing.
    fn no_matches(&mut self, area: [f32; 4]) {
        let h = 74.0_f32.min(area[3]);
        if h < 36.0 || area[2] < 80.0 {
            return;
        }
        let Some(card) = self.clip([area[0], area[1] + 6.0, area[2], h]) else {
            return;
        };
        let t = self.theme;
        let outline = (t.border_subtle.with_alpha(0.75), 1.0);
        self.outlined(
            card,
            t.bg_raised.with_alpha(0.65),
            outline,
            t.radius_sm,
            0.1,
        );
        let title = "No matching settings or keybindings";
        let advice = "Try another keyword or press Esc to clear search";
        for (line, dy, color, px, min_h) in [
            (title, 16.0, t.text_primary, self.small_px, 0.0),
            (advice, 38.0, t.text_muted, self.tiny_px, 56.0),
        ] {
            if card[3] >= min_h {
                let inset = (card[2] - approx_text_width(line, px)).max(0.0) * 0.5;
                let pos = [card[0] + inset.max(8.0), card[1] + dy];
                self.text(pos, line, color, px, (card[2] - 16.0).max(0.0), 0.16);
            }
        }
    }

    /// Live recording: what is being bound, its buttons, the held modifiers and the chord so far.
    fn recorder_banner(&mut self, rect: [f32; 4], rec: &SettingsRecorderModel) {
        const PAD: f32 = 10.0;
        const CAP_H: f32 = 28.0;
        let Some(banner) = self.clip(rect) else {
            return;
        };
        let (t, small_px, tiny_px) = (self.theme, self.small_px, self.tiny_px);
        self.outlined(
            banner,
            t.bg_selected.with_alpha(0.55),
            (t.accent, 1.5),
            t.radius_sm,
            0.15,
        );

        let top = banner[1] + 8.0;
        let mut right = banner[0] + banner[2] - PAD;
        let quiet = Look::new(t.bg_panel, t.border_subtle, 1.0, t.text_muted);
        let apply = Look::new(t.accent.with_alpha(0.32), t.accent, 1.5, t.text_primary);
        let buttons = [
            ("Cancel", "settings:kb:cancel", quiet),
            ("Unbind", "settings:kb:unbind", quiet),
            ("Apply", "settings:kb:confirm", apply),
        ];
        for (label, id, look) in &buttons[..if rec.can_confirm { 3 } else { 2 }] {
            self.button(
                [right - 58.0, top, 58.0, 22.0],
                label,
                id,
                *look,
                tiny_px,
                0.2,
            );
            right -= 58.0 + 6.0;
        }
        let heading = format!("RECORDING: {}", rec.action_label);
        let heading_max = (right - banner[0] - PAD).max(20.0);
        self.text(
            [banner[0] + PAD, top + 3.0],
            heading,
            t.accent,
            small_px,
            heading_max,
            0.22,
        );

        let y = banner[1] + 38.0;
        let mut x = banner[0] + PAD;
        let super_label = super_pill_label(cfg!(target_os = "macos"));
        for (label, held, w) in [
            ("Ctrl", rec.ctrl_held, 44.0),
            ("Alt", rec.alt_held, 38.0),
            ("Shift", rec.shift_held, 48.0),
            (super_label, rec.super_held, 52.0),
        ] {
            let (fill, outline, color) = if held {
                (t.accent.with_alpha(0.34), (t.accent, 1.5), t.text_primary)
            } else {
                let outline = (t.border_subtle.with_alpha(0.7), 1.0);
                (t.bg_panel, outline, t.text_muted.with_alpha(0.65))
            };
            if let Some(cap) = self.clip([x, y, w, CAP_H]) {
                self.outlined(cap, fill, outline, t.radius_sm, 0.2);
                self.centered(cap, label, color, 6.0, 0.24);
            }
            x += w + 5.0;
        }

        let chord_w = (banner[0] + banner[2] - PAD - x - 4.0).max(0.0);
        if chord_w <= 36.0 {
            return;
        }
        if let Some(chord) = self.clip([x + 4.0, y, chord_w, CAP_H]) {
            let has_key = rec.key_label.is_some();
            let any_held = rec.ctrl_held || rec.alt_held || rec.shift_held || rec.super_held;
            let outline = if has_key {
                (t.border_focused, 1.5)
            } else {
                (t.border_subtle, 1.0)
            };
            self.outlined(chord, t.bg_panel, outline, t.radius_sm, 0.2);
            let live = has_key || any_held;
            let color = if live { t.text_primary } else { t.text_muted };
            let pos = [chord[0] + 8.0, text_y_centered(chord, small_px)];
            let max_width = (chord[2] - 14.0).max(0.0);
            self.text(pos, &rec.live_preview, color, small_px, max_width, 0.24);
        }
    }

    /// One keybinding: optional group badge, label and description on the left, chord and reset on right.
    fn keybind_row(&mut self, rect: [f32; 4], row: &SettingsKeybindRow, show_group_badge: bool) {
        let (t, small_px, tiny_px) = (self.theme, self.small_px, self.tiny_px);
        let conflicts = row.conflict_label.is_some();
        let (fill, outline) = if row.recording {
            (t.bg_selected, (t.accent, 1.5))
        } else if conflicts {
            (t.border_urgent.with_alpha(0.14), (t.border_urgent, 1.25))
        } else {
            (
                t.bg_raised.with_alpha(0.82),
                (t.border_subtle.with_alpha(0.75), 1.0),
            )
        };
        self.outlined(rect, fill, outline, t.radius_sm, 0.1);

        let chord_w = (rect[2] * 0.30).clamp(112.0, 174.0);
        let h = 26.0_f32.min(rect[3] - 10.0);
        let y = rect[1] + (rect[3] - h) * 0.5;
        let reset_x = rect[0] + rect[2] - ROW_PAD - RESET_W;
        let chord_x = reset_x - 6.0 - chord_w;
        if row.modified {
            let id = format!("settings:kb:reset:{}", row.action_id);
            self.reset_button([reset_x, y, RESET_W, h], &id);
        }
        let look = if row.recording {
            Look::new(t.accent.with_alpha(0.28), t.accent, 1.25, t.text_primary)
        } else if conflicts {
            Look::new(t.bg_panel, t.border_urgent, 1.25, t.border_urgent)
        } else if row.modified {
            Look::new(
                t.bg_selected.with_alpha(0.75),
                t.border_focused,
                1.25,
                t.text_primary,
            )
        } else {
            Look::new(t.bg_panel, t.border_subtle, 1.0, t.text_primary)
        };
        let id = format!("settings:kb:rec:{}", row.action_id);
        self.button(
            [chord_x, y, chord_w, h],
            &row.binding,
            &id,
            look,
            tiny_px,
            0.16,
        );

        let left_w = (chord_x - rect[0] - ROW_PAD - 10.0).max(0.0);
        if left_w <= 24.0 {
            return;
        }
        let mut x = rect[0] + ROW_PAD;
        let top = rect[1] + 7.0;
        if show_group_badge && !row.group.is_empty() && left_w > 120.0 {
            x += self.badge([x, top], &row.group) + 6.0;
        }
        let label_max = (chord_x - x - 10.0).max(0.0);
        if label_max > 8.0 {
            self.text(
                [x, top + 1.0],
                &row.label,
                t.text_primary,
                small_px,
                label_max,
                0.18,
            );
        }
        let (detail, color) = match &row.conflict_label {
            Some(other) => (format!("Conflict with {other}"), t.border_urgent),
            None => (row.description.clone(), t.text_muted),
        };
        self.text(
            [rect[0] + ROW_PAD, rect[1] + 27.0],
            detail,
            color,
            tiny_px,
            left_w,
            0.18,
        );
    }

    /// One property: label and description on the left, its control and reset on the right.
    fn property_row(
        &mut self,
        rect: [f32; 4],
        row: &SettingsPropertyRow,
        category: &str,
        picker: Option<&SettingsColorPickerModel>,
    ) {
        let t = self.theme;
        let (editing, has_error) = row.value.edit_state();
        let (fill, outline) = if has_error {
            (t.border_urgent.with_alpha(0.12), (t.border_urgent, 1.5))
        } else if editing || picker.is_some() {
            (t.bg_selected.with_alpha(0.45), (t.border_focused, 1.5))
        } else {
            (
                t.bg_raised.with_alpha(0.82),
                (t.border_subtle.with_alpha(0.75), 1.0),
            )
        };
        self.outlined(rect, fill, outline, t.radius_sm, 0.1);

        let head_h = if picker.is_some() {
            PROPERTY_ROW_H.min(rect[3])
        } else {
            rect[3]
        };
        let w = 166.0_f32.min((rect[2] * 0.42).max(96.0));
        let h = 26.0_f32.min(head_h - 12.0);
        let y = rect[1] + (head_h - h) * 0.5;
        let reset_x = rect[0] + rect[2] - ROW_PAD - RESET_W;
        let x = reset_x - 6.0 - w;
        if row.modified {
            let id = format!("settings:prop:reset:{}", row.key);
            self.reset_button([reset_x, y, RESET_W, h], &id);
        }
        self.property_control([x, y, w, h], row);
        let left_w = (x - rect[0] - ROW_PAD - 10.0).max(0.0);
        if left_w > 24.0 {
            self.property_label([rect[0] + ROW_PAD, rect[1]], left_w, row, category);
        }
        if let Some(p) = picker {
            self.color_picker_tray([rect[0], rect[1] + head_h, rect[2], rect[3] - head_h], p);
        }
    }

    /// Inline HSV+A sliders and curated preset swatches expanded below a color property row.
    fn color_picker_tray(&mut self, area: [f32; 4], picker: &SettingsColorPickerModel) {
        if area[3] < 40.0 || area[2] < 120.0 {
            return;
        }
        let t = self.theme;
        let x0 = area[0] + ROW_PAD;
        let w = (area[2] - ROW_PAD * 2.0).max(40.0);
        // Subtle hairline divider between header and picker tray.
        if let Some(sep) = self.clip([x0, area[1], w, 1.0]) {
            self.flat(sep, t.border_subtle.with_alpha(0.45), 0.0, 0.14);
        }
        let [h_deg, sat, val] = picker.hsv;
        let alpha = clean_color(picker.rgba)[3];
        let label_w = 18.0;
        let readout_w = 40.0;
        let track_x = x0 + label_w;
        let track_w = (w - label_w - readout_w - 8.0).max(24.0);
        let row_h = 18.0;
        let slider_gap = 4.0;
        let mut y = area[1] + 8.0;
        let channels: [(char, &str, f32, String, usize); 4] = [
            (
                'h',
                "H",
                (h_deg / 360.0).clamp(0.0, 1.0),
                format!("{:.0}°", h_deg.round()),
                18,
            ),
            (
                's',
                "S",
                sat.clamp(0.0, 1.0),
                format!("{:.0}%", (sat * 100.0).round()),
                12,
            ),
            (
                'v',
                "V",
                val.clamp(0.0, 1.0),
                format!("{:.0}%", (val * 100.0).round()),
                12,
            ),
            (
                'a',
                "A",
                alpha.clamp(0.0, 1.0),
                format!("{:.0}%", (alpha * 100.0).round()),
                10,
            ),
        ];
        for (ch, lbl, frac, readout, segs) in channels {
            let track = [track_x, y + 3.0, track_w, row_h - 6.0];
            self.text(
                [x0, text_y_centered([x0, y, label_w, row_h], self.tiny_px)],
                lbl,
                t.text_muted,
                self.tiny_px,
                label_w,
                0.18,
            );
            let seg_w = track_w / segs as f32;
            for i in 0..segs {
                let u = (i as f32 + 0.5) / segs as f32;
                let rgb = match ch {
                    'h' => hsv_to_rgb_ui(u * 360.0, 0.85, 0.92),
                    's' => hsv_to_rgb_ui(h_deg, u, val.max(0.25)),
                    'v' => hsv_to_rgb_ui(h_deg, sat, u),
                    _ => {
                        let base = hsv_to_rgb_ui(h_deg, sat, val);
                        let bg = 0.14 * (1.0 - u);
                        [base[0] * u + bg, base[1] * u + bg, base[2] * u + bg]
                    }
                };
                if let Some(sr) =
                    self.clip([track_x + i as f32 * seg_w, track[1], seg_w + 0.5, track[3]])
                {
                    self.flat(sr, Color([rgb[0], rgb[1], rgb[2], 1.0]), 0.0, 0.15);
                }
            }
            self.outlined(
                track,
                Color([0.0; 4]),
                (t.border_subtle.with_alpha(0.7), 1.0),
                2.0,
                0.16,
            );
            // Knob indicator.
            let kx = (track_x + frac * track_w - 2.5).clamp(track_x, track_x + track_w - 5.0);
            if let Some(knob) = self.clip([kx, track[1] - 2.0, 5.0, track[3] + 4.0]) {
                self.outlined(
                    knob,
                    t.text_primary,
                    (t.bg_bar.with_alpha(1.0), 1.0),
                    2.0,
                    0.22,
                );
            }
            self.hit(
                format!("settings:color:{}:{ch}", picker.key),
                [track_x, y, track_w, row_h],
            );
            self.text(
                [
                    track_x + track_w + 6.0,
                    text_y_centered([0.0, y, readout_w, row_h], self.tiny_px),
                ],
                readout,
                t.text_muted,
                self.tiny_px,
                readout_w,
                0.18,
            );
            y += row_h + slider_gap;
        }
        // Quick preset swatches row (1 tap to test backgrounds & accents).
        const SWATCHES: [&str; 10] = [
            "0d1017", "111827", "18181b", "1c1917", "0f1f1a", "1e1b2e", "e8edf7", "75b3f2",
            "f57057", "f2b046",
        ];
        let sw_y = y + 4.0;
        let sw_h = 18.0;
        let sw_gap = 6.0;
        let sw_w =
            ((w - sw_gap * (SWATCHES.len() as f32 - 1.0)) / SWATCHES.len() as f32).clamp(8.0, 28.0);
        for (i, hex) in SWATCHES.iter().enumerate() {
            let sx = x0 + i as f32 * (sw_w + sw_gap);
            if sx + sw_w > x0 + w + 0.5 {
                break;
            }
            let rgb = parse_hex6_rgb(hex);
            if let Some(rect) = self.clip([sx, sw_y, sw_w, sw_h]) {
                self.outlined(
                    rect,
                    Color([rgb[0], rgb[1], rgb[2], 1.0]),
                    (t.border_subtle.with_alpha(0.8), 1.0),
                    3.0,
                    0.16,
                );
                self.hit(format!("settings:color:{}:swatch:{hex}", picker.key), rect);
            }
        }
    }

    /// A toggle, a `< value >` or `- value +` stepper, or a color swatch with its hex field.
    fn property_control(&mut self, rect: [f32; 4], row: &SettingsPropertyRow) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        let [x, y, w, h] = rect;
        let id = |verb: &str| format!("settings:prop:{verb}:{}", row.key);
        let (editing, has_error) = row.value.edit_state();
        let (border, border_width) = if has_error {
            (t.border_urgent, 1.5)
        } else if editing {
            (t.accent, 1.5)
        } else {
            (t.border_subtle, 1.0)
        };
        let field = Look::new(t.bg_panel, border, border_width, t.text_primary);
        match &row.value {
            SettingsPropertyValue::Bool { value } => {
                let (label, look) = if *value {
                    (
                        "ON",
                        Look::new(t.bg_selected, t.accent, 1.5, t.text_primary),
                    )
                } else {
                    (
                        "OFF",
                        Look::new(t.bg_panel, t.border_subtle, 1.0, t.text_muted),
                    )
                };
                let toggle_w = 74.0_f32.min(w);
                let toggle = [x + w - toggle_w, y, toggle_w, h];
                self.button(toggle, label, &id("toggle"), look, tiny_px, 0.16);
            }
            SettingsPropertyValue::Enum { value } => {
                let parts = [
                    ("<", id("prev")),
                    (value.as_str(), id("next")),
                    (">", id("next")),
                ];
                self.stepper(rect, parts, field, tiny_px);
            }
            SettingsPropertyValue::Float { display, unit, .. } => {
                let suffix = if editing { "|" } else { unit };
                let value = format!("{display}{suffix}");
                let parts = [
                    ("-", id("dec")),
                    (value.as_str(), id("edit")),
                    ("+", id("inc")),
                ];
                self.stepper(rect, parts, field, self.small_px);
            }
            SettingsPropertyValue::Color { rgba, hex, .. } => {
                const SWATCH_W: f32 = 28.0;
                if let Some(swatch) = self.clip([x, y, SWATCH_W, h]) {
                    let fill = Color(clean_color(*rgba));
                    self.outlined(swatch, fill, (t.border_subtle, 1.25), t.radius_sm, 0.16);
                    self.hit(id("picker"), swatch);
                }
                let value = format!("{hex}{}", if editing { "|" } else { "" });
                let hex_w = (w - SWATCH_W - 6.0).max(40.0);
                let hex_rect = [x + SWATCH_W + 6.0, y, hex_w, h];
                self.button(hex_rect, &value, &id("edit"), field, tiny_px, 0.16);
            }
        }
    }

    /// Three `(label, hit id)` buttons: a step, the value styled as `field`, a step.
    fn stepper(
        &mut self,
        [x, y, w, h]: [f32; 4],
        [less, value, more]: [(&str, String); 3],
        field: Look,
        step_px: f32,
    ) {
        const STEP_W: f32 = 24.0;
        let t = self.theme;
        let step = Look::new(t.bg_panel, t.border_subtle, 1.0, t.text_primary);
        let value_w = (w - STEP_W * 2.0 - 8.0).max(24.0);
        let more_x = x + STEP_W + value_w + 8.0;
        self.button([x, y, STEP_W, h], less.0, &less.1, step, step_px, 0.16);
        let value_rect = [x + STEP_W + 4.0, y, value_w, h];
        self.button(value_rect, value.0, &value.1, field, self.tiny_px, 0.16);
        self.button([more_x, y, STEP_W, h], more.0, &more.1, step, step_px, 0.16);
    }

    /// Changed dot, category tag and label, with the description below.
    fn property_label(
        &mut self,
        [left, top]: [f32; 2],
        width: f32,
        row: &SettingsPropertyRow,
        category: &str,
    ) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        let (mut x, mut room, mut color) = (left, width, t.text_primary);
        if row.modified {
            if let Some(dot) = self.clip([x, top + 11.0, 5.0, 5.0]) {
                self.flat(dot, t.accent, 2.5, 0.18);
            }
            x += 9.0;
            room = (room - 9.0).max(0.0);
            color = t.accent;
        }
        if !category.is_empty() && room > 110.0 {
            let tag_w = self.badge([x, top + 7.0], category);
            x += tag_w + 6.0;
            room = (room - tag_w - 6.0).max(0.0);
        }
        self.text([x, top + 8.0], &row.label, color, self.small_px, room, 0.18);
        self.text(
            [left, top + 28.0],
            &row.description,
            t.text_muted,
            tiny_px,
            width,
            0.18,
        );
    }
}

/// Platform-appropriate ASCII label for the 4th live modifier keycap pill
/// (`"Cmd"` on macOS, `"Super"` on Linux and other platforms).
#[must_use]
pub const fn super_pill_label(is_macos: bool) -> &'static str {
    if is_macos {
        "Cmd"
    } else {
        "Super"
    }
}

#[cfg(test)]
mod tests {
    use crate::plugin_wire::validate_draw_list;

    use super::*;

    fn sample_tabs(active: &str) -> Vec<SettingsTabItem> {
        vec![
            SettingsTabItem {
                id: "keybindings".to_owned(),
                label: "Keybindings".to_owned(),
                count: 38,
                active: active == "keybindings",
            },
            SettingsTabItem {
                id: "colors".to_owned(),
                label: "Colors & Theme".to_owned(),
                count: 13,
                active: active == "colors",
            },
            SettingsTabItem {
                id: "geometry".to_owned(),
                label: "Geometry".to_owned(),
                count: 15,
                active: active == "geometry",
            },
            SettingsTabItem {
                id: "behavior".to_owned(),
                label: "Behavior".to_owned(),
                count: 11,
                active: active == "behavior",
            },
        ]
    }

    #[test]
    fn keybindings_tab_with_live_recorder_passes_validation_and_exposes_hit_boxes() {
        let model = SettingsModel {
            tabs: sample_tabs("keybindings"),
            active_title: "Keybindings".to_owned(),
            active_subtitle: "Click any shortcut to record".to_owned(),
            search: SettingsSearchModel::default(),
            pane: SettingsPaneContent::Keybindings {
                recorder: Some(SettingsRecorderModel {
                    action_id: "toggle_dock".to_owned(),
                    action_label: "Toggle Dock Sidebar".to_owned(),
                    ctrl_held: true,
                    alt_held: true,
                    shift_held: true,
                    super_held: true,
                    key_label: Some("D".to_owned()),
                    live_preview: "Ctrl + Alt + Shift + Super + D".to_owned(),
                    can_confirm: true,
                }),
                rows: vec![
                    SettingsKeybindRow {
                        action_id: "toggle_dock".to_owned(),
                        group: "Stage".to_owned(),
                        label: "Toggle Dock Sidebar".to_owned(),
                        description: "Collapse or expand the Stage dock sidebar".to_owned(),
                        binding: "Ctrl + Alt + Shift + Super + D".to_owned(),
                        modified: true,
                        recording: true,
                        conflict_label: None,
                    },
                    SettingsKeybindRow {
                        action_id: "toggle_minimap".to_owned(),
                        group: "Stage".to_owned(),
                        label: "Toggle Minimap".to_owned(),
                        description: "Show or hide minimap".to_owned(),
                        binding: "Super+M".to_owned(),
                        modified: false,
                        recording: false,
                        conflict_label: Some("Toggle Dock Sidebar".to_owned()),
                    },
                ],
            },
            color_picker: None,
            scroll_px: 0.0,
            dirty: true,
            status_text: "Unsaved changes".to_owned(),
            status_tone: SettingsStatusTone::Muted,
        };

        let theme = ThemeTokens::dark();
        let dl = build_settings(&model, SETTINGS_DEFAULT_SIZE, &theme);
        validate_draw_list(&dl).expect("keybindings settings draw list valid");

        // Verify key hit boxes exist and close wins over header drag bar.
        for id in [
            "settings:header",
            "settings:close",
            "settings:tab:keybindings",
            "settings:tab:colors",
            "settings:kb:confirm",
            "settings:kb:unbind",
            "settings:kb:cancel",
            "settings:kb:rec:toggle_dock",
            "settings:kb:reset:toggle_dock",
            "settings:save",
            "settings:reset_tab",
            "settings:reset_all",
        ] {
            assert!(
                dl.hit_boxes.iter().any(|hb| hb.id == id),
                "missing hit box '{id}'"
            );
        }
        let close_hb = dl
            .hit_boxes
            .iter()
            .find(|hb| hb.id == "settings:close")
            .unwrap();
        assert_eq!(
            dl.hit_test(
                close_hb.rect[0] + close_hb.rect[2] * 0.5,
                close_hb.rect[1] + close_hb.rect[3] * 0.5
            ),
            Some("settings:close")
        );
        // Live preview text and all 4 modifier pill labels are rendered.
        let on_macos = cfg!(target_os = "macos");
        for needle in [
            "Ctrl",
            "Alt",
            "Shift",
            super_pill_label(on_macos),
            "Ctrl + Alt + Shift + Super + D",
        ] {
            assert!(
                dl.texts.iter().any(|t| t.text == needle),
                "missing live recording text '{needle}'"
            );
        }
    }

    #[test]
    fn properties_tab_renders_all_widget_kinds_and_slices_scroll_cleanly() {
        let rows = vec![
            SettingsPropertyRow {
                key: "theme_preset".to_owned(),
                section: "Theme & Canvas".to_owned(),
                label: "Theme Preset".to_owned(),
                description: "Base palette".to_owned(),
                value: SettingsPropertyValue::Enum {
                    value: "Dark".to_owned(),
                },
                modified: false,
            },
            SettingsPropertyRow {
                key: "theme.accent".to_owned(),
                section: "Theme & Canvas".to_owned(),
                label: "Accent Color".to_owned(),
                description: "Primary highlight".to_owned(),
                value: SettingsPropertyValue::Color {
                    rgba: [0.42, 0.74, 1.0, 1.0],
                    hex: "#6bbdff".to_owned(),
                    editing: true,
                    has_error: false,
                },
                modified: true,
            },
            SettingsPropertyRow {
                key: "wm.gap".to_owned(),
                section: "Tiling & Chrome".to_owned(),
                label: "Column Gap".to_owned(),
                description: "Space between columns".to_owned(),
                value: SettingsPropertyValue::Float {
                    display: "12".to_owned(),
                    unit: "px".to_owned(),
                    editing: false,
                    has_error: false,
                },
                modified: true,
            },
            SettingsPropertyRow {
                key: "anim.enabled".to_owned(),
                section: "Navigation & Animations".to_owned(),
                label: "Animations Enabled".to_owned(),
                description: "Smooth easing".to_owned(),
                value: SettingsPropertyValue::Bool { value: true },
                modified: false,
            },
        ];

        let model = SettingsModel {
            tabs: sample_tabs("colors"),
            active_title: "Colors & Theme".to_owned(),
            active_subtitle: "Palette and theme colors".to_owned(),
            search: SettingsSearchModel::default(),
            pane: SettingsPaneContent::Properties { rows },
            color_picker: None,
            scroll_px: 0.0,
            dirty: false,
            status_text: "Saved to stage.json".to_owned(),
            status_tone: SettingsStatusTone::Success,
        };

        let theme = ThemeTokens::dark();
        let dl = build_settings(&model, SETTINGS_DEFAULT_SIZE, &theme);
        validate_draw_list(&dl).expect("properties settings draw list valid");
        for id in [
            "settings:prop:prev:theme_preset",
            "settings:prop:next:theme_preset",
            "settings:prop:edit:theme.accent",
            "settings:prop:reset:theme.accent",
            "settings:prop:dec:wm.gap",
            "settings:prop:edit:wm.gap",
            "settings:prop:inc:wm.gap",
            "settings:prop:toggle:anim.enabled",
        ] {
            assert!(
                dl.hit_boxes.iter().any(|hb| hb.id == id),
                "missing property hit box '{id}'"
            );
        }

        // Degenerate / tiny sizes never produce invalid NaN/negative geometry.
        for tiny in [(0.0, 0.0), (80.0, 80.0), (320.0, 240.0), (f32::NAN, 400.0)] {
            let tiny_dl = build_settings(&model, tiny, &theme);
            validate_draw_list(&tiny_dl).expect("tiny size must still validate");
        }
    }

    #[test]
    fn settings_shell_and_pane_backgrounds_are_opaque_and_preserve_theme_rgb() {
        let model = SettingsModel {
            tabs: sample_tabs("behavior"),
            active_title: "Behavior & Dock".to_owned(),
            active_subtitle: "Dock and behavior".to_owned(),
            search: SettingsSearchModel::default(),
            pane: SettingsPaneContent::Properties { rows: Vec::new() },
            color_picker: None,
            scroll_px: 0.0,
            dirty: false,
            status_text: "Config: stage.json".to_owned(),
            status_tone: SettingsStatusTone::Muted,
        };
        for theme in [
            ThemeTokens::dark(),
            ThemeTokens::high_contrast(),
            ThemeTokens::warm(),
        ] {
            let dl = build_settings(&model, SETTINGS_DEFAULT_SIZE, &theme);
            validate_draw_list(&dl).expect("opaque settings draw list valid");
            // Outer card (`z == 0.0`) and pane backgrounds (`z <= 0.05`) must all have alpha == 1.0.
            let shell_rects: Vec<&UiRect> = dl.rects.iter().filter(|r| r.z <= 0.05).collect();
            assert!(
                shell_rects.len() >= 5,
                "expected outer card + header + sidebar + content + footer shell rects"
            );
            for r in &shell_rects {
                assert!(
                    (r.fill[3] - 1.0).abs() < 1e-6,
                    "settings shell rect {:?} (z={}) must be fully opaque, got alpha={}",
                    r.rect,
                    r.z,
                    r.fill[3]
                );
            }
            assert_eq!(shell_rects[0].fill[0..3], theme.bg_panel.0[0..3]);
        }
    }

    #[test]
    fn super_pill_label_matches_platform_conventions() {
        assert_eq!(super_pill_label(true), "Cmd");
        assert_eq!(super_pill_label(false), "Super");
    }

    #[test]
    fn search_results_and_empty_search_state_render_and_validate_cleanly() {
        let theme = ThemeTokens::dark();
        let active_model = SettingsModel {
            tabs: sample_tabs(""),
            active_title: "Search Results".to_owned(),
            active_subtitle: "Matching across all categories".to_owned(),
            search: SettingsSearchModel {
                query: "dock".to_owned(),
                focused: true,
                scope_all: true,
                match_count: 2,
                total_count: 82,
            },
            pane: SettingsPaneContent::SearchResults {
                recorder: None,
                rows: vec![
                    SettingsSearchItem::Keybind(SettingsKeybindRow {
                        action_id: "toggle_dock".to_owned(),
                        group: "Stage".to_owned(),
                        label: "Toggle Dock Sidebar".to_owned(),
                        description: "Collapse or expand the Stage dock sidebar".to_owned(),
                        binding: "Super+B".to_owned(),
                        modified: false,
                        recording: false,
                        conflict_label: None,
                    }),
                    SettingsSearchItem::Property {
                        category: "Behavior".to_owned(),
                        row: SettingsPropertyRow {
                            key: "dock.width".to_owned(),
                            section: "Dock Sidebar".to_owned(),
                            label: "Dock Sidebar Width".to_owned(),
                            description: "Expanded width of the Stage dock sidebar".to_owned(),
                            value: SettingsPropertyValue::Float {
                                display: "240".to_owned(),
                                unit: "px".to_owned(),
                                editing: false,
                                has_error: false,
                            },
                            modified: false,
                        },
                    },
                ],
            },
            color_picker: None,
            scroll_px: 0.0,
            dirty: false,
            status_text: "Config: stage.json".to_owned(),
            status_tone: SettingsStatusTone::Muted,
        };
        let dl = build_settings(&active_model, SETTINGS_DEFAULT_SIZE, &theme);
        validate_draw_list(&dl).expect("active search draw list valid");
        for id in [
            "settings:search:input",
            "settings:search:scope_all",
            "settings:search:clear",
            "settings:kb:rec:toggle_dock",
            "settings:prop:inc:dock.width",
        ] {
            assert!(
                dl.hit_boxes.iter().any(|hb| hb.id == id),
                "missing search hit box '{id}'"
            );
        }
        // Clear button wins hit-testing over the search input bar.
        let clear_hb = dl
            .hit_boxes
            .iter()
            .find(|hb| hb.id == "settings:search:clear")
            .unwrap();
        assert_eq!(
            dl.hit_test(
                clear_hb.rect[0] + clear_hb.rect[2] * 0.5,
                clear_hb.rect[1] + clear_hb.rect[3] * 0.5
            ),
            Some("settings:search:clear")
        );
        assert!(dl.texts.iter().any(|t| t.text == "dock|"));
        assert!(dl.texts.iter().any(|t| t.text == "2 / 82 matches"));

        // Empty search state renders friendly empty notice and validates cleanly.
        let empty_model = SettingsModel {
            search: SettingsSearchModel {
                query: "zzzznope".to_owned(),
                focused: true,
                scope_all: true,
                match_count: 0,
                total_count: 82,
            },
            pane: SettingsPaneContent::SearchResults {
                recorder: None,
                rows: Vec::new(),
            },
            ..active_model
        };
        let empty_dl = build_settings(&empty_model, SETTINGS_DEFAULT_SIZE, &theme);
        validate_draw_list(&empty_dl).expect("empty search draw list valid");
        assert!(empty_dl
            .texts
            .iter()
            .any(|t| t.text == "No matching settings or keybindings"));
        assert!(empty_dl.texts.iter().any(|t| t.text == "0 / 82 matches"));
    }

    #[test]
    fn settings_clip_region_emits_subsection_headers_scrollbar_and_clips_hit_boxes() {
        let theme = ThemeTokens::dark();
        let mut rows = Vec::new();
        for i in 0..16 {
            rows.push(SettingsPropertyRow {
                key: format!("prop.{i}"),
                section: if i < 8 {
                    "First Group".to_owned()
                } else {
                    "Second Group".to_owned()
                },
                label: format!("Setting {i}"),
                description: format!("Description {i}"),
                value: SettingsPropertyValue::Bool { value: i % 2 == 0 },
                modified: false,
            });
        }
        let mut model = SettingsModel {
            tabs: sample_tabs("colors"),
            active_title: "Colors & Theme".to_owned(),
            active_subtitle: "Grouped properties".to_owned(),
            search: SettingsSearchModel::default(),
            pane: SettingsPaneContent::Properties { rows },
            color_picker: None,
            scroll_px: 0.0,
            dirty: false,
            status_text: String::new(),
            status_tone: SettingsStatusTone::Muted,
        };
        let metrics = settings_list_metrics(&model, SETTINGS_DEFAULT_SIZE, &theme);
        assert!(metrics.max_scroll_px > 200.0);

        let dl_top = build_settings(&model, SETTINGS_DEFAULT_SIZE, &theme);
        validate_draw_list(&dl_top).expect("top settings draw list valid");
        assert!(
            dl_top.clips[0]
                .texts
                .iter()
                .any(|t| t.text == "FIRST GROUP"),
            "expected uppercase subsection header inside clip at scroll=0"
        );

        model.scroll_px = 37.5; // Mid-row pixel scroll (culls FIRST GROUP above viewport)
        let dl = build_settings(&model, SETTINGS_DEFAULT_SIZE, &theme);
        validate_draw_list(&dl).expect("mid-scroll settings draw list valid");
        assert_eq!(
            dl.clips.len(),
            1,
            "expected 1 UiClipRegion for settings list"
        );
        let clip = &dl.clips[0];
        assert_eq!(clip.rect, metrics.viewport_rect);
        assert!(
            !clip.texts.iter().any(|t| t.text == "FIRST GROUP"),
            "scrolled-past header should be culled"
        );
        // Slim scrollbar emitted outside clip region, and no legacy pagination arrows.
        assert!(dl
            .rects
            .iter()
            .any(|r| (r.rect[2] - crate::scroll::SCROLLBAR_WIDTH_PX).abs() < 0.05));
        assert!(!dl
            .hit_boxes
            .iter()
            .any(|hb| hb.id == "settings:scroll_up" || hb.id == "settings:scroll_down"));
        // Every clipped property hit box stays strictly inside viewport_rect.
        let vp = metrics.viewport_rect;
        for hb in dl
            .hit_boxes
            .iter()
            .filter(|hb| hb.id.starts_with("settings:prop:"))
        {
            assert!(
                hb.rect[1] >= vp[1] - 0.01 && hb.rect[1] + hb.rect[3] <= vp[1] + vp[3] + 0.01,
                "hit box {} {:?} escaped viewport {:?}",
                hb.id,
                hb.rect,
                vp
            );
        }
    }
}
