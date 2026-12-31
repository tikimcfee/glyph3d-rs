//! Non-scrolling priority-dropping `DataTable` column solver and row frame helpers.

use crate::draw::text_y_centered;
use crate::kit::canvas::Canvas;
use crate::kit::z;
use crate::layout::clean_non_neg;
use crate::theme::Color;

/// Default horizontal gap between adjacent table columns in logical pixels.
pub const DEFAULT_TABLE_COL_GAP_PX: f32 = 8.0;

/// Width sizing strategy for a [`ColumnSpec`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ColWidth {
    /// Fixed column width in logical pixels.
    Fixed(f32),
    /// Flexible column taking proportional share of remaining space (`>= min`).
    Flex { weight: f32, min: f32 },
}

/// Horizontal text alignment inside a table column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColAlign {
    #[default]
    Left,
    Right,
    Center,
}

/// Declarative column definition passed to [`SolvedColumns::solve`].
///
/// Lower [`Self::priority`] numbers are kept longer on narrow viewports (`0` = essential primary
/// column; higher numbers are progressively dropped first when horizontal space runs short).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColumnSpec<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub width: ColWidth,
    pub align: ColAlign,
    pub priority: u8,
    pub min_width: f32,
}

/// Resolved concrete column geometry emitted by [`SolvedColumns::solve`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SolvedColumn<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub x: f32,
    pub width: f32,
    pub align: ColAlign,
    pub spec_index: usize,
}

/// Solved table column layout ready for [`Canvas::table_header`] and per-row cell rendering.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SolvedColumns<'a> {
    pub columns: Vec<SolvedColumn<'a>>,
}

impl<'a> SolvedColumns<'a> {
    /// Solve visible columns across `[x .. x + width]` using [`DEFAULT_TABLE_COL_GAP_PX`],
    /// progressively dropping highest-`priority` (least important) columns when narrow.
    #[must_use]
    pub fn solve(x: f32, width: f32, specs: &[ColumnSpec<'a>]) -> Self {
        Self::solve_with_gap(x, width, DEFAULT_TABLE_COL_GAP_PX, specs)
    }

    /// Solve visible columns across `[x .. x + width]` with an explicit column `gap`.
    #[must_use]
    pub fn solve_with_gap(x: f32, width: f32, gap: f32, specs: &[ColumnSpec<'a>]) -> Self {
        let origin_x = if x.is_finite() { x } else { 0.0 };
        let avail_w = clean_non_neg(width);
        let gap = clean_non_neg(gap);
        if specs.is_empty() || avail_w <= 1.0 {
            return Self::default();
        }

        let min_for = |s: &ColumnSpec<'_>| -> f32 {
            let base_min = clean_non_neg(s.min_width);
            match s.width {
                ColWidth::Fixed(w) => clean_non_neg(w).max(base_min),
                ColWidth::Flex { min, .. } => clean_non_neg(min).max(base_min),
            }
        };

        let mut active: Vec<usize> = (0..specs.len()).collect();

        // Progressively drop lowest-importance (largest `priority`, rightmost tie-break) columns
        // while the sum of minimums + gaps exceeds `avail_w`, always keeping at least one column.
        while active.len() > 1 {
            let min_sum: f32 = active.iter().map(|&i| min_for(&specs[i])).sum();
            let gap_sum = gap * (active.len() - 1) as f32;
            if min_sum + gap_sum <= avail_w + 0.01 {
                break;
            }
            let drop_pos = active
                .iter()
                .enumerate()
                .max_by_key(|&(pos, &idx)| (specs[idx].priority, pos))
                .map_or(active.len() - 1, |(pos, _)| pos);
            active.remove(drop_pos);
        }

        let total_gaps = gap * active.len().saturating_sub(1) as f32;
        let usable_w = (avail_w - total_gaps).max(0.0);

        let mut widths = vec![0.0_f32; active.len()];
        let mut fixed_sum = 0.0_f32;
        let mut flex_weight_sum = 0.0_f32;
        let mut flex_min_sum = 0.0_f32;

        for (pos, &idx) in active.iter().enumerate() {
            let spec = &specs[idx];
            match spec.width {
                ColWidth::Fixed(w) => {
                    let fw = clean_non_neg(w).max(clean_non_neg(spec.min_width));
                    widths[pos] = fw;
                    fixed_sum += fw;
                }
                ColWidth::Flex { weight, min } => {
                    let mw = clean_non_neg(min).max(clean_non_neg(spec.min_width));
                    widths[pos] = mw;
                    flex_min_sum += mw;
                    flex_weight_sum += if weight.is_finite() && weight > 0.0 {
                        weight
                    } else {
                        1.0
                    };
                }
            }
        }

        let extra = (usable_w - fixed_sum - flex_min_sum).max(0.0);
        if extra > 0.0 && flex_weight_sum > 0.0 {
            for (pos, &idx) in active.iter().enumerate() {
                if let ColWidth::Flex { weight, .. } = specs[idx].width {
                    let w = if weight.is_finite() && weight > 0.0 {
                        weight
                    } else {
                        1.0
                    };
                    widths[pos] += extra * (w / flex_weight_sum);
                }
            }
        } else if fixed_sum + flex_min_sum > usable_w && fixed_sum + flex_min_sum > 0.0 {
            // Single surviving column narrower than its min_width: clamp proportionally to fit.
            let scale = usable_w / (fixed_sum + flex_min_sum);
            for w in &mut widths {
                *w *= scale;
            }
        }

        let mut columns = Vec::with_capacity(active.len());
        let mut cursor_x = origin_x;
        for (pos, &idx) in active.iter().enumerate() {
            let spec = &specs[idx];
            let w = widths[pos];
            columns.push(SolvedColumn {
                id: spec.id,
                label: spec.label,
                x: cursor_x,
                width: w,
                align: spec.align,
                spec_index: idx,
            });
            cursor_x += w + gap;
        }

        Self { columns }
    }

    /// Look up a solved column by [`ColumnSpec::id`].
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&SolvedColumn<'a>> {
        self.columns.iter().find(|c| c.id == id)
    }

    /// Iterate over visible solved columns left-to-right.
    pub fn iter(&self) -> std::slice::Iter<'_, SolvedColumn<'a>> {
        self.columns.iter()
    }
}

impl Canvas<'_> {
    /// Widget #9a — `DataTable` header bar: renders raised column header strip aligned per
    /// [`SolvedColumns`] (non-clipping, composes cleanly above a [`Canvas::scroll_box`]).
    pub fn table_header(&mut self, rect: [f32; 4], cols: &SolvedColumns<'_>) -> Option<[f32; 4]> {
        let r = self.boxed(
            rect,
            self.theme.bg_raised.with_alpha(1.0),
            Color([0.0; 4]),
            0.0,
            0.0,
            z::CARD_HEADER,
        )?;
        let _ = self.flat(
            [r[0], r[1] + r[3] - 1.0, r[2], 1.0],
            self.theme.border_subtle.with_alpha(0.65),
            0.0,
            z::CARD_HEADER + 0.01,
        );
        for col in &cols.columns {
            self.table_cell_text(
                col,
                r,
                col.label,
                self.theme.text_muted,
                self.tiny_px,
                z::CARD_HEADER + 0.02,
            );
        }
        Some(r)
    }

    /// Widget #9b — `DataTable` row backdrop: draws selection / hover / zebra fill plus hairline
    /// divider and optional row hit box (zero internal clips).
    pub fn table_row_frame(
        &mut self,
        rect: [f32; 4],
        hit_id: Option<&str>,
        selected: bool,
        zebra: bool,
        z: f32,
    ) -> Option<[f32; 4]> {
        let hovered = hit_id.is_some_and(|id| self.is_hovered(id));
        let fill = if selected {
            self.theme.bg_selected.with_alpha(0.52)
        } else if hovered {
            self.theme.bg_raised.with_alpha(0.75)
        } else if zebra {
            self.theme.bg_raised.with_alpha(0.32)
        } else {
            self.theme.bg_panel.with_alpha(0.0)
        };
        let r = self.flat(rect, fill, 0.0, z)?;
        if selected && r[2] >= 4.0 && r[3] >= 4.0 {
            let _ = self.flat(
                [r[0], r[1] + 2.0, 2.0, (r[3] - 4.0).max(1.0)],
                self.theme.accent,
                1.0,
                z + 0.02,
            );
        }
        let _ = self.flat(
            [r[0], r[1] + r[3] - 1.0, r[2], 1.0],
            self.theme.border_subtle.with_alpha(0.30),
            0.0,
            z + 0.01,
        );
        if let Some(id) = hit_id {
            self.hit(id, r);
        }
        Some(r)
    }

    /// Draw a single aligned text cell inside `col` and `row_rect`.
    pub fn table_cell_text(
        &mut self,
        col: &SolvedColumn<'_>,
        row_rect: [f32; 4],
        text: &str,
        color: Color,
        font_px: f32,
        z: f32,
    ) {
        if col.width <= 1.0 || text.is_empty() {
            return;
        }
        let cell_rect = [col.x, row_rect[1], col.width, row_rect[3]];
        let ty = text_y_centered(cell_rect, font_px);
        match col.align {
            ColAlign::Left => self.text([col.x, ty], text, color, font_px, col.width, z),
            ColAlign::Right => self.text_right([col.x, ty], col.width, text, color, font_px, z),
            ColAlign::Center => self.text_centered(cell_rect, text, color, font_px, 0.0, z),
        }
    }
}
