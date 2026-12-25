//! Top-level Guide window shell (`build_guide`), header, scrollable TOC sidebar, search bar, and footer.

use super::layout::{
    clean_scroll, guide_layout_metrics_for, rendered_line_range_for, GuideFrame, CONTENT_GAP,
    CONTENT_PAD, SEARCH_BAR_H, SECTION_HEADER_H, SIDEBAR_HINT_RESERVE, SIDEBAR_PAD,
    SIDEBAR_TAB_GAP, SIDEBAR_TAB_H,
};
use super::model::{GuideModel, GuideTabItem};
use super::painter::{Look, Painter};
use crate::draw::{clip_to_bounds, text_y_centered, UiDrawList};
use crate::layout::clean_non_neg;
use crate::scroll::SCROLLBAR_GUTTER_PX;
use crate::theme::ThemeTokens;

/// Build the native floating Stage User Guide / File Viewer surface.
///
/// All geometry is deterministic, finite, clamped inside `(0..size.0, 0..size.1)`, and passes
/// [`crate::validate_draw_list`].
#[must_use]
pub fn build_guide(model: &GuideModel, size: (f32, f32), theme: &ThemeTokens) -> UiDrawList {
    let (w, h) = (clean_non_neg(size.0), clean_non_neg(size.1));
    let mut p = Painter::new(w, h, model, theme);
    let Some(card) = p.clip([0.0, 0.0, w, h]) else {
        return p.finish();
    };
    let roomy = w >= 120.0 && h >= 120.0;
    let outline = theme.border_width.max(if roomy { 1.5 } else { 0.0 });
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

    let frame = GuideFrame::compute(w, h, model);
    let body_h = h - (frame.header_h + frame.footer_h);

    if let Some(rect) = p.clip([0.0, 0.0, w, frame.header_h]) {
        p.header(rect, model);
    }
    if frame.show_sidebar {
        if let Some(rect) = p.clip([0.0, frame.header_h, frame.sidebar_w, body_h]) {
            p.sidebar(rect, model);
        }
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
    fn header(&mut self, bar: [f32; 4], model: &GuideModel) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        self.bar(bar, t.bg_raised, 4 | 8);
        // Header drag hit box is emitted before buttons so Back / Close win on overlap.
        self.hit("guide:header", bar);
        let accent = [bar[0] + 12.0, bar[1] + 9.0, 4.0, (bar[3] - 18.0).max(4.0)];
        if let Some(accent) = self.clip(accent) {
            self.flat(accent, t.accent, 2.0, 0.1);
        }

        let mut cursor_x = bar[0] + 24.0;
        let btn_size = (bar[3] - 12.0).clamp(18.0, 24.0);
        let close_x = bar[0] + bar[2] - btn_size - 8.0;

        if model.can_go_back && bar[2] >= 260.0 {
            let back_w = 56.0;
            let back_rect = [
                cursor_x,
                bar[1] + (bar[3] - btn_size) * 0.5,
                back_w,
                btn_size,
            ];
            let look = Look::new(t.bg_panel, t.border_subtle, 1.0, t.text_primary);
            self.button(back_rect, "< Back", "guide:nav:back", look, tiny_px, 0.14);
            cursor_x += back_w + 10.0;
        }

        let title = if model.window_title.trim().is_empty() {
            "Stage User Guide"
        } else {
            model.window_title.trim()
        };
        let title_px = (self.font_px + 1.0).clamp(10.0, 19.0);
        let hint_reserve = if bar[2] >= 520.0 && model.subtitle.is_empty() {
            116.0
        } else {
            12.0
        };
        let avail_for_title = (close_x - cursor_x - hint_reserve).max(24.0);
        self.text(
            [cursor_x, text_y_centered(bar, title_px)],
            title,
            t.text_primary,
            title_px,
            avail_for_title,
            0.12,
        );

        let title_w = self.text_width(title, title_px).min(avail_for_title);
        if !model.subtitle.is_empty() {
            let sub_x = cursor_x + title_w + 10.0;
            let sub_max = (close_x - sub_x - 12.0).max(0.0);
            if sub_max >= 40.0 {
                self.text(
                    [sub_x, text_y_centered(bar, tiny_px)],
                    &model.subtitle,
                    t.text_muted,
                    tiny_px,
                    sub_max,
                    0.12,
                );
            }
        } else if bar[2] >= 520.0 {
            let hint = "drag bar to move";
            let w = self.text_width(hint, tiny_px);
            let pos = [close_x - w - 12.0, text_y_centered(bar, tiny_px)];
            self.text(pos, hint, t.text_muted, tiny_px, w + 4.0, 0.12);
        }

        let close = [
            close_x,
            bar[1] + (bar[3] - btn_size) * 0.5,
            btn_size,
            btn_size,
        ];
        let look = Look::new(t.bg_panel, t.border_subtle, 1.0, t.text_primary);
        self.button(close, "×", "guide:close", look, self.font_px, 0.14);
    }

    fn sidebar(&mut self, rail: [f32; 4], model: &GuideModel) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        self.flat(rail, t.bg_bar.with_alpha(1.0), 0.0, 0.04);
        if let Some(divider) = self.clip([rail[0] + rail[2] - 1.0, rail[1], 1.0, rail[3]]) {
            self.flat(divider, t.border_subtle, 0.0, 0.08);
        }

        let metrics = guide_layout_metrics_for(model, self.canvas.bounds(), self.content.font_px);
        let Some(vp) = clip_to_bounds(metrics.sidebar_viewport, self.canvas.bounds()) else {
            return;
        };
        self.hit("guide:sidebar", vp);

        let total = model.tabs.len();
        let scroll = clean_scroll(model.sidebar_scroll_px, metrics.sidebar_max_scroll_px);
        let has_sb = metrics.sidebar_max_scroll_px > 0.5 && vp[2] > SCROLLBAR_GUTTER_PX + 40.0;
        let tab_w =
            (vp[2] - SIDEBAR_PAD * 2.0 - if has_sb { SCROLLBAR_GUTTER_PX } else { 0.0 }).max(0.0);

        if total > 0 && tab_w > 4.0 && vp[3] > 2.0 {
            let pitch = SIDEBAR_TAB_H + SIDEBAR_TAB_GAP;
            let first =
                (((scroll - SIDEBAR_PAD - 2.0) / pitch).floor().max(0.0) as usize).min(total);
            let end = (((scroll + vp[3] - SIDEBAR_PAD + 2.0) / pitch)
                .ceil()
                .max(0.0) as usize)
                .min(total)
                .max(first);
            self.begin_clip(vp, end.saturating_sub(first));
            for idx in first..end {
                let ty = vp[1] + SIDEBAR_PAD + idx as f32 * pitch - scroll;
                self.tab(
                    [vp[0] + SIDEBAR_PAD, ty, tab_w, SIDEBAR_TAB_H],
                    &model.tabs[idx],
                );
            }
            self.end_clip();
        }

        if has_sb {
            let _ = self.canvas.paint_scrollbar(
                vp,
                metrics.sidebar_content_height,
                scroll,
                self.theme,
                0.28,
            );
        }

        let show_hints =
            rail[2] > 100.0 && metrics.sidebar_content_height + SIDEBAR_HINT_RESERVE <= rail[3];
        if show_hints {
            let hint_y = rail[1] + rail[3] - 46.0;
            let max_width = (rail[2] - SIDEBAR_PAD * 2.0).max(0.0);
            let hints = ["/: search  Esc: close", "Up/Dn/PgUp/PgDn", "Wheel: scroll"];
            for (i, hint) in hints.into_iter().enumerate() {
                let pos = [rail[0] + SIDEBAR_PAD, hint_y + i as f32 * (tiny_px + 3.0)];
                self.text(
                    pos,
                    hint,
                    t.text_muted.with_alpha(0.72),
                    tiny_px,
                    max_width,
                    0.12,
                );
            }
        }
    }

    fn tab(&mut self, rect: [f32; 4], tab: &GuideTabItem) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        let (fill, outline, label_color) = if tab.active {
            (t.bg_selected, (t.border_focused, 1.5), t.text_primary)
        } else {
            (
                t.bg_raised.with_alpha(0.45),
                (t.border_subtle.with_alpha(0.45), 1.0),
                t.text_muted,
            )
        };
        self.outlined(rect, fill, outline, t.radius_sm, 0.1);
        if tab.active {
            let marker = [rect[0] + 2.0, rect[1] + 5.0, 3.0, (rect[3] - 10.0).max(4.0)];
            if let Some(marker) = self.clip(marker) {
                self.flat(marker, t.accent, 1.5, 0.14);
            }
        }

        let badge_reserve = if let Some(count) = tab.match_count {
            let s = count.to_string();
            let bw = self.text_width(&s, tiny_px) + 10.0;
            let bh = 16.0_f32.min(rect[3] - 6.0);
            let bx = rect[0] + rect[2] - bw - 5.0;
            let by = rect[1] + (rect[3] - bh) * 0.5;
            if let Some(badge) = self.clip([bx, by, bw, bh]) {
                self.flat(badge, t.bg_panel.with_alpha(0.8), t.radius_sm, 0.14);
                let tx = badge[0] + ((badge[2] - self.text_width(&s, tiny_px)).max(0.0) * 0.5);
                self.text(
                    [tx, text_y_centered(badge, tiny_px)],
                    s,
                    if count > 0 { t.accent } else { t.text_muted },
                    tiny_px,
                    (badge[2] - 4.0).max(0.0),
                    0.18,
                );
            }
            bw + 8.0
        } else {
            4.0
        };

        let pos = [rect[0] + 9.0, text_y_centered(rect, tiny_px)];
        let max_w = (rect[2] - badge_reserve - 12.0).max(12.0);
        self.text(pos, &tab.title, label_color, tiny_px, max_w, 0.16);
        self.hit(format!("guide:tab:{}", tab.id), rect);
    }

    fn content(&mut self, pane: [f32; 4], model: &GuideModel) {
        let t = self.theme;
        self.flat(pane, t.bg_panel.with_alpha(1.0), 0.0, 0.04);
        let x = pane[0] + CONTENT_PAD;
        let w = (pane[2] - CONTENT_PAD * 2.0).max(0.0);
        let mut y = pane[1] + CONTENT_PAD;
        let bottom = pane[1] + pane[3] - CONTENT_PAD;
        let total = model.lines.len();

        let mut chrome_fits = false;
        if y + SEARCH_BAR_H <= bottom && w > 40.0 {
            self.search_bar([x, y, w, SEARCH_BAR_H], model);
            y += SEARCH_BAR_H + CONTENT_GAP;
            if y + SECTION_HEADER_H <= bottom && w > 20.0 {
                self.section_header([x, y, w, SECTION_HEADER_H], model, total);
                y += SECTION_HEADER_H + CONTENT_GAP;
                chrome_fits = true;
            }
        }

        let view_h = if chrome_fits {
            (bottom - y).max(0.0)
        } else {
            0.0
        };
        let line_h = self.content.line_h;
        if view_h < line_h || w <= 4.0 {
            return;
        }
        let Some(vp) = clip_to_bounds([x, y, w, view_h], self.canvas.bounds()) else {
            return;
        };
        self.hit("guide:body", vp);

        let (start, end) =
            rendered_line_range_for(model, self.canvas.bounds(), self.content.font_px);
        if start >= end {
            return;
        }

        let content_h = total as f32 * line_h;
        let max_scroll = (content_h - vp[3]).max(0.0);
        let scroll = clean_scroll(model.scroll_px, max_scroll);
        let has_sb = max_scroll > 0.5 && vp[2] > SCROLLBAR_GUTTER_PX + 40.0;
        let text_w = (vp[2] - if has_sb { SCROLLBAR_GUTTER_PX } else { 0.0 }).max(20.0);

        self.begin_clip(vp, end - start);
        for (offset, line) in model.lines[start..end].iter().enumerate() {
            let line_idx = start + offset;
            let ly = vp[1] + line_idx as f32 * line_h - scroll;
            self.draw_line([vp[0], ly, text_w, line_h], line, model.focus_line);
        }
        self.end_clip();

        if has_sb {
            let _ = self
                .canvas
                .paint_scrollbar(vp, content_h, scroll, self.theme, 0.28);
        }
    }

    fn search_bar(&mut self, rect: [f32; 4], model: &GuideModel) {
        let t = self.theme;
        let has_query = !model.search_query.is_empty();
        let border = if model.search_focused {
            (t.border_focused, 1.5)
        } else {
            (t.border_subtle, 1.0)
        };
        let clear_w = if has_query { 24.0 } else { 0.0 };
        let input_w = (rect[2] - clear_w - if has_query { 6.0 } else { 0.0 }).max(20.0);
        if let Some(box_rect) = self.clip([rect[0], rect[1], input_w, rect[3]]) {
            self.outlined(box_rect, t.bg_raised, border, t.radius_sm, 0.08);
            self.hit("guide:search:input", box_rect);
            let label = if has_query {
                if model.search_focused {
                    format!("Search: {}|", model.search_query)
                } else {
                    format!("Search: {}", model.search_query)
                }
            } else if model.search_focused {
                "Type to filter...".to_owned()
            } else {
                "Press / or click to filter...".to_owned()
            };
            let color = if has_query {
                t.text_primary
            } else {
                t.text_muted
            };
            self.text(
                [box_rect[0] + 10.0, text_y_centered(box_rect, self.small_px)],
                label,
                color,
                self.small_px,
                (box_rect[2] - 20.0).max(0.0),
                0.14,
            );
        }
        if has_query {
            let clear_rect = [rect[0] + input_w + 6.0, rect[1], clear_w, rect[3]];
            let look = Look::new(t.bg_raised, t.border_subtle, 1.0, t.text_primary);
            self.button(
                clear_rect,
                "×",
                "guide:search:clear",
                look,
                self.small_px,
                0.12,
            );
        }
    }

    fn section_header(&mut self, rect: [f32; 4], model: &GuideModel, total: usize) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        let [x, y, w, h] = rect;
        let filtering = !model.search_query.trim().is_empty();
        let count_text = (!filtering && total > 0).then(|| {
            if total == 1 {
                "1 line".to_owned()
            } else {
                format!("{total} lines")
            }
        });
        let count_reserve = count_text
            .as_deref()
            .map_or(0.0, |c| self.text_width(c, tiny_px) + 14.0);
        let title_max = (w - count_reserve).max(40.0);
        let title = if !filtering {
            model.active_title.clone()
        } else {
            format!(
                "Search \"{}\" ({} matches)",
                model.search_query.trim(),
                model.search_match_count
            )
        };
        self.text(
            [x, text_y_centered(rect, self.font_px)],
            title,
            t.text_primary,
            self.font_px,
            title_max,
            0.12,
        );
        if let Some(rule) = self.clip([x, y + h - 1.0, w, 1.0]) {
            self.flat(rule, t.border_subtle.with_alpha(0.6), 0.0, 0.08);
        }
        if let Some(count) = count_text {
            let cw = self.text_width(&count, tiny_px);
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

    fn footer(&mut self, bar: [f32; 4], model: &GuideModel) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        self.bar(bar, t.bg_bar, 1 | 2);

        let show_section_nav = model.section_count > 1;
        let mut right_edge = bar[0] + bar[2] - 10.0;
        if show_section_nav {
            let btn_h = (bar[3] - 12.0).clamp(18.0, 24.0);
            let btn_y = bar[1] + (bar[3] - btn_h) * 0.5;
            let next_w = 72.0;
            let prev_w = 72.0;
            let next_x = right_edge - next_w;
            let prev_x = next_x - prev_w - 8.0;

            let has_prev = model.active_index > 0;
            let has_next = model.active_index + 1 < model.section_count;
            let prev_look = Look::new(
                t.bg_raised,
                t.border_subtle,
                1.0,
                if has_prev {
                    t.text_primary
                } else {
                    t.text_muted.with_alpha(0.45)
                },
            );
            let next_look = Look::new(
                t.bg_raised,
                t.border_subtle,
                1.0,
                if has_next {
                    t.text_primary
                } else {
                    t.text_muted.with_alpha(0.45)
                },
            );
            self.button(
                [prev_x, btn_y, prev_w, btn_h],
                "< Prev",
                "guide:prev_section",
                prev_look,
                tiny_px,
                0.14,
            );
            self.button(
                [next_x, btn_y, next_w, btn_h],
                "Next >",
                "guide:next_section",
                next_look,
                tiny_px,
                0.14,
            );
            right_edge = prev_x - 10.0;
        }

        let status = if model.section_count > 1 {
            format!(
                "Section {}/{}  ·  Up/Down/PgUp/PgDn scroll  ·  Esc close",
                model.active_index + 1,
                model.section_count
            )
        } else if let Some(focus) = model.focus_line {
            format!("Line {focus}  ·  Up/Down/PgUp/PgDn scroll  ·  Esc close")
        } else {
            "Up/Down/PgUp/PgDn scroll  ·  Esc close".to_owned()
        };
        let status_max = (right_edge - bar[0] - 12.0).max(0.0);
        self.text(
            [bar[0] + 12.0, text_y_centered(bar, tiny_px)],
            status,
            t.text_muted,
            tiny_px,
            status_max,
            0.12,
        );
    }
}
