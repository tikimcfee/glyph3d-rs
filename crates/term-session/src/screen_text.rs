//! Selection text read from a [`Screen`] instead of a live `Vt`, with `glyph-vt`'s rules
//! (`Vt::text`, `Vt::block_text`, `Vt::row_text`), so `raw` and `cells` sessions answer the
//! same way and the UI thread never locks the worker's emulator.
//!
//! A cell reads as its scalar or cluster text, a blank cell as a space, a wide tail as nothing.
//! A soft-wrapped row whose last cell is blank and whose next row starts with a wide character
//! ends in Ghostty's spacer head, which reads as nothing too. Concealed (SGR 8) cells read as
//! spaces: a `Screen` carries no concealed text.

use term_cells::Screen;

/// `Vt::text`: stream text between cell boundaries `(col0, row0)` and `(col1, row1)` (`col` in
/// `0..=cols`, end-exclusive in reading order, either order). A boundary inside a wide character
/// widens over it; soft-wrapped rows join without a newline, hard breaks trim trailing
/// spaces/tabs.
pub(crate) fn text(screen: &Screen, col0: u16, row0: u16, col1: u16, row1: u16) -> String {
    let cols = usize::from(screen.cols);
    let rows = usize::from(screen.rows);
    if cols == 0 || rows == 0 {
        return String::new();
    }
    let clamp_row = |r: u16| usize::from(r).min(rows - 1);
    let clamp_col = |c: u16| usize::from(c).min(cols);
    let mut start_row = clamp_row(row0);
    let mut start_col = clamp_col(col0);
    let mut end_row = clamp_row(row1);
    let mut end_col = clamp_col(col1);
    if start_row > end_row || (start_row == end_row && start_col > end_col) {
        std::mem::swap(&mut start_row, &mut end_row);
        std::mem::swap(&mut start_col, &mut end_col);
    }
    if start_row == end_row && start_col >= end_col {
        return String::new();
    }
    if start_col > 0 && start_col < cols && screen.row(start_row as u16)[start_col].width == 0 {
        start_col -= 1;
    }
    if end_col > 0 && end_col < cols && screen.row(end_row as u16)[end_col - 1].width == 2 {
        end_col += 1;
    }

    let mut out = String::new();
    let mut line_start = 0usize;
    for y in start_row..=end_row {
        let lo = if y == start_row { start_col } else { 0 };
        let hi = if y == end_row { end_col } else { cols };
        push_row_slice(screen, y, lo, hi, &mut out);
        let joined = y < end_row && hi >= cols && screen.wrapped[y];
        if !joined {
            let trimmed_len = line_start + out[line_start..].trim_end_matches([' ', '\t']).len();
            out.truncate(trimmed_len);
            if y < end_row {
                out.push('\n');
                line_start = out.len();
            }
        }
    }
    out
}

/// `Vt::block_text`: columns `min..max` of rows `min..=max`, each row trimmed, joined by `'\n'`.
pub(crate) fn block_text(screen: &Screen, col0: u16, row0: u16, col1: u16, row1: u16) -> String {
    let cols = usize::from(screen.cols);
    let rows = usize::from(screen.rows);
    if cols == 0 || rows == 0 {
        return String::new();
    }
    let start_row = usize::from(row0.min(row1)).min(rows - 1);
    let end_row = usize::from(row0.max(row1)).min(rows - 1);
    let lo = usize::from(col0.min(col1)).min(cols);
    let hi = usize::from(col0.max(col1)).min(cols);
    if lo >= hi {
        return String::new();
    }
    let mut out = String::new();
    let mut row_buf = String::new();
    for y in start_row..=end_row {
        row_buf.clear();
        let row_lo = if lo > 0 && lo < cols && screen.row(y as u16)[lo].width == 0 {
            lo - 1
        } else {
            lo
        };
        push_row_slice(screen, y, row_lo, hi, &mut row_buf);
        out.push_str(row_buf.trim_end());
        if y < end_row {
            out.push('\n');
        }
    }
    out
}

/// `Vt::row_text`: one visual row with trailing spaces/tabs trimmed, no soft-wrap joining.
pub(crate) fn row_text(screen: &Screen, row: u16) -> String {
    let y = usize::from(row);
    if y >= usize::from(screen.rows) {
        return String::new();
    }
    let mut out = String::new();
    push_row_slice(screen, y, 0, usize::from(screen.cols), &mut out);
    let trimmed_len = out.trim_end_matches([' ', '\t']).len();
    out.truncate(trimmed_len);
    out
}

/// Fast zero-allocation check for whether any visible cell carries a non-whitespace character
/// (replaces allocating a full-screen string in `text_weight` for clear-hold checks).
pub(crate) fn has_visible_text(screen: &Screen) -> bool {
    if screen.cols == 0 || screen.rows == 0 {
        return false;
    }
    for cell in &screen.cells {
        if cell.width == 0 || cell.content == 0 {
            continue;
        }
        if cell.content < term_cells::CLUSTER_BASE {
            if let Some(ch) = char::from_u32(cell.content) {
                if !ch.is_whitespace() {
                    return true;
                }
            }
        } else if screen
            .content_str(cell)
            .chars()
            .any(|ch| !ch.is_whitespace())
        {
            return true;
        }
    }
    false
}

/// Non-whitespace characters on the whole screen (`vt_text_weight`'s measure), counted directly
/// over `&screen.cells` with zero heap allocations.
pub(crate) fn text_weight(screen: &Screen) -> usize {
    if screen.cols == 0 || screen.rows == 0 {
        return 0;
    }
    let mut count = 0usize;
    for cell in &screen.cells {
        if cell.width == 0 || cell.content == 0 {
            continue;
        }
        if cell.content < term_cells::CLUSTER_BASE {
            if let Some(ch) = char::from_u32(cell.content) {
                if !ch.is_whitespace() {
                    count += 1;
                }
            }
        } else {
            count += screen
                .content_str(cell)
                .chars()
                .filter(|c| !c.is_whitespace())
                .count();
        }
    }
    count
}

pub(crate) fn is_spacer_head(screen: &Screen, y: usize, x: usize) -> bool {
    let cols = usize::from(screen.cols);
    x + 1 == cols
        && y + 1 < usize::from(screen.rows)
        && screen.wrapped[y]
        && screen.row(y as u16)[x].content == 0
        && screen.row(y as u16 + 1)[0].width == 2
}

fn push_row_slice(screen: &Screen, y: usize, lo: usize, hi: usize, out: &mut String) {
    let row = screen.row(y as u16);
    for (x, cell) in row.iter().enumerate().take(hi).skip(lo) {
        if cell.width == 0 || is_spacer_head(screen, y, x) {
            continue;
        }
        if cell.content == 0 {
            out.push(' ');
        } else {
            out.push_str(&screen.content_str(cell));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glyph_vt::{Theme, Vt};

    /// Every boundary pair (including out-of-range ones) reads the same from the filled
    /// `Screen` as from the `Vt` that filled it.
    fn assert_matches_vt(cols: u16, rows: u16, bytes: &[u8]) -> usize {
        let mut vt = Vt::new(cols, rows, &Theme::default());
        vt.feed(bytes);
        let mut screen = Screen::new(cols, rows);
        vt.fill(&mut screen);
        let mut compared = 0;
        for row0 in 0..=rows {
            for col0 in 0..=cols + 1 {
                for row1 in 0..=rows {
                    for col1 in 0..=cols + 1 {
                        assert_eq!(
                            text(&screen, col0, row0, col1, row1),
                            vt.text(col0, row0, col1, row1),
                            "text({col0},{row0},{col1},{row1}) of {bytes:?}"
                        );
                        assert_eq!(
                            block_text(&screen, col0, row0, col1, row1),
                            vt.block_text(col0, row0, col1, row1),
                            "block_text({col0},{row0},{col1},{row1}) of {bytes:?}"
                        );
                        compared += 1;
                    }
                }
            }
        }
        for r in 0..=rows {
            assert_eq!(
                row_text(&screen, r),
                vt.row_text(r),
                "row_text({r}) of {bytes:?}"
            );
        }
        let vt_weight = vt
            .text(0, 0, cols - 1, rows - 1)
            .chars()
            .filter(|c| !c.is_whitespace())
            .count();
        assert_eq!(text_weight(&screen), vt_weight);
        compared
    }

    #[test]
    fn soft_wraps_and_trailing_blanks_read_like_vt() {
        let n = assert_matches_vt(5, 4, b"abcdefgh  \r\nij\tk  \r\n  x");
        assert_eq!(n, 5 * 7 * 5 * 7);
    }

    #[test]
    fn wide_characters_spacer_heads_and_clusters_read_like_vt() {
        assert_matches_vt(5, 4, "abcd中ef".as_bytes());
        assert_matches_vt(6, 3, "e\u{301}x中\u{301}y\r\n文字文字".as_bytes());
    }

    #[test]
    fn an_empty_or_cleared_screen_reads_empty() {
        assert_matches_vt(4, 2, b"");
        assert_matches_vt(4, 2, b"ab\x1b[2J");
        let empty = Screen::default();
        assert_eq!(text(&empty, 0, 0, 3, 3), "");
        assert_eq!(block_text(&empty, 0, 0, 3, 3), "");
        assert_eq!(row_text(&empty, 0), "");
        assert_eq!(text_weight(&empty), 0);
        assert!(!has_visible_text(&empty));
        let mut s = Screen::new(4, 2);
        assert!(!has_visible_text(&s));
        s.row_mut(0)[0].content = ' ' as u32;
        assert!(!has_visible_text(&s));
        s.row_mut(1)[3].content = 'z' as u32;
        assert!(has_visible_text(&s));
    }
}
