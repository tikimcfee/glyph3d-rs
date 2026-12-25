//! Guide section parser and visual line layout for Markdown guides, snippets, and numbered
//! plain-text documents.

use super::blocks::MarkdownBlockScanner;
use super::inline::{autolinks_char_spans, clean_inline_markdown, parse_rich_inline};
use super::types::{
    DocumentMode, GuideBlock, GuideDisplayLine, GuideLineKind, GuideSection, MarkdownBlock,
    MarkdownBlockEvent, MarkdownListMarker, WrappedLinkSpan,
};
use super::wrap::{wrap_chars, wrap_literal_line_with_links, wrap_text_with_links};
use crate::display_width::display_width;
use crate::layout::clean_non_neg;

/// Convert a heading title into a stable lowercase ASCII slug (`"Overview & Groups"` ->
/// `"overview-groups"`).
#[must_use]
pub fn slugify_heading(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut prev_dash = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "section".to_owned()
    } else {
        out
    }
}

/// Accumulates top-level (`## `) [`GuideSection`]s and pending paragraph lines while consuming
/// [`MarkdownBlockEvent`]s.
struct GuideSectionBuilder {
    has_h2: bool,
    sections: Vec<GuideSection>,
    current: Option<GuideSection>,
    paragraph_buf: Vec<String>,
}

impl GuideSectionBuilder {
    fn new(has_h2: bool) -> Self {
        Self {
            has_h2,
            sections: Vec::new(),
            current: None,
            paragraph_buf: Vec::new(),
        }
    }

    fn ensure_section(&mut self) -> &mut GuideSection {
        self.current.get_or_insert_with(|| GuideSection {
            id: "overview".to_owned(),
            title: "Overview".to_owned(),
            blocks: Vec::new(),
            block_links: Vec::new(),
        })
    }

    fn push_block(&mut self, block: GuideBlock, links: Vec<WrappedLinkSpan>) {
        let sec = self.ensure_section();
        sec.blocks.push(block);
        sec.block_links.push(links);
    }

    fn flush_paragraph(&mut self) {
        if self.paragraph_buf.is_empty() {
            return;
        }
        let raw = self.paragraph_buf.join(" ");
        self.paragraph_buf.clear();
        let (joined, _, links) = parse_rich_inline(&raw);
        if !joined.is_empty() {
            if let Some(sec) = self.current.as_mut() {
                sec.blocks.push(GuideBlock::Paragraph(joined));
                sec.block_links.push(links);
            }
        }
    }

    fn push_event(&mut self, ev: MarkdownBlockEvent) {
        if let MarkdownBlock::ParagraphLine(trimmed) = ev.block {
            if self.current.is_some() || !self.has_h2 {
                let _ = self.ensure_section();
                self.paragraph_buf.push(trimmed);
            }
            return;
        }
        self.flush_paragraph();
        match ev.block {
            MarkdownBlock::Blank | MarkdownBlock::Heading { level: 1, .. } => {}
            MarkdownBlock::Heading { level: 2, text } => {
                if let Some(prev) = self.current.take() {
                    self.sections.push(prev);
                }
                let title = clean_inline_markdown(&text);
                let base_slug = slugify_heading(&title);
                let mut id = base_slug.clone();
                let mut n = 2usize;
                while self.sections.iter().any(|s| s.id == id) {
                    id = format!("{base_slug}-{n}");
                    n += 1;
                }
                self.current = Some(GuideSection {
                    id,
                    title,
                    blocks: Vec::new(),
                    block_links: Vec::new(),
                });
            }
            MarkdownBlock::Heading { text, .. } => {
                let (cleaned, _, links) = parse_rich_inline(&text);
                if !cleaned.is_empty() {
                    self.push_block(GuideBlock::Subheading(cleaned), links);
                }
            }
            MarkdownBlock::CodeBlock { lang, lines } => {
                let lines = lines.into_iter().map(|l| l.trim_end().to_owned()).collect();
                self.push_block(GuideBlock::CodeBlock { lang, lines }, Vec::new());
            }
            MarkdownBlock::Rule => self.push_block(GuideBlock::Rule, Vec::new()),
            MarkdownBlock::Table { headers, rows, .. } => {
                let headers = headers
                    .into_iter()
                    .map(|c| clean_inline_markdown(&c))
                    .collect();
                let rows = rows
                    .into_iter()
                    .map(|r| r.into_iter().map(|c| clean_inline_markdown(&c)).collect())
                    .collect();
                self.push_block(GuideBlock::Table { headers, rows }, Vec::new());
            }
            MarkdownBlock::ListItem {
                marker,
                indent,
                text,
            } => {
                let marker = match marker {
                    MarkdownListMarker::Bullet => "•".to_owned(),
                    MarkdownListMarker::Checkbox(true) => "[x]".to_owned(),
                    MarkdownListMarker::Checkbox(false) => "[ ]".to_owned(),
                    MarkdownListMarker::Ordered(n) => n,
                };
                let (text, _, links) = parse_rich_inline(&text);
                self.push_block(
                    GuideBlock::Bullet {
                        marker,
                        indent: indent.min(3),
                        text,
                    },
                    links,
                );
            }
            MarkdownBlock::Quote { lines } => {
                let joined_raw = lines
                    .into_iter()
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                let (joined, _, links) = parse_rich_inline(&joined_raw);
                if !joined.is_empty() && (self.current.is_some() || !self.has_h2) {
                    self.push_block(GuideBlock::Paragraph(joined), links);
                }
            }
            MarkdownBlock::ParagraphLine(_) => unreachable!(),
        }
    }

    fn finish(mut self) -> Vec<GuideSection> {
        self.flush_paragraph();
        if let Some(last) = self.current {
            self.sections.push(last);
        }
        self.sections
    }
}

/// Parse a Markdown document into ordered top-level (`## `) [`GuideSection`]s while preserving
/// inline `[label](url)` links and bare autolinks in [`GuideSection::block_links`].
///
/// Built directly on [`MarkdownBlockScanner::with_html_comments_stripped`] and
/// [`parse_rich_inline`]. If a document has no `## ` headings, body content is collected into a
/// single `"overview"` section.
#[must_use]
pub fn parse_guide_markdown(markdown: &str) -> Vec<GuideSection> {
    let mut scanner = MarkdownBlockScanner::with_html_comments_stripped();
    scanner.push_str(markdown);
    let events = scanner.finish();
    let has_h2 = events
        .iter()
        .any(|ev| matches!(ev.block, MarkdownBlock::Heading { level: 2, .. }));

    let mut builder = GuideSectionBuilder::new(has_h2);
    for ev in events {
        builder.push_event(ev);
    }
    builder.finish()
}

/// Minimum supported logical font size (px) for Guide / File Viewer document content.
pub const CONTENT_MIN_FONT_PX: f32 = 8.0;
/// Maximum supported logical font size (px) for Guide / File Viewer document content.
pub const CONTENT_MAX_FONT_PX: f32 = 48.0;

/// Compute `(heading_px, body_px, code_px)` for Guide / File Viewer document content at `font_px`.
///
/// Matches the historical `13.0 -> (13.0, 11.5, 10.5)` defaults verbatim while scaling smoothly
/// across [`CONTENT_MIN_FONT_PX`]..=[`CONTENT_MAX_FONT_PX`].
#[must_use]
pub fn content_font_sizes(font_px: f32) -> (f32, f32, f32) {
    let base = clean_non_neg(font_px).clamp(CONTENT_MIN_FONT_PX, CONTENT_MAX_FONT_PX);
    let small = (base - 1.5).clamp(7.5, CONTENT_MAX_FONT_PX - 1.5);
    let tiny = (base - 2.5).clamp(7.0, CONTENT_MAX_FONT_PX - 2.5);
    (base, small, tiny)
}

/// Compute the scaled source-code line-number gutter width (px) for `font_px` (`46px` at `13px`).
#[must_use]
pub fn content_source_gutter_width(font_px: f32) -> f32 {
    let base = clean_non_neg(font_px).clamp(CONTENT_MIN_FONT_PX, CONTENT_MAX_FONT_PX);
    (46.0 * (base / 13.0)).round().max(36.0)
}

fn sanitize_aspect(char_aspect: f32) -> f32 {
    if char_aspect.is_finite() && char_aspect > 0.1 && char_aspect <= 2.0 {
        char_aspect
    } else {
        0.6
    }
}

fn char_budgets_with_aspect(
    content_width_px: f32,
    font_px: f32,
    char_aspect: f32,
) -> (usize, usize) {
    let (_, small_px, tiny_px) = content_font_sizes(font_px);
    let aspect = sanitize_aspect(char_aspect);
    let body_chars = ((content_width_px - 8.0).max(60.0) / (small_px * aspect))
        .floor()
        .max(12.0) as usize;
    let code_chars = ((content_width_px - 22.0).max(60.0) / (tiny_px * aspect))
        .floor()
        .max(12.0) as usize;
    (body_chars, code_chars)
}

/// Lay out one [`GuideSection`] into wrapped [`GuideDisplayLine`]s for `content_width_px` and
/// `font_px` using the default `0.6` monospace aspect ratio, preserving clickable inline links and
/// autolinks.
#[must_use]
pub fn layout_guide_section(
    section: &GuideSection,
    content_width_px: f32,
    font_px: f32,
) -> Vec<GuideDisplayLine> {
    layout_guide_section_with_aspect(section, content_width_px, font_px, 0.6)
}

/// Lay out one [`GuideSection`] into wrapped [`GuideDisplayLine`]s for `content_width_px`,
/// `font_px`, and live `char_aspect`, preserving clickable inline links and autolinks.
#[must_use]
pub fn layout_guide_section_with_aspect(
    section: &GuideSection,
    content_width_px: f32,
    font_px: f32,
    char_aspect: f32,
) -> Vec<GuideDisplayLine> {
    let (body_chars, code_chars) = char_budgets_with_aspect(content_width_px, font_px, char_aspect);
    let mut out: Vec<GuideDisplayLine> = Vec::new();
    for (idx, block) in section.blocks.iter().enumerate() {
        if idx > 0 && !matches!(out.last().map(|l| &l.kind), Some(GuideLineKind::Blank)) {
            out.push(GuideDisplayLine::new(GuideLineKind::Blank, ""));
        }
        let links = section
            .block_links
            .get(idx)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        push_block_lines(block, links, body_chars, code_chars, &mut out);
    }
    out
}

/// Lay out a standalone Markdown snippet (for example, one chat message in TinyTab) directly into
/// wrapped [`GuideDisplayLine`]s with clickable [`WrappedLinkSpan`]s.
#[must_use]
pub fn layout_markdown_snippet(
    markdown: &str,
    content_width_px: f32,
    font_px: f32,
) -> Vec<GuideDisplayLine> {
    let sections = parse_guide_markdown(markdown);
    let (body_chars, code_chars) = char_budgets_with_aspect(content_width_px, font_px, 0.6);
    let mut out: Vec<GuideDisplayLine> = Vec::new();
    let multi = sections.len() > 1;
    for (s_idx, sec) in sections.iter().enumerate() {
        if s_idx > 0 && !matches!(out.last().map(|l| &l.kind), Some(GuideLineKind::Blank)) {
            out.push(GuideDisplayLine::new(GuideLineKind::Blank, ""));
        }
        if multi {
            for wrapped in wrap_chars(&sec.title, body_chars.saturating_sub(2).max(12)) {
                out.push(GuideDisplayLine::new(GuideLineKind::Subheading, wrapped));
            }
        }
        for (idx, block) in sec.blocks.iter().enumerate() {
            if (idx > 0 || multi)
                && !matches!(out.last().map(|l| &l.kind), Some(GuideLineKind::Blank))
            {
                out.push(GuideDisplayLine::new(GuideLineKind::Blank, ""));
            }
            let links = sec.block_links.get(idx).map(Vec::as_slice).unwrap_or(&[]);
            push_block_lines(block, links, body_chars, code_chars, &mut out);
        }
    }
    out
}

/// Lay out a plain-text / source-code file into numbered [`GuideLineKind::SourceLine`] visual
/// lines (`1`-based `source_line`) with UTF-8 wrapping and clickable autolinks.
#[must_use]
pub fn layout_plain_text(text: &str, content_width_px: f32, font_px: f32) -> Vec<GuideDisplayLine> {
    layout_plain_text_with_aspect(text, content_width_px, font_px, 0.6)
}

/// Lay out a plain-text / source-code file into numbered [`GuideLineKind::SourceLine`] visual
/// lines (`1`-based `source_line`) using `font_px` and live `char_aspect`.
#[must_use]
pub fn layout_plain_text_with_aspect(
    text: &str,
    content_width_px: f32,
    font_px: f32,
    char_aspect: f32,
) -> Vec<GuideDisplayLine> {
    let (_, _, tiny_px) = content_font_sizes(font_px);
    let aspect = sanitize_aspect(char_aspect);
    // Reserve scaled gutter width + 14 px separator/padding (`60 px` at default `13 px`).
    let gutter_reserve = content_source_gutter_width(font_px) + 14.0;
    let code_chars = ((content_width_px - gutter_reserve).max(48.0) / (tiny_px * aspect))
        .floor()
        .max(10.0) as usize;
    let mut out = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let line_no = (idx + 1).min(u32::MAX as usize) as u32;
        let expanded = wrap_literal_line_with_links(raw, code_chars, "");
        for (wrap_i, (line_text, links)) in expanded.into_iter().enumerate() {
            out.push(GuideDisplayLine {
                kind: GuideLineKind::SourceLine {
                    line_no,
                    continuation: wrap_i > 0,
                },
                text: line_text,
                links,
                source_line: Some(line_no),
            });
        }
    }
    if out.is_empty() {
        out.push(GuideDisplayLine::new(
            GuideLineKind::EmptyNotice,
            "(empty file)",
        ));
    }
    out
}

/// Parse and lay out an arbitrary document in either [`DocumentMode::Markdown`] or
/// [`DocumentMode::PlainText`], returning its section tabs and wrapped visual lines.
#[must_use]
pub fn layout_document(
    mode: DocumentMode,
    title: &str,
    text: &str,
    content_width_px: f32,
    font_px: f32,
) -> (Vec<GuideSection>, Vec<GuideDisplayLine>) {
    match mode {
        DocumentMode::Markdown => {
            let sections = parse_guide_markdown(text);
            let lines = sections
                .first()
                .map(|s| layout_guide_section(s, content_width_px, font_px))
                .unwrap_or_default();
            (sections, lines)
        }
        DocumentMode::PlainText => {
            let sec = GuideSection {
                id: slugify_heading(title),
                title: title.to_owned(),
                blocks: Vec::new(),
                block_links: Vec::new(),
            };
            let lines = layout_plain_text(text, content_width_px, font_px);
            (vec![sec], lines)
        }
    }
}

fn push_block_lines(
    block: &GuideBlock,
    block_links: &[WrappedLinkSpan],
    body_chars: usize,
    code_chars: usize,
    out: &mut Vec<GuideDisplayLine>,
) {
    match block {
        GuideBlock::Subheading(title) => {
            let effective = if block_links.is_empty() {
                autolinks_char_spans(title)
            } else {
                block_links.to_vec()
            };
            for (wrapped, links) in
                wrap_text_with_links(title, &effective, body_chars.saturating_sub(2).max(12))
            {
                out.push(GuideDisplayLine {
                    kind: GuideLineKind::Subheading,
                    text: wrapped,
                    links,
                    source_line: None,
                });
            }
        }
        GuideBlock::Paragraph(text) => {
            let effective = if block_links.is_empty() {
                autolinks_char_spans(text)
            } else {
                block_links.to_vec()
            };
            for (wrapped, links) in wrap_text_with_links(text, &effective, body_chars) {
                out.push(GuideDisplayLine {
                    kind: GuideLineKind::Paragraph,
                    text: wrapped,
                    links,
                    source_line: None,
                });
            }
        }
        GuideBlock::Bullet {
            marker,
            indent,
            text,
        } => {
            let extra_indent = usize::from(*indent) * 3 + display_width(marker) + 2;
            let limit = body_chars.saturating_sub(extra_indent).max(14);
            let effective = if block_links.is_empty() {
                autolinks_char_spans(text)
            } else {
                block_links.to_vec()
            };
            for (i, (wrapped, links)) in wrap_text_with_links(text, &effective, limit)
                .into_iter()
                .enumerate()
            {
                out.push(GuideDisplayLine {
                    kind: GuideLineKind::Bullet {
                        marker: marker.clone(),
                        indent: *indent,
                        continuation: i > 0,
                    },
                    text: wrapped,
                    links,
                    source_line: None,
                });
            }
        }
        GuideBlock::CodeBlock { lang, lines } => {
            let mut expanded: Vec<(String, Vec<WrappedLinkSpan>)> = Vec::new();
            if !lang.is_empty() && lines.is_empty() {
                expanded.push((lang.clone(), Vec::new()));
            }
            for raw in lines {
                expanded.extend(wrap_literal_line_with_links(raw, code_chars, "  "));
            }
            let total = expanded.len();
            for (i, (text, links)) in expanded.into_iter().enumerate() {
                out.push(GuideDisplayLine {
                    kind: GuideLineKind::Code {
                        first: i == 0,
                        last: i + 1 == total,
                    },
                    text,
                    links,
                    source_line: None,
                });
            }
        }
        GuideBlock::Table { headers, rows } => {
            push_table_lines(headers, rows, code_chars, out);
        }
        GuideBlock::Rule => {
            out.push(GuideDisplayLine::new(GuideLineKind::Rule, ""));
        }
    }
}

fn push_table_lines(
    headers: &[String],
    rows: &[Vec<String>],
    max_chars: usize,
    out: &mut Vec<GuideDisplayLine>,
) {
    let limit = max_chars.max(20);
    let header_summary = headers.join("  ·  ");
    for wrapped in wrap_chars(&header_summary, limit) {
        out.push(GuideDisplayLine::new(GuideLineKind::TableHeader, wrapped));
    }

    let col0_max = rows
        .iter()
        .filter_map(|r| r.first())
        .map(|c| display_width(c))
        .max()
        .unwrap_or(0);
    let compact_two_col = headers.len() == 2 && col0_max > 0 && col0_max + 14 <= limit;

    for (row_idx, row) in rows.iter().enumerate() {
        let alt = row_idx % 2 == 1;
        if compact_two_col {
            let left = row.first().map_or("", String::as_str);
            let right = row.get(1).map_or("", String::as_str);
            let combined = if right.is_empty() {
                left.to_owned()
            } else {
                format!("{left}  —  {right}")
            };
            let links = autolinks_char_spans(&combined);
            for (i, (wrapped, line_links)) in wrap_text_with_links(&combined, &links, limit)
                .into_iter()
                .enumerate()
            {
                out.push(GuideDisplayLine {
                    kind: GuideLineKind::TableRow { alt, lead: i == 0 },
                    text: wrapped,
                    links: line_links,
                    source_line: None,
                });
            }
            continue;
        }

        let (lead, detail) = format_record_row(headers, row);
        let lead_links = autolinks_char_spans(&lead);
        for (wrapped, line_links) in wrap_text_with_links(&lead, &lead_links, limit) {
            out.push(GuideDisplayLine {
                kind: GuideLineKind::TableRow { alt, lead: true },
                text: wrapped,
                links: line_links,
                source_line: None,
            });
        }
        if !detail.is_empty() {
            let detail_links = autolinks_char_spans(&detail);
            for (wrapped, line_links) in
                wrap_text_with_links(&detail, &detail_links, limit.saturating_sub(2).max(16))
            {
                out.push(GuideDisplayLine {
                    kind: GuideLineKind::TableRow { alt, lead: false },
                    text: wrapped,
                    links: line_links,
                    source_line: None,
                });
            }
        }
    }
}

fn is_placeholder_cell(cell: &str) -> bool {
    let t = cell.trim();
    t.is_empty() || t == "—" || t == "-"
}

fn format_record_row(headers: &[String], row: &[String]) -> (String, String) {
    let get = |i: usize| row.get(i).map_or("", String::as_str).trim();
    let hdr = |i: usize| headers.get(i).map_or("", String::as_str).trim();

    match row.len() {
        0 => (String::new(), String::new()),
        1 => (get(0).to_owned(), String::new()),
        2 => (get(0).to_owned(), get(1).to_owned()),
        _ => {
            let mut lead_parts = Vec::new();
            let lead_count = if row.len() >= 5 { 3 } else { 2 };
            for i in 0..lead_count {
                let v = get(i);
                if !is_placeholder_cell(v) {
                    if i == 2 {
                        lead_parts.push(format!("[{v}]"));
                    } else {
                        lead_parts.push(v.to_owned());
                    }
                }
            }
            let lead = lead_parts.join("  ·  ");

            let mut detail_parts = Vec::new();
            for i in lead_count..row.len() {
                let v = get(i);
                if is_placeholder_cell(v) {
                    continue;
                }
                let h = hdr(i);
                if h.is_empty() || h.eq_ignore_ascii_case("description") {
                    detail_parts.push(v.to_owned());
                } else {
                    detail_parts.push(format!("{h}: {v}"));
                }
            }
            (lead, detail_parts.join("  ·  "))
        }
    }
}
