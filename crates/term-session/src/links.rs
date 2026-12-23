//! Generic closure-based hyperlink (`OSC 8`) and soft-wrapped plain-text link lookup on
//! [`term_cells::Screen`].
//!
//! Callers provide URI classification and plain-text detection closures so `term-session` stays
//! completely free of `glyph-ui` and regex dependencies while desktop `glyph-host` and
//! `tinytab-stage` share one single lookup implementation.

use term_cells::{LogicalCellSpan, Screen};

/// A plain-text link span located inside a soft-wrapped logical line's UTF-8 text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlainLinkMatch<T> {
    pub kind: T,
    pub raw: String,
    pub byte_start: usize,
    pub byte_end: usize,
}

/// Resolved link at a [`Screen`] cell with its screen cell spans and origin (`OSC 8` vs plain text).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenLinkMatch<T> {
    pub kind: T,
    pub raw: String,
    pub cell_spans: Vec<LogicalCellSpan>,
    pub from_osc8: bool,
}

/// Look up a clickable link at `(col, row)` on `screen`:
/// 1. Explicit `OSC 8` hyperlinks (`Screen::hyperlink_range_at`) take precedence, classified via
///    `classify_uri`.
/// 2. Falls back to the soft-wrapped logical line (`Screen::logical_line_at`) scanned at the
///    cell's UTF-8 byte offset via `scan_logical_line`.
#[must_use]
pub fn find_screen_link_with<T>(
    screen: &Screen,
    col: u16,
    row: u16,
    classify_uri: impl FnOnce(&str) -> Option<T>,
    scan_logical_line: impl FnOnce(&str, usize) -> Option<PlainLinkMatch<T>>,
) -> Option<ScreenLinkMatch<T>> {
    if col >= screen.cols || row >= screen.rows {
        return None;
    }

    if let Some(osc8) = screen.hyperlink_range_at(col, row) {
        if let Some(kind) = classify_uri(osc8.uri) {
            let mut cell_spans = Vec::new();
            for r in osc8.start_row..=osc8.end_row {
                let cs = if r == osc8.start_row {
                    osc8.start_col
                } else {
                    0
                };
                let ce = if r == osc8.end_row {
                    osc8.end_col
                } else {
                    screen.cols
                };
                if ce > cs {
                    cell_spans.push(LogicalCellSpan {
                        row: r,
                        col_start: cs,
                        col_end: ce,
                    });
                }
            }
            if !cell_spans.is_empty() {
                return Some(ScreenLinkMatch {
                    kind,
                    raw: osc8.uri.to_owned(),
                    cell_spans,
                    from_osc8: true,
                });
            }
        }
    }

    let logical = screen.logical_line_at(row);
    let byte_idx = logical.byte_at_cell(row, col)?;
    let detected = scan_logical_line(&logical.text, byte_idx)?;
    let cell_spans = logical.cell_spans_for_bytes(detected.byte_start, detected.byte_end);
    if cell_spans.is_empty() {
        return None;
    }
    Some(ScreenLinkMatch {
        kind: detected.kind,
        raw: detected.raw,
        cell_spans,
        from_osc8: false,
    })
}

#[cfg(test)]
mod tests {
    use term_cells::{Cell, LinkSpan};

    use super::*;

    fn write_ascii(screen: &mut Screen, row: u16, text: &str) {
        let cols = usize::from(screen.cols);
        for (i, ch) in text.chars().take(cols).enumerate() {
            screen.cells[usize::from(row) * cols + i] = Cell {
                content: u32::from(ch),
                ..Cell::BLANK
            };
        }
    }

    #[test]
    fn osc8_hyperlink_takes_precedence_and_builds_multi_row_spans() {
        let mut screen = Screen::new(10, 3);
        write_ascii(&mut screen, 0, "see click ");
        write_ascii(&mut screen, 1, "here now  ");
        screen.wrapped[0] = true;
        screen.hyperlinks = vec!["https://example.org/docs".to_owned()];
        screen.link_spans = vec![
            LinkSpan {
                row: 0,
                start_col: 4,
                end_col: 10,
                link_id: 0,
            },
            LinkSpan {
                row: 1,
                start_col: 0,
                end_col: 4,
                link_id: 0,
            },
        ];

        // Out-of-bounds cell returns None.
        assert!(find_screen_link_with(&screen, 10, 0, |_| Some("x"), |_, _| None).is_none());
        assert!(find_screen_link_with(&screen, 0, 3, |_| Some("x"), |_, _| None).is_none());

        let hit = find_screen_link_with(
            &screen,
            5,
            0,
            |uri| uri.starts_with("https://").then_some("url"),
            |_, _| panic!("plain-text scanner must not run when OSC 8 classifies"),
        )
        .expect("OSC 8 match");
        assert!(hit.from_osc8);
        assert_eq!(hit.kind, "url");
        assert_eq!(hit.raw, "https://example.org/docs");
        assert_eq!(
            hit.cell_spans,
            vec![
                LogicalCellSpan {
                    row: 0,
                    col_start: 4,
                    col_end: 10
                },
                LogicalCellSpan {
                    row: 1,
                    col_start: 0,
                    col_end: 4
                },
            ]
        );
    }

    #[test]
    fn soft_wrapped_plain_text_fallback_returns_wrapped_cell_spans() {
        let mut screen = Screen::new(10, 3);
        write_ascii(&mut screen, 0, "go https:/");
        write_ascii(&mut screen, 1, "/a.io/x ok");
        screen.wrapped[0] = true;

        let scan_url = |text: &str, byte_idx: usize| {
            let start = text.find("https://")?;
            let tail = &text[start..];
            let end = start + tail.find(' ').unwrap_or(tail.len());
            if byte_idx >= start && byte_idx < end {
                Some(PlainLinkMatch {
                    kind: "plain-url",
                    raw: text[start..end].to_owned(),
                    byte_start: start,
                    byte_end: end,
                })
            } else {
                None
            }
        };

        let hit = find_screen_link_with(&screen, 2, 1, |_| None, scan_url)
            .expect("soft-wrapped plain-text match");
        assert!(!hit.from_osc8);
        assert_eq!(hit.kind, "plain-url");
        assert_eq!(hit.raw, "https://a.io/x");
        assert_eq!(
            hit.cell_spans,
            vec![
                LogicalCellSpan {
                    row: 0,
                    col_start: 3,
                    col_end: 10
                },
                LogicalCellSpan {
                    row: 1,
                    col_start: 0,
                    col_end: 7
                },
            ]
        );
    }
}
