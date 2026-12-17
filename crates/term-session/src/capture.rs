//! Styled `g3d-termd` `CaptureFormat::Vt` scrollback parser, O(1) content hashing, and W3C
//! key-code helpers shared across Stage frontends.

use glyph_vt::{Theme, Vt};
use term_cells::{Cell, LinkSpan, Screen};

/// Minimal deterministic 64-bit FNV-1a hasher for scrollback change detection.
struct Fnv64(u64);

impl Fnv64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    #[inline]
    fn new() -> Self {
        Self(Self::OFFSET)
    }

    #[inline]
    fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
    }

    #[inline]
    fn write_u64(&mut self, v: u64) {
        self.write_bytes(&v.to_le_bytes());
    }

    #[inline]
    fn write_str(&mut self, s: &str) {
        self.write_u64(s.len() as u64);
        self.write_bytes(s.as_bytes());
    }

    #[inline]
    fn finish(self) -> u64 {
        self.0
    }
}

/// Upper bound on visible columns for one `CaptureFormat::Vt` line, accounting for wide scalars
/// and cursor-advance / erase-char CSI sequences (`C`, `G`, `X`, `b`).
#[must_use]
pub fn estimate_vt_line_cols(line: &str) -> usize {
    let b = line.as_bytes();
    let mut i = 0usize;
    let mut col = 0usize;
    let mut max_col = 0usize;
    while i < b.len() {
        if b[i] == 0x1B && i + 1 < b.len() {
            match b[i + 1] {
                b'[' => {
                    let start = i + 2;
                    i = start;
                    while i < b.len() && !(0x40..=0x7E).contains(&b[i]) {
                        i += 1;
                    }
                    if i < b.len() {
                        let param = std::str::from_utf8(&b[start..i])
                            .ok()
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(1)
                            .max(1);
                        match b[i] {
                            b'C' | b'b' => col = col.saturating_add(param),
                            b'G' => col = param.saturating_sub(1),
                            b'X' => max_col = max_col.max(col.saturating_add(param)),
                            _ => {}
                        }
                        max_col = max_col.max(col);
                        i += 1;
                    }
                    continue;
                }
                b']' => {
                    i += 2;
                    while i < b.len() {
                        if b[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if b[i] == 0x1B && i + 1 < b.len() && b[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                }
                _ => {
                    // Only skip the following byte when it is single-byte ASCII; a non-ASCII
                    // UTF-8 lead byte must not be split mid-character.
                    i += if b[i + 1].is_ascii() { 2 } else { 1 };
                    continue;
                }
            }
        }
        let Some(ch) = line[i..].chars().next() else {
            break;
        };
        i += ch.len_utf8();
        if ch == '\t' {
            col = col.saturating_add(8 - (col % 8));
            max_col = max_col.max(col);
        } else if !ch.is_control() {
            col = col.saturating_add(if ch.is_ascii() { 1 } else { 2 });
            max_col = max_col.max(col);
        }
    }
    max_col
}

/// Parsed VT scrollback payload preserving styled cells, grapheme clusters, soft-wrap flags,
/// `OSC 8` hyperlinks, and its deterministic content hash.
#[derive(Clone, Debug, Default)]
pub struct ParsedScrollback {
    pub rows: Vec<Vec<Cell>>,
    pub clusters: Vec<String>,
    pub wrapped: Vec<bool>,
    pub hyperlinks: Vec<String>,
    pub link_spans: Vec<LinkSpan>,
    pub hash: u64,
}

/// Parses `g3d-termd` `CaptureFormat::Vt` text into styled [`Cell`] rows, grapheme clusters,
/// soft-wrap metadata, and `OSC 8` hyperlinks using [`Vt`], and hashes the result for O(1)
/// change detection.
#[must_use]
pub fn parse_vt_capture(text: &str, min_cols: u16, theme: &Theme) -> ParsedScrollback {
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    if trimmed.is_empty() {
        return ParsedScrollback::default();
    }
    let lines: Vec<&str> = trimmed.split('\n').collect();
    let max_cols = lines
        .iter()
        .map(|l| estimate_vt_line_cols(l))
        .max()
        .unwrap_or(1)
        .max(usize::from(min_cols))
        .clamp(1, 2048) as u16;
    let num_rows = lines.len().min(u16::MAX as usize) as u16;

    let mut vt = Vt::new(max_cols, num_rows, theme);
    for (idx, line) in lines.iter().take(usize::from(num_rows)).enumerate() {
        if idx > 0 {
            vt.feed(b"\r\n");
        }
        vt.feed(line.as_bytes());
    }
    let mut screen = Screen::new(max_cols, num_rows);
    vt.fill(&mut screen);

    let mut rows = Vec::with_capacity(usize::from(num_rows));
    for r in 0..num_rows {
        let mut row = screen.row(r).to_vec();
        while row.last().is_some_and(|c| {
            c.content == 0 && c.bg == 0 && c.attrs == 0 && c.ul == 0 && c.width == 1
        }) {
            row.pop();
        }
        rows.push(row);
    }
    let hash = hash_scrollback(
        &rows,
        &screen.clusters,
        &screen.wrapped,
        &screen.hyperlinks,
        &screen.link_spans,
    );
    ParsedScrollback {
        rows,
        clusters: screen.clusters,
        wrapped: screen.wrapped,
        hyperlinks: screen.hyperlinks,
        link_spans: screen.link_spans,
        hash,
    }
}

/// Deterministic 64-bit content hash of parsed scrollback rows, clusters, soft-wrap flags, and
/// `OSC 8` links.
#[must_use]
pub fn hash_scrollback(
    rows: &[Vec<Cell>],
    clusters: &[String],
    wrapped: &[bool],
    hyperlinks: &[String],
    link_spans: &[LinkSpan],
) -> u64 {
    let mut h = Fnv64::new();
    h.write_u64(rows.len() as u64);
    for row in rows {
        h.write_u64(row.len() as u64);
        for c in row {
            let w0 = u64::from(c.content) | (u64::from(c.fg) << 32);
            let w1 = u64::from(c.bg) | (u64::from(c.ul) << 32);
            let w2 = (u64::from(c.attrs) << 8) | u64::from(c.width);
            h.write_u64(w0);
            h.write_u64(w1);
            h.write_u64(w2);
        }
    }
    h.write_u64(clusters.len() as u64);
    for cl in clusters {
        h.write_str(cl);
    }
    h.write_u64(wrapped.len() as u64);
    for &w in wrapped {
        h.write_bytes(&[u8::from(w)]);
    }
    h.write_u64(hyperlinks.len() as u64);
    for uri in hyperlinks {
        h.write_str(uri);
    }
    h.write_u64(link_spans.len() as u64);
    for sp in link_spans {
        let coords =
            u64::from(sp.row) | (u64::from(sp.start_col) << 16) | (u64::from(sp.end_col) << 32);
        h.write_u64(coords);
        h.write_u64(u64::from(sp.link_id));
    }
    h.finish()
}

/// Maps a printable ASCII character to its W3C `KeyboardEvent.code` string for `termd-client`.
#[must_use]
pub fn w3c_code_for_char(ch: char) -> String {
    match ch {
        'a'..='z' => format!("Key{}", ch.to_ascii_uppercase()),
        'A'..='Z' => format!("Key{ch}"),
        '0'..='9' => format!("Digit{ch}"),
        ' ' => "Space".into(),
        '-' | '_' => "Minus".into(),
        '=' | '+' => "Equal".into(),
        '[' | '{' => "BracketLeft".into(),
        ']' | '}' => "BracketRight".into(),
        '\\' | '|' => "Backslash".into(),
        ';' | ':' => "Semicolon".into(),
        '\'' | '"' => "Quote".into(),
        '`' | '~' => "Backquote".into(),
        ',' | '<' => "Comma".into(),
        '.' | '>' => "Period".into(),
        '/' | '?' => "Slash".into(),
        '!' => "Digit1".into(),
        '@' => "Digit2".into(),
        '#' => "Digit3".into(),
        '$' => "Digit4".into(),
        '%' => "Digit5".into(),
        '^' => "Digit6".into(),
        '&' => "Digit7".into(),
        '*' => "Digit8".into(),
        '(' => "Digit9".into(),
        ')' => "Digit0".into(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_styled_vt_capture_with_osc8_and_deterministic_hash() {
        let theme = Theme::default();
        let sample =
            "\x1b[1;31mERR\x1b[0m \x1b]8;;https://example.org\x07docs\x1b]8;;\x07\nline 2\n";
        let a = parse_vt_capture(sample, 40, &theme);
        let b = parse_vt_capture(sample, 40, &theme);
        assert_eq!(a.rows.len(), 2);
        assert_eq!(a.hash, b.hash);
        assert_ne!(a.hash, 0);
        assert!(
            a.hyperlinks.iter().any(|u| u == "https://example.org"),
            "OSC 8 hyperlink must be preserved: {:?}",
            a.hyperlinks
        );
        assert!(!a.link_spans.is_empty());
    }

    #[test]
    fn estimate_vt_line_cols_tracks_csi_cursor_advance_and_tabs() {
        assert_eq!(estimate_vt_line_cols("ab\tc"), 9);
        assert_eq!(estimate_vt_line_cols("a\x1b[10Cb"), 12);
        assert_eq!(estimate_vt_line_cols("\x1b[5Gx"), 5);
        assert_eq!(estimate_vt_line_cols("a\x1b[4X"), 5);
        assert_eq!(estimate_vt_line_cols("a\x1b[3b"), 4);
        assert_eq!(
            estimate_vt_line_cols("\x1b]8;;https://example.org\x1b\\ok\x1b]8;;\x1b\\"),
            2
        );
    }

    #[test]
    fn estimate_vt_line_cols_never_panics_on_non_ascii_esc_or_huge_csi_params() {
        assert_eq!(estimate_vt_line_cols("\x1bé"), 2);
        assert_eq!(
            estimate_vt_line_cols("a\x1b[18446744073709551615C"),
            usize::MAX
        );
        assert_eq!(
            estimate_vt_line_cols("a\x1b[18446744073709551615X"),
            usize::MAX
        );
        assert_eq!(
            estimate_vt_line_cols("\x1b[18446744073709551615G\t"),
            usize::MAX
        );
        assert_eq!(
            estimate_vt_line_cols("\x1b[18446744073709551615G中"),
            usize::MAX
        );
        let empty = parse_vt_capture("", 40, &Theme::default());
        assert!(empty.rows.is_empty());
        let nl_only = parse_vt_capture("\n", 40, &Theme::default());
        assert!(nl_only.rows.is_empty());
    }

    #[test]
    fn hash_scrollback_detects_wrapped_and_high_link_id_changes() {
        let rows = vec![vec![Cell::default()]];
        let span_lo = vec![LinkSpan {
            row: 0,
            start_col: 0,
            end_col: 1,
            link_id: 1,
        }];
        let span_hi = vec![LinkSpan {
            row: 0,
            start_col: 0,
            end_col: 1,
            link_id: 1 | (1 << 17),
        }];
        let h_base = hash_scrollback(&rows, &[], &[false], &[], &span_lo);
        let h_wrap = hash_scrollback(&rows, &[], &[true], &[], &span_lo);
        let h_link = hash_scrollback(&rows, &[], &[false], &[], &span_hi);
        assert_ne!(h_base, h_wrap, "wrapped flag must affect hash");
        assert_ne!(h_base, h_link, "upper 16 bits of link_id must affect hash");
    }

    #[test]
    fn w3c_code_maps_letters_digits_and_symbols() {
        assert_eq!(w3c_code_for_char('a'), "KeyA");
        assert_eq!(w3c_code_for_char('Z'), "KeyZ");
        assert_eq!(w3c_code_for_char('7'), "Digit7");
        assert_eq!(w3c_code_for_char(' '), "Space");
        assert_eq!(w3c_code_for_char('/'), "Slash");
        assert_eq!(w3c_code_for_char('!'), "Digit1");
    }
}
