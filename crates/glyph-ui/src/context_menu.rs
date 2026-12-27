//! The right-click context menu: a compact card of actions drawn at the pointer.
//!
//! [`context_menu_rect`] places the card beside the pointer and keeps it inside the viewport
//! (flipping left or up near an edge); [`build_context_menu`] draws it in card-local
//! coordinates. Each enabled row carries the hit box `ctx:<index>`; the title row and disabled
//! rows carry none, so a click there does nothing.

use serde::{Deserialize, Serialize};

use crate::draw::{
    clip_to_bounds, safe_border, safe_radius, text_y_centered, UiDrawList, UiHitBox, UiRect, UiText,
};
use crate::layout::clean_non_neg;
use crate::theme::ThemeTokens;

/// The card's narrowest width.
pub const CONTEXT_MENU_MIN_WIDTH: f32 = 176.0;
/// The card's widest width; longer labels are clipped.
pub const CONTEXT_MENU_MAX_WIDTH: f32 = 340.0;
/// The gap kept between the card and the viewport's edges.
pub const CONTEXT_MENU_MARGIN: f32 = 4.0;

const PAD: f32 = 4.0;
const ROW_PAD_X: f32 = 10.0;
const SEPARATOR_H: f32 = 9.0;
const HINT_GAP: f32 = 18.0;
/// The card's drop shadow: how far below the card its box sits, how far it fades, its colour.
const SHADOW_OFFSET_Y: f32 = 4.0;
const SHADOW_BLUR: f32 = 18.0;
const SHADOW_COLOR: [f32; 4] = [0.0, 0.0, 0.0, 0.40];

/// One row of the menu.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ContextMenuItem {
    pub label: String,
    /// A short hint at the right (a shortcut, or `3s` while a kill is armed).
    #[serde(default)]
    pub hint: String,
    /// A disabled row is drawn muted and has no hit box.
    pub enabled: bool,
    /// A destructive action: drawn in the hazard colour.
    #[serde(default)]
    pub danger: bool,
    /// A thin line above this row separates it from the group before.
    #[serde(default)]
    pub separator_before: bool,
}

/// What [`build_context_menu`] draws.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ContextMenuModel {
    /// What the menu is for (a terminal's name), drawn muted above the rows; empty for none.
    pub title: String,
    pub items: Vec<ContextMenuItem>,
    /// The row under the pointer or chosen with the arrow keys.
    pub selected: Option<usize>,
}

/// Height of one row at `theme`'s font size.
fn row_height(theme: &ThemeTokens) -> f32 {
    (clean_non_neg(theme.font_px).max(8.0) + 11.0).max(22.0)
}

fn font_px(theme: &ThemeTokens) -> f32 {
    clean_non_neg(theme.font_px).max(8.0)
}

fn hint_px(theme: &ThemeTokens) -> f32 {
    (font_px(theme) - 1.5).max(8.0)
}

/// The card's natural `(width, height)`, before it is fitted to a viewport.
#[must_use]
pub fn context_menu_size(model: &ContextMenuModel, theme: &ThemeTokens) -> (f32, f32) {
    let row_h = row_height(theme);
    let font = font_px(theme);
    let hint = hint_px(theme);
    let widest = model
        .items
        .iter()
        .map(|it| {
            let hint_w = if it.hint.is_empty() {
                0.0
            } else {
                HINT_GAP + theme.text_width(&it.hint, hint)
            };
            theme.text_width(&it.label, font) + hint_w
        })
        .chain(std::iter::once(theme.text_width(&model.title, hint)))
        .fold(0.0_f32, f32::max);
    let w =
        (widest + 2.0 * (PAD + ROW_PAD_X)).clamp(CONTEXT_MENU_MIN_WIDTH, CONTEXT_MENU_MAX_WIDTH);
    let mut h = 2.0 * PAD;
    if !model.title.is_empty() {
        h += row_h;
    }
    for (i, it) in model.items.iter().enumerate() {
        if it.separator_before && (i > 0 || !model.title.is_empty()) {
            h += SEPARATOR_H;
        }
        h += row_h;
    }
    (w, h)
}

/// Where the card goes for a click at `anchor` in a `viewport`: right of and below the pointer,
/// flipped to its left or above it where it would cross an edge, and always inside the viewport
/// (shrunk when the viewport is smaller than the card). `[x, y, width, height]`.
#[must_use]
pub fn context_menu_rect(
    model: &ContextMenuModel,
    theme: &ThemeTokens,
    anchor: (f32, f32),
    viewport: (f32, f32),
) -> [f32; 4] {
    let (vw, vh) = (clean_non_neg(viewport.0), clean_non_neg(viewport.1));
    let (nw, nh) = context_menu_size(model, theme);
    let m = CONTEXT_MENU_MARGIN.min(vw * 0.5).min(vh * 0.5);
    let w = nw.min((vw - 2.0 * m).max(0.0));
    let h = nh.min((vh - 2.0 * m).max(0.0));
    let place = |at: f32, size: f32, span: f32| {
        let at = if at.is_finite() { at } else { 0.0 };
        let start = if at + size > span - m && at - size >= m {
            at - size
        } else {
            at
        };
        start.clamp(m, (span - m - size).max(m))
    };
    [place(anchor.0, w, vw), place(anchor.1, h, vh), w, h]
}

/// Draws the card for a `size` (from [`context_menu_rect`]) in card-local coordinates, on a
/// soft drop shadow that reaches past the card (and so past the list's own size).
#[must_use]
pub fn build_context_menu(
    model: &ContextMenuModel,
    size: (f32, f32),
    theme: &ThemeTokens,
) -> UiDrawList {
    let (w, h) = (clean_non_neg(size.0), clean_non_neg(size.1));
    let mut dl = UiDrawList::new(w, h);
    let Some(card) = clip_to_bounds([0.0, 0.0, w, h], (w, h)) else {
        return dl;
    };
    let radius = safe_radius(theme.radius_md, card);
    // At the card's own depth: a shadow paints before the first rect at or above its `z`.
    dl.push_shadow(
        [card[0], card[1] + SHADOW_OFFSET_Y, card[2], card[3]],
        SHADOW_COLOR,
        radius,
        SHADOW_BLUR,
        0.0,
    );
    dl.rects.push(UiRect {
        rect: card,
        // Opaque, as the dock and the palette's card are: the HUD blends in linear light, so
        // even 4% of what is under a dark card reads through it as ghost text.
        fill: theme.bg_panel.with_alpha(1.0).0,
        border: theme.border_focused.with_alpha(0.85).0,
        border_width: safe_border(theme.border_width.max(1.0), card),
        radius,
        corners: 0,
        z: 0.0,
    });

    let row_h = row_height(theme);
    let font = font_px(theme);
    let hint = hint_px(theme);
    let inner_w = (w - 2.0 * PAD).max(0.0);
    let mut y = PAD;
    if !model.title.is_empty() {
        if let Some(r) = clip_to_bounds([PAD, y, inner_w, row_h], (w, h)) {
            dl.texts.push(UiText {
                pos: [r[0] + ROW_PAD_X, text_y_centered(r, hint)],
                text: theme
                    .fit(&model.title, (r[2] - 2.0 * ROW_PAD_X).max(0.0), hint)
                    .into_owned(),
                color: theme.text_muted.0,
                font_px: hint,
                max_width: Some((r[2] - 2.0 * ROW_PAD_X).max(0.0)),
                z: 0.2,
            });
        }
        y += row_h;
    }
    let hazard = [0.98, 0.42, 0.30, 1.0];
    for (i, item) in model.items.iter().enumerate() {
        let has_sep = item.separator_before && (i > 0 || !model.title.is_empty());
        let sep_h = if has_sep { SEPARATOR_H } else { 0.0 };
        let row_y = y + sep_h;
        // A row the card was too small to hold whole is left out, separator and hit box included.
        if row_y + row_h > h - PAD + 0.01 {
            y = row_y + row_h;
            continue;
        }
        if has_sep {
            let line = [
                PAD + ROW_PAD_X * 0.5,
                y + SEPARATOR_H * 0.5 - 0.5,
                inner_w - ROW_PAD_X,
                1.0,
            ];
            if let Some(r) = clip_to_bounds(line, (w, h)) {
                dl.rects.push(UiRect {
                    rect: r,
                    fill: theme.border_subtle.with_alpha(0.7).0,
                    border: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    corners: 0,
                    z: 0.1,
                });
            }
        }
        let row = [PAD, row_y, inner_w, row_h];
        y = row_y + row_h;
        let Some(r) = clip_to_bounds(row, (w, h)) else {
            continue;
        };
        let selected = item.enabled && model.selected == Some(i);
        if selected {
            dl.rects.push(UiRect {
                rect: r,
                fill: theme.bg_selected.0,
                border: theme.border_focused.with_alpha(0.6).0,
                border_width: safe_border(1.0, r),
                radius: safe_radius(theme.radius_sm, r),
                corners: 0,
                z: 0.1,
            });
        }
        let color = match (item.enabled, item.danger) {
            (false, _) => theme.text_muted.with_alpha(0.55).0,
            (true, true) => hazard,
            (true, false) => theme.text_primary.0,
        };
        let hint_w = if item.hint.is_empty() {
            0.0
        } else {
            theme.text_width(&item.hint, hint)
        };
        let inner_left = r[0] + ROW_PAD_X;
        let inner_right = (r[0] + r[2] - ROW_PAD_X).max(inner_left);
        let avail_w = inner_right - inner_left;
        let hint_draw_w = hint_w.min(avail_w);
        let label_room = (avail_w
            - if hint_draw_w > 0.0 {
                hint_draw_w + HINT_GAP
            } else {
                0.0
            })
        .max(0.0);
        dl.texts.push(UiText {
            pos: [inner_left, text_y_centered(r, font)],
            text: theme.fit(&item.label, label_room, font).into_owned(),
            color,
            font_px: font,
            max_width: Some(label_room),
            z: 0.2,
        });
        if hint_draw_w > 0.0 {
            let hint_x = (inner_right - hint_draw_w).max(inner_left);
            dl.texts.push(UiText {
                pos: [hint_x, text_y_centered(r, hint)],
                text: theme
                    .fit(&item.hint, (hint_draw_w + 1.0).min(avail_w), hint)
                    .into_owned(),
                color: if item.danger && item.enabled {
                    hazard
                } else {
                    theme.text_muted.0
                },
                font_px: hint,
                max_width: Some((hint_draw_w + 1.0).min(avail_w)),
                z: 0.2,
            });
        }
        if item.enabled {
            dl.hit_boxes.push(UiHitBox {
                id: format!("ctx:{i}"),
                rect: r,
            });
        }
    }
    dl
}

/// The row index of a [`build_context_menu`] hit id (`ctx:<index>`).
#[must_use]
pub fn parse_context_menu_hit(hit_id: &str) -> Option<usize> {
    hit_id.strip_prefix("ctx:")?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(label: &str, enabled: bool, sep: bool) -> ContextMenuItem {
        ContextMenuItem {
            label: label.to_owned(),
            hint: String::new(),
            enabled,
            danger: false,
            separator_before: sep,
        }
    }

    fn model() -> ContextMenuModel {
        let mut kill = item("Kill Terminal", true, true);
        kill.danger = true;
        kill.hint = "3s".to_owned();
        ContextMenuModel {
            title: "dev/t3 · builder".to_owned(),
            items: vec![
                item("Copy", false, false),
                item("Paste", true, false),
                item("Rename…", true, true),
                item("Split Right", true, true),
                item("Split Down", true, false),
                item("Hide Window", true, true),
                kill,
            ],
            selected: Some(2),
        }
    }

    fn inside(inner: [f32; 4], outer: [f32; 4]) -> bool {
        inner[0] >= outer[0] - 0.01
            && inner[1] >= outer[1] - 0.01
            && inner[0] + inner[2] <= outer[0] + outer[2] + 0.01
            && inner[1] + inner[3] <= outer[1] + outer[3] + 0.01
    }

    fn overlap(a: [f32; 4], b: [f32; 4]) -> bool {
        a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
    }

    #[test]
    fn the_card_floats_on_a_soft_shadow_drawn_before_it() {
        let theme = ThemeTokens::default();
        let m = model();
        let size = context_menu_size(&m, &theme);
        let dl = build_context_menu(&m, size, &theme);
        assert_eq!(dl.shadows.len(), 1);
        let s = dl.shadows[0];
        assert_eq!(s.rect, [0.0, 4.0, size.0, size.1]);
        assert_eq!(s.color, [0.0, 0.0, 0.0, 0.40]);
        assert_eq!(s.blur, 18.0);
        let card = &dl.rects[0];
        assert_eq!(card.rect, [0.0, 0.0, size.0, size.1]);
        assert_eq!(s.radius, card.radius);
        // At the card's depth, so it paints before the card and under it.
        assert!(s.z <= card.z);
        // An empty menu draws nothing, its shadow included.
        assert!(build_context_menu(&m, (0.0, 0.0), &theme)
            .shadows
            .is_empty());
    }

    #[test]
    fn each_enabled_row_has_one_hit_box_inside_the_card_and_none_overlap() {
        let theme = ThemeTokens::default();
        let m = model();
        let size = context_menu_size(&m, &theme);
        let dl = build_context_menu(&m, size, &theme);
        let ids: Vec<&str> = dl.hit_boxes.iter().map(|h| h.id.as_str()).collect();
        // Copy (0) is disabled: no hit box, so a click on it does nothing.
        assert_eq!(ids, ["ctx:1", "ctx:2", "ctx:3", "ctx:4", "ctx:5", "ctx:6"]);
        let card = [0.0, 0.0, size.0, size.1];
        for (i, a) in dl.hit_boxes.iter().enumerate() {
            assert!(inside(a.rect, card), "{} outside the card", a.id);
            for b in &dl.hit_boxes[i + 1..] {
                assert!(!overlap(a.rect, b.rect), "{} overlaps {}", a.id, b.id);
            }
        }
        // Rows stack top to bottom in model order, on whole-pixel-free but monotonic edges.
        let tops: Vec<f32> = dl.hit_boxes.iter().map(|h| h.rect[1]).collect();
        assert!(tops.windows(2).all(|p| p[0] < p[1]));
        // Every hit box is the same width and starts at the same x: the rows align.
        assert!(dl
            .hit_boxes
            .iter()
            .all(|h| h.rect[0] == dl.hit_boxes[0].rect[0] && h.rect[2] == dl.hit_boxes[0].rect[2]));
        assert_eq!(parse_context_menu_hit("ctx:6"), Some(6));
        assert_eq!(parse_context_menu_hit("palette:1"), None);
        assert_eq!(
            dl.hit_test(size.0 * 0.5, dl.hit_boxes[1].rect[1] + 2.0),
            Some("ctx:2")
        );
    }

    #[test]
    fn the_card_stays_inside_the_viewport_and_flips_at_edges() {
        let theme = ThemeTokens::default();
        let m = model();
        let (w, h) = context_menu_size(&m, &theme);
        let vp = (1200.0, 800.0);
        let view = [0.0, 0.0, vp.0, vp.1];

        // Room on both sides: right of and below the pointer.
        let r = context_menu_rect(&m, &theme, (100.0, 120.0), vp);
        assert_eq!(r, [100.0, 120.0, w, h]);

        // Near the bottom-right corner: flipped to the pointer's left and above it.
        let r = context_menu_rect(&m, &theme, (1190.0, 790.0), vp);
        assert_eq!(r, [1190.0 - w, 790.0 - h, w, h]);
        assert!(inside(r, view));

        // Every anchor, even off-screen or non-finite, lands inside.
        for anchor in [
            (-50.0, -50.0),
            (5000.0, 5000.0),
            (f32::NAN, f32::INFINITY),
            (600.0, 799.0),
            (1199.0, 0.0),
        ] {
            let r = context_menu_rect(&m, &theme, anchor, vp);
            assert!(inside(r, view), "{anchor:?} -> {r:?}");
        }

        // A viewport smaller than the card: shrunk to fit, rows that no longer fit left out.
        let tiny = (120.0, 90.0);
        let r = context_menu_rect(&m, &theme, (60.0, 40.0), tiny);
        assert!(inside(r, [0.0, 0.0, tiny.0, tiny.1]), "{r:?}");
        let dl = build_context_menu(&m, (r[2], r[3]), &theme);
        for hb in &dl.hit_boxes {
            assert!(
                inside(hb.rect, [0.0, 0.0, r[2], r[3]]),
                "{} {:?}",
                hb.id,
                hb.rect
            );
        }
        assert!(dl.hit_boxes.len() < 6);
    }

    #[test]
    fn width_follows_the_longest_label_within_bounds() {
        let theme = ThemeTokens::default();
        let mut m = ContextMenuModel {
            title: String::new(),
            items: vec![item("Copy", true, false)],
            selected: None,
        };
        assert_eq!(context_menu_size(&m, &theme).0, CONTEXT_MENU_MIN_WIDTH);
        m.items[0].label = "x".repeat(400);
        assert_eq!(context_menu_size(&m, &theme).0, CONTEXT_MENU_MAX_WIDTH);
        // The label is clipped to the row, never drawn past the card.
        let size = context_menu_size(&m, &theme);
        let dl = build_context_menu(&m, size, &theme);
        let text = &dl.texts[0];
        assert!(text.pos[0] + text.max_width.unwrap() <= size.0);
    }
}
