//! Shared terminal text-selection model over [`term_cells::Screen`] (single owner for Stage,
//! TinyTab, and any other `term-session` host).
//!
//! Supports:
//! - Single-click stream (`SelectionMode::Cell`) and rectangular column block (`block = true`)
//! - Double-click word selection (`SelectionMode::Word`) using Ghostty's
//!   [`WORD_BOUNDARY_DEFAULT`] across soft-wrapped rows (`Screen::wrapped`)
//! - Triple-click logical-line selection (`SelectionMode::Line`) joining soft-wrapped rows and
//!   trimming outer blank cells
//! - Zero-allocation coordinate updates (`start`, `extend`, `lo`, `hi`, `bounds`)
//! - Live viewport tracking via [`TerminalSelection::sync_after_fill`] (using [`ScreenFillDelta`])
//!   and [`TerminalSelection::shift_for_scrollback`]
//! - Copy extraction delegating directly to `screen_text::{text, block_text}` so wide-char
//!   widening, Ghostty wrap spacer heads, grapheme clusters, and soft-wrap joining stay in one
//!   place.

use std::collections::HashSet;
use std::ops::Range;

use term_cells::{Screen, CLUSTER_BASE};

use crate::screen_text;
use crate::ScreenFillDelta;

/// Characters that end a double-click word besides whitespace — Ghostty's
/// `selection-word-chars` default.
pub const WORD_BOUNDARY_DEFAULT: &str = "'\"│`|:;,()[]{}<>$";

/// Granularity of a pointer-driven terminal text selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SelectionMode {
    /// Stream (or rectangular column block) between cell boundaries nearest anchor and head.
    #[default]
    Cell,
    /// Whole runs of word or boundary cells, following soft wraps.
    Word,
    /// Whole logical lines (soft-wrapped rows joined), outer blanks excluded.
    Line,
}

/// Resolved, non-empty selection bounds in visible screen-cell coordinates (`end_col` exclusive).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SelectionBounds {
    pub start_row: u16,
    pub start_col: u16,
    pub end_row: u16,
    pub end_col: u16,
    pub block: bool,
}

impl SelectionBounds {
    /// Selected column span `[lo, hi)` on `row` for a grid of `cols` columns
    /// (`0..0` when `row` has no selected cells).
    #[must_use]
    pub fn row_span(self, row: u16, cols: u16) -> Range<u16> {
        if row < self.start_row || row > self.end_row {
            return 0..0;
        }
        let lo = if self.block || row == self.start_row {
            self.start_col.min(cols)
        } else {
            0
        };
        let hi = if self.block || row == self.end_row {
            self.end_col.min(cols)
        } else {
            cols
        };
        if hi <= lo {
            0..0
        } else {
            lo..hi
        }
    }
}

const fn is_space(code: u32) -> bool {
    code == 0 || code == b' ' as u32 || code == b'\t' as u32
}

/// Whether row `r` soft-wraps onto row `r + 1` (`Screen::wrapped[r]`).
#[inline]
fn row_wraps_into_next(screen: &Screen, r: usize) -> bool {
    r + 1 < usize::from(screen.rows) && screen.wrapped.get(r).copied().unwrap_or(false)
}

/// Base codepoint of cell `(y, x)`: `0` for empty / wide-tail cells, the scalar value, or the
/// first scalar of a [`CLUSTER_BASE`] cluster.
#[inline]
fn cell_code(screen: &Screen, y: usize, x: usize) -> u32 {
    let cols = usize::from(screen.cols);
    let rows = usize::from(screen.rows);
    if y >= rows || x >= cols {
        return 0;
    }
    let cell = &screen.cells[y * cols + x];
    if cell.content == 0 {
        0
    } else if cell.content >= CLUSTER_BASE {
        screen
            .clusters
            .get((cell.content - CLUSTER_BASE) as usize)
            .and_then(|cluster| cluster.chars().next())
            .map_or(0, |ch| ch as u32)
    } else {
        cell.content
    }
}

/// Cell width at `(y, x)`: `2` for a wide head, `0` for its trailing cell, else `1`.
#[inline]
fn cell_width(screen: &Screen, y: usize, x: usize) -> u8 {
    let cols = usize::from(screen.cols);
    let rows = usize::from(screen.rows);
    if y >= rows || x >= cols {
        return 1;
    }
    screen.cells[y * cols + x].width
}

/// State of one terminal's text selection over a visible [`Screen`].
///
/// Resolved coordinates hold a stream from `(r0, c0)` to `(r1, c1)` (`c1` exclusive) or, when
/// `block` is true, rows `r0..=r1` and columns `c0..c1`. Updating or querying spans (`start`,
/// `extend`, `lo`, `hi`, `bounds`) performs zero heap allocations.
#[derive(Clone, Debug)]
pub struct TerminalSelection {
    boundary: HashSet<u32>,
    pub active: bool,
    pub mode: SelectionMode,
    pub block: bool,
    anchor_x: f64,
    anchor_y: f64,
    pub r0: usize,
    pub c0: usize,
    pub r1: usize,
    pub c1: usize,
}

impl Default for TerminalSelection {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalSelection {
    /// Construct an empty selection using [`WORD_BOUNDARY_DEFAULT`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_word_chars(WORD_BOUNDARY_DEFAULT)
    }

    /// Construct an empty selection with custom word-boundary `chars`.
    #[must_use]
    pub fn with_word_chars(chars: &str) -> Self {
        let mut selection = Self {
            boundary: HashSet::new(),
            active: false,
            mode: SelectionMode::Cell,
            block: false,
            anchor_x: 0.0,
            anchor_y: 0.0,
            r0: 0,
            c0: 0,
            r1: 0,
            c1: 0,
        };
        selection.set_word_chars(chars);
        selection
    }

    /// Replace the characters that end a word besides whitespace.
    pub fn set_word_chars(&mut self, chars: &str) {
        self.boundary.clear();
        for ch in chars.chars() {
            self.boundary.insert(ch as u32);
        }
    }

    /// Clear any active selection. Returns `true` when a non-empty selection was cleared.
    pub fn clear(&mut self) -> bool {
        let had = !self.is_empty();
        self.active = false;
        self.mode = SelectionMode::Cell;
        self.block = false;
        self.anchor_x = 0.0;
        self.anchor_y = 0.0;
        self.r0 = 0;
        self.c0 = 0;
        self.r1 = 0;
        self.c1 = 0;
        had
    }

    /// True when no cells are currently selected.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        if !self.active {
            return true;
        }
        if self.block {
            return self.r0 > self.r1 || self.c0 >= self.c1;
        }
        self.r0 > self.r1 || (self.r0 == self.r1 && self.c0 >= self.c1)
    }

    /// Export non-empty selection bounds in visible screen coordinates (`None` when empty).
    #[must_use]
    pub fn bounds(&self) -> Option<SelectionBounds> {
        if self.is_empty() {
            return None;
        }
        Some(SelectionBounds {
            start_row: self.r0.min(usize::from(u16::MAX)) as u16,
            start_col: self.c0.min(usize::from(u16::MAX)) as u16,
            end_row: self.r1.min(usize::from(u16::MAX)) as u16,
            end_col: self.c1.min(usize::from(u16::MAX)) as u16,
            block: self.block,
        })
    }

    /// Start a selection at fractional cell coordinates `(x, y)` from the top-left of `screen`.
    /// In [`SelectionMode::Word`] and [`SelectionMode::Line`], the word or logical line under
    /// `(x, y)` is selected immediately.
    pub fn start(&mut self, screen: &Screen, x: f64, y: f64, mode: SelectionMode, block: bool) {
        self.active = true;
        self.mode = mode;
        self.block = block && mode == SelectionMode::Cell;
        self.anchor_x = x;
        self.anchor_y = y;
        self.extend(screen, x, y);
    }

    /// Move the selection's head to fractional cell coordinates `(x, y)` while keeping its anchor
    /// fixed. Returns `true` when the selected cell range changed.
    pub fn extend(&mut self, screen: &Screen, x: f64, y: f64) -> bool {
        if !self.active {
            return false;
        }
        let (prev_r0, prev_c0, prev_r1, prev_c1) = (self.r0, self.c0, self.r1, self.c1);
        if screen.rows == 0 || screen.cols == 0 {
            self.r0 = 0;
            self.c0 = 0;
            self.r1 = 0;
            self.c1 = 0;
        } else if self.mode == SelectionMode::Cell {
            self.resolve_cells(screen, x, y);
        } else {
            self.resolve_units(screen, x, y);
        }
        prev_r0 != self.r0 || prev_c0 != self.c0 || prev_r1 != self.r1 || prev_c1 != self.c1
    }

    /// Select the exact cell range `(col0, row0)` to `(col1, row1)` (`col1` exclusive) as a stream
    /// or rectangular `block`, clamping out-of-range coordinates to `screen`.
    pub fn set(
        &mut self,
        screen: &Screen,
        col0: isize,
        row0: isize,
        col1: isize,
        row1: isize,
        block: bool,
    ) {
        self.active = true;
        self.mode = SelectionMode::Cell;
        self.block = block;
        let rows = usize::from(screen.rows);
        let cols = usize::from(screen.cols);
        if rows == 0 || cols == 0 {
            self.r0 = 0;
            self.c0 = 0;
            self.r1 = 0;
            self.c1 = 0;
            return;
        }
        let clamp_r = |r: isize| r.clamp(0, (rows - 1) as isize) as usize;
        let clamp_c = |c: isize| c.clamp(0, cols as isize) as usize;
        let (ar, ac) = (clamp_r(row0), clamp_c(col0));
        let (br, bc) = (clamp_r(row1), clamp_c(col1));
        if block {
            self.r0 = ar.min(br);
            self.r1 = ar.max(br);
            self.c0 = ac.min(bc);
            self.c1 = ac.max(bc);
            self.anchor_x = self.c0 as f64;
            self.anchor_y = self.r0 as f64;
            return;
        }
        if ar < br || (ar == br && ac <= bc) {
            self.r0 = ar;
            self.c0 = ac;
            self.r1 = br;
            self.c1 = bc;
        } else {
            self.r0 = br;
            self.c0 = bc;
            self.r1 = ar;
            self.c1 = ac;
        }
        self.widen(screen);
        self.anchor_x = self.c0 as f64;
        self.anchor_y = self.r0 as f64;
    }

    /// Select all visible cells on `screen`.
    pub fn select_all(&mut self, screen: &Screen) {
        if screen.rows == 0 || screen.cols == 0 {
            self.clear();
            return;
        }
        self.set(
            screen,
            0,
            0,
            screen.cols as isize,
            (screen.rows - 1) as isize,
            false,
        );
    }

    /// Shift the active selection upward by `delta_up` rows (e.g. when the screen scrolls up).
    /// Clears and returns `false` if any selected row leaves the top (`row 0`).
    pub fn shift_up(&mut self, delta_up: usize) -> bool {
        if !self.active || delta_up == 0 {
            return self.active;
        }
        if self.r0 < delta_up {
            self.clear();
            return false;
        }
        self.r0 -= delta_up;
        self.r1 -= delta_up;
        self.anchor_y = (self.anchor_y - delta_up as f64).max(0.0);
        true
    }

    /// Shift the active selection when the terminal's scrollback viewport offset moves from
    /// `prev_offset` to `next_offset` (`0` = live bottom, larger = further up into history).
    ///
    /// Returns `true` when an active selection moved or cleared so the caller knows to repaint.
    pub fn shift_for_scrollback(&mut self, prev_offset: u64, next_offset: u64, rows: u16) -> bool {
        if !self.active || prev_offset == next_offset {
            return false;
        }
        let had_cells = !self.is_empty();
        let rows_usize = usize::from(rows);
        if rows_usize == 0 {
            self.clear();
            return had_cells;
        }
        if next_offset > prev_offset {
            // Scrolled UP into history -> visible lines shifted DOWN by +delta.
            let delta = usize::try_from(next_offset - prev_offset).unwrap_or(usize::MAX);
            match (self.r0.checked_add(delta), self.r1.checked_add(delta)) {
                (Some(nr0), Some(nr1)) if nr1 < rows_usize => {
                    self.r0 = nr0;
                    self.r1 = nr1;
                    self.anchor_y += delta as f64;
                    had_cells
                }
                _ => {
                    self.clear();
                    had_cells
                }
            }
        } else {
            // Scrolled DOWN toward live -> visible lines shifted UP by -delta.
            let delta = usize::try_from(prev_offset - next_offset).unwrap_or(usize::MAX);
            if !self.shift_up(delta) {
                return had_cells;
            }
            if self.r1 >= rows_usize {
                self.clear();
            }
            had_cells
        }
    }

    fn overlaps_rewritten(&self, cols: u16, rewritten_cols: &[(u16, u16)]) -> bool {
        if self.is_empty() {
            return false;
        }
        let cols_usize = usize::from(cols);
        for y in self.r0..=self.r1 {
            let sel_lo = self.lo(y);
            let sel_hi = self.hi(y, cols_usize);
            if sel_hi <= sel_lo {
                continue;
            }
            if let Some(&(lo, hi)) = rewritten_cols.get(y) {
                if lo < hi && usize::from(lo) < sel_hi && usize::from(hi) > sel_lo {
                    return true;
                }
            }
        }
        false
    }

    /// Maintain selection lifetime and coordinates across a screen update described by `delta`:
    /// 1. Clears on terminal resize (`delta.resized`).
    /// 2. On a whole-screen upward scroll (`delta.scrolled_top > 0 && !delta.within_margins`),
    ///    shifts the selection up with its text, clearing if any selected row leaves row `0`.
    /// 3. Clears if any selected cell was rewritten in place (`delta.rewritten_cols`).
    ///
    /// Returns `true` when an active non-empty selection moved or cleared.
    pub fn sync_after_fill(&mut self, screen: &Screen, delta: &ScreenFillDelta) -> bool {
        if !self.active {
            return false;
        }
        let had_cells = !self.is_empty();
        if delta.resized {
            self.clear();
            return had_cells;
        }
        let mut moved = false;
        if delta.scrolled_top > 0 && !delta.within_margins {
            let step = usize::try_from(delta.scrolled_top).unwrap_or(usize::MAX);
            if !self.shift_up(step) {
                return had_cells;
            }
            moved = had_cells;
        }
        if screen.rows == 0 || self.r1 >= usize::from(screen.rows) {
            self.clear();
            return had_cells;
        }
        if self.overlaps_rewritten(screen.cols, &delta.rewritten_cols) {
            self.clear();
            return had_cells;
        }
        moved
    }

    /// First selected column on row `y` (paired with [`Self::hi`]: selected columns are `[lo, hi)`).
    #[must_use]
    pub fn lo(&self, y: usize) -> usize {
        if self.is_empty() || y < self.r0 || y > self.r1 {
            return 0;
        }
        if self.block || y == self.r0 {
            self.c0
        } else {
            0
        }
    }

    /// Exclusive end column of the selection on row `y` for a row of width `cols`.
    #[must_use]
    pub fn hi(&self, y: usize, cols: usize) -> usize {
        if self.is_empty() || y < self.r0 || y > self.r1 {
            return 0;
        }
        if self.block || y == self.r1 {
            self.c1
        } else {
            cols
        }
    }

    /// Extract the selected UTF-8 text from `screen` (empty when [`Self::is_empty`]), reusing
    /// `screen_text`'s wide-char, spacer-head, cluster, soft-wrap, and trailing-blank rules.
    #[must_use]
    pub fn text(&self, screen: &Screen) -> String {
        let Some(b) = self.bounds() else {
            return String::new();
        };
        if b.block {
            screen_text::block_text(screen, b.start_col, b.start_row, b.end_col, b.end_row)
        } else {
            screen_text::text(screen, b.start_col, b.start_row, b.end_col, b.end_row)
        }
    }

    fn resolve_cells(&mut self, screen: &Screen, x: f64, y: f64) {
        let rows = usize::from(screen.rows);
        let cols = usize::from(screen.cols);
        let snap_point = |px: f64, py: f64| -> (usize, usize) {
            if py >= rows as f64 {
                (rows - 1, cols)
            } else {
                let row = if py > 0.0 {
                    (py.floor() as usize).min(rows - 1)
                } else {
                    0
                };
                let col = if px > 0.0 {
                    (px.round() as usize).min(cols)
                } else {
                    0
                };
                (row, col)
            }
        };
        let (ar, ac) = snap_point(self.anchor_x, self.anchor_y);
        let (hr, hc) = snap_point(x, y);

        if self.block {
            self.r0 = ar.min(hr);
            self.r1 = ar.max(hr);
            self.c0 = ac.min(hc);
            self.c1 = ac.max(hc);
            return;
        }
        if ar < hr || (ar == hr && ac <= hc) {
            self.r0 = ar;
            self.c0 = ac;
            self.r1 = hr;
            self.c1 = hc;
        } else {
            self.r0 = hr;
            self.c0 = hc;
            self.r1 = ar;
            self.c1 = ac;
        }
        self.widen(screen);
    }

    /// Expand stream endpoints so neither cuts through the middle of a wide character.
    fn widen(&mut self, screen: &Screen) {
        let cols = usize::from(screen.cols);
        if self.c0 > 0 && self.c0 < cols && cell_width(screen, self.r0, self.c0) == 0 {
            self.c0 -= 1;
        }
        if self.c1 > 0 && self.c1 < cols && cell_width(screen, self.r1, self.c1 - 1) == 2 {
            self.c1 += 1;
        }
    }

    fn resolve_units(&mut self, screen: &Screen, x: f64, y: f64) {
        let rows = usize::from(screen.rows);
        let cols = usize::from(screen.cols);
        let clamp_coord = |val: f64, max_idx: usize| -> usize {
            if val > 0.0 {
                (val.floor() as usize).min(max_idx)
            } else {
                0
            }
        };
        let ay = clamp_coord(self.anchor_y, rows - 1);
        let ax = clamp_coord(self.anchor_x, cols - 1);
        let hy = clamp_coord(y, rows - 1);
        let hx = clamp_coord(x, cols - 1);
        let is_line = self.mode == SelectionMode::Line;

        if is_line {
            self.select_line(screen, ay);
        } else {
            self.select_word(screen, ax, ay);
        }
        if hy == ay && (is_line || hx == ax) {
            return;
        }
        let (anchor_r0, anchor_c0, anchor_r1, anchor_c1) = (self.r0, self.c0, self.r1, self.c1);
        if is_line {
            self.select_line(screen, hy);
        } else {
            self.select_word(screen, hx, hy);
        }
        self.union_range(anchor_r0, anchor_c0, anchor_r1, anchor_c1);
    }

    fn union_range(&mut self, r0: usize, c0: usize, r1: usize, c1: usize) {
        if r0 < self.r0 || (r0 == self.r0 && c0 < self.c0) {
            self.r0 = r0;
            self.c0 = c0;
        }
        if r1 > self.r1 || (r1 == self.r1 && c1 > self.c1) {
            self.r1 = r1;
            self.c1 = c1;
        }
    }

    #[inline]
    fn is_boundary(&self, code: u32) -> bool {
        is_space(code) || self.boundary.contains(&code)
    }

    fn select_word(&mut self, screen: &Screen, mut x: usize, mut y: usize) {
        let cols = usize::from(screen.cols);
        let rows = usize::from(screen.rows);
        if screen_text::is_spacer_head(screen, y, x) {
            y += 1;
            x = 0;
        } else if x > 0 && cell_width(screen, y, x) == 0 {
            x -= 1;
        }
        let kind = self.is_boundary(cell_code(screen, y, x));
        let mut sy = y;
        let mut sx = x;
        loop {
            let (py, mut px) = if sx == 0 {
                if sy == 0 || !row_wraps_into_next(screen, sy - 1) {
                    break;
                }
                (sy - 1, cols - 1)
            } else {
                (sy, sx - 1)
            };
            if screen_text::is_spacer_head(screen, py, px) {
                if px == 0 {
                    break;
                }
                px -= 1;
            }
            if px > 0 && cell_width(screen, py, px) == 0 {
                px -= 1;
            }
            if self.is_boundary(cell_code(screen, py, px)) != kind {
                break;
            }
            sy = py;
            sx = px;
        }

        let mut ey = y;
        let mut ex = x + usize::from(cell_width(screen, y, x).max(1));
        loop {
            let (mut ny, mut nx) = if ex >= cols {
                if ey + 1 >= rows || !row_wraps_into_next(screen, ey) {
                    break;
                }
                (ey + 1, 0)
            } else {
                (ey, ex)
            };
            if screen_text::is_spacer_head(screen, ny, nx) {
                ny += 1;
                nx = 0;
            }
            if self.is_boundary(cell_code(screen, ny, nx)) != kind {
                break;
            }
            ey = ny;
            ex = nx + usize::from(cell_width(screen, ny, nx).max(1));
        }

        self.r0 = sy;
        self.c0 = sx;
        self.r1 = ey;
        self.c1 = ex.min(cols);
    }

    fn select_line(&mut self, screen: &Screen, y: usize) {
        let cols = usize::from(screen.cols);
        let rows = usize::from(screen.rows);
        let mut first = y;
        let mut last = y;
        while first > 0 && row_wraps_into_next(screen, first - 1) {
            first -= 1;
        }
        while last + 1 < rows && row_wraps_into_next(screen, last) {
            last += 1;
        }

        let mut start: Option<(usize, usize)> = None;
        'find_start: for r in first..=last {
            for c in 0..cols {
                if !is_space(cell_code(screen, r, c)) && cell_width(screen, r, c) != 0 {
                    start = Some((r, c));
                    break 'find_start;
                }
            }
        }
        let Some((sy, sx)) = start else {
            self.r0 = first;
            self.c0 = 0;
            self.r1 = first;
            self.c1 = 0;
            return;
        };

        let mut ey = sy;
        let mut ex = sx + 1;
        'find_end: for r in (sy..=last).rev() {
            for c in (0..cols).rev() {
                let width = cell_width(screen, r, c);
                if width == 0 || is_space(cell_code(screen, r, c)) {
                    continue;
                }
                ey = r;
                ex = cols.min(c + usize::from(width.max(1)));
                break 'find_end;
            }
        }
        self.r0 = sy;
        self.c0 = sx;
        self.r1 = ey;
        self.c1 = ex;
    }
}

#[cfg(test)]
mod tests {
    use glyph_vt::{Theme, Vt};

    use super::*;

    fn fill_from_vt(cols: u16, rows: u16, bytes: &[u8]) -> (Vt, Screen) {
        let mut vt = Vt::new(cols, rows, &Theme::default());
        vt.feed(bytes);
        let mut screen = Screen::new(cols, rows);
        vt.fill(&mut screen);
        (vt, screen)
    }

    #[test]
    fn cell_word_line_and_block_selection_with_soft_wrap_and_wide_chars() {
        let (_vt, screen) = fill_from_vt(10, 4, "hello_world_wrap\r\nfoo(bar)\r\na中b".as_bytes());
        let mut sel = TerminalSelection::new();

        // Double-click word follows soft-wrap across row 0 -> row 1.
        sel.start(&screen, 2.3, 0.5, SelectionMode::Word, false);
        assert_eq!(sel.text(&screen), "hello_world_wrap");
        assert_eq!(
            sel.bounds(),
            Some(SelectionBounds {
                start_row: 0,
                start_col: 0,
                end_row: 1,
                end_col: 6,
                block: false,
            })
        );

        // Double-click inside `foo(bar)` respects Ghostty `(` / `)` boundaries.
        sel.start(&screen, 5.2, 2.5, SelectionMode::Word, false);
        assert_eq!(sel.text(&screen), "bar");

        // Triple-click selects whole logical line joining row 0 + row 1.
        sel.start(&screen, 1.0, 1.2, SelectionMode::Line, false);
        assert_eq!(sel.text(&screen), "hello_world_wrap");

        // Stream selection cutting through wide char '中' (cols 1..3 on row 3) widens over it.
        sel.set(&screen, 2, 3, 4, 3, false);
        assert_eq!(sel.text(&screen), "中b");

        // Rectangular block selection across rows 0..=2, cols 0..3.
        sel.set(&screen, 0, 0, 3, 2, true);
        assert_eq!(sel.text(&screen), "hel\nd_w\nfoo");
    }

    #[test]
    fn sync_after_fill_shifts_with_scroll_and_clears_on_overwrite_or_resize() {
        let mut vt = Vt::new(20, 5, &Theme::default());
        let mut screen = Screen::new(20, 5);
        let mut sel = TerminalSelection::new();

        let delta_of = |vt: &Vt| {
            let d = vt.last_fill_delta();
            ScreenFillDelta {
                resized: d.resized,
                scrolled_top: d.scrolled_top,
                within_margins: d.within_margins(),
                rewritten_cols: d.rewritten_cols().to_vec(),
                vt_errors: 0,
                scrollback_repaint: false,
            }
        };

        vt.feed(b"line 0\r\nline 1\r\nline 2\r\nalpha target omega\r\nline 4");
        vt.fill(&mut screen);
        sel.start(&screen, 8.5, 3.5, SelectionMode::Word, false);
        assert_eq!(sel.text(&screen), "target");

        // Whole-screen scroll up by 2 shifts row 3 -> row 1.
        vt.feed(b"\r\nline 5\r\nline 6");
        vt.fill(&mut screen);
        assert!(sel.sync_after_fill(&screen, &delta_of(&vt)));
        assert_eq!(sel.r0, 1);
        assert_eq!(sel.text(&screen), "target");

        // Editing outside selected cols on same row preserves selection.
        vt.feed(b"\x1b[2;1HALPHA");
        vt.fill(&mut screen);
        assert!(!sel.sync_after_fill(&screen, &delta_of(&vt)));
        assert_eq!(sel.text(&screen), "target");

        // Overwriting inside selected cols clears selection.
        vt.feed(b"\x1b[2;9HR");
        vt.fill(&mut screen);
        assert!(sel.sync_after_fill(&screen, &delta_of(&vt)));
        assert!(sel.is_empty());
    }

    #[test]
    fn shift_for_scrollback_moves_selection_and_clears_when_offscreen() {
        let (_vt, screen) = fill_from_vt(16, 5, b"r0\r\nr1\r\nr2\r\nr3\r\nr4");
        let mut sel = TerminalSelection::new();
        sel.set(&screen, 0, 1, 2, 1, false);
        assert_eq!(sel.r0, 1);

        // Scroll up 2 lines into history -> visible content shifts down by 2 (row 1 -> row 3).
        assert!(sel.shift_for_scrollback(0, 2, 5));
        assert_eq!((sel.r0, sel.r1), (3, 3));

        // Scroll down 1 line -> visible content shifts up by 1 (row 3 -> row 2).
        assert!(sel.shift_for_scrollback(2, 1, 5));
        assert_eq!((sel.r0, sel.r1), (2, 2));

        // Scrolling 3 more lines up pushes row 2 -> row 5 (off bottom) -> clears.
        assert!(sel.shift_for_scrollback(1, 4, 5));
        assert!(sel.is_empty());
    }

    #[test]
    fn word_selection_crosses_wide_char_soft_wrap_spacer_head() {
        // Width 5: "abcd" occupies cols 0..4, wide '中' wraps to row 1 col 0 leaving a Ghostty
        // wrap spacer head at (0, 4) with wrapped[0] == true.
        let (_vt, screen) = fill_from_vt(5, 3, "abcd中ef ".as_bytes());
        assert!(screen_text::is_spacer_head(&screen, 0, 4));
        let mut sel = TerminalSelection::new();
        // Double-click on 'a' (before spacer) selects the entire word across the soft wrap.
        sel.start(&screen, 0.5, 0.5, SelectionMode::Word, false);
        assert_eq!(sel.text(&screen), "abcd中ef");
        // Double-click on '中' (after spacer) selects the exact same full word.
        sel.start(&screen, 0.5, 1.5, SelectionMode::Word, false);
        assert_eq!(sel.text(&screen), "abcd中ef");
        // Double-click directly on the spacer head cell (0, 4) also selects the full word.
        sel.start(&screen, 4.5, 0.5, SelectionMode::Word, false);
        assert_eq!(sel.text(&screen), "abcd中ef");
    }
}
