//! Calm Stage-native GPU draw-list painter for the Agent Chat view.

use std::collections::HashSet;

use super::layout::{
    measure_timeline, AssistantItem, ChatChromeGeom, ChatTypo, MeasuredBlockContent,
    MeasuredTimeline, CARD_PAD_X, CARD_PAD_Y, CODE_PAD_X, CODE_PAD_Y, LIST_PAD_TOP, META_GAP,
    META_ROW_H, TOOL_HEADER_H, TOOL_ROW_GAP,
};
use super::{
    AgentChatModel, AgentChatOutput, ChatBlockKind, ChatToolCategory, ChatToolStatus,
    CHAT_COMPOSER_HIT_ID, CHAT_FILTER_HIT_PREFIX, CHAT_JUMP_TERMINAL_HIT_ID, CHAT_LINK_HIT_PREFIX,
    CHAT_LOAD_OLDER_HIT_ID, CHAT_SCROLLBAR_HIT_ID, CHAT_SEARCH_CLEAR_HIT_ID, CHAT_SEARCH_HIT_ID,
    CHAT_SEND_HIT_ID, CHAT_TOGGLE_BLOCK_HIT_PREFIX, CHAT_TOGGLE_CALL_HIT_PREFIX,
};
use crate::display_width::{display_width, grapheme_clusters};
use crate::draw::{
    clean_color, clip_to_bounds, intersect_rects, join_prefix_str, join_prefix_u64,
    text_y_centered, UiCanvas, UiDrawList,
};
use crate::layout::clean_non_neg;
use crate::markdown::{StyledLine, StyledRunKind, WrappedLinkSpan};
use crate::scroll::SCROLLBAR_GUTTER_PX;
use crate::theme::{Color, ThemeTokens};

const WAITING_AMBER: Color = Color::rgba(0.95, 0.68, 0.22, 1.0);
const STATUS_OK_GREEN: Color = Color::rgba(0.32, 0.82, 0.54, 1.0);
const STATUS_ERR_RED: Color = Color::rgba(0.94, 0.38, 0.36, 1.0);

fn category_accent(cat: ChatToolCategory, theme: &ThemeTokens) -> Color {
    match cat {
        ChatToolCategory::Read => Color::rgba(0.42, 0.72, 0.96, 1.0),
        ChatToolCategory::Edit => Color::rgba(0.68, 0.56, 0.96, 1.0),
        ChatToolCategory::Write => Color::rgba(0.82, 0.52, 0.90, 1.0),
        ChatToolCategory::Command => Color::rgba(0.92, 0.72, 0.34, 1.0),
        ChatToolCategory::Search => Color::rgba(0.34, 0.80, 0.78, 1.0),
        ChatToolCategory::Agent => theme.accent,
        ChatToolCategory::Web => Color::rgba(0.38, 0.78, 0.62, 1.0),
        ChatToolCategory::Other => theme.text_muted,
    }
}

fn tool_status_style(status: ChatToolStatus, theme: &ThemeTokens) -> (&'static str, Color) {
    match status {
        ChatToolStatus::Running => ("RUN", WAITING_AMBER),
        ChatToolStatus::Ok => ("OK", STATUS_OK_GREEN),
        ChatToolStatus::Error => ("ERR", STATUS_ERR_RED),
        ChatToolStatus::Abandoned => ("SKIP", theme.text_muted),
    }
}

fn group_aggregate_status(calls: &[super::ChatToolItem]) -> ChatToolStatus {
    if calls.iter().any(|c| c.status == ChatToolStatus::Error) {
        ChatToolStatus::Error
    } else if calls.iter().any(|c| c.status == ChatToolStatus::Running) {
        ChatToolStatus::Running
    } else if calls.iter().any(|c| c.status == ChatToolStatus::Abandoned) {
        ChatToolStatus::Abandoned
    } else {
        ChatToolStatus::Ok
    }
}

struct ChatPainter<'a> {
    canvas: UiCanvas,
    theme: &'a ThemeTokens,
    model: &'a AgentChatModel<'a>,
    geom: ChatChromeGeom,
    typo: ChatTypo,
    in_clip: bool,
    seen_block_hits: HashSet<u64>,
    next_link_hit: usize,
}

impl<'a> ChatPainter<'a> {
    fn new(
        model: &'a AgentChatModel<'a>,
        geom: ChatChromeGeom,
        typo: ChatTypo,
        theme: &'a ThemeTokens,
    ) -> Self {
        let est_rects = 24 + model.filters.len() * 2;
        let est_texts = 20 + model.filters.len();
        let est_hits = 8 + model.filters.len() + model.blocks.len().min(32);
        Self {
            canvas: UiCanvas::with_capacity(
                geom.width,
                geom.height,
                est_rects,
                est_texts,
                est_hits,
            )
            .measuring(theme),
            theme,
            model,
            geom,
            typo,
            in_clip: false,
            seen_block_hits: HashSet::new(),
            next_link_hit: 0,
        }
    }

    fn bounds(&self) -> (f32, f32) {
        (self.geom.width, self.geom.height)
    }

    fn is_hovered(&self, hit_id: &str) -> bool {
        self.model.hovered_hit == Some(hit_id)
    }

    fn boxed(
        &mut self,
        rect: [f32; 4],
        fill: Color,
        border: (Color, f32),
        radius: f32,
        z: f32,
    ) -> Option<[f32; 4]> {
        if self.in_clip && intersect_rects(rect, self.geom.list_rect).is_none() {
            return None;
        }
        self.canvas.boxed(rect, fill, border, radius, z)
    }

    fn flat(&mut self, rect: [f32; 4], fill: Color, radius: f32, z: f32) -> Option<[f32; 4]> {
        self.boxed(rect, fill, (Color([0.0; 4]), 0.0), radius, z)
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
        let text: String = text.into();
        let font_px = font_px.clamp(8.0, 26.0);
        if text.is_empty() || !max_width.is_finite() || max_width <= 1.0 {
            return;
        }
        if !pos[0].is_finite() || !pos[1].is_finite() {
            return;
        }
        if self.in_clip {
            let probe = [pos[0], pos[1], max_width.max(1.0), font_px];
            if intersect_rects(probe, self.geom.list_rect).is_none() {
                return;
            }
        } else if pos[0] < 0.0
            || pos[1] < 0.0
            || pos[0] >= self.geom.width
            || pos[1] >= self.geom.height
        {
            return;
        }
        let max_w = if self.in_clip {
            max_width
        } else {
            max_width.min((self.geom.width - pos[0]).max(0.0))
        };
        if max_w <= 1.0 {
            return;
        }
        self.canvas.text(pos, text, color, font_px, max_w, z);
    }

    fn text_centered(
        &mut self,
        rect: [f32; 4],
        label: &str,
        color: Color,
        font_px: f32,
        pad_x: f32,
        z: f32,
    ) {
        let avail = (rect[2] - pad_x * 2.0).max(0.0);
        if avail <= 1.0 || label.is_empty() {
            return;
        }
        let fitted = self.theme.fit(label, avail, font_px);
        if fitted.is_empty() {
            return;
        }
        let tw = self.theme.text_width(&fitted, font_px).min(avail);
        let tx = rect[0] + pad_x + ((avail - tw) * 0.5).max(0.0);
        self.text(
            [tx, text_y_centered(rect, font_px)],
            fitted.into_owned(),
            color,
            font_px,
            avail,
            z,
        );
    }

    fn hit(&mut self, id: impl Into<String>, rect: [f32; 4]) {
        if self.in_clip {
            self.canvas.hit(id, rect);
        } else if let Some(clipped) = clip_to_bounds(rect, self.bounds()) {
            self.canvas.hit(id, clipped);
        }
    }

    fn paint_header(&mut self, rect: [f32; 4]) {
        let t = self.theme;
        self.flat(rect, t.bg_raised.with_alpha(0.82), 0.0, 0.20);
        self.flat(
            [rect[0], rect[1] + rect[3] - 1.0, rect[2], 1.0],
            t.border_subtle.with_alpha(0.35),
            0.0,
            0.25,
        );

        let pad_x = 10.0_f32.min(rect[2] * 0.06);
        let gap = 6.0;
        let pill_h = (rect[3] - 12.0).clamp(14.0, 22.0);
        let pill_y = rect[1] + (rect[3] - pill_h) * 0.5;
        let mut right_x = rect[0] + rect[2] - pad_x;
        let left_limit = rect[0] + pad_x + 48.0;

        // Right-aligned search chip (interactive when search bar is closed; active visual badge when open
        // so `CHAT_SEARCH_HIT_ID` is never duplicated across header + search bar).
        if right_x - left_limit >= 34.0 {
            let search_label = if rect[2] >= 420.0 { "Find" } else { "/" };
            let sw = (t.text_width(search_label, self.typo.tiny_px) + 14.0).clamp(24.0, 56.0);
            if right_x - sw >= left_limit {
                let srect = [right_x - sw, pill_y, sw, pill_h];
                let hovered = !self.model.search_open && self.is_hovered(CHAT_SEARCH_HIT_ID);
                let (fill, border, tc) = if self.model.search_open {
                    (
                        t.accent.with_alpha(0.20),
                        t.accent.with_alpha(0.60),
                        t.accent,
                    )
                } else if hovered {
                    (
                        t.bg_selected.with_alpha(0.70),
                        t.border_focused.with_alpha(0.65),
                        t.text_primary,
                    )
                } else {
                    (
                        t.bg_panel.with_alpha(0.55),
                        t.border_subtle.with_alpha(0.42),
                        t.text_muted,
                    )
                };
                if let Some(r) = self.boxed(srect, fill, (border, 1.0), t.radius_sm, 0.30) {
                    self.text_centered(r, search_label, tc, self.typo.tiny_px, 4.0, 0.36);
                    if !self.model.search_open {
                        self.hit(CHAT_SEARCH_HIT_ID, r);
                    }
                }
                right_x -= sw + gap;
            }
        }

        // Connection badge (`LIVE` / `SYNC` / `OFFLINE`).
        let conn = self.model.connection_label.trim();
        if !conn.is_empty() && right_x - left_limit >= 44.0 {
            let cw = (t.text_width(conn, self.typo.tiny_px) + 12.0).clamp(32.0, 74.0);
            if right_x - cw >= left_limit {
                let crect = [right_x - cw, pill_y, cw, pill_h];
                let upper = conn.to_ascii_uppercase();
                let accent = if upper.contains("LIVE") {
                    STATUS_OK_GREEN
                } else if upper.contains("SYNC") {
                    t.accent
                } else {
                    t.text_muted
                };
                if let Some(r) = self.boxed(
                    crect,
                    accent.with_alpha(0.14),
                    (accent.with_alpha(0.38), 1.0),
                    t.radius_sm,
                    0.30,
                ) {
                    self.text_centered(
                        r,
                        conn,
                        accent.with_alpha(0.95),
                        self.typo.tiny_px,
                        4.0,
                        0.36,
                    );
                }
                right_x -= cw + gap;
            }
        }

        // Live status pill (`status_label` + `status_color`).
        let status = self.model.status_label.trim();
        if !status.is_empty() && right_x - left_limit >= 44.0 {
            let sw = (t.text_width(status, self.typo.tiny_px) + 12.0).clamp(32.0, 90.0);
            if right_x - sw >= left_limit {
                let srect = [right_x - sw, pill_y, sw, pill_h];
                let sc = Color(clean_color(self.model.status_color));
                if let Some(r) = self.flat(srect, sc.with_alpha(0.18), t.radius_sm, 0.30) {
                    self.text_centered(
                        r,
                        status,
                        sc.with_alpha(0.96),
                        self.typo.tiny_px,
                        4.0,
                        0.36,
                    );
                }
                right_x -= sw + gap;
            }
        }

        // Left side: status dot + agent name (+ @host) + subtle harness tag.
        let mut lx = rect[0] + pad_x;
        let dot_sz = 6.0_f32.min(rect[3] - 8.0);
        if dot_sz >= 3.0 && lx + dot_sz < right_x {
            let sc = Color(clean_color(self.model.status_color));
            let dot_rect = [lx, rect[1] + (rect[3] - dot_sz) * 0.5, dot_sz, dot_sz];
            self.flat(dot_rect, sc.with_alpha(0.95), dot_sz * 0.5, 0.34);
            lx += dot_sz + 7.0;
        }

        let harness = self.model.harness.trim();
        let harness_w = if !harness.is_empty() && right_x - lx >= 130.0 {
            (t.text_width(harness, self.typo.tiny_px) + 10.0).clamp(28.0, 66.0)
        } else {
            0.0
        };
        let title_avail = (right_x
            - lx
            - if harness_w > 0.0 {
                harness_w + gap
            } else {
                0.0
            })
        .max(0.0);

        let name = self.model.agent_name.trim();
        let host = self.model.host.trim();
        let full_title = if !host.is_empty() && !name.is_empty() {
            format!("{name}@{host}")
        } else if !name.is_empty() {
            name.to_owned()
        } else {
            "Agent Chat".to_owned()
        };
        let display_title = if t.text_width(&full_title, self.typo.body_px) <= title_avail {
            full_title
        } else if !name.is_empty() {
            name.to_owned()
        } else {
            full_title
        };
        if title_avail > 4.0 {
            let fitted = t.fit(&display_title, title_avail, self.typo.body_px);
            let used_title_w = t.text_width(&fitted, self.typo.body_px).min(title_avail);
            self.text(
                [lx, text_y_centered(rect, self.typo.body_px)],
                fitted.into_owned(),
                t.text_primary,
                self.typo.body_px,
                title_avail,
                0.35,
            );
            lx += used_title_w + gap;
        }

        if harness_w > 0.0 && lx + harness_w <= right_x + 0.5 {
            let hrect = [lx, pill_y, harness_w, pill_h];
            if let Some(r) = self.boxed(
                hrect,
                t.bg_panel.with_alpha(0.60),
                (t.border_subtle.with_alpha(0.35), 1.0),
                t.radius_sm,
                0.30,
            ) {
                self.text_centered(r, harness, t.text_muted, self.typo.tiny_px, 4.0, 0.36);
            }
        }
    }

    fn paint_filters(&mut self, rect: [f32; 4]) {
        let t = self.theme;
        self.flat(rect, t.bg_panel.with_alpha(0.95), 0.0, 0.20);
        self.flat(
            [rect[0], rect[1] + rect[3] - 1.0, rect[2], 1.0],
            t.border_subtle.with_alpha(0.24),
            0.0,
            0.25,
        );

        let pad_x = 10.0_f32.min(rect[2] * 0.06);
        let gap = 5.0;
        let chip_h = (rect[3] - 8.0).clamp(14.0, 20.0);
        let chip_y = rect[1] + (rect[3] - chip_h) * 0.5;
        let max_x = rect[0] + rect[2] - pad_x;
        let mut cx = rect[0] + pad_x;

        let mut seen_ids: HashSet<&str> = HashSet::with_capacity(self.model.filters.len());
        for chip in self.model.filters {
            let id_trim = chip.id.trim();
            if id_trim.is_empty() || !seen_ids.insert(id_trim) {
                continue;
            }
            let label = if chip.count > 0 {
                format!("{} ({})", chip.label.trim(), chip.count)
            } else {
                chip.label.trim().to_owned()
            };
            if label.is_empty() {
                continue;
            }
            let chip_w = (t.text_width(&label, self.typo.tiny_px) + 14.0).clamp(28.0, 128.0);
            if cx + chip_w > max_x + 0.5 {
                break;
            }
            let hit_id = join_prefix_str(CHAT_FILTER_HIT_PREFIX, id_trim);
            let hovered = self.is_hovered(&hit_id);
            let (fill, border, tc) = if chip.active {
                (
                    t.accent.with_alpha(0.22),
                    t.accent.with_alpha(0.68),
                    t.text_primary,
                )
            } else if hovered {
                (
                    t.bg_raised.with_alpha(0.90),
                    t.border_focused.with_alpha(0.55),
                    t.text_primary,
                )
            } else {
                (
                    t.bg_raised.with_alpha(0.52),
                    t.border_subtle.with_alpha(0.36),
                    t.text_muted,
                )
            };
            if let Some(r) = self.boxed(
                [cx, chip_y, chip_w, chip_h],
                fill,
                (border, 1.0),
                t.radius_sm,
                0.30,
            ) {
                self.text_centered(r, &label, tc, self.typo.tiny_px, 5.0, 0.36);
                self.hit(hit_id, r);
            }
            cx += chip_w + gap;
        }
    }

    fn paint_search_bar(&mut self, rect: [f32; 4]) {
        let t = self.theme;
        self.flat(rect, t.bg_raised.with_alpha(0.55), 0.0, 0.20);
        self.flat(
            [rect[0], rect[1] + rect[3] - 1.0, rect[2], 1.0],
            t.border_subtle.with_alpha(0.28),
            0.0,
            0.25,
        );

        let pad_x = 10.0_f32.min(rect[2] * 0.06);
        let pad_y = 4.0_f32.min(rect[3] * 0.15);
        let inner_h = (rect[3] - pad_y * 2.0).max(12.0);
        let clear_w = inner_h.clamp(18.0, 24.0);
        let gap = 6.0;
        let input_w = (rect[2] - pad_x * 2.0 - clear_w - gap).max(0.0);

        if input_w >= 24.0 {
            let input_rect = [rect[0] + pad_x, rect[1] + pad_y, input_w, inner_h];
            let match_badge = if !self.model.search_query.is_empty() {
                if self.model.search_matches == 1 {
                    Some("1 match".to_owned())
                } else {
                    Some(format!("{} matches", self.model.search_matches))
                }
            } else {
                None
            };
            self.paint_single_line_input(
                input_rect,
                CHAT_SEARCH_HIT_ID,
                self.model.search_query,
                self.model.search_cursor,
                true,
                "Search transcript…",
                match_badge.as_deref(),
                false,
                0.34,
            );
        }

        let clear_x = rect[0] + rect[2] - pad_x - clear_w;
        if clear_x >= rect[0] + pad_x {
            let clear_rect = [clear_x, rect[1] + pad_y, clear_w, inner_h];
            let hovered = self.is_hovered(CHAT_SEARCH_CLEAR_HIT_ID);
            let (fill, border, tc) = if hovered {
                (
                    t.bg_selected.with_alpha(0.78),
                    t.border_focused.with_alpha(0.65),
                    t.text_primary,
                )
            } else {
                (
                    t.bg_panel.with_alpha(0.55),
                    t.border_subtle.with_alpha(0.40),
                    t.text_muted,
                )
            };
            if let Some(r) = self.boxed(clear_rect, fill, (border, 1.0), t.radius_sm, 0.34) {
                self.text_centered(r, "×", tc, self.typo.small_px, 2.0, 0.40);
                self.hit(CHAT_SEARCH_CLEAR_HIT_ID, r);
            }
        }
    }

    fn paint_waiting_banner(&mut self, rect: [f32; 4]) {
        let Some(hint) = self
            .model
            .waiting_hint
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        let t = self.theme;
        let pad_x = 10.0_f32.min(rect[2] * 0.06);
        let pad_y = 3.0_f32.min(rect[3] * 0.15);
        let bar_rect = [
            rect[0] + pad_x,
            rect[1] + pad_y,
            (rect[2] - pad_x * 2.0).max(0.0),
            (rect[3] - pad_y * 2.0).max(10.0),
        ];
        let hovered = self.is_hovered(CHAT_JUMP_TERMINAL_HIT_ID);
        let fill = WAITING_AMBER.with_alpha(if hovered { 0.22 } else { 0.14 });
        let border = WAITING_AMBER.with_alpha(if hovered { 0.72 } else { 0.45 });
        let Some(r) = self.boxed(bar_rect, fill, (border, 1.0), t.radius_sm, 0.30) else {
            return;
        };
        self.hit(CHAT_JUMP_TERMINAL_HIT_ID, r);

        // Left amber accent bar.
        self.flat(
            [r[0] + 1.0, r[1] + 2.0, 2.5, (r[3] - 4.0).max(2.0)],
            WAITING_AMBER,
            1.0,
            0.34,
        );

        let arrow_w = 18.0;
        let text_x = r[0] + 10.0;
        let text_w = (r[2] - 14.0 - arrow_w).max(0.0);
        let label = join_prefix_str("● ", hint);
        if text_w > 6.0 {
            self.text(
                [text_x, text_y_centered(r, self.typo.small_px)],
                label,
                WAITING_AMBER.with_alpha(0.98),
                self.typo.small_px,
                text_w,
                0.38,
            );
        }
        if r[2] >= 36.0 {
            let ar = [r[0] + r[2] - arrow_w - 2.0, r[1], arrow_w, r[3]];
            self.text_centered(
                ar,
                "→",
                WAITING_AMBER.with_alpha(0.90),
                self.typo.small_px,
                2.0,
                0.38,
            );
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shared single-line text input renderer for both search bar and inline composer"
    )]
    fn paint_single_line_input(
        &mut self,
        rect: [f32; 4],
        hit_id: &str,
        value: &str,
        cursor_chars: usize,
        focused: bool,
        placeholder: &str,
        right_badge: Option<&str>,
        has_error: bool,
        z: f32,
    ) {
        let t = self.theme;
        let (fill, border, bw) = if has_error {
            (t.bg_bar.with_alpha(0.95), t.border_urgent, 1.5)
        } else if focused {
            (t.bg_bar.with_alpha(0.95), t.border_focused, 1.5)
        } else {
            (
                t.bg_bar.with_alpha(0.72),
                t.border_subtle.with_alpha(0.48),
                1.0,
            )
        };
        let Some(r) = self.boxed(rect, fill, (border, bw), t.radius_sm, z) else {
            return;
        };
        self.hit(hit_id, r);

        let pad_x = 9.0;
        let font_px = self.typo.small_px;
        let badge_w = right_badge
            .filter(|b| !b.is_empty() && r[2] >= 120.0)
            .map_or(0.0, |b| t.text_width(b, self.typo.tiny_px) + 10.0);
        let text_x = r[0] + pad_x;
        let text_avail = (r[2] - pad_x * 2.0 - badge_w).max(0.0);
        let text_y = text_y_centered(r, font_px);

        if text_avail > 4.0 {
            if value.is_empty() {
                if !placeholder.is_empty() {
                    let ph_x = if focused { text_x + 4.0 } else { text_x };
                    let ph_w = (text_x + text_avail - ph_x).max(0.0);
                    self.text(
                        [ph_x, text_y],
                        placeholder,
                        t.text_muted.with_alpha(0.62),
                        font_px,
                        ph_w,
                        z + 0.06,
                    );
                }
                if focused {
                    self.paint_caret(text_x, r, font_px, z + 0.10);
                }
            } else {
                let (visible, caret_offset_px) =
                    window_single_line_text(value, cursor_chars, text_avail, font_px, t);
                self.text(
                    [text_x, text_y],
                    visible,
                    t.text_primary,
                    font_px,
                    text_avail,
                    z + 0.06,
                );
                if focused {
                    let caret_x =
                        (text_x + caret_offset_px).min((text_x + text_avail - 1.5).max(text_x));
                    self.paint_caret(caret_x, r, font_px, z + 0.10);
                }
            }
        }

        if let Some(badge) = right_badge {
            if badge_w > 0.0 {
                let bx = r[0] + r[2] - pad_x - (badge_w - 6.0);
                self.text(
                    [bx, text_y_centered(r, self.typo.tiny_px)],
                    badge,
                    t.text_muted.with_alpha(0.82),
                    self.typo.tiny_px,
                    badge_w - 4.0,
                    z + 0.06,
                );
            }
        }
    }

    fn paint_caret(&mut self, caret_x: f32, field_rect: [f32; 4], font_px: f32, z: f32) {
        let caret_h = (font_px + 3.0).min((field_rect[3] - 6.0).max(6.0));
        let caret_y = field_rect[1] + (field_rect[3] - caret_h) * 0.5;
        self.flat([caret_x, caret_y, 1.5, caret_h], self.theme.accent, 0.5, z);
    }

    fn paint_composer(&mut self, rect: [f32; 4]) {
        if rect[3] <= 0.0 || rect[2] <= 0.0 {
            return;
        }
        let t = self.theme;
        self.flat(rect, t.bg_raised.with_alpha(0.72), 0.0, 0.25);
        self.flat(
            [rect[0], rect[1], rect[2], 1.0],
            t.border_subtle.with_alpha(0.35),
            0.0,
            0.30,
        );

        let err = self
            .model
            .composer_error
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let err_h = if err.is_some() && rect[3] >= 46.0 {
            15.0
        } else {
            0.0
        };

        let pad_x = 10.0_f32.min(rect[2] * 0.06);
        let pad_y = 7.0_f32.min((rect[3] - err_h) * 0.2);
        let row_h = (rect[3] - err_h - pad_y * 2.0).max(16.0);
        let row_y = rect[1] + pad_y;
        let gap = 6.0;

        let send_label = if rect[2] >= 260.0 { "Send" } else { "→" };
        let send_w = if rect[2] >= 260.0 {
            (t.text_width(send_label, self.typo.small_px) + 20.0).clamp(48.0, 68.0)
        } else {
            28.0_f32.min(rect[2] * 0.3)
        };
        let input_w = (rect[2] - pad_x * 2.0 - send_w - gap).max(0.0);

        if input_w >= 24.0 {
            let placeholder = if self.model.composer_placeholder.trim().is_empty() {
                "Message agent…"
            } else {
                self.model.composer_placeholder
            };
            self.paint_single_line_input(
                [rect[0] + pad_x, row_y, input_w, row_h],
                CHAT_COMPOSER_HIT_ID,
                self.model.composer_text,
                self.model.composer_cursor,
                self.model.composer_focused,
                placeholder,
                None,
                err.is_some(),
                0.40,
            );
        }

        let send_x = rect[0] + rect[2] - pad_x - send_w;
        if send_w >= 14.0 && send_x >= rect[0] + pad_x {
            let can_send = !self.model.composer_text.trim().is_empty();
            let hovered = self.is_hovered(CHAT_SEND_HIT_ID);
            let (fill, border, tc) = if can_send {
                (
                    t.accent.with_alpha(if hovered { 0.34 } else { 0.24 }),
                    t.accent.with_alpha(0.78),
                    t.text_primary,
                )
            } else if hovered {
                (
                    t.bg_selected.with_alpha(0.60),
                    t.border_subtle.with_alpha(0.55),
                    t.text_primary,
                )
            } else {
                (
                    t.bg_panel.with_alpha(0.55),
                    t.border_subtle.with_alpha(0.36),
                    t.text_muted,
                )
            };
            if let Some(r) = self.boxed(
                [send_x, row_y, send_w, row_h],
                fill,
                (border, 1.0),
                t.radius_sm,
                0.40,
            ) {
                self.text_centered(r, send_label, tc, self.typo.small_px, 4.0, 0.46);
                self.hit(CHAT_SEND_HIT_ID, r);
            }
        }

        if let Some(err_text) = err {
            if err_h > 0.0 {
                let ey = row_y + row_h + 2.0;
                let ew = (rect[2] - pad_x * 2.0).max(0.0);
                self.text(
                    [rect[0] + pad_x, ey],
                    err_text,
                    t.border_urgent.with_alpha(0.95),
                    self.typo.tiny_px,
                    ew,
                    0.46,
                );
            }
        }
    }

    fn paint_timeline(&mut self, tl: &MeasuredTimeline, scroll: f32) {
        let vp = self.geom.list_rect;
        if vp[2] <= 0.0 || vp[3] <= 0.0 {
            return;
        }
        let est_visible = tl
            .blocks
            .iter()
            .filter(|b| b.y1 > scroll - 2.0 && b.y0 < scroll + vp[3] + 2.0)
            .count();
        self.canvas
            .begin_clip(vp, est_visible * 8 + 8, est_visible * 10 + 8);
        self.in_clip = true;

        // 1. Optional "Load older history" pill at top of timeline.
        if let Some((ly0, ly1)) = tl.load_older_span {
            if ly1 > scroll - 2.0 && ly0 < scroll + vp[3] + 2.0 {
                let sy = vp[1] + ly0 - scroll;
                let sh = ly1 - ly0;
                let label = if self.model.loading_older {
                    "Loading older history…"
                } else {
                    "Load older history"
                };
                let pill_w = (self.theme.text_width(label, self.typo.tiny_px) + 22.0)
                    .clamp(80.0, self.geom.card_w.max(80.0))
                    .min(self.geom.card_w);
                let pill_x = self.geom.card_x + ((self.geom.card_w - pill_w) * 0.5).max(0.0);
                let hovered = self.is_hovered(CHAT_LOAD_OLDER_HIT_ID);
                let (fill, border, tc) = if hovered {
                    (
                        self.theme.bg_selected.with_alpha(0.75),
                        self.theme.accent.with_alpha(0.62),
                        self.theme.text_primary,
                    )
                } else {
                    (
                        self.theme.bg_raised.with_alpha(0.65),
                        self.theme.border_subtle.with_alpha(0.40),
                        self.theme.text_muted,
                    )
                };
                if let Some(r) = self.boxed(
                    [pill_x, sy, pill_w, sh],
                    fill,
                    (border, 1.0),
                    self.theme.radius_sm,
                    0.22,
                ) {
                    self.text_centered(r, label, tc, self.typo.tiny_px, 8.0, 0.30);
                    self.hit(CHAT_LOAD_OLDER_HIT_ID, r);
                }
            }
        }

        // 2. Empty state when no blocks exist.
        if tl.blocks.is_empty() && tl.load_older_span.is_none() {
            let empty_msg = if !self.model.search_query.trim().is_empty() {
                "No matching messages"
            } else {
                "No messages yet"
            };
            let er = [
                self.geom.card_x,
                vp[1] + LIST_PAD_TOP,
                self.geom.card_w,
                self.typo.line_h,
            ];
            self.text_centered(
                er,
                empty_msg,
                self.theme.text_muted.with_alpha(0.75),
                self.typo.small_px,
                8.0,
                0.30,
            );
        }

        // 3. Visible blocks culled strictly to viewport `[scroll .. scroll + vp_h]`.
        let first = tl.blocks.partition_point(|b| b.y1 <= scroll - 2.0);
        let max_y = scroll + vp[3] + 2.0;
        let end = first + tl.blocks[first..].partition_point(|b| b.y0 < max_y);
        for mb in &tl.blocks[first..end] {
            let block = &self.model.blocks[mb.block_idx];
            let card_y = vp[1] + mb.y0 - scroll;
            let card_h = mb.y1 - mb.y0;
            let card_rect = [self.geom.card_x, card_y, self.geom.card_w, card_h];
            self.paint_block(card_rect, block, &mb.content);
        }

        self.in_clip = false;
        self.canvas.end_clip();

        // 4. Slim rounded scrollbar + right-gutter hit box when timeline overflows.
        if self.geom.has_scrollbar_gutter && tl.content_height > vp[3] + 0.5 {
            let _ = self
                .canvas
                .paint_scrollbar(vp, tl.content_height, scroll, self.theme, 0.80);
            let sb_rect = [
                vp[0] + vp[2] - SCROLLBAR_GUTTER_PX,
                vp[1],
                SCROLLBAR_GUTTER_PX,
                vp[3],
            ];
            self.hit(CHAT_SCROLLBAR_HIT_ID, sb_rect);
        }
    }

    fn paint_block(
        &mut self,
        card_rect: [f32; 4],
        block: &super::ChatBlock,
        content: &MeasuredBlockContent,
    ) {
        if card_rect[2] <= 4.0 || card_rect[3] <= 0.0 {
            return;
        }
        match (&block.kind, content) {
            (ChatBlockKind::User { origin, .. }, MeasuredBlockContent::User { lines }) => {
                self.paint_user_card(
                    card_rect,
                    &block.timestamp,
                    origin.as_deref(),
                    block.abandoned,
                    lines,
                );
            }
            (ChatBlockKind::Assistant { .. }, MeasuredBlockContent::Assistant { items }) => {
                self.paint_assistant_card(card_rect, &block.timestamp, block.abandoned, items);
            }
            (
                ChatBlockKind::Thinking { expanded, .. },
                MeasuredBlockContent::Thinking { line_count, lines },
            ) => {
                self.paint_thinking_card(
                    card_rect,
                    block.id,
                    &block.timestamp,
                    block.abandoned,
                    *expanded,
                    *line_count,
                    lines,
                );
            }
            (
                ChatBlockKind::ToolGroup {
                    category,
                    calls,
                    expanded,
                },
                MeasuredBlockContent::ToolGroup { rows },
            ) => {
                self.paint_tool_group_card(
                    card_rect,
                    block.id,
                    &block.timestamp,
                    *category,
                    calls,
                    *expanded,
                    rows,
                );
            }
            (ChatBlockKind::Notice { .. }, MeasuredBlockContent::Notice { label }) => {
                self.paint_notice(card_rect, label);
            }
            _ => {}
        }
    }

    fn paint_card_meta(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        left_label: &str,
        left_color: Color,
        timestamp: &str,
    ) {
        let ts = timestamp.trim();
        let ts_w = if !ts.is_empty() && w >= 90.0 {
            self.theme.text_width(ts, self.typo.tiny_px).min(w * 0.45)
        } else {
            0.0
        };
        let left_w = (w - if ts_w > 0.0 { ts_w + 8.0 } else { 0.0 }).max(0.0);
        if left_w > 4.0 && !left_label.is_empty() {
            self.text(
                [x, y],
                left_label,
                left_color,
                self.typo.tiny_px,
                left_w,
                0.32,
            );
        }
        if ts_w > 4.0 {
            self.text(
                [x + w - ts_w, y],
                ts,
                self.theme.text_muted.with_alpha(0.72),
                self.typo.tiny_px,
                ts_w + 1.0,
                0.32,
            );
        }
    }

    fn paint_user_card(
        &mut self,
        rect: [f32; 4],
        timestamp: &str,
        origin: Option<&str>,
        abandoned: bool,
        lines: &[StyledLine],
    ) {
        let t = self.theme;
        let fill = if abandoned {
            t.bg_raised.with_alpha(0.45)
        } else {
            t.bg_raised.mix_oklab(t.accent, 0.08).with_alpha(0.92)
        };
        let border = if abandoned {
            t.border_subtle.with_alpha(0.24)
        } else {
            t.accent.with_alpha(0.28)
        };
        self.boxed(rect, fill, (border, 1.0), t.radius_md, 0.16);
        // Subtle accent left rail.
        let rail_h = (rect[3] - 8.0).max(4.0);
        self.flat(
            [rect[0] + 2.0, rect[1] + 4.0, 2.5, rail_h],
            if abandoned {
                t.text_muted.with_alpha(0.42)
            } else {
                t.accent.with_alpha(0.85)
            },
            1.25,
            0.22,
        );

        let tx = rect[0] + CARD_PAD_X + 5.0;
        let tw = (rect[2] - CARD_PAD_X * 2.0 - 5.0).max(0.0);
        let mut cy = rect[1] + CARD_PAD_Y;

        let mut sender = match origin.map(str::trim).filter(|s| !s.is_empty()) {
            Some(orig) => format!("You · {orig}"),
            None => "You".to_owned(),
        };
        if abandoned {
            sender.push_str(" · abandoned");
        }
        let sender_color = if abandoned {
            t.text_muted.with_alpha(0.72)
        } else {
            t.accent.with_alpha(0.92)
        };
        self.paint_card_meta(tx, cy, tw, &sender, sender_color, timestamp);
        cy += META_ROW_H + META_GAP;

        let body_color = if abandoned {
            t.text_muted.with_alpha(0.62)
        } else {
            t.text_primary
        };
        for line in lines {
            self.paint_styled_line(
                [tx, cy],
                line,
                self.typo.body_px,
                self.typo.line_h,
                tw,
                body_color,
                0.34,
            );
            cy += self.typo.line_h;
        }
    }

    fn paint_assistant_card(
        &mut self,
        rect: [f32; 4],
        timestamp: &str,
        abandoned: bool,
        items: &[AssistantItem],
    ) {
        let t = self.theme;
        self.boxed(
            rect,
            t.bg_raised.with_alpha(if abandoned { 0.28 } else { 0.46 }),
            (t.border_subtle.with_alpha(0.26), 1.0),
            t.radius_md,
            0.16,
        );

        let tx = rect[0] + CARD_PAD_X;
        let tw = (rect[2] - CARD_PAD_X * 2.0).max(0.0);
        let mut cy = rect[1] + CARD_PAD_Y;

        let base_speaker = if self.model.agent_name.trim().is_empty() {
            "Assistant"
        } else {
            self.model.agent_name.trim()
        };
        let speaker_owned;
        let speaker = if abandoned {
            speaker_owned = format!("{base_speaker} · abandoned");
            speaker_owned.as_str()
        } else {
            base_speaker
        };
        self.paint_card_meta(
            tx,
            cy,
            tw,
            speaker,
            t.text_muted.with_alpha(if abandoned { 0.64 } else { 0.88 }),
            timestamp,
        );
        cy += META_ROW_H + META_GAP;

        let body_color = if abandoned {
            t.text_muted.with_alpha(0.62)
        } else {
            t.text_primary
        };
        for item in items {
            let ih = item.height();
            let item_rect = [tx, cy, tw, ih];
            if intersect_rects(item_rect, self.geom.list_rect).is_none() {
                cy += ih;
                continue;
            }
            match item {
                AssistantItem::Blank { .. } => {}
                AssistantItem::Rule { .. } => {
                    self.flat(
                        [tx, cy + ih * 0.5, tw, 1.0],
                        t.border_subtle.with_alpha(0.40),
                        0.0,
                        0.26,
                    );
                }
                AssistantItem::Heading {
                    level,
                    lines,
                    font_px,
                    line_h,
                    ..
                } => {
                    let hcolor = if abandoned {
                        body_color
                    } else if *level <= 2 {
                        t.accent
                    } else {
                        t.text_primary
                    };
                    let mut ly = cy;
                    for line in lines {
                        self.paint_styled_line([tx, ly], line, *font_px, *line_h, tw, hcolor, 0.34);
                        ly += *line_h;
                    }
                    if *level <= 2 {
                        self.flat(
                            [tx, cy + ih - 3.0, (tw * 0.36).min(180.0), 1.0],
                            t.accent.with_alpha(0.32),
                            0.0,
                            0.26,
                        );
                    }
                }
                AssistantItem::Paragraph { lines, .. } => {
                    let mut ly = cy;
                    for line in lines {
                        self.paint_styled_line(
                            [tx, ly],
                            line,
                            self.typo.body_px,
                            self.typo.line_h,
                            tw,
                            body_color,
                            0.34,
                        );
                        ly += self.typo.line_h;
                    }
                }
                AssistantItem::CodeBlock { lang, lines, .. } => {
                    let box_rect = [tx, cy + 2.0, tw, (ih - 4.0).max(4.0)];
                    self.boxed(
                        box_rect,
                        t.bg_bar.with_alpha(0.94),
                        (t.border_subtle.with_alpha(0.36), 1.0),
                        t.radius_sm,
                        0.22,
                    );
                    self.flat(
                        [
                            box_rect[0] + 1.0,
                            box_rect[1] + 2.0,
                            2.5,
                            (box_rect[3] - 4.0).max(2.0),
                        ],
                        t.accent.with_alpha(0.55),
                        1.0,
                        0.26,
                    );
                    let code_x = box_rect[0] + CODE_PAD_X + 2.0;
                    let code_w = (box_rect[2] - CODE_PAD_X * 2.0 - 2.0).max(0.0);
                    let mut ly = box_rect[1] + CODE_PAD_Y;
                    if !lang.is_empty() {
                        self.text(
                            [code_x, ly],
                            lang.as_str(),
                            t.text_muted.with_alpha(0.75),
                            self.typo.tiny_px,
                            code_w,
                            0.34,
                        );
                        ly += self.typo.tiny_px + 4.0;
                    }
                    for code_line in lines {
                        self.text(
                            [
                                code_x,
                                text_y_centered(
                                    [code_x, ly, code_w, self.typo.code_line_h],
                                    self.typo.code_px,
                                ),
                            ],
                            code_line.as_str(),
                            t.text_primary.with_alpha(0.95),
                            self.typo.code_px,
                            code_w,
                            0.34,
                        );
                        ly += self.typo.code_line_h;
                    }
                }
                AssistantItem::ListItem {
                    marker,
                    indent,
                    lines,
                    ..
                } => {
                    let indent_px = f32::from(*indent) * 12.0;
                    let marker_w =
                        (display_width(marker) as f32 * self.typo.advance(self.typo.body_px) + 8.0)
                            .clamp(16.0, 44.0);
                    let mx = tx + indent_px;
                    let body_x = mx + marker_w;
                    let body_w = (tx + tw - body_x).max(0.0);
                    self.text(
                        [
                            mx + 2.0,
                            text_y_centered(
                                [mx, cy, marker_w, self.typo.line_h],
                                self.typo.body_px,
                            ),
                        ],
                        marker.as_str(),
                        t.accent.with_alpha(0.88),
                        self.typo.body_px,
                        (marker_w - 2.0).max(4.0),
                        0.34,
                    );
                    let mut ly = cy;
                    for line in lines {
                        self.paint_styled_line(
                            [body_x, ly],
                            line,
                            self.typo.body_px,
                            self.typo.line_h,
                            body_w,
                            t.text_primary,
                            0.34,
                        );
                        ly += self.typo.line_h;
                    }
                }
                AssistantItem::Quote { lines, .. } => {
                    let qrect = [tx, cy + 2.0, tw, (ih - 4.0).max(4.0)];
                    self.flat(qrect, t.bg_bar.with_alpha(0.42), t.radius_sm, 0.22);
                    self.flat(
                        [qrect[0], qrect[1] + 2.0, 2.5, (qrect[3] - 4.0).max(2.0)],
                        t.border_subtle.with_alpha(0.80),
                        1.0,
                        0.26,
                    );
                    let qx = tx + 10.0;
                    let qw = (tw - 14.0).max(0.0);
                    let mut ly = qrect[1] + 1.0;
                    for line in lines {
                        self.paint_styled_line(
                            [qx, ly],
                            line,
                            self.typo.body_px,
                            self.typo.line_h,
                            qw,
                            t.text_muted.mix_oklab(t.text_primary, 0.45),
                            0.34,
                        );
                        ly += self.typo.line_h;
                    }
                }
                AssistantItem::Table { header, rows, .. } => {
                    let row_h = self.typo.code_line_h + 2.0;
                    let mut ly = cy + 3.0;
                    self.flat([tx, ly, tw, row_h], t.bg_bar.with_alpha(0.75), 3.0, 0.22);
                    self.text(
                        [
                            tx + 6.0,
                            text_y_centered([tx, ly, tw, row_h], self.typo.code_px),
                        ],
                        header.as_str(),
                        t.accent,
                        self.typo.code_px,
                        (tw - 12.0).max(0.0),
                        0.34,
                    );
                    ly += row_h;
                    for (ri, row) in rows.iter().enumerate() {
                        let alpha = if ri % 2 == 1 { 0.40 } else { 0.18 };
                        self.flat([tx, ly, tw, row_h], t.bg_bar.with_alpha(alpha), 0.0, 0.22);
                        self.text(
                            [
                                tx + 6.0,
                                text_y_centered([tx, ly, tw, row_h], self.typo.code_px),
                            ],
                            row.as_str(),
                            t.text_primary.with_alpha(0.92),
                            self.typo.code_px,
                            (tw - 12.0).max(0.0),
                            0.34,
                        );
                        ly += row_h;
                    }
                }
            }
            cy += ih;
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal painter helper takes block identity, abandoned state, and measured lines"
    )]
    fn paint_thinking_card(
        &mut self,
        rect: [f32; 4],
        block_id: u64,
        timestamp: &str,
        abandoned: bool,
        expanded: bool,
        line_count: usize,
        lines: &[String],
    ) {
        let t = self.theme;
        let hit_id = join_prefix_u64(CHAT_TOGGLE_BLOCK_HIT_PREFIX, block_id);
        let hovered = self.is_hovered(&hit_id);
        let fill = if hovered {
            t.bg_raised.with_alpha(0.62)
        } else {
            t.bg_bar.with_alpha(if abandoned { 0.36 } else { 0.55 })
        };
        let border = if hovered {
            t.border_focused.with_alpha(0.50)
        } else {
            t.border_subtle.with_alpha(0.30)
        };
        self.boxed(rect, fill, (border, 1.0), t.radius_sm, 0.16);

        let header_rect = [rect[0], rect[1], rect[2], TOOL_HEADER_H.min(rect[3])];
        if self.seen_block_hits.insert(block_id) {
            self.hit(hit_id, header_rect);
        }

        let mut label = if expanded {
            "▾ Thinking".to_owned()
        } else if line_count == 1 {
            "▸ Thinking (1 line)".to_owned()
        } else if line_count > 1 {
            format!("▸ Thinking ({line_count} lines)")
        } else {
            "▸ Thinking".to_owned()
        };
        if abandoned {
            label.push_str(" · abandoned");
        }
        let ts = timestamp.trim();
        let ts_w = if !ts.is_empty() && rect[2] >= 160.0 {
            t.text_width(ts, self.typo.tiny_px).min(rect[2] * 0.35)
        } else {
            0.0
        };
        let label_w =
            (rect[2] - CARD_PAD_X * 2.0 - if ts_w > 0.0 { ts_w + 8.0 } else { 0.0 }).max(0.0);
        self.text(
            [
                rect[0] + CARD_PAD_X,
                text_y_centered(header_rect, self.typo.small_px),
            ],
            label,
            t.text_muted,
            self.typo.small_px,
            label_w,
            0.34,
        );
        if ts_w > 4.0 {
            self.text(
                [
                    rect[0] + rect[2] - CARD_PAD_X - ts_w,
                    text_y_centered(header_rect, self.typo.tiny_px),
                ],
                ts,
                t.text_muted.with_alpha(0.68),
                self.typo.tiny_px,
                ts_w + 1.0,
                0.34,
            );
        }

        if expanded && !lines.is_empty() {
            let body_y = rect[1] + TOOL_HEADER_H + 2.0;
            let body_h = (rect[1] + rect[3] - body_y - 6.0).max(2.0);
            self.flat(
                [rect[0] + CARD_PAD_X + 2.0, body_y, 2.0, body_h],
                t.border_subtle.with_alpha(0.55),
                1.0,
                0.26,
            );
            let tx = rect[0] + CARD_PAD_X + 10.0;
            let tw = (rect[2] - CARD_PAD_X * 2.0 - 10.0).max(0.0);
            let mut ly = body_y + 2.0;
            for line in lines {
                self.text(
                    [
                        tx,
                        text_y_centered([tx, ly, tw, self.typo.small_line_h], self.typo.small_px),
                    ],
                    line.as_str(),
                    t.text_muted.with_alpha(0.86),
                    self.typo.small_px,
                    tw,
                    0.34,
                );
                ly += self.typo.small_line_h;
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "renders collapsible categorized tool group header plus expandable tool call rows"
    )]
    fn paint_tool_group_card(
        &mut self,
        rect: [f32; 4],
        block_id: u64,
        timestamp: &str,
        category: ChatToolCategory,
        calls: &[super::ChatToolItem],
        expanded: bool,
        rows: &[super::layout::MeasuredToolRow],
    ) {
        let t = self.theme;
        let cat_color = category_accent(category, t);
        let agg_status = group_aggregate_status(calls);
        let (_, status_color) = tool_status_style(agg_status, t);

        let block_hit = join_prefix_u64(CHAT_TOGGLE_BLOCK_HIT_PREFIX, block_id);
        let hovered = self.is_hovered(&block_hit);
        let fill = t
            .bg_bar
            .mix_oklab(cat_color, if hovered { 0.09 } else { 0.05 })
            .with_alpha(0.86);
        let border = cat_color.with_alpha(if hovered { 0.55 } else { 0.28 });
        self.boxed(rect, fill, (border, 1.0), t.radius_sm, 0.16);

        // Header row (disjoint vertically from child tool rows below!).
        let header_rect = [rect[0], rect[1], rect[2], TOOL_HEADER_H.min(rect[3])];
        if self.seen_block_hits.insert(block_id) {
            self.hit(block_hit, header_rect);
        }

        let mut hx = rect[0] + CARD_PAD_X;
        let right_edge = rect[0] + rect[2] - CARD_PAD_X;
        let chevron = if expanded { "▾" } else { "▸" };
        self.text(
            [hx, text_y_centered(header_rect, self.typo.small_px)],
            chevron,
            cat_color.with_alpha(0.92),
            self.typo.small_px,
            12.0,
            0.34,
        );
        hx += 13.0;

        // Category badge pill (e.g. `EDIT`, `CMD`, `READ`).
        let badge_label = category.short_label();
        let badge_w = (t.text_width(badge_label, self.typo.tiny_px) + 10.0).clamp(28.0, 56.0);
        let badge_h = (header_rect[3] - 10.0).clamp(14.0, 18.0);
        let badge_y = header_rect[1] + (header_rect[3] - badge_h) * 0.5;
        if hx + badge_w <= right_edge - 16.0 {
            if let Some(br) = self.flat(
                [hx, badge_y, badge_w, badge_h],
                cat_color.with_alpha(0.18),
                t.radius_sm,
                0.26,
            ) {
                self.text_centered(
                    br,
                    badge_label,
                    cat_color.with_alpha(0.98),
                    self.typo.tiny_px,
                    4.0,
                    0.34,
                );
            }
            hx += badge_w + 7.0;
        }

        // Right-aligned status dot + optional timestamp.
        let mut rx = right_edge;
        let ts = timestamp.trim();
        if !ts.is_empty() && rx - hx >= 110.0 {
            let ts_w = t.text_width(ts, self.typo.tiny_px).min(64.0);
            self.text(
                [rx - ts_w, text_y_centered(header_rect, self.typo.tiny_px)],
                ts,
                t.text_muted.with_alpha(0.70),
                self.typo.tiny_px,
                ts_w + 1.0,
                0.34,
            );
            rx -= ts_w + 8.0;
        }
        let dot_sz = 6.0;
        if rx - dot_sz >= hx + 8.0 {
            self.flat(
                [
                    rx - dot_sz,
                    header_rect[1] + (header_rect[3] - dot_sz) * 0.5,
                    dot_sz,
                    dot_sz,
                ],
                status_color,
                dot_sz * 0.5,
                0.34,
            );
            rx -= dot_sz + 8.0;
        }

        // Summary text (`· 3 calls`, or inline single-call target when collapsed).
        let summary = if calls.len() == 1 {
            let only = &calls[0];
            let target = if only.target.trim().is_empty() {
                only.name.trim()
            } else {
                only.target.trim()
            };
            if !expanded && !target.is_empty() {
                format!("· 1 call · {target}")
            } else {
                "· 1 call".to_owned()
            }
        } else {
            format!("· {} calls", calls.len())
        };
        let sum_w = (rx - hx).max(0.0);
        if sum_w > 6.0 {
            self.text(
                [hx, text_y_centered(header_rect, self.typo.small_px)],
                summary,
                t.text_primary.with_alpha(0.88),
                self.typo.small_px,
                sum_w,
                0.34,
            );
        }

        if !expanded || rows.is_empty() {
            return;
        }

        // Subtle divider between header and tool call list.
        self.flat(
            [
                rect[0] + CARD_PAD_X,
                rect[1] + TOOL_HEADER_H,
                (rect[2] - CARD_PAD_X * 2.0).max(0.0),
                1.0,
            ],
            t.border_subtle.with_alpha(0.24),
            0.0,
            0.24,
        );

        let row_x = rect[0] + CARD_PAD_X;
        let row_w = (rect[2] - CARD_PAD_X * 2.0).max(0.0);
        let mut cy = rect[1] + TOOL_HEADER_H + 4.0;

        for (ri, mr) in rows.iter().enumerate() {
            let item = &calls[mr.item_idx];
            let row_rect = [row_x, cy, row_w, mr.row_h];
            let call_hit = format!("{CHAT_TOGGLE_CALL_HIT_PREFIX}{block_id}:{}", mr.item_idx);
            let row_hovered = self.is_hovered(&call_hit);

            if intersect_rects(row_rect, self.geom.list_rect).is_some() {
                let row_bg = if row_hovered {
                    t.bg_selected.with_alpha(0.55)
                } else {
                    t.bg_raised.with_alpha(0.36)
                };
                if let Some(r) = self.flat(row_rect, row_bg, t.radius_sm, 0.24) {
                    self.hit(call_hit, r);
                }

                let mut ix = row_x + 6.0;
                let iright = row_x + row_w - 6.0;
                let has_output = item.output.as_deref().is_some_and(|s| !s.is_empty());
                let icon = if has_output {
                    if item.expanded {
                        "▾"
                    } else {
                        "▸"
                    }
                } else {
                    "·"
                };
                self.text(
                    [ix, text_y_centered(row_rect, self.typo.tiny_px)],
                    icon,
                    t.text_muted,
                    self.typo.tiny_px,
                    10.0,
                    0.34,
                );
                ix += 11.0;

                // Right-aligned status pill (`RUN`/`OK`/`ERR`/`SKIP`).
                let (st_label, st_color) = tool_status_style(item.status, t);
                let st_w = (t.text_width(st_label, self.typo.tiny_px) + 10.0).clamp(26.0, 44.0);
                let st_h = (mr.row_h - 6.0).clamp(12.0, 18.0);
                let st_y = row_rect[1] + (mr.row_h - st_h) * 0.5;
                let mut text_right = iright;
                if iright - st_w >= ix + 16.0 {
                    if let Some(sr) = self.flat(
                        [iright - st_w, st_y, st_w, st_h],
                        st_color.with_alpha(0.16),
                        t.radius_sm,
                        0.28,
                    ) {
                        self.text_centered(
                            sr,
                            st_label,
                            st_color.with_alpha(0.95),
                            self.typo.tiny_px,
                            3.0,
                            0.34,
                        );
                    }
                    text_right = iright - st_w - 6.0;
                }

                let target_str = if item.target.trim().is_empty() {
                    item.name.trim()
                } else {
                    item.target.trim()
                };
                let detail_str = item.detail.trim();
                let avail = (text_right - ix).max(0.0);
                if avail > 6.0 {
                    if !detail_str.is_empty() && avail >= 120.0 {
                        let target_w = t
                            .text_width(target_str, self.typo.small_px)
                            .min(avail * 0.62);
                        self.text(
                            [ix, text_y_centered(row_rect, self.typo.small_px)],
                            target_str,
                            t.text_primary,
                            self.typo.small_px,
                            target_w.max(8.0),
                            0.34,
                        );
                        let dx = ix + target_w + 8.0;
                        let dw = (text_right - dx).max(0.0);
                        if dw > 10.0 {
                            self.text(
                                [dx, text_y_centered(row_rect, self.typo.tiny_px)],
                                detail_str,
                                t.text_muted.with_alpha(0.82),
                                self.typo.tiny_px,
                                dw,
                                0.34,
                            );
                        }
                    } else {
                        self.text(
                            [ix, text_y_centered(row_rect, self.typo.small_px)],
                            target_str,
                            t.text_primary,
                            self.typo.small_px,
                            avail,
                            0.34,
                        );
                    }
                }
            }
            cy += mr.row_h;

            // Optional expanded tool output preview box.
            if mr.output_h > 0.0 && !mr.output_lines.is_empty() {
                let out_rect = [
                    row_x + 4.0,
                    cy + 2.0,
                    (row_w - 8.0).max(4.0),
                    (mr.output_h - 4.0).max(4.0),
                ];
                if intersect_rects(out_rect, self.geom.list_rect).is_some() {
                    self.boxed(
                        out_rect,
                        t.bg_bar.with_alpha(0.92),
                        (t.border_subtle.with_alpha(0.32), 1.0),
                        t.radius_sm,
                        0.24,
                    );
                    let ox = out_rect[0] + CODE_PAD_X;
                    let ow = (out_rect[2] - CODE_PAD_X * 2.0).max(0.0);
                    let mut ly = out_rect[1] + CODE_PAD_Y;
                    for line in &mr.output_lines {
                        self.text(
                            [
                                ox,
                                text_y_centered(
                                    [ox, ly, ow, self.typo.code_line_h],
                                    self.typo.code_px,
                                ),
                            ],
                            line.as_str(),
                            t.text_muted.mix_oklab(t.text_primary, 0.55),
                            self.typo.code_px,
                            ow,
                            0.34,
                        );
                        ly += self.typo.code_line_h;
                    }
                }
                cy += mr.output_h;
            }

            if ri + 1 < rows.len() {
                cy += TOOL_ROW_GAP;
            }
        }
    }

    fn paint_notice(&mut self, rect: [f32; 4], label: &str) {
        if label.is_empty() || rect[2] <= 0.0 || rect[3] <= 0.0 {
            return;
        }
        let t = self.theme;
        let min_pill = rect[2].min(36.0);
        let pill_w = (t.text_width(label, self.typo.tiny_px) + 18.0)
            .min(rect[2])
            .max(min_pill);
        let pill_x = rect[0] + ((rect[2] - pill_w) * 0.5).max(0.0);
        let mid_y = rect[1] + rect[3] * 0.5;
        let line_gap = 8.0;
        let left_w = (pill_x - rect[0] - line_gap).max(0.0);
        if left_w >= 12.0 {
            self.flat(
                [rect[0], mid_y, left_w, 1.0],
                t.border_subtle.with_alpha(0.26),
                0.0,
                0.18,
            );
            self.flat(
                [pill_x + pill_w + line_gap, mid_y, left_w, 1.0],
                t.border_subtle.with_alpha(0.26),
                0.0,
                0.18,
            );
        }
        if let Some(r) = self.boxed(
            [pill_x, rect[1], pill_w, rect[3]],
            t.bg_bar.with_alpha(0.50),
            (t.border_subtle.with_alpha(0.28), 1.0),
            rect[3] * 0.5,
            0.22,
        ) {
            self.text_centered(
                r,
                label,
                t.text_muted.with_alpha(0.84),
                self.typo.tiny_px,
                6.0,
                0.32,
            );
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "paints a single wrapped Markdown line with inline code pills, emphasis colors, and clickable links"
    )]
    fn paint_styled_line(
        &mut self,
        pos: [f32; 2],
        line: &StyledLine,
        font_px: f32,
        line_h: f32,
        avail_w: f32,
        base_color: Color,
        z: f32,
    ) {
        if line.text.is_empty() || avail_w <= 2.0 {
            return;
        }
        let line_rect = [pos[0], pos[1], avail_w, line_h];
        if intersect_rects(line_rect, self.geom.list_rect).is_none() {
            return;
        }
        let text_y = text_y_centered(line_rect, font_px);
        if line.styles.is_empty() && line.links.is_empty() {
            self.text(
                [pos[0], text_y],
                line.text.as_str(),
                base_color,
                font_px,
                avail_w,
                z,
            );
            return;
        }

        let t = self.theme;
        let adv = self.typo.advance(font_px);

        // 1. Background pills behind inline `code` spans.
        for sp in &line.styles {
            if sp.kind == StyledRunKind::Code {
                let (col_start, col_len) =
                    char_span_columns(&line.text, sp.char_start, sp.char_end);
                let x0 = pos[0] + col_start as f32 * adv;
                let w = (col_len as f32 * adv).min((pos[0] + avail_w - x0).max(0.0));
                if w > 1.0 {
                    self.flat(
                        [
                            (x0 - 2.0).max(pos[0]),
                            text_y - 1.0,
                            (w + 4.0).min(avail_w),
                            font_px + 2.0,
                        ],
                        t.bg_bar.with_alpha(0.85),
                        3.0,
                        z - 0.04,
                    );
                }
            }
        }

        // 2. Partition `line.text` into colored style/link runs at exact character boundaries.
        let total_chars = line.text.chars().count();
        let mut cuts = Vec::with_capacity(2 + line.styles.len() * 2 + line.links.len() * 2);
        cuts.push(0usize);
        cuts.push(total_chars);
        for sp in &line.styles {
            cuts.push(sp.char_start.min(total_chars));
            cuts.push(sp.char_end.min(total_chars));
        }
        for lk in &line.links {
            cuts.push(lk.char_start.min(total_chars));
            cuts.push(lk.char_end.min(total_chars));
        }
        cuts.sort_unstable();
        cuts.dedup();

        let mut col_cursor = 0usize;
        for win in cuts.windows(2) {
            let (cs, ce) = (win[0], win[1]);
            if ce <= cs {
                continue;
            }
            let Some(seg) = crate::markdown::slice_chars(&line.text, cs, ce) else {
                continue;
            };
            let seg_cols = display_width(seg);
            let seg_x = pos[0] + col_cursor as f32 * adv;
            let seg_avail = (pos[0] + avail_w - seg_x).max(0.0);
            col_cursor += seg_cols;
            if seg_avail <= 1.0 {
                break;
            }

            let is_link = line
                .links
                .iter()
                .any(|l| l.char_start <= cs && ce <= l.char_end);
            let is_code = line
                .styles
                .iter()
                .any(|s| s.kind == StyledRunKind::Code && s.char_start <= cs && ce <= s.char_end);
            let is_bold = line
                .styles
                .iter()
                .any(|s| s.kind == StyledRunKind::Bold && s.char_start <= cs && ce <= s.char_end);
            let is_strike = line
                .styles
                .iter()
                .any(|s| s.kind == StyledRunKind::Strike && s.char_start <= cs && ce <= s.char_end);

            let seg_color = if is_link {
                t.accent
            } else if is_code {
                t.accent.mix_oklab(t.text_primary, 0.45)
            } else if is_strike {
                t.text_muted
            } else if is_bold {
                base_color.adjust_oklab(0.07, 1.0, 0.0)
            } else {
                base_color
            };

            self.text([seg_x, text_y], seg, seg_color, font_px, seg_avail, z);

            if is_strike && seg_cols > 0 {
                let sw = (seg_cols as f32 * adv).min(seg_avail);
                if sw > 1.0 {
                    self.flat(
                        [seg_x, text_y + font_px * 0.52, sw, 1.0],
                        t.text_muted.with_alpha(0.75),
                        0.0,
                        z + 0.02,
                    );
                }
            }
        }

        // 3. Link underlines and clickable `chat:link:<url>` hit boxes (deduplicated per frame).
        for span in &line.links {
            self.emit_link_span(line_rect, &line.text, span, font_px, z + 0.02);
        }
    }

    fn emit_link_span(
        &mut self,
        line_rect: [f32; 4],
        line_text: &str,
        span: &WrappedLinkSpan,
        font_px: f32,
        z: f32,
    ) {
        let [text_x, line_y, max_w, line_h] = line_rect;
        let adv = self.typo.advance(font_px);
        let (col_start, col_len) = char_span_columns(line_text, span.char_start, span.char_end);
        let x0 = text_x + col_start as f32 * adv;
        let raw_w = (col_len as f32 * adv).max(adv);
        let clamped_w = raw_w.min((text_x + max_w - x0).max(0.0));
        if clamped_w <= 1.0 {
            return;
        }
        self.flat(
            [x0, line_y + line_h - 2.0, clamped_w, 1.0],
            self.theme.accent.with_alpha(0.75),
            0.0,
            z,
        );
        let target = span.raw.trim();
        if !target.is_empty() {
            let seq = self.next_link_hit;
            self.next_link_hit += 1;
            let hit_id = format!("{CHAT_LINK_HIT_PREFIX}{seq}:{target}");
            self.hit(hit_id, [x0, line_y, clamped_w, line_h]);
        }
    }

    fn finish(self) -> UiDrawList {
        self.canvas.finish()
    }
}

/// Map a Unicode scalar span `[char_start, char_end)` on `text` to monospace `(start_col, span_cols)`.
fn char_span_columns(text: &str, char_start: usize, char_end: usize) -> (usize, usize) {
    let mut byte_start = text.len();
    let mut byte_end = text.len();
    let mut total_chars = 0usize;
    for (idx, (bi, _)) in text.char_indices().enumerate() {
        if idx == char_start {
            byte_start = bi;
        }
        if idx == char_end {
            byte_end = bi;
        }
        total_chars = idx + 1;
    }
    if char_start >= char_end || byte_end < byte_start {
        byte_end = byte_start;
    }
    let extra_start = char_start.saturating_sub(total_chars);
    let extra_end = char_end.saturating_sub(total_chars);
    let col_start = display_width(&text[..byte_start]) + extra_start;
    let col_len =
        display_width(&text[byte_start..byte_end]) + extra_end.saturating_sub(extra_start);
    (col_start, col_len)
}

/// Horizontally window a single-line editable buffer so the caret at `cursor_chars` always stays
/// inside `avail_w` without triggering text overflow.
fn window_single_line_text(
    text: &str,
    cursor_chars: usize,
    avail_w: f32,
    font_px: f32,
    theme: &ThemeTokens,
) -> (String, f32) {
    let total_chars = text.chars().count();
    let caret = cursor_chars.min(total_chars);
    let adv = (font_px * theme.effective_char_aspect()).max(1.0);
    let max_cols = ((avail_w.max(0.0) + 0.01) / adv).floor() as usize;
    if max_cols == 0 {
        return (String::new(), 0.0);
    }

    let caret_byte = if caret == 0 {
        0
    } else {
        text.char_indices()
            .nth(caret)
            .map_or(text.len(), |(i, _)| i)
    };
    let full_cols = display_width(text);
    if full_cols <= max_cols {
        let caret_px = theme.text_width(&text[..caret_byte], font_px);
        return (text.to_owned(), caret_px);
    }

    // Scroll window left boundary just far enough that the caret sits within `max_cols - 1` cols.
    let caret_cols = display_width(&text[..caret_byte]);
    let target_start_col = caret_cols.saturating_sub(max_cols.saturating_sub(1));

    let mut cur_col = 0usize;
    let mut start_byte = 0usize;
    let mut start_col = 0usize;
    let mut found_start = target_start_col == 0;
    let mut end_byte = text.len();
    for (cluster, cw) in grapheme_clusters(text) {
        let cluster_byte = cluster.as_ptr() as usize - text.as_ptr() as usize;
        if !found_start && cur_col >= target_start_col {
            start_byte = cluster_byte;
            start_col = cur_col;
            found_start = true;
        }
        if found_start {
            let visible_cols = cur_col.saturating_sub(start_col);
            if visible_cols + cw > max_cols {
                end_byte = cluster_byte;
                break;
            }
        }
        cur_col += cw;
    }
    if !found_start {
        start_byte = caret_byte;
        end_byte = caret_byte;
    }
    if end_byte < start_byte {
        end_byte = start_byte;
    }
    let slice = &text[start_byte..end_byte];
    let caret_in_slice_byte = caret_byte.clamp(start_byte, end_byte);
    let caret_px = theme.text_width(&text[start_byte..caret_in_slice_byte], font_px);
    (slice.to_owned(), caret_px)
}

pub(super) fn paint_agent_chat_view(
    model: &AgentChatModel<'_>,
    width: f32,
    height: f32,
    theme: &ThemeTokens,
) -> AgentChatOutput {
    let w = clean_non_neg(width);
    let h = clean_non_neg(height);
    if w < 1.0 || h < 1.0 {
        return AgentChatOutput {
            draw_list: UiDrawList::new(w, h),
            content_height: 0.0,
            viewport_height: 0.0,
            list_rect: [0.0, 0.0, w, 0.0],
            composer_rect: [0.0, h, w, 0.0],
            search_rect: None,
        };
    }

    let typo = ChatTypo::from_model(model, theme);
    let geom = ChatChromeGeom::compute(model, w, h);
    let timeline = measure_timeline(model, &geom, typo);
    let viewport_height = geom.list_rect[3];
    let max_scroll = (timeline.content_height - viewport_height).max(0.0);
    let scroll = clean_non_neg(model.scroll_offset_px).min(max_scroll);

    let mut painter = ChatPainter::new(model, geom, typo, theme);
    // Base panel surface (`z = 0.0`).
    painter.flat([0.0, 0.0, w, h], theme.bg_panel, 0.0, 0.0);

    if let Some(r) = geom.header_rect {
        painter.paint_header(r);
    }
    if let Some(r) = geom.filter_rect {
        painter.paint_filters(r);
    }
    if let Some(r) = geom.search_rect {
        painter.paint_search_bar(r);
    }
    if let Some(r) = geom.waiting_rect {
        painter.paint_waiting_banner(r);
    }
    painter.paint_timeline(&timeline, scroll);
    painter.paint_composer(geom.composer_rect);

    AgentChatOutput {
        draw_list: painter.finish(),
        content_height: timeline.content_height,
        viewport_height,
        list_rect: geom.list_rect,
        composer_rect: geom.composer_rect,
        search_rect: geom.search_rect,
    }
}
