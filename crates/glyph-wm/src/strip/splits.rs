//! Viewport column subdivision, split-group lifecycle, and proportional/pixel reflow for
//! [`StripLayout`].

use super::*;

/// Inclusive column-index range `[start, end]` currently visible inside the active viewport.
#[derive(Clone, Copy)]
struct VisibleViewportRange {
    start: usize,
    end: usize,
}

impl VisibleViewportRange {
    /// Find the contiguous visible viewport column range containing `anchor`.
    fn around(spans: &[(f32, f32)], anchor: usize, view_left: f32, view_right: f32) -> Self {
        let mut start = anchor;
        while start > 0 {
            let (x, w) = spans[start - 1];
            let cx = x + w * 0.5;
            if cx >= view_left - VIEW_FIT_EPS && cx <= view_right + VIEW_FIT_EPS {
                start -= 1;
            } else {
                break;
            }
        }
        let mut end = anchor;
        while end + 1 < spans.len() {
            let (x, w) = spans[end + 1];
            let cx = x + w * 0.5;
            if cx >= view_left - VIEW_FIT_EPS && cx <= view_right + VIEW_FIT_EPS {
                end += 1;
            } else {
                break;
            }
        }
        Self { start, end }
    }

    fn len(self) -> usize {
        self.end - self.start + 1
    }
}

impl StripLayout {
    /// When expelling a pane from wide column `col_idx` (full-width or proportion `> 0.6`),
    /// compute the halved proportion and matching preset shared between the remaining and expelled
    /// columns so expelling from a full viewport splits cleanly to 50/50 instead of overflowing.
    pub(super) fn split_expelled_column_width(
        &self,
        col_idx: usize,
    ) -> Option<(f32, Option<usize>)> {
        let col = self.columns.get(col_idx)?;
        let prop = match (col.full_width, col.width) {
            (true, _) => Some(0.5),
            (false, ColumnWidth::Proportion(p)) if p > 0.6 => Some(p * 0.5),
            _ => None,
        }?;
        Some((prop, self.match_width_preset(prop)))
    }

    /// Clear split-group provenance from every column participating in `gid` so a subsequent
    /// peer removal will reflow proportionally instead of overwriting manual/pivoted widths.
    pub(super) fn dissolve_split_group(&mut self, gid: u64) {
        for col in &mut self.columns {
            if col.split_group.is_some_and(|g| g.group_id == gid) {
                col.split_group = None;
            }
        }
    }

    /// Dissolve the split group (if any) that column `col_idx` belongs to.
    pub(super) fn dissolve_column_split_group(&mut self, col_idx: usize) {
        if let Some(gid) = self
            .columns
            .get(col_idx)
            .and_then(|c| c.split_group.map(|g| g.group_id))
        {
            self.dissolve_split_group(gid);
        }
    }

    /// Reflow under-filled viewport columns proportionally so remaining columns fill 100% of the
    /// viewport width without leaving orphaned empty space (a sole survivor expands to 100%;
    /// multiple proportion columns whose sum is `< 1.0` rescale proportionally preserving ratios).
    pub(super) fn reflow_proportions_to_fill(&mut self) {
        if self.columns.is_empty() {
            return;
        }
        if self.columns.len() == 1 {
            let preset = self.match_width_preset(1.0);
            let col = &mut self.columns[0];
            col.width = ColumnWidth::Proportion(1.0);
            col.full_width = false;
            col.preset = preset;
            col.split_group = None;
            return;
        }
        let all_proportional = self
            .columns
            .iter()
            .all(|c| !c.full_width && matches!(c.width, ColumnWidth::Proportion(_)));
        if !all_proportional {
            return;
        }
        let sum: f32 = self
            .columns
            .iter()
            .map(|c| match c.width {
                ColumnWidth::Proportion(p) => p,
                ColumnWidth::Fixed(_) => 0.0,
            })
            .sum();
        if sum > 1e-4 && sum < 1.0 - 1e-4 {
            for i in 0..self.columns.len() {
                if let ColumnWidth::Proportion(p) = self.columns[i].width {
                    let next = p / sum;
                    let preset = self.match_width_preset(next);
                    let col = &mut self.columns[i];
                    col.width = ColumnWidth::Proportion(next);
                    col.preset = preset;
                    col.split_group = None;
                }
            }
        }
    }

    /// Reflow under-filled columns to 100% of `input.working_area.width` (including normalizing
    /// any overflowed `Fixed` column once closing peers brings total width below `work`).
    pub fn reflow_to_fill(&mut self, input: LayoutInput) {
        self.reflow_proportions_to_fill();
        if self.columns.len() < 2 {
            return;
        }
        if self.columns.iter().any(|c| c.full_width) {
            return;
        }
        let work = work_of(input.working_area.width, input.pad);
        let gap = input.gap;
        let widths: Vec<f32> = self
            .columns
            .iter()
            .map(|c| column_width(c, work, gap))
            .collect();
        let total_w: f32 = widths.iter().sum::<f32>() + gap * (widths.len() - 1) as f32;
        if total_w > MIN_SIZE && total_w < work - VIEW_FIT_EPS {
            let denom = total_w + gap;
            for (i, w) in widths.into_iter().enumerate() {
                let next = (w + gap) / denom;
                let preset = self.match_width_preset(next);
                let col = &mut self.columns[i];
                col.width = ColumnWidth::Proportion(next);
                col.full_width = false;
                col.preset = preset;
                col.split_group = None;
            }
        }
    }

    /// Unified Option A column insertion: inserts `id` as a new column into the current viewport
    /// and subdivides visible viewport columns equally (`1 -> 100%`, `2 -> 50/50`, `3 -> 33.3%`,
    /// ...) while respecting [`MIN_SPLIT_COL_PX`] before overflowing.
    pub(super) fn insert_column_into_viewport(
        &mut self,
        id: WindowId,
        anchor_col: Option<usize>,
        insert_at: Option<usize>,
        input: LayoutInput,
        current_view_offset: f32,
        activate: bool,
    ) {
        if self.find(id).is_some() {
            if activate {
                self.focus(id);
            }
            return;
        }
        if self.columns.is_empty() {
            let idx = self.add_column(id, ColumnWidth::Proportion(1.0), Some(0), activate);
            self.columns[idx].preset = self.match_width_preset(1.0);
            return;
        }
        let c = anchor_col
            .unwrap_or(self.active)
            .min(self.columns.len() - 1);
        let target_insert = insert_at.unwrap_or(c + 1).min(self.columns.len());
        let view_w = input.working_area.width;
        let work = work_of(view_w, input.pad);
        let spans = self.column_spans(view_w, input.gap, input.pad);
        let vis = VisibleViewportRange::around(
            &spans,
            c,
            current_view_offset,
            current_view_offset + view_w,
        );
        let clamped_insert = target_insert.clamp(vis.start, vis.end + 1);
        let next_count = vis.len() + 1;
        let prop = 1.0 / next_count as f32;
        let each_px = share(work, input.gap, prop);
        if each_px >= MIN_SPLIT_COL_PX {
            let existing_gid = self.columns[vis.start]
                .split_group
                .map(|g| g.group_id)
                .filter(|&gid| {
                    self.columns[vis.start..=vis.end]
                        .iter()
                        .all(|col| col.split_group.is_some_and(|g| g.group_id == gid))
                });
            let (group_id, fallback_single) = if let Some(gid) = existing_gid {
                let fb = self.columns[vis.start]
                    .split_group
                    .and_then(|g| g.fallback_single);
                (gid, fb)
            } else {
                let gid = self.alloc_split_group_id();
                let fb = (vis.start == vis.end).then(|| self.columns[vis.start].saved_width());
                (gid, fb)
            };
            let matched_preset = self.match_width_preset(prop);
            let width = ColumnWidth::Proportion(prop);
            let saved_members: Vec<ColumnSplitGroup> = self.columns[vis.start..=vis.end]
                .iter()
                .map(|col| match col.split_group {
                    Some(g) if g.group_id == group_id => g,
                    Some(g) => ColumnSplitGroup {
                        group_id,
                        split_born: g.split_born,
                        pre_split: g.pre_split.or_else(|| Some(col.saved_width())),
                        fallback_single,
                    },
                    None => ColumnSplitGroup {
                        group_id,
                        split_born: false,
                        pre_split: Some(col.saved_width()),
                        fallback_single,
                    },
                })
                .collect();
            let inserted = self.add_column(id, width, Some(clamped_insert), activate);
            let mut member_idx = 0usize;
            for (col_idx, col) in self
                .columns
                .iter_mut()
                .enumerate()
                .take(vis.end + 2)
                .skip(vis.start)
            {
                col.full_width = false;
                col.width = width;
                col.preset = matched_preset;
                if col_idx == inserted {
                    col.split_group = Some(ColumnSplitGroup {
                        group_id,
                        split_born: true,
                        pre_split: None,
                        fallback_single,
                    });
                } else {
                    col.split_group = Some(saved_members[member_idx]);
                    member_idx += 1;
                }
            }
        } else {
            // Overflowing past MIN_SPLIT_COL_PX: dissolve the visible split group so closing any
            // peer later reflows the overflowed column smoothly back into 100% of the viewport.
            self.dissolve_column_split_group(c);
            let floor_w = ColumnWidth::Fixed(MIN_SPLIT_COL_PX.min(work));
            let inserted = self.add_column(id, floor_w, Some(target_insert), activate);
            if let Some(col) = self.columns.get_mut(inserted) {
                col.preset = None;
            }
        }
    }

    /// Rebalance or restore remaining members of `removed_group` after one column in that split
    /// group was closed.
    pub(super) fn rebalance_split_group_after_removal(&mut self, removed_group: ColumnSplitGroup) {
        let gid = removed_group.group_id;
        let remaining: Vec<usize> = self
            .columns
            .iter()
            .enumerate()
            .filter_map(|(i, col)| col.split_group.filter(|g| g.group_id == gid).map(|_| i))
            .collect();
        if remaining.is_empty() {
            return;
        }
        if remaining.len() == 1 {
            let idx = remaining[0];
            let col = &mut self.columns[idx];
            let was_full = col.full_width;
            let restore = col
                .split_group
                .and_then(|g| g.pre_split.or(g.fallback_single))
                .or(removed_group.pre_split)
                .or(removed_group.fallback_single);
            if let Some(saved) = restore {
                col.restore_width(saved);
                if was_full {
                    col.full_width = true;
                }
            } else {
                col.split_group = None;
            }
            return;
        }
        let any_split_born = remaining
            .iter()
            .any(|&i| self.columns[i].split_group.is_some_and(|g| g.split_born));
        if !any_split_born {
            for idx in remaining {
                let col = &mut self.columns[idx];
                let was_full = col.full_width;
                if let Some(saved) = col.split_group.and_then(|g| g.pre_split) {
                    col.restore_width(saved);
                    if was_full {
                        col.full_width = true;
                    }
                } else {
                    col.split_group = None;
                }
            }
            return;
        }
        let prop = 1.0 / remaining.len() as f32;
        let matched_preset = self
            .width_presets
            .iter()
            .position(|p| (*p - prop).abs() < 1e-3);
        let width = ColumnWidth::Proportion(prop);
        for idx in remaining {
            let col = &mut self.columns[idx];
            col.width = width;
            col.preset = matched_preset;
        }
    }
}
