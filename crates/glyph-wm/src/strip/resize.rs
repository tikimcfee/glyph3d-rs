//! Width/height preset cycling, coupled seam resizing, split equalization, and split gutter
//! hit-testing for [`StripLayout`].

use super::geometry::{pane_heights, PaneHeightLayout};
use super::*;

/// The next preset index: from `stored` by one with wraparound, else the first whose size (`px`)
/// is more than `now + 1` (`forward`; the first when none is) or the last less than `now - 1`
/// (else the last).
fn step_preset(
    stored: Option<usize>,
    len: usize,
    forward: bool,
    now: f32,
    px: impl Fn(usize) -> f32,
) -> usize {
    if let Some(i) = stored.filter(|i| *i < len) {
        return if forward {
            (i + 1) % len
        } else {
            (i + len - 1) % len
        };
    }
    if forward {
        (0..len).find(|&i| px(i) > now + 1.0).unwrap_or(0)
    } else {
        (0..len)
            .rev()
            .find(|&i| px(i) < now - 1.0)
            .unwrap_or(len - 1)
    }
}

/// Shared vertical and horizontal split-gutter band geometry for a strip viewport so
/// [`StripLayout::split_gutters`] and [`StripLayout::hit_test_split_gutter`] agree exactly.
#[derive(Clone, Copy)]
struct GutterGeometry {
    wa: Rect2D,
    gap: f32,
    pad: f32,
    work_w: f32,
    work_h: f32,
    band: f32,
    half_band: f32,
    view_offset: f32,
}

impl GutterGeometry {
    fn new(input: LayoutInput, view_offset: f32) -> Option<Self> {
        let wa = input.working_area;
        if wa.width <= 0.0 || wa.height <= 0.0 {
            return None;
        }
        let gap = input.gap;
        let pad = input.pad;
        let band = gap.max(SPLIT_GUTTER_MIN_BAND_PX);
        Some(Self {
            wa,
            gap,
            pad,
            work_w: work_of(wa.width, pad),
            work_h: work_of(wa.height, pad),
            band,
            half_band: band * 0.5,
            view_offset,
        })
    }

    /// Output-local rect of the vertical seam to the right of a column at `(x, w)`, or `None` if
    /// outside the visible working area.
    fn vertical_rect(self, x: f32, w: f32) -> Option<Rect2D> {
        let mid_x = self.wa.x + (x + w + self.gap * 0.5) - self.view_offset;
        if mid_x + self.half_band < self.wa.x || mid_x - self.half_band > self.wa.right() {
            return None;
        }
        Some(Rect2D::new(
            mid_x - self.half_band,
            self.wa.y + self.pad,
            self.band,
            self.work_h,
        ))
    }

    /// Visible horizontal span `(vis_x0, vis_x1)` of a column at `(x, w)` clipped to `self.wa`.
    fn visible_column_x(self, x: f32, w: f32) -> Option<(f32, f32)> {
        let col_x0 = self.wa.x + x - self.view_offset;
        let vis_x0 = col_x0.max(self.wa.x);
        let vis_x1 = (col_x0 + w).min(self.wa.right());
        (vis_x1 > vis_x0).then_some((vis_x0, vis_x1))
    }

    /// Output-local rect of the horizontal seam below a pane at `(y, h)` spanning `[vis_x0, vis_x1]`.
    fn horizontal_rect(self, vis_x0: f32, vis_x1: f32, y: f32, h: f32) -> Rect2D {
        let mid_y = self.wa.y + y + h + self.gap * 0.5;
        Rect2D::new(vis_x0, mid_y - self.half_band, vis_x1 - vis_x0, self.band)
    }
}

impl StripLayout {
    // --- sizes ---

    /// Step the active column's width through [`Self::width_presets`]: from a stored preset
    /// index with wraparound, else to the first preset wider (`forward`) or last narrower than
    /// now (1 unit tolerance), wrapping to the first (last) when none is. Clears full width.
    /// Whether there was a column to size.
    pub fn cycle_width(&mut self, forward: bool, view_w: f32, gap: f32, pad: f32) -> bool {
        if self.width_presets.is_empty() {
            return false;
        }
        let work = work_of(view_w, pad);
        let Some(col) = self.columns.get(self.active) else {
            return false;
        };
        let now = column_width(col, work, gap);
        let presets = &self.width_presets;
        let next = step_preset(col.preset, presets.len(), forward, now, |i| {
            share(work, gap, presets[i])
        });
        let p = presets[next];
        self.dissolve_column_split_group(self.active);
        let col = &mut self.columns[self.active];
        col.width = ColumnWidth::Proportion(p);
        col.preset = Some(next);
        col.full_width = false;
        col.split_group = None;
        true
    }

    /// The active column's width; clears its preset and full width.
    #[cfg(test)]
    pub(crate) fn set_width(&mut self, width: ColumnWidth) {
        self.dissolve_column_split_group(self.active);
        if let Some(col) = self.columns.get_mut(self.active) {
            col.width = width;
            col.preset = None;
            col.full_width = false;
            col.split_group = None;
        }
    }

    /// All window IDs (including Z-stack back layers) in `left_col` and `left_col + 1` whose width
    /// is coupled to that vertical seam.
    #[must_use]
    pub fn column_seam_windows(&self, left_col: usize) -> Vec<WindowId> {
        if left_col + 1 >= self.columns.len() {
            return Vec::new();
        }
        let cap: usize = self.columns[left_col]
            .panes
            .iter()
            .chain(self.columns[left_col + 1].panes.iter())
            .map(|p| 1 + p.back.len())
            .sum();
        let mut out = Vec::with_capacity(cap);
        for pane in &self.columns[left_col].panes {
            out.extend(pane.iter_layers());
        }
        for pane in &self.columns[left_col + 1].panes {
            out.extend(pane.iter_layers());
        }
        out
    }

    /// All window IDs (including Z-stack back layers) in stacked panes `top_idx` and `top_idx + 1`
    /// of column `col_idx` coupled to that horizontal seam (empty if `col_idx` is out of range,
    /// tabbed, or `top_idx + 1` is absent).
    #[must_use]
    pub fn stack_seam_windows(&self, col_idx: usize, top_idx: usize) -> Vec<WindowId> {
        let Some(col) = self.columns.get(col_idx) else {
            return Vec::new();
        };
        if col.display == Display::Tabbed || top_idx + 1 >= col.panes.len() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(
            2 + col.panes[top_idx].back.len() + col.panes[top_idx + 1].back.len(),
        );
        out.extend(col.panes[top_idx].iter_layers());
        out.extend(col.panes[top_idx + 1].iter_layers());
        out
    }

    /// Coupled horizontal drag of the seam between columns `left_col` and `left_col + 1`: grows
    /// `left_col` by `+delta_px` and shrinks `left_col + 1` by `-delta_px`, clamped so neither
    /// drops below [`MIN_SPLIT_COL_PX`] while preserving the pair's total proportion (total width
    /// locked to 100% of usable width, reflowing cleanly when `working_area` changes).
    pub fn resize_column_seam(
        &mut self,
        left_col: usize,
        delta_px: f32,
        input: LayoutInput,
    ) -> bool {
        if !delta_px.is_finite() || delta_px.abs() < 1e-6 || left_col + 1 >= self.columns.len() {
            return false;
        }
        let right_col = left_col + 1;
        let work = work_of(input.working_area.width, input.pad);
        let gap = input.gap;
        let w_l = column_width(&self.columns[left_col], work, gap);
        let w_r = column_width(&self.columns[right_col], work, gap);
        let pair_w = w_l + w_r;
        let min_w = MIN_SPLIT_COL_PX.min(pair_w * 0.5).max(MIN_SIZE);
        let new_l = (w_l + delta_px).clamp(min_w, (pair_w - min_w).max(min_w));
        let new_r = pair_w - new_l;
        if (new_l - w_l).abs() < 1e-4 {
            return false;
        }
        self.dissolve_column_split_group(left_col);
        self.dissolve_column_split_group(right_col);
        let denom = (work + gap).max(MIN_SIZE);
        let p_l = (new_l + gap) / denom;
        let p_r = (new_r + gap) / denom;
        let preset_l = self.match_width_preset(p_l);
        let preset_r = self.match_width_preset(p_r);
        let left = &mut self.columns[left_col];
        left.width = ColumnWidth::Proportion(p_l);
        left.full_width = false;
        left.preset = preset_l;
        left.split_group = None;
        let right = &mut self.columns[right_col];
        right.width = ColumnWidth::Proportion(p_r);
        right.full_width = false;
        right.preset = preset_r;
        right.split_group = None;
        true
    }

    /// Coupled vertical drag of the seam between stacked panes `top_idx` and `top_idx + 1` in
    /// column `col`: grows `top_idx` by `+delta_px` and shrinks `top_idx + 1` by `-delta_px`,
    /// clamped by [`MIN_STACK_ROW_PX`] while locking total stack height to 100%.
    pub fn resize_stack_seam(
        &mut self,
        col_idx: usize,
        top_idx: usize,
        delta_px: f32,
        input: LayoutInput,
    ) -> bool {
        if !delta_px.is_finite() || delta_px.abs() < 1e-6 {
            return false;
        }
        let Some(col) = self.columns.get(col_idx) else {
            return false;
        };
        if col.display == Display::Tabbed || top_idx + 1 >= col.panes.len() {
            return false;
        }
        let work_h = work_of(input.working_area.height, input.pad);
        let gap = input.gap;
        let mut heights = pane_heights(col, work_h, gap, &self.height_presets);
        let h_top = heights[top_idx];
        let h_bot = heights[top_idx + 1];
        let pair_h = h_top + h_bot;
        let min_h = MIN_STACK_ROW_PX.min(pair_h * 0.5).max(MIN_SIZE);
        let new_top = (h_top + delta_px).clamp(min_h, (pair_h - min_h).max(min_h));
        let new_bot = pair_h - new_top;
        if (new_top - h_top).abs() < 1e-4 {
            return false;
        }
        heights[top_idx] = new_top;
        heights[top_idx + 1] = new_bot;
        let total: f32 = heights.iter().sum::<f32>().max(MIN_SIZE);
        let col = &mut self.columns[col_idx];
        for (pane, h) in col.panes.iter_mut().zip(heights) {
            pane.height = PaneHeight::Auto((h / total).max(1e-4));
        }
        true
    }

    /// Coupled keyboard resize of the active column's adjacent vertical seam (`dx_px`) and/or
    /// active pane's adjacent horizontal stack seam (`dy_px`).
    pub fn resize_focused_coupled(&mut self, dx_px: f32, dy_px: f32, input: LayoutInput) -> bool {
        if self.columns.is_empty() {
            return false;
        }
        let c = self.active;
        let mut changed = false;
        if dx_px.is_finite() && dx_px.abs() >= 1e-6 && self.columns.len() >= 2 {
            let left_col = if c + 1 < self.columns.len() { c } else { c - 1 };
            changed |= self.resize_column_seam(left_col, dx_px, input);
        }
        if dy_px.is_finite() && dy_px.abs() >= 1e-6 {
            let seam = self.columns.get(c).and_then(|col| {
                if col.display == Display::Tabbed || col.panes.len() < 2 {
                    None
                } else if col.active + 1 < col.panes.len() {
                    Some(col.active)
                } else {
                    Some(col.active - 1)
                }
            });
            if let Some(top_idx) = seam {
                changed |= self.resize_stack_seam(c, top_idx, dy_px, input);
            }
        }
        changed
    }

    /// Reset all column widths and stacked pane heights in the viewport to equal shares.
    pub fn equalize_splits(&mut self, input: LayoutInput) -> bool {
        let k = self.columns.len();
        if k == 0 {
            return false;
        }
        let work = work_of(input.working_area.width, input.pad);
        let prop = 1.0 / k as f32;
        let (target_w, target_preset) =
            if k == 1 || share(work, input.gap, prop) >= MIN_SPLIT_COL_PX {
                (ColumnWidth::Proportion(prop), self.match_width_preset(prop))
            } else {
                (ColumnWidth::Fixed(MIN_SPLIT_COL_PX.min(work)), None)
            };
        let mut changed = false;
        for col in &mut self.columns {
            if col.width != target_w || col.full_width || col.preset != target_preset {
                changed = true;
            }
            col.width = target_w;
            col.full_width = false;
            col.preset = target_preset;
            col.split_group = None;
            for pane in &mut col.panes {
                if pane.height != PaneHeight::Auto(1.0) {
                    changed = true;
                    pane.height = PaneHeight::Auto(1.0);
                }
            }
        }
        changed
    }

    /// Deterministic hit/hover rectangles (in output-local logical pixels) for every visible
    /// vertical column seam and horizontal stacked-pane seam.
    #[must_use]
    pub fn split_gutters(&self, input: LayoutInput, view_offset: f32) -> Vec<SplitGutter> {
        if self.columns.is_empty() {
            return Vec::new();
        }
        let Some(geom) = GutterGeometry::new(input, view_offset) else {
            return Vec::new();
        };
        let spans = self.column_spans(geom.wa.width, geom.gap, geom.pad);
        let mut out = Vec::new();

        // Vertical seams between adjacent columns (emitted first so vertical seams win T-junctions).
        for (i, &(x, w)) in spans.iter().enumerate().take(spans.len().saturating_sub(1)) {
            if let Some(rect) = geom.vertical_rect(x, w) {
                out.push(SplitGutter {
                    orientation: GutterOrientation::Vertical,
                    col: i,
                    row: None,
                    rect,
                });
            }
        }

        // Horizontal seams between stacked panes inside non-tabbed multi-pane columns.
        for (c, (col, &(x, w))) in self.columns.iter().zip(&spans).enumerate() {
            if col.display == Display::Tabbed || col.panes.len() < 2 {
                continue;
            }
            let Some((vis_x0, vis_x1)) = geom.visible_column_x(x, w) else {
                continue;
            };
            let heights =
                PaneHeightLayout::for_column(col, geom.work_h, geom.gap, &self.height_presets);
            let mut y = geom.pad;
            let last_seam = col.panes.len() - 1;
            for (p, pane) in col.panes.iter().enumerate().take(last_seam) {
                let h = heights.height_at(p, pane);
                out.push(SplitGutter {
                    orientation: GutterOrientation::Horizontal,
                    col: c,
                    row: Some(p),
                    rect: geom.horizontal_rect(vis_x0, vis_x1, y, h),
                });
                y += h + geom.gap;
            }
        }

        out
    }

    /// Zero-allocation streaming hit-test for `screen_px` against visible split dividers,
    /// matching [`Self::split_gutters`] precedence (vertical seams win T-junctions).
    #[must_use]
    pub fn hit_test_split_gutter(
        &self,
        input: LayoutInput,
        view_offset: f32,
        screen_px: Vec2,
    ) -> Option<SplitGutter> {
        if self.columns.is_empty() {
            return None;
        }
        let geom = GutterGeometry::new(input, view_offset)?;

        // Pass 1: vertical seams between adjacent columns (checked first so vertical wins ties).
        if self.columns.len() > 1
            && screen_px.y >= geom.wa.y + geom.pad
            && screen_px.y <= geom.wa.y + geom.pad + geom.work_h
        {
            let mut x = geom.pad;
            for (i, col) in self.columns.iter().enumerate().take(self.columns.len() - 1) {
                let w = column_width(col, geom.work_w, geom.gap);
                if let Some(rect) = geom.vertical_rect(x, w) {
                    if rect.contains(screen_px) {
                        return Some(SplitGutter {
                            orientation: GutterOrientation::Vertical,
                            col: i,
                            row: None,
                            rect,
                        });
                    }
                }
                x += w + geom.gap;
            }
        }

        // Pass 2: horizontal seams inside the column containing `screen_px.x`.
        let mut x = geom.pad;
        for (c, col) in self.columns.iter().enumerate() {
            let w = column_width(col, geom.work_w, geom.gap);
            let col_x = x;
            x += w + geom.gap;
            if col.display == Display::Tabbed || col.panes.len() < 2 {
                continue;
            }
            let Some((vis_x0, vis_x1)) = geom.visible_column_x(col_x, w) else {
                continue;
            };
            if screen_px.x < vis_x0 || screen_px.x > vis_x1 {
                continue;
            }
            let heights =
                PaneHeightLayout::for_column(col, geom.work_h, geom.gap, &self.height_presets);
            let mut y = geom.pad;
            let last_seam = col.panes.len() - 1;
            for (p, pane) in col.panes.iter().enumerate().take(last_seam) {
                let h = heights.height_at(p, pane);
                let rect = geom.horizontal_rect(vis_x0, vis_x1, y, h);
                if rect.contains(screen_px) {
                    return Some(SplitGutter {
                        orientation: GutterOrientation::Horizontal,
                        col: c,
                        row: Some(p),
                        rect,
                    });
                }
                y += h + geom.gap;
            }
        }

        None
    }

    /// Step the active pane's height through [`Self::height_presets`], as [`Self::cycle_width`]
    /// does; the column's other panes become `Auto` weights in proportion to their heights now,
    /// so only this one is set. Whether there was a pane to size.
    pub fn cycle_height(&mut self, forward: bool, view_h: f32, gap: f32, pad: f32) -> bool {
        if self.height_presets.is_empty() {
            return false;
        }
        let work = work_of(view_h, pad);
        let Some(col) = self.columns.get(self.active) else {
            return false;
        };
        let heights = pane_heights(col, work, gap, &self.height_presets);
        let p = col.active;
        let stored = match col.panes[p].height {
            PaneHeight::Preset(i) => Some(i),
            _ => None,
        };
        let presets = &self.height_presets;
        let next = step_preset(stored, presets.len(), forward, heights[p], |i| {
            share(work, gap, presets[i])
        });
        let col = &mut self.columns[self.active];
        for (i, pane) in col.panes.iter_mut().enumerate() {
            pane.height = if i == p {
                PaneHeight::Preset(next)
            } else {
                PaneHeight::Auto(heights[i].max(MIN_SIZE))
            };
        }
        true
    }

    /// Every pane of the active column back to an equal `Auto` share.
    #[cfg(test)]
    pub(crate) fn reset_height(&mut self) {
        if let Some(col) = self.columns.get_mut(self.active) {
            for pane in &mut col.panes {
                pane.height = PaneHeight::Auto(1.0);
            }
        }
    }
}
