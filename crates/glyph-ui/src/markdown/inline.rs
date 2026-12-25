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
}

impl InlineParser {
    fn with_capacity(cap: usize) -> Self {
        Self {
            out: String::with_capacity(cap),
            styles: Vec::new(),
            links: Vec::new(),
            char_cursor: 0,
        }
    }

    fn flush_plain_run(&mut self, plain: &mut String, base_bold: bool) {
        if plain.is_empty() {
            return;
        }
        let detected = scan_links(plain);
        let mut cursor = 0usize;
        for d in detected {
            if d.byte_start > cursor {
                self.push_plain_with_extra_inline(&plain[cursor..d.byte_start], base_bold);
            }
            let seg = &plain[d.byte_start..d.byte_end];
            let clen = seg.chars().count();
            if clen > 0 {
                let raw_target = format_link_target(&d.kind);
                self.links.push(WrappedLinkSpan {
                    char_start: self.char_cursor,
                    char_end: self.char_cursor + clen,
                    target: d.kind,
                    raw: raw_target,
                });
                self.out.push_str(seg);
                self.char_cursor += clen;
            }
            cursor = d.byte_end;
        }
        if cursor < plain.len() {
            self.push_plain_with_extra_inline(&plain[cursor..], base_bold);
        }
        plain.clear();
    }

    fn parse(&mut self, raw: &str, base_bold: bool) {
        let bytes = raw.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
        let mut plain_buf = String::new();

        while i < len {
            match bytes[i] {
                b'\\'
                    if i + 1 < len && matches!(bytes[i + 1], b'|' | b'*' | b'`' | b'[' | b']') =>
                {
                    plain_buf.push(bytes[i + 1] as char);
                    i += 2;
                }
                b'`' => {
                    if let Some(rel_end) = raw[i + 1..].find('`') {
                        self.flush_plain_run(&mut plain_buf, base_bold);
                        let code = &raw[i + 1..i + 1 + rel_end];
                        let clen = code.chars().count();
                        if clen > 0 {
                            self.styles.push(WrappedStyleSpan {
                                char_start: self.char_cursor,
                                char_end: self.char_cursor + clen,
                                kind: StyledRunKind::Code,
                            });
                            if let Some(target) = scan_links(code)
                                .into_iter()
                                .find(|l| l.byte_start == 0 && l.byte_end == code.len())
                                .map(|l| l.kind)
                            {
                                let raw_target = format_link_target(&target);
                                self.links.push(WrappedLinkSpan {
                                    char_start: self.char_cursor,
                                    char_end: self.char_cursor + clen,
                                    target,
                                    raw: raw_target,
                                });
                            }
                            self.out.push_str(code);
                            self.char_cursor += clen;
                        }
                        i += rel_end + 2;
                    } else {
                        plain_buf.push('`');
                        i += 1;
                    }
                }
                b'*' if i + 1 < len && bytes[i + 1] == b'*' => {
                    if let Some(rel_end) = raw[i + 2..].find("**") {
                        self.flush_plain_run(&mut plain_buf, base_bold);
                        let inner = &raw[i + 2..i + 2 + rel_end];
                        self.parse(inner, true);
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
                                self.flush_plain_run(&mut plain_buf, base_bold);
                                let label_raw = &raw[i + 1..i + 1 + rel_br];
                                let url_raw = raw[after_br + 1..after_br + 1 + rel_pa].trim();
                                let label = clean_inline_markdown(label_raw);
                                let clen = label.chars().count();
                                if let Some(target) = classify_uri(url_raw) {
                                    if clen > 0 {
                                        let raw_target = format_link_target(&target);
                                        self.links.push(WrappedLinkSpan {
                                            char_start: self.char_cursor,
                                            char_end: self.char_cursor + clen,
                                            target,
                                            raw: raw_target,
                                        });
                                        self.out.push_str(&label);
                                        self.char_cursor += clen;
                                    }
                                } else if clen > 0 {
                                    let start = self.char_cursor;
                                    self.out.push_str(&label);
                                    self.char_cursor += clen;
                                    if base_bold {
                                        self.styles.push(WrappedStyleSpan {
                                            char_start: start,
                                            char_end: self.char_cursor,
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
        self.flush_plain_run(&mut plain_buf, base_bold);
    }

    fn push_plain_with_extra_inline(&mut self, s: &str, base_bold: bool) {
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
                        let clen = inner.chars().count();
                        self.out.push_str(inner);
                        self.char_cursor += clen;
                        self.styles.push(WrappedStyleSpan {
                            char_start: st,
                            char_end: self.char_cursor,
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
                    self.out.push_str(inner);
                    self.char_cursor += clen;
                    i += rel_end + 2;
                    continue;
                }
            }
            let ch = s[i..].chars().next().unwrap_or('\0');
            self.out.push(ch);
            self.char_cursor += 1;
            i += ch.len_utf8();
        }
        if base_bold && self.char_cursor > seg_start {
            self.styles.push(WrappedStyleSpan {
                char_start: seg_start,
                char_end: self.char_cursor,
                kind: StyledRunKind::Bold,
            });
        }
    }

    fn into_parts(self) -> (String, Vec<WrappedStyleSpan>, Vec<WrappedLinkSpan>) {
        (self.out, self.styles, self.links)
    }
}

/// Parse inline Markdown (`**bold**`, `` `code` ``, `[label](url)`, bare autolinks, `~~strike~~`,
/// backslash escapes, and unambiguous `*italic*` marker stripping) in one UTF-8 pass into flat
/// text plus char-indexed style & link spans.
#[must_use]
pub fn parse_rich_inline(raw: &str) -> (String, Vec<WrappedStyleSpan>, Vec<WrappedLinkSpan>) {
    let mut parser = InlineParser::with_capacity(raw.len());
    parser.parse(raw, false);
    parser.into_parts()
}
