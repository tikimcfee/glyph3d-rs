//! Single-pass UTF-8 rich inline Markdown parser, autolink scanner, and scalar slicing helpers.

use super::types::{StyledRunKind, WrappedLinkSpan, WrappedStyleSpan};
use crate::links::{classify_uri, scan_links, LinkKind};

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

/// Count contiguous occurrences of `byte` starting at `start`.
fn count_byte_run(bytes: &[u8], start: usize, byte: u8) -> usize {
    bytes[start..].iter().take_while(|&&b| b == byte).count()
}

/// Find the byte index (relative to `raw`) of a closing run of exactly `ticks` backticks starting
/// at or after `start`.
fn find_closing_backticks(raw: &str, start: usize, ticks: usize) -> Option<usize> {
    let bytes = raw.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = count_byte_run(bytes, i, b'`');
            if run == ticks {
                return Some(i);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

/// Strip one leading and one trailing space from a CommonMark code span when both ends are `' '`
/// and the span contains at least one non-space character.
fn trim_code_span_padding(code: &str) -> &str {
    if code.len() >= 2
        && code.starts_with(' ')
        && code.ends_with(' ')
        && code.bytes().any(|b| b != b' ')
    {
        &code[1..code.len() - 1]
    } else {
        code
    }
}

/// Advance past an inline code span starting at `bytes[i] == b'`'`, returning the next index after
/// its matching closing run (or `i + ticks` if unclosed).
fn skip_code_span(raw: &str, i: usize) -> usize {
    let bytes = raw.as_bytes();
    let ticks = count_byte_run(bytes, i, b'`');
    if let Some(close) = find_closing_backticks(raw, i + ticks, ticks) {
        close + ticks
    } else {
        i + ticks
    }
}

/// Find the closing `***` for bold+italic starting at `start`, skipping backslash escapes and
/// inline code spans.
fn find_closing_triple_star(raw: &str, start: usize) -> Option<usize> {
    let bytes = raw.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() => i += 2,
            b'`' => i = skip_code_span(raw, i),
            b'*' => {
                let run = count_byte_run(bytes, i, b'*');
                if run >= 3 && i > start && !bytes[i - 1].is_ascii_whitespace() {
                    return Some(i + run - 3);
                }
                i += run;
            }
            _ => i += 1,
        }
    }
    None
}

/// Find the closing `**` for bold starting at `start`, skipping backslash escapes and inline code
/// spans so `` **bold `a ** b` end** `` closes at the outer `**`.
fn find_closing_double_star(raw: &str, start: usize) -> Option<usize> {
    let bytes = raw.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() => i += 2,
            b'`' => i = skip_code_span(raw, i),
            b'*' => {
                let run = count_byte_run(bytes, i, b'*');
                if run >= 2 && i > start && !bytes[i - 1].is_ascii_whitespace() {
                    return Some(i + run - 2);
                }
                i += run;
            }
            _ => i += 1,
        }
    }
    None
}

/// Find the closing single `*` for italic starting at `start`, skipping backslash escapes, inline
/// code spans, and double-star runs.
fn find_closing_single_star(raw: &str, start: usize) -> Option<usize> {
    let bytes = raw.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() => i += 2,
            b'`' => i = skip_code_span(raw, i),
            b'*' => {
                let run = count_byte_run(bytes, i, b'*');
                if run == 1 && i > start && !bytes[i - 1].is_ascii_whitespace() {
                    return Some(i);
                }
                i += run;
            }
            _ => i += 1,
        }
    }
    None
}

/// Find the closing `__` in plain text (post-autolink scan) enforcing intraword boundaries.
fn find_closing_double_underscore(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'_' {
            let run = count_byte_run(bytes, i, b'_');
            let after = i + run;
            let boundary_ok = after == bytes.len() || !bytes[after].is_ascii_alphanumeric();
            if run >= 2 && i > start && !bytes[i - 1].is_ascii_whitespace() && boundary_ok {
                return Some(i + run - 2);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

/// Find the closing single `_` in plain text (post-autolink scan) enforcing intraword boundaries
/// so `snake_case_ident` is never italicized.
fn find_closing_single_underscore(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'_' {
            let run = count_byte_run(bytes, i, b'_');
            let after = i + run;
            let boundary_ok = after == bytes.len() || !bytes[after].is_ascii_alphanumeric();
            if run == 1 && i > start && !bytes[i - 1].is_ascii_whitespace() && boundary_ok {
                return Some(i);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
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

/// Remove paired inline Markdown syntax (`` `code` ``, `**bold**`, `~~strike~~`, `*italic*`,
/// `[label](url)`) safely on UTF-8 boundaries via the single [`parse_rich_inline`] parser.
#[must_use]
pub fn clean_inline_markdown(raw: &str) -> String {
    parse_rich_inline(raw).0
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

/// Stateful accumulator for single-pass rich inline Markdown parsing.
struct InlineParser {
    out: String,
    styles: Vec<WrappedStyleSpan>,
    links: Vec<WrappedLinkSpan>,
    char_cursor: usize,
    suppress_links: bool,
}

impl InlineParser {
    fn with_capacity(cap: usize) -> Self {
        Self {
            out: String::with_capacity(cap),
            styles: Vec::new(),
            links: Vec::new(),
            char_cursor: 0,
            suppress_links: false,
        }
    }

    fn push_style(&mut self, char_start: usize, char_end: usize, kind: StyledRunKind) {
        if char_end <= char_start {
            return;
        }
        if let Some(last) = self.styles.iter_mut().rev().find(|s| s.kind == kind) {
            if last.char_end == char_start {
                last.char_end = char_end;
                return;
            }
        }
        self.styles.push(WrappedStyleSpan {
            char_start,
            char_end,
            kind,
        });
    }

    fn apply_base_styles(
        &mut self,
        char_start: usize,
        char_end: usize,
        base_bold: bool,
        base_italic: bool,
    ) {
        if base_bold {
            self.push_style(char_start, char_end, StyledRunKind::Bold);
        }
        if base_italic {
            self.push_style(char_start, char_end, StyledRunKind::Italic);
        }
    }

    fn flush_plain_run(&mut self, plain: &mut String, base_bold: bool, base_italic: bool) {
        if plain.is_empty() {
            return;
        }
        if self.suppress_links {
            let owned = std::mem::take(plain);
            self.push_plain_with_extra_inline(&owned, base_bold, base_italic);
            return;
        }
        let detected = scan_links(plain);
        let mut cursor = 0usize;
        for d in detected {
            if d.byte_start > cursor {
                self.push_plain_with_extra_inline(
                    &plain[cursor..d.byte_start],
                    base_bold,
                    base_italic,
                );
            }
            let seg = &plain[d.byte_start..d.byte_end];
            let clen = seg.chars().count();
            if clen > 0 {
                let start = self.char_cursor;
                let raw_target = format_link_target(&d.kind);
                self.links.push(WrappedLinkSpan {
                    char_start: start,
                    char_end: start + clen,
                    target: d.kind,
                    raw: raw_target,
                });
                self.out.push_str(seg);
                self.char_cursor += clen;
                self.apply_base_styles(start, self.char_cursor, base_bold, base_italic);
            }
            cursor = d.byte_end;
        }
        if cursor < plain.len() {
            self.push_plain_with_extra_inline(&plain[cursor..], base_bold, base_italic);
        }
        plain.clear();
    }

    fn parse(&mut self, raw: &str, base_bold: bool, base_italic: bool) {
        let bytes = raw.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
        let mut plain_buf = String::new();

        while i < len {
            match bytes[i] {
                b'\\' if i + 1 < len && bytes[i + 1].is_ascii_punctuation() => {
                    // Emit escaped punctuation directly after flushing plain_buf so `\_`, `\*`,
                    // `\~`, and `\[` can never be re-interpreted as inline emphasis/link openers.
                    self.flush_plain_run(&mut plain_buf, base_bold, base_italic);
                    let start = self.char_cursor;
                    self.out.push(bytes[i + 1] as char);
                    self.char_cursor += 1;
                    self.apply_base_styles(start, self.char_cursor, base_bold, base_italic);
                    i += 2;
                }
                b'`' => {
                    let ticks = count_byte_run(bytes, i, b'`');
                    if let Some(close) = find_closing_backticks(raw, i + ticks, ticks) {
                        self.flush_plain_run(&mut plain_buf, base_bold, base_italic);
                        let raw_code = &raw[i + ticks..close];
                        let code = trim_code_span_padding(raw_code);
                        let clen = code.chars().count();
                        if clen > 0 {
                            let start = self.char_cursor;
                            self.push_style(start, start + clen, StyledRunKind::Code);
                            self.apply_base_styles(start, start + clen, base_bold, base_italic);
                            if !self.suppress_links {
                                if let Some(target) = scan_links(code)
                                    .into_iter()
                                    .find(|l| l.byte_start == 0 && l.byte_end == code.len())
                                    .map(|l| l.kind)
                                {
                                    let raw_target = format_link_target(&target);
                                    self.links.push(WrappedLinkSpan {
                                        char_start: start,
                                        char_end: start + clen,
                                        target,
                                        raw: raw_target,
                                    });
                                }
                            }
                            self.out.push_str(code);
                            self.char_cursor += clen;
                        }
                        i = close + ticks;
                    } else {
                        for _ in 0..ticks {
                            plain_buf.push('`');
                        }
                        i += ticks;
                    }
                }
                b'*' => {
                    let run = count_byte_run(bytes, i, b'*');
                    if run == 3
                        && i + 3 < len
                        && !bytes[i + 3].is_ascii_whitespace()
                        && find_closing_triple_star(raw, i + 3).is_some()
                    {
                        let close = find_closing_triple_star(raw, i + 3).expect("checked above");
                        self.flush_plain_run(&mut plain_buf, base_bold, base_italic);
                        self.parse(&raw[i + 3..close], true, true);
                        i = close + 3;
                    } else if run >= 2
                        && i + 2 < len
                        && !bytes[i + 2].is_ascii_whitespace()
                        && find_closing_double_star(raw, i + 2).is_some()
                    {
                        let close = find_closing_double_star(raw, i + 2).expect("checked above");
                        self.flush_plain_run(&mut plain_buf, base_bold, base_italic);
                        self.parse(&raw[i + 2..close], true, base_italic);
                        i = close + 2;
                    } else if run == 1
                        && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
                        && i + 1 < len
                        && !bytes[i + 1].is_ascii_whitespace()
                        && find_closing_single_star(raw, i + 1).is_some()
                    {
                        let close = find_closing_single_star(raw, i + 1).expect("checked above");
                        self.flush_plain_run(&mut plain_buf, base_bold, base_italic);
                        self.parse(&raw[i + 1..close], base_bold, true);
                        i = close + 1;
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
                                self.flush_plain_run(&mut plain_buf, base_bold, base_italic);
                                let label_raw = &raw[i + 1..i + 1 + rel_br];
                                let url_raw = raw[after_br + 1..after_br + 1 + rel_pa].trim();
                                let start = self.char_cursor;
                                let prev_suppress = self.suppress_links;
                                self.suppress_links = true;
                                self.parse(label_raw, base_bold, base_italic);
                                self.suppress_links = prev_suppress;
                                let end = self.char_cursor;
                                if end > start && !self.suppress_links {
                                    if let Some(target) = classify_uri(url_raw) {
                                        let raw_target = format_link_target(&target);
                                        self.links.push(WrappedLinkSpan {
                                            char_start: start,
                                            char_end: end,
                                            target,
                                            raw: raw_target,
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
        self.flush_plain_run(&mut plain_buf, base_bold, base_italic);
    }

    fn push_plain_with_extra_inline(&mut self, s: &str, base_bold: bool, base_italic: bool) {
        let bytes = s.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
        let seg_start = self.char_cursor;
        while i < len {
            if bytes[i] == b'~' && i + 1 < len && bytes[i + 1] == b'~' {
                if let Some(rel_end) = s[i + 2..].find("~~") {
                    if rel_end > 0 {
                        let inner = &s[i + 2..i + 2 + rel_end];
                        let st = self.char_cursor;
                        self.push_plain_with_extra_inline(inner, base_bold, base_italic);
                        self.push_style(st, self.char_cursor, StyledRunKind::Strike);
                        i += rel_end + 4;
                        continue;
                    }
                }
            }
            if bytes[i] == b'_' && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
                let run = count_byte_run(bytes, i, b'_');
                if run == 2 && i + 2 < len && !bytes[i + 2].is_ascii_whitespace() {
                    if let Some(close) = find_closing_double_underscore(s, i + 2) {
                        self.push_plain_with_extra_inline(&s[i + 2..close], true, base_italic);
                        i = close + 2;
                        continue;
                    }
                } else if run == 1 && i + 1 < len && !bytes[i + 1].is_ascii_whitespace() {
                    if let Some(close) = find_closing_single_underscore(s, i + 1) {
                        self.push_plain_with_extra_inline(&s[i + 1..close], base_bold, true);
                        i = close + 1;
                        continue;
                    }
                }
            }
            let ch = s[i..].chars().next().unwrap_or('\0');
            self.out.push(ch);
            self.char_cursor += 1;
            i += ch.len_utf8();
        }
        self.apply_base_styles(seg_start, self.char_cursor, base_bold, base_italic);
    }

    fn into_parts(self) -> (String, Vec<WrappedStyleSpan>, Vec<WrappedLinkSpan>) {
        (self.out, self.styles, self.links)
    }
}

/// Parse inline Markdown (`**bold**`, `__bold__`, `*italic*`, `_italic_`, `***bold italic***`,
/// single- and multi-backtick `` `code` ``, `[label](url)` preserving nested styles, bare
/// autolinks, `~~strike~~`, and CommonMark backslash escapes) in one UTF-8 pass into flat text
/// plus char-indexed style & link spans.
#[must_use]
pub fn parse_rich_inline(raw: &str) -> (String, Vec<WrappedStyleSpan>, Vec<WrappedLinkSpan>) {
    let mut parser = InlineParser::with_capacity(raw.len());
    parser.parse(raw, false, false);
    parser.into_parts()
}
