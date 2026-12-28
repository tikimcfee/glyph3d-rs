//! Calm Stage-native GPU draw-list painter for the Agent Chat view.

use std::collections::HashSet;

use super::layout::{
    composer_cursor_visual_pos, copy_chip_width, is_mid_reveal, measure_timeline, sanitize_reveal,
    tool_status_label, ChatChromeGeom, ChatComposerLayout, ChatTypo, MarkdownItem,
    MeasuredBlockContent, MeasuredTimeline, MeasuredToolRow, CARD_PAD_X, CARD_PAD_Y, CODE_PAD_X,
    CODE_PAD_Y, LIST_PAD_TOP, META_GAP, META_ROW_H, REVEAL_MIN_VISIBLE, TOOL_HEADER_H,
    TOOL_ROW_GAP,
};
use super::{
    AgentChatModel, AgentChatOutput, ChatBlockKind, ChatComposerGeom, ChatCopySnippet,
    ChatPromptRole, ChatSelectableLine, ChatTextSelection, ChatToolCategory, ChatToolItem,
    ChatToolStatus, CHAT_COMPOSER_HIT_ID, CHAT_COMPOSER_RESIZE_HIT_ID, CHAT_COPY_BLOCK_HIT_PREFIX,
    CHAT_COPY_CALL_HIT_PREFIX, CHAT_COPY_CODE_HIT_PREFIX, CHAT_FILTER_HIT_PREFIX,
    CHAT_JUMP_LATEST_HIT_ID, CHAT_JUMP_TERMINAL_HIT_ID, CHAT_LINK_HIT_PREFIX,
    CHAT_LOAD_OLDER_HIT_ID, CHAT_SCROLLBAR_HIT_ID, CHAT_SEARCH_CLEAR_HIT_ID, CHAT_SEARCH_HIT_ID,
    CHAT_SEND_HIT_ID, CHAT_TOGGLE_BLOCK_HIT_PREFIX, CHAT_TOGGLE_CALL_HIT_PREFIX,
};
use crate::display_width::{display_width, grapheme_clusters};
use crate::draw::{
    clean_color, clip_to_bounds, intersect_rects, join_prefix_str, join_prefix_u64,
    text_y_centered, UiCanvas, UiDrawList, UiHitBox,
};
use crate::layout::clean_non_neg;
use crate::markdown::{StyledLine, StyledRunKind, WrappedLinkSpan};
use crate::scroll::{ScrollbarGeom, ScrollbarMetrics, SCROLLBAR_GUTTER_PX};
use crate::text_input::char_to_byte_idx;
use crate::theme::{Color, ThemeTokens};

const WAITING_AMBER: Color = Color::rgba(0.95, 0.68, 0.22, 1.0);
const STATUS_OK_GREEN: Color = Color::rgba(0.32, 0.82, 0.54, 1.0);
const STATUS_ERR_RED: Color = Color::rgba(0.94, 0.38, 0.36, 1.0);
const PEER_TEAL: Color = Color::rgba(0.24, 0.78, 0.76, 1.0);
const SYSTEM_SLATE: Color = Color::rgba(0.54, 0.66, 0.84, 1.0);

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
    let label = tool_status_label(status);
    let color = match status {
        ChatToolStatus::Running => WAITING_AMBER,
        ChatToolStatus::Ok => STATUS_OK_GREEN,
        ChatToolStatus::Error => STATUS_ERR_RED,
        ChatToolStatus::Abandoned => theme.text_muted,
    };
    (label, color)
}

fn group_aggregate_status(calls: &[ChatToolItem]) -> ChatToolStatus {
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

fn format_tool_call_copy_text(item: &ChatToolItem) -> String {
    let header = if !item.target.trim().is_empty() {
        item.target.trim()
    } else {
        item.name.trim()
    };
    let detail = item.detail.trim();
    let head_line = if !header.is_empty() && !detail.is_empty() && detail != header {
        format!("{header} — {detail}")
    } else if !header.is_empty() {
        header.to_owned()
    } else {
        detail.to_owned()
    };
    let out = item.output.as_deref().map(str::trim).unwrap_or("");
    match (head_line.is_empty(), out.is_empty()) {
        (true, true) => String::new(),
        (false, true) => head_line,
        (true, false) => out.to_owned(),
        (false, false) => format!("{head_line}\n{out}"),
    }
}

/// Resolve `sel` into an ordered `((start_idx, start_char_col), (end_idx, end_char_col))` range
/// over `lines`, handling both downward and upward drags identically.
fn resolve_selection_range(
    sel: ChatTextSelection,
    lines: &[ChatSelectableLine],
) -> Option<((usize, usize), (usize, usize))> {
    let idx_a = lines
        .iter()
        .position(|l| l.block_id == sel.start.block_id && l.line_idx == sel.start.line_idx)?;
    let idx_b = lines
        .iter()
        .position(|l| l.block_id == sel.end.block_id && l.line_idx == sel.end.line_idx)?;
    let a = (idx_a, sel.start.char_col);
    let b = (idx_b, sel.end.char_col);
    if a == b {
        return None;
    }
    if a <= b {
        Some((a, b))
    } else {
        Some((b, a))
    }
}

#[inline]
fn rect_contains(outer: [f32; 4], inner: [f32; 4], tol: f32) -> bool {
    inner[0] >= outer[0] - tol
        && inner[1] >= outer[1] - tol
        && inner[0] + inner[2] <= outer[0] + outer[2] + tol
        && inner[1] + inner[3] <= outer[1] + outer[3] + tol
}

/// Subtract an overlaying floating occluder (`jump_pill_rect`) from a timeline hit box so neither
/// overlaps partially while preserving the largest exposed clickable strip.
fn subtract_occluder(rect: [f32; 4], occ: [f32; 4]) -> Option<[f32; 4]> {
    let Some(inter) = intersect_rects(rect, occ) else {
        return Some(rect);
    };
    if inter[2] * inter[3] <= 0.5 {
        return Some(rect);
    }
    let rx0 = rect[0];
    let ry0 = rect[1];
    let rx1 = rect[0] + rect[2];
    let ry1 = rect[1] + rect[3];
    let ox0 = occ[0];
    let oy0 = occ[1];
    let ox1 = occ[0] + occ[2];
    let oy1 = occ[1] + occ[3];

    if rx0 >= ox0 - 0.5 && ry0 >= oy0 - 0.5 && rx1 <= ox1 + 0.5 && ry1 <= oy1 + 0.5 {
        return None;
    }

    let candidates = [
        (ox0 > rx0).then_some([rx0, ry0, ox0 - rx0, rect[3]]),
        (oy0 > ry0).then_some([rx0, ry0, rect[2], oy0 - ry0]),
        (ry1 > oy1).then_some([rx0, oy1, rect[2], ry1 - oy1]),
        (rx1 > ox1).then_some([ox1, ry0, rx1 - ox1, rect[3]]),
    ];
    candidates
        .into_iter()
        .flatten()
        .filter(|c| c[2] >= 2.0 && c[3] >= 2.0)
        .max_by(|a, b| (a[2] * a[3]).total_cmp(&(b[2] * b[3])))
}

/// Compute geometry and label for the floating `↓ Jump to latest` / unread capsule pill when enabled.
fn compute_jump_latest_pill(
    model: &AgentChatModel<'_>,
    geom: &ChatChromeGeom,
    typo: ChatTypo,
    theme: &ThemeTokens,
) -> Option<([f32; 4], String)> {
    let vp = geom.list_rect;
    if !model.show_jump_latest || vp[3] < 52.0 || vp[2] < 120.0 {
        return None;
    }
    let label = if model.unread_below > 0 {
        format!("↓ {} new", model.unread_below)
    } else {
        "↓ Latest".to_owned()
    };
    let right_gutter = if geom.has_scrollbar_gutter {
        SCROLLBAR_GUTTER_PX
    } else {
        0.0
    };
    let max_pill_w = (vp[2] - right_gutter - 24.0).max(0.0);
    if max_pill_w < 48.0 {
        return None;
    }
    let pill_h = 26.0;
    let pill_w =
        (theme.text_width(&label, typo.tiny_px) + 22.0).clamp(72.0_f32.min(max_pill_w), max_pill_w);
    let pill_x = vp[0] + vp[2] - right_gutter - 12.0 - pill_w;
    let pill_y = vp[1] + vp[3] - 12.0 - pill_h;
    if pill_x < vp[0] + 2.0 || pill_y < vp[1] + 2.0 {
        return None;
    }
    Some(([pill_x, pill_y, pill_w, pill_h], label))
}

struct ChatPainter<'a> {
    canvas: UiCanvas,
    theme: &'a ThemeTokens,
    model: &'a AgentChatModel<'a>,
    geom: ChatChromeGeom,
    typo: ChatTypo,
    active_clip_rect: Option<[f32; 4]>,
    alpha_scale: f32,
    jump_pill_rect: Option<[f32; 4]>,
    selection_range: Option<((usize, usize), (usize, usize))>,
    copy_snippets: Vec<ChatCopySnippet>,
    seen_block_hits: HashSet<u64>,
    seen_copy_hits: HashSet<String>,
    next_link_hit: usize,
}

impl<'a> ChatPainter<'a> {
    fn new(
        model: &'a AgentChatModel<'a>,
        geom: ChatChromeGeom,
        typo: ChatTypo,
        theme: &'a ThemeTokens,
        jump_pill_rect: Option<[f32; 4]>,
        selection_range: Option<((usize, usize), (usize, usize))>,
    ) -> Self {
        let est_rects = 24 + model.filters.len() * 2;
        let est_texts = 20 + model.filters.len();
        let est_hits = 10 + model.filters.len() + model.blocks.len().min(32);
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
            active_clip_rect: None,
            alpha_scale: 1.0,
            jump_pill_rect,
            selection_range,
            copy_snippets: Vec::new(),
            seen_block_hits: HashSet::new(),
            seen_copy_hits: HashSet::new(),
            next_link_hit: 0,
        }
    }

    fn bounds(&self) -> (f32, f32) {
        (self.geom.width, self.geom.height)
    }

    fn is_hovered(&self, hit_id: &str) -> bool {
        self.model.hovered_hit == Some(hit_id)
    }

    #[inline]
    fn scale_color(&self, c: Color) -> Color {
        if (self.alpha_scale - 1.0).abs() <= 1e-4 {
            c
        } else {
            Color([c.0[0], c.0[1], c.0[2], c.0[3] * self.alpha_scale])
        }
    }

    fn begin_clip_rect(&mut self, rect: [f32; 4], est_rects: usize, est_texts: usize) {
        debug_assert!(self.active_clip_rect.is_none());
        if let Some(bounded) = clip_to_bounds(rect, self.bounds()) {
            self.canvas.begin_clip(bounded, est_rects, est_texts);
            self.active_clip_rect = Some(bounded);
        }
    }

    fn end_clip_rect(&mut self) {
        if self.active_clip_rect.take().is_some() {
            self.canvas.end_clip();
        }
    }

    /// Temporarily switch the active clip region to `sub_rect` intersected with the current clip
    /// (and surface bounds) while modulating alpha by `alpha_scale`, then restore the outer clip.
    fn with_sub_clip(&mut self, sub_rect: [f32; 4], alpha_scale: f32, f: impl FnOnce(&mut Self)) {
        let Some(parent_clip) = self.active_clip_rect else {
            return;
        };
        let Some(inter) =
            intersect_rects(sub_rect, parent_clip).and_then(|r| clip_to_bounds(r, self.bounds()))
        else {
            return;
        };
        let next_alpha = self.alpha_scale * alpha_scale.clamp(0.0, 1.0);
        // Leave clip headroom below `MAX_PLUGIN_CLIPS` for restoring parent + composer clip.
        if self.canvas.dl.clips.len() >= 56 {
            let prev = self.alpha_scale;
            self.alpha_scale = next_alpha;
            f(self);
            self.alpha_scale = prev;
            return;
        }
        self.end_clip_rect();
        self.begin_clip_rect(inter, 12, 16);
        let prev = self.alpha_scale;
        self.alpha_scale = next_alpha;
        f(self);
        self.alpha_scale = prev;
        self.end_clip_rect();
        self.begin_clip_rect(parent_clip, 24, 32);
    }

    fn boxed(
        &mut self,
        rect: [f32; 4],
        fill: Color,
        border: (Color, f32),
        radius: f32,
        z: f32,
    ) -> Option<[f32; 4]> {
        if let Some(clip) = self.active_clip_rect {
            intersect_rects(rect, clip)?;
        }
        let fill = self.scale_color(fill);
        let border = (self.scale_color(border.0), border.1);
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
        if text.is_empty()
            || !max_width.is_finite()
            || max_width + 0.01 < self.typo.advance(font_px)
        {
            return;
        }
        if !pos[0].is_finite() || !pos[1].is_finite() {
            return;
        }
        let color = self.scale_color(color);
        if color.0[3] <= 0.004 {
            return;
        }
        if let Some(clip) = self.active_clip_rect {
            let adv = self.theme.text_width(&text, font_px);
            let box_w = adv.min(max_width).max(1e-3);
            let probe = [pos[0], pos[1], box_w, font_px];
            if intersect_rects(probe, clip).is_none() {
                return;
            }
            self.canvas.text(pos, text, color, font_px, max_width, z);
            return;
        }
        if pos[0] < 0.0 || pos[1] < 0.0 || pos[0] >= self.geom.width || pos[1] >= self.geom.height {
            return;
        }
        let max_w = max_width.min((self.geom.width - pos[0]).max(0.0));
        if max_w + 0.01 < self.typo.advance(font_px) {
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

    /// Emit a top-level chrome hit box clipped to surface bounds.
    fn hit(&mut self, id: impl Into<String>, rect: [f32; 4]) {
        if let Some(clip) = self.active_clip_rect {
            self.canvas.dl.push_clipped_hit_box(id, rect, clip);
        } else if let Some(clipped) = clip_to_bounds(rect, self.bounds()) {
            self.canvas.dl.hit_boxes.push(UiHitBox {
                id: id.into(),
                rect: clipped,
            });
        }
    }

    /// Emit a timeline hit box clipped to the active clip region, bounded to surface bounds, and
    /// trimmed away from any floating `jump_pill_rect` occluder. Returns the emitted rect.
    fn emit_timeline_hit(&mut self, id: impl Into<String>, rect: [f32; 4]) -> Option<[f32; 4]> {
        let clipped = if let Some(clip) = self.active_clip_rect {
            intersect_rects(rect, clip)?
        } else {
            rect
        };
        let bounded = clip_to_bounds(clipped, self.bounds())?;
        let final_rect = if let Some(occ) = self.jump_pill_rect {
            subtract_occluder(bounded, occ)?
        } else {
            bounded
        };
        self.canvas.dl.hit_boxes.push(UiHitBox {
            id: id.into(),
            rect: final_rect,
        });
        Some(final_rect)
    }

    /// Paint a translucent selection highlight rect behind text when `sel_idx` lies inside
    /// `self.selection_range`.
    fn paint_selection_highlight(
        &mut self,
        sel_idx: usize,
        lines: &[ChatSelectableLine],
        screen_y: f32,
        z: f32,
    ) {
        let Some(((s_idx, s_col), (e_idx, e_col))) = self.selection_range else {
            return;
        };
        if sel_idx < s_idx || sel_idx > e_idx {
            return;
        }
        let Some(line) = lines.get(sel_idx) else {
            return;
        };
        let total_chars = line.text.chars().count();
        let (c0, c1, empty_marker) = if s_idx == e_idx {
            (s_col.min(total_chars), e_col.min(total_chars), false)
        } else if sel_idx == s_idx {
            (s_col.min(total_chars), total_chars, total_chars == 0)
        } else if sel_idx == e_idx {
            (0, e_col.min(total_chars), false)
        } else {
            (0, total_chars, total_chars == 0)
        };
        let col0 = display_width(&line.text[..char_to_byte_idx(&line.text, c0)]);
        let col1 = display_width(&line.text[..char_to_byte_idx(&line.text, c1)]);
        if col1 <= col0 && !empty_marker {
            return;
        }
        let adv = line.char_advance.max(1.0);
        let x0 = line.x + col0 as f32 * adv;
        let raw_w = if col1 > col0 {
            (col1 - col0) as f32 * adv
        } else {
            adv
        };
        let max_w = (line.x + line.width - x0).max(0.0);
        let w = raw_w.min(max_w);
        if w > 0.5 && line.height > 0.5 {
            let ac = self.theme.accent.0;
            let sel_fill = Color::rgba(ac[0], ac[1], ac[2], 0.30);
            self.flat([x0, screen_y, w, line.height], sel_fill, 2.0, z);
        }
    }

    /// Paint a subtle `Copy` / `Copied ✓` chip and emit its hit box + copy snippet when unoccluded.
    fn paint_copy_chip(
        &mut self,
        chip_rect: [f32; 4],
        hit_id: String,
        copy_text: &str,
        parent_emitted_rect: Option<[f32; 4]>,
        z: f32,
    ) {
        if copy_text.is_empty() || chip_rect[2] < 20.0 || chip_rect[3] < 10.0 {
            return;
        }
        let t = self.theme;
        let is_copied = self.model.copied_hit == Some(hit_id.as_str());
        let hovered = self.is_hovered(&hit_id);
        let label = if is_copied { "Copied ✓" } else { "Copy" };
        let (fill, border, tc) = if is_copied {
            (
                STATUS_OK_GREEN.with_alpha(0.18),
                STATUS_OK_GREEN.with_alpha(0.56),
                STATUS_OK_GREEN.with_alpha(0.98),
            )
        } else if hovered {
            (
                t.bg_selected.with_alpha(0.76),
                t.border_focused.with_alpha(0.65),
                t.text_primary,
            )
        } else {
            (
                t.bg_panel.with_alpha(0.45),
                t.border_subtle.with_alpha(0.28),
                t.text_muted.with_alpha(0.80),
            )
        };
        let Some(r) = self.boxed(chip_rect, fill, (border, 1.0), t.radius_sm, z) else {
            return;
        };
        self.text_centered(r, label, tc, self.typo.tiny_px, 4.0, z + 0.04);

        let clipped = if let Some(clip) = self.active_clip_rect {
            let Some(c) = intersect_rects(r, clip) else {
                return;
            };
            c
        } else {
            r
        };
        let Some(bounded) = clip_to_bounds(clipped, self.bounds()) else {
            return;
        };
        // Never emit a copy hit box that collides with the floating jump pill.
        if let Some(occ) = self.jump_pill_rect {
            if let Some(inter) = intersect_rects(bounded, occ) {
                if inter[2] * inter[3] > 0.5 {
                    return;
                }
            }
        }
        // When nested inside a toggle header/row, guarantee strict containment so audit stays clean.
        if let Some(parent) = parent_emitted_rect {
            if !rect_contains(parent, bounded, 0.5) {
                return;
            }
        }
        if !self.seen_copy_hits.insert(hit_id.clone()) {
            return;
        }
        self.canvas.dl.hit_boxes.push(UiHitBox {
            id: hit_id.clone(),
            rect: bounded,
        });
        self.copy_snippets.push(ChatCopySnippet {
            hit_id,
            text: copy_text.to_owned(),
        });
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
        reason = "single-line search bar input renderer with horizontal cursor windowing"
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

    fn paint_composer(&mut self, rect: [f32; 4], composer: &ChatComposerLayout) {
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

        // Top 6px resize grip hit box + centered pill handle.
        if let Some(rr) = composer.resize_rect {
            let grip_hovered = self.is_hovered(CHAT_COMPOSER_RESIZE_HIT_ID);
            let pill_w = 32.0_f32.min((rr[2] - 8.0).max(0.0));
            if pill_w >= 8.0 {
                let pill_x = rr[0] + (rr[2] - pill_w) * 0.5;
                let pill_y = rr[1] + 2.0;
                let pill_color = if grip_hovered {
                    t.accent.with_alpha(0.85)
                } else {
                    t.border_subtle.with_alpha(0.55)
                };
                self.flat([pill_x, pill_y, pill_w, 2.5], pill_color, 1.25, 0.34);
            }
            self.hit(CHAT_COMPOSER_RESIZE_HIT_ID, rr);
        }

        let err = self
            .model
            .composer_error
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let g = composer.geom;

        // Multiline input box frame + focus/error styling.
        if g.input_rect[2] >= 12.0 && g.input_rect[3] >= 10.0 {
            let (fill, border, bw) = if err.is_some() {
                (t.bg_bar.with_alpha(0.95), t.border_urgent, 1.5)
            } else if self.model.composer_focused {
                (t.bg_bar.with_alpha(0.95), t.border_focused, 1.5)
            } else {
                (
                    t.bg_bar.with_alpha(0.72),
                    t.border_subtle.with_alpha(0.48),
                    1.0,
                )
            };
            if let Some(ir) = self.boxed(g.input_rect, fill, (border, bw), t.radius_sm, 0.40) {
                self.hit(CHAT_COMPOSER_HIT_ID, ir);
            }

            let max_cscroll = (g.content_height - g.viewport_height).max(0.0);
            let cscroll = clean_non_neg(self.model.composer_scroll_px).min(max_cscroll);

            // Clipped multiline text viewport (`g.text_rect`).
            if g.text_rect[2] >= g.char_advance && g.text_rect[3] >= 4.0 {
                self.begin_clip_rect(g.text_rect, 8, composer.wrapped.len().min(16) + 2);
                if self.active_clip_rect.is_some() {
                    if self.model.composer_text.is_empty() {
                        let placeholder = if self.model.composer_placeholder.trim().is_empty() {
                            "Message agent…"
                        } else {
                            self.model.composer_placeholder
                        };
                        let ph_x = if self.model.composer_focused {
                            g.text_rect[0] + 4.0
                        } else {
                            g.text_rect[0]
                        };
                        let ph_w = (g.text_rect[0] + g.text_rect[2] - ph_x).max(0.0);
                        let line_box = [g.text_rect[0], g.text_rect[1], g.text_rect[2], g.line_h];
                        self.text(
                            [ph_x, text_y_centered(line_box, g.font_px)],
                            placeholder,
                            t.text_muted.with_alpha(0.62),
                            g.font_px,
                            ph_w,
                            0.46,
                        );
                        if self.model.composer_focused {
                            let caret_h = (g.font_px + 2.0).min(g.line_h.max(6.0));
                            let caret_y = g.text_rect[1] + (g.line_h - caret_h).max(0.0) * 0.5;
                            self.flat([g.text_rect[0], caret_y, 1.5, caret_h], t.accent, 0.5, 0.50);
                        }
                    } else {
                        let total_chars = self.model.composer_text.chars().count();
                        let sel = self.model.composer_selection.and_then(|(lo, hi)| {
                            let lo = lo.min(total_chars);
                            let hi = hi.min(total_chars);
                            (lo < hi).then_some((lo, hi))
                        });
                        let ac = t.accent.0;
                        let sel_fill = Color::rgba(ac[0], ac[1], ac[2], 0.30);

                        for (li, wline) in composer.wrapped.iter().enumerate() {
                            let ly = g.text_rect[1] + li as f32 * g.line_h - cscroll;
                            if ly + g.line_h <= g.text_rect[1] - 1.0
                                || ly >= g.text_rect[1] + g.text_rect[3] + 1.0
                            {
                                continue;
                            }

                            // Selection highlight behind text.
                            if let Some((lo, hi)) = sel {
                                if lo < wline.char_end && hi > wline.char_start {
                                    let ov_s = lo.max(wline.char_start) - wline.char_start;
                                    let ov_e = hi.min(wline.char_end) - wline.char_start;
                                    let col_s = display_width(
                                        &wline.text[..char_to_byte_idx(&wline.text, ov_s)],
                                    );
                                    let col_e = display_width(
                                        &wline.text[..char_to_byte_idx(&wline.text, ov_e)],
                                    );
                                    let sx = g.text_rect[0] + col_s as f32 * g.char_advance;
                                    let sw = ((col_e.saturating_sub(col_s)) as f32
                                        * g.char_advance)
                                        .min((g.text_rect[0] + g.text_rect[2] - sx).max(0.0));
                                    if sw > 0.5 {
                                        self.flat([sx, ly, sw, g.line_h], sel_fill, 2.0, 0.44);
                                    }
                                } else if wline.char_start == wline.char_end
                                    && lo <= wline.char_start
                                    && hi > wline.char_end
                                {
                                    // Empty line spanned by multi-line selection.
                                    let sw = g.char_advance.min(g.text_rect[2]);
                                    if sw > 0.5 {
                                        self.flat(
                                            [g.text_rect[0], ly, sw, g.line_h],
                                            sel_fill,
                                            2.0,
                                            0.44,
                                        );
                                    }
                                }
                            }

                            if !wline.text.is_empty() {
                                let line_box = [g.text_rect[0], ly, g.text_rect[2], g.line_h];
                                self.text(
                                    [g.text_rect[0], text_y_centered(line_box, g.font_px)],
                                    wline.text.as_str(),
                                    t.text_primary,
                                    g.font_px,
                                    g.text_rect[2],
                                    0.46,
                                );
                            }
                        }

                        if self.model.composer_focused {
                            let caret_chars = self.model.composer_cursor.min(total_chars);
                            let (caret_line, caret_col) = composer_cursor_visual_pos(
                                &composer.wrapped,
                                caret_chars,
                                self.model.composer_wrap_end_affinity,
                            );
                            let caret_line_y =
                                g.text_rect[1] + caret_line as f32 * g.line_h - cscroll;
                            let caret_h = (g.font_px + 2.0).min(g.line_h.max(6.0));
                            let caret_y = caret_line_y + (g.line_h - caret_h).max(0.0) * 0.5;
                            let caret_x = (g.text_rect[0] + caret_col as f32 * g.char_advance)
                                .min((g.text_rect[0] + g.text_rect[2] - 1.5).max(g.text_rect[0]));
                            self.flat([caret_x, caret_y, 1.5, caret_h], t.accent, 0.5, 0.50);
                        }
                    }
                    self.end_clip_rect();
                }
            }

            // Slim internal scrollbar thumb along right inner edge of input box when overflowing.
            if g.content_height > g.viewport_height + 0.5
                && g.input_rect[2] >= 40.0
                && g.text_rect[3] >= 12.0
            {
                let sb_metrics = ScrollbarMetrics {
                    pad_y: 2.0,
                    min_track_h: 8.0,
                    min_thumb_h: 12.0,
                };
                if let Some(sg) = ScrollbarGeom::compute(
                    g.text_rect[1],
                    g.text_rect[3],
                    g.content_height,
                    cscroll,
                    sb_metrics,
                ) {
                    let thumb_w = 3.0;
                    let thumb_x = g.input_rect[0] + g.input_rect[2] - thumb_w - 2.5;
                    self.flat(
                        [thumb_x, sg.thumb_y, thumb_w, sg.thumb_h],
                        t.text_muted.with_alpha(0.45),
                        thumb_w * 0.5,
                        0.48,
                    );
                }
            }
        }

        // Send button pinned bottom-right of composer input row.
        let sr = composer.send_rect;
        if sr[2] >= 14.0 && sr[3] >= 12.0 {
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
            if let Some(r) = self.boxed(sr, fill, (border, 1.0), t.radius_sm, 0.40) {
                self.text_centered(r, composer.send_label, tc, self.typo.small_px, 4.0, 0.46);
                self.hit(CHAT_SEND_HIT_ID, r);
            }
        }

        if let (Some(err_text), Some(er)) = (err, composer.err_rect) {
            self.text(
                [er[0], er[1]],
                err_text,
                t.border_urgent.with_alpha(0.95),
                self.typo.tiny_px,
                er[2],
                0.46,
            );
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
        self.begin_clip_rect(vp, est_visible * 8 + 8, est_visible * 10 + 8);
        if self.active_clip_rect.is_none() {
            return;
        }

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
                    self.emit_timeline_hit(CHAT_LOAD_OLDER_HIT_ID, r);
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
            self.paint_block(
                card_rect,
                block,
                &mb.content,
                mb.first_sel_idx,
                &tl.selectable_lines,
            );
        }

        self.end_clip_rect();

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

    fn paint_jump_latest_pill(&mut self, pill_rect: [f32; 4], label: &str) {
        let t = self.theme;
        let hovered = self.is_hovered(CHAT_JUMP_LATEST_HIT_ID);
        let has_unread = self.model.unread_below > 0;
        let (fill, border, bw, tc) = if has_unread {
            (
                t.bg_raised
                    .mix_oklab(t.accent, if hovered { 0.28 } else { 0.20 })
                    .with_alpha(0.98),
                t.accent.with_alpha(if hovered { 0.92 } else { 0.75 }),
                if hovered { 1.25 } else { 1.0 },
                t.text_primary,
            )
        } else if hovered {
            (
                t.bg_selected.with_alpha(0.98),
                t.border_focused.with_alpha(0.82),
                1.0,
                t.text_primary,
            )
        } else {
            (
                t.bg_raised.with_alpha(0.96),
                t.border_subtle.with_alpha(0.68),
                1.0,
                t.text_primary,
            )
        };
        let radius = pill_rect[3] * 0.5;
        let Some(r) = clip_to_bounds(pill_rect, self.bounds()) else {
            return;
        };
        self.canvas.dl.push_shadow(
            [r[0], r[1] + 3.0, r[2], r[3]],
            [0.0, 0.0, 0.0, 0.42],
            radius,
            12.0,
            1.15,
        );
        if let Some(drawn) = self.boxed(r, fill, (border, bw), radius, 1.20) {
            self.text_centered(drawn, label, tc, self.typo.tiny_px, 8.0, 1.26);
            self.hit(CHAT_JUMP_LATEST_HIT_ID, drawn);
        }
    }

    fn paint_block(
        &mut self,
        card_rect: [f32; 4],
        block: &super::ChatBlock,
        content: &MeasuredBlockContent,
        first_sel_idx: usize,
        selectable_lines: &[ChatSelectableLine],
    ) {
        if card_rect[2] <= 4.0 || card_rect[3] <= 0.0 {
            return;
        }
        match (&block.kind, content) {
            (
                ChatBlockKind::User {
                    text, origin, role, ..
                },
                MeasuredBlockContent::User { items },
            ) => {
                self.paint_user_card(
                    card_rect,
                    block.id,
                    &block.timestamp,
                    origin.as_deref(),
                    role,
                    block.abandoned,
                    text,
                    items,
                    first_sel_idx,
                    selectable_lines,
                );
            }
            (
                ChatBlockKind::User {
                    text,
                    role,
                    expanded,
                    ..
                },
                MeasuredBlockContent::CollapsibleUser {
                    summary,
                    items,
                    full_body_h,
                    anim_body_h,
                    reveal,
                },
            ) => {
                let is_task = matches!(role, ChatPromptRole::TaskNotification { .. });
                self.paint_collapsible_user_card(
                    card_rect,
                    block.id,
                    &block.timestamp,
                    block.abandoned,
                    is_task,
                    summary,
                    text,
                    *expanded,
                    *reveal,
                    *full_body_h,
                    *anim_body_h,
                    items,
                    first_sel_idx,
                    selectable_lines,
                );
            }
            (ChatBlockKind::Assistant { text }, MeasuredBlockContent::Assistant { items }) => {
                self.paint_assistant_card(
                    card_rect,
                    block.id,
                    &block.timestamp,
                    block.abandoned,
                    text,
                    items,
                    first_sel_idx,
                    selectable_lines,
                );
            }
            (
                ChatBlockKind::Thinking { text, expanded, .. },
                MeasuredBlockContent::Thinking {
                    line_count,
                    lines,
                    full_body_h,
                    anim_body_h,
                    reveal,
                    ..
                },
            ) => {
                self.paint_thinking_card(
                    card_rect,
                    block.id,
                    &block.timestamp,
                    block.abandoned,
                    *expanded,
                    *reveal,
                    *full_body_h,
                    *anim_body_h,
                    *line_count,
                    text,
                    lines,
                    first_sel_idx,
                    selectable_lines,
                );
            }
            (
                ChatBlockKind::ToolGroup {
                    category,
                    calls,
                    expanded,
                    ..
                },
                MeasuredBlockContent::ToolGroup {
                    rows,
                    anim_body_h,
                    reveal,
                    ..
                },
            ) => {
                self.paint_tool_group_card(
                    card_rect,
                    block.id,
                    &block.timestamp,
                    *category,
                    calls,
                    *expanded,
                    *reveal,
                    *anim_body_h,
                    rows,
                    first_sel_idx,
                    selectable_lines,
                );
            }
            (ChatBlockKind::Notice { .. }, MeasuredBlockContent::Notice { label }) => {
                self.paint_notice(card_rect, label, first_sel_idx, selectable_lines);
            }
            _ => {}
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "card header row lays out optional badge/label, timestamp, and right-aligned Copy chip together"
    )]
    fn paint_card_meta(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        left_label: &str,
        left_color: Color,
        peer_badge: Option<(&str, bool)>,
        timestamp: &str,
        copy_block: Option<(u64, &str)>,
    ) {
        let t = self.theme;
        let mut right_x = x + w;

        // Rightmost: Copy chip when room permits.
        if let Some((block_id, raw_text)) = copy_block {
            if !raw_text.is_empty() {
                let hit_id = join_prefix_u64(CHAT_COPY_BLOCK_HIT_PREFIX, block_id);
                let is_copied = self.model.copied_hit == Some(hit_id.as_str());
                let chip_w = copy_chip_width(is_copied, self.typo, t);
                if right_x - x >= chip_w + 52.0 {
                    let chip_rect = [right_x - chip_w, y, chip_w, META_ROW_H];
                    self.paint_copy_chip(chip_rect, hit_id, raw_text, None, 0.30);
                    right_x -= chip_w + 6.0;
                }
            }
        }

        // Next from right: optional timestamp.
        let ts = timestamp.trim();
        let ts_w = if !ts.is_empty() && right_x - x >= 72.0 {
            t.text_width(ts, self.typo.tiny_px)
                .min((right_x - x) * 0.45)
        } else {
            0.0
        };
        if ts_w > 4.0 {
            self.text(
                [right_x - ts_w, y],
                ts,
                t.text_muted.with_alpha(0.72),
                self.typo.tiny_px,
                ts_w + 1.0,
                0.32,
            );
            right_x -= ts_w + 6.0;
        }

        let left_w = (right_x - x).max(0.0);
        if left_w <= 4.0 {
            return;
        }

        if let Some((badge_text, abandoned)) = peer_badge {
            if left_w >= 28.0 {
                let badge_w = (t.text_width(badge_text, self.typo.tiny_px) + 12.0).min(left_w);
                let badge_rect = [x, y, badge_w, META_ROW_H];
                let accent = if abandoned {
                    t.text_muted.with_alpha(0.72)
                } else {
                    PEER_TEAL
                };
                if let Some(br) = self.boxed(
                    badge_rect,
                    accent.with_alpha(0.18),
                    (accent.with_alpha(0.45), 1.0),
                    t.radius_sm,
                    0.28,
                ) {
                    self.text_centered(
                        br,
                        badge_text,
                        accent.with_alpha(0.98),
                        self.typo.tiny_px,
                        5.0,
                        0.34,
                    );
                }
                let rem_x = x + badge_w + 6.0;
                let rem_w = (right_x - rem_x).max(0.0);
                if abandoned && rem_w >= 48.0 {
                    self.text(
                        [rem_x, y],
                        "· abandoned",
                        t.text_muted.with_alpha(0.72),
                        self.typo.tiny_px,
                        rem_w,
                        0.32,
                    );
                }
            }
        } else if !left_label.is_empty() {
            self.text(
                [x, y],
                left_label,
                left_color,
                self.typo.tiny_px,
                left_w,
                0.32,
            );
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "renders full Human or Peer user card with markdown, copy chip, and selection"
    )]
    fn paint_user_card(
        &mut self,
        rect: [f32; 4],
        block_id: u64,
        timestamp: &str,
        origin: Option<&str>,
        role: &ChatPromptRole,
        abandoned: bool,
        raw_text: &str,
        items: &[MarkdownItem],
        first_sel_idx: usize,
        selectable_lines: &[ChatSelectableLine],
    ) {
        let t = self.theme;
        let is_peer = matches!(role, ChatPromptRole::Peer { .. });
        let accent = if is_peer { PEER_TEAL } else { t.accent };
        let fill = if abandoned {
            t.bg_raised.with_alpha(0.45)
        } else {
            t.bg_raised
                .mix_oklab(accent, if is_peer { 0.09 } else { 0.08 })
                .with_alpha(0.92)
        };
        let border = if abandoned {
            t.border_subtle.with_alpha(0.24)
        } else {
            accent.with_alpha(if is_peer { 0.34 } else { 0.28 })
        };
        self.boxed(rect, fill, (border, 1.0), t.radius_md, 0.16);
        let rail_h = (rect[3] - 8.0).max(4.0);
        self.flat(
            [rect[0] + 2.0, rect[1] + 4.0, 2.5, rail_h],
            if abandoned {
                t.text_muted.with_alpha(0.42)
            } else {
                accent.with_alpha(if is_peer { 0.88 } else { 0.85 })
            },
            1.25,
            0.22,
        );

        let tx = rect[0] + CARD_PAD_X + 5.0;
        let tw = (rect[2] - CARD_PAD_X * 2.0 - 5.0).max(0.0);
        let mut cy = rect[1] + CARD_PAD_Y;

        if let ChatPromptRole::Peer { sender } = role {
            let badge = match sender.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(s) => format!("Peer · {s}"),
                None => "Peer".to_owned(),
            };
            self.paint_card_meta(
                tx,
                cy,
                tw,
                "",
                accent,
                Some((&badge, abandoned)),
                timestamp,
                Some((block_id, raw_text)),
            );
        } else {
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
            self.paint_card_meta(
                tx,
                cy,
                tw,
                &sender,
                sender_color,
                None,
                timestamp,
                Some((block_id, raw_text)),
            );
        }
        cy += META_ROW_H + META_GAP;

        let body_color = if abandoned {
            t.text_muted.with_alpha(0.62)
        } else {
            t.text_primary
        };
        let mut sel_cursor = first_sel_idx;
        self.paint_markdown_items(
            block_id,
            tx,
            cy,
            tw,
            abandoned,
            body_color,
            items,
            &mut sel_cursor,
            selectable_lines,
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "renders collapsible TaskNotification / System card with animated reveal drawer"
    )]
    fn paint_collapsible_user_card(
        &mut self,
        rect: [f32; 4],
        block_id: u64,
        timestamp: &str,
        abandoned: bool,
        is_task: bool,
        summary: &str,
        raw_text: &str,
        expanded: bool,
        reveal: f32,
        full_body_h: f32,
        anim_body_h: f32,
        items: &[MarkdownItem],
        first_sel_idx: usize,
        selectable_lines: &[ChatSelectableLine],
    ) {
        let t = self.theme;
        let accent = if is_task { WAITING_AMBER } else { SYSTEM_SLATE };
        let pill_label = if is_task { "TASK" } else { "SYS" };
        let toggle_hit = join_prefix_u64(CHAT_TOGGLE_BLOCK_HIT_PREFIX, block_id);
        let hovered = self.is_hovered(&toggle_hit);
        let fill = t
            .bg_bar
            .mix_oklab(accent, if hovered { 0.10 } else { 0.05 })
            .with_alpha(if abandoned { 0.45 } else { 0.80 });
        let border = accent.with_alpha(if hovered { 0.56 } else { 0.30 });
        self.boxed(rect, fill, (border, 1.0), t.radius_sm, 0.16);

        let header_rect = [rect[0], rect[1], rect[2], TOOL_HEADER_H.min(rect[3])];
        let parent_hit = if self.seen_block_hits.insert(block_id) {
            self.emit_timeline_hit(toggle_hit, header_rect)
        } else {
            None
        };

        let mut hx = rect[0] + CARD_PAD_X;
        let mut rx = rect[0] + rect[2] - CARD_PAD_X;
        let chevron = if expanded { "▾" } else { "▸" };
        self.text(
            [hx, text_y_centered(header_rect, self.typo.small_px)],
            chevron,
            accent.with_alpha(0.92),
            self.typo.small_px,
            12.0,
            0.34,
        );
        hx += 13.0;

        let badge_w = (t.text_width(pill_label, self.typo.tiny_px) + 10.0).clamp(28.0, 52.0);
        let badge_h = (header_rect[3] - 10.0).clamp(14.0, 18.0);
        let badge_y = header_rect[1] + (header_rect[3] - badge_h) * 0.5;
        if hx + badge_w <= rx - 14.0 {
            if let Some(br) = self.flat(
                [hx, badge_y, badge_w, badge_h],
                accent.with_alpha(0.18),
                t.radius_sm,
                0.26,
            ) {
                self.text_centered(
                    br,
                    pill_label,
                    accent.with_alpha(0.98),
                    self.typo.tiny_px,
                    4.0,
                    0.34,
                );
            }
            hx += badge_w + 7.0;
        }

        // Right-aligned Copy chip when expanded (nested inside header_rect so it wins over toggle).
        if expanded && !raw_text.is_empty() {
            let copy_id = join_prefix_u64(CHAT_COPY_BLOCK_HIT_PREFIX, block_id);
            let is_copied = self.model.copied_hit == Some(copy_id.as_str());
            let chip_w = copy_chip_width(is_copied, self.typo, t);
            let chip_h = (header_rect[3] - 10.0).clamp(14.0, 18.0);
            let chip_y = header_rect[1] + (header_rect[3] - chip_h) * 0.5;
            if rx - chip_w >= hx + 28.0 {
                let chip_rect = [rx - chip_w, chip_y, chip_w, chip_h];
                self.paint_copy_chip(chip_rect, copy_id, raw_text, parent_hit, 0.30);
                rx -= chip_w + 6.0;
            }
        }

        let ts = timestamp.trim();
        if !ts.is_empty() && rx - hx >= 90.0 {
            let ts_w = t.text_width(ts, self.typo.tiny_px).min(64.0);
            self.text(
                [rx - ts_w, text_y_centered(header_rect, self.typo.tiny_px)],
                ts,
                t.text_muted.with_alpha(0.68),
                self.typo.tiny_px,
                ts_w + 1.0,
                0.34,
            );
            rx -= ts_w + 8.0;
        }

        let sum_w = (rx - hx).max(0.0);
        if sum_w > 6.0 && !summary.is_empty() {
            self.text(
                [hx, text_y_centered(header_rect, self.typo.small_px)],
                summary,
                t.text_primary
                    .with_alpha(if abandoned { 0.62 } else { 0.88 }),
                self.typo.small_px,
                sum_w,
                0.34,
            );
        }

        // Animated collapsible body (`reveal <= 0.001` skips painting completely!).
        if anim_body_h <= 0.0 || sanitize_reveal(reveal) <= REVEAL_MIN_VISIBLE || items.is_empty() {
            return;
        }
        let body_y = rect[1] + TOOL_HEADER_H;
        let paint_body = |p: &mut Self| {
            let rail_h = (full_body_h - 8.0).max(2.0);
            p.flat(
                [rect[0] + CARD_PAD_X + 2.0, body_y + 2.0, 2.0, rail_h],
                accent.with_alpha(0.55),
                1.0,
                0.26,
            );
            let tx = rect[0] + CARD_PAD_X + 10.0;
            let tw = (rect[2] - CARD_PAD_X * 2.0 - 10.0).max(0.0);
            let body_color = if abandoned {
                p.theme.text_muted.with_alpha(0.62)
            } else {
                p.theme.text_muted.mix_oklab(p.theme.text_primary, 0.65)
            };
            let mut sel_cursor = first_sel_idx;
            p.paint_markdown_items(
                block_id,
                tx,
                body_y + 4.0,
                tw,
                abandoned,
                body_color,
                items,
                &mut sel_cursor,
                selectable_lines,
            );
        };

        if is_mid_reveal(reveal) {
            let body_clip = [rect[0], body_y, rect[2], anim_body_h];
            let alpha = (sanitize_reveal(reveal) * 1.15).clamp(0.0, 1.0);
            self.with_sub_clip(body_clip, alpha, paint_body);
        } else {
            paint_body(self);
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "renders assistant markdown card with copy chip and selectable line tracking"
    )]
    fn paint_assistant_card(
        &mut self,
        rect: [f32; 4],
        block_id: u64,
        timestamp: &str,
        abandoned: bool,
        raw_text: &str,
        items: &[MarkdownItem],
        first_sel_idx: usize,
        selectable_lines: &[ChatSelectableLine],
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
            None,
            timestamp,
            Some((block_id, raw_text)),
        );
        cy += META_ROW_H + META_GAP;

        let body_color = if abandoned {
            t.text_muted.with_alpha(0.62)
        } else {
            t.text_primary
        };
        let mut sel_cursor = first_sel_idx;
        self.paint_markdown_items(
            block_id,
            tx,
            cy,
            tw,
            abandoned,
            body_color,
            items,
            &mut sel_cursor,
            selectable_lines,
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shared markdown item painter for Assistant, Human, Peer, and expanded Task/System cards"
    )]
    fn paint_markdown_items(
        &mut self,
        block_id: u64,
        tx: f32,
        mut cy: f32,
        tw: f32,
        abandoned: bool,
        body_color: Color,
        items: &[MarkdownItem],
        sel_cursor: &mut usize,
        selectable_lines: &[ChatSelectableLine],
    ) {
        let t = self.theme;
        let clip_bounds = self.active_clip_rect.unwrap_or(self.geom.list_rect);

        for item in items {
            let ih = item.height();
            let item_rect = [tx, cy, tw, ih];
            if intersect_rects(item_rect, clip_bounds).is_none() {
                *sel_cursor += item.selectable_line_count();
                cy += ih;
                continue;
            }
            match item {
                MarkdownItem::Blank { .. } => {}
                MarkdownItem::Rule { .. } => {
                    self.flat(
                        [tx, cy + ih * 0.5, tw, 1.0],
                        t.border_subtle.with_alpha(0.40),
                        0.0,
                        0.26,
                    );
                }
                MarkdownItem::Heading {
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
                        self.paint_selection_highlight(*sel_cursor, selectable_lines, ly, 0.32);
                        *sel_cursor += 1;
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
                MarkdownItem::Paragraph {
                    lines,
                    font_px,
                    line_h,
                    ..
                } => {
                    let mut ly = cy;
                    for line in lines {
                        self.paint_selection_highlight(*sel_cursor, selectable_lines, ly, 0.32);
                        *sel_cursor += 1;
                        self.paint_styled_line(
                            [tx, ly],
                            line,
                            *font_px,
                            *line_h,
                            tw,
                            body_color,
                            0.34,
                        );
                        ly += *line_h;
                    }
                }
                MarkdownItem::CodeBlock {
                    fence_idx,
                    lang,
                    raw_code,
                    lines,
                    header_h,
                    ..
                } => {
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

                    // Top code fence header bar: optional lang on left + Copy chip top-right.
                    let hdr_rect = [box_rect[0], box_rect[1], box_rect[2], *header_h];
                    let mut lang_max_w = code_w;
                    let copy_id = format!("{CHAT_COPY_CODE_HIT_PREFIX}{block_id}:{fence_idx}");
                    let is_copied = self.model.copied_hit == Some(copy_id.as_str());
                    let chip_w = copy_chip_width(is_copied, self.typo, t);
                    if code_w >= chip_w + 16.0 {
                        let chip_h = (*header_h - 4.0).clamp(12.0, 16.0);
                        let chip_x = box_rect[0] + box_rect[2] - CODE_PAD_X - chip_w;
                        let chip_y = hdr_rect[1] + (hdr_rect[3] - chip_h) * 0.5;
                        self.paint_copy_chip(
                            [chip_x, chip_y, chip_w, chip_h],
                            copy_id,
                            raw_code,
                            None,
                            0.28,
                        );
                        lang_max_w = (chip_x - code_x - 6.0).max(0.0);
                    }
                    if !lang.is_empty() && lang_max_w > 4.0 {
                        self.text(
                            [code_x, text_y_centered(hdr_rect, self.typo.tiny_px)],
                            lang.as_str(),
                            t.text_muted.with_alpha(0.75),
                            self.typo.tiny_px,
                            lang_max_w,
                            0.34,
                        );
                    }
                    self.flat(
                        [
                            box_rect[0] + 4.0,
                            box_rect[1] + *header_h,
                            (box_rect[2] - 8.0).max(0.0),
                            1.0,
                        ],
                        t.border_subtle.with_alpha(0.20),
                        0.0,
                        0.25,
                    );

                    let mut ly = box_rect[1] + *header_h + CODE_PAD_Y;
                    for code_line in lines {
                        self.paint_selection_highlight(*sel_cursor, selectable_lines, ly, 0.32);
                        *sel_cursor += 1;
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
                MarkdownItem::ListItem {
                    marker,
                    indent,
                    lines,
                    font_px,
                    line_h,
                    ..
                } => {
                    let indent_px = f32::from(*indent) * 12.0;
                    let marker_w = (display_width(marker) as f32 * self.typo.advance(*font_px)
                        + 8.0)
                        .clamp(16.0, 44.0);
                    let mx = tx + indent_px;
                    let body_x = mx + marker_w;
                    let body_w = (tx + tw - body_x).max(0.0);
                    self.text(
                        [
                            mx + 2.0,
                            text_y_centered([mx, cy, marker_w, *line_h], *font_px),
                        ],
                        marker.as_str(),
                        t.accent.with_alpha(0.88),
                        *font_px,
                        (marker_w - 2.0).max(4.0),
                        0.34,
                    );
                    let mut ly = cy;
                    for line in lines {
                        self.paint_selection_highlight(*sel_cursor, selectable_lines, ly, 0.32);
                        *sel_cursor += 1;
                        self.paint_styled_line(
                            [body_x, ly],
                            line,
                            *font_px,
                            *line_h,
                            body_w,
                            body_color,
                            0.34,
                        );
                        ly += *line_h;
                    }
                }
                MarkdownItem::Quote {
                    lines,
                    font_px,
                    line_h,
                    ..
                } => {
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
                        self.paint_selection_highlight(*sel_cursor, selectable_lines, ly, 0.32);
                        *sel_cursor += 1;
                        self.paint_styled_line(
                            [qx, ly],
                            line,
                            *font_px,
                            *line_h,
                            qw,
                            t.text_muted.mix_oklab(t.text_primary, 0.45),
                            0.34,
                        );
                        ly += *line_h;
                    }
                }
                MarkdownItem::Table { header, rows, .. } => {
                    let row_h = self.typo.code_line_h + 2.0;
                    let mut ly = cy + 3.0;
                    self.flat([tx, ly, tw, row_h], t.bg_bar.with_alpha(0.75), 3.0, 0.22);
                    self.paint_selection_highlight(*sel_cursor, selectable_lines, ly, 0.32);
                    *sel_cursor += 1;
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
                        self.paint_selection_highlight(*sel_cursor, selectable_lines, ly, 0.32);
                        *sel_cursor += 1;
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
        reason = "renders collapsible Thinking block with animated reveal, copy chip, and selection"
    )]
    fn paint_thinking_card(
        &mut self,
        rect: [f32; 4],
        block_id: u64,
        timestamp: &str,
        abandoned: bool,
        expanded: bool,
        reveal: f32,
        full_body_h: f32,
        anim_body_h: f32,
        line_count: usize,
        raw_text: &str,
        lines: &[String],
        first_sel_idx: usize,
        selectable_lines: &[ChatSelectableLine],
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
        let parent_hit = if self.seen_block_hits.insert(block_id) {
            self.emit_timeline_hit(hit_id, header_rect)
        } else {
            None
        };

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

        let mut rx = rect[0] + rect[2] - CARD_PAD_X;
        let lx = rect[0] + CARD_PAD_X;

        if expanded && !raw_text.is_empty() {
            let copy_id = join_prefix_u64(CHAT_COPY_BLOCK_HIT_PREFIX, block_id);
            let is_copied = self.model.copied_hit == Some(copy_id.as_str());
            let chip_w = copy_chip_width(is_copied, self.typo, t);
            let chip_h = (header_rect[3] - 10.0).clamp(14.0, 18.0);
            let chip_y = header_rect[1] + (header_rect[3] - chip_h) * 0.5;
            if rx - chip_w >= lx + 64.0 {
                self.paint_copy_chip(
                    [rx - chip_w, chip_y, chip_w, chip_h],
                    copy_id,
                    raw_text,
                    parent_hit,
                    0.30,
                );
                rx -= chip_w + 6.0;
            }
        }

        let ts = timestamp.trim();
        let ts_w = if !ts.is_empty() && rx - lx >= 120.0 {
            t.text_width(ts, self.typo.tiny_px).min((rx - lx) * 0.35)
        } else {
            0.0
        };
        if ts_w > 4.0 {
            self.text(
                [rx - ts_w, text_y_centered(header_rect, self.typo.tiny_px)],
                ts,
                t.text_muted.with_alpha(0.68),
                self.typo.tiny_px,
                ts_w + 1.0,
                0.34,
            );
            rx -= ts_w + 8.0;
        }

        let label_w = (rx - lx).max(0.0);
        self.text(
            [lx, text_y_centered(header_rect, self.typo.small_px)],
            label,
            t.text_muted,
            self.typo.small_px,
            label_w,
            0.34,
        );

        if anim_body_h <= 0.0 || sanitize_reveal(reveal) <= REVEAL_MIN_VISIBLE || lines.is_empty() {
            return;
        }
        let body_y = rect[1] + TOOL_HEADER_H;
        let paint_body = |p: &mut Self| {
            let rail_h = (full_body_h - 8.0).max(2.0);
            p.flat(
                [rect[0] + CARD_PAD_X + 2.0, body_y + 2.0, 2.0, rail_h],
                p.theme.border_subtle.with_alpha(0.55),
                1.0,
                0.26,
            );
            let tx = rect[0] + CARD_PAD_X + 10.0;
            let tw = (rect[2] - CARD_PAD_X * 2.0 - 10.0).max(0.0);
            let mut ly = body_y + 4.0;
            for (li, line) in lines.iter().enumerate() {
                p.paint_selection_highlight(first_sel_idx + li, selectable_lines, ly, 0.32);
                p.text(
                    [
                        tx,
                        text_y_centered([tx, ly, tw, p.typo.small_line_h], p.typo.small_px),
                    ],
                    line.as_str(),
                    p.theme.text_muted.with_alpha(0.86),
                    p.typo.small_px,
                    tw,
                    0.34,
                );
                ly += p.typo.small_line_h;
            }
        };

        if is_mid_reveal(reveal) {
            let body_clip = [rect[0], body_y, rect[2], anim_body_h];
            let alpha = (sanitize_reveal(reveal) * 1.15).clamp(0.0, 1.0);
            self.with_sub_clip(body_clip, alpha, paint_body);
        } else {
            paint_body(self);
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "renders collapsible categorized tool group header plus animated tool call drawer"
    )]
    fn paint_tool_group_card(
        &mut self,
        rect: [f32; 4],
        block_id: u64,
        timestamp: &str,
        category: ChatToolCategory,
        calls: &[ChatToolItem],
        expanded: bool,
        reveal: f32,
        anim_body_h: f32,
        rows: &[MeasuredToolRow],
        first_sel_idx: usize,
        selectable_lines: &[ChatSelectableLine],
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

        let header_rect = [rect[0], rect[1], rect[2], TOOL_HEADER_H.min(rect[3])];
        if self.seen_block_hits.insert(block_id) {
            self.emit_timeline_hit(block_hit, header_rect);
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

        if anim_body_h <= 0.0 || sanitize_reveal(reveal) <= REVEAL_MIN_VISIBLE || rows.is_empty() {
            return;
        }

        let body_y = rect[1] + TOOL_HEADER_H;
        let paint_body = |p: &mut Self| {
            p.paint_tool_group_body(rect, block_id, calls, rows, first_sel_idx, selectable_lines);
        };

        if is_mid_reveal(reveal) {
            let body_clip = [rect[0], body_y, rect[2], anim_body_h];
            let alpha = (sanitize_reveal(reveal) * 1.15).clamp(0.0, 1.0);
            self.with_sub_clip(body_clip, alpha, paint_body);
        } else {
            paint_body(self);
        }
    }

    fn paint_tool_group_body(
        &mut self,
        rect: [f32; 4],
        block_id: u64,
        calls: &[ChatToolItem],
        rows: &[MeasuredToolRow],
        first_sel_idx: usize,
        selectable_lines: &[ChatSelectableLine],
    ) {
        let t = self.theme;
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
        let mut sel_cursor = first_sel_idx;

        for (ri, mr) in rows.iter().enumerate() {
            let item = &calls[mr.item_idx];
            let row_rect = [row_x, cy, row_w, mr.row_h];
            let call_hit = format!("{CHAT_TOGGLE_CALL_HIT_PREFIX}{block_id}:{}", mr.item_idx);
            let row_hovered = self.is_hovered(&call_hit);
            let active_clip = self.active_clip_rect.unwrap_or(self.geom.list_rect);

            let row_sel_idx = sel_cursor;
            sel_cursor += 1;

            if intersect_rects(row_rect, active_clip).is_some() {
                let row_bg = if row_hovered {
                    t.bg_selected.with_alpha(0.55)
                } else {
                    t.bg_raised.with_alpha(0.36)
                };
                let parent_row_hit = if let Some(r) = self.flat(row_rect, row_bg, t.radius_sm, 0.24)
                {
                    self.emit_timeline_hit(call_hit, r)
                } else {
                    None
                };

                let mut ix = row_x + 6.0;
                let iright = row_x + row_w - 6.0;
                let has_drawer = item.output.as_deref().is_some_and(|s| !s.is_empty())
                    || !item.detail.trim().is_empty();
                let icon = if has_drawer {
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

                // Expanded tool call Copy chip (nested strictly inside `row_rect`!).
                if item.expanded {
                    let copy_text = format_tool_call_copy_text(item);
                    if !copy_text.is_empty() {
                        let copy_id =
                            format!("{CHAT_COPY_CALL_HIT_PREFIX}{block_id}:{}", mr.item_idx);
                        let is_copied = self.model.copied_hit == Some(copy_id.as_str());
                        let chip_w = copy_chip_width(is_copied, self.typo, t);
                        if text_right - ix >= chip_w + 48.0 {
                            let chip_rect = [text_right - chip_w, st_y, chip_w, st_h];
                            self.paint_copy_chip(
                                chip_rect,
                                copy_id,
                                &copy_text,
                                parent_row_hit,
                                0.30,
                            );
                            text_right -= chip_w + 6.0;
                        }
                    }
                }

                self.paint_selection_highlight(row_sel_idx, selectable_lines, cy, 0.32);

                let avail = (text_right - ix).max(0.0);
                if avail > 6.0 && !mr.display_target.is_empty() {
                    let adv = self.typo.advance(self.typo.small_px);
                    let target_w =
                        (display_width(&mr.display_target) as f32 * adv + 1.0).min(avail);
                    self.text(
                        [ix, text_y_centered(row_rect, self.typo.small_px)],
                        mr.display_target.as_str(),
                        t.text_primary,
                        self.typo.small_px,
                        target_w.max(8.0),
                        0.34,
                    );
                    if let Some(detail) = mr.display_detail.as_deref() {
                        let dx = ix + (display_width(&mr.display_target) + 2) as f32 * adv;
                        let dw = (text_right - dx).max(0.0);
                        if dw > 6.0 {
                            self.text(
                                [dx, text_y_centered(row_rect, self.typo.small_px)],
                                detail,
                                t.text_muted.with_alpha(0.82),
                                self.typo.small_px,
                                dw,
                                0.34,
                            );
                        }
                    }
                }
            }
            cy += mr.row_h;

            // Optional animated expanded tool output/detail preview box.
            if mr.anim_detail_h > 0.0 && !mr.output_lines.is_empty() {
                let detail_sel_start = sel_cursor;
                sel_cursor += mr.output_lines.len();
                let detail_y = cy;
                let paint_detail = |p: &mut Self| {
                    let out_rect = [
                        row_x + 4.0,
                        detail_y + 2.0,
                        (row_w - 8.0).max(4.0),
                        (mr.full_detail_h - 4.0).max(4.0),
                    ];
                    let clip_now = p.active_clip_rect.unwrap_or(p.geom.list_rect);
                    if intersect_rects(out_rect, clip_now).is_none() {
                        return;
                    }
                    p.boxed(
                        out_rect,
                        p.theme.bg_bar.with_alpha(0.92),
                        (p.theme.border_subtle.with_alpha(0.32), 1.0),
                        p.theme.radius_sm,
                        0.24,
                    );
                    let ox = out_rect[0] + CODE_PAD_X;
                    let ow = (out_rect[2] - CODE_PAD_X * 2.0).max(0.0);
                    let mut ly = out_rect[1] + CODE_PAD_Y;
                    for (oi, line) in mr.output_lines.iter().enumerate() {
                        p.paint_selection_highlight(
                            detail_sel_start + oi,
                            selectable_lines,
                            ly,
                            0.32,
                        );
                        p.text(
                            [
                                ox,
                                text_y_centered([ox, ly, ow, p.typo.code_line_h], p.typo.code_px),
                            ],
                            line.as_str(),
                            p.theme.text_muted.mix_oklab(p.theme.text_primary, 0.55),
                            p.typo.code_px,
                            ow,
                            0.34,
                        );
                        ly += p.typo.code_line_h;
                    }
                };

                if is_mid_reveal(mr.item_reveal) {
                    let detail_clip = [
                        row_x + 4.0,
                        detail_y,
                        (row_w - 8.0).max(4.0),
                        mr.anim_detail_h,
                    ];
                    let alpha = (mr.item_reveal * 1.15).clamp(0.0, 1.0);
                    self.with_sub_clip(detail_clip, alpha, paint_detail);
                } else {
                    paint_detail(self);
                }
                cy += mr.anim_detail_h;
            }

            if ri + 1 < rows.len() {
                cy += TOOL_ROW_GAP;
            }
        }
    }

    fn paint_notice(
        &mut self,
        rect: [f32; 4],
        label: &str,
        first_sel_idx: usize,
        selectable_lines: &[ChatSelectableLine],
    ) {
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
            self.paint_selection_highlight(first_sel_idx, selectable_lines, rect[1], 0.30);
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
        let clip_bounds = self.active_clip_rect.unwrap_or(self.geom.list_rect);
        if intersect_rects(line_rect, clip_bounds).is_none() {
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

        // 3. Link underlines and clickable `chat:link:<seq>:<url>` hit boxes.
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
            self.emit_timeline_hit(hit_id, [x0, line_y, clamped_w, line_h]);
        }
    }

    fn finish(self) -> (UiDrawList, Vec<ChatCopySnippet>) {
        (self.canvas.finish(), self.copy_snippets)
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
            block_tops: Vec::new(),
            selectable_lines: Vec::new(),
            copy_snippets: Vec::new(),
            composer_geom: ChatComposerGeom::default(),
        };
    }

    let typo = ChatTypo::from_model(model, theme);
    let (geom, composer) = ChatChromeGeom::compute(model, w, h, typo, theme);
    let timeline = measure_timeline(model, &geom, typo, theme);
    let viewport_height = geom.list_rect[3];
    let max_scroll = (timeline.content_height - viewport_height).max(0.0);
    let scroll = clean_non_neg(model.scroll_offset_px).min(max_scroll);

    let jump_pill = compute_jump_latest_pill(model, &geom, typo, theme);
    let jump_pill_rect = jump_pill.as_ref().map(|(r, _)| *r);
    let selection_range = model
        .selection
        .and_then(|sel| resolve_selection_range(sel, &timeline.selectable_lines));

    let mut painter = ChatPainter::new(model, geom, typo, theme, jump_pill_rect, selection_range);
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
    painter.paint_composer(geom.composer_rect, &composer);
    if let Some((pill_rect, pill_label)) = jump_pill {
        painter.paint_jump_latest_pill(pill_rect, &pill_label);
    }

    let (draw_list, copy_snippets) = painter.finish();
    AgentChatOutput {
        draw_list,
        content_height: timeline.content_height,
        viewport_height,
        list_rect: geom.list_rect,
        composer_rect: geom.composer_rect,
        search_rect: geom.search_rect,
        block_tops: timeline.block_tops,
        selectable_lines: timeline.selectable_lines,
        copy_snippets,
        composer_geom: composer.geom,
    }
}
