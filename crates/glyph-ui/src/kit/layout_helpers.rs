//! Overlap-free horizontal and multi-row layout cursors (`RowCursor`, `WrapRow`).

use crate::layout::clean_non_neg;

/// Single-line horizontal allocator inside a container `rect` tracking `[left_x .. right_x]`.
///
/// Guarantees sibling widgets allocated from the left and right ends never overlap.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RowCursor {
    y: f32,
    height: f32,
    left_x: f32,
    right_x: f32,
}

impl RowCursor {
    /// Start a row cursor inset horizontally by `pad_x` on both sides of `rect`.
    #[must_use]
    pub fn new(rect: [f32; 4], pad_x: f32) -> Self {
        let pad = clean_non_neg(pad_x);
        let x0 = if rect[0].is_finite() { rect[0] } else { 0.0 };
        let y0 = if rect[1].is_finite() { rect[1] } else { 0.0 };
        let w = clean_non_neg(rect[2]);
        let h = clean_non_neg(rect[3]);
        let left_x = x0 + pad;
        let right_x = (x0 + w - pad).max(left_x);
        Self {
            y: y0,
            height: h,
            left_x,
            right_x,
        }
    }

    /// Current left allocation edge.
    #[inline]
    #[must_use]
    pub const fn left_x(&self) -> f32 {
        self.left_x
    }

    /// Current right allocation edge.
    #[inline]
    #[must_use]
    pub const fn right_x(&self) -> f32 {
        self.right_x
    }

    /// Remaining horizontal space between [`Self::left_x`] and [`Self::right_x`].
    #[inline]
    #[must_use]
    pub fn remaining_width(&self) -> f32 {
        (self.right_x - self.left_x).max(0.0)
    }

    /// Full height of the enclosing row.
    #[inline]
    #[must_use]
    pub const fn height(&self) -> f32 {
        self.height
    }

    /// Allocate a vertically centered `[x, y, width, height]` box from the right edge, advancing
    /// `right_x` leftward by `width + gap`. Returns `None` if it would cross `left_x`.
    pub fn take_right(&mut self, width: f32, height: f32, gap: f32) -> Option<[f32; 4]> {
        let w = clean_non_neg(width);
        let h = clean_non_neg(height).min(self.height);
        if w <= 0.0 || h <= 0.0 || self.right_x - w < self.left_x - 1e-3 {
            return None;
        }
        let x = (self.right_x - w).max(self.left_x);
        let cy = self.y + (self.height - h) * 0.5;
        self.right_x = (x - clean_non_neg(gap)).max(self.left_x);
        Some([x, cy, w, h])
    }

    /// Allocate a vertically centered `[x, y, width, height]` box from the left edge, advancing
    /// `left_x` rightward by `width + gap`. Returns `None` if it would cross `right_x`.
    pub fn take_left(&mut self, width: f32, height: f32, gap: f32) -> Option<[f32; 4]> {
        let w = clean_non_neg(width);
        let h = clean_non_neg(height).min(self.height);
        if w <= 0.0 || h <= 0.0 || self.left_x + w > self.right_x + 1e-3 {
            return None;
        }
        let x = self.left_x;
        let cy = self.y + (self.height - h) * 0.5;
        self.left_x = (x + w + clean_non_neg(gap)).min(self.right_x);
        Some([x, cy, w, h])
    }

    /// Claim all remaining horizontal space `[left_x .. right_x]`, vertically centered at `height`.
    pub fn take_remaining(&mut self, height: f32) -> Option<[f32; 4]> {
        let w = self.remaining_width();
        let h = clean_non_neg(height).min(self.height);
        if w <= 0.5 || h <= 0.0 {
            return None;
        }
        let x = self.left_x;
        let cy = self.y + (self.height - h) * 0.5;
        self.left_x = self.right_x;
        Some([x, cy, w, h])
    }
}

/// Multi-row left-to-right wrapping flow sharing one exact wrap rule between measurement
/// ([`WrapRow::measure_height`]) and painting ([`WrapRow::next`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WrapRow {
    origin_x: f32,
    max_x: f32,
    max_y: f32,
    cursor_x: f32,
    cursor_y: f32,
    row_h: f32,
    gap_x: f32,
    gap_y: f32,
    row_index: usize,
    max_rows: Option<usize>,
    used_rows: usize,
}

impl WrapRow {
    /// Start a wrapping flow inside `rect` with fixed row height `row_h` and inter-item gaps.
    #[must_use]
    pub fn new(rect: [f32; 4], row_h: f32, gap_x: f32, gap_y: f32) -> Self {
        let x0 = if rect[0].is_finite() { rect[0] } else { 0.0 };
        let y0 = if rect[1].is_finite() { rect[1] } else { 0.0 };
        let w = clean_non_neg(rect[2]);
        let h = clean_non_neg(rect[3]);
        Self {
            origin_x: x0,
            max_x: x0 + w,
            max_y: y0 + h,
            cursor_x: x0,
            cursor_y: y0,
            row_h: clean_non_neg(row_h),
            gap_x: clean_non_neg(gap_x),
            gap_y: clean_non_neg(gap_y),
            row_index: 0,
            max_rows: None,
            used_rows: 0,
        }
    }

    /// Cap the maximum number of rows emitted by [`Self::next`].
    #[must_use]
    pub const fn with_max_rows(mut self, max_rows: Option<usize>) -> Self {
        self.max_rows = max_rows;
        self
    }

    /// Number of rows that have placed at least one item so far.
    #[inline]
    #[must_use]
    pub const fn used_rows(&self) -> usize {
        self.used_rows
    }

    /// Total height spanned by placed items so far.
    #[must_use]
    pub fn used_height(&self) -> f32 {
        if self.used_rows == 0 {
            0.0
        } else {
            self.used_rows as f32 * self.row_h
                + self.used_rows.saturating_sub(1) as f32 * self.gap_y
        }
    }

    /// Place the next item of width `item_w`, wrapping to a new row when it would exceed `max_x`.
    /// Returns `None` if `row_h <= 0`, `item_w <= 0`, `max_rows` is exhausted, or the item would
    /// spill below `max_y`.
    pub fn next(&mut self, item_w: f32) -> Option<[f32; 4]> {
        let avail_row_w = (self.max_x - self.origin_x).max(0.0);
        if self.row_h <= 0.0 || avail_row_w <= 0.0 {
            return None;
        }
        let w = clean_non_neg(item_w).min(avail_row_w);
        if w <= 0.0 {
            return None;
        }

        let at_line_start = self.cursor_x <= self.origin_x + 0.01;
        if !at_line_start && self.cursor_x + w > self.max_x + 0.01 {
            self.cursor_x = self.origin_x;
            self.cursor_y += self.row_h + self.gap_y;
            self.row_index += 1;
        }

        if let Some(cap) = self.max_rows {
            if self.row_index >= cap {
                return None;
            }
        }
        if self.cursor_y + self.row_h > self.max_y + 0.01 {
            return None;
        }

        let rect = [self.cursor_x, self.cursor_y, w, self.row_h];
        self.cursor_x += w + self.gap_x;
        self.used_rows = self.used_rows.max(self.row_index + 1);
        Some(rect)
    }

    /// Pre-measure `(rows, total_height)` for a sequence of item widths using the exact same wrap
    /// rule as [`Self::next`].
    #[must_use]
    pub fn measure_height(
        max_w: f32,
        row_h: f32,
        gap_x: f32,
        gap_y: f32,
        max_rows: Option<usize>,
        widths: impl IntoIterator<Item = f32>,
    ) -> (usize, f32) {
        let max_w = clean_non_neg(max_w);
        let row_h = clean_non_neg(row_h);
        let gap_x = clean_non_neg(gap_x);
        let gap_y = clean_non_neg(gap_y);
        if max_w <= 0.0 || row_h <= 0.0 {
            return (0, 0.0);
        }
        let mut cursor_x = 0.0_f32;
        let mut row_index = 0_usize;
        let mut used_rows = 0_usize;

        for raw_w in widths {
            let w = clean_non_neg(raw_w).min(max_w);
            if w <= 0.0 {
                continue;
            }
            let at_line_start = cursor_x <= 0.01;
            if !at_line_start && cursor_x + w > max_w + 0.01 {
                cursor_x = 0.0;
                row_index += 1;
            }
            if let Some(cap) = max_rows {
                if row_index >= cap {
                    break;
                }
            }
            cursor_x += w + gap_x;
            used_rows = used_rows.max(row_index + 1);
        }

        let total_h = if used_rows == 0 {
            0.0
        } else {
            used_rows as f32 * row_h + used_rows.saturating_sub(1) as f32 * gap_y
        };
        (used_rows, total_h)
    }
}
