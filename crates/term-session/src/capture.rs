//! Styled `g3d-termd` `CaptureFormat::Vt` scrollback parser, O(1) content hashing, and W3C
//! key-code helpers shared across Stage frontends.

use glyph_vt::cell_width::char_width;
use glyph_vt::{Theme, Vt};
use term_cells::{Cell, LinkSpan, Screen, StyleEntry};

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

/// Upper bound on visible columns for one `CaptureFormat::Vt` line, accounting for Unicode cell
/// widths ([`glyph_vt::cell_width::char_width`]), `VS16` widening under mode `?2027`, tabs, and
/// cursor-advance / erase-char / repeat CSI sequences (`C`, `G`, `X`, `b`).
#[must_use]
pub fn estimate_vt_line_cols(line: &str) -> usize {
    let b = line.as_bytes();
    let mut i = 0usize;
    let mut col = 0usize;
    let mut max_col = 0usize;
    // Width of the cell immediately to the left of the cursor (`0` if none / reset by cursor move)
    // so a following `U+FE0F` (VS16) can conservatively account for 1 -> 2 widening under `?2027h`.
    let mut prev_cell_width = 0usize;
    // Width of the last printed graphic character for CSI `b` (`REP`).
    let mut last_rep_width = 1usize;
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
                            b'C' => {
                                col = col.saturating_add(param);
                                prev_cell_width = 0;
                            }
                            b'b' => {
                                col = col.saturating_add(param.saturating_mul(last_rep_width));
                                prev_cell_width = last_rep_width;
                            }
                            b'G' => {
                                col = param.saturating_sub(1);
                                prev_cell_width = 0;
                            }
                            b'X' => {
                                max_col = max_col.max(col.saturating_add(param));
                                prev_cell_width = 0;
                            }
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
                    prev_cell_width = 0;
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
            prev_cell_width = 0;
        } else if ch.is_control() {
            prev_cell_width = 0;
        } else {
            let cp = ch as u32;
            let w = usize::from(char_width(cp));
            if w > 0 {
                col = col.saturating_add(w);
                max_col = max_col.max(col);
                prev_cell_width = w;
                last_rep_width = w;
            } else if cp == 0xFE0F && prev_cell_width == 1 {
                // Mode `?2027h` widens a 1-column base cell to 2 columns on `VS16`.
                col = col.saturating_add(1);
                max_col = max_col.max(col);
                prev_cell_width = 2;
            }
        }
    }
    max_col
}

/// Parsed VT scrollback payload preserving styled cells, style palette, grapheme clusters,
/// soft-wrap flags, `OSC 8` hyperlinks, and its deterministic content hash.
#[derive(Clone, Debug, Default)]
pub struct ParsedScrollback {
    pub rows: Vec<Vec<Cell>>,
    pub styles: Vec<StyleEntry>,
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
            let st = screen.cell_style(c);
            c.content == 0 && st.bg == 0 && st.attrs == 0 && st.ul == 0 && c.width == 1
        }) {
            row.pop();
        }
        rows.push(row);
    }
    let hash = hash_scrollback(
        &rows,
        &screen.styles,
        &screen.clusters,
        &screen.wrapped,
        &screen.hyperlinks,
        &screen.link_spans,
    );
    ParsedScrollback {
        rows,
        styles: screen.styles,
        clusters: screen.clusters,
        wrapped: screen.wrapped,
        hyperlinks: screen.hyperlinks,
        link_spans: screen.link_spans,
        hash,
    }
}

/// Deterministic 64-bit content hash of parsed scrollback rows, style table, clusters, soft-wrap
/// flags, and `OSC 8` links.
#[must_use]
pub fn hash_scrollback(
    rows: &[Vec<Cell>],
    styles: &[StyleEntry],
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
            let w0 = u64::from(c.content) | (u64::from(c.style) << 32) | (u64::from(c.width) << 48);
            h.write_u64(w0);
        }
    }
    h.write_u64(styles.len() as u64);
    for st in styles {
        let w0 = u64::from(st.fg) | (u64::from(st.bg) << 32);
        let w1 = u64::from(st.ul) | (u64::from(st.attrs) << 32);
        h.write_u64(w0);
        h.write_u64(w1);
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
    fn estimate_vt_line_cols_uses_unicode_cell_widths() {
        // Narrow non-ASCII (Latin-1, box drawing, Greek, arrows) occupy 1 col, not 2.
        assert_eq!(estimate_vt_line_cols("café"), 4);
        assert_eq!(estimate_vt_line_cols("───│"), 4);
        assert_eq!(estimate_vt_line_cols("αβγ→"), 4);
        // Combining marks and zero-width format chars add 0 cols.
        assert_eq!(estimate_vt_line_cols("e\u{0301}"), 1);
        assert_eq!(estimate_vt_line_cols("a\u{200B}b"), 2);
        // Wide CJK and single emoji occupy 2 cols.
        assert_eq!(estimate_vt_line_cols("漢"), 2);
        assert_eq!(estimate_vt_line_cols("a漢b"), 4);
        assert_eq!(estimate_vt_line_cols("🔥"), 2);
        assert_eq!(estimate_vt_line_cols("😀"), 2);
        // VS16 conservatively widens width-1 base to 2 cols (upper bound for `?2027h`), while
        // VS15 keeps it at 1 col.
        assert_eq!(estimate_vt_line_cols("❤"), 1);
        assert_eq!(estimate_vt_line_cols("❤️"), 2);
        assert_eq!(estimate_vt_line_cols("❤︎"), 1);
        // Without `?2027h`, Vt prints ZWJ / skin-tone / flag scalars separately, so the upper
        // bound must stay >= the unclustered column sum so `parse_vt_capture` never wraps.
        assert_eq!(estimate_vt_line_cols("👨‍👩‍👧"), 6);
        assert_eq!(estimate_vt_line_cols("👍🏽"), 4);
        assert_eq!(estimate_vt_line_cols("🇺🇸"), 4);
        // CSI REP (`b`) repeats the previous character's width.
        assert_eq!(estimate_vt_line_cols("漢\x1b[2b"), 6);
        // `parse_vt_capture` with `?2027h` + VS16 heart never wraps or clamps to 1 col.
        let parsed = parse_vt_capture("\x1b[?2027h❤️", 1, &Theme::default());
        assert_eq!(parsed.rows.len(), 1);
        assert_eq!(parsed.rows[0].len(), 2);
        assert_eq!(parsed.rows[0][0].width, 2);
    }

    #[test]
    fn estimate_vt_line_cols_never_panics_on_non_ascii_esc_or_huge_csi_params() {
        assert_eq!(estimate_vt_line_cols("\x1bé"), 1);
        assert_eq!(estimate_vt_line_cols("\x1b漢"), 2);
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
    fn hash_scrollback_detects_styles_wrapped_and_high_link_id_changes() {
        let rows = vec![vec![Cell::default()]];
        let st_a = vec![StyleEntry::blank(term_cells::rgb(0xcc, 0xcc, 0xcc))];
        let st_b = vec![StyleEntry::blank(term_cells::rgb(0x11, 0x22, 0x33))];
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
        let h_base = hash_scrollback(&rows, &st_a, &[], &[false], &[], &span_lo);
        let h_style = hash_scrollback(&rows, &st_b, &[], &[false], &[], &span_lo);
        let h_wrap = hash_scrollback(&rows, &st_a, &[], &[true], &[], &span_lo);
        let h_link = hash_scrollback(&rows, &st_a, &[], &[false], &[], &span_hi);
        assert_ne!(h_base, h_style, "style palette change must affect hash");
        assert_ne!(h_base, h_wrap, "wrapped flag must affect hash");
        assert_ne!(h_base, h_link, "upper 16 bits of link_id must affect hash");
    }

    #[test]
    fn parse_vt_capture_keeps_styled_trailing_blanks_and_populates_styles() {
        let theme = Theme::default();
        // ECH (`CSI 3 X`) erases 3 blank cells (`content == 0`) with BCE blue background,
        // followed by unstyled blank cells (`content == 0, bg == 0`) out to column 20.
        let parsed = parse_vt_capture("hi\x1b[44m\x1b[3X\x1b[0m", 20, &theme);
        assert_eq!(parsed.rows.len(), 1);
        assert_eq!(
            parsed.rows[0].len(),
            5,
            "bg-filled blanks must not be trimmed"
        );
        assert_eq!(parsed.rows[0][4].content, 0);
        assert!(parsed.styles.len() >= 2);
        let fill_style = parsed.styles[usize::from(parsed.rows[0][4].style)];
        assert_eq!(fill_style.bg, theme.palette[4]);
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
