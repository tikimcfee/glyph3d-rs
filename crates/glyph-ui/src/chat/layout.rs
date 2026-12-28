//! Vertical chrome partitioning and timeline block measurement for the native Agent Chat view.

use super::{AgentChatModel, ChatBlock, ChatBlockKind, ChatToolItem};
use crate::display_width::{display_width, grapheme_clusters};
use crate::layout::clean_non_neg;
use crate::markdown::{
    autolinks_char_spans, clean_inline_markdown, parse_rich_inline, wrap_chars, wrap_rich_text,
    MarkdownBlock, MarkdownBlockScanner, MarkdownListMarker, StyledLine,
};
use crate::scroll::SCROLLBAR_GUTTER_PX;
use crate::theme::ThemeTokens;

pub(super) const HEADER_H: f32 = 34.0;
pub(super) const FILTER_H: f32 = 28.0;
pub(super) const SEARCH_H: f32 = 32.0;
pub(super) const WAITING_H: f32 = 28.0;
pub(super) const COMPOSER_BASE_H: f32 = 46.0;
pub(super) const COMPOSER_ERROR_H: f32 = 16.0;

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

const MAX_CODE_BLOCK_LINES: usize = 120;
const MAX_TOOL_OUTPUT_LINES: usize = 24;
const MAX_THINKING_LINES: usize = 80;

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

impl ChatChromeGeom {
    pub(super) fn compute(model: &AgentChatModel<'_>, width: f32, height: f32) -> Self {
        let w = clean_non_neg(width);
        let h = clean_non_neg(height);

        let has_error = model.composer_error.is_some_and(|e| !e.trim().is_empty());
        let want_composer_h = COMPOSER_BASE_H + if has_error { COMPOSER_ERROR_H } else { 0.0 };
        let composer_h = if h >= want_composer_h + 24.0 {
            want_composer_h
        } else if h >= 32.0 {
            let min_h = 24.0_f32.min(want_composer_h);
            (h * 0.45).clamp(min_h, want_composer_h)
        } else {
            0.0
        };
        let composer_y = (h - composer_h).max(0.0);
        let composer_rect = [0.0, composer_y, w, composer_h];

        let mut top_y = 0.0_f32;
        let min_list_h = 24.0_f32;

        let header_rect = if composer_y - top_y >= HEADER_H + min_list_h {
            let r = [0.0, top_y, w, HEADER_H];
            top_y += HEADER_H;
            Some(r)
        } else if composer_y - top_y >= 24.0 && h >= 56.0 {
            let hh = (composer_y - top_y).min(HEADER_H);
            let r = [0.0, top_y, w, hh];
            top_y += hh;
            Some(r)
        } else {
            None
        };

        let filter_rect =
            if !model.filters.is_empty() && composer_y - top_y >= FILTER_H + min_list_h {
                let r = [0.0, top_y, w, FILTER_H];
                top_y += FILTER_H;
                Some(r)
            } else {
                None
            };

        let search_rect = if model.search_open && composer_y - top_y >= SEARCH_H + min_list_h {
            let r = [0.0, top_y, w, SEARCH_H];
            top_y += SEARCH_H;
            Some(r)
        } else {
            None
        };

        let has_waiting = model
            .waiting_hint
            .is_some_and(|hint| !hint.trim().is_empty());
        let waiting_rect = if has_waiting && composer_y - top_y >= WAITING_H + min_list_h {
            let r = [0.0, top_y, w, WAITING_H];
            top_y += WAITING_H;
            Some(r)
        } else {
            None
        };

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

        Self {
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
        }
    }
}

/// One pre-measured visual element inside an Assistant Markdown card.
pub(super) enum AssistantItem {
    Heading {
        level: u8,
        lines: Vec<StyledLine>,
        font_px: f32,
        line_h: f32,
        height: f32,
    },
    Paragraph {
        lines: Vec<StyledLine>,
        height: f32,
    },
    CodeBlock {
        lang: String,
        lines: Vec<String>,
        height: f32,
    },
    ListItem {
        marker: String,
        indent: u8,
        lines: Vec<StyledLine>,
        height: f32,
    },
    Quote {
        lines: Vec<StyledLine>,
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

impl AssistantItem {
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
}

/// Pre-measured expanded tool call item inside a [`ChatBlockKind::ToolGroup`].
pub(super) struct MeasuredToolRow {
    pub item_idx: usize,
    pub output_lines: Vec<String>,
    pub row_h: f32,
    pub output_h: f32,
}

/// Pre-measured variant payload for one timeline card.
pub(super) enum MeasuredBlockContent {
    User {
        lines: Vec<StyledLine>,
    },
    Assistant {
        items: Vec<AssistantItem>,
    },
    Thinking {
        line_count: usize,
        lines: Vec<String>,
    },
    ToolGroup {
        rows: Vec<MeasuredToolRow>,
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
    pub content: MeasuredBlockContent,
}

/// Complete measured timeline ready for viewport-culled painting.
pub(super) struct MeasuredTimeline {
    pub load_older_span: Option<(f32, f32)>,
    pub blocks: Vec<MeasuredBlock>,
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

fn wrap_capped_literal_lines(
    raw_lines: impl Iterator<Item = impl AsRef<str>>,
    max_cols: usize,
    cap: usize,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut omitted = 0usize;
    for raw in raw_lines {
        let wrapped = wrap_literal_line(raw.as_ref(), max_cols);
        for seg in wrapped {
            if out.len() < cap {
                out.push(seg);
            } else {
                omitted += 1;
            }
        }
    }
    if omitted > 0 {
        out.push(format!("… (+{omitted} more lines)"));
    }
    out
}

fn measure_assistant_markdown(text: &str, inner_w: f32, typo: ChatTypo) -> Vec<AssistantItem> {
    let mut scanner = MarkdownBlockScanner::new();
    scanner.push_str(text);
    let events = scanner.finish();
    let body_cols = typo.cols_in(inner_w, typo.body_px).max(1);
    let code_inner_w = (inner_w - CODE_PAD_X * 2.0 - 4.0).max(8.0);
    let code_cols = typo.cols_in(code_inner_w, typo.code_px).max(1);
    let quote_inner_w = (inner_w - 14.0).max(8.0);
    let quote_cols = typo.cols_in(quote_inner_w, typo.body_px).max(1);

    let mut items = Vec::with_capacity(events.len());
    for ev in events {
        match ev.block {
            MarkdownBlock::Blank => {
                if !items.is_empty() && !matches!(items.last(), Some(AssistantItem::Blank { .. })) {
                    items.push(AssistantItem::Blank {
                        height: (typo.line_h * 0.42).round().max(4.0),
                    });
                }
            }
            MarkdownBlock::Heading { level, text } => {
                let font_px = match level {
                    1 => typo.h1_px,
                    2 => typo.h2_px,
                    _ => typo.h3_px,
                };
                let line_h = (font_px * 1.38).round().max(font_px + 4.0);
                let cols = typo.cols_in(inner_w, font_px).max(1);
                let (plain, styles, links) = parse_rich_inline(&text);
                let lines = wrap_rich_text(&plain, &styles, &links, cols);
                let extra = if level <= 2 { 5.0 } else { 2.0 };
                let height = lines.len().max(1) as f32 * line_h + extra;
                items.push(AssistantItem::Heading {
                    level,
                    lines,
                    font_px,
                    line_h,
                    height,
                });
            }
            MarkdownBlock::ParagraphLine(s) => {
                let (plain, styles, links) = parse_rich_inline(&s);
                let lines = wrap_rich_text(&plain, &styles, &links, body_cols);
                let height = lines.len().max(1) as f32 * typo.line_h;
                items.push(AssistantItem::Paragraph { lines, height });
            }
            MarkdownBlock::CodeBlock { lang, lines } => {
                let mut wrapped =
                    wrap_capped_literal_lines(lines.iter(), code_cols, MAX_CODE_BLOCK_LINES);
                if wrapped.is_empty() {
                    wrapped.push(String::new());
                }
                let lang_h = if lang.is_empty() {
                    0.0
                } else {
                    typo.tiny_px + 4.0
                };
                let height =
                    CODE_PAD_Y * 2.0 + lang_h + wrapped.len() as f32 * typo.code_line_h + 4.0;
                items.push(AssistantItem::CodeBlock {
                    lang,
                    lines: wrapped,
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
                let marker_w = (display_width(&marker_str) as f32 * typo.advance(typo.body_px)
                    + 8.0)
                    .clamp(16.0, 44.0);
                let text_w = (inner_w - indent_px - marker_w).max(8.0);
                let cols = typo.cols_in(text_w, typo.body_px).max(1);
                let (plain, styles, links) = parse_rich_inline(&text);
                let lines = wrap_rich_text(&plain, &styles, &links, cols);
                let height = lines.len().max(1) as f32 * typo.line_h;
                items.push(AssistantItem::ListItem {
                    marker: marker_str,
                    indent,
                    lines,
                    height,
                });
            }
            MarkdownBlock::Quote { lines: raw_lines } => {
                let mut wrapped = Vec::new();
                for rl in raw_lines {
                    let (plain, styles, links) = parse_rich_inline(&rl);
                    wrapped.extend(wrap_rich_text(&plain, &styles, &links, quote_cols));
                }
                if wrapped.is_empty() {
                    wrapped.push(StyledLine {
                        text: String::new(),
                        styles: Vec::new(),
                        links: Vec::new(),
                    });
                }
                let height = wrapped.len() as f32 * typo.line_h + 6.0;
                items.push(AssistantItem::Quote {
                    lines: wrapped,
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
                items.push(AssistantItem::Table {
                    header,
                    rows: body_rows,
                    height,
                });
            }
            MarkdownBlock::Rule => {
                items.push(AssistantItem::Rule { height: 10.0 });
            }
        }
    }
    while matches!(items.last(), Some(AssistantItem::Blank { .. })) {
        items.pop();
    }
    if items.is_empty() {
        items.push(AssistantItem::Paragraph {
            lines: vec![StyledLine {
                text: String::new(),
                styles: Vec::new(),
                links: Vec::new(),
            }],
            height: typo.line_h,
        });
    }
    items
}

fn measure_tool_row(
    item_idx: usize,
    item: &ChatToolItem,
    inner_w: f32,
    typo: ChatTypo,
) -> MeasuredToolRow {
    let mut output_lines = Vec::new();
    let mut output_h = 0.0;
    if item.expanded {
        if let Some(out) = item.output.as_deref() {
            if !out.is_empty() {
                let code_w = (inner_w - CODE_PAD_X * 2.0 - 8.0).max(8.0);
                let cols = typo.cols_in(code_w, typo.code_px).max(1);
                output_lines = wrap_capped_literal_lines(out.lines(), cols, MAX_TOOL_OUTPUT_LINES);
                if !output_lines.is_empty() {
                    output_h =
                        CODE_PAD_Y * 2.0 + output_lines.len() as f32 * typo.code_line_h + 4.0;
                }
            }
        }
    }
    MeasuredToolRow {
        item_idx,
        output_lines,
        row_h: TOOL_ROW_H,
        output_h,
    }
}

fn measure_block(block: &ChatBlock, card_w: f32, typo: ChatTypo) -> (f32, MeasuredBlockContent) {
    let inner_w = (card_w - CARD_PAD_X * 2.0).max(8.0);
    match &block.kind {
        ChatBlockKind::User { text, .. } => {
            let user_inner_w = (inner_w - 6.0).max(8.0);
            let cols = typo.cols_in(user_inner_w, typo.body_px).max(1);
            let mut lines = Vec::new();
            for raw_line in text.split('\n') {
                if raw_line.is_empty() {
                    lines.push(StyledLine {
                        text: String::new(),
                        styles: Vec::new(),
                        links: Vec::new(),
                    });
                } else {
                    let links = autolinks_char_spans(raw_line);
                    lines.extend(wrap_rich_text(raw_line, &[], &links, cols));
                }
            }
            if lines.is_empty() {
                lines.push(StyledLine {
                    text: String::new(),
                    styles: Vec::new(),
                    links: Vec::new(),
                });
            }
            let h = CARD_PAD_Y * 2.0 + META_ROW_H + META_GAP + lines.len() as f32 * typo.line_h;
            (h, MeasuredBlockContent::User { lines })
        }
        ChatBlockKind::Assistant { text } => {
            let items = measure_assistant_markdown(text, inner_w, typo);
            let body_h: f32 = items.iter().map(AssistantItem::height).sum();
            let h = CARD_PAD_Y * 2.0 + META_ROW_H + META_GAP + body_h;
            (h, MeasuredBlockContent::Assistant { items })
        }
        ChatBlockKind::Thinking { text, expanded } => {
            let line_count = text.lines().count();
            if *expanded {
                let think_w = (inner_w - 10.0).max(8.0);
                let cols = typo.cols_in(think_w, typo.small_px).max(1);
                let mut wrapped = Vec::new();
                let mut omitted = 0usize;
                for raw in text.lines() {
                    let segs = if raw.trim().is_empty() {
                        vec![String::new()]
                    } else {
                        wrap_chars(raw, cols)
                    };
                    for seg in segs {
                        if wrapped.len() < MAX_THINKING_LINES {
                            wrapped.push(seg);
                        } else {
                            omitted += 1;
                        }
                    }
                }
                if omitted > 0 {
                    wrapped.push(format!("… (+{omitted} more lines)"));
                }
                let body_h = if wrapped.is_empty() {
                    0.0
                } else {
                    4.0 + wrapped.len() as f32 * typo.small_line_h + 6.0
                };
                let h = TOOL_HEADER_H + body_h;
                (
                    h,
                    MeasuredBlockContent::Thinking {
                        line_count,
                        lines: wrapped,
                    },
                )
            } else {
                (
                    TOOL_HEADER_H,
                    MeasuredBlockContent::Thinking {
                        line_count,
                        lines: Vec::new(),
                    },
                )
            }
        }
        ChatBlockKind::ToolGroup {
            calls, expanded, ..
        } => {
            if *expanded && !calls.is_empty() {
                let row_inner_w = (card_w - CARD_PAD_X * 2.0).max(8.0);
                let mut rows = Vec::with_capacity(calls.len());
                let mut rows_h = 4.0_f32;
                for (idx, call) in calls.iter().enumerate() {
                    let mr = measure_tool_row(idx, call, row_inner_w, typo);
                    rows_h += mr.row_h + mr.output_h;
                    if idx + 1 < calls.len() {
                        rows_h += TOOL_ROW_GAP;
                    }
                    rows.push(mr);
                }
                rows_h += 6.0;
                (
                    TOOL_HEADER_H + rows_h,
                    MeasuredBlockContent::ToolGroup { rows },
                )
            } else {
                (
                    TOOL_HEADER_H,
                    MeasuredBlockContent::ToolGroup { rows: Vec::new() },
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

pub(super) fn measure_timeline(
    model: &AgentChatModel<'_>,
    geom: &ChatChromeGeom,
    typo: ChatTypo,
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
    for (idx, block) in model.blocks.iter().enumerate() {
        let (h, content) = measure_block(block, geom.card_w, typo);
        let y0 = y;
        let y1 = y0 + h;
        blocks.push(MeasuredBlock {
            block_idx: idx,
            y0,
            y1,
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
        content_height,
    }
}
