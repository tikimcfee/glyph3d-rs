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

/// Marker on a Markdown list item emitted by [`MarkdownBlockScanner`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarkdownListMarker {
    Bullet,
    Checkbox(bool),
    Ordered(String),
}

/// One Markdown block emitted by [`MarkdownBlockScanner`] for our shared guide + agent-output
/// dialect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkdownBlock {
    Blank,
    Heading {
        level: u8,
        text: String,
    },
    Rule,
    CodeBlock {
        lang: String,
        lines: Vec<String>,
    },
    Table {
        headers: Vec<String>,
        aligns: Vec<TableAlign>,
        rows: Vec<Vec<String>>,
    },
    Quote {
        lines: Vec<String>,
    },
    ListItem {
        marker: MarkdownListMarker,
        indent: u8,
        text: String,
    },
    ParagraphLine(String),
}

/// One block event from [`MarkdownBlockScanner`] with its 0-based source line range
/// (`line_start..line_end`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkdownBlockEvent {
    pub line_start: usize,
    pub line_end: usize,
    pub block: MarkdownBlock,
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

/// Remove paired inline Markdown syntax (`` `code` ``, `**bold**`, `~~strike~~`, `*italic*`,
/// `[label](url)`) safely on UTF-8 boundaries via the single [`parse_rich_inline`] parser.
#[must_use]
pub fn clean_inline_markdown(raw: &str) -> String {
    parse_rich_inline(raw).0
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

fn is_horizontal_rule(trimmed: &str) -> bool {
    let mut bytes = trimmed.bytes().filter(|&b| b != b' ' && b != b'\t');
    let Some(first) = bytes.next().filter(|b| matches!(b, b'-' | b'*' | b'_')) else {
        return false;
    };
    let mut count = 1usize;
    for b in bytes {
        if b != first {
            return false;
        }
        count += 1;
    }
    count >= 3
}

fn parse_heading(trimmed: &str) -> Option<(u8, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    (rest.is_empty() || rest.starts_with([' ', '\t'])).then(|| (hashes as u8, rest.trim()))
}

fn parse_list_item(raw: &str, allow_plus: bool) -> Option<(MarkdownListMarker, u8, &str)> {
    let leading_spaces: usize = raw
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .map(|b| if b == b'\t' { 2 } else { 1 })
        .sum();
    let indent = ((leading_spaces / 2).min(4)) as u8;
    let trimmed = raw.trim_start();
    let bullet_rest = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| allow_plus.then(|| trimmed.strip_prefix("+ ")).flatten());
    if let Some(rest) = bullet_rest {
        if let Some(cb) = rest
            .strip_prefix("[x] ")
            .or_else(|| rest.strip_prefix("[X] "))
        {
            return Some((MarkdownListMarker::Checkbox(true), indent, cb));
        }
        if let Some(cb) = rest.strip_prefix("[ ] ") {
            return Some((MarkdownListMarker::Checkbox(false), indent, cb));
        }
        return Some((MarkdownListMarker::Bullet, indent, rest));
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=4).contains(&digits) {
        if let Some(rest) = trimmed[digits..].strip_prefix(". ") {
            return Some((
                MarkdownListMarker::Ordered(format!("{}.", &trimmed[..digits])),
                indent,
                rest,
            ));
        }
    }
    None
}

fn is_table_body_line(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && !trimmed.starts_with("```")
        && !trimmed.starts_with(['#', '>'])
        && !is_horizontal_rule(trimmed)
        && has_unescaped_pipe(trimmed)
}

#[derive(Clone, Debug)]
enum BlockScannerState {
    Normal,
    PendingTableHeader(usize, String),
    InTable(usize, Vec<String>, Vec<TableAlign>, Vec<Vec<String>>),
    InCode(usize, String, Vec<String>),
    InQuote(usize, Vec<String>),
}

/// Incremental line-oriented block scanner for our shared guide + agent-output Markdown dialect.
///
/// Feed arbitrary UTF-8 chunks via [`Self::push_str`] and conclude with [`Self::finish`]. Clone
/// a live scanner to snapshot in-progress blocks without consuming the stream. Any valid UTF-8
/// chunking produces the exact same [`MarkdownBlockEvent`] sequence (including 0-based
/// `line_start..line_end` spans) as [`scan_markdown_blocks`].
#[derive(Clone, Debug)]
pub struct MarkdownBlockScanner {
    strip_html_comments: bool,
    in_html_comment: bool,
    prev_was_paragraph: bool,
    partial_line: String,
    line_num: usize,
    state: BlockScannerState,
    events: Vec<MarkdownBlockEvent>,
}

impl Default for MarkdownBlockScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl MarkdownBlockScanner {
    /// Create a block scanner for agent/chat Markdown (HTML comments preserved literally).
    #[must_use]
    pub fn new() -> Self {
        Self {
            strip_html_comments: false,
            in_html_comment: false,
            prev_was_paragraph: false,
            partial_line: String::new(),
            line_num: 0,
            state: BlockScannerState::Normal,
            events: Vec::new(),
        }
    }

    /// Create a block scanner that strips `<!-- ... -->` HTML comments outside fenced code blocks
    /// (used by [`parse_guide_markdown`] for guide/doc anchors).
    #[must_use]
    pub fn with_html_comments_stripped() -> Self {
        Self {
            strip_html_comments: true,
            ..Self::new()
        }
    }

    /// Feed an arbitrary UTF-8 chunk into the scanner.
    pub fn push_str(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        self.partial_line.push_str(chunk);
        let mut consumed = 0usize;
        while let Some(rel_nl) = self.partial_line[consumed..].find('\n') {
            let line = self.partial_line[consumed..consumed + rel_nl]
                .strip_suffix('\r')
                .unwrap_or(&self.partial_line[consumed..consumed + rel_nl])
                .to_owned();
            consumed += rel_nl + 1;
            self.feed_complete_line(&line);
        }
        if consumed > 0 {
            self.partial_line.drain(..consumed);
        }
    }

    /// Drain all block events finalized so far without ending the stream.
    pub fn drain_events(&mut self) -> Vec<MarkdownBlockEvent> {
        std::mem::take(&mut self.events)
    }

    /// Flush any trailing incomplete line and open block, returning all remaining events.
    #[must_use]
    pub fn finish(mut self) -> Vec<MarkdownBlockEvent> {
        if !self.partial_line.is_empty() {
            let line = std::mem::take(&mut self.partial_line);
            self.feed_complete_line(&line);
        }
        self.flush_open_state(self.line_num);
        self.events
    }

    fn emit(&mut self, line_start: usize, line_end: usize, block: MarkdownBlock) {
        self.prev_was_paragraph = matches!(block, MarkdownBlock::ParagraphLine(_));
        self.events.push(MarkdownBlockEvent {
            line_start,
            line_end,
            block,
        });
    }

    fn flush_open_state(&mut self, end_line: usize) {
        match std::mem::replace(&mut self.state, BlockScannerState::Normal) {
            BlockScannerState::Normal => {}
            BlockScannerState::PendingTableHeader(idx, trimmed) => {
                self.emit(idx, idx + 1, MarkdownBlock::ParagraphLine(trimmed));
            }
            BlockScannerState::InTable(start, headers, aligns, rows) => {
                self.emit(
                    start,
                    end_line,
                    MarkdownBlock::Table {
                        headers,
                        aligns,
                        rows,
                    },
                );
            }
            BlockScannerState::InCode(start, lang, lines) => {
                self.emit(start, end_line, MarkdownBlock::CodeBlock { lang, lines });
            }
            BlockScannerState::InQuote(start, lines) => {
                self.emit(start, end_line, MarkdownBlock::Quote { lines });
            }
        }
    }

    fn feed_complete_line(&mut self, raw_line: &str) {
        let cur = self.line_num;
        self.line_num += 1;

        if matches!(self.state, BlockScannerState::InCode(..)) {
            if raw_line.trim().starts_with("```") {
                self.flush_open_state(cur + 1);
            } else if let BlockScannerState::InCode(_, _, lines) = &mut self.state {
                lines.push(raw_line.to_owned());
            }
            return;
        }

        let owned_clean: String;
        let line: &str = if self.strip_html_comments {
            let Some(cleaned) = strip_html_comments_from_line(raw_line, &mut self.in_html_comment)
            else {
                return;
            };
            owned_clean = cleaned;
            &owned_clean
        } else {
            raw_line
        };
        let trimmed = line.trim();

        match &mut self.state {
            BlockScannerState::PendingTableHeader(..) => {
                let BlockScannerState::PendingTableHeader(idx, hdr) =
                    std::mem::replace(&mut self.state, BlockScannerState::Normal)
                else {
                    unreachable!();
                };
                if let Some(aligns) = parse_gfm_separator_row(trimmed) {
                    self.state = BlockScannerState::InTable(
                        idx,
                        split_gfm_table_row(&hdr),
                        aligns,
                        Vec::new(),
                    );
                    return;
                }
                if hdr.starts_with('|') && is_streaming_gfm_separator(trimmed) {
                    let headers = split_gfm_table_row(&hdr);
                    let aligns = vec![TableAlign::Left; headers.len().max(1)];
                    self.emit(
                        idx,
                        cur + 1,
                        MarkdownBlock::Table {
                            headers,
                            aligns,
                            rows: Vec::new(),
                        },
                    );
                    return;
                }
                self.emit(idx, idx + 1, MarkdownBlock::ParagraphLine(hdr));
            }
            BlockScannerState::InTable(_, _, _, rows) => {
                if is_table_body_line(trimmed) {
                    if parse_gfm_separator_row(trimmed).is_none() {
                        rows.push(split_gfm_table_row(trimmed));
                    }
                    return;
                }
                self.flush_open_state(cur);
            }
            BlockScannerState::InQuote(_, lines) => {
                if let Some(rest) = trimmed.strip_prefix('>') {
                    lines.push(rest.strip_prefix(' ').unwrap_or(rest).trim().to_owned());
                    return;
                }
                self.flush_open_state(cur);
            }
            BlockScannerState::Normal | BlockScannerState::InCode(..) => {}
        }

        if trimmed.is_empty() {
            self.emit(cur, cur + 1, MarkdownBlock::Blank);
        } else if let Some(fence_rest) = trimmed.strip_prefix("```") {
            let lang = fence_rest
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches('`')
                .to_owned();
            self.state = BlockScannerState::InCode(cur, lang, Vec::new());
        } else if is_horizontal_rule(trimmed) {
            self.emit(cur, cur + 1, MarkdownBlock::Rule);
        } else if let Some((level, text)) = parse_heading(trimmed) {
            self.emit(
                cur,
                cur + 1,
                MarkdownBlock::Heading {
                    level,
                    text: text.to_owned(),
                },
            );
        } else if let Some(rest) = trimmed.strip_prefix('>') {
            let content = rest.strip_prefix(' ').unwrap_or(rest).trim().to_owned();
            self.state = BlockScannerState::InQuote(cur, vec![content]);
        } else if let Some((marker, indent, text)) = parse_list_item(line, !self.prev_was_paragraph)
        {
            self.emit(
                cur,
                cur + 1,
                MarkdownBlock::ListItem {
                    marker,
                    indent,
                    text: text.trim().to_owned(),
                },
            );
        } else if has_unescaped_pipe(trimmed) {
            self.state = BlockScannerState::PendingTableHeader(cur, trimmed.to_owned());
        } else {
            self.emit(
                cur,
                cur + 1,
                MarkdownBlock::ParagraphLine(trimmed.to_owned()),
            );
        }
    }
}

/// Scan a full Markdown string into [`MarkdownBlockEvent`]s using the shared guide + agent-output
/// block scanner.
#[must_use]
pub fn scan_markdown_blocks(markdown: &str) -> Vec<MarkdownBlockEvent> {
    let mut scanner = MarkdownBlockScanner::new();
    scanner.push_str(markdown);
    scanner.finish()
}

fn push_block(sec: &mut GuideSection, block: GuideBlock, links: Vec<WrappedLinkSpan>) {
    sec.blocks.push(block);
    sec.block_links.push(links);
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

    let mut sections: Vec<GuideSection> = Vec::new();
    let mut current: Option<GuideSection> = None;
    let mut paragraph_buf: Vec<String> = Vec::new();

    let flush_paragraph = |sec: &mut Option<GuideSection>, buf: &mut Vec<String>| {
        if buf.is_empty() {
            return;
        }
        let raw = buf.join(" ");
        buf.clear();
        let (joined, _, links) = parse_rich_inline(&raw);
        if !joined.is_empty() {
            if let Some(s) = sec.as_mut() {
                push_block(s, GuideBlock::Paragraph(joined), links);
            }
        }
    };
    fn ensure_section(sec: &mut Option<GuideSection>) -> &mut GuideSection {
        sec.get_or_insert_with(|| GuideSection {
            id: "overview".to_owned(),
            title: "Overview".to_owned(),
            blocks: Vec::new(),
            block_links: Vec::new(),
        })
    }

    for ev in events {
        if let MarkdownBlock::ParagraphLine(trimmed) = ev.block {
            if current.is_some() || !has_h2 {
                let _ = ensure_section(&mut current);
                paragraph_buf.push(trimmed);
            }
            continue;
        }
        flush_paragraph(&mut current, &mut paragraph_buf);
        match ev.block {
            MarkdownBlock::Blank | MarkdownBlock::Heading { level: 1, .. } => {}
            MarkdownBlock::Heading { level: 2, text } => {
                if let Some(prev) = current.take() {
                    sections.push(prev);
                }
                let title = clean_inline_markdown(&text);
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
            }
            MarkdownBlock::Heading { text, .. } => {
                let (cleaned, _, links) = parse_rich_inline(&text);
                if !cleaned.is_empty() {
                    push_block(
                        ensure_section(&mut current),
                        GuideBlock::Subheading(cleaned),
                        links,
                    );
                }
            }
            MarkdownBlock::CodeBlock { lang, lines } => {
                let lines = lines.into_iter().map(|l| l.trim_end().to_owned()).collect();
                push_block(
                    ensure_section(&mut current),
                    GuideBlock::CodeBlock { lang, lines },
                    Vec::new(),
                );
            }
            MarkdownBlock::Rule => {
                push_block(ensure_section(&mut current), GuideBlock::Rule, Vec::new())
            }
            MarkdownBlock::Table { headers, rows, .. } => {
                let headers = headers
                    .into_iter()
                    .map(|c| clean_inline_markdown(&c))
                    .collect();
                let rows = rows
                    .into_iter()
                    .map(|r| r.into_iter().map(|c| clean_inline_markdown(&c)).collect())
                    .collect();
                push_block(
                    ensure_section(&mut current),
                    GuideBlock::Table { headers, rows },
                    Vec::new(),
                );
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
                push_block(
                    ensure_section(&mut current),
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
                if !joined.is_empty() && (current.is_some() || !has_h2) {
                    push_block(
                        ensure_section(&mut current),
                        GuideBlock::Paragraph(joined),
                        links,
                    );
                }
            }
            MarkdownBlock::ParagraphLine(_) => unreachable!(),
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

/// Map styles covering `[orig_start, orig_end)` onto an output line at `out_start`, merging
/// contiguous pieces of the same style span on that line.
fn project_styles_for_chunk(
    orig_start: usize,
    orig_end: usize,
    out_start: usize,
    source_styles: &[WrappedStyleSpan],
    line_styles: &mut Vec<WrappedStyleSpan>,
) {
    if source_styles.is_empty() || orig_start >= orig_end {
        return;
    }
    for style in source_styles {
        if style.char_end <= orig_start || style.char_start >= orig_end {
            continue;
        }
        let ov_s = style.char_start.max(orig_start);
        let ov_e = style.char_end.min(orig_end);
        let mapped_s = out_start + (ov_s - orig_start);
        let mapped_e = out_start + (ov_e - orig_start);
        if let Some(last) = line_styles.last_mut() {
            if style.char_start < orig_start
                && last.kind == style.kind
                && mapped_s <= last.char_end + 1
            {
                last.char_end = last.char_end.max(mapped_e);
                continue;
            }
        }
        line_styles.push(WrappedStyleSpan {
            char_start: mapped_s,
            char_end: mapped_e,
            kind: style.kind,
        });
    }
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

/// Shared word / extended-grapheme-cluster display-column wrapper projecting both
/// [`WrappedStyleSpan`]s and [`WrappedLinkSpan`]s onto every resulting visual line.
fn wrap_columns_with_spans(
    text: &str,
    styles: &[WrappedStyleSpan],
    links: &[WrappedLinkSpan],
    max_cols: usize,
) -> Vec<StyledLine> {
    if styles.is_empty() && links.is_empty() {
        return wrap_chars(text, max_cols)
            .into_iter()
            .map(|l| StyledLine {
                text: l,
                styles: Vec::new(),
                links: Vec::new(),
            })
            .collect();
    }
    let limit = max_cols.max(1);
    let mut out: Vec<StyledLine> = Vec::new();
    let mut cur_text = String::new();
    let mut cur_cols = 0usize;
    let mut cur_chars = 0usize;
    let mut cur_styles: Vec<WrappedStyleSpan> = Vec::new();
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
            |out: &mut Vec<StyledLine>,
             cur_text: &mut String,
             cur_cols: &mut usize,
             cur_chars: &mut usize,
             cur_styles: &mut Vec<WrappedStyleSpan>,
             cur_links: &mut Vec<WrappedLinkSpan>| {
                let mut chunk_orig = word_char_start;
                let mut chunk_out_start = *cur_chars;
                let mut chunk_chars = 0usize;
                for (cluster, cluster_cols) in grapheme_clusters(word) {
                    if !cur_text.is_empty() && *cur_cols + cluster_cols > limit {
                        project_styles_for_chunk(
                            chunk_orig,
                            chunk_orig + chunk_chars,
                            chunk_out_start,
                            styles,
                            cur_styles,
                        );
                        project_links_for_chunk(
                            chunk_orig,
                            chunk_orig + chunk_chars,
                            chunk_out_start,
                            links,
                            cur_links,
                        );
                        out.push(StyledLine {
                            text: std::mem::take(cur_text),
                            styles: std::mem::take(cur_styles),
                            links: std::mem::take(cur_links),
                        });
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
                    project_styles_for_chunk(
                        chunk_orig,
                        chunk_orig + chunk_chars,
                        chunk_out_start,
                        styles,
                        cur_styles,
                    );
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
                project_styles_for_chunk(word_char_start, char_pos, 0, styles, &mut cur_styles);
                project_links_for_chunk(word_char_start, char_pos, 0, links, &mut cur_links);
                cur_cols = word_cols;
                cur_chars = word_chars;
            } else {
                place_hard_wrapped(
                    &mut out,
                    &mut cur_text,
                    &mut cur_cols,
                    &mut cur_chars,
                    &mut cur_styles,
                    &mut cur_links,
                );
            }
        } else if cur_cols + 1 + word_cols <= limit {
            cur_text.push(' ');
            cur_cols += 1;
            cur_chars += 1;
            let out_start = cur_chars;
            cur_text.push_str(word);
            project_styles_for_chunk(
                word_char_start,
                char_pos,
                out_start,
                styles,
                &mut cur_styles,
            );
            project_links_for_chunk(word_char_start, char_pos, out_start, links, &mut cur_links);
            cur_cols += word_cols;
            cur_chars += word_chars;
        } else {
            out.push(StyledLine {
                text: std::mem::take(&mut cur_text),
                styles: std::mem::take(&mut cur_styles),
                links: std::mem::take(&mut cur_links),
            });
            cur_cols = 0;
            cur_chars = 0;
            if word_cols <= limit {
                cur_text.push_str(word);
                project_styles_for_chunk(word_char_start, char_pos, 0, styles, &mut cur_styles);
                project_links_for_chunk(word_char_start, char_pos, 0, links, &mut cur_links);
                cur_cols = word_cols;
                cur_chars = word_chars;
            } else {
                place_hard_wrapped(
                    &mut out,
                    &mut cur_text,
                    &mut cur_cols,
                    &mut cur_chars,
                    &mut cur_styles,
                    &mut cur_links,
                );
            }
        }
    }
    if !cur_text.is_empty() || out.is_empty() {
        out.push(StyledLine {
            text: cur_text,
            styles: cur_styles,
            links: cur_links,
        });
    }
    out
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
    wrap_columns_with_spans(text, &[], links, max_chars)
        .into_iter()
        .map(|line| (line.text, line.links))
        .collect()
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
    let src_links = autolinks_char_spans(line);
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
/// backslash escapes, and unambiguous `*italic*` marker stripping) in one UTF-8 pass into flat
/// text plus char-indexed style & link spans.
#[must_use]
pub fn parse_rich_inline(raw: &str) -> (String, Vec<WrappedStyleSpan>, Vec<WrappedLinkSpan>) {
    let mut text = String::with_capacity(raw.len());
    let mut styles = Vec::new();
    let mut links = Vec::new();
    let mut char_cursor = 0usize;
    parse_rich_inline_into(
        raw,
        false,
        &mut text,
        &mut styles,
        &mut links,
        &mut char_cursor,
    );
    (text, styles, links)
}

fn flush_plain_run(
    plain: &mut String,
    base_bold: bool,
    out: &mut String,
    styles: &mut Vec<WrappedStyleSpan>,
    links: &mut Vec<WrappedLinkSpan>,
    char_cursor: &mut usize,
) {
    if plain.is_empty() {
        return;
    }
    let detected = scan_links(plain);
    let mut cursor = 0usize;
    for d in detected {
        if d.byte_start > cursor {
            push_plain_with_extra_inline(
                &plain[cursor..d.byte_start],
                base_bold,
                out,
                styles,
                char_cursor,
            );
        }
        let seg = &plain[d.byte_start..d.byte_end];
        let clen = seg.chars().count();
        if clen > 0 {
            let raw_target = format_link_target(&d.kind);
            links.push(WrappedLinkSpan {
                char_start: *char_cursor,
                char_end: *char_cursor + clen,
                target: d.kind,
                raw: raw_target,
            });
            out.push_str(seg);
            *char_cursor += clen;
        }
        cursor = d.byte_end;
    }
    if cursor < plain.len() {
        push_plain_with_extra_inline(&plain[cursor..], base_bold, out, styles, char_cursor);
    }
    plain.clear();
}

fn parse_rich_inline_into(
    raw: &str,
    base_bold: bool,
    out: &mut String,
    styles: &mut Vec<WrappedStyleSpan>,
    links: &mut Vec<WrappedLinkSpan>,
    char_cursor: &mut usize,
) {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut plain_buf = String::new();

    while i < len {
        match bytes[i] {
            b'\\' if i + 1 < len && matches!(bytes[i + 1], b'|' | b'*' | b'`' | b'[' | b']') => {
                plain_buf.push(bytes[i + 1] as char);
                i += 2;
            }
            b'`' => {
                if let Some(rel_end) = raw[i + 1..].find('`') {
                    flush_plain_run(&mut plain_buf, base_bold, out, styles, links, char_cursor);
                    let code = &raw[i + 1..i + 1 + rel_end];
                    let clen = code.chars().count();
                    if clen > 0 {
                        styles.push(WrappedStyleSpan {
                            char_start: *char_cursor,
                            char_end: *char_cursor + clen,
                            kind: StyledRunKind::Code,
                        });
                        if let Some(target) = scan_links(code)
                            .into_iter()
                            .find(|l| l.byte_start == 0 && l.byte_end == code.len())
                            .map(|l| l.kind)
                        {
                            let raw_target = format_link_target(&target);
                            links.push(WrappedLinkSpan {
                                char_start: *char_cursor,
                                char_end: *char_cursor + clen,
                                target,
                                raw: raw_target,
                            });
                        }
                        out.push_str(code);
                        *char_cursor += clen;
                    }
                    i += rel_end + 2;
                } else {
                    plain_buf.push('`');
                    i += 1;
                }
            }
            b'*' if i + 1 < len && bytes[i + 1] == b'*' => {
                if let Some(rel_end) = raw[i + 2..].find("**") {
                    flush_plain_run(&mut plain_buf, base_bold, out, styles, links, char_cursor);
                    let inner = &raw[i + 2..i + 2 + rel_end];
                    parse_rich_inline_into(inner, true, out, styles, links, char_cursor);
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
                            flush_plain_run(
                                &mut plain_buf,
                                base_bold,
                                out,
                                styles,
                                links,
                                char_cursor,
                            );
                            let label_raw = &raw[i + 1..i + 1 + rel_br];
                            let url_raw = raw[after_br + 1..after_br + 1 + rel_pa].trim();
                            let label = clean_inline_markdown(label_raw);
                            let clen = label.chars().count();
                            if let Some(target) = classify_uri(url_raw) {
                                if clen > 0 {
                                    let raw_target = format_link_target(&target);
                                    links.push(WrappedLinkSpan {
                                        char_start: *char_cursor,
                                        char_end: *char_cursor + clen,
                                        target,
                                        raw: raw_target,
                                    });
                                    out.push_str(&label);
                                    *char_cursor += clen;
                                }
                            } else if clen > 0 {
                                let start = *char_cursor;
                                out.push_str(&label);
                                *char_cursor += clen;
                                if base_bold {
                                    styles.push(WrappedStyleSpan {
                                        char_start: start,
                                        char_end: *char_cursor,
                                        kind: StyledRunKind::Bold,
                                    });
                                }
                            }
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
    flush_plain_run(&mut plain_buf, base_bold, out, styles, links, char_cursor);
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

/// Wrap `text` on word / extended-grapheme-cluster boundaries by monospace display columns
/// (`max_cols`), projecting both [`WrappedStyleSpan`]s and [`WrappedLinkSpan`]s accurately onto
/// every resulting [`StyledLine`] (never exceeding `max_cols` on wide CJK or splitting ZWJ emoji).
#[must_use]
pub fn wrap_rich_text(
    text: &str,
    styles: &[WrappedStyleSpan],
    links: &[WrappedLinkSpan],
    max_cols: usize,
) -> Vec<StyledLine> {
    wrap_columns_with_spans(text, styles, links, max_cols)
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
            b'\\' if i + 1 < len && bytes[i + 1] == b'\\' => {
                // Keep paired backslashes intact so `\\|` terminates the cell cleanly.
                cur.push('\\');
                cur.push('\\');
                i += 2;
            }
            b'\\' if i + 1 < len && bytes[i + 1] == b'|' => {
                cur.push('|');
                i += 2;
            }
            b'`' => {
                if in_code {
                    in_code = false;
                } else if s[i + 1..].contains('`') {
                    in_code = true;
                }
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
                if in_code {
                    in_code = false;
                } else if line[i + 1..].contains('`') {
                    in_code = true;
                }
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
        let (text, _styles, links) = parse_rich_inline(raw);
        let targets: Vec<(&str, &LinkKind)> = links
            .iter()
            .map(|l| {
                (
                    slice_chars(&text, l.char_start, l.char_end).unwrap_or(""),
                    &l.target,
                )
            })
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
        assert!(text.contains("and ignore xss."));
        assert!(!text.contains("javascript:"));
        assert!(links
            .iter()
            .all(|l| slice_chars(&text, l.char_start, l.char_end) != Some("xss")));

        // An unclosed `[` earlier in the line must not swallow a following `[label](url)`.
        let (unbal_text, _, unbal_links) =
            parse_rich_inline("arr[0 see [Docs](https://example.org/docs)!");
        assert!(unbal_links.iter().any(|l| {
            slice_chars(&unbal_text, l.char_start, l.char_end) == Some("Docs")
                && l.target == LinkKind::WebUrl("https://example.org/docs".to_owned())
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
        let (clean, _, links) = parse_rich_inline(md);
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

        // Wide CJK and ZWJ emoji respect display-column width and never split grapheme clusters.
        let (cjk_text, cjk_styles, cjk_links) = parse_rich_inline("**日本語のテキスト** 👨‍👩‍👧‍👦 family");
        let cjk_lines = wrap_rich_text(&cjk_text, &cjk_styles, &cjk_links, 6);
        assert!(cjk_lines.len() >= 4);
        for line in &cjk_lines {
            assert!(
                display_width(&line.text) <= 6,
                "wrapped rich line {:?} exceeded 6 display cols ({})",
                line.text,
                display_width(&line.text)
            );
        }
        assert!(
            cjk_lines.iter().any(|l| l.text.contains("👨‍👩‍👧‍👦")),
            "ZWJ family cluster must stay intact: {:?}",
            cjk_lines.iter().map(|l| &l.text).collect::<Vec<_>>()
        );
    }

    #[test]
    fn gfm_table_row_respects_code_spans_and_escaped_pipes() {
        assert_eq!(
            split_gfm_table_row(r"| `a | b` | c \| d | plain |"),
            vec!["`a | b`", "c | d", "plain"]
        );
        // Even backslashes before `|` do not escape the pipe (matches trailing-pipe parity).
        assert_eq!(split_gfm_table_row(r"| a\\| b |"), vec![r"a\\", "b"]);
        // Unmatched backtick never swallows subsequent column separators (e.g. keybind docs).
        assert_eq!(
            split_gfm_table_row("| ` | toggle console |"),
            vec!["`", "toggle console"]
        );
        assert!(has_unescaped_pipe("| ` | toggle console |"));
        assert!(has_unescaped_pipe("a | b"));
        assert!(has_unescaped_pipe(r"a\\|b"));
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

    /// Promise: feeding any Markdown document into [`MarkdownBlockScanner`] in arbitrary UTF-8
    /// chunks (including splitting `\r\n`, fences, tables, quotes, HTML comments, and multibyte
    /// UTF-8 lines) yields the exact same [`MarkdownBlockEvent`] sequence and source line ranges
    /// as whole-document scanning, and never panics.
    ///
    /// Method: `glyph_verify::check` ShortLex PBT comparing chunked streaming vs whole-document
    /// scanning over Tape-assembled Markdown documents and arbitrary UTF-8 split boundaries.
    #[test]
    fn streaming_block_scanner_matches_whole_document_parse_for_any_chunking() {
        const FRAGMENTS: &[&str] = &[
            "",
            "# Top Heading",
            "## Section Two",
            "### Subheading **bold**",
            "---",
            "***",
            "___",
            "```rust",
            "```",
            "fn main() { println!(\"hi\"); }",
            "| Col A | Col B |",
            "| :--- | ---: |",
            "|---",
            "| `a | b` | **val** |",
            "> Quoted line with [link](https://example.org)",
            ">",
            "- bullet item",
            "  - [x] nested done",
            "- [ ] todo item",
            "1. ordered item",
            "<!-- comment -->",
            "<!-- multi-line",
            "still comment -->",
            "Plain prose with **bold**, `code`, ~~old~~, *(it)*, 日本語 👨‍👩‍👧‍👦.",
            "orphan | pipe | without | sep",
        ];

        let verdict = glyph_verify::check(
            &glyph_verify::TrialOptions {
                name: "markdown_chunk_independence".to_owned(),
                seed: 0x3c_0001,
                trials: 160,
                shrink_replays: 256,
                ..glyph_verify::TrialOptions::default()
            },
            |tape| {
                let strip_comments = tape.bool();
                let line_count = tape.uint_span(0, 14) as usize;
                let mut doc = String::new();
                for i in 0..line_count {
                    let frag = FRAGMENTS[tape.pick(FRAGMENTS.len() as u64) as usize];
                    doc.push_str(frag);
                    if i + 1 < line_count || tape.bool() {
                        match tape.pick(3) {
                            0 => doc.push('\n'),
                            1 => doc.push_str("\r\n"),
                            _ => {
                                doc.push('\r');
                                doc.push('\n');
                            }
                        }
                    }
                }

                // Reference: whole-document scan.
                let whole = if strip_comments {
                    let mut s = MarkdownBlockScanner::with_html_comments_stripped();
                    s.push_str(&doc);
                    s.finish()
                } else {
                    scan_markdown_blocks(&doc)
                };

                // Chunked stream: split at arbitrary UTF-8 char boundaries drawn from `tape`.
                let char_bounds: Vec<usize> = doc
                    .char_indices()
                    .map(|(b, _)| b)
                    .chain(std::iter::once(doc.len()))
                    .collect();
                let mut streamed_scanner = if strip_comments {
                    MarkdownBlockScanner::with_html_comments_stripped()
                } else {
                    MarkdownBlockScanner::new()
                };
                let mut streamed = Vec::new();
                let mut pos = 0usize;
                while pos + 1 < char_bounds.len() {
                    let rem = char_bounds.len() - 1 - pos;
                    let step = tape.uint_span(1, rem.min(7) as u64) as usize;
                    let next = (pos + step).min(char_bounds.len() - 1);
                    let chunk = &doc[char_bounds[pos]..char_bounds[next]];
                    streamed_scanner.push_str(chunk);
                    if tape.bool() {
                        streamed.extend(streamed_scanner.drain_events());
                    }
                    pos = next;
                }
                streamed.extend(streamed_scanner.finish());

                if streamed != whole {
                    tape.show("doc", format!("{doc:?}"));
                    return false;
                }

                // Verify source line ranges are strictly well-formed and non-overlapping.
                let mut prev_end = 0usize;
                for ev in &whole {
                    if ev.line_start >= ev.line_end || ev.line_start < prev_end {
                        tape.show("bad_span", format!("{ev:?}"));
                        return false;
                    }
                    prev_end = ev.line_end;
                }
                true
            },
        );
        verdict.assert_ok();
    }

    /// Promise: both `parse_guide_markdown` and `scan_markdown_blocks` recognize the same core
    /// constructs (headings, rules, code fences, GFM tables, lists, and rich inline links) over
    /// shared source documents.
    ///
    /// Method: shared-fixture comparison across `scan_markdown_blocks` and `parse_guide_markdown`.
    #[test]
    fn guide_and_chat_scanner_agree_on_shared_markdown_constructs() {
        let md = "\
## Shared Section
### Details
---
| Key | Action |
| :--- | ---: |
| `Mod+O` | **Overview** |
- [x] Done with [Guide](https://example.org/g)
1. First step
```rust
let x = 1;
```
Body line with **bold** and `src/main.rs:10`.
";
        let events = scan_markdown_blocks(md);
        assert!(events.iter().any(|e| matches!(
            &e.block,
            MarkdownBlock::Heading { level: 2, text } if text == "Shared Section"
        )));
        assert!(events
            .iter()
            .any(|e| matches!(e.block, MarkdownBlock::Rule)));
        assert!(events.iter().any(|e| matches!(
            &e.block,
            MarkdownBlock::Table { headers, aligns, rows }
                if headers == &["Key", "Action"]
                    && aligns == &[TableAlign::Left, TableAlign::Right]
                    && rows.len() == 1
        )));
        assert!(events.iter().any(|e| matches!(
            &e.block,
            MarkdownBlock::ListItem {
                marker: MarkdownListMarker::Checkbox(true),
                ..
            }
        )));
        assert!(events.iter().any(|e| matches!(
            &e.block,
            MarkdownBlock::CodeBlock { lang, lines } if lang == "rust" && lines == &["let x = 1;"]
        )));

        let sections = parse_guide_markdown(md);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].title, "Shared Section");
        assert!(sections[0]
            .blocks
            .iter()
            .any(|b| matches!(b, GuideBlock::Subheading(s) if s == "Details")));
        assert!(sections[0]
            .blocks
            .iter()
            .any(|b| matches!(b, GuideBlock::Rule)));
        assert!(sections[0]
            .blocks
            .iter()
            .any(|b| matches!(b, GuideBlock::Table { headers, rows } if headers == &["Key", "Action"] && rows == &[vec!["Mod+O", "Overview"]])));
        assert!(sections[0]
            .blocks
            .iter()
            .any(|b| matches!(b, GuideBlock::Bullet { marker, .. } if marker == "[x]")));
        assert!(sections[0]
            .blocks
            .iter()
            .any(|b| matches!(b, GuideBlock::CodeBlock { lang, lines } if lang == "rust" && lines == &["let x = 1;"])));
        assert!(sections[0]
            .block_links
            .iter()
            .flatten()
            .any(|l| l.raw == "https://example.org/g"));
        assert!(sections[0]
            .block_links
            .iter()
            .flatten()
            .any(|l| l.raw == "src/main.rs:10"));
    }

    /// Promise: [`MarkdownBlockScanner`] and [`parse_rich_inline`] obey every exact block and
    /// inline rule of our dialect — CRLF stripping, repeated separator skipping inside table
    /// bodies, non-exact closing fences, unclosed EOF fences, quote termination of tables,
    /// trailing pipe lines at EOF, tab indentation, streaming partial separator guards, 7-hash
    /// non-headings, multi-line quotes, 1–4 digit ordered lists, `+ ` wrapped prose vs standalone
    /// bullets, bold unsafe-link labels, and live `Clone` snapshots.
    ///
    /// Method: table-driven assertions pinning exact `Vec<MarkdownBlockEvent>` (blocks and
    /// `line_start..line_end` spans) and `parse_rich_inline` styles.
    #[test]
    fn block_scanner_exact_events_and_line_spans_cover_all_dialect_rules() {
        // 1. CRLF stripping across headings, code, and prose (no `\r` leaked).
        assert_eq!(
            scan_markdown_blocks("# Hi\r\n```rs\r\nlet a = 1;\r\n```   \r\nend\r\n"),
            vec![
                MarkdownBlockEvent {
                    line_start: 0,
                    line_end: 1,
                    block: MarkdownBlock::Heading {
                        level: 1,
                        text: "Hi".to_owned(),
                    },
                },
                MarkdownBlockEvent {
                    line_start: 1,
                    line_end: 4,
                    block: MarkdownBlock::CodeBlock {
                        lang: "rs".to_owned(),
                        lines: vec!["let a = 1;".to_owned()],
                    },
                },
                MarkdownBlockEvent {
                    line_start: 4,
                    line_end: 5,
                    block: MarkdownBlock::ParagraphLine("end".to_owned()),
                },
            ]
        );

        // 2. Unclosed fence at EOF emits CodeBlock with exact span; Clone previews open blocks.
        let mut live = MarkdownBlockScanner::new();
        live.push_str("```py\nprint(1)\n");
        assert_eq!(
            live.clone().finish(),
            vec![MarkdownBlockEvent {
                line_start: 0,
                line_end: 2,
                block: MarkdownBlock::CodeBlock {
                    lang: "py".to_owned(),
                    lines: vec!["print(1)".to_owned()],
                },
            }]
        );
        live.push_str("```\n");
        assert_eq!(live.finish()[0].line_end, 3);

        // 3. Table body drops repeated separators, stops on `> quote` even when the quote contains
        //    a pipe (`|`), and emits multi-line quote.
        assert_eq!(
            scan_markdown_blocks("| A | B |\n|---|---|\n|---|---|\n| 1 | 2 |\n> q1 | pipe\n> q2\n"),
            vec![
                MarkdownBlockEvent {
                    line_start: 0,
                    line_end: 4,
                    block: MarkdownBlock::Table {
                        headers: vec!["A".to_owned(), "B".to_owned()],
                        aligns: vec![TableAlign::Left, TableAlign::Left],
                        rows: vec![vec!["1".to_owned(), "2".to_owned()]],
                    },
                },
                MarkdownBlockEvent {
                    line_start: 4,
                    line_end: 6,
                    block: MarkdownBlock::Quote {
                        lines: vec!["q1 | pipe".to_owned(), "q2".to_owned()],
                    },
                },
            ]
        );

        // 4. Trailing pipe line at EOF without separator is preserved as ParagraphLine (no loss).
        assert_eq!(
            scan_markdown_blocks("| orphan | pipe |"),
            vec![MarkdownBlockEvent {
                line_start: 0,
                line_end: 1,
                block: MarkdownBlock::ParagraphLine("| orphan | pipe |".to_owned()),
            }]
        );

        // 5. Streaming partial separator (`| --- | :`, rejected by `parse_gfm_separator_row` but
        //    accepted by `is_streaming_gfm_separator`) triggers ONLY when header starts with `|`.
        assert_eq!(
            scan_markdown_blocks("| A | B |\n| --- | :"),
            vec![MarkdownBlockEvent {
                line_start: 0,
                line_end: 2,
                block: MarkdownBlock::Table {
                    headers: vec!["A".to_owned(), "B".to_owned()],
                    aligns: vec![TableAlign::Left, TableAlign::Left],
                    rows: Vec::new(),
                },
            }]
        );
        assert_eq!(
            scan_markdown_blocks("a | b\n| --- | :"),
            vec![
                MarkdownBlockEvent {
                    line_start: 0,
                    line_end: 1,
                    block: MarkdownBlock::ParagraphLine("a | b".to_owned()),
                },
                MarkdownBlockEvent {
                    line_start: 1,
                    line_end: 2,
                    block: MarkdownBlock::ParagraphLine("| --- | :".to_owned()),
                },
            ]
        );

        // 6. Tab indent == 2 spaces (indent 1), 7 `#` is prose, 4-digit vs 9-digit ordered list,
        //    wrapped `+ ` stays prose while standalone `+ ` is a bullet.
        assert_eq!(
            scan_markdown_blocks(
                "\t- tabbed\n####### seven\n9999. ok\n123456789. too_many\nmodules\n+ 3D worlds\n\n+ standalone\n"
            ),
            vec![
                MarkdownBlockEvent {
                    line_start: 0,
                    line_end: 1,
                    block: MarkdownBlock::ListItem {
                        marker: MarkdownListMarker::Bullet,
                        indent: 1,
                        text: "tabbed".to_owned(),
                    },
                },
                MarkdownBlockEvent {
                    line_start: 1,
                    line_end: 2,
                    block: MarkdownBlock::ParagraphLine("####### seven".to_owned()),
                },
                MarkdownBlockEvent {
                    line_start: 2,
                    line_end: 3,
                    block: MarkdownBlock::ListItem {
                        marker: MarkdownListMarker::Ordered("9999.".to_owned()),
                        indent: 0,
                        text: "ok".to_owned(),
                    },
                },
                MarkdownBlockEvent {
                    line_start: 3,
                    line_end: 4,
                    block: MarkdownBlock::ParagraphLine("123456789. too_many".to_owned()),
                },
                MarkdownBlockEvent {
                    line_start: 4,
                    line_end: 5,
                    block: MarkdownBlock::ParagraphLine("modules".to_owned()),
                },
                MarkdownBlockEvent {
                    line_start: 5,
                    line_end: 6,
                    block: MarkdownBlock::ParagraphLine("+ 3D worlds".to_owned()),
                },
                MarkdownBlockEvent {
                    line_start: 6,
                    line_end: 7,
                    block: MarkdownBlock::Blank,
                },
                MarkdownBlockEvent {
                    line_start: 7,
                    line_end: 8,
                    block: MarkdownBlock::ListItem {
                        marker: MarkdownListMarker::Bullet,
                        indent: 0,
                        text: "standalone".to_owned(),
                    },
                },
            ]
        );

        // 7. Bold preserved on an unsafe-link label (`**[xss](javascript:alert(1))**`).
        let (text, styles, links) = parse_rich_inline("**[xss](javascript:alert(1))**");
        assert_eq!(text, "xss");
        assert!(links.is_empty());
        assert_eq!(
            styles,
            vec![WrappedStyleSpan {
                char_start: 0,
                char_end: 3,
                kind: StyledRunKind::Bold,
            }]
        );
    }
}
