//! Incremental line-oriented [`MarkdownBlockScanner`] and GFM pipe-table row/separator parsers.

use super::types::{MarkdownBlock, MarkdownBlockEvent, MarkdownListMarker, TableAlign};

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
        && !trimmed.starts_with("~~~")
        && !trimmed.starts_with(['#', '>'])
        && !is_horizontal_rule(trimmed)
        && has_unescaped_pipe(trimmed)
}

/// Parse an opening fenced code block delimiter (3+ `` ` `` or 3+ `~`), returning
/// `(fence_char, fence_len, open_indent_spaces, lang)`.
///
/// Backtick fences reject info strings containing `` ` `` (per CommonMark) so inline multi-backtick
/// code spans like ```` ```foo``` ```` at line start are never misclassified as code fences.
fn parse_opening_fence(raw_line: &str) -> Option<(u8, usize, usize, String)> {
    let open_indent = raw_line.bytes().take_while(|&b| b == b' ').count();
    let trimmed = raw_line.trim();
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let fence_len = trimmed.bytes().take_while(|&b| b == first).count();
    if fence_len < 3 {
        return None;
    }
    let rest = &trimmed[fence_len..];
    if first == b'`' && rest.contains('`') {
        return None;
    }
    let lang = rest
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches(['`', '~'])
        .to_owned();
    Some((first, fence_len, open_indent, lang))
}

fn is_closing_fence(raw_line: &str, fence_char: u8, fence_len: usize) -> bool {
    let trimmed = raw_line.trim();
    trimmed.len() >= fence_len && trimmed.bytes().all(|b| b == fence_char)
}

fn strip_leading_spaces(line: &str, max_spaces: usize) -> &str {
    if max_spaces == 0 {
        return line;
    }
    let strip = line
        .bytes()
        .take(max_spaces)
        .take_while(|&b| b == b' ')
        .count();
    &line[strip..]
}

#[derive(Clone, Debug)]
enum BlockScannerState {
    Normal,
    PendingTableHeader(usize, String),
    InTable(usize, Vec<String>, Vec<TableAlign>, Vec<Vec<String>>),
    InCode {
        start: usize,
        lang: String,
        fence_char: u8,
        fence_len: usize,
        open_indent: usize,
        lines: Vec<String>,
    },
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
    /// (used by [`parse_guide_markdown`](super::parse_guide_markdown) for guide/doc anchors).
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
            BlockScannerState::InCode {
                start, lang, lines, ..
            } => {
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

        if let BlockScannerState::InCode {
            fence_char,
            fence_len,
            open_indent,
            ..
        } = self.state
        {
            if is_closing_fence(raw_line, fence_char, fence_len) {
                self.flush_open_state(cur + 1);
            } else if let BlockScannerState::InCode { lines, .. } = &mut self.state {
                lines.push(strip_leading_spaces(raw_line, open_indent).to_owned());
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
            BlockScannerState::Normal | BlockScannerState::InCode { .. } => {}
        }

        if trimmed.is_empty() {
            self.emit(cur, cur + 1, MarkdownBlock::Blank);
        } else if let Some((fence_char, fence_len, open_indent, lang)) = parse_opening_fence(line) {
            self.state = BlockScannerState::InCode {
                start: cur,
                lang,
                fence_char,
                fence_len,
                open_indent,
                lines: Vec::new(),
            };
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
