//! Monospace display-column and extended-grapheme-cluster line wrappers with inline style and
//! clickable link span projection.

use std::borrow::Cow;

use super::inline::autolinks_char_spans;
use super::types::{StyledLine, WrappedLinkSpan, WrappedStyleSpan};
use crate::display_width::{display_width, grapheme_clusters};

/// Expand ASCII tabs (`\t`) to spaces aligned on `tab_width`-column stops (`tab_width.max(1)`),
/// borrowing `line` with zero allocation when no tab is present.
#[must_use]
pub fn expand_tabs(line: &str, tab_width: usize) -> Cow<'_, str> {
    if !line.contains('\t') {
        return Cow::Borrowed(line);
    }
    let stop = tab_width.max(1);
    let mut out = String::with_capacity(line.len() + 8);
    let mut col = 0usize;
    for (cluster, cw) in grapheme_clusters(line) {
        if cluster == "\t" {
            let spaces = stop - (col % stop);
            for _ in 0..spaces {
                out.push(' ');
            }
            col += spaces;
        } else {
            out.push_str(cluster);
            col += cw;
        }
    }
    Cow::Owned(out)
}

/// Wrap one literal code or tool-output line on extended grapheme cluster boundaries up to
/// `max_cols` display columns, expanding tabs to 4-column stops first so tabbed code aligns cleanly.
#[must_use]
pub fn wrap_literal_line_cols(line: &str, max_cols: usize) -> Vec<String> {
    let limit = max_cols.max(1);
    let expanded = expand_tabs(line, 4);
    let src = expanded.as_ref();
    if src.is_empty() {
        return vec![String::new()];
    }
    if display_width(src) <= limit {
        return vec![src.to_owned()];
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cols = 0usize;
    for (cluster, cw) in grapheme_clusters(src) {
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

/// Accumulates wrapped [`StyledLine`]s while projecting char-indexed style and link spans across
/// word and grapheme-cluster line breaks.
struct SpanWrapBuilder<'a> {
    styles: &'a [WrappedStyleSpan],
    links: &'a [WrappedLinkSpan],
    limit: usize,
    out: Vec<StyledLine>,
    cur_text: String,
    cur_cols: usize,
    cur_chars: usize,
    cur_styles: Vec<WrappedStyleSpan>,
    cur_links: Vec<WrappedLinkSpan>,
}

impl<'a> SpanWrapBuilder<'a> {
    fn new(styles: &'a [WrappedStyleSpan], links: &'a [WrappedLinkSpan], max_cols: usize) -> Self {
        Self {
            styles,
            links,
            limit: max_cols.max(1),
            out: Vec::new(),
            cur_text: String::new(),
            cur_cols: 0,
            cur_chars: 0,
            cur_styles: Vec::new(),
            cur_links: Vec::new(),
        }
    }

    fn project_chunk(&mut self, orig_start: usize, orig_end: usize, out_start: usize) {
        project_styles_for_chunk(
            orig_start,
            orig_end,
            out_start,
            self.styles,
            &mut self.cur_styles,
        );
        project_links_for_chunk(
            orig_start,
            orig_end,
            out_start,
            self.links,
            &mut self.cur_links,
        );
    }

    fn flush_current(&mut self) {
        self.out.push(StyledLine {
            text: std::mem::take(&mut self.cur_text),
            styles: std::mem::take(&mut self.cur_styles),
            links: std::mem::take(&mut self.cur_links),
        });
        self.cur_cols = 0;
        self.cur_chars = 0;
    }

    fn push_hard_wrapped(&mut self, word: &str, word_char_start: usize) {
        let mut chunk_orig = word_char_start;
        let mut chunk_out_start = self.cur_chars;
        let mut chunk_chars = 0usize;
        for (cluster, cluster_cols) in grapheme_clusters(word) {
            if !self.cur_text.is_empty() && self.cur_cols + cluster_cols > self.limit {
                self.project_chunk(chunk_orig, chunk_orig + chunk_chars, chunk_out_start);
                self.flush_current();
                chunk_orig += chunk_chars;
                chunk_out_start = 0;
                chunk_chars = 0;
            }
            let n_chars = cluster.chars().count();
            self.cur_text.push_str(cluster);
            self.cur_cols += cluster_cols;
            self.cur_chars += n_chars;
            chunk_chars += n_chars;
        }
        if chunk_chars > 0 {
            self.project_chunk(chunk_orig, chunk_orig + chunk_chars, chunk_out_start);
        }
    }

    fn push_word(&mut self, word: &str, word_char_start: usize, word_char_end: usize) {
        let word_chars = word_char_end - word_char_start;
        let word_cols = display_width(word);
        if self.cur_text.is_empty() {
            if word_cols <= self.limit {
                self.cur_text.push_str(word);
                self.project_chunk(word_char_start, word_char_end, 0);
                self.cur_cols = word_cols;
                self.cur_chars = word_chars;
            } else {
                self.push_hard_wrapped(word, word_char_start);
            }
        } else if self.cur_cols + 1 + word_cols <= self.limit {
            self.cur_text.push(' ');
            self.cur_cols += 1;
            self.cur_chars += 1;
            let out_start = self.cur_chars;
            self.cur_text.push_str(word);
            self.project_chunk(word_char_start, word_char_end, out_start);
            self.cur_cols += word_cols;
            self.cur_chars += word_chars;
        } else {
            self.flush_current();
            if word_cols <= self.limit {
                self.cur_text.push_str(word);
                self.project_chunk(word_char_start, word_char_end, 0);
                self.cur_cols = word_cols;
                self.cur_chars = word_chars;
            } else {
                self.push_hard_wrapped(word, word_char_start);
            }
        }
    }

    fn finish(mut self) -> Vec<StyledLine> {
        if !self.cur_text.is_empty() || self.out.is_empty() {
            self.out.push(StyledLine {
                text: self.cur_text,
                styles: self.cur_styles,
                links: self.cur_links,
            });
        }
        self.out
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
    let mut builder = SpanWrapBuilder::new(styles, links, max_cols);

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
        builder.push_word(word, word_char_start, char_pos);
    }
    builder.finish()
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

/// Wrap a literal code / plain-text line on extended grapheme cluster boundaries by monospace
/// display columns while projecting autolinks onto wrapped segments.
pub(super) fn wrap_literal_line_with_links(
    line: &str,
    max_chars: usize,
    cont_prefix: &str,
) -> Vec<(String, Vec<WrappedLinkSpan>)> {
    let limit = max_chars.max(8);
    let expanded = expand_tabs(line, 4);
    let line = expanded.as_ref();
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
