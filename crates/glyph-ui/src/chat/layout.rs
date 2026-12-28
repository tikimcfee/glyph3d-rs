//! Vertical chrome partitioning, multiline composer layout, and timeline block measurement for
//! the native Agent Chat view.

use super::{
    AgentChatModel, ChatBlock, ChatBlockKind, ChatComposerGeom, ChatLineJoin, ChatPromptRole,
    ChatSelectableLine, ChatToolItem,
};
use crate::display_width::{display_width, grapheme_clusters};
use crate::layout::clean_non_neg;
use crate::markdown::{
    clean_inline_markdown, parse_rich_inline, wrap_chars, wrap_rich_text, MarkdownBlock,
    MarkdownBlockScanner, MarkdownListMarker, StyledLine,
};
use crate::scroll::SCROLLBAR_GUTTER_PX;
use crate::text_input::char_to_byte_idx;
use crate::theme::ThemeTokens;

pub(super) const HEADER_H: f32 = 34.0;
pub(super) const FILTER_H: f32 = 28.0;
pub(super) const SEARCH_H: f32 = 32.0;
pub(super) const WAITING_H: f32 = 28.0;
pub(super) const COMPOSER_BASE_H: f32 = 46.0;
pub(super) const COMPOSER_ERROR_H: f32 = 16.0;
pub(super) const COMPOSER_MIN_LINES: usize = 1;
pub(super) const COMPOSER_MAX_AUTO_LINES: usize = 6;
pub(super) const COMPOSER_GRIP_H: f32 = 6.0;
pub(super) const COMPOSER_TOP_PAD: f32 = 8.0;
pub(super) const COMPOSER_BOT_PAD: f32 = 7.0;
pub(super) const COMPOSER_INNER_PAD_Y: f32 = 6.0;

pub(super) const LIST_PAD_TOP: f32 = 10.0;
pub(super) const LIST_PAD_BOTTOM: f32 = 12.0;
pub(super) const BLOCK_GAP: f32 = 8.0;
pub(super) const LOAD_OLDER_H: f32 = 26.0;

pub(super) const CARD_PAD_X: f32 = 11.0;
pub(super) const CARD_PAD_Y: f32 = 8.0;
pub(super) const META_ROW_H: f32 = 15.0;
pub(super) const META_GAP: f32 = 4.0;
pub(super) const CODE_PAD_X: f32 = 10.0;
pub(super) const CODE_PAD_Y: f32 = 6.0;
pub(super) const TOOL_HEADER_H: f32 = 28.0;
pub(super) const TOOL_ROW_H: f32 = 24.0;
pub(super) const TOOL_ROW_GAP: f32 = 3.0;
pub(super) const NOTICE_H: f32 = 22.0;

pub(super) const REVEAL_MIN_VISIBLE: f32 = 0.001;
pub(super) const REVEAL_FULL_EPS: f32 = 0.999;

const MAX_CODE_BLOCK_LINES: usize = 120;
const MAX_TOOL_OUTPUT_LINES: usize = 24;
const MAX_THINKING_LINES: usize = 80;

/// Sanitize a collapsible body `reveal` factor to `0.0..=1.0` (non-finite becomes `0.0`).
#[inline]
pub(super) fn sanitize_reveal(reveal: f32) -> f32 {
    if reveal.is_finite() {
        reveal.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Shared animated body height calculation used identically by `layout.rs` and `paint.rs`.
#[inline]
pub(super) fn reveal_height(full_h: f32, reveal: f32) -> f32 {
    let r = sanitize_reveal(reveal);
    if r <= REVEAL_MIN_VISIBLE || !full_h.is_finite() || full_h <= 0.0 {
        0.0
    } else if r >= REVEAL_FULL_EPS {
        full_h
    } else {
        full_h * r
    }
}

/// Whether `reveal` is mid-transition and requires drawer clipping + alpha fade.
#[inline]
pub(super) fn is_mid_reveal(reveal: f32) -> bool {
    let r = sanitize_reveal(reveal);
    r > REVEAL_MIN_VISIBLE && r < REVEAL_FULL_EPS
}

/// Short status badge text for a tool call status.
#[inline]
pub(super) const fn tool_status_label(status: super::ChatToolStatus) -> &'static str {
    match status {
        super::ChatToolStatus::Running => "RUN",
        super::ChatToolStatus::Ok => "OK",
        super::ChatToolStatus::Error => "ERR",
        super::ChatToolStatus::Abandoned => "SKIP",
    }
}

/// Width of a `Copy` / `Copied ✓` chip at `tiny_px` so text never clips to ellipsis.
#[inline]
pub(super) fn copy_chip_width(is_copied: bool, typo: ChatTypo, theme: &ThemeTokens) -> f32 {
    let label = if is_copied { "Copied ✓" } else { "Copy" };
    (theme.text_width(label, typo.tiny_px) + 12.0).clamp(34.0, 96.0)
}

/// Send button label adapting cleanly to shortcut mode and composer width.
#[inline]
pub(super) fn composer_send_label(width: f32, enter_to_send: bool) -> &'static str {
    if width < 220.0 {
        "→"
    } else if width < 300.0 {
        "Send"
    } else if enter_to_send {
        "Send ↵"
    } else if cfg!(target_os = "macos") {
        "Send ⌘↵"
    } else {
        "Send ⌃↵"
    }
}

/// Derived font sizes and line heights for one Agent Chat frame.
#[derive(Clone, Copy, Debug)]
pub(super) struct ChatTypo {
    pub body_px: f32,
    pub small_px: f32,
    pub tiny_px: f32,
    pub code_px: f32,
    pub h1_px: f32,
    pub h2_px: f32,
    pub h3_px: f32,
    pub line_h: f32,
    pub small_line_h: f32,
    pub code_line_h: f32,
    pub char_aspect: f32,
}

impl ChatTypo {
    pub(super) fn from_model(model: &AgentChatModel<'_>, theme: &ThemeTokens) -> Self {
        let raw_font = if model.font_px.is_finite() && model.font_px > 0.0 {
            model.font_px
        } else {
            clean_non_neg(theme.font_px)
        };
        let body_px = raw_font.clamp(10.0, 22.0);
        let small_px = (body_px - 1.5).clamp(8.5, 18.0);
        let tiny_px = (body_px - 2.5).clamp(8.0, 16.0);
        let code_px = (body_px - 1.0).clamp(8.5, 18.0);
        let h1_px = (body_px + 2.5).min(24.0);
        let h2_px = (body_px + 1.5).min(22.0);
        let h3_px = (body_px + 0.5).min(20.0);
        Self {
            body_px,
            small_px,
            tiny_px,
            code_px,
            h1_px,
            h2_px,
            h3_px,
            line_h: (body_px * 1.42).round().max(body_px + 4.0),
            small_line_h: (small_px * 1.38).round().max(small_px + 3.0),
            code_line_h: (code_px * 1.36).round().max(code_px + 3.0),
            char_aspect: theme.effective_char_aspect(),
        }
    }

    #[inline]
    pub(super) fn advance(self, font_px: f32) -> f32 {
        (font_px * self.char_aspect).max(1.0)
    }

    #[inline]
    pub(super) fn cols_in(self, width: f32, font_px: f32) -> usize {
        ((width.max(0.0) + 0.01) / self.advance(font_px)).floor() as usize
    }
}

/// One visual line produced by soft-wrapping the editable multiline composer text while preserving
/// exact Unicode scalar index ranges (`char_start..char_end`, excluding `\n`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ComposerWrappedLine {
    pub text: String,
    pub char_start: usize,
    pub char_end: usize,
    pub hard_break: bool,
}

/// Soft word-wrap editable multiline text into lines of at most `max_cols` display columns,
/// delegating to [`crate::multiline_input::wrap_editor_text`] so painted lines, caret, selection,
/// and click hit-testing always share one exact line-break layout.
pub(super) fn wrap_composer_lines(text: &str, max_cols: usize) -> Vec<ComposerWrappedLine> {
    crate::multiline_input::wrap_editor_text(text, max_cols)
        .into_iter()
        .map(|line| ComposerWrappedLine {
            text: line.slice(text).to_owned(),
            char_start: line.start_char,
            char_end: line.end_char,
            hard_break: line.hard_break,
        })
        .collect()
}

/// Map a scalar cursor index + soft-wrap end affinity into `(visual_line_idx, display_col)`
/// inside `lines`, matching [`crate::multiline_input::MultilineTextInput::caret_visual_pos`].
pub(super) fn composer_cursor_visual_pos(
    lines: &[ComposerWrappedLine],
    cursor_chars: usize,
    wrap_end_affinity: bool,
) -> (usize, usize) {
    if lines.is_empty() {
        return (0, 0);
    }
    let mut best_idx = lines.len() - 1;
    for (i, line) in lines.iter().enumerate() {
        if cursor_chars < line.char_start {
            best_idx = i.saturating_sub(1);
            break;
        }
        if cursor_chars < line.char_end {
            best_idx = i;
            break;
        }
        if cursor_chars == line.char_end {
            let is_soft_seam =
                !line.hard_break && i + 1 < lines.len() && lines[i + 1].char_start == cursor_chars;
            if !is_soft_seam || wrap_end_affinity {
                best_idx = i;
                break;
            }
        }
    }
    let line = &lines[best_idx];
    let rel_chars = cursor_chars
        .saturating_sub(line.char_start)
        .min(line.char_end.saturating_sub(line.char_start));
    let byte_idx = char_to_byte_idx(&line.text, rel_chars);
    (best_idx, display_width(&line.text[..byte_idx]))
}

/// Pre-computed multiline composer layout and wrapped visual lines.
pub(super) struct ChatComposerLayout {
    pub geom: ChatComposerGeom,
    pub wrapped: Vec<ComposerWrappedLine>,
    pub send_rect: [f32; 4],
    pub send_label: &'static str,
    pub resize_rect: Option<[f32; 4]>,
    pub err_rect: Option<[f32; 4]>,
}

/// Outer chrome region bounds for the Agent Chat view.
#[derive(Clone, Copy, Debug)]
pub(super) struct ChatChromeGeom {
    pub width: f32,
    pub height: f32,
    pub header_rect: Option<[f32; 4]>,
    pub filter_rect: Option<[f32; 4]>,
    pub search_rect: Option<[f32; 4]>,
    pub waiting_rect: Option<[f32; 4]>,
    pub list_rect: [f32; 4],
    pub composer_rect: [f32; 4],
    pub card_x: f32,
    pub card_w: f32,
    pub has_scrollbar_gutter: bool,
}

/// Shared budget check for a chrome strip: returns the rect (or `None`) and the advanced `top_y`.
#[inline]
fn push_chrome_strip(
    w: f32,
    top_y: f32,
    composer_y: f32,
    min_list_h: f32,
    height: f32,
    condition: bool,
) -> (Option<[f32; 4]>, f32) {
    if condition && composer_y - top_y >= height + min_list_h {
        (Some([0.0, top_y, w, height]), top_y + height)
    } else {
        (None, top_y)
    }
}

impl ChatChromeGeom {
    pub(super) fn compute(
        model: &AgentChatModel<'_>,
        width: f32,
        height: f32,
        typo: ChatTypo,
        theme: &ThemeTokens,
    ) -> (Self, ChatComposerLayout) {
        let w = clean_non_neg(width);
        let h = clean_non_neg(height);

        let pad_x = 10.0_f32.min(w * 0.06);
        let gap = 6.0;
        let send_label = composer_send_label(w, model.composer_enter_to_send);
        let send_w = if w >= 300.0 {
            (theme.text_width(send_label, typo.small_px) + 18.0).clamp(56.0, 112.0)
        } else if w >= 220.0 {
            (theme.text_width(send_label, typo.small_px) + 18.0).clamp(48.0, 68.0)
        } else {
            28.0_f32.min(w * 0.3)
        };
        let input_w = (w - pad_x * 2.0 - send_w - gap).max(0.0);
        let text_pad_left = 9.0_f32.min(input_w * 0.2);
        let text_pad_right = if input_w >= 80.0 {
            11.0
        } else {
            6.0_f32.min(input_w * 0.2)
        };
        let text_w = (input_w - text_pad_left - text_pad_right).max(0.0);
        let composer_font_px = typo.small_px;
        let composer_line_h = typo.small_line_h;
        let char_advance = typo.advance(composer_font_px);
        let max_cols = typo.cols_in(text_w, composer_font_px).max(1);

        let wrapped = wrap_composer_lines(model.composer_text, max_cols);
        let wrapped_count = wrapped.len().max(1);
        let composer_content_h = wrapped_count as f32 * composer_line_h;

        let has_error = model.composer_error.is_some_and(|e| !e.trim().is_empty());
        let err_extra = if has_error { COMPOSER_ERROR_H } else { 0.0 };

        let max_composer_cap = (h * 0.55).max(COMPOSER_BASE_H);
        let want_composer_h = match model
            .composer_height_override
            .filter(|ov| ov.is_finite() && *ov > 0.0)
        {
            Some(ov) => ov.clamp(COMPOSER_BASE_H, max_composer_cap),
            None => {
                let auto_lines = wrapped_count.clamp(COMPOSER_MIN_LINES, COMPOSER_MAX_AUTO_LINES);
                let auto_h = (COMPOSER_TOP_PAD
                    + COMPOSER_BOT_PAD
                    + COMPOSER_INNER_PAD_Y * 2.0
                    + auto_lines as f32 * composer_line_h)
                    .max(COMPOSER_BASE_H)
                    + err_extra;
                auto_h.min(max_composer_cap)
            }
        };

        let composer_h = if h >= 120.0 {
            // Guarantee list retains at least 48px whenever total height >= 120px.
            want_composer_h.min((h - 48.0).max(0.0))
        } else if h >= COMPOSER_BASE_H + 24.0 {
            want_composer_h.min(h - 24.0)
        } else if h >= 32.0 {
            let min_h = 24.0_f32.min(want_composer_h);
            (h * 0.45).clamp(min_h, want_composer_h).min(h)
        } else {
            0.0
        };
        let composer_y = (h - composer_h).max(0.0);
        let composer_rect = [0.0, composer_y, w, composer_h];

        let mut top_y = 0.0_f32;
        let min_list_h = if h >= 120.0 { 48.0_f32 } else { 24.0_f32 };

        let header_rect = if composer_y - top_y >= HEADER_H + min_list_h {
            let r = [0.0, top_y, w, HEADER_H];
            top_y += HEADER_H;
            Some(r)
        } else if h < 120.0 && composer_y - top_y >= 24.0 && h >= 56.0 {
            let hh = (composer_y - top_y).min(HEADER_H);
            let r = [0.0, top_y, w, hh];
            top_y += hh;
            Some(r)
        } else {
            None
        };

        let (filter_rect, top_y) = push_chrome_strip(
            w,
            top_y,
            composer_y,
            min_list_h,
            FILTER_H,
            !model.filters.is_empty(),
        );

        let (search_rect, top_y) = push_chrome_strip(
            w,
            top_y,
            composer_y,
            min_list_h,
            SEARCH_H,
            model.search_open,
        );

        let has_waiting = model
            .waiting_hint
            .is_some_and(|hint| !hint.trim().is_empty());
        let (waiting_rect, top_y) =
            push_chrome_strip(w, top_y, composer_y, min_list_h, WAITING_H, has_waiting);

        let list_h = (composer_y - top_y).max(0.0);
        let list_rect = [0.0, top_y, w, list_h];

        let has_scrollbar_gutter = w > SCROLLBAR_GUTTER_PX + 24.0;
        let pad_left = 10.0_f32.min(w * 0.08);
        let pad_right = if has_scrollbar_gutter {
            SCROLLBAR_GUTTER_PX + 2.0
        } else {
            pad_left
        };
        let card_x = pad_left;
        let card_w = (w - pad_left - pad_right).max(0.0);

        // Compute exact composer sub-rects strictly inside `composer_rect`.
        let err_h = if has_error && composer_h >= 46.0 {
            15.0
        } else {
            0.0
        };
        let top_pad = if composer_h >= 36.0 {
            COMPOSER_TOP_PAD
        } else {
            ((composer_h - err_h).max(0.0) * 0.14).min(COMPOSER_TOP_PAD)
        };
        let bot_pad = if composer_h >= 36.0 {
            COMPOSER_BOT_PAD
        } else {
            ((composer_h - err_h).max(0.0) * 0.14).min(COMPOSER_BOT_PAD)
        };
        let row_y = composer_y + top_pad;
        let row_h = (composer_h - err_h - top_pad - bot_pad).max(0.0);
        let input_rect = [pad_x, row_y, input_w, row_h];
        let inner_pad_y = COMPOSER_INNER_PAD_Y.min((row_h - composer_line_h).max(0.0) * 0.5);
        let text_h = (row_h - inner_pad_y * 2.0).max(0.0);
        let text_rect = [
            input_rect[0] + text_pad_left,
            input_rect[1] + inner_pad_y,
            text_w,
            text_h,
        ];

        let send_h = row_h.min(31.0);
        let send_x = (w - pad_x - send_w).max(pad_x);
        let send_y = row_y + (row_h - send_h).max(0.0);
        let send_rect = if send_w >= 14.0 && send_h >= 12.0 && send_x >= pad_x {
            [send_x, send_y, send_w, send_h]
        } else {
            [0.0; 4]
        };

        let resize_rect = if top_pad >= COMPOSER_GRIP_H && w >= 32.0 && composer_h >= 36.0 {
            Some([0.0, composer_y, w, COMPOSER_GRIP_H])
        } else {
            None
        };
        let err_rect = if err_h > 0.0 && w > pad_x * 2.0 + 4.0 {
            Some([
                pad_x,
                row_y + row_h + 2.0,
                (w - pad_x * 2.0).max(0.0),
                err_h,
            ])
        } else {
            None
        };

        let composer_layout = ChatComposerLayout {
            geom: ChatComposerGeom {
                input_rect,
                text_rect,
                max_cols,
                line_h: composer_line_h,
                font_px: composer_font_px,
                char_advance,
                content_height: composer_content_h,
                viewport_height: text_h,
            },
            wrapped,
            send_rect,
            send_label,
            resize_rect,
            err_rect,
        };

        let chrome = Self {
            width: w,
            height: h,
            header_rect,
            filter_rect,
            search_rect,
            waiting_rect,
            list_rect,
            composer_rect,
            card_x,
            card_w,
            has_scrollbar_gutter,
        };
        (chrome, composer_layout)
    }
}

/// One pre-measured visual element inside a Markdown message card (Assistant, Human, Peer, or
/// expanded Task/System body).
pub(super) enum MarkdownItem {
    Heading {
        level: u8,
        lines: Vec<StyledLine>,
        joins: Vec<ChatLineJoin>,
        font_px: f32,
        line_h: f32,
        height: f32,
    },
    Paragraph {
        lines: Vec<StyledLine>,
        joins: Vec<ChatLineJoin>,
        font_px: f32,
        line_h: f32,
        height: f32,
    },
    CodeBlock {
        fence_idx: usize,
        lang: String,
        raw_code: String,
        lines: Vec<String>,
        joins: Vec<ChatLineJoin>,
        header_h: f32,
        height: f32,
    },
    ListItem {
        marker: String,
        indent: u8,
        lines: Vec<StyledLine>,
        joins: Vec<ChatLineJoin>,
        font_px: f32,
        line_h: f32,
        height: f32,
    },
    Quote {
        lines: Vec<StyledLine>,
        joins: Vec<ChatLineJoin>,
        font_px: f32,
        line_h: f32,
        height: f32,
    },
    Table {
        header: String,
        rows: Vec<String>,
        height: f32,
    },
    Rule {
        height: f32,
    },
    Blank {
        height: f32,
    },
}

impl MarkdownItem {
    pub(super) fn height(&self) -> f32 {
        match self {
            Self::Heading { height, .. }
            | Self::Paragraph { height, .. }
            | Self::CodeBlock { height, .. }
            | Self::ListItem { height, .. }
            | Self::Quote { height, .. }
            | Self::Table { height, .. }
            | Self::Rule { height }
            | Self::Blank { height } => *height,
        }
    }

    pub(super) fn selectable_line_count(&self) -> usize {
        match self {
            Self::Heading { lines, .. }
            | Self::Paragraph { lines, .. }
            | Self::ListItem { lines, .. }
            | Self::Quote { lines, .. } => lines.len(),
            Self::CodeBlock { lines, .. } => lines.len(),
            Self::Table { rows, .. } => 1 + rows.len(),
            Self::Rule { .. } | Self::Blank { .. } => 0,
        }
    }
}

/// Pre-measured tool call item inside a [`ChatBlockKind::ToolGroup`].
pub(super) struct MeasuredToolRow {
    pub item_idx: usize,
    pub output_lines: Vec<String>,
    pub output_joins: Vec<ChatLineJoin>,
    pub row_h: f32,
    pub full_detail_h: f32,
    pub anim_detail_h: f32,
    pub item_reveal: f32,
    pub display_target: String,
    pub display_detail: Option<String>,
    pub row_selectable_text: String,
    pub row_text_avail_w: f32,
}

/// Pre-measured variant payload for one timeline card.
pub(super) enum MeasuredBlockContent {
    User {
        items: Vec<MarkdownItem>,
    },
    CollapsibleUser {
        summary: String,
        items: Vec<MarkdownItem>,
        full_body_h: f32,
        anim_body_h: f32,
        reveal: f32,
    },
    Assistant {
        items: Vec<MarkdownItem>,
    },
    Thinking {
        line_count: usize,
        lines: Vec<String>,
        line_joins: Vec<ChatLineJoin>,
        full_body_h: f32,
        anim_body_h: f32,
        reveal: f32,
    },
    ToolGroup {
        rows: Vec<MeasuredToolRow>,
        anim_body_h: f32,
        reveal: f32,
    },
    Notice {
        label: String,
    },
}

/// One laid-out block in timeline content space (`0..content_height`).
pub(super) struct MeasuredBlock {
    pub block_idx: usize,
    pub y0: f32,
    pub y1: f32,
    pub first_sel_idx: usize,
    pub content: MeasuredBlockContent,
}

/// Complete measured timeline ready for viewport-culled painting and host hit/selection queries.
pub(super) struct MeasuredTimeline {
    pub load_older_span: Option<(f32, f32)>,
    pub blocks: Vec<MeasuredBlock>,
    pub block_tops: Vec<(u64, f32)>,
    pub selectable_lines: Vec<ChatSelectableLine>,
    pub content_height: f32,
}

/// Wrap one literal code/output line on grapheme cluster boundaries up to `max_cols`.
pub(super) fn wrap_literal_line(line: &str, max_cols: usize) -> Vec<String> {
    let limit = max_cols.max(1);
    if line.is_empty() {
        return vec![String::new()];
    }
    if display_width(line) <= limit {
        return vec![line.to_owned()];
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cols = 0usize;
    for (cluster, cw) in grapheme_clusters(line) {
        if !cur.is_empty() && cols + cw > limit {
            out.push(std::mem::take(&mut cur));
            cols = 0;
        }
        cur.push_str(cluster);
        cols += cw;
    }
    if !cur.is_empty() || out.is_empty() {
        out.push(cur);
    }
    out
}

fn classify_wrapped_joins<T>(
    raw: &str,
    segments: &[T],
    seg_text: impl Fn(&T) -> &str,
) -> Vec<ChatLineJoin> {
    let mut joins = Vec::with_capacity(segments.len());
    let mut pos = 0usize;
    for (idx, seg) in segments.iter().enumerate() {
        let s = seg_text(seg);
        if idx == 0 {
            joins.push(ChatLineJoin::Newline);
            let skipped = raw[pos..].trim_start();
            let ws_len = raw[pos..].len() - skipped.len();
            if skipped.starts_with(s) {
                pos += ws_len + s.len();
            } else if raw[pos..].starts_with(s) {
                pos += s.len();
            }
            continue;
        }
        let rem = &raw[pos..];
        if !s.is_empty() && rem.starts_with(s) {
            joins.push(ChatLineJoin::None);
            pos += s.len();
        } else {
            let trimmed = rem.trim_start();
            let ws_len = rem.len() - trimmed.len();
            if ws_len > 0 && trimmed.starts_with(s) {
                joins.push(ChatLineJoin::Space);
                pos += ws_len + s.len();
            } else if let Some(found) = rem.find(s) {
                let between = &rem[..found];
                if between.chars().any(char::is_whitespace) {
                    joins.push(ChatLineJoin::Space);
                } else {
                    joins.push(ChatLineJoin::None);
                }
                pos += found + s.len();
            } else {
                joins.push(ChatLineJoin::Space);
            }
        }
    }
    joins
}

fn wrap_capped_literal_lines(
    raw_lines: impl Iterator<Item = impl AsRef<str>>,
    max_cols: usize,
    cap: usize,
) -> (Vec<String>, Vec<ChatLineJoin>) {
    let mut out = Vec::new();
    let mut joins = Vec::new();
    let mut omitted = 0usize;
    for raw in raw_lines {
        let wrapped = wrap_literal_line(raw.as_ref(), max_cols);
        for (seg_idx, seg) in wrapped.into_iter().enumerate() {
            if out.len() < cap {
                out.push(seg);
                joins.push(if seg_idx == 0 {
                    ChatLineJoin::Newline
                } else {
                    ChatLineJoin::None
                });
            } else {
                omitted += 1;
            }
        }
    }
    if omitted > 0 {
        out.push(format!("… (+{omitted} more lines)"));
        joins.push(ChatLineJoin::Newline);
    }
    (out, joins)
}

fn measure_markdown_items(
    text: &str,
    inner_w: f32,
    typo: ChatTypo,
    compact: bool,
) -> Vec<MarkdownItem> {
    let mut scanner = MarkdownBlockScanner::new();
    scanner.push_str(text);
    let events = scanner.finish();

    let base_px = if compact { typo.small_px } else { typo.body_px };
    let base_lh = if compact {
        typo.small_line_h
    } else {
        typo.line_h
    };
    let body_cols = typo.cols_in(inner_w, base_px).max(1);
    let code_inner_w = (inner_w - CODE_PAD_X * 2.0 - 4.0).max(8.0);
    let code_cols = typo.cols_in(code_inner_w, typo.code_px).max(1);
    let code_header_h = (typo.tiny_px + 6.0).max(18.0);
    let quote_inner_w = (inner_w - 14.0).max(8.0);
    let quote_cols = typo.cols_in(quote_inner_w, base_px).max(1);

    let mut items = Vec::with_capacity(events.len());
    let mut next_fence_idx = 0usize;
    for ev in events {
        match ev.block {
            MarkdownBlock::Blank => {
                if !items.is_empty() && !matches!(items.last(), Some(MarkdownItem::Blank { .. })) {
                    items.push(MarkdownItem::Blank {
                        height: (base_lh * 0.42).round().max(4.0),
                    });
                }
            }
            MarkdownBlock::Heading { level, text } => {
                let font_px = if compact {
                    (typo.small_px + 1.0).min(typo.body_px)
                } else {
                    match level {
                        1 => typo.h1_px,
                        2 => typo.h2_px,
                        _ => typo.h3_px,
                    }
                };
                let line_h = (font_px * 1.38).round().max(font_px + 4.0);
                let cols = typo.cols_in(inner_w, font_px).max(1);
                let (plain, styles, links) = parse_rich_inline(&text);
                let lines = wrap_rich_text(&plain, &styles, &links, cols);
                let joins = classify_wrapped_joins(&plain, &lines, |l| l.text.as_str());
                let extra = if level <= 2 && !compact { 5.0 } else { 2.0 };
                let height = lines.len().max(1) as f32 * line_h + extra;
                items.push(MarkdownItem::Heading {
                    level,
                    lines,
                    joins,
                    font_px,
                    line_h,
                    height,
                });
            }
            MarkdownBlock::ParagraphLine(s) => {
                let (plain, styles, links) = parse_rich_inline(&s);
                let lines = wrap_rich_text(&plain, &styles, &links, body_cols);
                let joins = classify_wrapped_joins(&plain, &lines, |l| l.text.as_str());
                let height = lines.len().max(1) as f32 * base_lh;
                items.push(MarkdownItem::Paragraph {
                    lines,
                    joins,
                    font_px: base_px,
                    line_h: base_lh,
                    height,
                });
            }
            MarkdownBlock::CodeBlock { lang, lines } => {
                let fence_idx = next_fence_idx;
                next_fence_idx += 1;
                let raw_code = lines.join("\n");
                let (mut wrapped, mut joins) =
                    wrap_capped_literal_lines(lines.iter(), code_cols, MAX_CODE_BLOCK_LINES);
                if wrapped.is_empty() {
                    wrapped.push(String::new());
                    joins.push(ChatLineJoin::Newline);
                }
                let height = code_header_h
                    + CODE_PAD_Y * 2.0
                    + wrapped.len() as f32 * typo.code_line_h
                    + 4.0;
                items.push(MarkdownItem::CodeBlock {
                    fence_idx,
                    lang,
                    raw_code,
                    lines: wrapped,
                    joins,
                    header_h: code_header_h,
                    height,
                });
            }
            MarkdownBlock::ListItem {
                marker,
                indent,
                text,
            } => {
                let marker_str = match marker {
                    MarkdownListMarker::Bullet => "•".to_owned(),
                    MarkdownListMarker::Checkbox(true) => "[x]".to_owned(),
                    MarkdownListMarker::Checkbox(false) => "[ ]".to_owned(),
                    MarkdownListMarker::Ordered(n) => n,
                };
                let indent_px = f32::from(indent) * 12.0;
                let marker_w = (display_width(&marker_str) as f32 * typo.advance(base_px) + 8.0)
                    .clamp(16.0, 44.0);
                let text_w = (inner_w - indent_px - marker_w).max(8.0);
                let cols = typo.cols_in(text_w, base_px).max(1);
                let (plain, styles, links) = parse_rich_inline(&text);
                let lines = wrap_rich_text(&plain, &styles, &links, cols);
                let joins = classify_wrapped_joins(&plain, &lines, |l| l.text.as_str());
                let height = lines.len().max(1) as f32 * base_lh;
                items.push(MarkdownItem::ListItem {
                    marker: marker_str,
                    indent,
                    lines,
                    joins,
                    font_px: base_px,
                    line_h: base_lh,
                    height,
                });
            }
            MarkdownBlock::Quote { lines: raw_lines } => {
                let mut wrapped = Vec::new();
                let mut joins = Vec::new();
                for rl in raw_lines {
                    let (plain, styles, links) = parse_rich_inline(&rl);
                    let segs = wrap_rich_text(&plain, &styles, &links, quote_cols);
                    joins.extend(classify_wrapped_joins(&plain, &segs, |l| l.text.as_str()));
                    wrapped.extend(segs);
                }
                if wrapped.is_empty() {
                    wrapped.push(StyledLine {
                        text: String::new(),
                        styles: Vec::new(),
                        links: Vec::new(),
                    });
                    joins.push(ChatLineJoin::Newline);
                }
                let height = wrapped.len() as f32 * base_lh + 6.0;
                items.push(MarkdownItem::Quote {
                    lines: wrapped,
                    joins,
                    font_px: base_px,
                    line_h: base_lh,
                    height,
                });
            }
            MarkdownBlock::Table { headers, rows, .. } => {
                let fmt_row = |cells: &[String]| -> String {
                    cells
                        .iter()
                        .map(|c| clean_inline_markdown(c))
                        .collect::<Vec<_>>()
                        .join(" | ")
                };
                let header = fmt_row(&headers);
                let body_rows: Vec<String> = rows.iter().map(|r| fmt_row(r)).collect();
                let row_h = typo.code_line_h + 2.0;
                let height = (1 + body_rows.len()) as f32 * row_h + 6.0;
                items.push(MarkdownItem::Table {
                    header,
                    rows: body_rows,
                    height,
                });
            }
            MarkdownBlock::Rule => {
                items.push(MarkdownItem::Rule { height: 10.0 });
            }
        }
    }
    while matches!(items.last(), Some(MarkdownItem::Blank { .. })) {
        items.pop();
    }
    if items.is_empty() {
        items.push(MarkdownItem::Paragraph {
            lines: vec![StyledLine {
                text: String::new(),
                styles: Vec::new(),
                links: Vec::new(),
            }],
            joins: vec![ChatLineJoin::Newline],
            font_px: base_px,
            line_h: base_lh,
            height: base_lh,
        });
    }
    items
}

fn measure_tool_row(
    item_idx: usize,
    item: &ChatToolItem,
    row_w: f32,
    typo: ChatTypo,
    theme: &ThemeTokens,
    is_copied: bool,
) -> MeasuredToolRow {
    let item_reveal = sanitize_reveal(item.reveal);
    let mut output_lines = Vec::new();
    let mut output_joins = Vec::new();
    let mut full_detail_h = 0.0;
    if item_reveal > REVEAL_MIN_VISIBLE {
        let detail_src = item
            .output
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let d = item.detail.trim();
                (!d.is_empty()).then_some(d)
            });
        if let Some(src) = detail_src {
            let code_w = (row_w - CODE_PAD_X * 2.0 - 8.0).max(8.0);
            let cols = typo.cols_in(code_w, typo.code_px).max(1);
            (output_lines, output_joins) =
                wrap_capped_literal_lines(src.lines(), cols, MAX_TOOL_OUTPUT_LINES);
            if !output_lines.is_empty() {
                full_detail_h =
                    CODE_PAD_Y * 2.0 + output_lines.len() as f32 * typo.code_line_h + 4.0;
            }
        }
    }
    let anim_detail_h = reveal_height(full_detail_h, item_reveal);

    // Compute exact row target/detail layout so painter and selectable_lines agree 100%.
    let st_label = tool_status_label(item.status);
    let st_w = (theme.text_width(st_label, typo.tiny_px) + 10.0).clamp(26.0, 44.0);
    let mut text_right = row_w - 6.0;
    if text_right - st_w >= 17.0 + 16.0 {
        text_right -= st_w + 6.0;
    }
    if item.expanded {
        let chip_w = copy_chip_width(is_copied, typo, theme);
        if text_right - 17.0 >= chip_w + 48.0 {
            text_right -= chip_w + 6.0;
        }
    }
    let avail = (text_right - 17.0).max(0.0);
    let target_str = if item.target.trim().is_empty() {
        item.name.trim()
    } else {
        item.target.trim()
    };
    let detail_str = item.detail.trim();
    let (display_target, display_detail, row_selectable_text) =
        if !detail_str.is_empty() && avail >= 120.0 {
            let target_lim = (avail * 0.62).max(8.0);
            let fitted_target = theme
                .fit(target_str, target_lim, typo.small_px)
                .into_owned();
            let used_w = (display_width(&fitted_target) + 2) as f32 * typo.advance(typo.small_px);
            let detail_avail = (avail - used_w).max(0.0);
            if detail_avail > 10.0 {
                let fitted_detail = theme
                    .fit(detail_str, detail_avail, typo.small_px)
                    .into_owned();
                let combined = format!("{fitted_target}  {fitted_detail}");
                (fitted_target, Some(fitted_detail), combined)
            } else {
                let full_target = theme.fit(target_str, avail, typo.small_px).into_owned();
                (full_target.clone(), None, full_target)
            }
        } else {
            let full_target = if avail > 0.0 {
                theme.fit(target_str, avail, typo.small_px).into_owned()
            } else {
                target_str.to_owned()
            };
            (full_target.clone(), None, full_target)
        };

    MeasuredToolRow {
        item_idx,
        output_lines,
        output_joins,
        row_h: TOOL_ROW_H,
        full_detail_h,
        anim_detail_h,
        item_reveal,
        display_target,
        display_detail,
        row_selectable_text,
        row_text_avail_w: avail,
    }
}

fn measure_block(
    block: &ChatBlock,
    card_w: f32,
    typo: ChatTypo,
    theme: &ThemeTokens,
    copied_hit: Option<&str>,
) -> (f32, MeasuredBlockContent) {
    let inner_w = (card_w - CARD_PAD_X * 2.0).max(8.0);
    match &block.kind {
        ChatBlockKind::User {
            text, role, reveal, ..
        } => match role {
            ChatPromptRole::Human | ChatPromptRole::Peer { .. } => {
                let user_inner_w = (card_w - CARD_PAD_X * 2.0 - 5.0).max(8.0);
                let items = measure_markdown_items(text, user_inner_w, typo, false);
                let body_h: f32 = items.iter().map(MarkdownItem::height).sum();
                let h = CARD_PAD_Y * 2.0 + META_ROW_H + META_GAP + body_h;
                (h, MeasuredBlockContent::User { items })
            }
            ChatPromptRole::TaskNotification { summary } | ChatPromptRole::System { summary } => {
                let r = sanitize_reveal(*reveal);
                let preview = if summary.trim().is_empty() {
                    text.lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .unwrap_or("")
                        .to_owned()
                } else {
                    summary.trim().to_owned()
                };
                if r > REVEAL_MIN_VISIBLE && !text.trim().is_empty() {
                    let body_w = (card_w - CARD_PAD_X * 2.0 - 10.0).max(8.0);
                    let items = measure_markdown_items(text, body_w, typo, true);
                    let items_h: f32 = items.iter().map(MarkdownItem::height).sum();
                    let full_body_h = 4.0 + items_h + 6.0;
                    let anim_body_h = reveal_height(full_body_h, r);
                    (
                        TOOL_HEADER_H + anim_body_h,
                        MeasuredBlockContent::CollapsibleUser {
                            summary: preview,
                            items,
                            full_body_h,
                            anim_body_h,
                            reveal: r,
                        },
                    )
                } else {
                    (
                        TOOL_HEADER_H,
                        MeasuredBlockContent::CollapsibleUser {
                            summary: preview,
                            items: Vec::new(),
                            full_body_h: 0.0,
                            anim_body_h: 0.0,
                            reveal: r,
                        },
                    )
                }
            }
        },
        ChatBlockKind::Assistant { text } => {
            let items = measure_markdown_items(text, inner_w, typo, false);
            let body_h: f32 = items.iter().map(MarkdownItem::height).sum();
            let h = CARD_PAD_Y * 2.0 + META_ROW_H + META_GAP + body_h;
            (h, MeasuredBlockContent::Assistant { items })
        }
        ChatBlockKind::Thinking { text, reveal, .. } => {
            let line_count = text.lines().count();
            let r = sanitize_reveal(*reveal);
            if r > REVEAL_MIN_VISIBLE {
                let think_w = (inner_w - 10.0).max(8.0);
                let cols = typo.cols_in(think_w, typo.small_px).max(1);
                let mut wrapped = Vec::new();
                let mut line_joins = Vec::new();
                let mut omitted = 0usize;
                for raw in text.lines() {
                    let segs = if raw.trim().is_empty() {
                        vec![String::new()]
                    } else {
                        wrap_chars(raw, cols)
                    };
                    let seg_joins = classify_wrapped_joins(raw, &segs, String::as_str);
                    for (seg, join) in segs.into_iter().zip(seg_joins) {
                        if wrapped.len() < MAX_THINKING_LINES {
                            wrapped.push(seg);
                            line_joins.push(join);
                        } else {
                            omitted += 1;
                        }
                    }
                }
                if omitted > 0 {
                    wrapped.push(format!("… (+{omitted} more lines)"));
                    line_joins.push(ChatLineJoin::Newline);
                }
                let full_body_h = if wrapped.is_empty() {
                    0.0
                } else {
                    4.0 + wrapped.len() as f32 * typo.small_line_h + 6.0
                };
                let anim_body_h = reveal_height(full_body_h, r);
                (
                    TOOL_HEADER_H + anim_body_h,
                    MeasuredBlockContent::Thinking {
                        line_count,
                        lines: wrapped,
                        line_joins,
                        full_body_h,
                        anim_body_h,
                        reveal: r,
                    },
                )
            } else {
                (
                    TOOL_HEADER_H,
                    MeasuredBlockContent::Thinking {
                        line_count,
                        lines: Vec::new(),
                        line_joins: Vec::new(),
                        full_body_h: 0.0,
                        anim_body_h: 0.0,
                        reveal: r,
                    },
                )
            }
        }
        ChatBlockKind::ToolGroup { calls, reveal, .. } => {
            let r = sanitize_reveal(*reveal);
            if r > REVEAL_MIN_VISIBLE && !calls.is_empty() {
                let row_inner_w = (card_w - CARD_PAD_X * 2.0).max(8.0);
                let mut rows = Vec::with_capacity(calls.len());
                let mut rows_h = 4.0_f32;
                for (idx, call) in calls.iter().enumerate() {
                    let call_copy_id =
                        format!("{}{}:{idx}", super::CHAT_COPY_CALL_HIT_PREFIX, block.id);
                    let is_copied = copied_hit == Some(call_copy_id.as_str());
                    let mr = measure_tool_row(idx, call, row_inner_w, typo, theme, is_copied);
                    rows_h += mr.row_h + mr.anim_detail_h;
                    if idx + 1 < calls.len() {
                        rows_h += TOOL_ROW_GAP;
                    }
                    rows.push(mr);
                }
                rows_h += 6.0;
                let anim_body_h = reveal_height(rows_h, r);
                (
                    TOOL_HEADER_H + anim_body_h,
                    MeasuredBlockContent::ToolGroup {
                        rows,
                        anim_body_h,
                        reveal: r,
                    },
                )
            } else {
                (
                    TOOL_HEADER_H,
                    MeasuredBlockContent::ToolGroup {
                        rows: Vec::new(),
                        anim_body_h: 0.0,
                        reveal: r,
                    },
                )
            }
        }
        ChatBlockKind::Notice { text } => (
            NOTICE_H,
            MeasuredBlockContent::Notice {
                label: text.trim().to_owned(),
            },
        ),
    }
}

fn push_markdown_selectable_lines(
    out: &mut Vec<ChatSelectableLine>,
    block_id: u64,
    line_idx: &mut usize,
    origin: [f32; 2],
    tw: f32,
    items: &[MarkdownItem],
    typo: ChatTypo,
) {
    let tx = origin[0];
    let mut cy = origin[1];
    for item in items {
        let ih = item.height();
        match item {
            MarkdownItem::Blank { .. } | MarkdownItem::Rule { .. } => {}
            MarkdownItem::Heading {
                lines,
                joins,
                font_px,
                line_h,
                ..
            } => {
                let adv = typo.advance(*font_px);
                let mut ly = cy;
                for (i, line) in lines.iter().enumerate() {
                    out.push(ChatSelectableLine {
                        block_id,
                        line_idx: *line_idx,
                        content_y: ly,
                        x: tx,
                        width: tw,
                        height: *line_h,
                        font_px: *font_px,
                        char_advance: adv,
                        text: line.text.clone(),
                        join_prev: joins.get(i).copied().unwrap_or(ChatLineJoin::Newline),
                    });
                    *line_idx += 1;
                    ly += *line_h;
                }
            }
            MarkdownItem::Paragraph {
                lines,
                joins,
                font_px,
                line_h,
                ..
            } => {
                let adv = typo.advance(*font_px);
                let mut ly = cy;
                for (i, line) in lines.iter().enumerate() {
                    out.push(ChatSelectableLine {
                        block_id,
                        line_idx: *line_idx,
                        content_y: ly,
                        x: tx,
                        width: tw,
                        height: *line_h,
                        font_px: *font_px,
                        char_advance: adv,
                        text: line.text.clone(),
                        join_prev: joins.get(i).copied().unwrap_or(ChatLineJoin::Newline),
                    });
                    *line_idx += 1;
                    ly += *line_h;
                }
            }
            MarkdownItem::CodeBlock {
                lines,
                joins,
                header_h,
                ..
            } => {
                let box_y = cy + 2.0;
                let code_x = tx + CODE_PAD_X + 2.0;
                let code_w = (tw - CODE_PAD_X * 2.0 - 2.0).max(0.0);
                let adv = typo.advance(typo.code_px);
                let mut ly = box_y + *header_h + CODE_PAD_Y;
                for (i, code_line) in lines.iter().enumerate() {
                    out.push(ChatSelectableLine {
                        block_id,
                        line_idx: *line_idx,
                        content_y: ly,
                        x: code_x,
                        width: code_w,
                        height: typo.code_line_h,
                        font_px: typo.code_px,
                        char_advance: adv,
                        text: code_line.clone(),
                        join_prev: joins.get(i).copied().unwrap_or(ChatLineJoin::Newline),
                    });
                    *line_idx += 1;
                    ly += typo.code_line_h;
                }
            }
            MarkdownItem::ListItem {
                marker,
                indent,
                lines,
                joins,
                font_px,
                line_h,
                ..
            } => {
                let indent_px = f32::from(*indent) * 12.0;
                let marker_w =
                    (display_width(marker) as f32 * typo.advance(*font_px) + 8.0).clamp(16.0, 44.0);
                let body_x = tx + indent_px + marker_w;
                let body_w = (tx + tw - body_x).max(0.0);
                let adv = typo.advance(*font_px);
                let mut ly = cy;
                for (i, line) in lines.iter().enumerate() {
                    out.push(ChatSelectableLine {
                        block_id,
                        line_idx: *line_idx,
                        content_y: ly,
                        x: body_x,
                        width: body_w,
                        height: *line_h,
                        font_px: *font_px,
                        char_advance: adv,
                        text: line.text.clone(),
                        join_prev: joins.get(i).copied().unwrap_or(ChatLineJoin::Newline),
                    });
                    *line_idx += 1;
                    ly += *line_h;
                }
            }
            MarkdownItem::Quote {
                lines,
                joins,
                font_px,
                line_h,
                ..
            } => {
                let qx = tx + 10.0;
                let qw = (tw - 14.0).max(0.0);
                let adv = typo.advance(*font_px);
                let mut ly = cy + 3.0;
                for (i, line) in lines.iter().enumerate() {
                    out.push(ChatSelectableLine {
                        block_id,
                        line_idx: *line_idx,
                        content_y: ly,
                        x: qx,
                        width: qw,
                        height: *line_h,
                        font_px: *font_px,
                        char_advance: adv,
                        text: line.text.clone(),
                        join_prev: joins.get(i).copied().unwrap_or(ChatLineJoin::Newline),
                    });
                    *line_idx += 1;
                    ly += *line_h;
                }
            }
            MarkdownItem::Table { header, rows, .. } => {
                let row_h = typo.code_line_h + 2.0;
                let adv = typo.advance(typo.code_px);
                let x = tx + 6.0;
                let w = (tw - 12.0).max(0.0);
                let mut ly = cy + 3.0;
                out.push(ChatSelectableLine {
                    block_id,
                    line_idx: *line_idx,
                    content_y: ly,
                    x,
                    width: w,
                    height: row_h,
                    font_px: typo.code_px,
                    char_advance: adv,
                    text: header.clone(),
                    join_prev: ChatLineJoin::Newline,
                });
                *line_idx += 1;
                ly += row_h;
                for row in rows {
                    out.push(ChatSelectableLine {
                        block_id,
                        line_idx: *line_idx,
                        content_y: ly,
                        x,
                        width: w,
                        height: row_h,
                        font_px: typo.code_px,
                        char_advance: adv,
                        text: row.clone(),
                        join_prev: ChatLineJoin::Newline,
                    });
                    *line_idx += 1;
                    ly += row_h;
                }
            }
        }
        cy += ih;
    }
}

fn collect_block_selectable_lines(
    out: &mut Vec<ChatSelectableLine>,
    block_id: u64,
    geom: &ChatChromeGeom,
    y0: f32,
    content: &MeasuredBlockContent,
    typo: ChatTypo,
    theme: &ThemeTokens,
) {
    let card_x = geom.card_x;
    let card_w = geom.card_w;
    let mut line_idx = 0usize;
    match content {
        MeasuredBlockContent::User { items } => {
            let tx = card_x + CARD_PAD_X + 5.0;
            let tw = (card_w - CARD_PAD_X * 2.0 - 5.0).max(0.0);
            let cy = y0 + CARD_PAD_Y + META_ROW_H + META_GAP;
            push_markdown_selectable_lines(out, block_id, &mut line_idx, [tx, cy], tw, items, typo);
        }
        MeasuredBlockContent::CollapsibleUser {
            items, anim_body_h, ..
        } => {
            if *anim_body_h > 0.0 && !items.is_empty() {
                let tx = card_x + CARD_PAD_X + 10.0;
                let tw = (card_w - CARD_PAD_X * 2.0 - 10.0).max(0.0);
                let cy = y0 + TOOL_HEADER_H + 4.0;
                push_markdown_selectable_lines(
                    out,
                    block_id,
                    &mut line_idx,
                    [tx, cy],
                    tw,
                    items,
                    typo,
                );
            }
        }
        MeasuredBlockContent::Assistant { items } => {
            let tx = card_x + CARD_PAD_X;
            let tw = (card_w - CARD_PAD_X * 2.0).max(0.0);
            let cy = y0 + CARD_PAD_Y + META_ROW_H + META_GAP;
            push_markdown_selectable_lines(out, block_id, &mut line_idx, [tx, cy], tw, items, typo);
        }
        MeasuredBlockContent::Thinking {
            lines,
            line_joins,
            anim_body_h,
            ..
        } => {
            if *anim_body_h > 0.0 && !lines.is_empty() {
                let tx = card_x + CARD_PAD_X + 10.0;
                let tw = (card_w - CARD_PAD_X * 2.0 - 10.0).max(0.0);
                let adv = typo.advance(typo.small_px);
                let mut ly = y0 + TOOL_HEADER_H + 4.0;
                for (i, line) in lines.iter().enumerate() {
                    out.push(ChatSelectableLine {
                        block_id,
                        line_idx,
                        content_y: ly,
                        x: tx,
                        width: tw,
                        height: typo.small_line_h,
                        font_px: typo.small_px,
                        char_advance: adv,
                        text: line.clone(),
                        join_prev: line_joins.get(i).copied().unwrap_or(ChatLineJoin::Newline),
                    });
                    line_idx += 1;
                    ly += typo.small_line_h;
                }
            }
        }
        MeasuredBlockContent::ToolGroup {
            rows, anim_body_h, ..
        } => {
            if *anim_body_h > 0.0 && !rows.is_empty() {
                let row_x = card_x + CARD_PAD_X;
                let row_w = (card_w - CARD_PAD_X * 2.0).max(0.0);
                let text_x = row_x + 17.0;
                let row_adv = typo.advance(typo.small_px);
                let code_adv = typo.advance(typo.code_px);
                let mut cy = y0 + TOOL_HEADER_H + 4.0;
                for (ri, mr) in rows.iter().enumerate() {
                    out.push(ChatSelectableLine {
                        block_id,
                        line_idx,
                        content_y: cy,
                        x: text_x,
                        width: mr.row_text_avail_w,
                        height: mr.row_h,
                        font_px: typo.small_px,
                        char_advance: row_adv,
                        text: mr.row_selectable_text.clone(),
                        join_prev: ChatLineJoin::Newline,
                    });
                    line_idx += 1;
                    cy += mr.row_h;

                    if mr.anim_detail_h > 0.0 && !mr.output_lines.is_empty() {
                        let ox = row_x + 4.0 + CODE_PAD_X;
                        let ow = ((row_w - 8.0).max(4.0) - CODE_PAD_X * 2.0).max(0.0);
                        let mut ly = cy + 2.0 + CODE_PAD_Y;
                        for (oi, oline) in mr.output_lines.iter().enumerate() {
                            out.push(ChatSelectableLine {
                                block_id,
                                line_idx,
                                content_y: ly,
                                x: ox,
                                width: ow,
                                height: typo.code_line_h,
                                font_px: typo.code_px,
                                char_advance: code_adv,
                                text: oline.clone(),
                                join_prev: mr
                                    .output_joins
                                    .get(oi)
                                    .copied()
                                    .unwrap_or(ChatLineJoin::Newline),
                            });
                            line_idx += 1;
                            ly += typo.code_line_h;
                        }
                        cy += mr.anim_detail_h;
                    }
                    if ri + 1 < rows.len() {
                        cy += TOOL_ROW_GAP;
                    }
                }
            }
        }
        MeasuredBlockContent::Notice { label } => {
            if !label.is_empty() && card_w > 0.0 {
                let min_pill = card_w.min(36.0);
                let pill_w = (theme.text_width(label, typo.tiny_px) + 18.0)
                    .min(card_w)
                    .max(min_pill);
                let pill_x = card_x + ((card_w - pill_w) * 0.5).max(0.0);
                let avail = (pill_w - 12.0).max(0.0);
                let fitted = theme.fit(label, avail, typo.tiny_px);
                let tw = theme.text_width(&fitted, typo.tiny_px).min(avail);
                let tx = pill_x + 6.0 + ((avail - tw) * 0.5).max(0.0);
                out.push(ChatSelectableLine {
                    block_id,
                    line_idx,
                    content_y: y0,
                    x: tx,
                    width: avail,
                    height: NOTICE_H,
                    font_px: typo.tiny_px,
                    char_advance: typo.advance(typo.tiny_px),
                    text: fitted.into_owned(),
                    join_prev: ChatLineJoin::Newline,
                });
            }
        }
    }
}

pub(super) fn measure_timeline(
    model: &AgentChatModel<'_>,
    geom: &ChatChromeGeom,
    typo: ChatTypo,
    theme: &ThemeTokens,
) -> MeasuredTimeline {
    let mut y = LIST_PAD_TOP;
    let load_older_span = if model.has_older_history {
        let span = (y, y + LOAD_OLDER_H);
        y += LOAD_OLDER_H + BLOCK_GAP;
        Some(span)
    } else {
        None
    };

    let mut blocks = Vec::with_capacity(model.blocks.len());
    let mut block_tops = Vec::with_capacity(model.blocks.len());
    let mut selectable_lines = Vec::with_capacity(model.blocks.len() * 4);

    for (idx, block) in model.blocks.iter().enumerate() {
        let (h, content) = measure_block(block, geom.card_w, typo, theme, model.copied_hit);
        let y0 = y;
        let y1 = y0 + h;
        let first_sel_idx = selectable_lines.len();
        collect_block_selectable_lines(
            &mut selectable_lines,
            block.id,
            geom,
            y0,
            &content,
            typo,
            theme,
        );
        block_tops.push((block.id, y0));
        blocks.push(MeasuredBlock {
            block_idx: idx,
            y0,
            y1,
            first_sel_idx,
            content,
        });
        y = y1 + BLOCK_GAP;
    }

    let content_height = if blocks.is_empty() && load_older_span.is_none() {
        (LIST_PAD_TOP + typo.line_h + LIST_PAD_BOTTOM).max(40.0)
    } else {
        (y - BLOCK_GAP + LIST_PAD_BOTTOM).max(0.0)
    };

    MeasuredTimeline {
        load_older_span,
        blocks,
        block_tops,
        selectable_lines,
        content_height,
    }
}
