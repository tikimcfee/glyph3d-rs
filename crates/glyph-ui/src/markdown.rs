//! Allocation-lean Markdown and plain-text parser + UTF-8 line wrapper shared across Stage's
//! Guide/File Viewer and TinyTab's Modal Viewer & chat transcripts (zero `Vec<char>`, zero GPU).
//!
//! Preserves clickable inline `[label](url)` links and bare autolinks (via [`crate::links`])
//! across word/character wrapping, and supports numbered [`DocumentMode::PlainText`] views with
//! 1-based `source_line` tracking for `:line` jumps and highlighting.

use serde::{Deserialize, Serialize};

use crate::display_width::{display_width, grapheme_clusters};
use crate::layout::clean_non_neg;
use crate::links::{classify_uri, scan_links, LinkKind};

/// Parsing mode for a document rendered in Stage or TinyTab viewers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DocumentMode {
    #[default]
    Markdown,
    PlainText,
}

/// Inline formatting style for one parsed text run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum InlineStyle {
    #[default]
    Plain,
    Bold,
    Code,
    Link,
}

/// One inline text run extracted from Markdown source, preserving optional clickable [`LinkKind`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineSpan {
    pub text: String,
    pub style: InlineStyle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<LinkKind>,
}

/// One clickable link range mapped to character indices inside a display line's `text`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WrappedLinkSpan {
    /// Starting Unicode scalar (char) index in the line's `text`.
    pub char_start: usize,
    /// Exclusive ending Unicode scalar (char) index in the line's `text`.
    pub char_end: usize,
    /// Classified destination (web URL, file ref, or mailto).
    pub target: LinkKind,
    /// Original raw target or matched token text.
    pub raw: String,
}

/// One parsed top-level (`## `) section of a Markdown document.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuideSection {
    /// Stable lowercase slug derived from `title` (e.g. `"overview-groups"`).
    pub id: String,
    /// Human-readable heading text (without leading `## `).
    pub title: String,
    /// Ordered Markdown blocks inside this section.
    pub blocks: Vec<GuideBlock>,
    /// Per-block clickable links indexed parallel to [`Self::blocks`], preserving inline
    /// `[label](url)` destinations and autolinks extracted before inline syntax stripping.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub block_links: Vec<Vec<WrappedLinkSpan>>,
}

/// One parsed Markdown block element inside a [`GuideSection`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GuideBlock {
    /// `### ` or deeper subheading.
    Subheading(String),
    /// Flowing prose paragraph.
    Paragraph(String),
    /// Unordered (`- `, `* `) or ordered (`1. `) list item.
    Bullet {
        marker: String,
        indent: u8,
        text: String,
    },
    /// Fenced code block (```` ```lang ... ``` ````).
    CodeBlock { lang: String, lines: Vec<String> },
    /// Pipe table (`| a | b |`), skipping `|---|---|` alignment separator rows.
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    /// Horizontal rule (`---`, `***`, `___`).
    Rule,
}

/// Visual styling variant for a single wrapped line inside a document/guide viewport.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GuideLineKind {
    Subheading,
    Paragraph,
    Bullet {
        marker: String,
        indent: u8,
        continuation: bool,
    },
    Code {
        first: bool,
        last: bool,
    },
    /// Numbered plain-text / source-code line (`1`-based `line_no`).
    SourceLine {
        line_no: u32,
        continuation: bool,
    },
    TableHeader,
    TableRow {
        alt: bool,
        lead: bool,
    },
    Rule,
    SearchSectionHeader {
        section_id: String,
    },
    EmptyNotice,
    Blank,
}

/// One pre-wrapped visual line inside a scrollable document/guide viewport.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuideDisplayLine {
    pub kind: GuideLineKind,
    pub text: String,
    /// Clickable inline links and autolinks overlapping this visual line.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<WrappedLinkSpan>,
    /// Optional 1-based source file line number (used for `:line` jumps & highlight).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_line: Option<u32>,
}

impl GuideDisplayLine {
    /// Construct a plain visual line with no links or source-line metadata.
    #[must_use]
    pub fn new(kind: GuideLineKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
            links: Vec::new(),
            source_line: None,
        }
    }
}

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

fn strip_html_comments_from_line(line: &str, in_comment: &mut bool) -> Option<String> {
    if !*in_comment && !line.contains("<!--") {
        return Some(line.to_owned());
    }
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    let mut saw_comment = false;
    while !rest.is_empty() {
        if *in_comment {
            saw_comment = true;
            if let Some(end) = rest.find("-->") {
                *in_comment = false;
                rest = &rest[end + 3..];
            } else {
                break;
            }
        } else if let Some(start) = rest.find("<!--") {
            saw_comment = true;
            out.push_str(&rest[..start]);
            rest = &rest[start + 4..];
            *in_comment = true;
        } else {
            out.push_str(rest);
            break;
        }
    }
    if saw_comment && out.trim().is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Push a plain text fragment into `spans`, splitting out any bare autolinks (URLs / file refs).
fn push_plain_with_autolinks(text: &str, style: InlineStyle, spans: &mut Vec<InlineSpan>) {
    if text.is_empty() {
        return;
    }
    let detected = scan_links(text);
    if detected.is_empty() {
        push_or_merge_span(spans, text, style, None);
        return;
    }
    let mut cursor = 0usize;
    for link in detected {
        if link.byte_start > cursor {
            push_or_merge_span(spans, &text[cursor..link.byte_start], style, None);
        }
        spans.push(InlineSpan {
            text: text[link.byte_start..link.byte_end].to_owned(),
            style: InlineStyle::Link,
            target: Some(link.kind),
        });
        cursor = link.byte_end;
    }
    if cursor < text.len() {
        push_or_merge_span(spans, &text[cursor..], style, None);
    }
}

fn push_or_merge_span(
    spans: &mut Vec<InlineSpan>,
    text: &str,
    style: InlineStyle,
    target: Option<LinkKind>,
) {
    if text.is_empty() {
        return;
    }
    if target.is_none() {
        if let Some(last) = spans.last_mut() {
            if last.style == style && last.target.is_none() {
                last.text.push_str(text);
                return;
            }
        }
    }
    spans.push(InlineSpan {
        text: text.to_owned(),
        style,
        target,
    });
}

/// Find the closing `]` of a Markdown link label starting right after `[`, respecting backslash
/// escapes and nested balanced `[...]` pairs so an unclosed `[` earlier in the line never swallows
/// a following `[label](url)`.
fn find_balanced_bracket_close(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() => i += 2,
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Find the closing `)` of a Markdown link target starting right after `(`, respecting nested
/// balanced parentheses (e.g. Wikipedia URLs).
fn find_balanced_paren_close(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() => i += 2,
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Parse inline Markdown (`**bold**`, `` `code` ``, `[label](url)`, backslash escapes, and bare
/// autolinks) directly over UTF-8 byte slices without allocating a `Vec<char>`.
#[must_use]
pub fn parse_inline_spans(raw: &str) -> Vec<InlineSpan> {
    let mut spans = Vec::new();
    parse_inline_into(raw, InlineStyle::Plain, &mut spans);
    spans
}

fn parse_inline_into(raw: &str, base_style: InlineStyle, spans: &mut Vec<InlineSpan>) {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut plain_buf = String::new();

    let flush_plain = |buf: &mut String, out: &mut Vec<InlineSpan>| {
        if !buf.is_empty() {
            push_plain_with_autolinks(buf, base_style, out);
            buf.clear();
        }
    };

    while i < len {
        match bytes[i] {
            b'\\' if i + 1 < len && matches!(bytes[i + 1], b'|' | b'*' | b'`' | b'[' | b']') => {
                plain_buf.push(bytes[i + 1] as char);
                i += 2;
            }
            b'`' => {
                if let Some(rel_end) = raw[i + 1..].find('`') {
                    flush_plain(&mut plain_buf, spans);
                    let code = &raw[i + 1..i + 1 + rel_end];
                    // If the entire code span is itself a valid link (e.g. `src/main.rs:42` or
                    // `https://example.org`), keep it clickable while styled as Code.
                    let code_target = scan_links(code)
                        .into_iter()
                        .find(|l| l.byte_start == 0 && l.byte_end == code.len())
                        .map(|l| l.kind);
                    spans.push(InlineSpan {
                        text: code.to_owned(),
                        style: InlineStyle::Code,
                        target: code_target,
                    });
                    i += rel_end + 2;
                } else {
                    plain_buf.push('`');
                    i += 1;
                }
            }
            b'*' if i + 1 < len && bytes[i + 1] == b'*' => {
                if let Some(rel_end) = raw[i + 2..].find("**") {
                    flush_plain(&mut plain_buf, spans);
                    let inner = &raw[i + 2..i + 2 + rel_end];
                    parse_inline_into(inner, InlineStyle::Bold, spans);
                    i += rel_end + 4;
                } else {
                    plain_buf.push('*');
                    i += 1;
                }
            }
            b'[' => {
                if let Some(rel_br) = find_balanced_bracket_close(&raw[i + 1..]) {
                    let after_br = i + 1 + rel_br + 1;
                    if after_br < len && bytes[after_br] == b'(' {
                        if let Some(rel_pa) = find_balanced_paren_close(&raw[after_br + 1..]) {
                            flush_plain(&mut plain_buf, spans);
                            let label_raw = &raw[i + 1..i + 1 + rel_br];
                            let url_raw = raw[after_br + 1..after_br + 1 + rel_pa].trim();
                            let label = clean_inline_markdown(label_raw);
                            let target = classify_uri(url_raw);
                            let style = if target.is_some() {
                                InlineStyle::Link
                            } else {
                                base_style
                            };
                            push_or_merge_span(spans, &label, style, target);
                            i = after_br + 1 + rel_pa + 1;
                            continue;
                        }
                    }
                }
                plain_buf.push('[');
                i += 1;
            }
            _ => {
                let ch = raw[i..].chars().next().unwrap_or('\0');
                plain_buf.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    flush_plain(&mut plain_buf, spans);
}

/// Remove paired inline Markdown syntax (`` `code` ``, `**bold**`, `[label](url)`) safely on UTF-8
/// boundaries without allocating a `Vec<char>`.
#[must_use]
pub fn clean_inline_markdown(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    while i < len {
        match bytes[i] {
            b'\\' if i + 1 < len && matches!(bytes[i + 1], b'|' | b'*' | b'`' | b'[' | b']') => {
                out.push(bytes[i + 1] as char);
                i += 2;
            }
            b'`' => {
                if let Some(rel_end) = raw[i + 1..].find('`') {
                    out.push_str(&raw[i + 1..i + 1 + rel_end]);
                    i += rel_end + 2;
                } else {
                    out.push('`');
                    i += 1;
                }
            }
            b'*' if i + 1 < len && bytes[i + 1] == b'*' => {
                if let Some(rel_end) = raw[i + 2..].find("**") {
                    out.push_str(&clean_inline_markdown(&raw[i + 2..i + 2 + rel_end]));
                    i += rel_end + 4;
                } else {
                    out.push('*');
                    i += 1;
                }
            }
            b'[' => {
                if let Some(rel_br) = find_balanced_bracket_close(&raw[i + 1..]) {
                    let after_br = i + 1 + rel_br + 1;
                    if after_br < len && bytes[after_br] == b'(' {
                        if let Some(rel_pa) = find_balanced_paren_close(&raw[after_br + 1..]) {
                            out.push_str(&clean_inline_markdown(&raw[i + 1..i + 1 + rel_br]));
                            i = after_br + 1 + rel_pa + 1;
                            continue;
                        }
                    }
                }
                out.push('[');
                i += 1;
            }
            _ => {
                let ch = raw[i..].chars().next().unwrap_or('\0');
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

fn format_link_target(target: &LinkKind) -> String {
    match target {
        LinkKind::WebUrl(u) | LinkKind::Mailto(u) => u.clone(),
        LinkKind::FileRef(f) => {
            let mut out = if let Some(host) = &f.host {
                format!("file://{host}{}", f.path)
            } else {
                f.path.clone()
            };
            if let (Some(start), Some(end)) = (f.line, f.end_line) {
                out.push_str(&format!("#L{start}-L{end}"));
            } else if let Some(line) = f.line {
                out.push_str(&format!(":{line}"));
                if let Some(col) = f.col {
                    out.push_str(&format!(":{col}"));
                }
            }
            out
        }
    }
}

/// Flatten parsed [`InlineSpan`]s into cleaned plain text plus character-indexed
/// [`WrappedLinkSpan`]s.
fn flatten_inline_spans(raw: &str) -> (String, Vec<WrappedLinkSpan>) {
    let spans = parse_inline_spans(raw);
    let mut text = String::with_capacity(raw.len());
    let mut links = Vec::new();
    let mut char_cursor = 0usize;
    for span in spans {
        let char_len = span.text.chars().count();
        if let Some(target) = span.target {
            if char_len > 0 {
                let raw_str = format_link_target(&target);
                links.push(WrappedLinkSpan {
                    char_start: char_cursor,
                    char_end: char_cursor + char_len,
                    target,
                    raw: raw_str,
                });
            }
        }
        text.push_str(&span.text);
        char_cursor += char_len;
    }
    (text, links)
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    if trimmed.len() < 3 {
        return false;
    }
    let first = trimmed.chars().next().unwrap_or(' ');
    if !matches!(first, '-' | '*' | '_') {
        return false;
    }
    let count = trimmed.chars().filter(|&c| c == first).count();
    count >= 3 && trimmed.chars().all(|c| c == first || c == ' ')
}

fn parse_bullet_line(line: &str) -> Option<(String, u8, String, Vec<WrappedLinkSpan>)> {
    let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
    let indent = (leading_spaces / 2).min(3) as u8;
    let rest = line[leading_spaces..].trim_end();
    if let Some(text) = rest.strip_prefix("- ").or_else(|| rest.strip_prefix("* ")) {
        let (clean, links) = flatten_inline_spans(text.trim());
        return Some(("•".to_owned(), indent, clean, links));
    }
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 && digits <= 3 {
        let after = &rest[digits..];
        if let Some(text) = after.strip_prefix(". ") {
            let marker = format!("{}.", &rest[..digits]);
            let (clean, links) = flatten_inline_spans(text.trim());
            return Some((marker, indent, clean, links));
        }
    }
    None
}

fn is_table_line(trimmed: &str) -> bool {
    trimmed.starts_with('|') && trimmed.ends_with('|') && trimmed.len() >= 2
}

fn split_table_cells(trimmed: &str) -> Vec<String> {
    let inner = trimmed
        .strip_prefix('|')
        .unwrap_or(trimmed)
        .strip_suffix('|')
        .unwrap_or(trimmed);
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            if ch == '|' {
                cur.push('|');
            } else {
                cur.push('\\');
                cur.push(ch);
            }
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '|' {
            cells.push(clean_inline_markdown(cur.trim()));
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    if escaped {
        cur.push('\\');
    }
    cells.push(clean_inline_markdown(cur.trim()));
    cells
}

fn is_table_separator(trimmed: &str) -> bool {
    if !is_table_line(trimmed) {
        return false;
    }
    let inner = trimmed
        .strip_prefix('|')
        .unwrap_or(trimmed)
        .strip_suffix('|')
        .unwrap_or(trimmed);
    let mut saw_dash = false;
    for part in inner.split('|') {
        let p = part.trim();
        if p.is_empty() {
            return false;
        }
        if !p.chars().all(|c| matches!(c, '-' | ':')) || !p.contains('-') {
            return false;
        }
        saw_dash = true;
    }
    saw_dash
}

fn has_top_level_h2(markdown: &str) -> bool {
    let mut in_code = false;
    let mut in_comment = false;
    for raw_line in markdown.lines() {
        let trimmed_raw = raw_line.trim();
        if in_code {
            if trimmed_raw.starts_with("```") {
                in_code = false;
            }
            continue;
        }
        let Some(cleaned) = strip_html_comments_from_line(raw_line, &mut in_comment) else {
            continue;
        };
        let trimmed = cleaned.trim();
        if trimmed.starts_with("```") {
            in_code = true;
            continue;
        }
        if trimmed.starts_with("## ") {
            return true;
        }
    }
    false
}

fn push_block(sec: &mut GuideSection, block: GuideBlock, links: Vec<WrappedLinkSpan>) {
    sec.blocks.push(block);
    sec.block_links.push(links);
}

/// Parse a Markdown document into ordered top-level (`## `) [`GuideSection`]s while preserving
/// inline `[label](url)` links and bare autolinks in [`GuideSection::block_links`].
///
/// HTML comments (`<!-- ... -->`) outside code blocks are stripped cleanly. If a document has no
/// `## ` headings, any body content is collected into a single `"overview"` section.
#[must_use]
pub fn parse_guide_markdown(markdown: &str) -> Vec<GuideSection> {
    let has_h2 = has_top_level_h2(markdown);
    let mut sections: Vec<GuideSection> = Vec::new();
    let mut current: Option<GuideSection> = None;
    let mut paragraph_buf: Vec<String> = Vec::new();
    let mut in_code = false;
    let mut code_lang = String::new();
    let mut code_lines: Vec<String> = Vec::new();
    let mut in_html_comment = false;

    let flush_paragraph = |sec: &mut Option<GuideSection>, buf: &mut Vec<String>| {
        if buf.is_empty() {
            return;
        }
        let raw = buf.join(" ");
        buf.clear();
        let (joined, links) = flatten_inline_spans(&raw);
        if !joined.is_empty() {
            if let Some(s) = sec.as_mut() {
                push_block(s, GuideBlock::Paragraph(joined), links);
            }
        }
    };

    let ensure_section = |sec: &mut Option<GuideSection>| {
        if sec.is_none() {
            *sec = Some(GuideSection {
                id: "overview".to_owned(),
                title: "Overview".to_owned(),
                blocks: Vec::new(),
                block_links: Vec::new(),
            });
        }
    };

    let raw_lines: Vec<&str> = markdown.lines().collect();
    let mut idx = 0;
    while idx < raw_lines.len() {
        let raw_line = raw_lines[idx];
        let trimmed_raw = raw_line.trim();

        if in_code {
            if trimmed_raw.starts_with("```") {
                if let Some(s) = current.as_mut() {
                    push_block(
                        s,
                        GuideBlock::CodeBlock {
                            lang: std::mem::take(&mut code_lang),
                            lines: std::mem::take(&mut code_lines),
                        },
                        Vec::new(),
                    );
                } else {
                    code_lang.clear();
                    code_lines.clear();
                }
                in_code = false;
            } else {
                code_lines.push(raw_line.trim_end().to_owned());
            }
            idx += 1;
            continue;
        }

        let Some(cleaned_line) = strip_html_comments_from_line(raw_line, &mut in_html_comment)
        else {
            idx += 1;
            continue;
        };
        let trimmed = cleaned_line.trim();

        if trimmed.is_empty() {
            flush_paragraph(&mut current, &mut paragraph_buf);
            idx += 1;
            continue;
        }

        if trimmed.starts_with("# ") && !trimmed.starts_with("## ") {
            flush_paragraph(&mut current, &mut paragraph_buf);
            idx += 1;
            continue;
        }

        if let Some(heading) = trimmed.strip_prefix("## ") {
            flush_paragraph(&mut current, &mut paragraph_buf);
            if let Some(prev) = current.take() {
                sections.push(prev);
            }
            let title = clean_inline_markdown(heading.trim());
            let base_slug = slugify_heading(&title);
            let mut id = base_slug.clone();
            let mut n = 2usize;
            while sections.iter().any(|s| s.id == id) {
                id = format!("{base_slug}-{n}");
                n += 1;
            }
            current = Some(GuideSection {
                id,
                title,
                blocks: Vec::new(),
                block_links: Vec::new(),
            });
            idx += 1;
            continue;
        }

        if trimmed.starts_with("### ")
            || trimmed.starts_with("#### ")
            || trimmed.starts_with("##### ")
        {
            flush_paragraph(&mut current, &mut paragraph_buf);
            ensure_section(&mut current);
            let (text, links) = flatten_inline_spans(trimmed.trim_start_matches('#').trim());
            if !text.is_empty() {
                if let Some(s) = current.as_mut() {
                    push_block(s, GuideBlock::Subheading(text), links);
                }
            }
            idx += 1;
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("```") {
            flush_paragraph(&mut current, &mut paragraph_buf);
            ensure_section(&mut current);
            in_code = true;
            code_lang = rest.trim().to_owned();
            code_lines.clear();
            idx += 1;
            continue;
        }

        if is_horizontal_rule(trimmed) {
            flush_paragraph(&mut current, &mut paragraph_buf);
            ensure_section(&mut current);
            if let Some(s) = current.as_mut() {
                push_block(s, GuideBlock::Rule, Vec::new());
            }
            idx += 1;
            continue;
        }

        if is_table_line(trimmed) {
            flush_paragraph(&mut current, &mut paragraph_buf);
            ensure_section(&mut current);
            let headers = split_table_cells(trimmed);
            let mut rows = Vec::new();
            idx += 1;
            while idx < raw_lines.len() {
                let Some(next_clean) =
                    strip_html_comments_from_line(raw_lines[idx], &mut in_html_comment)
                else {
                    idx += 1;
                    continue;
                };
                let next_trimmed = next_clean.trim();
                if !is_table_line(next_trimmed) {
                    break;
                }
                if !is_table_separator(next_trimmed) {
                    rows.push(split_table_cells(next_trimmed));
                }
                idx += 1;
            }
            if let Some(s) = current.as_mut() {
                push_block(s, GuideBlock::Table { headers, rows }, Vec::new());
            }
            continue;
        }

        if let Some((marker, indent, text, links)) = parse_bullet_line(&cleaned_line) {
            flush_paragraph(&mut current, &mut paragraph_buf);
            ensure_section(&mut current);
            if let Some(s) = current.as_mut() {
                push_block(
                    s,
                    GuideBlock::Bullet {
                        marker,
                        indent,
                        text,
                    },
                    links,
                );
            }
            idx += 1;
            continue;
        }

        if current.is_none() && !has_h2 {
            ensure_section(&mut current);
        }
        if current.is_some() {
            paragraph_buf.push(trimmed.to_owned());
        }
        idx += 1;
    }

    if in_code && !code_lines.is_empty() {
        if let Some(s) = current.as_mut() {
            push_block(
                s,
                GuideBlock::CodeBlock {
                    lang: code_lang,
                    lines: code_lines,
                },
                Vec::new(),
            );
        }
    }
    flush_paragraph(&mut current, &mut paragraph_buf);
    if let Some(last) = current {
        sections.push(last);
    }
    sections
}

/// Wrap `text` into lines of at most `max_chars` monospace display columns, preferring word
/// boundaries and breaking oversized words strictly on extended grapheme cluster boundaries
/// (never splitting UTF-8 chars, combining sequences, ZWJ emoji, skin-tone modifiers, variation
/// selectors, or regional indicator flag pairs).
#[must_use]
pub fn wrap_chars(text: &str, max_chars: usize) -> Vec<String> {
    let limit = max_chars.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut cur_cols = 0usize;

    for word in text.split_whitespace() {
        let word_cols = display_width(word);
        if current.is_empty() {
            if word_cols <= limit {
                current.push_str(word);
                cur_cols = word_cols;
            } else {
                push_hard_wrapped(&mut lines, &mut current, &mut cur_cols, word, limit);
            }
        } else if cur_cols + 1 + word_cols <= limit {
            current.push(' ');
            current.push_str(word);
            cur_cols += 1 + word_cols;
        } else {
            lines.push(std::mem::take(&mut current));
            cur_cols = 0;
            if word_cols <= limit {
                current.push_str(word);
                cur_cols = word_cols;
            } else {
                push_hard_wrapped(&mut lines, &mut current, &mut cur_cols, word, limit);
            }
        }
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

fn push_hard_wrapped(
    lines: &mut Vec<String>,
    current: &mut String,
    cur_cols: &mut usize,
    word: &str,
    limit: usize,
) {
    for (cluster, width) in grapheme_clusters(word) {
        if !current.is_empty() && *cur_cols + width > limit {
            lines.push(std::mem::take(current));
            *cur_cols = 0;
        }
        current.push_str(cluster);
        *cur_cols += width;
    }
}

/// Convert byte-indexed [`crate::links::DetectedLink`]s inside `text` to char-indexed
/// [`WrappedLinkSpan`]s.
fn autolinks_for_text(text: &str) -> Vec<WrappedLinkSpan> {
    let detected = scan_links(text);
    if detected.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(detected.len());
    let mut prev_byte = 0usize;
    let mut prev_char = 0usize;
    for link in detected {
        let start_char = prev_char + text[prev_byte..link.byte_start].chars().count();
        let len_chars = text[link.byte_start..link.byte_end].chars().count();
        prev_byte = link.byte_end;
        prev_char = start_char + len_chars;
        if len_chars > 0 {
            out.push(WrappedLinkSpan {
                char_start: start_char,
                char_end: start_char + len_chars,
                target: link.kind,
                raw: link.raw,
            });
        }
    }
    out
}

/// Map links covering `[orig_start, orig_end)` onto an output line at `out_start`, merging
/// contiguous pieces of the same link on that line.
fn project_links_for_chunk(
    orig_start: usize,
    orig_end: usize,
    out_start: usize,
    source_links: &[WrappedLinkSpan],
    line_links: &mut Vec<WrappedLinkSpan>,
) {
    if source_links.is_empty() || orig_start >= orig_end {
        return;
    }
    for link in source_links {
        if link.char_end <= orig_start || link.char_start >= orig_end {
            continue;
        }
        let ov_s = link.char_start.max(orig_start);
        let ov_e = link.char_end.min(orig_end);
        let mapped_s = out_start + (ov_s - orig_start);
        let mapped_e = out_start + (ov_e - orig_start);
        if let Some(last) = line_links.last_mut() {
            if link.char_start < orig_start
                && last.target == link.target
                && last.raw == link.raw
                && mapped_s <= last.char_end + 1
            {
                last.char_end = last.char_end.max(mapped_e);
                continue;
            }
        }
        line_links.push(WrappedLinkSpan {
            char_start: mapped_s,
            char_end: mapped_e,
            target: link.target.clone(),
            raw: link.raw.clone(),
        });
    }
}

/// Wrap `text` on word / extended-grapheme-cluster boundaries by monospace display columns
/// while projecting Unicode-scalar-indexed [`WrappedLinkSpan`]s accurately onto every resulting
/// visual line.
#[must_use]
pub fn wrap_text_with_links(
    text: &str,
    links: &[WrappedLinkSpan],
    max_chars: usize,
) -> Vec<(String, Vec<WrappedLinkSpan>)> {
    if links.is_empty() {
        return wrap_chars(text, max_chars)
            .into_iter()
            .map(|l| (l, Vec::new()))
            .collect();
    }
    let limit = max_chars.max(1);
    let mut out: Vec<(String, Vec<WrappedLinkSpan>)> = Vec::new();
    let mut cur_text = String::new();
    let mut cur_cols = 0usize;
    let mut cur_chars = 0usize;
    let mut cur_links: Vec<WrappedLinkSpan> = Vec::new();

    // Walk words tracking exact scalar offsets in `text` (no `Vec<char>` allocation).
    let mut char_pos = 0usize;
    let mut iter = text.char_indices().peekable();
    while let Some(&(byte_start, first_ch)) = iter.peek() {
        if first_ch.is_whitespace() {
            iter.next();
            char_pos += 1;
            continue;
        }
        let word_char_start = char_pos;
        let mut word_byte_end = byte_start;
        while let Some(&(b, ch)) = iter.peek() {
            if ch.is_whitespace() {
                break;
            }
            word_byte_end = b + ch.len_utf8();
            iter.next();
            char_pos += 1;
        }
        let word = &text[byte_start..word_byte_end];
        let word_chars = char_pos - word_char_start;
        let word_cols = display_width(word);

        let place_hard_wrapped =
            |out: &mut Vec<(String, Vec<WrappedLinkSpan>)>,
             cur_text: &mut String,
             cur_cols: &mut usize,
             cur_chars: &mut usize,
             cur_links: &mut Vec<WrappedLinkSpan>| {
                let mut chunk_orig = word_char_start;
                let mut chunk_out_start = *cur_chars;
                let mut chunk_chars = 0usize;
                for (cluster, cluster_cols) in grapheme_clusters(word) {
                    if !cur_text.is_empty() && *cur_cols + cluster_cols > limit {
                        project_links_for_chunk(
                            chunk_orig,
                            chunk_orig + chunk_chars,
                            chunk_out_start,
                            links,
                            cur_links,
                        );
                        out.push((std::mem::take(cur_text), std::mem::take(cur_links)));
                        *cur_cols = 0;
                        *cur_chars = 0;
                        chunk_orig += chunk_chars;
                        chunk_out_start = 0;
                        chunk_chars = 0;
                    }
                    let n_chars = cluster.chars().count();
                    cur_text.push_str(cluster);
                    *cur_cols += cluster_cols;
                    *cur_chars += n_chars;
                    chunk_chars += n_chars;
                }
                if chunk_chars > 0 {
                    project_links_for_chunk(
                        chunk_orig,
                        chunk_orig + chunk_chars,
                        chunk_out_start,
                        links,
                        cur_links,
                    );
                }
            };

        if cur_text.is_empty() {
            if word_cols <= limit {
                cur_text.push_str(word);
                project_links_for_chunk(word_char_start, char_pos, 0, links, &mut cur_links);
                cur_cols = word_cols;
                cur_chars = word_chars;
            } else {
                place_hard_wrapped(
                    &mut out,
                    &mut cur_text,
                    &mut cur_cols,
                    &mut cur_chars,
                    &mut cur_links,
                );
            }
        } else if cur_cols + 1 + word_cols <= limit {
            cur_text.push(' ');
            cur_cols += 1;
            cur_chars += 1;
            let out_start = cur_chars;
            cur_text.push_str(word);
            project_links_for_chunk(word_char_start, char_pos, out_start, links, &mut cur_links);
            cur_cols += word_cols;
            cur_chars += word_chars;
        } else {
            out.push((
                std::mem::take(&mut cur_text),
                std::mem::take(&mut cur_links),
            ));
            cur_cols = 0;
            cur_chars = 0;
            if word_cols <= limit {
                cur_text.push_str(word);
                project_links_for_chunk(word_char_start, char_pos, 0, links, &mut cur_links);
                cur_cols = word_cols;
                cur_chars = word_chars;
            } else {
                place_hard_wrapped(
                    &mut out,
                    &mut cur_text,
                    &mut cur_cols,
                    &mut cur_chars,
                    &mut cur_links,
                );
            }
        }
    }
    if !cur_text.is_empty() || out.is_empty() {
        out.push((cur_text, cur_links));
    }
    out
}

/// Wrap a literal code / plain-text line on extended grapheme cluster boundaries by monospace
/// display columns while projecting autolinks onto wrapped segments.
fn wrap_literal_line_with_links(
    line: &str,
    max_chars: usize,
    cont_prefix: &str,
) -> Vec<(String, Vec<WrappedLinkSpan>)> {
    let limit = max_chars.max(8);
    if line.is_empty() {
        return vec![(String::new(), Vec::new())];
    }
    let src_links = autolinks_for_text(line);
    let prefix_cols = display_width(cont_prefix);
    let prefix_chars = cont_prefix.chars().count();
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut line_links = Vec::new();
    let mut cur_cols = 0usize;
    let mut seg_orig_start = 0usize;
    let mut seg_out_start = 0usize;
    let mut seg_chars = 0usize;

    for (cluster, cluster_cols) in grapheme_clusters(line) {
        if seg_chars > 0 && cur_cols + cluster_cols > limit {
            project_links_for_chunk(
                seg_orig_start,
                seg_orig_start + seg_chars,
                seg_out_start,
                &src_links,
                &mut line_links,
            );
            out.push((std::mem::take(&mut buf), std::mem::take(&mut line_links)));
            seg_orig_start += seg_chars;
            buf.push_str(cont_prefix);
            cur_cols = prefix_cols;
            seg_out_start = prefix_chars;
            seg_chars = 0;
        }
        let n_chars = cluster.chars().count();
        buf.push_str(cluster);
        cur_cols += cluster_cols;
        seg_chars += n_chars;
    }
    if !buf.is_empty() {
        project_links_for_chunk(
            seg_orig_start,
            seg_orig_start + seg_chars,
            seg_out_start,
            &src_links,
            &mut line_links,
        );
        out.push((buf, line_links));
    }
    out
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
                autolinks_for_text(title)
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
                autolinks_for_text(text)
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
                autolinks_for_text(text)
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
            let links = autolinks_for_text(&combined);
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
        let lead_links = autolinks_for_text(&lead);
        for (wrapped, line_links) in wrap_text_with_links(&lead, &lead_links, limit) {
            out.push(GuideDisplayLine {
                kind: GuideLineKind::TableRow { alt, lead: true },
                text: wrapped,
                links: line_links,
                source_line: None,
            });
        }
        if !detail.is_empty() {
            let detail_links = autolinks_for_text(&detail);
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

// ── Rich Inline Formatting, Wrapping & GFM Pipe Tables ────────────────────

/// Column alignment parsed from a GFM pipe-table separator row (`:---`, `:---:`, `---:`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TableAlign {
    Left,
    Center,
    Right,
}

/// Inline visual emphasis kind for one run inside a [`StyledLine`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StyledRunKind {
    Bold,
    Code,
    Strike,
}

/// Character-indexed style span inside a [`StyledLine`]'s `text`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WrappedStyleSpan {
    pub char_start: usize,
    pub char_end: usize,
    pub kind: StyledRunKind,
}

/// One wrapped visual line carrying both [`WrappedStyleSpan`]s and clickable [`WrappedLinkSpan`]s.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StyledLine {
    pub text: String,
    pub styles: Vec<WrappedStyleSpan>,
    pub links: Vec<WrappedLinkSpan>,
}

/// UTF-8 safe slice by Unicode scalar indices `[char_start, char_end)` without allocating `Vec<char>`.
#[must_use]
pub fn slice_chars(text: &str, char_start: usize, char_end: usize) -> Option<&str> {
    if char_end <= char_start {
        return None;
    }
    let mut byte_start = None;
    let mut byte_end = text.len();
    for (ci, (bi, _)) in text.char_indices().enumerate() {
        if ci == char_start {
            byte_start = Some(bi);
        }
        if ci == char_end {
            byte_end = bi;
            break;
        }
    }
    let bs = byte_start?;
    (bs < byte_end && byte_end <= text.len()).then(|| &text[bs..byte_end])
}

/// Convert `scan_links` byte spans inside `text` into Unicode scalar [`WrappedLinkSpan`]s.
#[must_use]
pub fn autolinks_char_spans(text: &str) -> Vec<WrappedLinkSpan> {
    let detected = scan_links(text);
    if detected.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(detected.len());
    let mut prev_b = 0usize;
    let mut prev_c = 0usize;
    for d in detected {
        let start_c = prev_c + text[prev_b..d.byte_start].chars().count();
        let len_c = text[d.byte_start..d.byte_end].chars().count();
        prev_b = d.byte_end;
        prev_c = start_c + len_c;
        if len_c > 0 {
            out.push(WrappedLinkSpan {
                char_start: start_c,
                char_end: start_c + len_c,
                target: d.kind,
                raw: d.raw,
            });
        }
    }
    out
}

/// Parse inline Markdown (`**bold**`, `` `code` ``, `[label](url)`, bare autolinks, `~~strike~~`,
/// and unambiguous `*italic*` marker stripping) into flat text plus char-indexed style & link spans.
#[must_use]
pub fn parse_rich_inline(raw: &str) -> (String, Vec<WrappedStyleSpan>, Vec<WrappedLinkSpan>) {
    let spans = parse_inline_spans(raw);
    let mut text = String::with_capacity(raw.len());
    let mut styles = Vec::new();
    let mut links = Vec::new();
    let mut char_cursor = 0usize;

    for span in spans {
        if span.target.is_some() || span.style == InlineStyle::Code {
            let clen = span.text.chars().count();
            if clen == 0 {
                continue;
            }
            if span.style == InlineStyle::Code {
                styles.push(WrappedStyleSpan {
                    char_start: char_cursor,
                    char_end: char_cursor + clen,
                    kind: StyledRunKind::Code,
                });
            }
            if let Some(target) = span.target {
                links.push(WrappedLinkSpan {
                    char_start: char_cursor,
                    char_end: char_cursor + clen,
                    target,
                    raw: span.text.clone(),
                });
            }
            text.push_str(&span.text);
            char_cursor += clen;
        } else {
            let base_bold = span.style == InlineStyle::Bold;
            push_plain_with_extra_inline(
                &span.text,
                base_bold,
                &mut text,
                &mut styles,
                &mut char_cursor,
            );
        }
    }
    (text, styles, links)
}

fn push_plain_with_extra_inline(
    s: &str,
    base_bold: bool,
    out: &mut String,
    styles: &mut Vec<WrappedStyleSpan>,
    char_cursor: &mut usize,
) {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let seg_start = *char_cursor;
    while i < len {
        if bytes[i] == b'~' && i + 1 < len && bytes[i + 1] == b'~' {
            if let Some(rel_end) = s[i + 2..].find("~~") {
                if rel_end > 0 {
                    let inner = &s[i + 2..i + 2 + rel_end];
                    let st = *char_cursor;
                    let clen = inner.chars().count();
                    out.push_str(inner);
                    *char_cursor += clen;
                    styles.push(WrappedStyleSpan {
                        char_start: st,
                        char_end: *char_cursor,
                        kind: StyledRunKind::Strike,
                    });
                    i += rel_end + 4;
                    continue;
                }
            }
        }
        if bytes[i] == b'*'
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && i + 1 < len
            && !bytes[i + 1].is_ascii_whitespace()
            && bytes[i + 1] != b'*'
        {
            if let Some(rel_end) = find_closing_single_star(&s[i + 1..]) {
                let inner = &s[i + 1..i + 1 + rel_end];
                let clen = inner.chars().count();
                out.push_str(inner);
                *char_cursor += clen;
                i += rel_end + 2;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        *char_cursor += 1;
        i += ch.len_utf8();
    }
    if base_bold && *char_cursor > seg_start {
        styles.push(WrappedStyleSpan {
            char_start: seg_start,
            char_end: *char_cursor,
            kind: StyledRunKind::Bold,
        });
    }
}

fn find_closing_single_star(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'*' && idx > 0 && !bytes[idx - 1].is_ascii_whitespace() {
            if idx + 1 < bytes.len() && bytes[idx + 1] == b'*' {
                continue;
            }
            return Some(idx);
        }
    }
    None
}

/// Word/character wrap `text` to `max_cols` (UTF-8 safe, zero `Vec<char>`), remapping both
/// [`WrappedStyleSpan`]s and [`WrappedLinkSpan`]s accurately to each wrapped [`StyledLine`].
#[must_use]
pub fn wrap_rich_text(
    text: &str,
    styles: &[WrappedStyleSpan],
    links: &[WrappedLinkSpan],
    max_cols: usize,
) -> Vec<StyledLine> {
    let cap = max_cols.max(1);
    if text.is_empty() {
        return vec![StyledLine {
            text: String::new(),
            styles: Vec::new(),
            links: Vec::new(),
        }];
    }

    let mut out = Vec::new();
    let mut b_pos = 0usize;
    let mut c_pos = 0usize;
    let len = text.len();

    while b_pos < len {
        if !out.is_empty() {
            while b_pos < len {
                let ch = text[b_pos..].chars().next().unwrap_or('\0');
                if ch == ' ' {
                    b_pos += 1;
                    c_pos += 1;
                } else {
                    break;
                }
            }
            if b_pos >= len {
                break;
            }
        }

        let line_b_start = b_pos;
        let line_c_start = c_pos;
        let mut scan_b = b_pos;
        let mut scan_c = 0usize;
        let mut last_break: Option<(usize, usize)> = None;

        while scan_b < len {
            let ch = text[scan_b..].chars().next().unwrap_or('\0');
            let ch_len = ch.len_utf8();
            if scan_c >= cap {
                break;
            }
            if ch == ' ' && scan_c > 0 {
                last_break = Some((scan_b, scan_c));
            }
            scan_b += ch_len;
            scan_c += 1;
        }

        let (line_b_end, line_c_len, next_b, next_c) = if scan_b >= len {
            (len, scan_c, len, line_c_start + scan_c)
        } else {
            let next_ch = text[scan_b..].chars().next().unwrap_or('\0');
            if next_ch == ' ' {
                (scan_b, scan_c, scan_b + 1, line_c_start + scan_c + 1)
            } else if let Some((brk_b, brk_c)) = last_break {
                (brk_b, brk_c, brk_b + 1, line_c_start + brk_c + 1)
            } else {
                (scan_b, scan_c, scan_b, line_c_start + scan_c)
            }
        };

        let line_c_end = line_c_start + line_c_len;
        let line_styles = remap_style_spans(styles, line_c_start, line_c_end);
        let line_links = remap_rich_link_spans(links, line_c_start, line_c_end);
        out.push(StyledLine {
            text: text[line_b_start..line_b_end].to_owned(),
            styles: line_styles,
            links: line_links,
        });

        b_pos = next_b;
        c_pos = next_c;
    }

    if out.is_empty() {
        out.push(StyledLine {
            text: String::new(),
            styles: Vec::new(),
            links: Vec::new(),
        });
    }
    out
}

fn remap_style_spans(
    spans: &[WrappedStyleSpan],
    line_start: usize,
    line_end: usize,
) -> Vec<WrappedStyleSpan> {
    if spans.is_empty() || line_end <= line_start {
        return Vec::new();
    }
    let mut out = Vec::new();
    for s in spans {
        if s.char_end <= line_start || s.char_start >= line_end {
            continue;
        }
        let lo = s.char_start.max(line_start) - line_start;
        let hi = s.char_end.min(line_end) - line_start;
        if hi > lo {
            out.push(WrappedStyleSpan {
                char_start: lo,
                char_end: hi,
                kind: s.kind,
            });
        }
    }
    out
}

fn remap_rich_link_spans(
    links: &[WrappedLinkSpan],
    line_start: usize,
    line_end: usize,
) -> Vec<WrappedLinkSpan> {
    if links.is_empty() || line_end <= line_start {
        return Vec::new();
    }
    let mut out = Vec::new();
    for l in links {
        if l.char_end <= line_start || l.char_start >= line_end {
            continue;
        }
        let lo = l.char_start.max(line_start) - line_start;
        let hi = l.char_end.min(line_end) - line_start;
        if hi > lo {
            out.push(WrappedLinkSpan {
                char_start: lo,
                char_end: hi,
                target: l.target.clone(),
                raw: l.raw.clone(),
            });
        }
    }
    out
}

/// Split a GFM pipe-table row into trimmed cell strings, respecting `\|` escapes and `` `a | b` ``
/// inline code spans so pipes inside code or escaped pipes never split columns.
#[must_use]
pub fn split_gfm_table_row(line: &str) -> Vec<String> {
    let mut s = line.trim();
    if let Some(rest) = s.strip_prefix('|') {
        s = rest;
    }
    if s.ends_with('|') {
        let mut backslashes = 0usize;
        for b in s[..s.len() - 1].bytes().rev() {
            if b == b'\\' {
                backslashes += 1;
            } else {
                break;
            }
        }
        if backslashes.is_multiple_of(2) {
            s = &s[..s.len() - 1];
        }
    }

    let mut cells = Vec::new();
    let mut cur = String::new();
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut in_code = false;

    while i < len {
        match bytes[i] {
            b'\\' if i + 1 < len && bytes[i + 1] == b'|' => {
                cur.push('|');
                i += 2;
            }
            b'`' => {
                in_code = !in_code;
                cur.push('`');
                i += 1;
            }
            b'|' if !in_code => {
                cells.push(cur.trim().to_owned());
                cur.clear();
                i += 1;
            }
            _ => {
                let ch = s[i..].chars().next().unwrap_or('\0');
                cur.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    cells.push(cur.trim().to_owned());
    cells
}

/// True when `line` contains at least one unescaped `|` outside inline code spans.
#[must_use]
pub fn has_unescaped_pipe(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut in_code = false;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if !in_code && i + 1 < bytes.len() => i += 2,
            b'`' => {
                in_code = !in_code;
                i += 1;
            }
            b'|' if !in_code => return true,
            _ => i += 1,
        }
    }
    false
}

/// Parse a GFM alignment separator row (`|---|:---:|---:|`). Returns `None` if any cell is not a
/// valid separator.
#[must_use]
pub fn parse_gfm_separator_row(line: &str) -> Option<Vec<TableAlign>> {
    let trimmed = line.trim();
    if !trimmed.contains('-') || !has_unescaped_pipe(trimmed) {
        return None;
    }
    let cells = split_gfm_table_row(trimmed);
    if cells.is_empty() {
        return None;
    }
    let mut aligns = Vec::with_capacity(cells.len());
    for c in cells {
        let t = c.trim();
        if t.is_empty() {
            return None;
        }
        let left_colon = t.starts_with(':');
        let right_colon = t.ends_with(':');
        let inner = t.strip_prefix(':').unwrap_or(t);
        let inner = inner.strip_suffix(':').unwrap_or(inner);
        if inner.is_empty() || !inner.bytes().all(|b| b == b'-') {
            return None;
        }
        let align = match (left_colon, right_colon) {
            (true, true) => TableAlign::Center,
            (false, true) => TableAlign::Right,
            _ => TableAlign::Left,
        };
        aligns.push(align);
    }
    Some(aligns)
}

/// True if `line` is a streaming/partial GFM separator being typed (e.g. `|---` or `|---|---`).
#[must_use]
pub fn is_streaming_gfm_separator(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('|')
        && t.contains('-')
        && t.bytes()
            .all(|b| matches!(b, b'|' | b'-' | b':' | b' ' | b'\t'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::links::FileRefTarget;

    #[test]
    fn inline_spans_preserve_markdown_links_autolinks_and_strip_unsafe_schemes() {
        let raw = "Read [Stage Guide](docs/stage-guide.md#L10), visit https://example.org, \
                   edit `src/main.rs:42`, and ignore [xss](javascript:alert(1)).";
        let spans = parse_inline_spans(raw);
        let targets: Vec<(&str, &LinkKind)> = spans
            .iter()
            .filter_map(|s| s.target.as_ref().map(|t| (s.text.as_str(), t)))
            .collect();
        assert_eq!(targets.len(), 3);
        assert_eq!(targets[0].0, "Stage Guide");
        assert_eq!(
            targets[0].1,
            &LinkKind::FileRef(FileRefTarget {
                path: "docs/stage-guide.md".to_owned(),
                line: Some(10),
                col: None,
                end_line: None,
                host: None,
            })
        );
        assert_eq!(
            targets[1],
            (
                "https://example.org",
                &LinkKind::WebUrl("https://example.org".to_owned())
            )
        );
        assert_eq!(targets[2].0, "src/main.rs:42");
        // Unsafe javascript: link was neutralized to plain text without target.
        let joined: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert!(joined.contains("and ignore xss."));
        assert!(!joined.contains("javascript:"));
        assert!(spans
            .iter()
            .filter(|s| s.target.is_some())
            .all(|s| !s.text.contains("xss")));

        // An unclosed `[` earlier in the line must not swallow a following `[label](url)`.
        let unbalanced = parse_inline_spans("arr[0 see [Docs](https://example.org/docs)!");
        assert!(unbalanced.iter().any(|s| {
            s.text == "Docs"
                && s.target == Some(LinkKind::WebUrl("https://example.org/docs".to_owned()))
        }));
    }

    #[test]
    fn layout_markdown_snippet_preserves_file_ref_raw_target_and_distinct_adjacent_links() {
        let lines = layout_markdown_snippet(
            "Compare [One](https://example.org) [Two](https://example.org) and [Guide](docs/stage-guide.md#L10).",
            600.0,
            13.0,
        );
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].links.len(), 3);
        assert_eq!(lines[0].links[0].raw, "https://example.org");
        assert_eq!(lines[0].links[1].raw, "https://example.org");
        assert_eq!(lines[0].links[2].raw, "docs/stage-guide.md:10");
        assert_eq!(
            lines[0]
                .text
                .chars()
                .skip(lines[0].links[0].char_start)
                .take(lines[0].links[0].char_end - lines[0].links[0].char_start)
                .collect::<String>(),
            "One"
        );
        assert_eq!(
            lines[0]
                .text
                .chars()
                .skip(lines[0].links[1].char_start)
                .take(lines[0].links[1].char_end - lines[0].links[1].char_start)
                .collect::<String>(),
            "Two"
        );
    }

    #[test]
    fn wrapped_markdown_links_project_char_spans_across_line_breaks() {
        let md = "Open [Stage Reference Document](https://example.org/docs) right now.";
        let sections = parse_guide_markdown(md);
        assert_eq!(sections.len(), 1);
        let lines = layout_guide_section(&sections[0], 170.0, 13.0);
        assert!(lines.len() >= 2, "expected wrapping into >=2 lines");
        let link_chunks: Vec<String> = lines
            .iter()
            .flat_map(|l| {
                l.links.iter().map(|sp| {
                    l.text
                        .chars()
                        .skip(sp.char_start)
                        .take(sp.char_end - sp.char_start)
                        .collect::<String>()
                })
            })
            .collect();
        assert!(!link_chunks.is_empty());
        assert_eq!(link_chunks.join(" "), "Stage Reference Document");
    }

    #[test]
    fn plain_text_layout_tracks_line_numbers_and_autolinks() {
        let src = "fn main() {\n    // see https://example.org/help\n    let _ = 1;\n}\n";
        let lines = layout_plain_text(src, 520.0, 13.0);
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].source_line, Some(1));
        assert_eq!(lines[1].source_line, Some(2));
        assert_eq!(lines[1].links.len(), 1);
        assert_eq!(
            lines[1].links[0].target,
            LinkKind::WebUrl("https://example.org/help".to_owned())
        );
        assert_eq!(
            lines[1]
                .text
                .chars()
                .skip(lines[1].links[0].char_start)
                .take(lines[1].links[0].char_end - lines[1].links[0].char_start)
                .collect::<String>(),
            "https://example.org/help"
        );
    }

    #[test]
    fn wrap_chars_and_links_never_split_grapheme_clusters_and_respect_display_columns() {
        let sample = "👨‍👩‍👧👍🏽❤️❤︎🇺🇸🇯🇵e\u{0301}漢語";
        let expected_clusters: Vec<&str> = grapheme_clusters(sample)
            .map(|(cluster, _)| cluster)
            .collect();
        for width in [1, 2, 3, 4, 5, 7] {
            let wrapped = wrap_chars(sample, width);
            assert!(!wrapped.is_empty());
            let rejoined: String = wrapped.concat();
            assert_eq!(rejoined, sample, "width={width} lost or mutated text");
            // Every wrapped line must re-segment into a contiguous run of whole original clusters.
            let line_clusters: Vec<&str> = wrapped
                .iter()
                .flat_map(|line| grapheme_clusters(line).map(|(c, _)| c))
                .collect();
            assert_eq!(
                line_clusters, expected_clusters,
                "width={width} split a grapheme cluster: {wrapped:?}"
            );
            if width >= 2 {
                for line in &wrapped {
                    assert!(
                        display_width(line) <= width,
                        "width={width}: line {line:?} has display_width {}",
                        display_width(line)
                    );
                }
            }
        }

        // Wrapped link with wide emoji & combining marks preserves exact scalar link offsets.
        let md = "👨‍👩‍👧 e\u{0301} [漢語Guide](https://example.org/u) 🇺🇸";
        let (clean, links) = flatten_inline_spans(md);
        let wrapped = wrap_text_with_links(&clean, &links, 7);
        assert!(wrapped.len() >= 2);
        let recovered: Vec<String> = wrapped
            .iter()
            .flat_map(|(line, ls)| {
                ls.iter().map(|sp| {
                    line.chars()
                        .skip(sp.char_start)
                        .take(sp.char_end - sp.char_start)
                        .collect::<String>()
                })
            })
            .collect();
        assert_eq!(recovered.concat(), "漢語Guide");

        // Literal code-line wrapping never splits clusters either.
        let literal = "👨‍👩‍👧👍🏽🇺🇸🇯🇵https://example.org/x";
        let lit_wrapped = wrap_literal_line_with_links(literal, 9, "  ");
        assert!(lit_wrapped.len() >= 2);
        let lit_clusters: Vec<&str> = lit_wrapped
            .iter()
            .enumerate()
            .flat_map(|(idx, (line, _))| {
                let body = if idx == 0 {
                    line.as_str()
                } else {
                    line.strip_prefix("  ").unwrap_or(line.as_str())
                };
                grapheme_clusters(body).map(|(c, _)| c)
            })
            .collect();
        let expected_lit: Vec<&str> = grapheme_clusters(literal).map(|(c, _)| c).collect();
        assert_eq!(lit_clusters, expected_lit);
        for (line, _) in &lit_wrapped {
            assert!(
                display_width(line) <= 9,
                "literal line overflowed: {line:?}"
            );
        }
    }

    #[test]
    fn parse_rich_inline_extracts_bold_code_strike_italic_and_links() {
        let (text, styles, links) =
            parse_rich_inline("**Bold** `code` ~~old~~ *(note)* [docs](https://example.org)");
        assert_eq!(text, "Bold code old (note) docs");
        assert!(styles.iter().any(|s| {
            s.kind == StyledRunKind::Bold
                && slice_chars(&text, s.char_start, s.char_end) == Some("Bold")
        }));
        assert!(styles.iter().any(|s| {
            s.kind == StyledRunKind::Code
                && slice_chars(&text, s.char_start, s.char_end) == Some("code")
        }));
        assert!(styles.iter().any(|s| {
            s.kind == StyledRunKind::Strike
                && slice_chars(&text, s.char_start, s.char_end) == Some("old")
        }));
        assert_eq!(links.len(), 1);
        assert_eq!(
            slice_chars(&text, links[0].char_start, links[0].char_end),
            Some("docs")
        );
    }

    #[test]
    fn wrap_rich_text_remaps_style_and_link_spans_across_lines() {
        let (text, styles, links) =
            parse_rich_inline("Check **super important** [reference](https://example.org/r) now");
        let lines = wrap_rich_text(&text, &styles, &links, 14);
        assert!(lines.len() >= 3);
        let bold_parts: Vec<&str> = lines
            .iter()
            .flat_map(|l| {
                l.styles
                    .iter()
                    .filter(|s| s.kind == StyledRunKind::Bold)
                    .filter_map(|s| slice_chars(&l.text, s.char_start, s.char_end))
            })
            .collect();
        assert_eq!(bold_parts.join(" "), "super important");
        let link_parts: Vec<&str> = lines
            .iter()
            .flat_map(|l| {
                l.links
                    .iter()
                    .filter_map(|sp| slice_chars(&l.text, sp.char_start, sp.char_end))
            })
            .collect();
        assert_eq!(link_parts.concat(), "reference");
    }

    #[test]
    fn gfm_table_row_respects_code_spans_and_escaped_pipes() {
        assert_eq!(
            split_gfm_table_row(r"| `a | b` | c \| d | plain |"),
            vec!["`a | b`", "c | d", "plain"]
        );
        assert!(has_unescaped_pipe("a | b"));
        assert!(!has_unescaped_pipe(r"`a | b` and c \| d"));
    }

    #[test]
    fn gfm_separator_row_parses_alignments_and_detects_streaming() {
        assert_eq!(
            parse_gfm_separator_row("| :--- | :---: | ---: | --- |"),
            Some(vec![
                TableAlign::Left,
                TableAlign::Center,
                TableAlign::Right,
                TableAlign::Left,
            ])
        );
        assert_eq!(parse_gfm_separator_row("| a | b |"), None);
        assert!(is_streaming_gfm_separator("|---"));
        assert!(is_streaming_gfm_separator("| --- | :--"));
        assert!(!is_streaming_gfm_separator("| foo | bar |"));
    }
}
