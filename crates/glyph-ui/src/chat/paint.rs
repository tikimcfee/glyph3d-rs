//! Calm Stage-native GPU draw-list painter for the Agent Chat view, built on [`crate::kit`].

use std::collections::HashSet;

use super::layout::{
    copy_chip_width, filter_chip_label, filter_chip_width, grid_cell_line_bounds, is_mid_reveal,
    measure_timeline, sanitize_reveal, tool_status_label, ChatChromeGeom, ChatComposerLayout,
    ChatMarkdownCache, ChatTypo, MarkdownItem, MeasuredBlockContent, MeasuredGridRow,
    MeasuredTableCol, MeasuredTableLayout, MeasuredTimeline, MeasuredToolRow, CARD_PAD_X,
    CARD_PAD_Y, CODE_PAD_X, CODE_PAD_Y, FILTER_CHIP_GAP_X, FILTER_CHIP_GAP_Y, FILTER_CHIP_H,
    FILTER_MAX_ROWS, FILTER_PAD_Y, LIST_PAD_TOP, META_GAP, META_ROW_H, REVEAL_MIN_VISIBLE,
    TABLE_CELL_PAD_Y, TABLE_PAD_X, TABLE_STACK_ROW_GAP, TOOL_HEADER_H, TOOL_ROW_GAP,
};
use super::{
    AgentChatModel, AgentChatOutput, ChatBlockKind, ChatComposerGeom, ChatCopySnippet,
    ChatPromptRole, ChatSelectableLine, ChatTextSelection, ChatToolCategory, ChatToolItem,
    ChatToolStatus, CHAT_COMPOSER_HIT_ID, CHAT_COMPOSER_RESIZE_HIT_ID, CHAT_COPY_BLOCK_HIT_PREFIX,
    CHAT_COPY_CALL_HIT_PREFIX, CHAT_COPY_CODE_HIT_PREFIX, CHAT_FILTER_HIT_PREFIX,
    CHAT_JUMP_LATEST_HIT_ID, CHAT_JUMP_TERMINAL_HIT_ID, CHAT_LINK_HIT_PREFIX,
    CHAT_LOAD_OLDER_HIT_ID, CHAT_RETRY_HIT_ID, CHAT_SCROLLBAR_HIT_ID, CHAT_SEARCH_CLEAR_HIT_ID,
    CHAT_SEARCH_HIT_ID, CHAT_SEND_HIT_ID, CHAT_TOGGLE_BLOCK_HIT_PREFIX,
    CHAT_TOGGLE_CALL_HIT_PREFIX,
};
use crate::display_width::display_width;
use crate::draw::{
    clean_color, clip_to_bounds, intersect_rects, join_prefix_str, join_prefix_u64,
    text_y_centered, UiDrawList, UiHitBox,
};
use crate::kit::style::{
    badge_style, button_style, chip_style_tinted, composite_over, ensure_contrast, pill_width,
    ButtonTone, SemanticColors, WCAG_AA_TEXT_RATIO,
};
use crate::kit::{z, Canvas, RowCursor, WrapRow};
use crate::layout::clean_non_neg;
use crate::markdown::{StyledLine, StyledRunKind, WrappedLinkSpan};
use crate::multiline_input::caret_visual_pos_for_lines;
use crate::scroll::{ScrollbarGeom, ScrollbarMetrics, SCROLLBAR_GUTTER_PX};
use crate::text_input::{char_to_byte_idx, TextInputState};
use crate::text_measure::{FontWeight, TextStyle};
use crate::theme::{Color, ThemeTokens};

const PEER_TEAL_RAW: Color = Color::rgba(0.14, 0.72, 0.70, 1.0);
const SYSTEM_SLATE_RAW: Color = Color::rgba(0.46, 0.58, 0.78, 1.0);

/// Semantic Z depth for timeline text selection highlights (directly behind text at `z::CONTENT`).
pub(super) const Z_SELECTION_HIGHLIGHT: f32 = z::CONTENT - 0.01;
/// Semantic Z depth for the multiline composer text caret.
pub(super) const Z_COMPOSER_CARET: f32 = z::CONTENT + 0.04;
/// Semantic Z depth for floating timeline overlays (`↓ Jump to latest` pill).
const Z_FLOATING_PILL: f32 = z::FLOATING + 0.20;

/// Contrast-calibrated palette derived once per frame from [`ThemeTokens`] via [`SemanticColors`].
#[derive(Clone, Copy)]
struct ChatPalette {
    sem: SemanticColors,
    peer: Color,
    code_ink: Color,
    dark_theme: bool,
}

impl ChatPalette {
    fn from_theme(theme: &ThemeTokens) -> Self {
        let sem = SemanticColors::from_theme(theme);
        let dark_theme = theme.bg_panel.relative_luminance() < 0.25;
        let peer = badge_style(PEER_TEAL_RAW, theme).text;
        let code_bg = composite_over(theme.bg_bar.with_alpha(0.85), theme.bg_raised);
        let code_ink = ensure_contrast(
            theme.accent.mix_oklab(theme.text_primary, 0.45),
            code_bg,
            WCAG_AA_TEXT_RATIO,
        );
        Self {
            sem,
            peer,
            code_ink,
            dark_theme,
        }
    }

    fn category_accent(self, cat: ChatToolCategory, theme: &ThemeTokens) -> Color {
        match cat {
            ChatToolCategory::Read => Color::rgba(0.32, 0.64, 0.94, 1.0),
            ChatToolCategory::Edit => Color::rgba(0.62, 0.48, 0.94, 1.0),
            ChatToolCategory::Write => Color::rgba(0.78, 0.44, 0.86, 1.0),
            ChatToolCategory::Command => self.sem.warning,
            ChatToolCategory::Search => self.peer,
            ChatToolCategory::Agent => theme.accent,
            ChatToolCategory::Web => self.sem.success,
            ChatToolCategory::Other => theme.text_muted,
        }
    }

    fn tool_status_style(
        self,
        status: ChatToolStatus,
        theme: &ThemeTokens,
    ) -> (&'static str, Color) {
        let label = tool_status_label(status);
        let color = match status {
            ChatToolStatus::Running => self.sem.warning,
            ChatToolStatus::Ok => self.sem.success,
            ChatToolStatus::Error => self.sem.danger,
            ChatToolStatus::Abandoned => theme.text_muted,
        };
        (label, color)
    }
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
    let pill_w = pill_width(
        theme,
        &label,
        typo.tiny_px,
        22.0,
        72.0_f32.min(max_pill_w),
        max_pill_w,
    );
    let pill_x = vp[0] + vp[2] - right_gutter - 12.0 - pill_w;
    let pill_y = vp[1] + vp[3] - 12.0 - pill_h;
    if pill_x < vp[0] + 2.0 || pill_y < vp[1] + 2.0 {
        return None;
    }
    Some(([pill_x, pill_y, pill_w, pill_h], label))
}

/// Per-frame chat painter context kept separate from [`Canvas`] so nested `Canvas::with_clip` /
/// `Canvas::with_alpha_scale` closures compose cleanly with zero `unsafe`.
struct ChatPainter<'a> {
    theme: &'a ThemeTokens,
    model: &'a AgentChatModel<'a>,
    geom: ChatChromeGeom,
    typo: ChatTypo,
    palette: ChatPalette,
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
        Self {
            theme,
            model,
            geom,
            typo,
            palette: ChatPalette::from_theme(theme),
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

    /// Clip and alpha-fade an animated collapsible drawer while leaving clip headroom below
    /// `MAX_PLUGIN_CLIPS` for outer timeline + composer clips.
    fn with_reveal_drawer(
        &mut self,
        canvas: &mut Canvas<'_>,
        sub_rect: [f32; 4],
        alpha_scale: f32,
        f: impl FnOnce(&mut Self, &mut Canvas<'_>),
    ) {
        if canvas.dl.clips.len() >= 56 {
            canvas.with_alpha_scale(alpha_scale, |c| f(self, c));
            return;
        }
        let Some(parent_clip) = canvas.active_clip_rect() else {
            return;
        };
        let Some(inter) =
            intersect_rects(sub_rect, parent_clip).and_then(|r| clip_to_bounds(r, self.bounds()))
        else {
            return;
        };
        let _ = canvas.with_clip(inter, 12, 16, |c| {
            c.with_alpha_scale(alpha_scale, |c| f(self, c));
        });
    }

    /// Emit a timeline hit box clipped to the active clip region, bounded to surface bounds, and
    /// trimmed away from any floating `jump_pill_rect` occluder.
    fn emit_timeline_hit(
        &self,
        canvas: &mut Canvas<'_>,
        id: impl Into<String>,
        rect: [f32; 4],
    ) -> Option<[f32; 4]> {
        let clipped = if let Some(clip) = canvas.active_clip_rect() {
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
        canvas.dl.hit_boxes.push(UiHitBox {
            id: id.into(),
            rect: final_rect,
        });
        Some(final_rect)
    }

    /// Paint a translucent selection highlight rect behind text when `sel_idx` lies inside
    /// `self.selection_range`.
    fn paint_selection_highlight(
        &self,
        canvas: &mut Canvas<'_>,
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
            let _ = canvas.flat([x0, screen_y, w, line.height], sel_fill, 2.0, z);
        }
    }

    /// Paint a subtle `Copy` / `Copied ✓` chip and emit its hit box + copy snippet when unoccluded.
    fn paint_copy_chip(
        &mut self,
        canvas: &mut Canvas<'_>,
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
        let hovered = canvas.is_hovered(&hit_id);
        let label = if is_copied { "Copied ✓" } else { "Copy" };
        let style = if is_copied {
            badge_style(self.palette.sem.success, t)
        } else {
            button_style(ButtonTone::Subtle, hovered, false, t)
        };
        let Some(r) = canvas.boxed(
            chip_rect,
            style.fill,
            style.border,
            style.border_width,
            t.radius_sm,
            z,
        ) else {
            return;
        };
        canvas.text_centered(r, label, style.text, self.typo.tiny_px, 4.0, z + 0.02);

        let clipped = if let Some(clip) = canvas.active_clip_rect() {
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
        if let Some(occ) = self.jump_pill_rect {
            if let Some(inter) = intersect_rects(bounded, occ) {
                if inter[2] * inter[3] > 0.5 {
                    return;
                }
            }
        }
        if let Some(parent) = parent_emitted_rect {
            if !rect_contains(parent, bounded, 0.5) {
                return;
            }
        }
        if !self.seen_copy_hits.insert(hit_id.clone()) {
            return;
        }
        canvas.dl.hit_boxes.push(UiHitBox {
            id: hit_id.clone(),
            rect: bounded,
        });
        self.copy_snippets.push(ChatCopySnippet {
            hit_id,
            text: copy_text.to_owned(),
        });
    }

    fn paint_header(&self, canvas: &mut Canvas<'_>, rect: [f32; 4]) {
        let t = self.theme;
        let _ = canvas.flat(rect, t.bg_raised.with_alpha(0.84), 0.0, z::CARD_HEADER);
        let _ = canvas.flat(
            [rect[0], rect[1] + rect[3] - 1.0, rect[2], 1.0],
            t.border_subtle.with_alpha(0.35),
            0.0,
            z::CARD_HEADER + 0.01,
        );

        let pad_x = 10.0_f32.min(rect[2] * 0.06);
        let gap = 6.0;
        let pill_h = (rect[3] - 12.0).clamp(14.0, 22.0);
        let mut row = RowCursor::new(rect, pad_x);
        let min_title_room = 48.0;

        // Right-aligned search chip (`CHAT_SEARCH_HIT_ID` emitted only while search bar is closed
        // so the ID is never duplicated across header + search bar).
        if row.remaining_width() >= min_title_room + 34.0 {
            let search_label = if rect[2] >= 420.0 { "Find" } else { "/" };
            let sw = pill_width(t, search_label, self.typo.tiny_px, 14.0, 24.0, 56.0);
            if row.remaining_width() >= min_title_room + sw {
                if let Some(srect) = row.take_right(sw, pill_h, gap) {
                    let hovered = !self.model.search_open && canvas.is_hovered(CHAT_SEARCH_HIT_ID);
                    let style = chip_style_tinted(t, t.accent, self.model.search_open, hovered);
                    let hit = (!self.model.search_open).then_some(CHAT_SEARCH_HIT_ID);
                    let _ = canvas.pill(
                        srect,
                        hit,
                        search_label,
                        self.typo.tiny_px,
                        style,
                        z::CONTROL,
                    );
                }
            }
        }

        // Manual stream `Retry` chip (`CHAT_RETRY_HIT_ID`) when stream is in terminal error state.
        if self.model.retry_available && row.remaining_width() >= min_title_room + 44.0 {
            let rw = pill_width(t, "Retry", self.typo.tiny_px, 14.0, 40.0, 68.0);
            if row.remaining_width() >= min_title_room + rw {
                if let Some(rrect) = row.take_right(rw, pill_h, gap) {
                    let hovered = canvas.is_hovered(CHAT_RETRY_HIT_ID);
                    let style = button_style(
                        ButtonTone::Tinted(self.palette.sem.warning),
                        hovered,
                        false,
                        t,
                    );
                    let _ = canvas.pill(
                        rrect,
                        Some(CHAT_RETRY_HIT_ID),
                        "Retry",
                        self.typo.tiny_px,
                        style,
                        z::CONTROL,
                    );
                }
            }
        }

        // Connection badge (`LIVE` / `SYNC` / `OFFLINE` / `ERR`).
        let conn = self.model.connection_label.trim();
        if !conn.is_empty() && row.remaining_width() >= min_title_room + 44.0 {
            let cw = pill_width(t, conn, self.typo.tiny_px, 12.0, 32.0, 74.0);
            if row.remaining_width() >= min_title_room + cw {
                if let Some(crect) = row.take_right(cw, pill_h, gap) {
                    let upper = conn.to_ascii_uppercase();
                    let tone = if upper.contains("LIVE") {
                        self.palette.sem.success
                    } else if upper.contains("SYNC") {
                        self.palette.sem.info
                    } else if upper.contains("ERR") || upper.contains("FAIL") {
                        self.palette.sem.danger
                    } else {
                        t.text_muted
                    };
                    let style = badge_style(tone, t);
                    let _ = canvas.pill(crect, None, conn, self.typo.tiny_px, style, z::CONTROL);
                }
            }
        }

        // Live status pill (`status_label` + `status_color`).
        let status = self.model.status_label.trim();
        if !status.is_empty() && row.remaining_width() >= min_title_room + 44.0 {
            let sw = pill_width(t, status, self.typo.tiny_px, 12.0, 32.0, 90.0);
            if row.remaining_width() >= min_title_room + sw {
                if let Some(srect) = row.take_right(sw, pill_h, gap) {
                    let sc = Color(clean_color(self.model.status_color));
                    let style = badge_style(sc, t);
                    let _ = canvas.pill(srect, None, status, self.typo.tiny_px, style, z::CONTROL);
                }
            }
        }

        // Left side: status dot + agent name (+ @host) + subtle harness tag.
        let dot_sz = 6.0_f32.min(rect[3] - 8.0);
        if dot_sz >= 3.0 {
            if let Some(dot_rect) = row.take_left(dot_sz, dot_sz, 7.0) {
                let sc = Color(clean_color(self.model.status_color));
                let _ = canvas.flat(dot_rect, sc.with_alpha(0.95), dot_sz * 0.5, z::CONTENT);
            }
        }

        let harness = self.model.harness.trim();
        let harness_w = if !harness.is_empty() && row.remaining_width() >= 130.0 {
            pill_width(t, harness, self.typo.tiny_px, 10.0, 28.0, 66.0)
        } else {
            0.0
        };
        let title_avail = (row.remaining_width()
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
            let tx = row.left_x();
            let title_style = TextStyle::monospace(self.typo.body_px).with_weight(FontWeight::Bold);
            canvas.text_styled(
                [tx, text_y_centered(rect, self.typo.body_px)],
                &fitted,
                t.text_primary,
                Some(title_style),
                title_avail,
                false,
                None,
                z::CONTENT,
            );
            let _ = row.take_left(used_title_w, pill_h, gap);
        }

        if harness_w > 0.0 {
            if let Some(hrect) = row.take_left(harness_w, pill_h, 0.0) {
                let style = button_style(ButtonTone::Subtle, false, false, t);
                let _ = canvas.pill(hrect, None, harness, self.typo.tiny_px, style, z::CONTROL);
            }
        }
    }

    fn paint_filters(&self, canvas: &mut Canvas<'_>, rect: [f32; 4]) {
        let t = self.theme;
        let _ = canvas.flat(rect, t.bg_panel.with_alpha(0.95), 0.0, z::CARD_HEADER);
        let _ = canvas.flat(
            [rect[0], rect[1] + rect[3] - 1.0, rect[2], 1.0],
            t.border_subtle.with_alpha(0.24),
            0.0,
            z::CARD_HEADER + 0.01,
        );

        let pad_x = 10.0_f32.min(rect[2] * 0.06);
        let pad_y = FILTER_PAD_Y.min((rect[3] - 14.0).max(0.0) * 0.5);
        let inner = [
            rect[0] + pad_x,
            rect[1] + pad_y,
            (rect[2] - pad_x * 2.0).max(0.0),
            (rect[3] - pad_y * 2.0).max(0.0),
        ];
        if inner[2] <= 4.0 || inner[3] <= 4.0 {
            return;
        }
        let chip_h = FILTER_CHIP_H.min(inner[3]).max(14.0);
        let max_rows = ((((inner[3] + FILTER_CHIP_GAP_Y) / (chip_h + FILTER_CHIP_GAP_Y)).floor())
            as usize)
            .clamp(1, FILTER_MAX_ROWS);

        let mut seen_ids: HashSet<&str> = HashSet::with_capacity(self.model.filters.len());
        let mut items: Vec<(&str, String, f32, bool)> =
            Vec::with_capacity(self.model.filters.len());
        for chip in self.model.filters {
            let id_trim = chip.id.trim();
            if id_trim.is_empty() || !seen_ids.insert(id_trim) {
                continue;
            }
            let label = filter_chip_label(chip);
            if label.is_empty() {
                continue;
            }
            let chip_w = filter_chip_width(&label, self.typo, t);
            items.push((id_trim, label, chip_w, chip.active));
        }

        let mut flow = WrapRow::new(inner, chip_h, FILTER_CHIP_GAP_X, FILTER_CHIP_GAP_Y)
            .with_max_rows(Some(max_rows));
        let mut placed: Vec<(usize, [f32; 4])> = Vec::with_capacity(items.len());
        for (idx, (_, _, chip_w, _)) in items.iter().enumerate() {
            let Some(slot) = flow.next(*chip_w) else {
                break;
            };
            placed.push((idx, slot));
        }

        // If any chips did not fit within `max_rows` (e.g. ultra-narrow/short panes), reserve an
        // explicit `"+N"` overflow indicator pill so disabled filters are never dropped silently.
        let mut overflow_badge: Option<(String, [f32; 4])> = None;
        if placed.len() < items.len() {
            let mut hidden = items.len() - placed.len();
            let mut badge_label = format!("+{hidden}");
            let mut badge_w = pill_width(t, &badge_label, self.typo.tiny_px, 12.0, 26.0, 56.0);
            let mut badge_slot = placed.last().and_then(|&(_, last_slot)| {
                let bx = last_slot[0] + last_slot[2] + FILTER_CHIP_GAP_X;
                let rem = (inner[0] + inner[2] - bx).max(0.0);
                (rem >= badge_w).then_some([bx, last_slot[1], badge_w, last_slot[3]])
            });
            while badge_slot.is_none() && !placed.is_empty() {
                let (_, last_slot) = placed.pop().expect("non-empty");
                hidden = items.len() - placed.len();
                badge_label = format!("+{hidden}");
                badge_w = pill_width(t, &badge_label, self.typo.tiny_px, 12.0, 26.0, 56.0);
                let avail_here = (inner[0] + inner[2] - last_slot[0]).max(0.0);
                if avail_here >= badge_w {
                    badge_slot = Some([last_slot[0], last_slot[1], badge_w, last_slot[3]]);
                }
            }
            if badge_slot.is_none() && inner[2] >= badge_w {
                badge_slot = Some([inner[0], inner[1], badge_w, chip_h]);
            }
            if let Some(slot) = badge_slot {
                overflow_badge = Some((badge_label, slot));
            }
        }

        for (idx, slot) in placed {
            let (id_trim, ref label, _, active) = items[idx];
            let hit_id = join_prefix_str(CHAT_FILTER_HIT_PREFIX, id_trim);
            let hovered = canvas.is_hovered(&hit_id);
            let tone = match id_trim {
                "fleet" => PEER_TEAL_RAW,
                "sys" => SYSTEM_SLATE_RAW,
                "think" => t.text_muted,
                "command" => self.palette.sem.warning,
                "read" => self.palette.category_accent(ChatToolCategory::Read, t),
                "edit" => self.palette.category_accent(ChatToolCategory::Edit, t),
                "write" => self.palette.category_accent(ChatToolCategory::Write, t),
                "search" => self.palette.category_accent(ChatToolCategory::Search, t),
                "web" => self.palette.category_accent(ChatToolCategory::Web, t),
                _ => t.accent,
            };
            let style = chip_style_tinted(t, tone, active, hovered);
            let _ = canvas.pill(
                slot,
                Some(&hit_id),
                label,
                self.typo.tiny_px,
                style,
                z::CONTROL,
            );
        }
        if let Some((label, slot)) = overflow_badge {
            let style = badge_style(t.text_muted, t);
            let _ = canvas.pill(slot, None, &label, self.typo.tiny_px, style, z::CONTROL);
        }
    }

    fn paint_search_bar(&self, canvas: &mut Canvas<'_>, rect: [f32; 4]) {
        let t = self.theme;
        let _ = canvas.flat(rect, t.bg_raised.with_alpha(0.55), 0.0, z::CARD_HEADER);
        let _ = canvas.flat(
            [rect[0], rect[1] + rect[3] - 1.0, rect[2], 1.0],
            t.border_subtle.with_alpha(0.28),
            0.0,
            z::CARD_HEADER + 0.01,
        );

        let pad_x = 10.0_f32.min(rect[2] * 0.06);
        let pad_y = 4.0_f32.min(rect[3] * 0.15);
        let inner_h = (rect[3] - pad_y * 2.0).max(12.0);
        let gap = 6.0;
        let mut row = RowCursor::new(rect, pad_x);

        let clear_w = inner_h.clamp(18.0, 24.0);
        if let Some(clear_rect) = row.take_right(clear_w, inner_h, gap) {
            let hovered = canvas.is_hovered(CHAT_SEARCH_CLEAR_HIT_ID);
            let style = button_style(ButtonTone::Subtle, hovered, false, t);
            let _ = canvas.pill(
                clear_rect,
                Some(CHAT_SEARCH_CLEAR_HIT_ID),
                "×",
                self.typo.small_px,
                style,
                z::CONTROL,
            );
        }

        if !self.model.search_query.is_empty() && row.remaining_width() >= 120.0 {
            let badge = if self.model.search_matches == 1 {
                "1 match".to_owned()
            } else {
                format!("{} matches", self.model.search_matches)
            };
            let bw = (t.text_width(&badge, self.typo.tiny_px) + 10.0).min(92.0);
            if row.remaining_width() >= bw + 40.0 {
                if let Some(brect) = row.take_right(bw, inner_h, gap) {
                    canvas.text_centered(
                        brect,
                        &badge,
                        t.text_muted,
                        self.typo.tiny_px,
                        2.0,
                        z::CONTENT,
                    );
                }
            }
        }

        if row.remaining_width() >= 24.0 {
            if let Some(input_rect) = row.take_remaining(inner_h) {
                let mut state = TextInputState::with_text(self.model.search_query);
                state.set_cursor_chars(self.model.search_cursor);
                let _ = canvas.text_input(
                    input_rect,
                    CHAT_SEARCH_HIT_ID,
                    &state,
                    "Search transcript…",
                    true,
                );
            }
        }
    }

    fn paint_waiting_banner(&self, canvas: &mut Canvas<'_>, rect: [f32; 4]) {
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
        let hovered = canvas.is_hovered(CHAT_JUMP_TERMINAL_HIT_ID);
        let style = button_style(
            ButtonTone::Tinted(self.palette.sem.warning),
            hovered,
            false,
            t,
        );
        let Some(r) = canvas.boxed(
            bar_rect,
            style.fill,
            style.border,
            style.border_width,
            t.radius_sm,
            z::CONTROL,
        ) else {
            return;
        };
        canvas.hit(CHAT_JUMP_TERMINAL_HIT_ID, r);

        let _ = canvas.flat(
            [r[0] + 1.0, r[1] + 2.0, 2.5, (r[3] - 4.0).max(2.0)],
            self.palette.sem.warning,
            1.0,
            z::CONTROL + 0.02,
        );

        let mut row = RowCursor::new(r, 8.0);
        if r[2] >= 36.0 {
            if let Some(ar) = row.take_right(16.0, r[3], 4.0) {
                canvas.text_centered(ar, "→", style.text, self.typo.small_px, 2.0, z::CONTENT);
            }
        }
        let text_w = row.remaining_width();
        if text_w > 6.0 {
            let label = join_prefix_str("● ", hint);
            canvas.text(
                [row.left_x() + 2.0, text_y_centered(r, self.typo.small_px)],
                &label,
                style.text,
                self.typo.small_px,
                (text_w - 2.0).max(0.0),
                z::CONTENT,
            );
        }
    }

    fn paint_composer(
        &self,
        canvas: &mut Canvas<'_>,
        rect: [f32; 4],
        composer: &ChatComposerLayout,
    ) {
        if rect[3] <= 0.0 || rect[2] <= 0.0 {
            return;
        }
        let t = self.theme;
        let _ = canvas.flat(rect, t.bg_raised.with_alpha(0.76), 0.0, z::CARD_HEADER);
        let _ = canvas.flat(
            [rect[0], rect[1], rect[2], 1.0],
            t.border_subtle.with_alpha(0.35),
            0.0,
            z::CARD_HEADER + 0.01,
        );

        // Top 6px resize grip hit box + centered pill handle.
        if let Some(rr) = composer.resize_rect {
            let grip_hovered = canvas.is_hovered(CHAT_COMPOSER_RESIZE_HIT_ID);
            let pill_w = 32.0_f32.min((rr[2] - 8.0).max(0.0));
            if pill_w >= 8.0 {
                let pill_x = rr[0] + (rr[2] - pill_w) * 0.5;
                let pill_y = rr[1] + 2.0;
                let pill_color = if grip_hovered {
                    t.accent.with_alpha(0.85)
                } else {
                    t.border_subtle.with_alpha(0.55)
                };
                let _ = canvas.flat([pill_x, pill_y, pill_w, 2.5], pill_color, 1.25, z::CONTROL);
            }
            canvas.hit(CHAT_COMPOSER_RESIZE_HIT_ID, rr);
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
                    t.bg_bar.with_alpha(0.76),
                    t.border_subtle.with_alpha(0.48),
                    1.0,
                )
            };
            if let Some(ir) = canvas.boxed(g.input_rect, fill, border, bw, t.radius_sm, z::CONTROL)
            {
                canvas.hit(CHAT_COMPOSER_HIT_ID, ir);
            }

            let max_cscroll = (g.content_height - g.viewport_height).max(0.0);
            let cscroll = clean_non_neg(self.model.composer_scroll_px).min(max_cscroll);

            if g.text_rect[2] >= g.char_advance && g.text_rect[3] >= 4.0 {
                let model = self.model;
                let wrapped = &composer.wrapped;
                let _ = canvas.with_clip(g.text_rect, 8, wrapped.len().min(16) + 2, |c| {
                    if model.composer_text.is_empty() {
                        let placeholder = if model.composer_placeholder.trim().is_empty() {
                            "Message agent…"
                        } else {
                            model.composer_placeholder
                        };
                        let ph_x = if model.composer_focused {
                            g.text_rect[0] + 4.0
                        } else {
                            g.text_rect[0]
                        };
                        let ph_w = (g.text_rect[0] + g.text_rect[2] - ph_x).max(0.0);
                        let line_box = [g.text_rect[0], g.text_rect[1], g.text_rect[2], g.line_h];
                        c.text(
                            [ph_x, text_y_centered(line_box, g.font_px)],
                            placeholder,
                            t.text_muted.with_alpha(0.50),
                            g.font_px,
                            ph_w,
                            z::CONTENT,
                        );
                        if model.composer_focused {
                            let caret_h = (g.font_px + 2.0).min(g.line_h.max(6.0));
                            let caret_y = g.text_rect[1] + (g.line_h - caret_h).max(0.0) * 0.5;
                            let _ = c.flat(
                                [g.text_rect[0], caret_y, 1.5, caret_h],
                                t.accent,
                                0.5,
                                Z_COMPOSER_CARET,
                            );
                        }
                        return;
                    }

                    let total_chars = model.composer_text.chars().count();
                    let sel = model.composer_selection.and_then(|(lo, hi)| {
                        let lo = lo.min(total_chars);
                        let hi = hi.min(total_chars);
                        (lo < hi).then_some((lo, hi))
                    });
                    let ac = t.accent.0;
                    let sel_fill = Color::rgba(ac[0], ac[1], ac[2], 0.30);

                    for (li, wline) in wrapped.iter().enumerate() {
                        let ly = g.text_rect[1] + li as f32 * g.line_h - cscroll;
                        if ly + g.line_h <= g.text_rect[1] - 1.0
                            || ly >= g.text_rect[1] + g.text_rect[3] + 1.0
                        {
                            continue;
                        }
                        let line_text = wline.slice(model.composer_text);

                        if let Some((lo, hi)) = sel {
                            if lo < wline.end_char && hi > wline.start_char {
                                let ov_s = lo.max(wline.start_char) - wline.start_char;
                                let ov_e = hi.min(wline.end_char) - wline.start_char;
                                let col_s =
                                    display_width(&line_text[..char_to_byte_idx(line_text, ov_s)]);
                                let col_e =
                                    display_width(&line_text[..char_to_byte_idx(line_text, ov_e)]);
                                let sx = g.text_rect[0] + col_s as f32 * g.char_advance;
                                let sw = ((col_e.saturating_sub(col_s)) as f32 * g.char_advance)
                                    .min((g.text_rect[0] + g.text_rect[2] - sx).max(0.0));
                                if sw > 0.5 {
                                    let _ = c.flat(
                                        [sx, ly, sw, g.line_h],
                                        sel_fill,
                                        2.0,
                                        Z_SELECTION_HIGHLIGHT,
                                    );
                                }
                            } else if wline.start_char == wline.end_char
                                && lo <= wline.start_char
                                && hi > wline.end_char
                            {
                                let sw = g.char_advance.min(g.text_rect[2]);
                                if sw > 0.5 {
                                    let _ = c.flat(
                                        [g.text_rect[0], ly, sw, g.line_h],
                                        sel_fill,
                                        2.0,
                                        Z_SELECTION_HIGHLIGHT,
                                    );
                                }
                            }
                        }

                        if !line_text.is_empty() {
                            let line_box = [g.text_rect[0], ly, g.text_rect[2], g.line_h];
                            c.text(
                                [g.text_rect[0], text_y_centered(line_box, g.font_px)],
                                line_text,
                                t.text_primary,
                                g.font_px,
                                g.text_rect[2],
                                z::CONTENT,
                            );
                        }
                    }

                    if model.composer_focused {
                        let caret_chars = model.composer_cursor.min(total_chars);
                        let (caret_line, caret_col) = caret_visual_pos_for_lines(
                            model.composer_text,
                            wrapped,
                            caret_chars,
                            model.composer_wrap_end_affinity,
                        );
                        let caret_line_y = g.text_rect[1] + caret_line as f32 * g.line_h - cscroll;
                        let caret_h = (g.font_px + 2.0).min(g.line_h.max(6.0));
                        let caret_y = caret_line_y + (g.line_h - caret_h).max(0.0) * 0.5;
                        let caret_x = (g.text_rect[0] + caret_col as f32 * g.char_advance)
                            .min((g.text_rect[0] + g.text_rect[2] - 1.5).max(g.text_rect[0]));
                        let _ = c.flat(
                            [caret_x, caret_y, 1.5, caret_h],
                            t.accent,
                            0.5,
                            Z_COMPOSER_CARET,
                        );
                    }
                });
            }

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
                    let _ = canvas.flat(
                        [thumb_x, sg.thumb_y, thumb_w, sg.thumb_h],
                        t.text_muted.with_alpha(0.45),
                        thumb_w * 0.5,
                        z::CONTENT + 0.02,
                    );
                }
            }
        }

        let sr = composer.send_rect;
        if sr[2] >= 14.0 && sr[3] >= 12.0 {
            let can_send = !self.model.composer_text.trim().is_empty();
            let hovered = canvas.is_hovered(CHAT_SEND_HIT_ID);
            let tone = if can_send {
                ButtonTone::Tinted(t.accent)
            } else {
                ButtonTone::Subtle
            };
            let style = button_style(tone, hovered, false, t);
            let _ = canvas.pill(
                sr,
                Some(CHAT_SEND_HIT_ID),
                composer.send_label,
                self.typo.small_px,
                style,
                z::CONTROL,
            );
        }

        if let (Some(err_text), Some(er)) = (err, composer.err_rect) {
            canvas.text(
                [er[0], er[1]],
                err_text,
                self.palette.sem.danger,
                self.typo.tiny_px,
                er[2],
                z::CONTENT,
            );
        }
    }

    fn paint_timeline(&mut self, canvas: &mut Canvas<'_>, tl: &MeasuredTimeline, scroll: f32) {
        let vp = self.geom.list_rect;
        if vp[2] <= 0.0 || vp[3] <= 0.0 {
            return;
        }
        let est_visible = tl
            .blocks
            .iter()
            .filter(|b| b.y1 > scroll - 2.0 && b.y0 < scroll + vp[3] + 2.0)
            .count();

        let _ = canvas.with_clip(vp, est_visible * 8 + 8, est_visible * 10 + 8, |c| {
            self.paint_timeline_clipped(c, tl, vp, scroll);
        });

        if self.geom.has_scrollbar_gutter && tl.content_height > vp[3] + 0.5 {
            canvas.paint_scrollbar(vp, tl.content_height, scroll, z::SCROLLBAR);
            let sb_rect = [
                vp[0] + vp[2] - SCROLLBAR_GUTTER_PX,
                vp[1],
                SCROLLBAR_GUTTER_PX,
                vp[3],
            ];
            canvas.hit(CHAT_SCROLLBAR_HIT_ID, sb_rect);
        }
    }

    fn paint_timeline_clipped(
        &mut self,
        canvas: &mut Canvas<'_>,
        tl: &MeasuredTimeline,
        vp: [f32; 4],
        scroll: f32,
    ) {
        if let Some((ly0, ly1)) = tl.load_older_span {
            if ly1 > scroll - 2.0 && ly0 < scroll + vp[3] + 2.0 {
                let sy = vp[1] + ly0 - scroll;
                let sh = ly1 - ly0;
                let label = if self.model.loading_older {
                    "Loading older history…"
                } else {
                    "Load older history"
                };
                let pill_w = pill_width(
                    self.theme,
                    label,
                    self.typo.tiny_px,
                    22.0,
                    80.0_f32.min(self.geom.card_w),
                    self.geom.card_w.max(1.0),
                );
                let pill_x = self.geom.card_x + ((self.geom.card_w - pill_w) * 0.5).max(0.0);
                let hovered = canvas.is_hovered(CHAT_LOAD_OLDER_HIT_ID);
                let style = button_style(ButtonTone::Subtle, hovered, false, self.theme);
                if let Some(r) = canvas.boxed(
                    [pill_x, sy, pill_w, sh],
                    style.fill,
                    style.border,
                    style.border_width,
                    self.theme.radius_sm,
                    z::CONTROL,
                ) {
                    canvas.text_centered(r, label, style.text, self.typo.tiny_px, 8.0, z::CONTENT);
                    self.emit_timeline_hit(canvas, CHAT_LOAD_OLDER_HIT_ID, r);
                }
            }
        }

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
            canvas.text_centered(
                er,
                empty_msg,
                self.theme.text_muted,
                self.typo.small_px,
                8.0,
                z::CONTENT,
            );
        }

        let first = tl.blocks.partition_point(|b| b.y1 <= scroll - 2.0);
        let max_y = scroll + vp[3] + 2.0;
        let end = first + tl.blocks[first..].partition_point(|b| b.y0 < max_y);
        for mb in &tl.blocks[first..end] {
            let block = &self.model.blocks[mb.block_idx];
            let card_y = vp[1] + mb.y0 - scroll;
            let card_h = mb.y1 - mb.y0;
            let card_rect = [self.geom.card_x, card_y, self.geom.card_w, card_h];
            self.paint_block(
                canvas,
                card_rect,
                block,
                &mb.content,
                mb.first_sel_idx,
                &tl.selectable_lines,
            );
        }
    }

    fn paint_jump_latest_pill(&self, canvas: &mut Canvas<'_>, pill_rect: [f32; 4], label: &str) {
        let t = self.theme;
        let hovered = canvas.is_hovered(CHAT_JUMP_LATEST_HIT_ID);
        let has_unread = self.model.unread_below > 0;
        let style = if has_unread {
            button_style(ButtonTone::Solid(t.accent), hovered, false, t)
        } else {
            button_style(ButtonTone::Subtle, hovered, false, t)
        };
        let radius = pill_rect[3] * 0.5;
        let Some(r) = clip_to_bounds(pill_rect, self.bounds()) else {
            return;
        };
        canvas.shadow(
            [r[0], r[1] + 3.0, r[2], r[3]],
            Color::rgba(0.0, 0.0, 0.0, 0.42),
            radius,
            12.0,
            Z_FLOATING_PILL - 0.04,
        );
        let _ = canvas.pill_radius(
            r,
            Some(CHAT_JUMP_LATEST_HIT_ID),
            label,
            self.typo.tiny_px,
            style,
            radius,
            Z_FLOATING_PILL,
        );
    }

    fn paint_block(
        &mut self,
        canvas: &mut Canvas<'_>,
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
                    canvas,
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
                let (is_task, badge_override) = match role {
                    ChatPromptRole::TaskNotification { .. } => (true, None),
                    ChatPromptRole::System { badge, .. } => (false, badge.as_deref()),
                    _ => (false, None),
                };
                self.paint_collapsible_user_card(
                    canvas,
                    card_rect,
                    block.id,
                    &block.timestamp,
                    block.abandoned,
                    is_task,
                    badge_override,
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
                    canvas,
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
                    canvas,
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
            (ChatBlockKind::Thinking { .. }, MeasuredBlockContent::RedactedThinking { label }) => {
                self.paint_notice(canvas, card_rect, label, first_sel_idx, selectable_lines);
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
                    canvas,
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
                self.paint_notice(canvas, card_rect, label, first_sel_idx, selectable_lines);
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
        canvas: &mut Canvas<'_>,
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
        let meta_rect = [x, y, w, META_ROW_H];
        let mut row = RowCursor::new(meta_rect, 0.0);

        if let Some((block_id, raw_text)) = copy_block {
            if !raw_text.is_empty() {
                let hit_id = join_prefix_u64(CHAT_COPY_BLOCK_HIT_PREFIX, block_id);
                let is_copied = self.model.copied_hit == Some(hit_id.as_str());
                let chip_w = copy_chip_width(is_copied, self.typo, t);
                if row.remaining_width() >= chip_w + 52.0 {
                    if let Some(chip_rect) = row.take_right(chip_w, META_ROW_H, 6.0) {
                        self.paint_copy_chip(canvas, chip_rect, hit_id, raw_text, None, z::CONTROL);
                    }
                }
            }
        }

        let ts = timestamp.trim();
        if !ts.is_empty() && row.remaining_width() >= 72.0 {
            let ts_w = t
                .text_width(ts, self.typo.tiny_px)
                .min(row.remaining_width() * 0.45);
            if ts_w > 4.0 {
                if let Some(ts_rect) = row.take_right(ts_w + 1.0, META_ROW_H, 6.0) {
                    canvas.text(
                        [ts_rect[0], y],
                        ts,
                        t.text_muted,
                        self.typo.tiny_px,
                        ts_rect[2],
                        z::CONTENT,
                    );
                }
            }
        }

        let left_w = row.remaining_width();
        if left_w <= 4.0 {
            return;
        }

        if let Some((badge_text, abandoned)) = peer_badge {
            if left_w >= 28.0 {
                let badge_w = (t.text_width(badge_text, self.typo.tiny_px) + 12.0).min(left_w);
                if let Some(badge_rect) = row.take_left(badge_w, META_ROW_H, 6.0) {
                    let tone = if abandoned {
                        t.text_muted
                    } else {
                        PEER_TEAL_RAW
                    };
                    let style = badge_style(tone, t);
                    let _ = canvas.pill(
                        badge_rect,
                        None,
                        badge_text,
                        self.typo.tiny_px,
                        style,
                        z::CONTROL,
                    );
                }
                if abandoned && row.remaining_width() >= 48.0 {
                    canvas.text(
                        [row.left_x(), y],
                        "· abandoned",
                        t.text_muted,
                        self.typo.tiny_px,
                        row.remaining_width(),
                        z::CONTENT,
                    );
                }
            }
        } else if !left_label.is_empty() {
            canvas.text(
                [row.left_x(), y],
                left_label,
                left_color,
                self.typo.tiny_px,
                left_w,
                z::CONTENT,
            );
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "renders full Human or Peer user card with markdown, copy chip, and selection"
    )]
    fn paint_user_card(
        &mut self,
        canvas: &mut Canvas<'_>,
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
        let accent = if is_peer { PEER_TEAL_RAW } else { t.accent };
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
        let _ = canvas.boxed(rect, fill, border, 1.0, t.radius_md, z::CARD);
        let rail_h = (rect[3] - 8.0).max(4.0);
        let _ = canvas.flat(
            [rect[0] + 2.0, rect[1] + 4.0, 2.5, rail_h],
            if abandoned {
                t.text_muted.with_alpha(0.42)
            } else {
                accent.with_alpha(0.86)
            },
            1.25,
            z::CARD_HEADER,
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
                canvas,
                tx,
                cy,
                tw,
                "",
                self.palette.peer,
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
                t.text_muted
            } else {
                self.palette.sem.info
            };
            self.paint_card_meta(
                canvas,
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
            t.text_muted
        } else {
            t.text_primary
        };
        let mut sel_cursor = first_sel_idx;
        self.paint_markdown_items(
            canvas,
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
        canvas: &mut Canvas<'_>,
        rect: [f32; 4],
        block_id: u64,
        timestamp: &str,
        abandoned: bool,
        is_task: bool,
        badge_override: Option<&str>,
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
        let accent = if is_task {
            self.palette.sem.warning
        } else {
            SYSTEM_SLATE_RAW
        };
        let pill_label = badge_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(if is_task { "TASK" } else { "SYS" });
        let toggle_hit = join_prefix_u64(CHAT_TOGGLE_BLOCK_HIT_PREFIX, block_id);
        let hovered = canvas.is_hovered(&toggle_hit);
        let fill = t
            .bg_bar
            .mix_oklab(accent, if hovered { 0.10 } else { 0.05 })
            .with_alpha(if abandoned { 0.45 } else { 0.80 });
        let border = accent.with_alpha(if hovered { 0.56 } else { 0.30 });
        let _ = canvas.boxed(rect, fill, border, 1.0, t.radius_sm, z::CARD);

        let header_rect = [rect[0], rect[1], rect[2], TOOL_HEADER_H.min(rect[3])];
        let parent_hit = if self.seen_block_hits.insert(block_id) {
            self.emit_timeline_hit(canvas, toggle_hit, header_rect)
        } else {
            None
        };

        let mut row = RowCursor::new(header_rect, CARD_PAD_X);
        let badge_st = badge_style(accent, t);
        let chevron = if expanded { "▾" } else { "▸" };
        if let Some(cr) = row.take_left(11.0, header_rect[3], 2.0) {
            canvas.text(
                [cr[0], text_y_centered(header_rect, self.typo.small_px)],
                chevron,
                badge_st.text,
                self.typo.small_px,
                12.0,
                z::CONTENT,
            );
        }

        let badge_w = pill_width(t, pill_label, self.typo.tiny_px, 12.0, 28.0, 140.0);
        let badge_h = (header_rect[3] - 10.0).clamp(14.0, 18.0);
        if row.remaining_width() >= badge_w + 14.0 {
            if let Some(br) = row.take_left(badge_w, badge_h, 7.0) {
                let _ = canvas.pill(
                    br,
                    None,
                    pill_label,
                    self.typo.tiny_px,
                    badge_st,
                    z::CONTROL,
                );
            }
        }

        if expanded && !raw_text.is_empty() {
            let copy_id = join_prefix_u64(CHAT_COPY_BLOCK_HIT_PREFIX, block_id);
            let is_copied = self.model.copied_hit == Some(copy_id.as_str());
            let chip_w = copy_chip_width(is_copied, self.typo, t);
            let chip_h = (header_rect[3] - 10.0).clamp(14.0, 18.0);
            if row.remaining_width() >= chip_w + 28.0 {
                if let Some(chip_rect) = row.take_right(chip_w, chip_h, 6.0) {
                    self.paint_copy_chip(
                        canvas,
                        chip_rect,
                        copy_id,
                        raw_text,
                        parent_hit,
                        z::CONTROL,
                    );
                }
            }
        }

        let ts = timestamp.trim();
        if !ts.is_empty() && row.remaining_width() >= 90.0 {
            let ts_w = t.text_width(ts, self.typo.tiny_px).min(64.0);
            if let Some(tr) = row.take_right(ts_w + 1.0, header_rect[3], 8.0) {
                canvas.text(
                    [tr[0], text_y_centered(header_rect, self.typo.tiny_px)],
                    ts,
                    t.text_muted,
                    self.typo.tiny_px,
                    tr[2],
                    z::CONTENT,
                );
            }
        }

        let sum_w = row.remaining_width();
        if sum_w > 6.0 && !summary.is_empty() {
            canvas.text(
                [
                    row.left_x(),
                    text_y_centered(header_rect, self.typo.small_px),
                ],
                summary,
                if abandoned {
                    t.text_muted
                } else {
                    t.text_primary
                },
                self.typo.small_px,
                sum_w,
                z::CONTENT,
            );
        }

        if anim_body_h <= 0.0 || sanitize_reveal(reveal) <= REVEAL_MIN_VISIBLE || items.is_empty() {
            return;
        }
        let body_y = rect[1] + TOOL_HEADER_H;
        let paint_body = |p: &mut Self, c: &mut Canvas<'_>| {
            let rail_h = (full_body_h - 8.0).max(2.0);
            let _ = c.flat(
                [rect[0] + CARD_PAD_X + 2.0, body_y + 2.0, 2.0, rail_h],
                accent.with_alpha(0.55),
                1.0,
                z::CARD_HEADER,
            );
            let tx = rect[0] + CARD_PAD_X + 10.0;
            let tw = (rect[2] - CARD_PAD_X * 2.0 - 10.0).max(0.0);
            let body_color = if abandoned {
                p.theme.text_muted
            } else {
                p.theme.text_muted.mix_oklab(p.theme.text_primary, 0.72)
            };
            let mut sel_cursor = first_sel_idx;
            p.paint_markdown_items(
                c,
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
            self.with_reveal_drawer(canvas, body_clip, alpha, paint_body);
        } else {
            paint_body(self, canvas);
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "renders assistant markdown card with copy chip and selectable line tracking"
    )]
    fn paint_assistant_card(
        &mut self,
        canvas: &mut Canvas<'_>,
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
        let _ = canvas.boxed(
            rect,
            t.bg_raised.with_alpha(if abandoned { 0.28 } else { 0.46 }),
            t.border_subtle.with_alpha(0.26),
            1.0,
            t.radius_md,
            z::CARD,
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
            canvas,
            tx,
            cy,
            tw,
            speaker,
            t.text_muted,
            None,
            timestamp,
            Some((block_id, raw_text)),
        );
        cy += META_ROW_H + META_GAP;

        let body_color = if abandoned {
            t.text_muted
        } else {
            t.text_primary
        };
        let mut sel_cursor = first_sel_idx;
        self.paint_markdown_items(
            canvas,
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
        reason = "shared line-sequence helper for Heading, Paragraph, ListItem, and Quote markdown blocks"
    )]
    fn paint_selectable_styled_lines(
        &mut self,
        canvas: &mut Canvas<'_>,
        origin: [f32; 2],
        width: f32,
        lines: &[StyledLine],
        font_px: f32,
        line_h: f32,
        color: Color,
        force_bold: bool,
        sel_cursor: &mut usize,
        selectable_lines: &[ChatSelectableLine],
    ) {
        let mut ly = origin[1];
        for line in lines {
            self.paint_selection_highlight(
                canvas,
                *sel_cursor,
                selectable_lines,
                ly,
                Z_SELECTION_HIGHLIGHT,
            );
            *sel_cursor += 1;
            self.paint_styled_line(
                canvas,
                [origin[0], ly],
                line,
                font_px,
                line_h,
                width,
                color,
                force_bold,
                z::CONTENT,
            );
            ly += line_h;
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shared markdown item painter for Assistant, Human, Peer, and expanded Task/System cards"
    )]
    fn paint_markdown_items(
        &mut self,
        canvas: &mut Canvas<'_>,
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
        let clip_bounds = canvas.active_clip_rect().unwrap_or(self.geom.list_rect);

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
                    let _ = canvas.flat(
                        [tx, cy + ih * 0.5, tw, 1.0],
                        t.border_subtle.with_alpha(0.40),
                        0.0,
                        z::CARD_HEADER,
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
                        self.palette.sem.info
                    } else {
                        t.text_primary
                    };
                    self.paint_selectable_styled_lines(
                        canvas,
                        [tx, cy],
                        tw,
                        lines,
                        *font_px,
                        *line_h,
                        hcolor,
                        true,
                        sel_cursor,
                        selectable_lines,
                    );
                    if *level <= 2 {
                        let _ = canvas.flat(
                            [tx, cy + ih - 3.0, (tw * 0.36).min(180.0), 1.0],
                            t.accent.with_alpha(0.32),
                            0.0,
                            z::CARD_HEADER,
                        );
                    }
                }
                MarkdownItem::Paragraph {
                    lines,
                    font_px,
                    line_h,
                    ..
                } => {
                    self.paint_selectable_styled_lines(
                        canvas,
                        [tx, cy],
                        tw,
                        lines,
                        *font_px,
                        *line_h,
                        body_color,
                        false,
                        sel_cursor,
                        selectable_lines,
                    );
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
                    let _ = canvas.boxed(
                        box_rect,
                        t.bg_bar.with_alpha(0.94),
                        t.border_subtle.with_alpha(0.36),
                        1.0,
                        t.radius_sm,
                        z::CARD + 0.01,
                    );
                    let _ = canvas.flat(
                        [
                            box_rect[0] + 1.0,
                            box_rect[1] + 2.0,
                            2.5,
                            (box_rect[3] - 4.0).max(2.0),
                        ],
                        t.accent.with_alpha(0.55),
                        1.0,
                        z::CARD_HEADER,
                    );
                    let code_x = box_rect[0] + CODE_PAD_X + 2.0;
                    let code_w = (box_rect[2] - CODE_PAD_X * 2.0 - 2.0).max(0.0);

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
                            canvas,
                            [chip_x, chip_y, chip_w, chip_h],
                            copy_id,
                            raw_code,
                            None,
                            z::CONTROL,
                        );
                        lang_max_w = (chip_x - code_x - 6.0).max(0.0);
                    }
                    if !lang.is_empty() && lang_max_w > 4.0 {
                        canvas.text(
                            [code_x, text_y_centered(hdr_rect, self.typo.tiny_px)],
                            lang.as_str(),
                            t.text_muted,
                            self.typo.tiny_px,
                            lang_max_w,
                            z::CONTENT,
                        );
                    }
                    let _ = canvas.flat(
                        [
                            box_rect[0] + 4.0,
                            box_rect[1] + *header_h,
                            (box_rect[2] - 8.0).max(0.0),
                            1.0,
                        ],
                        t.border_subtle.with_alpha(0.20),
                        0.0,
                        z::CARD_HEADER,
                    );

                    let mut ly = box_rect[1] + *header_h + CODE_PAD_Y;
                    for code_line in lines {
                        self.paint_selection_highlight(
                            canvas,
                            *sel_cursor,
                            selectable_lines,
                            ly,
                            Z_SELECTION_HIGHLIGHT,
                        );
                        *sel_cursor += 1;
                        canvas.text(
                            [
                                code_x,
                                text_y_centered(
                                    [code_x, ly, code_w, self.typo.code_line_h],
                                    self.typo.code_px,
                                ),
                            ],
                            code_line.as_str(),
                            t.text_primary,
                            self.typo.code_px,
                            code_w,
                            z::CONTENT,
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
                    canvas.text(
                        [
                            mx + 2.0,
                            text_y_centered([mx, cy, marker_w, *line_h], *font_px),
                        ],
                        marker.as_str(),
                        self.palette.sem.info,
                        *font_px,
                        (marker_w - 2.0).max(4.0),
                        z::CONTENT,
                    );
                    self.paint_selectable_styled_lines(
                        canvas,
                        [body_x, cy],
                        body_w,
                        lines,
                        *font_px,
                        *line_h,
                        body_color,
                        false,
                        sel_cursor,
                        selectable_lines,
                    );
                }
                MarkdownItem::Quote {
                    lines,
                    font_px,
                    line_h,
                    ..
                } => {
                    let qrect = [tx, cy + 2.0, tw, (ih - 4.0).max(4.0)];
                    let _ = canvas.flat(
                        qrect,
                        t.bg_bar.with_alpha(0.42),
                        t.radius_sm,
                        z::CARD + 0.01,
                    );
                    let _ = canvas.flat(
                        [qrect[0], qrect[1] + 2.0, 2.5, (qrect[3] - 4.0).max(2.0)],
                        t.border_subtle.with_alpha(0.80),
                        1.0,
                        z::CARD_HEADER,
                    );
                    let qx = tx + 10.0;
                    let qw = (tw - 14.0).max(0.0);
                    self.paint_selectable_styled_lines(
                        canvas,
                        [qx, qrect[1] + 1.0],
                        qw,
                        lines,
                        *font_px,
                        *line_h,
                        t.text_muted.mix_oklab(t.text_primary, 0.55),
                        false,
                        sel_cursor,
                        selectable_lines,
                    );
                }
                MarkdownItem::Table { layout, height } => {
                    self.paint_table_item(
                        canvas,
                        tx,
                        cy,
                        tw,
                        *height,
                        layout,
                        body_color,
                        sel_cursor,
                        selectable_lines,
                    );
                }
            }
            cy += ih;
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "paints either multi-column wrapped GFM grid or narrow stacked card-rows"
    )]
    fn paint_table_item(
        &mut self,
        canvas: &mut Canvas<'_>,
        tx: f32,
        cy: f32,
        tw: f32,
        height: f32,
        layout: &MeasuredTableLayout,
        body_color: Color,
        sel_cursor: &mut usize,
        selectable_lines: &[ChatSelectableLine],
    ) {
        let t = self.theme;
        let box_rect = [tx, cy + 3.0, tw, (height - 6.0).max(4.0)];
        let _ = canvas.boxed(
            box_rect,
            t.bg_bar.with_alpha(0.32),
            t.border_subtle.with_alpha(0.32),
            1.0,
            t.radius_sm,
            z::CARD + 0.01,
        );

        let inner_x = tx + TABLE_PAD_X;
        let inner_w = (tw - TABLE_PAD_X * 2.0).max(0.0);
        let cell_font_px = self.typo.code_px;
        let cell_line_h = self.typo.code_line_h;

        match layout {
            MeasuredTableLayout::Grid {
                columns,
                header,
                rows,
            } => {
                let mut ly = cy + 3.0;
                let _ = canvas.flat(
                    [
                        tx + 1.0,
                        ly + 1.0,
                        (tw - 2.0).max(0.0),
                        (header.height - 1.0).max(1.0),
                    ],
                    t.bg_bar.with_alpha(0.80),
                    t.radius_sm,
                    z::CARD + 0.02,
                );
                let _ = canvas.flat(
                    [tx + 1.0, ly + header.height - 1.0, (tw - 2.0).max(0.0), 1.0],
                    t.border_subtle.with_alpha(0.45),
                    0.0,
                    z::CARD_HEADER,
                );
                self.paint_grid_row(
                    canvas,
                    inner_x,
                    ly,
                    columns,
                    header,
                    cell_font_px,
                    cell_line_h,
                    self.palette.sem.info,
                    true,
                    sel_cursor,
                    selectable_lines,
                );
                ly += header.height;

                for (ri, row) in rows.iter().enumerate() {
                    if ri % 2 == 1 {
                        let _ = canvas.flat(
                            [tx + 1.0, ly, (tw - 2.0).max(0.0), row.height],
                            t.bg_bar.with_alpha(0.38),
                            0.0,
                            z::CARD + 0.02,
                        );
                    }
                    if ri + 1 < rows.len() {
                        let _ = canvas.flat(
                            [tx + 1.0, ly + row.height - 1.0, (tw - 2.0).max(0.0), 1.0],
                            t.border_subtle.with_alpha(0.18),
                            0.0,
                            z::CARD_HEADER,
                        );
                    }
                    self.paint_grid_row(
                        canvas,
                        inner_x,
                        ly,
                        columns,
                        row,
                        cell_font_px,
                        cell_line_h,
                        body_color,
                        false,
                        sel_cursor,
                        selectable_lines,
                    );
                    ly += row.height;
                }

                for win in columns.windows(2) {
                    let sep_x = inner_x
                        + win[0].x_offset
                        + win[0].width
                        + (win[1].x_offset - (win[0].x_offset + win[0].width)) * 0.5;
                    let _ = canvas.flat(
                        [sep_x, box_rect[1] + 2.0, 1.0, (box_rect[3] - 4.0).max(0.0)],
                        t.border_subtle.with_alpha(0.20),
                        0.0,
                        z::CARD_HEADER,
                    );
                }
            }
            MeasuredTableLayout::Stacked { rows } => {
                let mut ly = cy + 3.0;
                for (ri, row) in rows.iter().enumerate() {
                    let row_fill = if ri % 2 == 1 {
                        t.bg_bar.with_alpha(0.45)
                    } else {
                        t.bg_bar.with_alpha(0.22)
                    };
                    let _ = canvas.flat(
                        [tx + 1.0, ly, (tw - 2.0).max(0.0), row.height],
                        row_fill,
                        t.radius_sm,
                        z::CARD + 0.02,
                    );
                    let mut sub_y = ly + TABLE_CELL_PAD_Y;
                    for line in &row.lines {
                        self.paint_selection_highlight(
                            canvas,
                            *sel_cursor,
                            selectable_lines,
                            sub_y,
                            Z_SELECTION_HIGHLIGHT,
                        );
                        *sel_cursor += 1;
                        self.paint_styled_line(
                            canvas,
                            [inner_x, sub_y],
                            line,
                            cell_font_px,
                            cell_line_h,
                            inner_w,
                            body_color,
                            false,
                            z::CONTENT,
                        );
                        sub_y += cell_line_h;
                    }
                    ly += row.height;
                    if ri + 1 < rows.len() {
                        let _ = canvas.flat(
                            [tx + 2.0, ly + 1.0, (tw - 4.0).max(0.0), 1.0],
                            t.border_subtle.with_alpha(0.24),
                            0.0,
                            z::CARD_HEADER,
                        );
                        ly += TABLE_STACK_ROW_GAP;
                    }
                }
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "paints one multi-column wrapped GFM grid row with per-column alignment and selection"
    )]
    fn paint_grid_row(
        &mut self,
        canvas: &mut Canvas<'_>,
        inner_x: f32,
        row_y: f32,
        columns: &[MeasuredTableCol],
        row: &MeasuredGridRow,
        font_px: f32,
        line_h: f32,
        base_color: Color,
        force_bold: bool,
        sel_cursor: &mut usize,
        selectable_lines: &[ChatSelectableLine],
    ) {
        let adv = self.typo.advance(font_px);
        for (c, col) in columns.iter().enumerate() {
            let Some(cell_lines) = row.cells.get(c) else {
                continue;
            };
            let col_x = inner_x + col.x_offset;
            let mut sub_y = row_y + TABLE_CELL_PAD_Y;
            for line in cell_lines {
                self.paint_selection_highlight(
                    canvas,
                    *sel_cursor,
                    selectable_lines,
                    sub_y,
                    Z_SELECTION_HIGHLIGHT,
                );
                *sel_cursor += 1;
                if !line.text.is_empty() && col.width > 1.0 {
                    let (aligned_x, aligned_avail) =
                        grid_cell_line_bounds(col_x, col.width, col.align, &line.text, adv);
                    self.paint_styled_line(
                        canvas,
                        [aligned_x, sub_y],
                        line,
                        font_px,
                        line_h,
                        aligned_avail,
                        base_color,
                        force_bold,
                        z::CONTENT,
                    );
                }
                sub_y += line_h;
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "renders collapsible Thinking block with animated reveal, copy chip, and selection"
    )]
    fn paint_thinking_card(
        &mut self,
        canvas: &mut Canvas<'_>,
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
        let hovered = canvas.is_hovered(&hit_id);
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
        let _ = canvas.boxed(rect, fill, border, 1.0, t.radius_sm, z::CARD);

        let header_rect = [rect[0], rect[1], rect[2], TOOL_HEADER_H.min(rect[3])];
        let parent_hit = if self.seen_block_hits.insert(block_id) {
            self.emit_timeline_hit(canvas, hit_id, header_rect)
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

        let mut row = RowCursor::new(header_rect, CARD_PAD_X);

        if expanded && !raw_text.is_empty() {
            let copy_id = join_prefix_u64(CHAT_COPY_BLOCK_HIT_PREFIX, block_id);
            let is_copied = self.model.copied_hit == Some(copy_id.as_str());
            let chip_w = copy_chip_width(is_copied, self.typo, t);
            let chip_h = (header_rect[3] - 10.0).clamp(14.0, 18.0);
            if row.remaining_width() >= chip_w + 64.0 {
                if let Some(chip_rect) = row.take_right(chip_w, chip_h, 6.0) {
                    self.paint_copy_chip(
                        canvas,
                        chip_rect,
                        copy_id,
                        raw_text,
                        parent_hit,
                        z::CONTROL,
                    );
                }
            }
        }

        let ts = timestamp.trim();
        if !ts.is_empty() && row.remaining_width() >= 120.0 {
            let ts_w = t
                .text_width(ts, self.typo.tiny_px)
                .min(row.remaining_width() * 0.35);
            if ts_w > 4.0 {
                if let Some(tr) = row.take_right(ts_w + 1.0, header_rect[3], 8.0) {
                    canvas.text(
                        [tr[0], text_y_centered(header_rect, self.typo.tiny_px)],
                        ts,
                        t.text_muted,
                        self.typo.tiny_px,
                        tr[2],
                        z::CONTENT,
                    );
                }
            }
        }

        canvas.text(
            [
                row.left_x(),
                text_y_centered(header_rect, self.typo.small_px),
            ],
            &label,
            t.text_muted,
            self.typo.small_px,
            row.remaining_width(),
            z::CONTENT,
        );

        if anim_body_h <= 0.0 || sanitize_reveal(reveal) <= REVEAL_MIN_VISIBLE || lines.is_empty() {
            return;
        }
        let body_y = rect[1] + TOOL_HEADER_H;
        let paint_body = |p: &mut Self, c: &mut Canvas<'_>| {
            let rail_h = (full_body_h - 8.0).max(2.0);
            let _ = c.flat(
                [rect[0] + CARD_PAD_X + 2.0, body_y + 2.0, 2.0, rail_h],
                p.theme.border_subtle.with_alpha(0.55),
                1.0,
                z::CARD_HEADER,
            );
            let tx = rect[0] + CARD_PAD_X + 10.0;
            let tw = (rect[2] - CARD_PAD_X * 2.0 - 10.0).max(0.0);
            let mut ly = body_y + 4.0;
            for (li, line) in lines.iter().enumerate() {
                p.paint_selection_highlight(
                    c,
                    first_sel_idx + li,
                    selectable_lines,
                    ly,
                    Z_SELECTION_HIGHLIGHT,
                );
                c.text(
                    [
                        tx,
                        text_y_centered([tx, ly, tw, p.typo.small_line_h], p.typo.small_px),
                    ],
                    line.as_str(),
                    p.theme.text_muted,
                    p.typo.small_px,
                    tw,
                    z::CONTENT,
                );
                ly += p.typo.small_line_h;
            }
        };

        if is_mid_reveal(reveal) {
            let body_clip = [rect[0], body_y, rect[2], anim_body_h];
            let alpha = (sanitize_reveal(reveal) * 1.15).clamp(0.0, 1.0);
            self.with_reveal_drawer(canvas, body_clip, alpha, paint_body);
        } else {
            paint_body(self, canvas);
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "renders collapsible categorized tool group header plus animated tool call drawer"
    )]
    fn paint_tool_group_card(
        &mut self,
        canvas: &mut Canvas<'_>,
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
        let cat_color = self.palette.category_accent(category, t);
        let cat_badge = badge_style(cat_color, t);
        let agg_status = group_aggregate_status(calls);
        let (_, status_color) = self.palette.tool_status_style(agg_status, t);

        let block_hit = join_prefix_u64(CHAT_TOGGLE_BLOCK_HIT_PREFIX, block_id);
        let hovered = canvas.is_hovered(&block_hit);
        let fill = t
            .bg_bar
            .mix_oklab(cat_color, if hovered { 0.09 } else { 0.05 })
            .with_alpha(0.86);
        let border = cat_color.with_alpha(if hovered { 0.55 } else { 0.28 });
        let _ = canvas.boxed(rect, fill, border, 1.0, t.radius_sm, z::CARD);

        let header_rect = [rect[0], rect[1], rect[2], TOOL_HEADER_H.min(rect[3])];
        if self.seen_block_hits.insert(block_id) {
            self.emit_timeline_hit(canvas, block_hit, header_rect);
        }

        let mut row = RowCursor::new(header_rect, CARD_PAD_X);
        let chevron = if expanded { "▾" } else { "▸" };
        if let Some(cr) = row.take_left(11.0, header_rect[3], 2.0) {
            canvas.text(
                [cr[0], text_y_centered(header_rect, self.typo.small_px)],
                chevron,
                cat_badge.text,
                self.typo.small_px,
                12.0,
                z::CONTENT,
            );
        }

        let badge_label = category.short_label();
        let badge_w = pill_width(t, badge_label, self.typo.tiny_px, 10.0, 28.0, 56.0);
        let badge_h = (header_rect[3] - 10.0).clamp(14.0, 18.0);
        if row.remaining_width() >= badge_w + 16.0 {
            if let Some(br) = row.take_left(badge_w, badge_h, 7.0) {
                let _ = canvas.pill(
                    br,
                    None,
                    badge_label,
                    self.typo.tiny_px,
                    cat_badge,
                    z::CONTROL,
                );
            }
        }

        let ts = timestamp.trim();
        if !ts.is_empty() && row.remaining_width() >= 110.0 {
            let ts_w = t.text_width(ts, self.typo.tiny_px).min(64.0);
            if let Some(tr) = row.take_right(ts_w + 1.0, header_rect[3], 8.0) {
                canvas.text(
                    [tr[0], text_y_centered(header_rect, self.typo.tiny_px)],
                    ts,
                    t.text_muted,
                    self.typo.tiny_px,
                    tr[2],
                    z::CONTENT,
                );
            }
        }
        let dot_sz = 6.0;
        if row.remaining_width() >= dot_sz + 8.0 {
            if let Some(dr) = row.take_right(dot_sz, dot_sz, 8.0) {
                let _ = canvas.flat(dr, status_color, dot_sz * 0.5, z::CONTENT);
            }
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
        let sum_w = row.remaining_width();
        if sum_w > 6.0 {
            canvas.text(
                [
                    row.left_x(),
                    text_y_centered(header_rect, self.typo.small_px),
                ],
                &summary,
                t.text_primary,
                self.typo.small_px,
                sum_w,
                z::CONTENT,
            );
        }

        if anim_body_h <= 0.0 || sanitize_reveal(reveal) <= REVEAL_MIN_VISIBLE || rows.is_empty() {
            return;
        }

        let body_y = rect[1] + TOOL_HEADER_H;
        let paint_body = |p: &mut Self, c: &mut Canvas<'_>| {
            p.paint_tool_group_body(
                c,
                rect,
                block_id,
                calls,
                rows,
                first_sel_idx,
                selectable_lines,
            );
        };

        if is_mid_reveal(reveal) {
            let body_clip = [rect[0], body_y, rect[2], anim_body_h];
            let alpha = (sanitize_reveal(reveal) * 1.15).clamp(0.0, 1.0);
            self.with_reveal_drawer(canvas, body_clip, alpha, paint_body);
        } else {
            paint_body(self, canvas);
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "paints expanded tool rows and optional animated output drawers"
    )]
    fn paint_tool_group_body(
        &mut self,
        canvas: &mut Canvas<'_>,
        rect: [f32; 4],
        block_id: u64,
        calls: &[ChatToolItem],
        rows: &[MeasuredToolRow],
        first_sel_idx: usize,
        selectable_lines: &[ChatSelectableLine],
    ) {
        let t = self.theme;
        let _ = canvas.flat(
            [
                rect[0] + CARD_PAD_X,
                rect[1] + TOOL_HEADER_H,
                (rect[2] - CARD_PAD_X * 2.0).max(0.0),
                1.0,
            ],
            t.border_subtle.with_alpha(0.24),
            0.0,
            z::CARD_HEADER,
        );

        let row_x = rect[0] + CARD_PAD_X;
        let row_w = (rect[2] - CARD_PAD_X * 2.0).max(0.0);
        let mut cy = rect[1] + TOOL_HEADER_H + 4.0;
        let mut sel_cursor = first_sel_idx;

        for (ri, mr) in rows.iter().enumerate() {
            let item = &calls[mr.item_idx];
            let row_rect = [row_x, cy, row_w, mr.row_h];
            let call_hit = format!("{CHAT_TOGGLE_CALL_HIT_PREFIX}{block_id}:{}", mr.item_idx);
            let row_hovered = canvas.is_hovered(&call_hit);
            let active_clip = canvas.active_clip_rect().unwrap_or(self.geom.list_rect);

            let row_sel_idx = sel_cursor;
            sel_cursor += 1;

            if intersect_rects(row_rect, active_clip).is_some() {
                let row_bg = if row_hovered {
                    t.bg_selected.with_alpha(0.55)
                } else {
                    t.bg_raised.with_alpha(0.36)
                };
                let parent_row_hit =
                    if let Some(r) = canvas.flat(row_rect, row_bg, t.radius_sm, z::CARD_HEADER) {
                        self.emit_timeline_hit(canvas, call_hit, r)
                    } else {
                        None
                    };

                let mut rc = RowCursor::new(row_rect, 6.0);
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
                if let Some(ir) = rc.take_left(9.0, row_rect[3], 2.0) {
                    canvas.text(
                        [ir[0], text_y_centered(row_rect, self.typo.tiny_px)],
                        icon,
                        t.text_muted,
                        self.typo.tiny_px,
                        10.0,
                        z::CONTENT,
                    );
                }

                let (st_label, st_color) = self.palette.tool_status_style(item.status, t);
                let st_w = pill_width(t, st_label, self.typo.tiny_px, 10.0, 26.0, 44.0);
                let st_h = (mr.row_h - 6.0).clamp(12.0, 18.0);
                if rc.remaining_width() >= st_w + 16.0 {
                    if let Some(sr) = rc.take_right(st_w, st_h, 6.0) {
                        let st_style = badge_style(st_color, t);
                        let _ = canvas.pill(
                            sr,
                            None,
                            st_label,
                            self.typo.tiny_px,
                            st_style,
                            z::CONTROL,
                        );
                    }
                }

                if item.expanded {
                    let copy_text = format_tool_call_copy_text(item);
                    if !copy_text.is_empty() {
                        let copy_id =
                            format!("{CHAT_COPY_CALL_HIT_PREFIX}{block_id}:{}", mr.item_idx);
                        let is_copied = self.model.copied_hit == Some(copy_id.as_str());
                        let chip_w = copy_chip_width(is_copied, self.typo, t);
                        if rc.remaining_width() >= chip_w + 48.0 {
                            if let Some(chip_rect) = rc.take_right(chip_w, st_h, 6.0) {
                                self.paint_copy_chip(
                                    canvas,
                                    chip_rect,
                                    copy_id,
                                    &copy_text,
                                    parent_row_hit,
                                    z::CONTROL,
                                );
                            }
                        }
                    }
                }

                self.paint_selection_highlight(
                    canvas,
                    row_sel_idx,
                    selectable_lines,
                    cy,
                    Z_SELECTION_HIGHLIGHT,
                );

                let ix = rc.left_x();
                let text_right = rc.right_x();
                let avail = rc.remaining_width();
                if avail > 6.0 && !mr.display_target.is_empty() {
                    let adv = self.typo.advance(self.typo.small_px);
                    let target_w =
                        (display_width(&mr.display_target) as f32 * adv + 1.0).min(avail);
                    canvas.text(
                        [ix, text_y_centered(row_rect, self.typo.small_px)],
                        mr.display_target.as_str(),
                        t.text_primary,
                        self.typo.small_px,
                        target_w,
                        z::CONTENT,
                    );
                    if let Some(detail) = mr.display_detail.as_deref() {
                        let dx = ix + (display_width(&mr.display_target) + 2) as f32 * adv;
                        let dw = (text_right - dx).max(0.0);
                        if dw > 6.0 {
                            canvas.text(
                                [dx, text_y_centered(row_rect, self.typo.small_px)],
                                detail,
                                t.text_muted,
                                self.typo.small_px,
                                dw,
                                z::CONTENT,
                            );
                        }
                    }
                }
            }
            cy += mr.row_h;

            if mr.anim_detail_h > 0.0 && !mr.output_lines.is_empty() {
                let detail_sel_start = sel_cursor;
                sel_cursor += mr.output_lines.len();
                let detail_y = cy;
                let paint_detail = |p: &mut Self, c: &mut Canvas<'_>| {
                    let out_rect = [
                        row_x + 4.0,
                        detail_y + 2.0,
                        (row_w - 8.0).max(4.0),
                        (mr.full_detail_h - 4.0).max(4.0),
                    ];
                    let clip_now = c.active_clip_rect().unwrap_or(p.geom.list_rect);
                    if intersect_rects(out_rect, clip_now).is_none() {
                        return;
                    }
                    let _ = c.boxed(
                        out_rect,
                        p.theme.bg_bar.with_alpha(0.92),
                        p.theme.border_subtle.with_alpha(0.32),
                        1.0,
                        p.theme.radius_sm,
                        z::CARD_HEADER,
                    );
                    let ox = out_rect[0] + CODE_PAD_X;
                    let ow = (out_rect[2] - CODE_PAD_X * 2.0).max(0.0);
                    let mut ly = out_rect[1] + CODE_PAD_Y;
                    for (oi, line) in mr.output_lines.iter().enumerate() {
                        p.paint_selection_highlight(
                            c,
                            detail_sel_start + oi,
                            selectable_lines,
                            ly,
                            Z_SELECTION_HIGHLIGHT,
                        );
                        c.text(
                            [
                                ox,
                                text_y_centered([ox, ly, ow, p.typo.code_line_h], p.typo.code_px),
                            ],
                            line.as_str(),
                            p.theme.text_muted.mix_oklab(p.theme.text_primary, 0.55),
                            p.typo.code_px,
                            ow,
                            z::CONTENT,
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
                    self.with_reveal_drawer(canvas, detail_clip, alpha, paint_detail);
                } else {
                    paint_detail(self, canvas);
                }
                cy += mr.anim_detail_h;
            }

            if ri + 1 < rows.len() {
                cy += TOOL_ROW_GAP;
            }
        }
    }

    fn paint_notice(
        &self,
        canvas: &mut Canvas<'_>,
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
            let _ = canvas.flat(
                [rect[0], mid_y, left_w, 1.0],
                t.border_subtle.with_alpha(0.26),
                0.0,
                z::CARD,
            );
            let _ = canvas.flat(
                [pill_x + pill_w + line_gap, mid_y, left_w, 1.0],
                t.border_subtle.with_alpha(0.26),
                0.0,
                z::CARD,
            );
        }
        if let Some(r) = canvas.boxed(
            [pill_x, rect[1], pill_w, rect[3]],
            t.bg_bar.with_alpha(0.50),
            t.border_subtle.with_alpha(0.28),
            1.0,
            rect[3] * 0.5,
            z::CARD_HEADER,
        ) {
            self.paint_selection_highlight(
                canvas,
                first_sel_idx,
                selectable_lines,
                rect[1],
                Z_SELECTION_HIGHLIGHT,
            );
            canvas.text_centered(r, label, t.text_muted, self.typo.tiny_px, 6.0, z::CONTENT);
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "paints a single wrapped Markdown line with inline code pills, true Bold/Italic TextStyle, and clickable links"
    )]
    fn paint_styled_line(
        &mut self,
        canvas: &mut Canvas<'_>,
        pos: [f32; 2],
        line: &StyledLine,
        font_px: f32,
        line_h: f32,
        avail_w: f32,
        base_color: Color,
        force_bold: bool,
        z: f32,
    ) {
        if line.text.is_empty() || avail_w <= 2.0 {
            return;
        }
        let line_rect = [pos[0], pos[1], avail_w, line_h];
        let clip_bounds = canvas.active_clip_rect().unwrap_or(self.geom.list_rect);
        if intersect_rects(line_rect, clip_bounds).is_none() {
            return;
        }
        let text_y = text_y_centered(line_rect, font_px);
        if line.styles.is_empty() && line.links.is_empty() {
            let line_w = display_width(&line.text) as f32 * self.typo.advance(font_px);
            let eff_avail = if line_w <= avail_w + 0.05 {
                avail_w.max(line_w)
            } else {
                avail_w
            };
            if force_bold {
                let st = TextStyle::monospace(font_px).with_weight(FontWeight::Bold);
                canvas.text_styled(
                    [pos[0], text_y],
                    line.text.as_str(),
                    base_color,
                    Some(st),
                    eff_avail,
                    false,
                    None,
                    z,
                );
            } else {
                canvas.text(
                    [pos[0], text_y],
                    line.text.as_str(),
                    base_color,
                    font_px,
                    eff_avail,
                    z,
                );
            }
            return;
        }

        let t = self.theme;
        let adv = self.typo.advance(font_px);
        let right_limit = pos[0] + avail_w;

        // 1. Background pills behind inline `code` spans (strictly clamped inside `[pos[0], right_limit]`).
        for sp in &line.styles {
            if sp.kind == StyledRunKind::Code {
                let (col_start, col_len) =
                    char_span_columns(&line.text, sp.char_start, sp.char_end);
                let x0 = pos[0] + col_start as f32 * adv;
                let w = (col_len as f32 * adv).min((right_limit - x0).max(0.0));
                let rx0 = (x0 - 2.0).max(pos[0]);
                let rx1 = (x0 + w + 2.0).min(right_limit);
                let rw = (rx1 - rx0).max(0.0);
                if rw > 1.0 {
                    let _ = canvas.flat(
                        [rx0, text_y - 1.0, rw, font_px + 2.0],
                        t.bg_bar.with_alpha(0.85),
                        3.0,
                        z - 0.02,
                    );
                }
            }
        }

        // 2. Partition `line.text` into styled runs at exact character boundaries.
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
            let remaining = (right_limit - seg_x).max(0.0);
            col_cursor += seg_cols;
            if remaining <= 1.0 {
                break;
            }
            let seg_w = seg_cols as f32 * adv;
            let seg_avail = if seg_w <= remaining + 0.05 {
                remaining.max(seg_w)
            } else {
                remaining
            };

            let is_link = line
                .links
                .iter()
                .any(|l| l.char_start <= cs && ce <= l.char_end);
            let is_code = line
                .styles
                .iter()
                .any(|s| s.kind == StyledRunKind::Code && s.char_start <= cs && ce <= s.char_end);
            let is_bold = force_bold
                || line.styles.iter().any(|s| {
                    s.kind == StyledRunKind::Bold && s.char_start <= cs && ce <= s.char_end
                });
            let is_italic = line
                .styles
                .iter()
                .any(|s| s.kind == StyledRunKind::Italic && s.char_start <= cs && ce <= s.char_end);
            let is_strike = line
                .styles
                .iter()
                .any(|s| s.kind == StyledRunKind::Strike && s.char_start <= cs && ce <= s.char_end);

            let seg_color = if is_link {
                self.palette.sem.info
            } else if is_code {
                self.palette.code_ink
            } else if is_strike {
                t.text_muted
            } else if is_bold {
                base_color.adjust_oklab(
                    if self.palette.dark_theme { 0.06 } else { -0.06 },
                    1.0,
                    0.0,
                )
            } else {
                base_color
            };

            if is_bold || is_italic {
                let mut st = TextStyle::monospace(font_px);
                if is_bold {
                    st = st.with_weight(FontWeight::Bold);
                }
                if is_italic {
                    st = st.with_italic(true);
                }
                canvas.text_styled(
                    [seg_x, text_y],
                    seg,
                    seg_color,
                    Some(st),
                    seg_avail,
                    false,
                    None,
                    z,
                );
            } else {
                canvas.text([seg_x, text_y], seg, seg_color, font_px, seg_avail, z);
            }

            if is_strike && seg_cols > 0 {
                let sw = seg_w.min(remaining);
                if sw > 1.0 {
                    let _ = canvas.flat(
                        [seg_x, text_y + font_px * 0.52, sw, 1.0],
                        t.text_muted.with_alpha(0.75),
                        0.0,
                        z + 0.01,
                    );
                }
            }
        }

        for span in &line.links {
            self.emit_link_span(canvas, line_rect, &line.text, span, font_px, z + 0.01);
        }
    }

    fn emit_link_span(
        &mut self,
        canvas: &mut Canvas<'_>,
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
        let _ = canvas.flat(
            [x0, line_y + line_h - 2.0, clamped_w, 1.0],
            self.palette.sem.info.with_alpha(0.75),
            0.0,
            z,
        );
        let target = span.raw.trim();
        if !target.is_empty() {
            let seq = self.next_link_hit;
            self.next_link_hit += 1;
            let hit_id = format!("{CHAT_LINK_HIT_PREFIX}{seq}:{target}");
            self.emit_timeline_hit(canvas, hit_id, [x0, line_y, clamped_w, line_h]);
        }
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

pub(super) fn paint_agent_chat_view(
    model: &AgentChatModel<'_>,
    width: f32,
    height: f32,
    theme: &ThemeTokens,
    cache: Option<&mut ChatMarkdownCache>,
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
    let timeline = measure_timeline(model, &geom, typo, theme, cache);
    let viewport_height = geom.list_rect[3];
    let max_scroll = (timeline.content_height - viewport_height).max(0.0);
    let scroll = clean_non_neg(model.scroll_offset_px).min(max_scroll);

    let jump_pill = compute_jump_latest_pill(model, &geom, typo, theme);
    let jump_pill_rect = jump_pill.as_ref().map(|(r, _)| *r);
    let selection_range = model
        .selection
        .and_then(|sel| resolve_selection_range(sel, &timeline.selectable_lines));

    let mut canvas = Canvas::new((w, h), theme).with_hover(model.hovered_hit);
    canvas.font_px = typo.body_px;
    canvas.small_px = typo.small_px;
    canvas.tiny_px = typo.tiny_px;
    canvas.title_px = typo.h1_px;

    let mut painter = ChatPainter::new(model, geom, typo, theme, jump_pill_rect, selection_range);
    let _ = canvas.flat([0.0, 0.0, w, h], theme.bg_panel, 0.0, z::BG);

    if let Some(r) = geom.header_rect {
        painter.paint_header(&mut canvas, r);
    }
    if let Some(r) = geom.filter_rect {
        painter.paint_filters(&mut canvas, r);
    }
    if let Some(r) = geom.search_rect {
        painter.paint_search_bar(&mut canvas, r);
    }
    if let Some(r) = geom.waiting_rect {
        painter.paint_waiting_banner(&mut canvas, r);
    }
    painter.paint_timeline(&mut canvas, &timeline, scroll);
    painter.paint_composer(&mut canvas, geom.composer_rect, &composer);
    if let Some((pill_rect, pill_label)) = jump_pill {
        painter.paint_jump_latest_pill(&mut canvas, pill_rect, &pill_label);
    }

    let draw_list = canvas.finish();
    AgentChatOutput {
        draw_list,
        content_height: timeline.content_height,
        viewport_height,
        list_rect: geom.list_rect,
        composer_rect: geom.composer_rect,
        search_rect: geom.search_rect,
        block_tops: timeline.block_tops,
        selectable_lines: timeline.selectable_lines,
        copy_snippets: painter.copy_snippets,
        composer_geom: composer.geom,
    }
}
