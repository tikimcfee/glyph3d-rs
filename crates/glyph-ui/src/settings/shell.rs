//! Top-level Settings window shell (`build_settings`), header, sidebar, search bar, and footer.

use super::layout::SettingsFrame;
use super::model::{SettingsModel, SettingsSearchModel, SettingsStatusTone, SettingsTabItem};
use super::painter::{Look, Painter};
use crate::draw::{text_y_centered, UiDrawList};
use crate::layout::clean_non_neg;
use crate::theme::ThemeTokens;

/// Build the native floating two-pane Stage Settings window surface.
///
/// All geometry is deterministic, finite, clamped inside `(0..size.0, 0..size.1)`, and renders
/// scrolled rows inside a hardware-clipped [`crate::UiClipRegion`] with strictly clipped hit boxes.
#[must_use]
pub fn build_settings(model: &SettingsModel, size: (f32, f32), theme: &ThemeTokens) -> UiDrawList {
    let (w, h) = (clean_non_neg(size.0), clean_non_neg(size.1));
    let mut p = Painter::new(w, h, theme);
    let Some(card) = p.clip([0.0, 0.0, w, h]) else {
        return p.finish();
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
        return p.finish();
    }

    let frame = SettingsFrame::compute(w, h);
    let body_h = h - (frame.header_h + frame.footer_h);
    if let Some(rect) = p.clip([0.0, 0.0, w, frame.header_h]) {
        p.header(rect, model.dirty);
    }
    if let Some(rect) = p.clip([0.0, frame.header_h, frame.sidebar_w, body_h]) {
        p.sidebar(rect, &model.tabs);
    }
    if let Some(rect) = p.clip([frame.sidebar_w, frame.header_h, w - frame.sidebar_w, body_h]) {
        p.content(rect, model);
    }
    if let Some(rect) = p.clip([0.0, frame.header_h + body_h, w, frame.footer_h]) {
        p.footer(rect, model);
    }
    p.finish()
}

impl Painter<'_> {
    /// Draggable title bar: accent, title, unsaved pill, close button.
    pub(super) fn header(&mut self, bar: [f32; 4], dirty: bool) {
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
            let x = title_x + self.theme.text_width(title, title_px) + 12.0;
            let w = self.theme.text_width("Unsaved", tiny_px) + 14.0;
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
            let w = self.theme.text_width(hint, tiny_px);
            let pos = [close_x - w - 12.0, text_y_centered(bar, tiny_px)];
            self.text(pos, hint, t.text_muted, tiny_px, w + 4.0, 0.12);
        }
        let close = [close_x, bar[1] + (bar[3] - size) * 0.5, size, size];
        let look = Look::new(t.bg_panel, t.border_subtle, 1.0, t.text_primary);
        self.button(close, "×", "settings:close", look, self.font_px, 0.14);
    }

    /// Category rail: a tab per category, then key hints where there is room.
    pub(super) fn sidebar(&mut self, rail: [f32; 4], tabs: &[SettingsTabItem]) {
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
        let count_w = self.theme.text_width(&count, self.tiny_px) + 10.0;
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

    /// Category title and subtitle, with a quiet right-aligned total item count when browsing.
    pub(super) fn section_header(&mut self, rect: [f32; 4], model: &SettingsModel, total: usize) {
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
            .map_or(0.0, |c| self.theme.text_width(c, tiny_px) + 14.0);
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
            let cw = self.theme.text_width(&count, tiny_px);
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
    pub(super) fn footer(&mut self, bar: [f32; 4], model: &SettingsModel) {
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
    pub(super) fn search_bar(&mut self, rect: [f32; 4], search: &SettingsSearchModel) {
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
        let count_w = self.theme.text_width(&count, tiny_px);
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
    pub(super) fn no_matches(&mut self, area: [f32; 4]) {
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
                let inset = (card[2] - self.theme.text_width(line, px)).max(0.0) * 0.5;
                let pos = [card[0] + inset.max(8.0), card[1] + dy];
                self.text(pos, line, color, px, (card[2] - 16.0).max(0.0), 0.16);
            }
        }
    }
}
