//! Drag-and-drop insertion classification, drop-hint geometry, and non-cloning drag preview
//! evaluation for [`StripLayout`].

use super::geometry::{pane_heights, PaneHeightLayout};
use super::*;

#[derive(Clone, Copy)]
struct PreviewCol {
    orig_idx: usize,
    width: ColumnWidth,
    full_width: bool,
    split_group: Option<ColumnSplitGroup>,
}

/// Apply the exact column-width effects of [`StripLayout::remove`] after removing a single-pane
/// column (`rebalance_split_group_after_removal` + `reflow_proportions_to_fill`) in place on a
/// lightweight `Copy` preview slice without cloning `StripLayout` or any `Column::panes`.
fn preview_after_remove_col(cols: &mut [PreviewCol], removed_group: Option<ColumnSplitGroup>) {
    if cols.is_empty() {
        return;
    }
    if let Some(rg) = removed_group {
        let gid = rg.group_id;
        let mut count = 0usize;
        let mut only_idx = 0usize;
        let mut any_split_born = false;
        for (i, col) in cols.iter().enumerate() {
            if let Some(g) = col.split_group.filter(|g| g.group_id == gid) {
                count += 1;
                only_idx = i;
                any_split_born |= g.split_born;
            }
        }
        if count == 1 {
            let col = &mut cols[only_idx];
            let was_full = col.full_width;
            let restore = col
                .split_group
                .and_then(|g| g.pre_split.or(g.fallback_single))
                .or(rg.pre_split)
                .or(rg.fallback_single);
            if let Some(saved) = restore {
                col.width = saved.width;
                col.full_width = saved.full_width || was_full;
            }
            col.split_group = None;
        } else if count > 1 {
            if !any_split_born {
                for col in cols.iter_mut() {
                    if col.split_group.is_some_and(|g| g.group_id == gid) {
                        let was_full = col.full_width;
                        if let Some(saved) = col.split_group.and_then(|g| g.pre_split) {
                            col.width = saved.width;
                            col.full_width = saved.full_width || was_full;
                        }
                        col.split_group = None;
                    }
                }
            } else {
                let width = ColumnWidth::Proportion(1.0 / count as f32);
                for col in cols.iter_mut() {
                    if col.split_group.is_some_and(|g| g.group_id == gid) {
                        col.width = width;
                    }
                }
            }
        }
    }

    if cols.len() == 1 {
        cols[0].width = ColumnWidth::Proportion(1.0);
        cols[0].full_width = false;
        cols[0].split_group = None;
        return;
    }
    let all_proportional = cols
        .iter()
        .all(|c| !c.full_width && matches!(c.width, ColumnWidth::Proportion(_)));
    if !all_proportional {
        return;
    }
    let sum: f32 = cols
        .iter()
        .map(|c| match c.width {
            ColumnWidth::Proportion(p) => p,
            ColumnWidth::Fixed(_) => 0.0,
        })
        .sum();
    if sum > 1e-4 && sum < 1.0 - 1e-4 {
        for col in cols.iter_mut() {
            if let ColumnWidth::Proportion(p) = col.width {
                col.width = ColumnWidth::Proportion(p / sum);
                col.split_group = None;
            }
        }
    }
}

/// Index and distance of the entry of `bounds` nearest `v` (the first on ties).
fn nearest(bounds: &[f32], v: f32) -> (usize, f32) {
    bounds
        .iter()
        .enumerate()
        .map(|(i, b)| (i, (v - b).abs()))
        .fold((0, f32::INFINITY), |a, b| if b.1 < a.1 { b } else { a })
}

/// Non-cloning drag-drop preview evaluator over a [`StripLayout`] viewport.
struct DragPreview<'a> {
    strip: &'a StripLayout,
    view: (f32, f32),
    gap: f32,
    pad: f32,
}

impl<'a> DragPreview<'a> {
    fn new(strip: &'a StripLayout, view: (f32, f32), gap: f32, pad: f32) -> Self {
        Self {
            strip,
            view,
            gap,
            pad,
        }
    }

    /// Compute `(InsertPosition, Rect2D)` as if `dragged` were already removed from `self.strip`,
    /// matching `let mut p = strip.clone(); p.remove(dragged);` bit-for-bit.
    fn evaluate(&self, dragged: Option<WindowId>, point: Vec2) -> (InsertPosition, Rect2D) {
        let dragged_pos = dragged.and_then(|id| self.strip.find(id));
        let (remove_col, skip_pane) = match dragged_pos {
            // Dragging a Z-stacked pane moves its whole logical slot (`[pane.id, ..pane.back]`),
            // so removing the dragged slot removes its column (if sole pane) or skips its pane.
            Some((c, _)) if self.strip.columns[c].panes.len() <= 1 => (Some(c), None),
            Some((c, p)) => (None, Some((c, p))),
            None => (None, None),
        };
        let n_preview = self.strip.columns.len() - usize::from(remove_col.is_some());
        if n_preview == 0 {
            return (
                InsertPosition::NewColumn(0),
                Rect2D::new(
                    self.pad,
                    self.pad,
                    work_of(self.view.0, self.pad),
                    work_of(self.view.1, self.pad),
                ),
            );
        }

        const STACK_CAP: usize = 16;
        let fill_cols = |buf: &mut [PreviewCol]| {
            let mut dst = 0usize;
            for (i, col) in self.strip.columns.iter().enumerate() {
                if remove_col == Some(i) {
                    continue;
                }
                buf[dst] = PreviewCol {
                    orig_idx: i,
                    width: col.width,
                    full_width: col.full_width,
                    split_group: col.split_group,
                };
                dst += 1;
            }
            if let Some(rc) = remove_col {
                preview_after_remove_col(buf, self.strip.columns[rc].split_group);
            }
        };

        if n_preview <= STACK_CAP {
            let mut stack = [PreviewCol {
                orig_idx: 0,
                width: DEFAULT_WIDTH,
                full_width: false,
                split_group: None,
            }; STACK_CAP];
            let slice = &mut stack[..n_preview];
            fill_cols(slice);
            self.eval_on_cols(slice, skip_pane, point)
        } else {
            let mut heap = vec![
                PreviewCol {
                    orig_idx: 0,
                    width: DEFAULT_WIDTH,
                    full_width: false,
                    split_group: None,
                };
                n_preview
            ];
            fill_cols(&mut heap);
            self.eval_on_cols(&heap, skip_pane, point)
        }
    }

    fn eval_on_cols(
        &self,
        cols: &[PreviewCol],
        skip_pane: Option<(usize, usize)>,
        point: Vec2,
    ) -> (InsertPosition, Rect2D) {
        let gap = self.gap;
        let pad = self.pad;
        let work_w = work_of(self.view.0, pad);
        let work_h = work_of(self.view.1, pad);
        let half = gap / 2.0;
        let (px, py) = (point.x + half, point.y + half);

        let mut x = pad;
        let mut col_i = 0usize;
        let mut col_d = f32::INFINITY;
        let mut col_boundary_x = pad - half;
        let mut inside: Option<(usize, f32, f32)> = None;
        let mut last_x = pad;
        let mut last_w = 0.0_f32;

        for (i, col) in cols.iter().enumerate() {
            let w = column_width_raw(col.full_width, col.width, work_w, gap);
            let d = (px - x).abs();
            if d < col_d {
                col_d = d;
                col_i = i;
                col_boundary_x = x - half;
            }
            if inside.is_none() && px >= x + half && px <= x + w + half {
                inside = Some((i, x, w));
            }
            last_x = x;
            last_w = w;
            x += w + gap;
        }
        // Final boundary one gap past the last column's right edge.
        let end_b = last_x + last_w + gap;
        let end_d = (px - end_b).abs();
        if end_d < col_d {
            col_d = end_d;
            col_i = cols.len();
            col_boundary_x = last_x + last_w + half;
        }

        let new_col_rect = |boundary: f32| {
            Rect2D::new(
                boundary - HINT_COLUMN_WIDTH / 2.0,
                pad,
                HINT_COLUMN_WIDTH,
                work_h,
            )
        };

        let Some((c, cx, cw)) = inside else {
            return (
                InsertPosition::NewColumn(col_i),
                new_col_rect(col_boundary_x),
            );
        };

        let orig_idx = cols[c].orig_idx;
        let orig_col = &self.strip.columns[orig_idx];
        let skip_p = skip_pane
            .filter(|&(sc, _)| sc == orig_idx)
            .map(|(_, sp)| sp);
        let rem_panes = orig_col
            .panes
            .len()
            .saturating_sub(usize::from(skip_p.is_some()));

        // Walk pane boundaries without allocating `Vec<f32>`.
        let mut pane_i = 0usize;
        let mut pane_d = (py - pad).abs();
        let mut pane_boundary_y = pad;
        let rows_len = if orig_col.display == Display::Tabbed {
            let b1 = pad + work_h + gap;
            let d1 = (py - b1).abs();
            if d1 < pane_d {
                pane_d = d1;
                pane_i = 1;
                pane_boundary_y = b1;
            }
            2
        } else {
            let heights = PaneHeightLayout::for_panes(
                &orig_col.panes,
                skip_p,
                false,
                work_h,
                gap,
                &self.strip.height_presets,
            );
            let mut y = pad;
            let mut row_idx = 0usize;
            for (pi, pane) in orig_col.panes.iter().enumerate() {
                if skip_p == Some(pi) {
                    continue;
                }
                y += heights.height_at(pi, pane) + gap;
                row_idx += 1;
                let d = (py - y).abs();
                if d < pane_d {
                    pane_d = d;
                    pane_i = row_idx;
                    pane_boundary_y = y;
                }
            }
            row_idx + 1
        };

        if col_d <= pane_d {
            return (
                InsertPosition::NewColumn(col_i),
                new_col_rect(col_boundary_x),
            );
        }

        let pane = if orig_col.display == Display::Tabbed && pane_i > 0 {
            rem_panes
        } else {
            pane_i
        };
        let top = pad;
        let bottom = pad + work_h;
        let rect = if pane == 0 {
            Rect2D::new(cx, top, cw, HINT_EDGE_HEIGHT.min(work_h))
        } else if pane + 1 >= rows_len {
            let h = HINT_EDGE_HEIGHT.min(work_h);
            Rect2D::new(cx, bottom - h, cw, h)
        } else {
            let boundary = pane_boundary_y - half;
            let y0 = (boundary - HINT_BETWEEN_HEIGHT / 2.0).max(top);
            let y1 = (boundary + HINT_BETWEEN_HEIGHT / 2.0).min(bottom);
            Rect2D::new(cx, y0, cw, (y1 - y0).max(0.0))
        };
        (InsertPosition::InColumn { column: c, pane }, rect)
    }
}

impl StripLayout {
    /// Where a window dropped at `point` (strip coordinates) would land, judged at the point plus
    /// half a gap: the nearer of the nearest column boundary (a new column there) and, inside a
    /// column, the nearest pane boundary (into that column there); boundaries between columns win
    /// ties. Past either end of the strip, a new column at that end.
    #[must_use]
    pub fn insert_position(
        &self,
        point: Vec2,
        view: (f32, f32),
        gap: f32,
        pad: f32,
    ) -> InsertPosition {
        let spans = self.column_spans(view.0, gap, pad);
        if spans.is_empty() {
            return InsertPosition::NewColumn(0);
        }
        let half = gap / 2.0;
        let (px, py) = (point.x + half, point.y + half);
        // Column boundaries sit mid-gap; judged at the point plus half a gap they fall on each
        // column's left edge, and one gap past the last column's right edge. Pane boundaries
        // likewise fall on each pane's top and one gap past the last's bottom.
        let mut bounds: Vec<f32> = spans.iter().map(|(x, _)| *x).collect();
        let (lx, lw) = spans[spans.len() - 1];
        bounds.push(lx + lw + gap);
        let (col_i, col_d) = nearest(&bounds, px);
        let inside = spans
            .iter()
            .position(|&(x, w)| px >= x + half && px <= x + w + half);
        let Some(c) = inside else {
            return InsertPosition::NewColumn(col_i);
        };
        let col = &self.columns[c];
        let rows = self.pane_boundaries(c, view.1, gap, pad);
        let (pane_i, pane_d) = nearest(&rows, py);
        if col_d <= pane_d {
            InsertPosition::NewColumn(col_i)
        } else {
            let pane = if col.display == Display::Tabbed && pane_i > 0 {
                col.panes.len()
            } else {
                pane_i
            };
            InsertPosition::InColumn { column: c, pane }
        }
    }

    /// Column `c`'s pane boundaries (strip y), judged as [`Self::insert_position`] judges them:
    /// each pane's top, then one gap past the last pane's bottom.
    fn pane_boundaries(&self, c: usize, view_h: f32, gap: f32, pad: f32) -> Vec<f32> {
        let col = &self.columns[c];
        let work_h = work_of(view_h, pad);
        let mut rows = vec![pad];
        if col.display == Display::Tabbed {
            rows.push(pad + work_h + gap);
        } else {
            let mut y = pad;
            for h in pane_heights(col, work_h, gap, &self.height_presets) {
                y += h + gap;
                rows.push(y);
            }
        }
        rows
    }

    /// The hint rect (strip coordinates) for a drop at `at`: a [`HINT_COLUMN_WIDTH`] strip across
    /// a column boundary, a [`HINT_EDGE_HEIGHT`] strip at a column's top or bottom, a
    /// [`HINT_BETWEEN_HEIGHT`] band across a boundary between panes.
    #[must_use]
    pub fn hint_rect(&self, at: InsertPosition, view: (f32, f32), gap: f32, pad: f32) -> Rect2D {
        let work_h = work_of(view.1, pad);
        let spans = self.column_spans(view.0, gap, pad);
        match at {
            InsertPosition::NewColumn(i) => {
                if spans.is_empty() {
                    return Rect2D::new(pad, pad, work_of(view.0, pad), work_h);
                }
                let boundary = match spans.get(i) {
                    Some(&(x, _)) => x - gap / 2.0,
                    None => spans.last().map_or(pad, |&(x, w)| x + w + gap / 2.0),
                };
                Rect2D::new(
                    boundary - HINT_COLUMN_WIDTH / 2.0,
                    pad,
                    HINT_COLUMN_WIDTH,
                    work_h,
                )
            }
            InsertPosition::InColumn { column, pane } => {
                let Some(&(x, w)) = spans.get(column) else {
                    return Rect2D::new(pad, pad, HINT_COLUMN_WIDTH, work_h);
                };
                let rows = self.pane_boundaries(column, view.1, gap, pad);
                let top = pad;
                let bottom = pad + work_h;
                if pane == 0 {
                    Rect2D::new(x, top, w, HINT_EDGE_HEIGHT.min(work_h))
                } else if pane + 1 >= rows.len() {
                    let h = HINT_EDGE_HEIGHT.min(work_h);
                    Rect2D::new(x, bottom - h, w, h)
                } else {
                    let boundary = rows[pane] - gap / 2.0;
                    let y0 = (boundary - HINT_BETWEEN_HEIGHT / 2.0).max(top);
                    let y1 = (boundary + HINT_BETWEEN_HEIGHT / 2.0).min(bottom);
                    Rect2D::new(x, y0, w, (y1 - y0).max(0.0))
                }
            }
        }
    }

    /// Non-cloning computation of `(InsertPosition, Rect2D)` as if `dragged` were already removed
    /// from `self`, matching `let mut p = self.clone(); p.remove(dragged);` bit-for-bit.
    pub(super) fn preview_drag_hint_parts(
        &self,
        dragged: Option<WindowId>,
        point: Vec2,
        view: (f32, f32),
        gap: f32,
        pad: f32,
    ) -> (InsertPosition, Rect2D) {
        DragPreview::new(self, view, gap, pad).evaluate(dragged, point)
    }
}
