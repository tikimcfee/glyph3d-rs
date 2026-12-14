//! Native floating two-pane Stage Settings window builder (zero `egui`).
//!
//! Renders a draggable, closable floating window inside Stage's HUD pass with left-hand category
//! tabs (`Keybindings`, `Colors & Theme`, `Geometry & Layout`, `Behavior & Dock`), a scrollable
//! row-sliced right-hand content pane (with live held-keys recording banner and typed property
//! controls), and a footer action bar (`Save`, `Reset Tab`, `Reset All`).

use serde::{Deserialize, Serialize};

use crate::draw::{UiDrawList, UiHitBox, UiRect, UiText};
use crate::layout::{clean_non_neg, find_rect, solve_layout, Align, Flow, LayoutNode, Size, Walk};
use crate::theme::ThemeTokens;

/// Default logical window size `(width, height)` for the floating Stage Settings window.
pub const SETTINGS_DEFAULT_SIZE: (f32, f32) = (780.0, 580.0);

const HEADER_H: f32 = 36.0;
const FOOTER_H: f32 = 42.0;
const CONTENT_PAD: f32 = 12.0;
const CONTENT_GAP: f32 = 7.0;
const SEARCH_BAR_H: f32 = 30.0;
const SECTION_HEADER_H: f32 = 28.0;
const RECORDER_BANNER_H: f32 = 76.0;
const KEYBIND_ROW_H: f32 = 48.0;
const PROPERTY_ROW_H: f32 = 52.0;
const ROW_GAP: f32 = 6.0;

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
        /// Short category badge shown beside the property label (e.g. `"Colors"`, `"Geometry"`, `"Behavior"`).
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

/// Complete view model rendered by [`build_settings`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingsModel {
    pub tabs: Vec<SettingsTabItem>,
    pub active_title: String,
    pub active_subtitle: String,
    #[serde(default)]
    pub search: SettingsSearchModel,
    pub pane: SettingsPaneContent,
    pub scroll_offset: usize,
    pub dirty: bool,
    pub status_text: String,
    pub status_tone: SettingsStatusTone,
}

#[inline]
fn approx_text_width(text: &str, font_px: f32) -> f32 {
    text.chars().count() as f32 * clean_non_neg(font_px) * 0.6
}

#[inline]
fn clean_finite(v: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

#[inline]
fn clean_rgba(c: [f32; 4]) -> [f32; 4] {
    c.map(|v| {
        if v.is_finite() {
            v.clamp(0.0, 1.0)
        } else {
            0.0
        }
    })
}

fn clip_to_bounds(rect: [f32; 4], bounds: (f32, f32)) -> Option<[f32; 4]> {
    let bw = clean_non_neg(bounds.0);
    let bh = clean_non_neg(bounds.1);
    if bw <= 0.0 || bh <= 0.0 {
        return None;
    }
    let x0 = clean_finite(rect[0]).clamp(0.0, bw);
    let y0 = clean_finite(rect[1]).clamp(0.0, bh);
    let x1 = (clean_finite(rect[0]) + clean_non_neg(rect[2])).clamp(0.0, bw);
    let y1 = (clean_finite(rect[1]) + clean_non_neg(rect[3])).clamp(0.0, bh);
    let w = x1 - x0;
    let h = y1 - y0;
    if w > 0.0 && h > 0.0 && w.is_finite() && h.is_finite() {
        Some([x0, y0, w, h])
    } else {
        None
    }
}

#[inline]
fn text_y_centered(rect: [f32; 4], font_px: f32) -> f32 {
    rect[1] + ((rect[3] - clean_non_neg(font_px)).max(0.0) * 0.5)
}

#[inline]
fn safe_radius(radius: f32, rect: [f32; 4]) -> f32 {
    clean_non_neg(radius).min(rect[2] * 0.5).min(rect[3] * 0.5)
}

#[inline]
fn safe_border(border_width: f32, rect: [f32; 4]) -> f32 {
    clean_non_neg(border_width)
        .min(rect[2] * 0.5)
        .min(rect[3] * 0.5)
}

/// Compute how many rows fit inside the right-hand scrollable list pane for a given window `size`.
#[must_use]
pub fn settings_visible_rows(size: (f32, f32), is_keybinds: bool, recording: bool) -> usize {
    let h = clean_non_neg(size.1);
    let header_h = HEADER_H.min(h * 0.2);
    let footer_h = FOOTER_H.min(h * 0.2);
    let body_h = (h - header_h - footer_h).max(0.0);
    let banner_cost = if recording {
        RECORDER_BANNER_H + CONTENT_GAP
    } else {
        0.0
    };
    let list_h = (body_h
        - CONTENT_PAD * 2.0
        - SEARCH_BAR_H
        - CONTENT_GAP
        - SECTION_HEADER_H
        - CONTENT_GAP
        - banner_cost)
        .max(0.0);
    let row_h = if is_keybinds {
        KEYBIND_ROW_H
    } else {
        PROPERTY_ROW_H
    };
    if list_h < row_h {
        0
    } else {
        ((list_h + ROW_GAP) / (row_h + ROW_GAP)).floor() as usize
    }
}

#[derive(Clone, Copy)]
struct ButtonStyle {
    fill: [f32; 4],
    border: [f32; 4],
    text: [f32; 4],
    border_width: f32,
    radius: f32,
    font_px: f32,
    z: f32,
}

fn push_button(dl: &mut UiDrawList, rect: [f32; 4], label: &str, hit_id: &str, style: ButtonStyle) {
    dl.rects.push(UiRect {
        rect,
        fill: clean_rgba(style.fill),
        border: clean_rgba(style.border),
        border_width: safe_border(style.border_width, rect),
        radius: safe_radius(style.radius, rect),
        corners: 0,
        z: style.z,
    });
    if rect[2] > 6.0 && !label.is_empty() {
        let est_w = approx_text_width(label, style.font_px);
        let pad_x = ((rect[2] - est_w).max(0.0) * 0.5)
            .max(4.0)
            .min(rect[2] * 0.5);
        dl.texts.push(UiText {
            pos: [rect[0] + pad_x, text_y_centered(rect, style.font_px)],
            text: label.to_owned(),
            color: clean_rgba(style.text),
            font_px: style.font_px,
            max_width: Some((rect[2] - 8.0).max(0.0)),
            z: style.z + 0.04,
        });
    }
    dl.hit_boxes.push(UiHitBox {
        id: hit_id.to_owned(),
        rect,
    });
}

/// Build the native floating two-pane Stage Settings window surface.
///
/// All geometry is deterministic, finite, clamped inside `(0..size.0, 0..size.1)`, and sliced cleanly
/// by `model.scroll_offset` so scrolled rows never overflow the content pane.
#[must_use]
pub fn build_settings(model: &SettingsModel, size: (f32, f32), theme: &ThemeTokens) -> UiDrawList {
    let w = clean_non_neg(size.0);
    let h = clean_non_neg(size.1);
    let mut dl = UiDrawList::new(w, h);
    let Some(card_rect) = clip_to_bounds([0.0, 0.0, w, h], (w, h)) else {
        return dl;
    };
    let panel_bg = theme.bg_panel.with_alpha(1.0).0;
    let bar_bg = theme.bg_bar.with_alpha(1.0).0;
    let header_bg = theme.bg_raised.with_alpha(1.0).0;

    if w < 120.0 || h < 120.0 {
        dl.rects.push(UiRect {
            rect: card_rect,
            fill: panel_bg,
            border: theme.border_focused.0,
            border_width: safe_border(theme.border_width, card_rect),
            radius: safe_radius(theme.radius_md, card_rect),
            corners: 0,
            z: 0.0,
        });
        return dl;
    }

    let font_px = clean_non_neg(theme.font_px).clamp(9.0, 18.0);
    let title_px = (font_px + 1.0).clamp(10.0, 19.0);
    let small_px = (font_px - 1.5).clamp(8.5, 15.0);
    let tiny_px = (font_px - 2.5).clamp(8.0, 14.0);

    // Outer floating window card (fully opaque so bright Stage surfaces never bleed through).
    dl.rects.push(UiRect {
        rect: card_rect,
        fill: panel_bg,
        border: theme.border_focused.0,
        border_width: safe_border(theme.border_width.max(1.5), card_rect),
        radius: safe_radius(theme.radius_md, card_rect),
        corners: 0,
        z: 0.0,
    });

    let header_h = HEADER_H.min(h * 0.2);
    let footer_h = FOOTER_H.min(h * 0.2);
    let sidebar_w = (w * 0.23).clamp(124.0, 178.0).min(w * 0.42);

    let root = LayoutNode::new("settings:root")
        .with_flow(Flow::Column)
        .with_align(Align::Stretch)
        .with_walk(Walk::fixed(w, h))
        .with_children(vec![
            LayoutNode::new("settings:header").with_walk(Walk {
                width: Size::Fill { weight: 1.0 },
                height: Size::Fixed(header_h),
                ..Walk::default()
            }),
            LayoutNode::new("settings:body")
                .with_flow(Flow::Row)
                .with_align(Align::Stretch)
                .with_walk(Walk::fill())
                .with_children(vec![
                    LayoutNode::new("settings:sidebar").with_walk(Walk {
                        width: Size::Fixed(sidebar_w),
                        height: Size::Fill { weight: 1.0 },
                        ..Walk::default()
                    }),
                    LayoutNode::new("settings:content").with_walk(Walk::fill()),
                ]),
            LayoutNode::new("settings:footer").with_walk(Walk {
                width: Size::Fill { weight: 1.0 },
                height: Size::Fixed(footer_h),
                ..Walk::default()
            }),
        ]);

    let solved = solve_layout(&root, (w, h));

    // 1. Draggable header bar.
    if let Some(hrect) =
        find_rect(&solved, "settings:header").and_then(|r| clip_to_bounds(r, (w, h)))
    {
        dl.rects.push(UiRect {
            rect: hrect,
            fill: header_bg,
            border: theme.border_subtle.0,
            border_width: safe_border(1.0, hrect),
            radius: safe_radius(theme.radius_md, hrect),
            corners: 4 | 8,
            z: 0.05,
        });
        // Base header drag hit box (close button pushed after so close wins).
        dl.hit_boxes.push(UiHitBox {
            id: "settings:header".to_owned(),
            rect: hrect,
        });

        let accent_bar = [
            hrect[0] + 12.0,
            hrect[1] + 9.0,
            4.0,
            (hrect[3] - 18.0).max(4.0),
        ];
        if let Some(ab) = clip_to_bounds(accent_bar, (w, h)) {
            dl.rects.push(UiRect {
                rect: ab,
                fill: theme.accent.0,
                border: [0.0; 4],
                border_width: 0.0,
                radius: safe_radius(2.0, ab),
                corners: 0,
                z: 0.1,
            });
        }

        let title_x = hrect[0] + 24.0;
        let title_text = "Stage Settings";
        let title_w = approx_text_width(title_text, title_px);
        dl.texts.push(UiText {
            pos: [title_x, text_y_centered(hrect, title_px)],
            text: title_text.to_owned(),
            color: theme.text_primary.0,
            font_px: title_px,
            max_width: Some((hrect[2] - 140.0).max(40.0)),
            z: 0.12,
        });

        if model.dirty && hrect[2] > 280.0 {
            let pill_x = title_x + title_w + 12.0;
            let pill_w = approx_text_width("Unsaved", tiny_px) + 14.0;
            let pill_h = (hrect[3] - 14.0).max(16.0);
            let pill_y = hrect[1] + (hrect[3] - pill_h) * 0.5;
            if let Some(pr) = clip_to_bounds([pill_x, pill_y, pill_w, pill_h], (w, h)) {
                dl.rects.push(UiRect {
                    rect: pr,
                    fill: theme.accent.with_alpha(0.22).0,
                    border: theme.accent.0,
                    border_width: safe_border(1.0, pr),
                    radius: safe_radius(theme.radius_sm, pr),
                    corners: 0,
                    z: 0.1,
                });
                dl.texts.push(UiText {
                    pos: [pr[0] + 7.0, text_y_centered(pr, tiny_px)],
                    text: "Unsaved".to_owned(),
                    color: theme.accent.0,
                    font_px: tiny_px,
                    max_width: Some((pr[2] - 10.0).max(0.0)),
                    z: 0.14,
                });
            }
        }

        let close_sz = (hrect[3] - 12.0).clamp(18.0, 24.0);
        let close_rect = [
            hrect[0] + hrect[2] - close_sz - 8.0,
            hrect[1] + (hrect[3] - close_sz) * 0.5,
            close_sz,
            close_sz,
        ];
        if hrect[2] >= 460.0 {
            let hint = "drag bar to move";
            let hw = approx_text_width(hint, tiny_px);
            dl.texts.push(UiText {
                pos: [close_rect[0] - hw - 12.0, text_y_centered(hrect, tiny_px)],
                text: hint.to_owned(),
                color: theme.text_muted.0,
                font_px: tiny_px,
                max_width: Some(hw + 4.0),
                z: 0.12,
            });
        }
        if let Some(cr) = clip_to_bounds(close_rect, (w, h)) {
            push_button(
                &mut dl,
                cr,
                "×",
                "settings:close",
                ButtonStyle {
                    fill: theme.bg_panel.0,
                    border: theme.border_subtle.0,
                    text: theme.text_primary.0,
                    border_width: 1.0,
                    radius: theme.radius_sm,
                    font_px,
                    z: 0.14,
                },
            );
        }
    }

    // 2. Left category sidebar rail.
    if let Some(srect) =
        find_rect(&solved, "settings:sidebar").and_then(|r| clip_to_bounds(r, (w, h)))
    {
        dl.rects.push(UiRect {
            rect: srect,
            fill: bar_bg,
            border: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            corners: 0,
            z: 0.04,
        });
        // Right separator divider between panes.
        let divider = [srect[0] + srect[2] - 1.0, srect[1], 1.0, srect[3]];
        if let Some(dr) = clip_to_bounds(divider, (w, h)) {
            dl.rects.push(UiRect {
                rect: dr,
                fill: theme.border_subtle.0,
                border: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                corners: 0,
                z: 0.08,
            });
        }

        let pad = 10.0;
        let tab_h = 38.0;
        let tab_gap = 6.0;
        let mut cy = srect[1] + pad;
        let tab_w = (srect[2] - pad * 2.0 - 1.0).max(0.0);

        for tab in &model.tabs {
            if cy + tab_h > srect[1] + srect[3] - pad {
                break;
            }
            let Some(trect) = clip_to_bounds([srect[0] + pad, cy, tab_w, tab_h], (w, h)) else {
                continue;
            };
            let (fill, border, border_w, txt_col) = if tab.active {
                (
                    theme.bg_selected.0,
                    theme.border_focused.0,
                    1.5,
                    theme.text_primary.0,
                )
            } else {
                (
                    theme.bg_raised.with_alpha(0.55).0,
                    theme.border_subtle.with_alpha(0.5).0,
                    1.0,
                    theme.text_muted.0,
                )
            };
            dl.rects.push(UiRect {
                rect: trect,
                fill,
                border,
                border_width: safe_border(border_w, trect),
                radius: safe_radius(theme.radius_sm, trect),
                corners: 0,
                z: 0.1,
            });
            if tab.active {
                let ind = [
                    trect[0] + 2.0,
                    trect[1] + 6.0,
                    3.0,
                    (trect[3] - 12.0).max(4.0),
                ];
                if let Some(ir) = clip_to_bounds(ind, (w, h)) {
                    dl.rects.push(UiRect {
                        rect: ir,
                        fill: theme.accent.0,
                        border: [0.0; 4],
                        border_width: 0.0,
                        radius: safe_radius(1.5, ir),
                        corners: 0,
                        z: 0.14,
                    });
                }
            }
            let count_str = tab.count.to_string();
            let count_w = approx_text_width(&count_str, tiny_px) + 10.0;
            let label_max = (trect[2] - count_w - 18.0).max(16.0);
            dl.texts.push(UiText {
                pos: [trect[0] + 10.0, text_y_centered(trect, small_px)],
                text: tab.label.clone(),
                color: txt_col,
                font_px: small_px,
                max_width: Some(label_max),
                z: 0.16,
            });
            let badge_h = 18.0_f32.min(trect[3] - 8.0);
            let badge_rect = [
                trect[0] + trect[2] - count_w - 6.0,
                trect[1] + (trect[3] - badge_h) * 0.5,
                count_w,
                badge_h,
            ];
            if let Some(br) = clip_to_bounds(badge_rect, (w, h)) {
                dl.rects.push(UiRect {
                    rect: br,
                    fill: theme.bg_panel.with_alpha(0.75).0,
                    border: [0.0; 4],
                    border_width: 0.0,
                    radius: safe_radius(theme.radius_sm, br),
                    corners: 0,
                    z: 0.14,
                });
                let est = approx_text_width(&count_str, tiny_px);
                dl.texts.push(UiText {
                    pos: [
                        br[0] + ((br[2] - est).max(0.0) * 0.5),
                        text_y_centered(br, tiny_px),
                    ],
                    text: count_str,
                    color: if tab.active {
                        theme.accent.0
                    } else {
                        theme.text_muted.0
                    },
                    font_px: tiny_px,
                    max_width: Some((br[2] - 4.0).max(0.0)),
                    z: 0.18,
                });
            }
            dl.hit_boxes.push(UiHitBox {
                id: format!("settings:tab:{}", tab.id),
                rect: trect,
            });
            cy += tab_h + tab_gap;
        }

        // Subtle footer hints in sidebar bottom if space allows.
        let hint_y = srect[1] + srect[3] - 48.0;
        if hint_y > cy + 8.0 && srect[2] > 90.0 {
            for (idx, line) in ["/: search", "Wheel: scroll", "Esc: clear/close"]
                .into_iter()
                .enumerate()
            {
                dl.texts.push(UiText {
                    pos: [srect[0] + pad, hint_y + idx as f32 * (tiny_px + 4.0)],
                    text: line.to_owned(),
                    color: theme.text_muted.with_alpha(0.75).0,
                    font_px: tiny_px,
                    max_width: Some((srect[2] - pad * 2.0).max(0.0)),
                    z: 0.12,
                });
            }
        }
    }

    // 3. Right active category content pane.
    if let Some(crect) =
        find_rect(&solved, "settings:content").and_then(|r| clip_to_bounds(r, (w, h)))
    {
        dl.rects.push(UiRect {
            rect: crect,
            fill: panel_bg,
            border: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            corners: 0,
            z: 0.04,
        });
        let inner_x = crect[0] + CONTENT_PAD;
        let inner_w = (crect[2] - CONTENT_PAD * 2.0).max(0.0);
        let mut cursor_y = crect[1] + CONTENT_PAD;
        let bottom_limit = crect[1] + crect[3] - CONTENT_PAD;

        let (is_keybinds, recording_active, total_rows) = match &model.pane {
            SettingsPaneContent::Keybindings { recorder, rows } => {
                (true, recorder.is_some(), rows.len())
            }
            SettingsPaneContent::Properties { rows } => (false, false, rows.len()),
            SettingsPaneContent::SearchResults { recorder, rows } => {
                (false, recorder.is_some(), rows.len())
            }
        };
        let visible_cap = settings_visible_rows((w, h), is_keybinds, recording_active);
        let max_scroll = total_rows.saturating_sub(visible_cap.max(1));
        let start_idx = model.scroll_offset.min(max_scroll);
        let end_idx = (start_idx + visible_cap).min(total_rows);

        // 3a. Top fuzzy search input bar (`settings:search:input`, `settings:search:scope_all`, `settings:search:clear`).
        if cursor_y + SEARCH_BAR_H <= bottom_limit && inner_w > 40.0 {
            draw_search_bar(
                &mut dl,
                [inner_x, cursor_y, inner_w, SEARCH_BAR_H],
                &model.search,
                (w, h),
                theme,
                small_px,
                tiny_px,
            );
            cursor_y += SEARCH_BAR_H + CONTENT_GAP;
        }

        // 3b. Section header + scroll range/buttons.
        if cursor_y + SECTION_HEADER_H <= bottom_limit && inner_w > 20.0 {
            let hdr_rect = [inner_x, cursor_y, inner_w, SECTION_HEADER_H];
            let has_scroll = total_rows > visible_cap && visible_cap > 0;
            let right_reserve = if has_scroll { 132.0 } else { 0.0 };
            let title_max = (inner_w - right_reserve).max(40.0);
            dl.texts.push(UiText {
                pos: [hdr_rect[0], hdr_rect[1] + 1.0],
                text: model.active_title.clone(),
                color: theme.text_primary.0,
                font_px,
                max_width: Some(title_max),
                z: 0.12,
            });
            if !model.active_subtitle.is_empty() {
                dl.texts.push(UiText {
                    pos: [hdr_rect[0], hdr_rect[1] + font_px + 3.0],
                    text: model.active_subtitle.clone(),
                    color: theme.text_muted.0,
                    font_px: tiny_px,
                    max_width: Some(title_max),
                    z: 0.12,
                });
            }

            if has_scroll {
                let btn_sz = 22.0;
                let down_rect = [
                    hdr_rect[0] + hdr_rect[2] - btn_sz,
                    hdr_rect[1] + 3.0,
                    btn_sz,
                    btn_sz,
                ];
                let up_rect = [down_rect[0] - btn_sz - 4.0, down_rect[1], btn_sz, btn_sz];
                let range_label = format!("{}-{} / {}", start_idx + 1, end_idx, total_rows);
                let rw = approx_text_width(&range_label, tiny_px);
                dl.texts.push(UiText {
                    pos: [
                        (up_rect[0] - rw - 8.0).max(hdr_rect[0]),
                        text_y_centered(hdr_rect, tiny_px),
                    ],
                    text: range_label,
                    color: theme.text_muted.0,
                    font_px: tiny_px,
                    max_width: Some(80.0),
                    z: 0.12,
                });
                if let Some(ur) = clip_to_bounds(up_rect, (w, h)) {
                    push_button(
                        &mut dl,
                        ur,
                        "^",
                        "settings:scroll_up",
                        ButtonStyle {
                            fill: theme.bg_raised.0,
                            border: theme.border_subtle.0,
                            text: if start_idx > 0 {
                                theme.text_primary.0
                            } else {
                                theme.text_muted.with_alpha(0.45).0
                            },
                            border_width: 1.0,
                            radius: theme.radius_sm,
                            font_px: tiny_px,
                            z: 0.12,
                        },
                    );
                }
                if let Some(dr) = clip_to_bounds(down_rect, (w, h)) {
                    push_button(
                        &mut dl,
                        dr,
                        "v",
                        "settings:scroll_down",
                        ButtonStyle {
                            fill: theme.bg_raised.0,
                            border: theme.border_subtle.0,
                            text: if end_idx < total_rows {
                                theme.text_primary.0
                            } else {
                                theme.text_muted.with_alpha(0.45).0
                            },
                            border_width: 1.0,
                            radius: theme.radius_sm,
                            font_px: tiny_px,
                            z: 0.12,
                        },
                    );
                }
            }
            cursor_y += SECTION_HEADER_H + CONTENT_GAP;
        }

        // 3c. Active pane rows (with optional live keybind recording banner or empty search state).
        match &model.pane {
            SettingsPaneContent::Keybindings { recorder, rows } => {
                if let Some(rec) = recorder {
                    if cursor_y + RECORDER_BANNER_H <= bottom_limit && inner_w > 60.0 {
                        draw_recorder_banner(
                            &mut dl,
                            [inner_x, cursor_y, inner_w, RECORDER_BANNER_H],
                            rec,
                            (w, h),
                            theme,
                            small_px,
                            tiny_px,
                        );
                        cursor_y += RECORDER_BANNER_H + CONTENT_GAP;
                    }
                }
                if rows.is_empty() && !model.search.query.trim().is_empty() {
                    draw_empty_search_state(
                        &mut dl,
                        [
                            inner_x,
                            cursor_y,
                            inner_w,
                            (bottom_limit - cursor_y).max(0.0),
                        ],
                        (w, h),
                        theme,
                        small_px,
                        tiny_px,
                    );
                } else {
                    for row in &rows[start_idx..end_idx] {
                        if cursor_y + KEYBIND_ROW_H > bottom_limit + 0.5 {
                            break;
                        }
                        if let Some(rrect) =
                            clip_to_bounds([inner_x, cursor_y, inner_w, KEYBIND_ROW_H], (w, h))
                        {
                            draw_keybind_row(&mut dl, rrect, row, (w, h), theme, small_px, tiny_px);
                        }
                        cursor_y += KEYBIND_ROW_H + ROW_GAP;
                    }
                }
            }
            SettingsPaneContent::Properties { rows } => {
                if rows.is_empty() && !model.search.query.trim().is_empty() {
                    draw_empty_search_state(
                        &mut dl,
                        [
                            inner_x,
                            cursor_y,
                            inner_w,
                            (bottom_limit - cursor_y).max(0.0),
                        ],
                        (w, h),
                        theme,
                        small_px,
                        tiny_px,
                    );
                } else {
                    for row in &rows[start_idx..end_idx] {
                        if cursor_y + PROPERTY_ROW_H > bottom_limit + 0.5 {
                            break;
                        }
                        if let Some(rrect) =
                            clip_to_bounds([inner_x, cursor_y, inner_w, PROPERTY_ROW_H], (w, h))
                        {
                            draw_property_row(
                                &mut dl,
                                rrect,
                                row,
                                None,
                                (w, h),
                                theme,
                                small_px,
                                tiny_px,
                            );
                        }
                        cursor_y += PROPERTY_ROW_H + ROW_GAP;
                    }
                }
            }
            SettingsPaneContent::SearchResults { recorder, rows } => {
                if let Some(rec) = recorder {
                    if cursor_y + RECORDER_BANNER_H <= bottom_limit && inner_w > 60.0 {
                        draw_recorder_banner(
                            &mut dl,
                            [inner_x, cursor_y, inner_w, RECORDER_BANNER_H],
                            rec,
                            (w, h),
                            theme,
                            small_px,
                            tiny_px,
                        );
                        cursor_y += RECORDER_BANNER_H + CONTENT_GAP;
                    }
                }
                if rows.is_empty() {
                    draw_empty_search_state(
                        &mut dl,
                        [
                            inner_x,
                            cursor_y,
                            inner_w,
                            (bottom_limit - cursor_y).max(0.0),
                        ],
                        (w, h),
                        theme,
                        small_px,
                        tiny_px,
                    );
                } else {
                    for item in &rows[start_idx..end_idx] {
                        if cursor_y + PROPERTY_ROW_H > bottom_limit + 0.5 {
                            break;
                        }
                        if let Some(rrect) =
                            clip_to_bounds([inner_x, cursor_y, inner_w, PROPERTY_ROW_H], (w, h))
                        {
                            match item {
                                SettingsSearchItem::Keybind(row) => {
                                    draw_keybind_row(
                                        &mut dl,
                                        rrect,
                                        row,
                                        (w, h),
                                        theme,
                                        small_px,
                                        tiny_px,
                                    );
                                }
                                SettingsSearchItem::Property { category, row } => {
                                    draw_property_row(
                                        &mut dl,
                                        rrect,
                                        row,
                                        Some(category.as_str()),
                                        (w, h),
                                        theme,
                                        small_px,
                                        tiny_px,
                                    );
                                }
                            }
                        }
                        cursor_y += PROPERTY_ROW_H + ROW_GAP;
                    }
                }
            }
        }
    }

    // 4. Footer action bar (`Save`, `Reset Tab`, `Reset All`, status notice).
    if let Some(frect) =
        find_rect(&solved, "settings:footer").and_then(|r| clip_to_bounds(r, (w, h)))
    {
        dl.rects.push(UiRect {
            rect: frect,
            fill: bar_bg,
            border: theme.border_subtle.0,
            border_width: safe_border(1.0, frect),
            radius: safe_radius(theme.radius_md, frect),
            corners: 1 | 2,
            z: 0.05,
        });

        let btn_h = (frect[3] - 14.0).clamp(20.0, 28.0);
        let btn_y = frect[1] + (frect[3] - btn_h) * 0.5;
        let gap = 8.0;
        let save_w = 72.0;
        let reset_all_w = 84.0;
        let reset_tab_w = 84.0;

        let save_x = frect[0] + frect[2] - save_w - 12.0;
        let reset_all_x = save_x - reset_all_w - gap;
        let reset_tab_x = reset_all_x - reset_tab_w - gap;

        if let Some(r) = clip_to_bounds([reset_tab_x, btn_y, reset_tab_w, btn_h], (w, h)) {
            push_button(
                &mut dl,
                r,
                "Reset Tab",
                "settings:reset_tab",
                ButtonStyle {
                    fill: theme.bg_raised.0,
                    border: theme.border_subtle.0,
                    text: theme.text_muted.0,
                    border_width: 1.0,
                    radius: theme.radius_sm,
                    font_px: tiny_px,
                    z: 0.12,
                },
            );
        }
        if let Some(r) = clip_to_bounds([reset_all_x, btn_y, reset_all_w, btn_h], (w, h)) {
            push_button(
                &mut dl,
                r,
                "Reset All",
                "settings:reset_all",
                ButtonStyle {
                    fill: theme.bg_raised.0,
                    border: theme.border_subtle.0,
                    text: theme.text_muted.0,
                    border_width: 1.0,
                    radius: theme.radius_sm,
                    font_px: tiny_px,
                    z: 0.12,
                },
            );
        }
        if let Some(r) = clip_to_bounds([save_x, btn_y, save_w, btn_h], (w, h)) {
            push_button(
                &mut dl,
                r,
                "Save",
                "settings:save",
                ButtonStyle {
                    fill: theme.bg_selected.0,
                    border: theme.accent.0,
                    text: theme.text_primary.0,
                    border_width: 1.5,
                    radius: theme.radius_sm,
                    font_px: small_px,
                    z: 0.12,
                },
            );
        }

        let status_max = (reset_tab_x - frect[0] - 20.0).max(0.0);
        if status_max > 24.0 && !model.status_text.is_empty() {
            let status_color = match model.status_tone {
                SettingsStatusTone::Muted => theme.text_muted.0,
                SettingsStatusTone::Success => theme.accent.0,
                SettingsStatusTone::Error => theme.border_urgent.0,
            };
            dl.texts.push(UiText {
                pos: [frect[0] + 12.0, text_y_centered(frect, tiny_px)],
                text: model.status_text.clone(),
                color: status_color,
                font_px: tiny_px,
                max_width: Some(status_max),
                z: 0.14,
            });
        }
    }

    dl
}

fn draw_search_bar(
    dl: &mut UiDrawList,
    rect: [f32; 4],
    search: &SettingsSearchModel,
    bounds: (f32, f32),
    theme: &ThemeTokens,
    small_px: f32,
    tiny_px: f32,
) {
    let Some(bar) = clip_to_bounds(rect, bounds) else {
        return;
    };
    let has_text = !search.query.is_empty();
    let is_filtering = !search.query.trim().is_empty();
    let (border, bw) = if search.focused {
        (theme.border_focused.0, 1.5)
    } else {
        (theme.border_subtle.0, 1.0)
    };
    dl.rects.push(UiRect {
        rect: bar,
        fill: theme.bg_bar.with_alpha(1.0).0,
        border,
        border_width: safe_border(bw, bar),
        radius: safe_radius(theme.radius_sm, bar),
        corners: 0,
        z: 0.12,
    });
    // Base input hit box (clear and scope buttons pushed after so they win hit priority).
    dl.hit_boxes.push(UiHitBox {
        id: "settings:search:input".to_owned(),
        rect: bar,
    });

    let mut right_x = bar[0] + bar[2] - 6.0;
    let btn_h = (bar[3] - 8.0).clamp(16.0, 22.0);
    let btn_y = bar[1] + (bar[3] - btn_h) * 0.5;

    if has_text {
        let clear_w = btn_h;
        let clear_rect = [right_x - clear_w, btn_y, clear_w, btn_h];
        if let Some(cr) = clip_to_bounds(clear_rect, bounds) {
            push_button(
                dl,
                cr,
                "×",
                "settings:search:clear",
                ButtonStyle {
                    fill: theme.bg_raised.0,
                    border: theme.border_subtle.0,
                    text: theme.text_primary.0,
                    border_width: 1.0,
                    radius: theme.radius_sm,
                    font_px: small_px,
                    z: 0.18,
                },
            );
        }
        right_x -= clear_w + 5.0;
    }

    if is_filtering {
        let scope_w = 34.0;
        let scope_rect = [right_x - scope_w, btn_y, scope_w, btn_h];
        if let Some(sr) = clip_to_bounds(scope_rect, bounds) {
            let (sfill, sborder, stxt, sbw) = if search.scope_all {
                (
                    theme.bg_selected.0,
                    theme.accent.0,
                    theme.text_primary.0,
                    1.25,
                )
            } else {
                (
                    theme.bg_raised.0,
                    theme.border_subtle.0,
                    theme.text_muted.0,
                    1.0,
                )
            };
            push_button(
                dl,
                sr,
                "All",
                "settings:search:scope_all",
                ButtonStyle {
                    fill: sfill,
                    border: sborder,
                    text: stxt,
                    border_width: sbw,
                    radius: theme.radius_sm,
                    font_px: tiny_px,
                    z: 0.18,
                },
            );
        }
        right_x -= scope_w + 8.0;

        let count_text = format!("{} / {} matches", search.match_count, search.total_count);
        let cw = approx_text_width(&count_text, tiny_px);
        if right_x - cw > bar[0] + 90.0 {
            dl.texts.push(UiText {
                pos: [right_x - cw, text_y_centered(bar, tiny_px)],
                text: count_text,
                color: if search.match_count == 0 {
                    theme.border_urgent.0
                } else {
                    theme.accent.0
                },
                font_px: tiny_px,
                max_width: Some(cw + 4.0),
                z: 0.16,
            });
            right_x -= cw + 10.0;
        }
    } else if search.total_count > 0 {
        let hint = format!("{} items", search.total_count);
        let hw = approx_text_width(&hint, tiny_px);
        if right_x - hw > bar[0] + 180.0 {
            dl.texts.push(UiText {
                pos: [right_x - hw, text_y_centered(bar, tiny_px)],
                text: hint,
                color: theme.text_muted.with_alpha(0.75).0,
                font_px: tiny_px,
                max_width: Some(hw + 4.0),
                z: 0.16,
            });
            right_x -= hw + 10.0;
        }
    }

    let text_x = bar[0] + 10.0;
    let text_max = (right_x - text_x - 4.0).max(0.0);
    if text_max <= 8.0 {
        return;
    }

    if has_text {
        let display = if search.focused {
            format!("{}|", search.query)
        } else {
            search.query.clone()
        };
        dl.texts.push(UiText {
            pos: [text_x, text_y_centered(bar, small_px)],
            text: display,
            color: theme.text_primary.0,
            font_px: small_px,
            max_width: Some(text_max),
            z: 0.16,
        });
    } else {
        let placeholder_x = if search.focused {
            dl.texts.push(UiText {
                pos: [text_x, text_y_centered(bar, small_px)],
                text: "|".to_owned(),
                color: theme.accent.0,
                font_px: small_px,
                max_width: Some(10.0),
                z: 0.16,
            });
            text_x + 8.0
        } else {
            text_x
        };
        let ph_max = (right_x - placeholder_x - 4.0).max(0.0);
        if ph_max > 8.0 {
            dl.texts.push(UiText {
                pos: [placeholder_x, text_y_centered(bar, small_px)],
                text: "Search settings & keybindings... (/)".to_owned(),
                color: theme.text_muted.0,
                font_px: small_px,
                max_width: Some(ph_max),
                z: 0.16,
            });
        }
    }
}

fn draw_empty_search_state(
    dl: &mut UiDrawList,
    rect: [f32; 4],
    bounds: (f32, f32),
    theme: &ThemeTokens,
    small_px: f32,
    tiny_px: f32,
) {
    let card_h = 74.0_f32.min(rect[3]);
    if card_h < 36.0 || rect[2] < 80.0 {
        return;
    }
    let Some(card) = clip_to_bounds([rect[0], rect[1] + 6.0, rect[2], card_h], bounds) else {
        return;
    };
    dl.rects.push(UiRect {
        rect: card,
        fill: theme.bg_raised.with_alpha(0.65).0,
        border: theme.border_subtle.with_alpha(0.75).0,
        border_width: safe_border(1.0, card),
        radius: safe_radius(theme.radius_sm, card),
        corners: 0,
        z: 0.1,
    });
    let title = "No matching settings or keybindings";
    let tw = approx_text_width(title, small_px);
    let tx = card[0] + ((card[2] - tw).max(0.0) * 0.5).max(8.0);
    dl.texts.push(UiText {
        pos: [tx, card[1] + 16.0],
        text: title.to_owned(),
        color: theme.text_primary.0,
        font_px: small_px,
        max_width: Some((card[2] - 16.0).max(0.0)),
        z: 0.16,
    });
    if card[3] >= 56.0 {
        let sub = "Try another keyword or press Esc to clear search";
        let sw = approx_text_width(sub, tiny_px);
        let sx = card[0] + ((card[2] - sw).max(0.0) * 0.5).max(8.0);
        dl.texts.push(UiText {
            pos: [sx, card[1] + 38.0],
            text: sub.to_owned(),
            color: theme.text_muted.0,
            font_px: tiny_px,
            max_width: Some((card[2] - 16.0).max(0.0)),
            z: 0.16,
        });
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

fn draw_recorder_banner(
    dl: &mut UiDrawList,
    rect: [f32; 4],
    rec: &SettingsRecorderModel,
    bounds: (f32, f32),
    theme: &ThemeTokens,
    small_px: f32,
    tiny_px: f32,
) {
    let Some(banner) = clip_to_bounds(rect, bounds) else {
        return;
    };
    dl.rects.push(UiRect {
        rect: banner,
        fill: theme.bg_selected.with_alpha(0.55).0,
        border: theme.accent.0,
        border_width: safe_border(1.5, banner),
        radius: safe_radius(theme.radius_sm, banner),
        corners: 0,
        z: 0.15,
    });

    let pad_x = 10.0;
    let top_y = banner[1] + 8.0;
    let btn_h = 22.0;

    // Top row buttons on the right: [Apply?] [Unbind] [Cancel]
    let cancel_w = 58.0;
    let unbind_w = 58.0;
    let confirm_w = if rec.can_confirm { 58.0 } else { 0.0 };
    let mut right_x = banner[0] + banner[2] - pad_x;

    let cancel_rect = [right_x - cancel_w, top_y, cancel_w, btn_h];
    if let Some(cr) = clip_to_bounds(cancel_rect, bounds) {
        push_button(
            dl,
            cr,
            "Cancel",
            "settings:kb:cancel",
            ButtonStyle {
                fill: theme.bg_panel.0,
                border: theme.border_subtle.0,
                text: theme.text_muted.0,
                border_width: 1.0,
                radius: theme.radius_sm,
                font_px: tiny_px,
                z: 0.2,
            },
        );
    }
    right_x -= cancel_w + 6.0;

    let unbind_rect = [right_x - unbind_w, top_y, unbind_w, btn_h];
    if let Some(ur) = clip_to_bounds(unbind_rect, bounds) {
        push_button(
            dl,
            ur,
            "Unbind",
            "settings:kb:unbind",
            ButtonStyle {
                fill: theme.bg_panel.0,
                border: theme.border_subtle.0,
                text: theme.text_muted.0,
                border_width: 1.0,
                radius: theme.radius_sm,
                font_px: tiny_px,
                z: 0.2,
            },
        );
    }
    right_x -= unbind_w + 6.0;

    if rec.can_confirm {
        let confirm_rect = [right_x - confirm_w, top_y, confirm_w, btn_h];
        if let Some(ar) = clip_to_bounds(confirm_rect, bounds) {
            push_button(
                dl,
                ar,
                "Apply",
                "settings:kb:confirm",
                ButtonStyle {
                    fill: theme.accent.with_alpha(0.32).0,
                    border: theme.accent.0,
                    text: theme.text_primary.0,
                    border_width: 1.5,
                    radius: theme.radius_sm,
                    font_px: tiny_px,
                    z: 0.2,
                },
            );
        }
        right_x -= confirm_w + 6.0;
    }

    let heading_max = (right_x - banner[0] - pad_x).max(20.0);
    dl.texts.push(UiText {
        pos: [banner[0] + pad_x, top_y + 3.0],
        text: format!("RECORDING: {}", rec.action_label),
        color: theme.accent.0,
        font_px: small_px,
        max_width: Some(heading_max),
        z: 0.22,
    });

    // Bottom row: 4 live modifier keycaps (`Ctrl`, `Alt`, `Shift`, `Super`/`Cmd`) + live chord preview.
    let caps_y = banner[1] + 38.0;
    let caps_h = 28.0;
    let mut cx = banner[0] + pad_x;
    let mod_specs = [
        ("Ctrl", rec.ctrl_held, 44.0),
        ("Alt", rec.alt_held, 38.0),
        ("Shift", rec.shift_held, 48.0),
        (
            super_pill_label(cfg!(target_os = "macos")),
            rec.super_held,
            52.0,
        ),
    ];
    for (label, held, pw) in mod_specs {
        let pr = [cx, caps_y, pw, caps_h];
        if let Some(clipped) = clip_to_bounds(pr, bounds) {
            let (fill, border, bw, txt) = if held {
                (
                    theme.accent.with_alpha(0.34).0,
                    theme.accent.0,
                    1.5,
                    theme.text_primary.0,
                )
            } else {
                (
                    theme.bg_panel.0,
                    theme.border_subtle.with_alpha(0.7).0,
                    1.0,
                    theme.text_muted.with_alpha(0.65).0,
                )
            };
            dl.rects.push(UiRect {
                rect: clipped,
                fill,
                border,
                border_width: safe_border(bw, clipped),
                radius: safe_radius(theme.radius_sm, clipped),
                corners: 0,
                z: 0.2,
            });
            let est = approx_text_width(label, tiny_px);
            dl.texts.push(UiText {
                pos: [
                    clipped[0] + ((clipped[2] - est).max(0.0) * 0.5),
                    text_y_centered(clipped, tiny_px),
                ],
                text: label.to_owned(),
                color: txt,
                font_px: tiny_px,
                max_width: Some((clipped[2] - 6.0).max(0.0)),
                z: 0.24,
            });
        }
        cx += pw + 5.0;
    }

    // Live key / combined chord box filling the rest of the bottom row.
    let preview_w = (banner[0] + banner[2] - pad_x - cx - 4.0).max(0.0);
    if preview_w > 36.0 {
        let preview_rect = [cx + 4.0, caps_y, preview_w, caps_h];
        if let Some(pr) = clip_to_bounds(preview_rect, bounds) {
            let has_key = rec.key_label.is_some();
            dl.rects.push(UiRect {
                rect: pr,
                fill: theme.bg_panel.0,
                border: if has_key {
                    theme.border_focused.0
                } else {
                    theme.border_subtle.0
                },
                border_width: safe_border(if has_key { 1.5 } else { 1.0 }, pr),
                radius: safe_radius(theme.radius_sm, pr),
                corners: 0,
                z: 0.2,
            });
            dl.texts.push(UiText {
                pos: [pr[0] + 8.0, text_y_centered(pr, small_px)],
                text: rec.live_preview.clone(),
                color: if has_key
                    || rec.ctrl_held
                    || rec.alt_held
                    || rec.shift_held
                    || rec.super_held
                {
                    theme.text_primary.0
                } else {
                    theme.text_muted.0
                },
                font_px: small_px,
                max_width: Some((pr[2] - 14.0).max(0.0)),
                z: 0.24,
            });
        }
    }
}

fn draw_keybind_row(
    dl: &mut UiDrawList,
    rect: [f32; 4],
    row: &SettingsKeybindRow,
    bounds: (f32, f32),
    theme: &ThemeTokens,
    small_px: f32,
    tiny_px: f32,
) {
    let has_conflict = row.conflict_label.is_some();
    let (fill, border, bw) = if row.recording {
        (theme.bg_selected.0, theme.accent.0, 1.5)
    } else if has_conflict {
        (
            theme.border_urgent.with_alpha(0.14).0,
            theme.border_urgent.0,
            1.25,
        )
    } else {
        (
            theme.bg_raised.with_alpha(0.82).0,
            theme.border_subtle.with_alpha(0.75).0,
            1.0,
        )
    };
    dl.rects.push(UiRect {
        rect,
        fill,
        border,
        border_width: safe_border(bw, rect),
        radius: safe_radius(theme.radius_sm, rect),
        corners: 0,
        z: 0.1,
    });

    let pad_x = 10.0;
    let reset_w = 42.0;
    let bind_w = (rect[2] * 0.30).clamp(112.0, 174.0);
    let ctrl_h = 26.0_f32.min(rect[3] - 10.0);
    let ctrl_y = rect[1] + (rect[3] - ctrl_h) * 0.5;

    let reset_x = rect[0] + rect[2] - pad_x - reset_w;
    let bind_x = reset_x - 6.0 - bind_w;

    if row.modified {
        if let Some(rr) = clip_to_bounds([reset_x, ctrl_y, reset_w, ctrl_h], bounds) {
            push_button(
                dl,
                rr,
                "Rst",
                &format!("settings:kb:reset:{}", row.action_id),
                ButtonStyle {
                    fill: theme.bg_panel.0,
                    border: theme.border_subtle.0,
                    text: theme.text_muted.0,
                    border_width: 1.0,
                    radius: theme.radius_sm,
                    font_px: tiny_px,
                    z: 0.16,
                },
            );
        }
    }

    if let Some(br) = clip_to_bounds([bind_x, ctrl_y, bind_w, ctrl_h], bounds) {
        let (bfill, bborder, btxt) = if row.recording {
            (
                theme.accent.with_alpha(0.28).0,
                theme.accent.0,
                theme.text_primary.0,
            )
        } else if has_conflict {
            (
                theme.bg_panel.0,
                theme.border_urgent.0,
                theme.border_urgent.0,
            )
        } else if row.modified {
            (
                theme.bg_selected.with_alpha(0.75).0,
                theme.border_focused.0,
                theme.text_primary.0,
            )
        } else {
            (
                theme.bg_panel.0,
                theme.border_subtle.0,
                theme.text_primary.0,
            )
        };
        push_button(
            dl,
            br,
            &row.binding,
            &format!("settings:kb:rec:{}", row.action_id),
            ButtonStyle {
                fill: bfill,
                border: bborder,
                text: btxt,
                border_width: if row.recording || row.modified || has_conflict {
                    1.25
                } else {
                    1.0
                },
                radius: theme.radius_sm,
                font_px: tiny_px,
                z: 0.16,
            },
        );
    }

    // Left text column: [Group] Label + subtitle/conflict line.
    let left_w = (bind_x - rect[0] - pad_x - 10.0).max(0.0);
    if left_w > 24.0 {
        let mut lx = rect[0] + pad_x;
        let top_y = rect[1] + 7.0;
        if !row.group.is_empty() && left_w > 120.0 {
            let gw = approx_text_width(&row.group, tiny_px) + 10.0;
            let gh = 16.0;
            if let Some(gr) = clip_to_bounds([lx, top_y, gw, gh], bounds) {
                dl.rects.push(UiRect {
                    rect: gr,
                    fill: theme.bg_bar.0,
                    border: theme.border_subtle.with_alpha(0.6).0,
                    border_width: safe_border(1.0, gr),
                    radius: safe_radius(3.0, gr),
                    corners: 0,
                    z: 0.14,
                });
                dl.texts.push(UiText {
                    pos: [gr[0] + 5.0, text_y_centered(gr, tiny_px)],
                    text: row.group.clone(),
                    color: theme.text_muted.0,
                    font_px: tiny_px,
                    max_width: Some((gr[2] - 6.0).max(0.0)),
                    z: 0.18,
                });
            }
            lx += gw + 6.0;
        }
        let label_max = (bind_x - lx - 10.0).max(0.0);
        if label_max > 8.0 {
            dl.texts.push(UiText {
                pos: [lx, top_y + 1.0],
                text: row.label.clone(),
                color: theme.text_primary.0,
                font_px: small_px,
                max_width: Some(label_max),
                z: 0.18,
            });
        }

        let sub_text = match &row.conflict_label {
            Some(conflict) => format!("Conflict with {conflict}"),
            None => row.description.clone(),
        };
        let sub_color = if has_conflict {
            theme.border_urgent.0
        } else {
            theme.text_muted.0
        };
        dl.texts.push(UiText {
            pos: [rect[0] + pad_x, rect[1] + 27.0],
            text: sub_text,
            color: sub_color,
            font_px: tiny_px,
            max_width: Some(left_w),
            z: 0.18,
        });
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "pure row builder keeps layout geometry flat without transient structs"
)]
fn draw_property_row(
    dl: &mut UiDrawList,
    rect: [f32; 4],
    row: &SettingsPropertyRow,
    category_badge: Option<&str>,
    bounds: (f32, f32),
    theme: &ThemeTokens,
    small_px: f32,
    tiny_px: f32,
) {
    let (is_editing, has_error) = match &row.value {
        SettingsPropertyValue::Float {
            editing, has_error, ..
        }
        | SettingsPropertyValue::Color {
            editing, has_error, ..
        } => (*editing, *has_error),
        SettingsPropertyValue::Bool { .. } | SettingsPropertyValue::Enum { .. } => (false, false),
    };

    let (fill, border, bw) = if has_error {
        (
            theme.border_urgent.with_alpha(0.12).0,
            theme.border_urgent.0,
            1.5,
        )
    } else if is_editing {
        (
            theme.bg_selected.with_alpha(0.45).0,
            theme.border_focused.0,
            1.5,
        )
    } else {
        (
            theme.bg_raised.with_alpha(0.82).0,
            theme.border_subtle.with_alpha(0.75).0,
            1.0,
        )
    };
    dl.rects.push(UiRect {
        rect,
        fill,
        border,
        border_width: safe_border(bw, rect),
        radius: safe_radius(theme.radius_sm, rect),
        corners: 0,
        z: 0.1,
    });

    let pad_x = 10.0;
    let reset_w = 42.0;
    let ctrl_w = 166.0_f32.min((rect[2] * 0.42).max(96.0));
    let ctrl_h = 26.0_f32.min(rect[3] - 12.0);
    let ctrl_y = rect[1] + (rect[3] - ctrl_h) * 0.5;

    let reset_x = rect[0] + rect[2] - pad_x - reset_w;
    let ctrl_x = reset_x - 6.0 - ctrl_w;

    if row.modified {
        if let Some(rr) = clip_to_bounds([reset_x, ctrl_y, reset_w, ctrl_h], bounds) {
            push_button(
                dl,
                rr,
                "Rst",
                &format!("settings:prop:reset:{}", row.key),
                ButtonStyle {
                    fill: theme.bg_panel.0,
                    border: theme.border_subtle.0,
                    text: theme.text_muted.0,
                    border_width: 1.0,
                    radius: theme.radius_sm,
                    font_px: tiny_px,
                    z: 0.16,
                },
            );
        }
    }

    match &row.value {
        SettingsPropertyValue::Bool { value } => {
            let toggle_w = 74.0_f32.min(ctrl_w);
            let tx = ctrl_x + ctrl_w - toggle_w;
            if let Some(tr) = clip_to_bounds([tx, ctrl_y, toggle_w, ctrl_h], bounds) {
                let (bfill, bborder, btxt, label) = if *value {
                    (
                        theme.bg_selected.0,
                        theme.accent.0,
                        theme.text_primary.0,
                        "ON",
                    )
                } else {
                    (
                        theme.bg_panel.0,
                        theme.border_subtle.0,
                        theme.text_muted.0,
                        "OFF",
                    )
                };
                push_button(
                    dl,
                    tr,
                    label,
                    &format!("settings:prop:toggle:{}", row.key),
                    ButtonStyle {
                        fill: bfill,
                        border: bborder,
                        text: btxt,
                        border_width: if *value { 1.5 } else { 1.0 },
                        radius: theme.radius_sm,
                        font_px: tiny_px,
                        z: 0.16,
                    },
                );
            }
        }
        SettingsPropertyValue::Enum { value } => {
            let step_w = 24.0;
            let val_w = (ctrl_w - step_w * 2.0 - 8.0).max(24.0);
            let enum_style = ButtonStyle {
                fill: theme.bg_panel.0,
                border: theme.border_subtle.0,
                text: theme.text_primary.0,
                border_width: 1.0,
                radius: theme.radius_sm,
                font_px: tiny_px,
                z: 0.16,
            };
            if let Some(pr) = clip_to_bounds([ctrl_x, ctrl_y, step_w, ctrl_h], bounds) {
                push_button(
                    dl,
                    pr,
                    "<",
                    &format!("settings:prop:prev:{}", row.key),
                    enum_style,
                );
            }
            if let Some(vr) = clip_to_bounds([ctrl_x + step_w + 4.0, ctrl_y, val_w, ctrl_h], bounds)
            {
                push_button(
                    dl,
                    vr,
                    value,
                    &format!("settings:prop:next:{}", row.key),
                    enum_style,
                );
            }
            if let Some(nr) = clip_to_bounds(
                [ctrl_x + step_w + val_w + 8.0, ctrl_y, step_w, ctrl_h],
                bounds,
            ) {
                push_button(
                    dl,
                    nr,
                    ">",
                    &format!("settings:prop:next:{}", row.key),
                    enum_style,
                );
            }
        }
        SettingsPropertyValue::Float {
            display,
            unit,
            editing,
            has_error,
        } => {
            let step_w = 24.0;
            let val_w = (ctrl_w - step_w * 2.0 - 8.0).max(24.0);
            let step_style = ButtonStyle {
                fill: theme.bg_panel.0,
                border: theme.border_subtle.0,
                text: theme.text_primary.0,
                border_width: 1.0,
                radius: theme.radius_sm,
                font_px: small_px,
                z: 0.16,
            };
            if let Some(dr) = clip_to_bounds([ctrl_x, ctrl_y, step_w, ctrl_h], bounds) {
                push_button(
                    dl,
                    dr,
                    "-",
                    &format!("settings:prop:dec:{}", row.key),
                    step_style,
                );
            }
            let text_label = if *editing {
                format!("{display}|")
            } else if unit.is_empty() {
                display.clone()
            } else {
                format!("{display}{unit}")
            };
            let vborder = if *has_error {
                theme.border_urgent.0
            } else if *editing {
                theme.accent.0
            } else {
                theme.border_subtle.0
            };
            if let Some(vr) = clip_to_bounds([ctrl_x + step_w + 4.0, ctrl_y, val_w, ctrl_h], bounds)
            {
                push_button(
                    dl,
                    vr,
                    &text_label,
                    &format!("settings:prop:edit:{}", row.key),
                    ButtonStyle {
                        fill: theme.bg_panel.0,
                        border: vborder,
                        text: theme.text_primary.0,
                        border_width: if *editing || *has_error { 1.5 } else { 1.0 },
                        radius: theme.radius_sm,
                        font_px: tiny_px,
                        z: 0.16,
                    },
                );
            }
            if let Some(ir) = clip_to_bounds(
                [ctrl_x + step_w + val_w + 8.0, ctrl_y, step_w, ctrl_h],
                bounds,
            ) {
                push_button(
                    dl,
                    ir,
                    "+",
                    &format!("settings:prop:inc:{}", row.key),
                    step_style,
                );
            }
        }
        SettingsPropertyValue::Color {
            rgba,
            hex,
            editing,
            has_error,
        } => {
            let swatch_w = 28.0;
            let hex_w = (ctrl_w - swatch_w - 6.0).max(40.0);
            if let Some(sr) = clip_to_bounds([ctrl_x, ctrl_y, swatch_w, ctrl_h], bounds) {
                dl.rects.push(UiRect {
                    rect: sr,
                    fill: clean_rgba(*rgba),
                    border: theme.border_subtle.0,
                    border_width: safe_border(1.25, sr),
                    radius: safe_radius(theme.radius_sm, sr),
                    corners: 0,
                    z: 0.16,
                });
                dl.hit_boxes.push(UiHitBox {
                    id: format!("settings:prop:edit:{}", row.key),
                    rect: sr,
                });
            }
            let text_label = if *editing {
                format!("{hex}|")
            } else {
                hex.clone()
            };
            let vborder = if *has_error {
                theme.border_urgent.0
            } else if *editing {
                theme.accent.0
            } else {
                theme.border_subtle.0
            };
            if let Some(hr) =
                clip_to_bounds([ctrl_x + swatch_w + 6.0, ctrl_y, hex_w, ctrl_h], bounds)
            {
                push_button(
                    dl,
                    hr,
                    &text_label,
                    &format!("settings:prop:edit:{}", row.key),
                    ButtonStyle {
                        fill: theme.bg_panel.0,
                        border: vborder,
                        text: theme.text_primary.0,
                        border_width: if *editing || *has_error { 1.5 } else { 1.0 },
                        radius: theme.radius_sm,
                        font_px: tiny_px,
                        z: 0.16,
                    },
                );
            }
        }
    }

    // Left text column: property label + plain-English description.
    let left_w = (ctrl_x - rect[0] - pad_x - 10.0).max(0.0);
    if left_w > 24.0 {
        let mut label_x = rect[0] + pad_x;
        let mut label_max = left_w;
        if row.modified {
            let dot = [label_x, rect[1] + 11.0, 5.0, 5.0];
            if let Some(dr) = clip_to_bounds(dot, bounds) {
                dl.rects.push(UiRect {
                    rect: dr,
                    fill: theme.accent.0,
                    border: [0.0; 4],
                    border_width: 0.0,
                    radius: 2.5,
                    corners: 0,
                    z: 0.18,
                });
            }
            label_x += 9.0;
            label_max = (label_max - 9.0).max(0.0);
        }
        if let Some(cat) = category_badge.filter(|c| !c.is_empty()) {
            if label_max > 110.0 {
                let cw = approx_text_width(cat, tiny_px) + 10.0;
                let ch = 16.0;
                if let Some(cr) = clip_to_bounds([label_x, rect[1] + 7.0, cw, ch], bounds) {
                    dl.rects.push(UiRect {
                        rect: cr,
                        fill: theme.bg_bar.0,
                        border: theme.border_subtle.with_alpha(0.6).0,
                        border_width: safe_border(1.0, cr),
                        radius: safe_radius(3.0, cr),
                        corners: 0,
                        z: 0.14,
                    });
                    dl.texts.push(UiText {
                        pos: [cr[0] + 5.0, text_y_centered(cr, tiny_px)],
                        text: cat.to_owned(),
                        color: theme.text_muted.0,
                        font_px: tiny_px,
                        max_width: Some((cr[2] - 6.0).max(0.0)),
                        z: 0.18,
                    });
                }
                label_x += cw + 6.0;
                label_max = (label_max - cw - 6.0).max(0.0);
            }
        }
        dl.texts.push(UiText {
            pos: [label_x, rect[1] + 8.0],
            text: row.label.clone(),
            color: if row.modified {
                theme.accent.0
            } else {
                theme.text_primary.0
            },
            font_px: small_px,
            max_width: Some(label_max),
            z: 0.18,
        });
        dl.texts.push(UiText {
            pos: [rect[0] + pad_x, rect[1] + 28.0],
            text: row.description.clone(),
            color: theme.text_muted.0,
            font_px: tiny_px,
            max_width: Some(left_w),
            z: 0.18,
        });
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
            scroll_offset: 0,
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
        for needle in [
            "Ctrl",
            "Alt",
            "Shift",
            "Super",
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
                label: "Theme Preset".to_owned(),
                description: "Base palette".to_owned(),
                value: SettingsPropertyValue::Enum {
                    value: "Dark".to_owned(),
                },
                modified: false,
            },
            SettingsPropertyRow {
                key: "theme.accent".to_owned(),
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
            scroll_offset: 0,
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
            scroll_offset: 0,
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
            scroll_offset: 0,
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
}
