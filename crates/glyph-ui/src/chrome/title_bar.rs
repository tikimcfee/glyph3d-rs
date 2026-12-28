//! Window native titlebar surface builder (app badge, tabs/title, status badge, close button).

use serde::{Deserialize, Serialize};

use crate::draw::{
    clean_finite, clip_to_bounds, join_prefix_u64, safe_border, safe_radius, text_y_centered,
    UiDrawList, UiHitBox, UiRect, UiText,
};
use crate::layout::clean_non_neg;
use crate::theme::ThemeTokens;

/// Data model for one window's native titlebar surface.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TitleBarModel {
    pub window_id: u64,
    pub title: String,
    pub app_id: String,
    pub focused: bool,
    pub urgent: bool,
    pub tabs: Vec<(u64, String, bool)>,
    /// Optional status pill rendered next to the close button: `(label, sRGB accent color)`.
    #[serde(default)]
    pub status_badge: Option<(String, [f32; 4])>,
    /// Optional leading horizontal inset (logical px) shifting titlebar contents right to clear
    /// native macOS window traffic lights when the dock is collapsed or on the right.
    #[serde(default)]
    pub leading_inset: f32,
    /// True while this window is floating above the tiled strip.
    #[serde(default)]
    pub floating: bool,
    /// True when a floating window is parked on a single workspace instead of following the
    /// active viewport as a visitor.
    #[serde(default)]
    pub float_pinned: bool,
}

/// Precomputed horizontal row geometry for a single titlebar frame.
struct TitleBarMetrics {
    w: f32,
    h: f32,
    font_px: f32,
    badge_font_px: f32,
    tab_font_px: f32,
    leading: f32,
    gap: f32,
    inner_x: f32,
    inner_y: f32,
    inner_h: f32,
    close_sz: f32,
    show_app_badge: bool,
    show_pin: bool,
    has_tabs: bool,
    has_close: bool,
    app_est_w: f32,
    app_badge_w: f32,
    status_est_w: f32,
    status_badge_w: f32,
    pin_est_w: f32,
    pin_w: f32,
    center_w: f32,
}

impl TitleBarMetrics {
    fn compute<'a>(
        model: &'a TitleBarModel,
        w: f32,
        h: f32,
        theme: &ThemeTokens,
    ) -> (Self, Option<(&'a str, [f32; 4])>) {
        let font_px = clean_non_neg(theme.font_px).max(8.0);
        let badge_font_px = (font_px - 2.0).max(8.0);
        let tab_font_px = (font_px - 1.0).max(8.0);
        let pad_x = 10.0_f32.min(w * 0.25);
        let leading = clean_non_neg(model.leading_inset).min((w * 0.5).max(0.0));
        let pad_y = 3.0_f32.min(h * 0.25);
        let gap = 6.0_f32.min(w * 0.1);
        let inner_x = pad_x + leading;
        let inner_y = pad_y;
        let inner_w = (w - pad_x * 2.0 - leading).max(0.0);
        let inner_h = (h - pad_y * 2.0).max(0.0);

        let close_sz = (h - pad_y * 2.0).clamp(0.0, 20.0).min(inner_w);
        let show_app_badge = !model.app_id.is_empty() && inner_w >= 60.0;
        let status_badge = model
            .status_badge
            .as_ref()
            .filter(|(label, _)| !label.is_empty() && inner_w >= 100.0)
            .map(|(label, color)| (label.as_str(), *color));
        let has_tabs = model.tabs.len() > 1;
        let has_close = close_sz > 0.0;

        // Direct 1D horizontal row layout matching `Flow::Row`, `Align::Center`, `Edges::xy(pad_x, pad_y)`.
        let (app_est_w, app_badge_w) = if show_app_badge {
            let est = theme.text_width(&model.app_id, badge_font_px);
            (est, (est + 12.0).clamp(24.0, (w * 0.28).max(24.0)))
        } else {
            (0.0, 0.0)
        };
        // A status pill is never cut: `name: STATUS` whole when a quarter of the bar holds it,
        // else `STATUS` alone, at its own width.
        let status_badge = status_badge.map(|(label, color)| {
            let whole_w = theme.text_width(label, badge_font_px) + 12.0;
            if whole_w <= (w * 0.25).max(24.0) {
                (label, color)
            } else {
                let status = label.rsplit_once(": ").map_or(label, |(_, s)| s).trim();
                (status, color)
            }
        });
        let (status_est_w, status_badge_w) = if let Some((badge_label, _)) = status_badge {
            let est = theme.text_width(badge_label, badge_font_px);
            (est, (est + 12.0).max(24.0))
        } else {
            (0.0, 0.0)
        };

        let base_child_count = 1
            + usize::from(show_app_badge)
            + usize::from(status_badge.is_some())
            + usize::from(has_close);
        let base_gaps = if base_child_count > 1 {
            gap * (base_child_count - 1) as f32
        } else {
            0.0
        };
        let base_used_w =
            base_gaps + app_badge_w + status_badge_w + if has_close { close_sz } else { 0.0 };

        let pin_label = if model.float_pinned { "PIN" } else { "FLT" };
        let raw_pin_est_w = theme.text_width(pin_label, badge_font_px);
        let raw_pin_w = (raw_pin_est_w + 10.0).max(26.0);
        let show_pin = model.floating
            && inner_h >= 6.0
            && inner_w >= 88.0
            && (inner_w - base_used_w) >= raw_pin_w + gap + 12.0;
        let (pin_est_w, pin_w) = if show_pin {
            (raw_pin_est_w, raw_pin_w)
        } else {
            (0.0, 0.0)
        };

        let child_count = base_child_count + usize::from(show_pin);
        let total_gaps = if child_count > 1 {
            gap * (child_count - 1) as f32
        } else {
            0.0
        };
        let used_w = total_gaps
            + app_badge_w
            + status_badge_w
            + pin_w
            + if has_close { close_sz } else { 0.0 };
        let center_w = (inner_w - used_w).max(0.0);

        let metrics = Self {
            w,
            h,
            font_px,
            badge_font_px,
            tab_font_px,
            leading,
            gap,
            inner_x,
            inner_y,
            inner_h,
            close_sz,
            show_app_badge,
            show_pin,
            has_tabs,
            has_close,
            app_est_w,
            app_badge_w,
            status_est_w,
            status_badge_w,
            pin_est_w,
            pin_w,
            center_w,
        };
        (metrics, status_badge)
    }
}

/// Focused emitter for titlebar background, pills, tab chips, and close control.
struct TitleBarPainter<'a> {
    dl: UiDrawList,
    theme: &'a ThemeTokens,
    m: TitleBarMetrics,
}

impl TitleBarPainter<'_> {
    fn bounds(&self) -> (f32, f32) {
        (self.m.w, self.m.h)
    }

    fn draw_chrome(&mut self, bar_rect: [f32; 4], model: &TitleBarModel) {
        let theme = self.theme;
        // Tonal surface elevation distinguishes focused/urgent titlebars without duplicating the
        // slab's outer focus frame as a second full-box border.
        let fill = if model.urgent {
            let b = theme.bg_raised.0;
            let u = theme.border_urgent.0;
            [
                b[0] + (u[0] - b[0]) * 0.16,
                b[1] + (u[1] - b[1]) * 0.16,
                b[2] + (u[2] - b[2]) * 0.16,
                b[3].max(0.96),
            ]
        } else if model.focused {
            theme.bg_raised.0
        } else {
            theme.bg_bar.with_alpha(0.96).0
        };

        self.dl.rects.push(UiRect {
            rect: bar_rect,
            fill,
            border: [0.0; 4],
            border_width: 0.0,
            radius: safe_radius(theme.radius_md, bar_rect),
            corners: 4 | 8,
            z: 0.0,
        });

        // Subtle bottom hairline separating titlebar chrome from window content.
        if self.m.h >= 4.0 {
            let sep_color = if model.urgent {
                theme.border_urgent.with_alpha(0.65).0
            } else if model.focused {
                theme.border_subtle.with_alpha(0.55).0
            } else {
                theme.border_subtle.with_alpha(0.30).0
            };
            if let Some(sep_rect) =
                clip_to_bounds([0.0, self.m.h - 1.0, self.m.w, 1.0], self.bounds())
            {
                self.dl.rects.push(UiRect {
                    rect: sep_rect,
                    fill: sep_color,
                    border: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    corners: 0,
                    z: 0.05,
                });
            }
        }

        // Slim left accent indicator on focused or urgent windows (pad_x keeps text aligned whether lit or not).
        if (model.focused || model.urgent) && self.m.w >= 16.0 && self.m.h >= 10.0 {
            let stripe_color = if model.urgent {
                theme.border_urgent.0
            } else {
                theme.accent.with_alpha(0.78).0
            };
            let inset_y = (self.m.h * 0.24).clamp(3.0, 6.0);
            let stripe_h = (self.m.h - inset_y * 2.0).max(2.0);
            if let Some(stripe_rect) = clip_to_bounds(
                [4.0 + self.m.leading, inset_y, 2.0, stripe_h],
                self.bounds(),
            ) {
                self.dl.rects.push(UiRect {
                    rect: stripe_rect,
                    fill: stripe_color,
                    border: [0.0; 4],
                    border_width: 0.0,
                    radius: safe_radius(1.0, stripe_rect),
                    corners: 0,
                    z: 0.08,
                });
            }
        }

        // Base drag handle hit box starts past any leading inset (e.g. macOS native window
        // traffic lights) so hovering over those controls does not show Stage's Grab cursor or
        // steal clicks; tab chips and close button are pushed afterwards so reverse-order
        // hit_test gives them priority over dragging.
        let drag_w = (self.m.w - self.m.leading).max(0.0);
        if let Some(drag_rect) =
            clip_to_bounds([self.m.leading, 0.0, drag_w, self.m.h], self.bounds())
        {
            self.dl.hit_boxes.push(UiHitBox {
                id: join_prefix_u64("titlebar:", model.window_id),
                rect: drag_rect,
            });
        }
    }

    fn draw_app_badge(&mut self, x: f32, model: &TitleBarModel) {
        let theme = self.theme;
        let raw_rect = [x, self.m.inner_y, self.m.app_badge_w, self.m.inner_h];
        if let Some(rect) = clip_to_bounds(raw_rect, self.bounds()) {
            self.dl.rects.push(UiRect {
                rect,
                fill: if model.focused {
                    theme.bg_selected.with_alpha(0.55).0
                } else {
                    theme.bg_panel.with_alpha(0.65).0
                },
                border: [0.0; 4],
                border_width: 0.0,
                radius: safe_radius(theme.radius_sm, rect),
                corners: 0,
                z: 0.1,
            });
            if rect[2] > 6.0 {
                let tx = rect[0] + ((rect[2] - self.m.app_est_w).max(0.0) * 0.5).min(6.0);
                self.dl.texts.push(UiText {
                    pos: [tx, text_y_centered(rect, self.m.badge_font_px)],
                    text: theme
                        .fit(
                            &model.app_id,
                            (rect[2] - 8.0).max(0.0),
                            self.m.badge_font_px,
                        )
                        .into_owned(),
                    color: if model.focused {
                        theme.accent.with_alpha(0.95).0
                    } else {
                        theme.text_muted.with_alpha(0.75).0
                    },
                    font_px: self.m.badge_font_px,
                    max_width: Some((rect[2] - 8.0).max(0.0)),
                    z: 0.2,
                });
            }
        }
    }

    fn draw_tabs(&mut self, center_x: f32, model: &TitleBarModel) {
        let theme = self.theme;
        let tab_gap = 4.0_f32.min(self.m.w * 0.05);
        let tab_count = model.tabs.len();
        let tab_total_gaps = tab_gap * (tab_count - 1) as f32;
        let tab_w = ((self.m.center_w - tab_total_gaps).max(0.0) / tab_count as f32).min(180.0);
        let mut tx = center_x;
        for (tab_id, tab_label, tab_active) in &model.tabs {
            let raw_tab = [tx, self.m.inner_y, tab_w, self.m.inner_h];
            tx += tab_w + tab_gap;
            if let Some(rect) = clip_to_bounds(raw_tab, self.bounds()) {
                let (tab_fill, tab_border, tab_bw, tab_text) = if *tab_active {
                    let (b, bw) = if model.urgent {
                        (theme.border_urgent.0, 1.0)
                    } else {
                        ([0.0; 4], 0.0)
                    };
                    (theme.bg_selected.0, b, bw, theme.text_primary.0)
                } else {
                    (
                        theme.bg_panel.with_alpha(0.55).0,
                        [0.0; 4],
                        0.0,
                        theme.text_muted.0,
                    )
                };
                self.dl.rects.push(UiRect {
                    rect,
                    fill: tab_fill,
                    border: tab_border,
                    border_width: safe_border(tab_bw, rect),
                    radius: safe_radius(theme.radius_sm, rect),
                    corners: 0,
                    z: 0.12,
                });
                if rect[2] > 8.0 && !tab_label.is_empty() {
                    self.dl.texts.push(UiText {
                        pos: [rect[0] + 6.0, text_y_centered(rect, self.m.tab_font_px)],
                        text: theme
                            .fit(tab_label, (rect[2] - 12.0).max(0.0), self.m.tab_font_px)
                            .into_owned(),
                        color: tab_text,
                        font_px: self.m.tab_font_px,
                        max_width: Some((rect[2] - 12.0).max(0.0)),
                        z: 0.2,
                    });
                }
                self.dl.hit_boxes.push(UiHitBox {
                    id: join_prefix_u64("tab:", *tab_id),
                    rect,
                });
            }
        }
    }

    fn draw_title(&mut self, center_x: f32, model: &TitleBarModel) {
        let theme = self.theme;
        if let Some(rect) = clip_to_bounds(
            [center_x, self.m.inner_y, self.m.center_w, self.m.inner_h],
            self.bounds(),
        ) {
            if rect[2] > 4.0 {
                self.dl.texts.push(UiText {
                    pos: [rect[0] + 2.0, text_y_centered(rect, self.m.font_px)],
                    text: theme
                        .fit(&model.title, (rect[2] - 4.0).max(0.0), self.m.font_px)
                        .into_owned(),
                    color: if model.focused {
                        theme.text_primary.0
                    } else {
                        theme.text_muted.0
                    },
                    font_px: self.m.font_px,
                    max_width: Some((rect[2] - 4.0).max(0.0)),
                    z: 0.2,
                });
            }
        }
    }

    fn draw_status_badge(&mut self, x: f32, badge_label: &str, badge_color: [f32; 4]) {
        let raw_rect = [x, self.m.inner_y, self.m.status_badge_w, self.m.inner_h];
        if let Some(rect) = clip_to_bounds(raw_rect, self.bounds()) {
            let r = clean_finite(badge_color[0]).clamp(0.0, 1.0);
            let g = clean_finite(badge_color[1]).clamp(0.0, 1.0);
            let b = clean_finite(badge_color[2]).clamp(0.0, 1.0);
            self.dl.rects.push(UiRect {
                rect,
                fill: [r, g, b, 0.18],
                border: [0.0; 4],
                border_width: 0.0,
                radius: safe_radius(self.theme.radius_sm, rect),
                corners: 0,
                z: 0.1,
            });
            if rect[2] > 6.0 {
                let pad = ((rect[2] - self.m.status_est_w) * 0.5)
                    .max(4.0)
                    .min(rect[2] * 0.5);
                self.dl.texts.push(UiText {
                    pos: [rect[0] + pad, text_y_centered(rect, self.m.badge_font_px)],
                    text: badge_label.to_owned(),
                    color: [r, g, b, 0.95],
                    font_px: self.m.badge_font_px,
                    max_width: Some((rect[2] - 8.0).max(0.0)),
                    z: 0.2,
                });
            }
        }
    }

    fn draw_pin_chip(&mut self, x: f32, model: &TitleBarModel) {
        let theme = self.theme;
        let raw_rect = [x, self.m.inner_y, self.m.pin_w, self.m.inner_h];
        if let Some(rect) = clip_to_bounds(raw_rect, self.bounds()) {
            let (fill, border, border_width, text_color, label) = if model.float_pinned {
                (
                    theme.accent.with_alpha(0.22).0,
                    theme.accent.with_alpha(0.72).0,
                    safe_border(1.0, rect),
                    theme.accent.with_alpha(0.98).0,
                    "PIN",
                )
            } else {
                (
                    theme.bg_panel.with_alpha(0.45).0,
                    theme.border_subtle.with_alpha(0.45).0,
                    safe_border(1.0, rect),
                    theme.text_muted.with_alpha(0.82).0,
                    "FLT",
                )
            };
            self.dl.rects.push(UiRect {
                rect,
                fill,
                border,
                border_width,
                radius: safe_radius(theme.radius_sm, rect),
                corners: 0,
                z: 0.14,
            });
            if rect[2] > 6.0 {
                let pad = ((rect[2] - self.m.pin_est_w) * 0.5)
                    .max(3.0)
                    .min(rect[2] * 0.5);
                self.dl.texts.push(UiText {
                    pos: [rect[0] + pad, text_y_centered(rect, self.m.badge_font_px)],
                    text: label.to_owned(),
                    color: text_color,
                    font_px: self.m.badge_font_px,
                    max_width: Some((rect[2] - 6.0).max(0.0)),
                    z: 0.24,
                });
            }
            self.dl.hit_boxes.push(UiHitBox {
                id: join_prefix_u64("titlebar:pin:", model.window_id),
                rect,
            });
        }
    }

    fn draw_close_button(&mut self, x: f32, model: &TitleBarModel) {
        let theme = self.theme;
        let close_y = self.m.inner_y + (self.m.inner_h - self.m.close_sz).max(0.0) * 0.5;
        if let Some(rect) = clip_to_bounds(
            [x, close_y, self.m.close_sz, self.m.close_sz],
            self.bounds(),
        ) {
            self.dl.rects.push(UiRect {
                rect,
                fill: if model.urgent {
                    theme.border_urgent.with_alpha(0.22).0
                } else if model.focused {
                    theme.bg_panel.with_alpha(0.55).0
                } else {
                    theme.bg_panel.with_alpha(0.32).0
                },
                border: if model.urgent {
                    theme.border_urgent.with_alpha(0.80).0
                } else {
                    [0.0; 4]
                },
                border_width: if model.urgent {
                    safe_border(1.0, rect)
                } else {
                    0.0
                },
                radius: safe_radius(theme.radius_sm, rect),
                corners: 0,
                z: 0.15,
            });
            if rect[2] >= 6.0 && rect[3] >= 6.0 {
                let glyph_px = (rect[3] * 0.72).min(self.m.font_px).max(6.0);
                let gx = rect[0] + ((rect[2] - theme.text_width("×", glyph_px)).max(0.0) * 0.5);
                self.dl.texts.push(UiText {
                    pos: [gx, text_y_centered(rect, glyph_px)],
                    text: "×".to_owned(),
                    color: if model.urgent {
                        theme.border_urgent.0
                    } else if model.focused {
                        theme.text_primary.with_alpha(0.82).0
                    } else {
                        theme.text_muted.with_alpha(0.70).0
                    },
                    font_px: glyph_px,
                    max_width: Some(rect[2]),
                    z: 0.25,
                });
            }
            self.dl.hit_boxes.push(UiHitBox {
                id: join_prefix_u64("close:", model.window_id),
                rect,
            });
        }
    }
}

/// Build one window's native titlebar surface (with optional `app_id` pill, tab chips, drag handle,
/// and close button).
#[must_use]
pub fn build_title_bar(model: &TitleBarModel, width: f32, theme: &ThemeTokens) -> UiDrawList {
    let w = clean_non_neg(width);
    let h = clean_non_neg(theme.titlebar_height);
    let Some(bar_rect) = clip_to_bounds([0.0, 0.0, w, h], (w, h)) else {
        return UiDrawList::new(w, h);
    };

    let (m, status_badge) = TitleBarMetrics::compute(model, w, h, theme);
    let extra_tabs = if m.has_tabs { model.tabs.len() } else { 0 };
    let dl = UiDrawList::with_capacity(
        w,
        h,
        4 + extra_tabs
            + usize::from(m.show_app_badge)
            + usize::from(status_badge.is_some())
            + usize::from(m.show_pin),
        2 + extra_tabs
            + usize::from(m.show_app_badge)
            + usize::from(status_badge.is_some())
            + usize::from(m.show_pin),
        1 + extra_tabs + usize::from(m.show_pin) + usize::from(m.has_close),
    );

    let mut painter = TitleBarPainter { dl, theme, m };
    painter.draw_chrome(bar_rect, model);

    let mut cursor_x = painter.m.inner_x;

    // Compact borderless app_id pill badge.
    if painter.m.show_app_badge {
        painter.draw_app_badge(cursor_x, model);
        cursor_x += painter.m.app_badge_w + painter.m.gap;
    }

    let center_x = cursor_x;
    cursor_x += painter.m.center_w + painter.m.gap;

    if painter.m.has_tabs {
        painter.draw_tabs(center_x, model);
    } else if !model.title.is_empty() {
        painter.draw_title(center_x, model);
    }

    // Optional borderless low-contrast status pill badge right before pin/close controls.
    if let Some((badge_label, badge_color)) = status_badge {
        painter.draw_status_badge(cursor_x, badge_label, badge_color);
        cursor_x += painter.m.status_badge_w + painter.m.gap;
    }

    // Compact visitor/pin toggle chip on floating windows.
    if painter.m.show_pin {
        painter.draw_pin_chip(cursor_x, model);
        cursor_x += painter.m.pin_w + painter.m.gap;
    }

    // Quiet borderless close button (urgent retains a warm coral outline).
    if painter.m.has_close {
        painter.draw_close_button(cursor_x, model);
    }

    painter.dl
}

#[cfg(test)]
mod tests {
    use super::*;

    fn center_of(rect: [f32; 4]) -> (f32, f32) {
        (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5)
    }

    fn rects_overlap(a: [f32; 4], b: [f32; 4]) -> bool {
        let eps = 1e-3;
        a[0] + eps < b[0] + b[2]
            && b[0] + eps < a[0] + a[2]
            && a[1] + eps < b[1] + b[3]
            && b[1] + eps < a[1] + a[3]
    }

    fn assert_all_in_bounds(dl: &UiDrawList) {
        let eps = 1e-3;
        for r in &dl.rects {
            assert!(r.rect.iter().all(|v| v.is_finite() && *v >= 0.0));
            assert!(r.rect[0] + r.rect[2] <= dl.size.0 + eps);
            assert!(r.rect[1] + r.rect[3] <= dl.size.1 + eps);
        }
        for hb in &dl.hit_boxes {
            assert!(hb.rect.iter().all(|v| v.is_finite() && *v >= 0.0));
            assert!(hb.rect[0] + hb.rect[2] <= dl.size.0 + eps);
            assert!(hb.rect[1] + hb.rect[3] <= dl.size.1 + eps);
        }
    }

    #[test]
    fn non_floating_windows_are_unchanged_and_emit_no_pin_hitbox() {
        let theme = ThemeTokens::dark();
        let tiled = TitleBarModel {
            window_id: 77,
            title: "Shell".into(),
            app_id: "term".into(),
            focused: true,
            floating: false,
            float_pinned: false,
            ..TitleBarModel::default()
        };
        let tiled_with_stale_pin = TitleBarModel {
            float_pinned: true,
            ..tiled.clone()
        };
        let dl = build_title_bar(&tiled, 480.0, &theme);
        let dl_stale = build_title_bar(&tiled_with_stale_pin, 480.0, &theme);
        assert_all_in_bounds(&dl);
        assert_eq!(dl, dl_stale);
        assert!(!dl
            .hit_boxes
            .iter()
            .any(|h| h.id.starts_with("titlebar:pin:")));
        assert!(!dl.texts.iter().any(|t| t.text == "PIN" || t.text == "FLT"));
    }

    #[test]
    fn floating_pin_chip_emits_hitbox_distinguishes_states_and_never_overlaps() {
        let theme = ThemeTokens::dark();
        let visitor = TitleBarModel {
            window_id: 42,
            title: "Floating Shell".into(),
            app_id: "term".into(),
            focused: true,
            floating: true,
            float_pinned: false,
            status_badge: Some(("RUN".into(), [0.2, 0.8, 0.5, 1.0])),
            tabs: vec![(42, "shell-1".into(), true), (43, "shell-2".into(), false)],
            ..TitleBarModel::default()
        };
        let parked = TitleBarModel {
            float_pinned: true,
            ..visitor.clone()
        };

        let dl_vis = build_title_bar(&visitor, 520.0, &theme);
        let dl_pin = build_title_bar(&parked, 520.0, &theme);
        assert_all_in_bounds(&dl_vis);
        assert_all_in_bounds(&dl_pin);

        // Pin hit box wins reverse-order hit_test over base drag handle `titlebar:42`.
        let vis_hb = dl_vis
            .hit_boxes
            .iter()
            .find(|h| h.id == "titlebar:pin:42")
            .expect("visitor pin hitbox");
        let (px, py) = center_of(vis_hb.rect);
        assert_eq!(dl_vis.hit_test(px, py), Some("titlebar:pin:42"));

        let pin_hb = dl_pin
            .hit_boxes
            .iter()
            .find(|h| h.id == "titlebar:pin:42")
            .expect("parked pin hitbox");
        let (ppx, ppy) = center_of(pin_hb.rect);
        assert_eq!(dl_pin.hit_test(ppx, ppy), Some("titlebar:pin:42"));

        // Distinct muted visitor (`FLT`) vs accent parked (`PIN`) styling.
        let vis_text = dl_vis.texts.iter().find(|t| t.text == "FLT").unwrap();
        let pin_text = dl_pin.texts.iter().find(|t| t.text == "PIN").unwrap();
        assert_ne!(vis_text.color, pin_text.color);
        assert_eq!(pin_text.color, theme.accent.with_alpha(0.98).0);

        // No overlap with close button, status badge, or tabs.
        let close_hb = dl_vis
            .hit_boxes
            .iter()
            .find(|h| h.id == "close:42")
            .unwrap();
        assert!(!rects_overlap(vis_hb.rect, close_hb.rect));
        assert!(vis_hb.rect[0] + vis_hb.rect[2] <= close_hb.rect[0] + 1e-3);
        for tab_hb in dl_vis.hit_boxes.iter().filter(|h| h.id.starts_with("tab:")) {
            assert!(!rects_overlap(vis_hb.rect, tab_hb.rect));
        }
        let status_rect = dl_vis
            .rects
            .iter()
            .find(|r| r.fill == [0.2, 0.8, 0.5, 0.18])
            .expect("status badge");
        assert!(!rects_overlap(vis_hb.rect, status_rect.rect));
        assert!(status_rect.rect[0] + status_rect.rect[2] <= vis_hb.rect[0] + 1e-3);
    }

    #[test]
    fn floating_pin_chip_omits_gracefully_on_ultra_narrow_titlebars() {
        let theme = ThemeTokens::dark();
        let narrow_float = TitleBarModel {
            window_id: 9,
            title: "Tiny".into(),
            app_id: "term".into(),
            focused: true,
            floating: true,
            float_pinned: true,
            ..TitleBarModel::default()
        };
        for width in [0.0, 20.0, 60.0, 80.0] {
            let dl = build_title_bar(&narrow_float, width, &theme);
            assert_all_in_bounds(&dl);
            assert!(
                !dl.hit_boxes
                    .iter()
                    .any(|h| h.id.starts_with("titlebar:pin:")),
                "width {width} should omit pin chip cleanly"
            );
        }
    }
}
