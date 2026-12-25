//! Layout constants, frame geometry, and scrollable pane span calculation for Settings.

use super::model::{SettingsListMetrics, SettingsModel, SettingsPaneContent, SettingsSearchItem};
use crate::layout::clean_non_neg;
use crate::theme::ThemeTokens;

pub(super) const HEADER_H: f32 = 36.0;
pub(super) const FOOTER_H: f32 = 42.0;
pub(super) const CONTENT_PAD: f32 = 12.0;
pub(super) const CONTENT_GAP: f32 = 7.0;
pub(super) const SEARCH_BAR_H: f32 = 30.0;
pub(super) const SECTION_HEADER_H: f32 = 28.0;
pub(super) const RECORDER_BANNER_H: f32 = 76.0;
const LIST_PAD_Y: f32 = 4.0;
const SUBHEADER_H: f32 = 22.0;
const SUBHEADER_TOP_GAP: f32 = 10.0;
const KEYBIND_ROW_H: f32 = 48.0;
pub(super) const PROPERTY_ROW_H: f32 = 52.0;
const COLOR_PICKER_H: f32 = 122.0;
const ROW_GAP: f32 = 6.0;
pub(super) const ROW_PAD: f32 = 10.0;
pub(super) const RESET_W: f32 = 42.0;

#[derive(Clone, Debug)]
pub(super) enum LayoutEntry {
    Subheader(String),
    Row(usize),
}

#[derive(Clone, Debug)]
pub(super) struct LayoutSpan {
    pub(super) entry: LayoutEntry,
    pub(super) y0: f32,
    pub(super) y1: f32,
}

/// Shared outer chrome dimensions for both `build_settings` and `settings_list_metrics`.
#[derive(Clone, Copy)]
pub(super) struct SettingsFrame {
    pub(super) header_h: f32,
    pub(super) footer_h: f32,
    pub(super) sidebar_w: f32,
}

impl SettingsFrame {
    pub(super) fn compute(w: f32, h: f32) -> Self {
        Self {
            header_h: HEADER_H.min(h * 0.2),
            footer_h: FOOTER_H.min(h * 0.2),
            sidebar_w: (w * 0.23).clamp(124.0, 178.0).min(w * 0.42),
        }
    }
}

/// Vertical span accumulator for subsection headers and rows inside the right-hand list viewport.
struct PaneSpanBuilder {
    spans: Vec<LayoutSpan>,
    y: f32,
}

impl PaneSpanBuilder {
    fn new() -> Self {
        Self {
            spans: Vec::new(),
            y: LIST_PAD_Y,
        }
    }

    fn push_subheader(&mut self, title: &str) {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return;
        }
        if !self.spans.is_empty() {
            self.y += SUBHEADER_TOP_GAP;
        }
        let y1 = self.y + SUBHEADER_H;
        self.spans.push(LayoutSpan {
            entry: LayoutEntry::Subheader(trimmed.to_owned()),
            y0: self.y,
            y1,
        });
        self.y = y1 + ROW_GAP;
    }

    fn push_row(&mut self, idx: usize, height: f32) {
        let y1 = self.y + height;
        self.spans.push(LayoutSpan {
            entry: LayoutEntry::Row(idx),
            y0: self.y,
            y1,
        });
        self.y = y1 + ROW_GAP;
    }

    fn finish(self) -> (Vec<LayoutSpan>, f32) {
        let content_height = if self.spans.is_empty() {
            0.0
        } else {
            (self.y - ROW_GAP + LIST_PAD_Y).max(0.0)
        };
        (self.spans, content_height)
    }
}

pub(super) fn show_subsection_headers(model: &SettingsModel) -> bool {
    model.search.query.trim().is_empty()
        && matches!(
            model.pane,
            SettingsPaneContent::Keybindings { .. } | SettingsPaneContent::Properties { .. }
        )
}

pub(super) fn layout_pane_entries(model: &SettingsModel) -> (Vec<LayoutSpan>, f32) {
    let grouped = show_subsection_headers(model);
    let mut builder = PaneSpanBuilder::new();

    match &model.pane {
        SettingsPaneContent::Keybindings { rows, .. } => {
            if rows.is_empty() {
                return (builder.spans, 0.0);
            }
            let mut last_group = "";
            for (idx, row) in rows.iter().enumerate() {
                if grouped && row.group.trim() != last_group {
                    last_group = row.group.trim();
                    builder.push_subheader(last_group);
                }
                builder.push_row(idx, KEYBIND_ROW_H);
            }
        }
        SettingsPaneContent::Properties { rows } => {
            if rows.is_empty() {
                return (builder.spans, 0.0);
            }
            let mut last_section = "";
            let picker_key = model.color_picker.as_ref().map(|p| p.key.as_str());
            for (idx, row) in rows.iter().enumerate() {
                if grouped && row.section.trim() != last_section {
                    last_section = row.section.trim();
                    builder.push_subheader(last_section);
                }
                let extra_h = if picker_key == Some(row.key.as_str()) {
                    COLOR_PICKER_H
                } else {
                    0.0
                };
                builder.push_row(idx, PROPERTY_ROW_H + extra_h);
            }
        }
        SettingsPaneContent::SearchResults { rows, .. } => {
            if rows.is_empty() {
                return (builder.spans, 0.0);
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
                builder.push_row(idx, row_h);
            }
        }
    }

    builder.finish()
}

fn settings_viewport_rect(model: &SettingsModel, size: (f32, f32)) -> [f32; 4] {
    let (w, h) = (clean_non_neg(size.0), clean_non_neg(size.1));
    if w < 120.0 || h < 120.0 {
        return [0.0; 4];
    }
    let frame = SettingsFrame::compute(w, h);
    let body_h = (h - frame.header_h - frame.footer_h).max(0.0);
    let pane_x = frame.sidebar_w;
    let pane_w = (w - frame.sidebar_w).max(0.0);

    let x = pane_x + CONTENT_PAD;
    let inner_w = (pane_w - CONTENT_PAD * 2.0).max(0.0);
    let mut y = frame.header_h + CONTENT_PAD;
    let bottom = frame.header_h + body_h - CONTENT_PAD;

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
