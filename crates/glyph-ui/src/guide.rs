//! Native floating two-pane Stage User Guide viewer & zero-dependency Markdown renderer.
//!
//! Parses `docs/stage-guide.md` directly into top-level (`## `) sections, strips HTML comment
//! fences (`<!-- ... -->`), wraps prose/bullets/code/tables strictly on UTF-8 character
//! boundaries, and emits a deterministic [`UiDrawList`] matching Stage's opaque floating window
//! aesthetic (zero `egui`, zero extra crate dependencies).

use serde::{Deserialize, Serialize};

use crate::draw::{
    approx_text_width, clean_color, clip_to_bounds, safe_border, safe_radius, text_y_centered,
    UiDrawList, UiHitBox, UiRect, UiText,
};
use crate::layout::clean_non_neg;
use crate::theme::{Color, ThemeTokens};

/// Default logical window size `(width, height)` for the floating Stage User Guide window.
pub const GUIDE_DEFAULT_SIZE: (f32, f32) = (860.0, 620.0);

const HEADER_H: f32 = 36.0;
const FOOTER_H: f32 = 38.0;
const CONTENT_PAD: f32 = 12.0;
const CONTENT_GAP: f32 = 7.0;
const SEARCH_BAR_H: f32 = 30.0;
const SECTION_HEADER_H: f32 = 26.0;
const LINE_H: f32 = 20.0;
const SCROLLBAR_W: f32 = 5.0;
const SCROLLBAR_GAP: f32 = 8.0;

/// One parsed top-level (`## `) section of a Markdown guide document.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuideSection {
    /// Stable lowercase slug derived from `title` (e.g. `"overview-groups"`).
    pub id: String,
    /// Human-readable heading text (without leading `## `).
    pub title: String,
    /// Ordered Markdown blocks inside this section.
    pub blocks: Vec<GuideBlock>,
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

/// One left-pane navigation tab in [`GuideModel`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuideTabItem {
    pub id: String,
    pub title: String,
    pub active: bool,
    /// Optional match count badge shown while a search filter is active.
    pub match_count: Option<usize>,
}

/// Visual styling variant for a single wrapped line inside the guide content viewport.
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

/// One pre-wrapped visual line inside the scrollable right pane of [`GuideModel`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuideDisplayLine {
    pub kind: GuideLineKind,
    pub text: String,
}

/// Complete view model rendered by [`build_guide`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuideModel {
    pub tabs: Vec<GuideTabItem>,
    pub active_title: String,
    pub active_index: usize,
    pub section_count: usize,
    pub search_query: String,
    pub search_focused: bool,
    pub search_match_count: usize,
    pub lines: Vec<GuideDisplayLine>,
    pub scroll_offset: usize,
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

/// Strip HTML comments (`<!-- ... -->`) across non-code Markdown lines while preserving
/// line count structure and avoiding phantom blank lines from comment-only lines.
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

/// Remove paired inline Markdown syntax (`` `code` ``, `**bold**`, `[label](url)`) safely on UTF-8
/// character boundaries without panicking on unclosed delimiters or multi-byte characters.
#[must_use]
pub fn clean_inline_markdown(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < len {
        // Backslash escape for punctuation (`\|`, `\*`, `` \` ``).
        if chars[i] == '\\' && i + 1 < len && matches!(chars[i + 1], '|' | '*' | '`' | '[' | ']') {
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        // Inline code span `` `...` ``.
        if chars[i] == '`' {
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '`') {
                for &c in &chars[i + 1..i + 1 + rel_end] {
                    out.push(c);
                }
                i += rel_end + 2;
                continue;
            }
        }
        // Bold `**...**`.
        if i + 1 < len && chars[i] == '*' && chars[i + 1] == '*' {
            let mut j = i + 2;
            let mut found = None;
            while j + 1 < len {
                if chars[j] == '*' && chars[j + 1] == '*' {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                let inner: String = chars[i + 2..end].iter().collect();
                out.push_str(&clean_inline_markdown(&inner));
                i = end + 2;
                continue;
            }
        }
        // Markdown link `[label](url)` -> `label`.
        if chars[i] == '[' {
            if let Some(close_br) = chars[i + 1..].iter().position(|&c| c == ']') {
                let after = i + 1 + close_br + 1;
                if after < len && chars[after] == '(' {
                    if let Some(close_pa) = chars[after + 1..].iter().position(|&c| c == ')') {
                        let label: String = chars[i + 1..i + 1 + close_br].iter().collect();
                        out.push_str(&clean_inline_markdown(&label));
                        i = after + 1 + close_pa + 1;
                        continue;
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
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

fn parse_bullet_line(line: &str) -> Option<(String, u8, String)> {
    let leading_spaces = line.chars().take_while(|&c| c == ' ').count();
    let indent = (leading_spaces / 2).min(3) as u8;
    let rest = line[leading_spaces..].trim_end();
    if let Some(text) = rest.strip_prefix("- ").or_else(|| rest.strip_prefix("* ")) {
        return Some(("•".to_owned(), indent, clean_inline_markdown(text.trim())));
    }
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 && digits <= 3 {
        let after = &rest[digits..];
        if let Some(text) = after.strip_prefix(". ") {
            let marker = format!("{}.", &rest[..digits]);
            return Some((marker, indent, clean_inline_markdown(text.trim())));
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

/// Parse a Markdown document into ordered top-level (`## `) [`GuideSection`]s.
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
        let joined = clean_inline_markdown(&buf.join(" "));
        buf.clear();
        if !joined.is_empty() {
            if let Some(s) = sec.as_mut() {
                s.blocks.push(GuideBlock::Paragraph(joined));
            }
        }
    };

    let ensure_section = |sec: &mut Option<GuideSection>| {
        if sec.is_none() {
            *sec = Some(GuideSection {
                id: "overview".to_owned(),
                title: "Overview".to_owned(),
                blocks: Vec::new(),
            });
        }
    };

    let raw_lines: Vec<&str> = markdown.lines().collect();
    let mut idx = 0;
    while idx < raw_lines.len() {
        let raw_line = raw_lines[idx];
        let trimmed_raw = raw_line.trim();

        // Fenced code blocks take precedence over all other Markdown/HTML syntax.
        if in_code {
            if trimmed_raw.starts_with("```") {
                if let Some(s) = current.as_mut() {
                    s.blocks.push(GuideBlock::CodeBlock {
                        lang: std::mem::take(&mut code_lang),
                        lines: std::mem::take(&mut code_lines),
                    });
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

        // Document title (`# ...`) before sections is skipped when sections follow.
        if trimmed.starts_with("# ") && !trimmed.starts_with("## ") {
            flush_paragraph(&mut current, &mut paragraph_buf);
            idx += 1;
            continue;
        }

        // Top-level section (`## Title`).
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
            });
            idx += 1;
            continue;
        }

        // Subheading (`### `, `#### `, ...).
        if trimmed.starts_with("### ")
            || trimmed.starts_with("#### ")
            || trimmed.starts_with("##### ")
        {
            flush_paragraph(&mut current, &mut paragraph_buf);
            ensure_section(&mut current);
            let text = clean_inline_markdown(trimmed.trim_start_matches('#').trim());
            if !text.is_empty() {
                if let Some(s) = current.as_mut() {
                    s.blocks.push(GuideBlock::Subheading(text));
                }
            }
            idx += 1;
            continue;
        }

        // Start fenced code block.
        if let Some(rest) = trimmed.strip_prefix("```") {
            flush_paragraph(&mut current, &mut paragraph_buf);
            ensure_section(&mut current);
            in_code = true;
            code_lang = rest.trim().to_owned();
            code_lines.clear();
            idx += 1;
            continue;
        }

        // Horizontal rule.
        if is_horizontal_rule(trimmed) {
            flush_paragraph(&mut current, &mut paragraph_buf);
            ensure_section(&mut current);
            if let Some(s) = current.as_mut() {
                s.blocks.push(GuideBlock::Rule);
            }
            idx += 1;
            continue;
        }

        // Pipe table: consume contiguous `| ... |` lines (ignoring comment lines inside).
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
                s.blocks.push(GuideBlock::Table { headers, rows });
            }
            continue;
        }

        // Bullet or numbered list item.
        if let Some((marker, indent, text)) = parse_bullet_line(&cleaned_line) {
            flush_paragraph(&mut current, &mut paragraph_buf);
            ensure_section(&mut current);
            if let Some(s) = current.as_mut() {
                s.blocks.push(GuideBlock::Bullet {
                    marker,
                    indent,
                    text,
                });
            }
            idx += 1;
            continue;
        }

        // Default: accumulate into a prose paragraph (collecting body prose into an implicit
        // `"overview"` section when the document has no `## ` headings at all).
        if current.is_none() && !has_h2 {
            ensure_section(&mut current);
        }
        if current.is_some() {
            paragraph_buf.push(trimmed.to_owned());
        }
        idx += 1;
    }

    // Flush any unterminated code block or paragraph cleanly.
    if in_code && !code_lines.is_empty() {
        if let Some(s) = current.as_mut() {
            s.blocks.push(GuideBlock::CodeBlock {
                lang: code_lang,
                lines: code_lines,
            });
        }
    }
    flush_paragraph(&mut current, &mut paragraph_buf);
    if let Some(last) = current {
        sections.push(last);
    }
    sections
}

/// Wrap `text` into lines of at most `max_chars` Unicode scalar values, preferring word
/// boundaries and breaking oversized words strictly on UTF-8 `char` boundaries.
#[must_use]
pub fn wrap_chars(text: &str, max_chars: usize) -> Vec<String> {
    let limit = max_chars.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut cur_len = 0usize;

    for word in text.split_whitespace() {
        let word_len = word.chars().count();
        if cur_len == 0 {
            if word_len <= limit {
                current.push_str(word);
                cur_len = word_len;
            } else {
                push_hard_wrapped(&mut lines, &mut current, &mut cur_len, word, limit);
            }
        } else if cur_len + 1 + word_len <= limit {
            current.push(' ');
            current.push_str(word);
            cur_len += 1 + word_len;
        } else {
            lines.push(std::mem::take(&mut current));
            cur_len = 0;
            if word_len <= limit {
                current.push_str(word);
                cur_len = word_len;
            } else {
                push_hard_wrapped(&mut lines, &mut current, &mut cur_len, word, limit);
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
    cur_len: &mut usize,
    word: &str,
    limit: usize,
) {
    for ch in word.chars() {
        if *cur_len >= limit {
            lines.push(std::mem::take(current));
            *cur_len = 0;
        }
        current.push(ch);
        *cur_len += 1;
    }
}

/// Wrap a literal code line preserving leading indentation while never panicking on UTF-8.
fn wrap_code_line(line: &str, max_chars: usize) -> Vec<String> {
    let limit = max_chars.max(8);
    if line.is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut count = 0usize;
    for ch in line.chars() {
        if count >= limit {
            out.push(std::mem::take(&mut buf));
            buf.push_str("  ");
            count = 2;
        }
        buf.push(ch);
        count += 1;
    }
    if !buf.is_empty() {
        out.push(buf);
    }
    out
}

/// Compute the right-pane text budget in pixels for a guide window of `size`.
#[must_use]
pub fn guide_content_width_px(size: (f32, f32)) -> f32 {
    let w = clean_non_neg(size.0);
    let sidebar_w = guide_sidebar_width(w);
    let pane_w = (w - sidebar_w).max(0.0);
    (pane_w - CONTENT_PAD * 2.0 - SCROLLBAR_W - SCROLLBAR_GAP).max(80.0)
}

fn guide_sidebar_width(window_w: f32) -> f32 {
    (window_w * 0.24).clamp(160.0, 214.0).min(window_w * 0.42)
}

/// Compute how many wrapped visual lines fit inside the right-hand viewport for a given `size`.
#[must_use]
pub fn guide_visible_lines(size: (f32, f32)) -> usize {
    let h = clean_non_neg(size.1);
    let header_h = HEADER_H.min(h * 0.2);
    let footer_h = FOOTER_H.min(h * 0.2);
    let body_h = (h - header_h - footer_h).max(0.0);
    let view_h =
        (body_h - CONTENT_PAD * 2.0 - SEARCH_BAR_H - CONTENT_GAP - SECTION_HEADER_H - CONTENT_GAP)
            .max(0.0);
    (view_h / LINE_H).floor() as usize
}

/// Lay out one [`GuideSection`] into wrapped [`GuideDisplayLine`]s for `content_width_px` and
/// `font_px`.
#[must_use]
pub fn layout_guide_section(
    section: &GuideSection,
    content_width_px: f32,
    font_px: f32,
) -> Vec<GuideDisplayLine> {
    let small_px = (clean_non_neg(font_px).clamp(9.0, 18.0) - 1.5).clamp(8.5, 15.0);
    let tiny_px = (clean_non_neg(font_px).clamp(9.0, 18.0) - 2.5).clamp(8.0, 14.0);
    let body_chars = ((content_width_px - 8.0).max(60.0) / (small_px * 0.6))
        .floor()
        .max(16.0) as usize;
    let code_chars = ((content_width_px - 22.0).max(60.0) / (tiny_px * 0.6))
        .floor()
        .max(16.0) as usize;

    let mut out: Vec<GuideDisplayLine> = Vec::new();
    for (idx, block) in section.blocks.iter().enumerate() {
        if idx > 0 && !matches!(out.last().map(|l| &l.kind), Some(GuideLineKind::Blank)) {
            out.push(GuideDisplayLine {
                kind: GuideLineKind::Blank,
                text: String::new(),
            });
        }
        push_block_lines(block, body_chars, code_chars, &mut out);
    }
    out
}

fn push_block_lines(
    block: &GuideBlock,
    body_chars: usize,
    code_chars: usize,
    out: &mut Vec<GuideDisplayLine>,
) {
    match block {
        GuideBlock::Subheading(title) => {
            for wrapped in wrap_chars(title, body_chars.saturating_sub(2).max(12)) {
                out.push(GuideDisplayLine {
                    kind: GuideLineKind::Subheading,
                    text: wrapped,
                });
            }
        }
        GuideBlock::Paragraph(text) => {
            for wrapped in wrap_chars(text, body_chars) {
                out.push(GuideDisplayLine {
                    kind: GuideLineKind::Paragraph,
                    text: wrapped,
                });
            }
        }
        GuideBlock::Bullet {
            marker,
            indent,
            text,
        } => {
            let extra_indent = usize::from(*indent) * 3 + marker.chars().count() + 2;
            let limit = body_chars.saturating_sub(extra_indent).max(14);
            for (i, wrapped) in wrap_chars(text, limit).into_iter().enumerate() {
                out.push(GuideDisplayLine {
                    kind: GuideLineKind::Bullet {
                        marker: marker.clone(),
                        indent: *indent,
                        continuation: i > 0,
                    },
                    text: wrapped,
                });
            }
        }
        GuideBlock::CodeBlock { lang, lines } => {
            let mut expanded: Vec<String> = Vec::new();
            if !lang.is_empty() && lines.is_empty() {
                expanded.push(lang.clone());
            }
            for raw in lines {
                expanded.extend(wrap_code_line(raw, code_chars));
            }
            let total = expanded.len();
            for (i, text) in expanded.into_iter().enumerate() {
                out.push(GuideDisplayLine {
                    kind: GuideLineKind::Code {
                        first: i == 0,
                        last: i + 1 == total,
                    },
                    text,
                });
            }
        }
        GuideBlock::Table { headers, rows } => {
            push_table_lines(headers, rows, code_chars, out);
        }
        GuideBlock::Rule => {
            out.push(GuideDisplayLine {
                kind: GuideLineKind::Rule,
                text: String::new(),
            });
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
        out.push(GuideDisplayLine {
            kind: GuideLineKind::TableHeader,
            text: wrapped,
        });
    }

    // Compact 2-column mode when left column stays comfortably narrow.
    let col0_max = rows
        .iter()
        .filter_map(|r| r.first())
        .map(|c| c.chars().count())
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
            for (i, wrapped) in wrap_chars(&combined, limit).into_iter().enumerate() {
                out.push(GuideDisplayLine {
                    kind: GuideLineKind::TableRow { alt, lead: i == 0 },
                    text: wrapped,
                });
            }
            continue;
        }

        // Structured multi-column record layout (clean for 3–6 column reference tables).
        let (lead, detail) = format_record_row(headers, row);
        for wrapped in wrap_chars(&lead, limit) {
            out.push(GuideDisplayLine {
                kind: GuideLineKind::TableRow { alt, lead: true },
                text: wrapped,
            });
        }
        if !detail.is_empty() {
            for wrapped in wrap_chars(&detail, limit.saturating_sub(2).max(16)) {
                out.push(GuideDisplayLine {
                    kind: GuideLineKind::TableRow { alt, lead: false },
                    text: wrapped,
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
            // Lead line: up to first 3 informative fields; detail line: remaining fields.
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

#[derive(Clone, Copy)]
struct Look {
    fill: Color,
    border: Color,
    border_width: f32,
    text: Color,
}

impl Look {
    const fn new(fill: Color, border: Color, border_width: f32, text: Color) -> Self {
        Self {
            fill,
            border,
            border_width,
            text,
        }
    }
}

/// Build the native floating two-pane Stage User Guide window surface.
///
/// All geometry is deterministic, finite, clamped inside `(0..size.0, 0..size.1)`, and passes
/// [`crate::validate_draw_list`].
#[must_use]
pub fn build_guide(model: &GuideModel, size: (f32, f32), theme: &ThemeTokens) -> UiDrawList {
    let (w, h) = (clean_non_neg(size.0), clean_non_neg(size.1));
    let font_px = clean_non_neg(theme.font_px).clamp(9.0, 18.0);
    let mut p = Painter {
        dl: UiDrawList::new(w, h),
        theme,
        font_px,
        small_px: (font_px - 1.5).clamp(8.5, 15.0),
        tiny_px: (font_px - 2.5).clamp(8.0, 14.0),
    };
    let Some(card) = p.clip([0.0, 0.0, w, h]) else {
        return p.dl;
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
        return p.dl;
    }

    let header_h = HEADER_H.min(h * 0.2);
    let footer_h = FOOTER_H.min(h * 0.2);
    let sidebar_w = guide_sidebar_width(w);
    let body_h = h - (header_h + footer_h);

    if let Some(rect) = p.clip([0.0, 0.0, w, header_h]) {
        p.header(rect);
    }
    if let Some(rect) = p.clip([0.0, header_h, sidebar_w, body_h]) {
        p.sidebar(rect, &model.tabs, model.active_index);
    }
    if let Some(rect) = p.clip([sidebar_w, header_h, w - sidebar_w, body_h]) {
        p.content(rect, model);
    }
    if let Some(rect) = p.clip([0.0, header_h + body_h, w, footer_h]) {
        p.footer(rect, model);
    }
    p.dl
}

struct Painter<'a> {
    dl: UiDrawList,
    theme: &'a ThemeTokens,
    font_px: f32,
    small_px: f32,
    tiny_px: f32,
}

impl Painter<'_> {
    fn clip(&self, rect: [f32; 4]) -> Option<[f32; 4]> {
        clip_to_bounds(rect, self.dl.size)
    }

    fn outlined(
        &mut self,
        rect: [f32; 4],
        fill: Color,
        (border, border_width): (Color, f32),
        radius: f32,
        z: f32,
    ) {
        self.dl.rects.push(UiRect {
            rect,
            fill: clean_color(fill.0),
            border: clean_color(border.0),
            border_width: safe_border(border_width, rect),
            radius: safe_radius(radius, rect),
            corners: 0,
            z,
        });
    }

    fn flat(&mut self, rect: [f32; 4], fill: Color, radius: f32, z: f32) {
        self.outlined(rect, fill, (Color([0.0; 4]), 0.0), radius, z);
    }

    fn bar(&mut self, rect: [f32; 4], fill: Color, corners: u32) {
        let t = self.theme;
        self.outlined(
            rect,
            fill.with_alpha(1.0),
            (t.border_subtle, 1.0),
            t.radius_md,
            0.05,
        );
        if let Some(bar) = self.dl.rects.last_mut() {
            bar.corners = corners;
        }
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
        let s = text.into();
        if s.is_empty() || max_width <= 0.0 {
            return;
        }
        self.dl.texts.push(UiText {
            pos,
            text: s,
            color: clean_color(color.0),
            font_px: font_px.clamp(8.0, 24.0),
            max_width: Some(clean_non_neg(max_width)),
            z,
        });
    }

    fn hit(&mut self, id: impl Into<String>, rect: [f32; 4]) {
        self.dl.hit_boxes.push(UiHitBox {
            id: id.into(),
            rect,
        });
    }

    fn button(&mut self, rect: [f32; 4], label: &str, id: &str, look: Look, font_px: f32, z: f32) {
        let Some(rect) = self.clip(rect) else {
            return;
        };
        let outline = (look.border, look.border_width);
        self.outlined(rect, look.fill, outline, self.theme.radius_sm, z);
        if rect[2] > 6.0 && !label.is_empty() {
            let pad = ((rect[2] - approx_text_width(label, font_px)).max(0.0) * 0.5)
                .max(4.0)
                .min(rect[2] * 0.5);
            let pos = [rect[0] + pad, text_y_centered(rect, font_px)];
            let max_width = (rect[2] - 8.0).max(0.0);
            self.text(pos, label, look.text, font_px, max_width, z + 0.04);
        }
        self.hit(id, rect);
    }

    fn header(&mut self, bar: [f32; 4]) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        self.bar(bar, t.bg_raised, 4 | 8);
        // Header drag hit box is emitted before close button so close wins on overlap.
        self.hit("guide:header", bar);
        let accent = [bar[0] + 12.0, bar[1] + 9.0, 4.0, (bar[3] - 18.0).max(4.0)];
        if let Some(accent) = self.clip(accent) {
            self.flat(accent, t.accent, 2.0, 0.1);
        }
        let title = "Stage User Guide";
        let title_px = (self.font_px + 1.0).clamp(10.0, 19.0);
        let title_pos = [bar[0] + 24.0, text_y_centered(bar, title_px)];
        self.text(
            title_pos,
            title,
            t.text_primary,
            title_px,
            (bar[2] - 160.0).max(40.0),
            0.12,
        );

        let size = (bar[3] - 12.0).clamp(18.0, 24.0);
        let close_x = bar[0] + bar[2] - size - 8.0;
        if bar[2] >= 460.0 {
            let hint = "drag bar to move";
            let w = approx_text_width(hint, tiny_px);
            let pos = [close_x - w - 12.0, text_y_centered(bar, tiny_px)];
            self.text(pos, hint, t.text_muted, tiny_px, w + 4.0, 0.12);
        }
        let close = [close_x, bar[1] + (bar[3] - size) * 0.5, size, size];
        let look = Look::new(t.bg_panel, t.border_subtle, 1.0, t.text_primary);
        self.button(close, "×", "guide:close", look, self.font_px, 0.14);
    }

    fn sidebar(&mut self, rail: [f32; 4], tabs: &[GuideTabItem], active_index: usize) {
        const PAD: f32 = 8.0;
        const TAB_H: f32 = 28.0;
        const TAB_GAP: f32 = 4.0;
        let (t, tiny_px) = (self.theme, self.tiny_px);
        self.flat(rail, t.bg_bar.with_alpha(1.0), 0.0, 0.04);
        if let Some(divider) = self.clip([rail[0] + rail[2] - 1.0, rail[1], 1.0, rail[3]]) {
            self.flat(divider, t.border_subtle, 0.0, 0.08);
        }

        let avail_h = (rail[3] - PAD * 2.0).max(0.0);
        let max_fit = ((avail_h + TAB_GAP) / (TAB_H + TAB_GAP)).floor() as usize;
        if max_fit == 0 {
            return;
        }
        let start = if tabs.len() <= max_fit {
            0
        } else {
            active_index
                .saturating_sub(max_fit / 2)
                .min(tabs.len().saturating_sub(max_fit))
        };
        let end = (start + max_fit).min(tabs.len());

        let mut y = rail[1] + PAD;
        let tab_w = (rail[2] - PAD * 2.0 - 1.0).max(0.0);
        for tab in &tabs[start..end] {
            if y + TAB_H > rail[1] + rail[3] - PAD + 0.5 {
                break;
            }
            if let Some(rect) = self.clip([rail[0] + PAD, y, tab_w, TAB_H]) {
                self.tab(rect, tab);
            }
            y += TAB_H + TAB_GAP;
        }

        let hint_y = rail[1] + rail[3] - 46.0;
        if hint_y > y + 8.0 && rail[2] > 100.0 {
            let max_width = (rail[2] - PAD * 2.0).max(0.0);
            let hints = ["/: search  Esc: close", "Up/Dn/PgUp/PgDn", "Wheel: scroll"];
            for (i, hint) in hints.into_iter().enumerate() {
                let pos = [rail[0] + PAD, hint_y + i as f32 * (tiny_px + 3.0)];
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
            let bw = approx_text_width(&s, tiny_px) + 10.0;
            let bh = 16.0_f32.min(rect[3] - 6.0);
            let bx = rect[0] + rect[2] - bw - 5.0;
            let by = rect[1] + (rect[3] - bh) * 0.5;
            if let Some(badge) = self.clip([bx, by, bw, bh]) {
                self.flat(badge, t.bg_panel.with_alpha(0.8), t.radius_sm, 0.14);
                let tx = badge[0] + ((badge[2] - approx_text_width(&s, tiny_px)).max(0.0) * 0.5);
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

        if y + SEARCH_BAR_H <= bottom && w > 40.0 {
            self.search_bar([x, y, w, SEARCH_BAR_H], model);
            y += SEARCH_BAR_H + CONTENT_GAP;
        }

        let visible = guide_visible_lines(self.dl.size).max(1);
        let total = model.lines.len();
        let start = model.scroll_offset.min(total.saturating_sub(visible));
        let end = (start + visible).min(total);

        if y + SECTION_HEADER_H <= bottom && w > 20.0 {
            self.section_header([x, y, w, SECTION_HEADER_H], model, start, end, total);
            y += SECTION_HEADER_H + CONTENT_GAP;
        }

        let text_w = (w - SCROLLBAR_W - SCROLLBAR_GAP).max(20.0);
        let view_h = (bottom - y).max(0.0);
        if view_h < LINE_H {
            return;
        }

        for (slot, line) in model.lines[start..end].iter().enumerate() {
            let ly = y + slot as f32 * LINE_H;
            if ly + LINE_H > bottom + 0.5 {
                break;
            }
            self.draw_line([x, ly, text_w, LINE_H], line);
        }

        // Proportional vertical scrollbar indicator when content overflows the viewport.
        if total > visible && view_h >= 24.0 {
            let track_x = x + text_w + SCROLLBAR_GAP;
            if let Some(track) = self.clip([track_x, y, SCROLLBAR_W, view_h]) {
                self.flat(track, t.bg_raised.with_alpha(0.55), 2.5, 0.08);
                let frac = (visible as f32 / total as f32).clamp(0.08, 1.0);
                let thumb_h = (view_h * frac).max(18.0).min(view_h);
                let max_s = total.saturating_sub(visible).max(1) as f32;
                let progress = (start as f32 / max_s).clamp(0.0, 1.0);
                let thumb_y = y + (view_h - thumb_h) * progress;
                if let Some(thumb) = self.clip([track_x, thumb_y, SCROLLBAR_W, thumb_h]) {
                    self.flat(thumb, t.accent.with_alpha(0.75), 2.5, 0.12);
                }
            }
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
                "Type to filter guide across all sections...".to_owned()
            } else {
                "Press / or click to filter guide...".to_owned()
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

    fn section_header(
        &mut self,
        rect: [f32; 4],
        model: &GuideModel,
        start: usize,
        end: usize,
        total: usize,
    ) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        let [x, y, w, h] = rect;
        let scrolls = total > 0 && (start > 0 || end < total);
        let title_max = (w - if scrolls { 136.0 } else { 0.0 }).max(40.0);
        let title = if model.search_query.trim().is_empty() {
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
        if !scrolls {
            return;
        }
        const ARROW: f32 = 20.0;
        let down_x = x + w - ARROW;
        let up_x = down_x - ARROW - 4.0;
        let range = format!("{}-{end} / {total}", start + 1);
        let range_x = (up_x - approx_text_width(&range, tiny_px) - 8.0).max(x);
        self.text(
            [range_x, text_y_centered(rect, tiny_px)],
            range,
            t.text_muted,
            tiny_px,
            84.0,
            0.12,
        );
        for (ax, label, id, live) in [
            (up_x, "^", "guide:scroll_up", start > 0),
            (down_x, "v", "guide:scroll_down", end < total),
        ] {
            let color = if live {
                t.text_primary
            } else {
                t.text_muted.with_alpha(0.45)
            };
            let look = Look::new(t.bg_raised, t.border_subtle, 1.0, color);
            self.button(
                [ax, y + (h - ARROW) * 0.5, ARROW, ARROW],
                label,
                id,
                look,
                tiny_px,
                0.14,
            );
        }
    }

    fn draw_line(&mut self, rect: [f32; 4], line: &GuideDisplayLine) {
        let (t, small_px, tiny_px) = (self.theme, self.small_px, self.tiny_px);
        let [x, y, w, h] = rect;
        match &line.kind {
            GuideLineKind::Blank => {}
            GuideLineKind::Subheading => {
                self.text(
                    [x, text_y_centered(rect, self.font_px)],
                    &line.text,
                    t.accent,
                    self.font_px,
                    w,
                    0.12,
                );
                if let Some(u) = self.clip([x, y + h - 2.0, (w * 0.35).min(180.0), 1.0]) {
                    self.flat(u, t.accent.with_alpha(0.35), 0.0, 0.1);
                }
            }
            GuideLineKind::Paragraph => {
                self.text(
                    [x, text_y_centered(rect, small_px)],
                    &line.text,
                    t.text_primary,
                    small_px,
                    w,
                    0.12,
                );
            }
            GuideLineKind::Bullet {
                marker,
                indent,
                continuation,
            } => {
                let indent_px = f32::from(*indent) * 14.0;
                let text_offset = indent_px + 18.0;
                if !continuation {
                    self.text(
                        [x + indent_px + 2.0, text_y_centered(rect, small_px)],
                        marker,
                        t.accent,
                        small_px,
                        16.0,
                        0.12,
                    );
                }
                self.text(
                    [x + text_offset, text_y_centered(rect, small_px)],
                    &line.text,
                    t.text_primary,
                    small_px,
                    (w - text_offset).max(0.0),
                    0.12,
                );
            }
            GuideLineKind::Code { first, last } => {
                let corners = match (*first, *last) {
                    (true, true) => 0,
                    (true, false) => 4 | 8,
                    (false, true) => 1 | 2,
                    (false, false) => 0,
                };
                if let Some(bg) = self.clip([x, y, w, h]) {
                    let radius = if *first || *last { 4.0 } else { 0.0 };
                    self.flat(bg, t.bg_bar.with_alpha(0.95), radius, 0.08);
                    if let Some(last_r) = self.dl.rects.last_mut() {
                        last_r.corners = corners;
                    }
                }
                if let Some(stripe) = self.clip([x, y, 3.0, h]) {
                    self.flat(stripe, t.accent.with_alpha(0.65), 0.0, 0.1);
                }
                self.text(
                    [x + 10.0, text_y_centered(rect, tiny_px)],
                    &line.text,
                    t.text_primary,
                    tiny_px,
                    (w - 14.0).max(0.0),
                    0.14,
                );
            }
            GuideLineKind::TableHeader => {
                if let Some(bg) = self.clip([x, y, w, h]) {
                    self.flat(bg, t.bg_raised.with_alpha(0.85), 3.0, 0.08);
                }
                self.text(
                    [x + 8.0, text_y_centered(rect, tiny_px)],
                    &line.text,
                    t.accent,
                    tiny_px,
                    (w - 14.0).max(0.0),
                    0.14,
                );
            }
            GuideLineKind::TableRow { alt, lead } => {
                let alpha = if *alt { 0.38 } else { 0.16 };
                if let Some(bg) = self.clip([x, y, w, h]) {
                    self.flat(bg, t.bg_raised.with_alpha(alpha), 0.0, 0.08);
                }
                let (pad_x, color) = if *lead {
                    (8.0, t.text_primary)
                } else {
                    (16.0, t.text_muted)
                };
                self.text(
                    [x + pad_x, text_y_centered(rect, tiny_px)],
                    &line.text,
                    color,
                    tiny_px,
                    (w - pad_x - 6.0).max(0.0),
                    0.14,
                );
            }
            GuideLineKind::Rule => {
                if let Some(r) = self.clip([x, y + h * 0.5, w, 1.0]) {
                    self.flat(r, t.border_subtle, 0.0, 0.1);
                }
            }
            GuideLineKind::SearchSectionHeader { section_id } => {
                if let Some(bg) = self.clip([x, y + 1.0, w, (h - 2.0).max(4.0)]) {
                    self.outlined(
                        bg,
                        t.bg_selected.with_alpha(0.7),
                        (t.border_focused.with_alpha(0.75), 1.0),
                        t.radius_sm,
                        0.09,
                    );
                    self.text(
                        [bg[0] + 8.0, text_y_centered(bg, tiny_px)],
                        &line.text,
                        t.text_primary,
                        tiny_px,
                        (bg[2] - 16.0).max(0.0),
                        0.15,
                    );
                    self.hit(format!("guide:jump:{section_id}"), bg);
                }
            }
            GuideLineKind::EmptyNotice => {
                self.text(
                    [x + 6.0, text_y_centered(rect, small_px)],
                    &line.text,
                    t.text_muted,
                    small_px,
                    (w - 12.0).max(0.0),
                    0.12,
                );
            }
        }
    }

    fn footer(&mut self, bar: [f32; 4], model: &GuideModel) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        self.bar(bar, t.bg_bar, 1 | 2);

        let btn_h = (bar[3] - 12.0).clamp(18.0, 24.0);
        let btn_y = bar[1] + (bar[3] - btn_h) * 0.5;
        let next_w = 72.0;
        let prev_w = 72.0;
        let next_x = bar[0] + bar[2] - next_w - 10.0;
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

        let status = if model.section_count > 0 {
            format!(
                "Section {}/{}  ·  Up/Down/PgUp/PgDn scroll  ·  Esc close",
                model.active_index + 1,
                model.section_count
            )
        } else {
            "Esc close".to_owned()
        };
        let status_max = (prev_x - bar[0] - 20.0).max(0.0);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validate_draw_list;

    #[test]
    fn parser_strips_html_comments_and_splits_h2_sections() {
        let md = "\
# Doc Title

<!-- leading comment -->

## Overview & Groups

Hello **Stage** with `Mod+K` and [docs](https://example.com).

<!-- BEGIN:stage-cli -->
| Flag | Description |
|---|---|
| `--stage-ns` | Namespace with \\| escaped pipe |
<!-- END:stage-cli -->

<!-- multi-line
comment
to strip -->

## Code & Rules

```sh
echo <!-- kept inside code -->
```

---

- First item
  - Nested item
1. Numbered item
";
        let sections = parse_guide_markdown(md);
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].id, "overview-groups");
        assert_eq!(sections[0].title, "Overview & Groups");
        assert!(matches!(
            &sections[0].blocks[0],
            GuideBlock::Paragraph(s) if s == "Hello Stage with Mod+K and docs."
        ));
        match &sections[0].blocks[1] {
            GuideBlock::Table { headers, rows } => {
                assert_eq!(headers, &["Flag", "Description"]);
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0][0], "--stage-ns");
                assert_eq!(rows[0][1], "Namespace with | escaped pipe");
            }
            other => panic!("expected table, got {other:?}"),
        }

        assert_eq!(sections[1].id, "code-rules");
        match &sections[1].blocks[0] {
            GuideBlock::CodeBlock { lang, lines } => {
                assert_eq!(lang, "sh");
                assert_eq!(lines, &["echo <!-- kept inside code -->"]);
            }
            other => panic!("expected code block, got {other:?}"),
        }
        assert!(matches!(sections[1].blocks[1], GuideBlock::Rule));
        assert!(matches!(
            &sections[1].blocks[2],
            GuideBlock::Bullet { marker, indent: 0, text } if marker == "•" && text == "First item"
        ));
        assert!(matches!(
            &sections[1].blocks[3],
            GuideBlock::Bullet { marker, indent: 1, text } if marker == "•" && text == "Nested item"
        ));
        assert!(matches!(
            &sections[1].blocks[4],
            GuideBlock::Bullet { marker, indent: 0, text } if marker == "1." && text == "Numbered item"
        ));

        // Verify zero HTML comment leaks outside code blocks.
        let joined = format!("{:?}", sections[0]);
        assert!(!joined.contains("BEGIN:stage-cli"));
        assert!(!joined.contains("multi-line"));
    }

    #[test]
    fn clean_inline_markdown_handles_unclosed_markers_and_utf8() {
        assert_eq!(
            clean_inline_markdown("Unclosed `tick and **bold with ⌘🚀日本語"),
            "Unclosed `tick and **bold with ⌘🚀日本語"
        );
        assert_eq!(
            clean_inline_markdown("**Super+→** and `stagectl` — ok"),
            "Super+→ and stagectl — ok"
        );
    }

    #[test]
    fn wrap_chars_never_splits_multibyte_utf8() {
        let sample = "日本語テキスト🚀🚀🚀——Super+←→↑↓_superlongunbroken🚀token";
        for width in [1, 3, 5, 10, 24] {
            let wrapped = wrap_chars(sample, width);
            assert!(!wrapped.is_empty());
            for line in &wrapped {
                assert!(line.chars().count() <= width, "width={width}: {line:?}");
            }
        }
    }

    #[test]
    fn prose_only_markdown_without_h2_collects_into_overview_section() {
        let md = "# Standalone Guide\n\nFirst paragraph.\n\nSecond paragraph.\n";
        let sections = parse_guide_markdown(md);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].id, "overview");
        assert_eq!(sections[0].title, "Overview");
        assert_eq!(
            sections[0].blocks,
            vec![
                GuideBlock::Paragraph("First paragraph.".to_owned()),
                GuideBlock::Paragraph("Second paragraph.".to_owned()),
            ]
        );
    }

    #[test]
    fn real_stage_guide_parses_and_validates_every_section() {
        let md = include_str!("../../../docs/stage-guide.md");
        let sections = parse_guide_markdown(md);
        assert_eq!(sections.len(), 12);
        let theme = ThemeTokens::dark();
        let content_w = guide_content_width_px(GUIDE_DEFAULT_SIZE);

        for (idx, sec) in sections.iter().enumerate() {
            let lines = layout_guide_section(sec, content_w, theme.font_px);
            assert!(
                !lines.is_empty(),
                "section {} ({}) laid out empty",
                sec.id,
                sec.title
            );
            for line in &lines {
                assert!(
                    !line.text.contains("<!-- BEGIN:") && !line.text.contains("<!-- END:"),
                    "marker leaked into section {}: {:?}",
                    sec.id,
                    line.text
                );
            }
            let tabs = sections
                .iter()
                .enumerate()
                .map(|(i, s)| GuideTabItem {
                    id: s.id.clone(),
                    title: s.title.clone(),
                    active: i == idx,
                    match_count: None,
                })
                .collect();
            let model = GuideModel {
                tabs,
                active_title: sec.title.clone(),
                active_index: idx,
                section_count: sections.len(),
                search_query: String::new(),
                search_focused: false,
                search_match_count: 0,
                lines,
                scroll_offset: 0,
            };
            for size in [
                GUIDE_DEFAULT_SIZE,
                (520.0, 380.0),
                (140.0, 140.0),
                (60.0, 60.0),
                (0.0, 0.0),
                (f32::NAN, f32::INFINITY),
            ] {
                let dl = build_guide(&model, size, &theme);
                validate_draw_list(&dl).unwrap_or_else(|e| {
                    panic!("invalid draw list for {} at {size:?}: {e}", sec.id)
                });
            }
        }
    }
}
