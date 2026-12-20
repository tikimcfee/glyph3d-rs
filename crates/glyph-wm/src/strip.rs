//! Clean-room niri scrolling-strip layout engine implementing [`crate::layout::LayoutEngine`].
//!
//! Written from the paraphrased rules in `research/niri-layout-semantics-2026-12-11.md`.
//! niri is GPL-3.0: no niri code is copied here.
//!
//! A [`StripLayout`] is an ordered strip of [`Column`]s; each column a stack of [`Pane`]s shown
//! [`Display::Normal`] (stacked) or [`Display::Tabbed`]. A pane names its window by
//! [`WindowId`] and never asks what it shows.
//!
//! Coordinates are *strip* coordinates: x right, y down, origin at the strip's top-left, which
//! sits at the working area's top-left when the view offset is zero. Spacing: `pad` around the
//! strip's edge, `gap` between columns and between panes. The working width is
//! `view_w - 2 * pad`; a proportion `p` of it is `(work + gap) * p - gap` wide, so two halves (or
//! three thirds) and the gaps between them fill the working width exactly, and a full-width
//! column is the whole of it. Heights work the same way down a column.

use std::collections::{BTreeMap, BTreeSet};

use glam::{Vec2, Vec3};
use serde::{Deserialize, Serialize};

use crate::geom::{Bounds3D, ClipBox, Rect2D, Transform3D};
use crate::ids::WindowId;
use crate::layout::{
    Centering, Direction, FocusResult, GutterOrientation, LayoutEngine, LayoutHint, LayoutInput,
    LayoutMode, PivotOutcome, PlacedWindow, Side, SplitGutter, SplitPlacement,
};

/// A column's width.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum ColumnWidth {
    /// A proportion of the view's working width (`0.5` = half).
    Proportion(f32),
    /// Fixed, in logical units.
    Fixed(f32),
}

/// A pane's height in its column.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum PaneHeight {
    /// A share, by weight, of what the column has left after gaps and any fixed pane.
    Auto(f32),
    /// Fixed, in logical units. At most one pane of a column is fixed or preset.
    Fixed(f32),
    /// The `i`-th of [`StripLayout::height_presets`] (a proportion of the working height), so it
    /// follows the view as it changes.
    Preset(usize),
}

/// How a column shows its panes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Display {
    /// Stacked top to bottom, every pane shown.
    #[default]
    Normal,
    /// One pane (the active one) shown at the column's full height; the others are tabs.
    Tabbed,
}

/// One pane of a column.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pane {
    pub id: WindowId,
    pub height: PaneHeight,
}

/// Saved pre-split sizing for a column narrowed during `Mod+D` vertical split so closing
/// split-born columns restores the original column width without pulling off-screen columns in.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedColumnWidth {
    pub width: ColumnWidth,
    #[serde(default)]
    pub preset: Option<usize>,
    #[serde(default)]
    pub full_width: bool,
}

/// Split-group provenance tracked on columns participating in a `Mod+D` vertical split.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ColumnSplitGroup {
    pub group_id: u64,
    /// `true` for columns created by `Mod+D`; `false` for pre-existing columns narrowed to fit.
    #[serde(default)]
    pub split_born: bool,
    /// Original sizing of this column before joining `group_id` (`Some` on pre-existing columns).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_split: Option<SavedColumnWidth>,
    /// Original sizing of the lone column that spawned `group_id` (used when the original column
    /// itself is closed first and a split-born peer becomes the sole survivor).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_single: Option<SavedColumnWidth>,
}

/// One column: a stack of panes, its width, and which pane is active (remembered per column).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Column {
    pub panes: Vec<Pane>,
    #[serde(default)]
    pub active: usize,
    pub width: ColumnWidth,
    /// The width preset last stepped to, for cycling from it.
    #[serde(default)]
    pub preset: Option<usize>,
    /// The column at the view's full working width, whatever `width` says.
    #[serde(default)]
    pub full_width: bool,
    #[serde(default)]
    pub display: Display,
    /// Optional vertical-split group membership so closing a split column restores/refills peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_group: Option<ColumnSplitGroup>,
}

impl Column {
    /// A column of one pane, at `width`.
    #[must_use]
    pub fn of(id: WindowId, width: ColumnWidth) -> Self {
        Self {
            panes: vec![Pane {
                id,
                height: PaneHeight::Auto(1.0),
            }],
            active: 0,
            width,
            preset: None,
            full_width: false,
            display: Display::Normal,
            split_group: None,
        }
    }

    /// Snapshot this column's current sizing for later split-revert restoration.
    #[must_use]
    fn saved_width(&self) -> SavedColumnWidth {
        SavedColumnWidth {
            width: self.width,
            preset: self.preset,
            full_width: self.full_width,
        }
    }

    /// Restore a saved pre-split column sizing and dissolve split-group membership.
    fn restore_width(&mut self, saved: SavedColumnWidth) {
        self.width = saved.width;
        self.preset = saved.preset;
        self.full_width = saved.full_width;
        self.split_group = None;
    }

    /// The active pane's window.
    #[must_use]
    pub fn active_window(&self) -> Option<WindowId> {
        self.panes.get(self.active).map(|p| p.id)
    }
}

/// One pane placed in strip coordinates by [`StripLayout::place`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlacedPane {
    pub id: WindowId,
    pub rect: Rect2D,
    /// False for a tabbed column's inactive tabs (drawn nowhere; they share the active tab's rect).
    pub shown: bool,
    /// For a tabbed column, `(active_tab, tab_count)`.
    pub tab_info: Option<(usize, usize)>,
}

/// Where something dropped or inserted lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InsertPosition {
    /// A new column at this index.
    NewColumn(usize),
    /// Into column `column`, at pane index `pane`.
    InColumn { column: usize, pane: usize },
}

/// The width and height presets new strips cycle through: a third, a half, two thirds.
pub const DEFAULT_PRESETS: [f32; 3] = [1.0 / 3.0, 0.5, 2.0 / 3.0];

/// The width a new column gets when none is asked for: half the view.
pub const DEFAULT_WIDTH: ColumnWidth = ColumnWidth::Proportion(0.5);

/// Width of the drop hint drawn across a column boundary.
pub const HINT_COLUMN_WIDTH: f32 = 300.0;
/// Height of the drop hint drawn at a column's top or bottom.
pub const HINT_EDGE_HEIGHT: f32 = 150.0;
/// Height of the drop hint band drawn between two panes.
pub const HINT_BETWEEN_HEIGHT: f32 = 300.0;

/// The smallest a column or pane is laid out, in logical units.
const MIN_SIZE: f32 = 1.0;

/// Minimum logical column width allowed when subdividing visible columns or dragging vertical
/// column seams.
pub const MIN_SPLIT_COL_PX: f32 = 180.0;

/// Minimum logical pane height allowed when dragging horizontal seams between stacked panes.
pub const MIN_STACK_ROW_PX: f32 = 96.0;

/// Minimum logical hit/hover band thickness (centered on each divider gap) for [`SplitGutter`]s.
pub const SPLIT_GUTTER_MIN_BAND_PX: f32 = 10.0;

/// Sub-pixel tolerance when checking whether columns fit inside the viewport so repeating
/// fractions (`1/3`, `1/6`) never trigger spurious viewport drift.
const VIEW_FIT_EPS: f32 = 1e-2;

/// Clean-room niri scrolling strip of stacked/tabbed columns.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StripLayout {
    #[serde(default)]
    pub columns: Vec<Column>,
    /// The active column's index.
    #[serde(default)]
    pub active: usize,
    /// The column that was active before the current one was opened from it: removing the
    /// current one goes back there.
    #[serde(default)]
    pub prev_on_removal: Option<usize>,
    /// The column active before the last focus move ([`Centering::OnOverflow`] judges whether
    /// it and the new one both fit).
    #[serde(default)]
    pub came_from: Option<usize>,
    /// The width new columns open at.
    #[serde(default = "default_width")]
    pub default_width: ColumnWidth,
    /// Width presets (proportions of the working width) for [`Self::cycle_width`].
    #[serde(default = "default_presets")]
    pub width_presets: Vec<f32>,
    /// Height presets (proportions of the working height) [`PaneHeight::Preset`] indexes.
    #[serde(default = "default_presets")]
    pub height_presets: Vec<f32>,
    /// Monotonic counter allocating unique `group_id`s for `Mod+D` vertical split groups.
    #[serde(default)]
    next_split_group_id: u64,
}

const fn default_width() -> ColumnWidth {
    DEFAULT_WIDTH
}

fn default_presets() -> Vec<f32> {
    DEFAULT_PRESETS.to_vec()
}

impl Default for StripLayout {
    fn default() -> Self {
        Self::new()
    }
}

/// A proportion `p` of `work` with `gap`s between: `(work + gap) * p - gap`.
fn share(work: f32, gap: f32, p: f32) -> f32 {
    ((work + gap) * p - gap).max(MIN_SIZE)
}

/// The view's working extent: less `pad` at each side.
fn work_of(view: f32, pad: f32) -> f32 {
    (view - 2.0 * pad).max(MIN_SIZE)
}

/// A column's width against a working width `work`.
fn column_width_raw(full_width: bool, width: ColumnWidth, work: f32, gap: f32) -> f32 {
    if full_width {
        return work;
    }
    match width {
        ColumnWidth::Proportion(p) => share(work, gap, p),
        ColumnWidth::Fixed(w) => w.max(MIN_SIZE),
    }
}

/// A column's width against a working width `work`.
fn column_width(col: &Column, work: f32, gap: f32) -> f32 {
    column_width_raw(col.full_width, col.width, work, gap)
}

#[inline]
fn pane_auto_weight(pane: &Pane) -> f32 {
    match pane.height {
        PaneHeight::Auto(w) if w > 0.0 => w,
        _ => 1.0,
    }
}

/// Zero-allocation stacked-pane height distribution for one column (optional skipped pane for
/// non-cloning drag previews).
#[derive(Clone, Copy)]
struct PaneHeightLayout {
    work: f32,
    rest: f32,
    total_weight: f32,
    fixed: Option<(usize, f32)>,
    uniform_work: bool,
}

impl PaneHeightLayout {
    fn for_column(col: &Column, work: f32, gap: f32, presets: &[f32]) -> Self {
        Self::for_panes(
            &col.panes,
            None,
            col.display == Display::Tabbed,
            work,
            gap,
            presets,
        )
    }

    fn for_panes(
        panes: &[Pane],
        skip: Option<usize>,
        tabbed: bool,
        work: f32,
        gap: f32,
        presets: &[f32],
    ) -> Self {
        let n = panes.len().saturating_sub(usize::from(skip.is_some()));
        if n <= 1 || tabbed {
            return Self {
                work,
                rest: 0.0,
                total_weight: 1.0,
                fixed: None,
                uniform_work: true,
            };
        }
        let avail = (work - gap * (n - 1) as f32).max(MIN_SIZE * n as f32);
        let mut fixed = None;
        for (i, pane) in panes.iter().enumerate() {
            if skip == Some(i) {
                continue;
            }
            let set = match pane.height {
                PaneHeight::Fixed(h) => Some(h),
                PaneHeight::Preset(k) => presets.get(k).map(|p| share(work, gap, *p)),
                PaneHeight::Auto(_) => None,
            };
            if let Some(h) = set {
                let room = avail - MIN_SIZE * (n - 1) as f32;
                fixed = Some((i, h.clamp(MIN_SIZE, room.max(MIN_SIZE))));
                break;
            }
        }
        let taken = fixed.map_or(0.0, |(_, h)| h);
        let mut total_weight = 0.0_f32;
        for (i, pane) in panes.iter().enumerate() {
            if skip == Some(i) || fixed.is_some_and(|(fi, _)| fi == i) {
                continue;
            }
            total_weight += pane_auto_weight(pane);
        }
        let rest = (avail - taken).max(0.0);
        Self {
            work,
            rest,
            total_weight,
            fixed,
            uniform_work: false,
        }
    }

    #[inline]
    fn height_at(self, orig_idx: usize, pane: &Pane) -> f32 {
        if self.uniform_work {
            return self.work;
        }
        if let Some((fi, h)) = self.fixed {
            if fi == orig_idx {
                return h;
            }
        }
        (self.rest * pane_auto_weight(pane) / self.total_weight.max(1e-6)).max(MIN_SIZE)
    }
}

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
            let restore = col
                .split_group
                .and_then(|g| g.pre_split.or(g.fallback_single))
                .or(rg.pre_split)
                .or(rg.fallback_single);
            if let Some(saved) = restore {
                col.width = saved.width;
                col.full_width = saved.full_width;
            }
            col.split_group = None;
        } else if count > 1 {
            if !any_split_born {
                for col in cols.iter_mut() {
                    if col.split_group.is_some_and(|g| g.group_id == gid) {
                        if let Some(saved) = col.split_group.and_then(|g| g.pre_split) {
                            col.width = saved.width;
                            col.full_width = saved.full_width;
                        }
                        col.split_group = None;
                    }
                }
            } else {
                let width = ColumnWidth::Proportion(1.0 / count as f32);
                for col in cols.iter_mut() {
                    if col.split_group.is_some_and(|g| g.group_id == gid) {
                        col.full_width = false;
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

/// Each pane's height down a stacked column of working height `work`: the one fixed (or preset)
/// pane takes its height (at most what the column has), the `Auto` panes share the rest by
/// weight. A second fixed or preset pane counts as `Auto(1.0)`. A lone pane takes the whole
/// column, and a tabbed column gives every tab the whole column.
fn pane_heights(col: &Column, work: f32, gap: f32, presets: &[f32]) -> Vec<f32> {
    let layout = PaneHeightLayout::for_column(col, work, gap, presets);
    col.panes
        .iter()
        .enumerate()
        .map(|(i, pane)| layout.height_at(i, pane))
        .collect()
}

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

/// Index and distance of the entry of `bounds` nearest `v` (the first on ties).
fn nearest(bounds: &[f32], v: f32) -> (usize, f32) {
    bounds
        .iter()
        .enumerate()
        .map(|(i, b)| (i, (v - b).abs()))
        .fold((0, f32::INFINITY), |a, b| if b.1 < a.1 { b } else { a })
}

impl StripLayout {
    /// An empty strip with the default width and presets.
    #[must_use]
    pub fn new() -> Self {
        Self {
            columns: Vec::new(),
            active: 0,
            prev_on_removal: None,
            came_from: None,
            default_width: DEFAULT_WIDTH,
            width_presets: default_presets(),
            height_presets: default_presets(),
            next_split_group_id: 1,
        }
    }

    fn alloc_split_group_id(&mut self) -> u64 {
        let id = self.next_split_group_id.max(1);
        self.next_split_group_id = id.saturating_add(1);
        id
    }

    fn match_width_preset(&self, prop: f32) -> Option<usize> {
        self.width_presets
            .iter()
            .position(|p| (*p - prop).abs() < 1e-3)
    }

    /// When expelling a pane from wide column `col_idx` (full-width or proportion `> 0.6`),
    /// compute the halved proportion and matching preset shared between the remaining and expelled
    /// columns so expelling from a full viewport splits cleanly to 50/50 instead of overflowing.
    fn split_expelled_column_width(&self, col_idx: usize) -> Option<(f32, Option<usize>)> {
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
    fn dissolve_split_group(&mut self, gid: u64) {
        for col in &mut self.columns {
            if col.split_group.is_some_and(|g| g.group_id == gid) {
                col.split_group = None;
            }
        }
    }

    /// Dissolve the split group (if any) that column `col_idx` belongs to.
    fn dissolve_column_split_group(&mut self, col_idx: usize) {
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
    fn reflow_proportions_to_fill(&mut self) {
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
    fn insert_column_into_viewport(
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
        let view_left = current_view_offset;
        let view_right = current_view_offset + view_w;

        // Subdivide the contiguous visible viewport columns (always including `c`) equally
        // inside `work` so normal spawns and vertical splits alike divide 100% of usable width
        // (`1 -> 100%`, `2 -> 50/50`, `3 -> 33.3%`, ...) without scrolling off-screen.
        let mut vis_start = c;
        while vis_start > 0 {
            let (x, w) = spans[vis_start - 1];
            let cx = x + w * 0.5;
            if cx >= view_left - VIEW_FIT_EPS && cx <= view_right + VIEW_FIT_EPS {
                vis_start -= 1;
            } else {
                break;
            }
        }
        let mut vis_end = c;
        while vis_end + 1 < spans.len() {
            let (x, w) = spans[vis_end + 1];
            let cx = x + w * 0.5;
            if cx >= view_left - VIEW_FIT_EPS && cx <= view_right + VIEW_FIT_EPS {
                vis_end += 1;
            } else {
                break;
            }
        }
        let clamped_insert = target_insert.clamp(vis_start, vis_end + 1);
        let next_count = (vis_end - vis_start + 1) + 1;
        let prop = 1.0 / next_count as f32;
        let each_px = share(work, input.gap, prop);
        if each_px >= MIN_SPLIT_COL_PX {
            let existing_gid = self.columns[vis_start]
                .split_group
                .map(|g| g.group_id)
                .filter(|&gid| {
                    self.columns[vis_start..=vis_end]
                        .iter()
                        .all(|col| col.split_group.is_some_and(|g| g.group_id == gid))
                });
            let (group_id, fallback_single) = if let Some(gid) = existing_gid {
                let fb = self.columns[vis_start]
                    .split_group
                    .and_then(|g| g.fallback_single);
                (gid, fb)
            } else {
                let gid = self.alloc_split_group_id();
                let fb = (vis_start == vis_end).then(|| self.columns[vis_start].saved_width());
                (gid, fb)
            };
            let matched_preset = self.match_width_preset(prop);
            let width = ColumnWidth::Proportion(prop);
            let saved_members: Vec<ColumnSplitGroup> = self.columns[vis_start..=vis_end]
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
                .take(vis_end + 2)
                .skip(vis_start)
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
    fn rebalance_split_group_after_removal(&mut self, removed_group: ColumnSplitGroup) {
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
            let restore = col
                .split_group
                .and_then(|g| g.pre_split.or(g.fallback_single))
                .or(removed_group.pre_split)
                .or(removed_group.fallback_single);
            if let Some(saved) = restore {
                col.restore_width(saved);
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
                if let Some(saved) = col.split_group.and_then(|g| g.pre_split) {
                    col.restore_width(saved);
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
            col.full_width = false;
            col.width = width;
            col.preset = matched_preset;
        }
    }

    /// Make column `c` active, remembering the one focus came from.
    fn set_active(&mut self, c: usize) {
        if c != self.active {
            self.came_from = Some(self.active);
            self.prev_on_removal = None;
        }
        self.active = c;
    }

    /// The column and pane index of `id`.
    #[must_use]
    pub fn find(&self, id: WindowId) -> Option<(usize, usize)> {
        self.columns
            .iter()
            .enumerate()
            .find_map(|(c, col)| col.panes.iter().position(|p| p.id == id).map(|p| (c, p)))
    }

    /// The active column's active pane.
    #[must_use]
    pub fn active_pane(&self) -> Option<WindowId> {
        self.columns.get(self.active)?.active_window()
    }

    // --- edits ---

    /// A new column of `id` at `width`, at index `at` (default: right of the active column);
    /// `activate` makes it the active column (remembering the one it was opened from). Its
    /// index.
    pub fn add_column(
        &mut self,
        id: WindowId,
        width: ColumnWidth,
        at: Option<usize>,
        activate: bool,
    ) -> usize {
        let len = self.columns.len();
        let idx = at
            .unwrap_or(if len == 0 { 0 } else { self.active + 1 })
            .min(len);
        self.columns.insert(idx, Column::of(id, width));
        if len == 0 {
            self.active = 0;
            self.prev_on_removal = None;
            self.came_from = None;
        } else if activate {
            let from = if self.active >= idx {
                self.active + 1
            } else {
                self.active
            };
            self.prev_on_removal = Some(from);
            self.came_from = Some(from);
            self.active = idx;
        } else if !activate {
            if idx <= self.active {
                self.active += 1;
            }
            if let Some(prev) = &mut self.prev_on_removal {
                if idx <= *prev {
                    *prev += 1;
                }
            }
            if let Some(cf) = &mut self.came_from {
                if idx <= *cf {
                    *cf += 1;
                }
            }
        }
        idx
    }

    /// `id` into column `column` at pane index `at` (default: the end); `activate` makes it the
    /// column's active pane and the column the active one. With no such column, a new column at
    /// the end.
    pub fn add_pane(&mut self, column: usize, at: Option<usize>, id: WindowId, activate: bool) {
        if column >= self.columns.len() {
            self.add_column(id, self.default_width, Some(self.columns.len()), activate);
            return;
        }
        let col = &mut self.columns[column];
        let at = at.unwrap_or(col.panes.len()).min(col.panes.len());
        col.panes.insert(
            at,
            Pane {
                id,
                height: PaneHeight::Auto(1.0),
            },
        );
        if activate {
            col.active = at;
            self.set_active(column);
        } else if at <= col.active && col.panes.len() > 1 {
            col.active += 1;
        }
    }

    /// Take `id` out; a column left empty goes. Whether it was here.
    ///
    /// The column's next pane becomes active (the previous one when it was the last). An active
    /// column that goes gives way to the column it was opened from, else to the one now at its
    /// index (its right neighbour), else to its left neighbour.
    pub fn remove(&mut self, id: WindowId) -> bool {
        let Some((c, p)) = self.find(id) else {
            return false;
        };
        let col = &mut self.columns[c];
        col.panes.remove(p);
        if !col.panes.is_empty() {
            if p < col.active || col.active >= col.panes.len() {
                col.active = col.active.saturating_sub(1);
            }
            if col.panes.len() == 1 {
                col.panes[0].height = PaneHeight::Auto(1.0);
            }
            return true;
        }
        let removed_col = self.columns.remove(c);
        // Record surviving peers of a vertical-split group BEFORE rebalancing dissolves it so
        // closing a split column keeps focus inside its split group instead of jumping out onto
        // an off-screen right neighbor.
        let (split_peers, split_peer_focus) = if let Some(group) = removed_col.split_group {
            let peers: Vec<usize> = self
                .columns
                .iter()
                .enumerate()
                .filter_map(|(i, col)| {
                    col.split_group
                        .filter(|g| g.group_id == group.group_id)
                        .map(|_| i)
                })
                .collect();
            let nearest_peer = peers
                .iter()
                .copied()
                .rev()
                .find(|&i| i < c)
                .or_else(|| peers.iter().copied().find(|&i| i >= c));
            self.rebalance_split_group_after_removal(group);
            (peers, nearest_peer)
        } else {
            (Vec::new(), None)
        };
        // Option A reflow: closing any column expands remaining under-filled columns
        // proportionally to 100% of usable width (1 survivor -> 100%, zero orphaned halves).
        self.reflow_proportions_to_fill();
        let prev = self.prev_on_removal.take();
        self.came_from = None;
        if self.columns.is_empty() {
            self.active = 0;
        } else if c == self.active {
            let prev_target = prev
                .filter(|&p| p != c)
                .map(|p| if p > c { p - 1 } else { p })
                .filter(|&t| t < self.columns.len());
            self.active = if let Some(peer) = split_peer_focus {
                prev_target
                    .filter(|t| split_peers.contains(t))
                    .unwrap_or(peer)
            } else {
                prev_target.unwrap_or_else(|| c.min(self.columns.len() - 1))
            };
        } else {
            if c < self.active {
                self.active -= 1;
            }
            self.prev_on_removal = match prev {
                Some(p) if p == c => None,
                Some(p) if p > c && p - 1 < self.columns.len() => Some(p - 1),
                Some(p) if p < self.columns.len() => Some(p),
                _ => None,
            };
        }
        true
    }

    /// The active pane alone in its column joins the end of the column on `side`; one of several
    /// leaves as a new column on `side` of its own, at its column's width. The pane stays active
    /// either way. Whether anything moved.
    pub fn consume_or_expel(&mut self, side: Side) -> bool {
        let c = self.active;
        let Some(col) = self.columns.get(c) else {
            return false;
        };
        if col.panes.len() == 1 {
            let target = match side {
                Side::Left if c > 0 => c - 1,
                Side::Right if c + 1 < self.columns.len() => c + 1,
                _ => return false,
            };
            self.dissolve_column_split_group(c);
            self.dissolve_column_split_group(target);
            let removed_w = self.columns[c].width;
            let removed_fw = self.columns[c].full_width;
            let mut pane = self.columns.remove(c).panes.remove(0);
            pane.height = PaneHeight::Auto(1.0);
            let target = if target > c { target - 1 } else { target };
            let into_w = self.columns[target].width;
            let into_fw = self.columns[target].full_width;
            if let (false, false, ColumnWidth::Proportion(pc), ColumnWidth::Proportion(pt)) =
                (removed_fw, into_fw, removed_w, into_w)
            {
                let combined = (pc + pt).min(1.0);
                let preset = self.match_width_preset(combined);
                let into = &mut self.columns[target];
                into.width = ColumnWidth::Proportion(combined);
                into.preset = preset;
            }
            let into = &mut self.columns[target];
            into.split_group = None;
            into.panes.push(pane);
            into.active = into.panes.len() - 1;
            self.active = target;
            self.prev_on_removal = None;
            self.came_from = None;
            self.reflow_proportions_to_fill();
            return true;
        }
        self.dissolve_column_split_group(c);
        let col_w = self.columns[c].width;
        let split = self.split_expelled_column_width(c);
        let new_width = split
            .map(|(p, _)| ColumnWidth::Proportion(p))
            .unwrap_or(col_w);
        let new_preset = split.and_then(|(_, preset)| preset);
        let p = self.columns[c].active;
        let col = &mut self.columns[c];
        col.split_group = None;
        if let Some((sp, _)) = split {
            col.width = ColumnWidth::Proportion(sp);
            col.full_width = false;
            col.preset = new_preset;
        }
        let pane = col.panes.remove(p);
        if col.active >= col.panes.len() {
            col.active = col.panes.len() - 1;
        }
        if col.panes.len() == 1 {
            col.panes[0].height = PaneHeight::Auto(1.0);
        }
        let at = match side {
            Side::Left => c,
            Side::Right => c + 1,
        };
        let mut added = Column::of(pane.id, new_width);
        added.preset = new_preset;
        self.columns.insert(at, added);
        self.active = at;
        self.prev_on_removal = None;
        self.came_from = None;
        true
    }

    /// Pivot-rotate the active tiled window on `side` (`Mod+[` / `Mod+]`).
    ///
    /// - Alone in column `c` with a neighbor on `side`: stacks vertically into that neighbor
    ///   (`Side::Left`: appended below `[A | W] -> [A / W]`; `Side::Right`: inserted on top
    ///   `[W | B] -> [W / B]`), combining widths to fill 100%.
    /// - Stacked in a multi-pane column `c`: pivots out to a new column immediately on `side`
    ///   (`[A / W] -> [W | A]` on `Left`; `[W / B] -> [B | W]` on `Right`), dividing width cleanly.
    /// - Alone at the outer edge on `side`: returns [`PivotOutcome::AtEdge`] so [`crate::WmState`]
    ///   can move the window into the adjacent grid viewport.
    pub fn pivot_window(&mut self, side: Side, input: LayoutInput) -> PivotOutcome {
        let c = self.active;
        let Some(col) = self.columns.get(c) else {
            return PivotOutcome::NoOp;
        };
        if col.panes.len() == 1 {
            let target = match side {
                Side::Left if c > 0 => c - 1,
                Side::Right if c + 1 < self.columns.len() => c + 1,
                _ => return PivotOutcome::AtEdge(side),
            };
            self.dissolve_column_split_group(c);
            self.dissolve_column_split_group(target);
            let w_c = self.columns[c].width;
            let fw_c = self.columns[c].full_width;
            let w_t = self.columns[target].width;
            let fw_t = self.columns[target].full_width;
            let mut pane = self.columns.remove(c).panes.remove(0);
            pane.height = PaneHeight::Auto(1.0);
            let target = if target > c { target - 1 } else { target };
            let into = &mut self.columns[target];
            into.split_group = None;
            into.display = Display::Normal;
            if into.panes.len() == 1 {
                into.panes[0].height = PaneHeight::Auto(1.0);
            }
            match side {
                Side::Left => {
                    into.panes.push(pane);
                    into.active = into.panes.len() - 1;
                }
                Side::Right => {
                    into.panes.insert(0, pane);
                    into.active = 0;
                }
            }
            if let (false, false, ColumnWidth::Proportion(pc), ColumnWidth::Proportion(pt)) =
                (fw_c, fw_t, w_c, w_t)
            {
                let combined = (pc + pt).min(1.0);
                let preset = self.match_width_preset(combined);
                let into = &mut self.columns[target];
                into.width = ColumnWidth::Proportion(combined);
                into.preset = preset;
            }
            self.active = target;
            self.prev_on_removal = None;
            self.came_from = None;
            self.reflow_to_fill(input);
            return PivotOutcome::Pivoted;
        }

        // Stacked in multi-window column `c`: expel active pane to a new column on `side`.
        self.dissolve_column_split_group(c);
        let work = work_of(input.working_area.width, input.pad);
        let cur_prop = if self.columns[c].full_width {
            1.0
        } else {
            match self.columns[c].width {
                ColumnWidth::Proportion(pr) => pr,
                ColumnWidth::Fixed(px) => (px + input.gap) / (work + input.gap),
            }
        };
        let p = self.columns[c].active;
        let pane = self.columns[c].panes.remove(p);
        if self.columns[c].active >= self.columns[c].panes.len() {
            self.columns[c].active = self.columns[c].panes.len() - 1;
        }
        if self.columns[c].panes.len() == 1 {
            self.columns[c].panes[0].height = PaneHeight::Auto(1.0);
            self.columns[c].display = Display::Normal;
        }
        let at = match side {
            Side::Left => c,
            Side::Right => c + 1,
        };
        let half_prop = cur_prop * 0.5;
        if share(work, input.gap, half_prop) >= MIN_SPLIT_COL_PX {
            let preset = self.match_width_preset(half_prop);
            let half_w = ColumnWidth::Proportion(half_prop);
            let rem = &mut self.columns[c];
            rem.width = half_w;
            rem.full_width = false;
            rem.preset = preset;
            rem.split_group = None;
            let mut added = Column::of(pane.id, half_w);
            added.preset = preset;
            self.columns.insert(at, added);
        } else {
            let next_count = self.columns.len() + 1;
            let eq_prop = 1.0 / next_count as f32;
            if share(work, input.gap, eq_prop) >= MIN_SPLIT_COL_PX {
                let preset = self.match_width_preset(eq_prop);
                let eq_w = ColumnWidth::Proportion(eq_prop);
                let mut added = Column::of(pane.id, eq_w);
                added.preset = preset;
                self.columns.insert(at, added);
                for col in &mut self.columns {
                    col.width = eq_w;
                    col.full_width = false;
                    col.preset = preset;
                    col.split_group = None;
                }
            } else {
                let floor_w = ColumnWidth::Fixed(MIN_SPLIT_COL_PX.min(work));
                self.columns.insert(at, Column::of(pane.id, floor_w));
            }
        }
        self.active = at;
        self.prev_on_removal = None;
        self.came_from = None;
        PivotOutcome::Pivoted
    }

    /// The right neighbour's first pane joins the end of the active column (the neighbour goes
    /// when that was its last). The active pane stays active. Whether anything moved.
    #[cfg(test)]
    pub(crate) fn consume_into_column(&mut self) -> bool {
        let c = self.active;
        if c + 1 >= self.columns.len() {
            return false;
        }
        let right = &mut self.columns[c + 1];
        right.split_group = None;
        let mut pane = right.panes.remove(0);
        if right.panes.is_empty() {
            let removed = c + 1;
            self.columns.remove(removed);
            self.came_from = None;
            self.prev_on_removal = match self.prev_on_removal {
                Some(p) if p == removed => None,
                Some(p) if p > removed => Some(p - 1),
                other => other,
            };
        } else if right.active > 0 {
            right.active -= 1;
        }
        pane.height = PaneHeight::Auto(1.0);
        self.columns[c].split_group = None;
        self.columns[c].panes.push(pane);
        true
    }

    /// The active column's last pane leaves as a new column right of it, at its width. The active
    /// column stays active. Whether anything moved.
    #[cfg(test)]
    pub(crate) fn expel_from_column(&mut self) -> bool {
        let c = self.active;
        let Some(col) = self.columns.get_mut(c) else {
            return false;
        };
        if col.panes.len() < 2 {
            return false;
        }
        col.split_group = None;
        let Some(pane) = col.panes.pop() else {
            return false;
        };
        if col.active >= col.panes.len() {
            col.active = col.panes.len() - 1;
        }
        let width = col.width;
        let inserted = c + 1;
        self.columns.insert(inserted, Column::of(pane.id, width));
        self.came_from = None;
        if let Some(p) = &mut self.prev_on_removal {
            if inserted <= *p {
                *p += 1;
            }
        }
        true
    }

    /// `id` alone in its own column: a pane of a stacked multi-pane column leaves as a new column
    /// right of it, at its width, and becomes active (a tabbed column keeps it, as one tab is
    /// shown whole anyway). Whether anything moved.
    pub fn isolate(&mut self, id: WindowId) -> bool {
        let Some((c, p)) = self.find(id) else {
            return false;
        };
        if self.columns[c].panes.len() < 2 || self.columns[c].display == Display::Tabbed {
            return false;
        }
        self.dissolve_column_split_group(c);
        let col_w = self.columns[c].width;
        let split = self.split_expelled_column_width(c);
        let new_width = split
            .map(|(p, _)| ColumnWidth::Proportion(p))
            .unwrap_or(col_w);
        let new_preset = split.and_then(|(_, preset)| preset);
        let col = &mut self.columns[c];
        col.split_group = None;
        if let Some((sp, _)) = split {
            col.width = ColumnWidth::Proportion(sp);
            col.full_width = false;
            col.preset = new_preset;
        }
        let pane = col.panes.remove(p);
        if p < col.active || col.active >= col.panes.len() {
            col.active = col.active.saturating_sub(1);
        }
        if col.panes.len() == 1 {
            col.panes[0].height = PaneHeight::Auto(1.0);
        }
        let mut added = Column::of(pane.id, new_width);
        added.preset = new_preset;
        self.columns.insert(c + 1, added);
        if self.active > c {
            self.active += 1;
        }
        self.set_active(c + 1);
        true
    }

    /// The active column one place to `side`; at the end, nothing (no wrap). Whether it moved.
    pub fn move_column(&mut self, side: Side) -> bool {
        let c = self.active;
        let to = match side {
            Side::Left if c > 0 => c - 1,
            Side::Right if c + 1 < self.columns.len() => c + 1,
            _ => return false,
        };
        self.dissolve_column_split_group(c);
        self.dissolve_column_split_group(to);
        self.columns.swap(c, to);
        self.active = to;
        self.prev_on_removal = None;
        self.came_from = None;
        true
    }

    /// The active column to index `to` (clamped to the last).
    #[cfg(test)]
    pub(crate) fn move_column_to(&mut self, to: usize) {
        if self.columns.is_empty() {
            return;
        }
        let to = to.min(self.columns.len() - 1);
        let mut col = self.columns.remove(self.active);
        col.split_group = None;
        self.columns.insert(to, col);
        self.active = to;
        self.prev_on_removal = None;
        self.came_from = None;
    }

    /// The active pane one place up (`up`) or down in its column; at the end, nothing. Whether it
    /// moved.
    pub fn move_pane(&mut self, up: bool) -> bool {
        let Some(col) = self.columns.get_mut(self.active) else {
            return false;
        };
        let p = col.active;
        let to = if up && p > 0 {
            p - 1
        } else if !up && p + 1 < col.panes.len() {
            p + 1
        } else {
            return false;
        };
        col.panes.swap(p, to);
        col.active = to;
        true
    }

    /// `id` in at `at`, and active: a new column (at the default width) or into a column.
    pub fn insert_at(&mut self, id: WindowId, at: InsertPosition) {
        match at {
            InsertPosition::NewColumn(i) => {
                self.add_column(id, self.default_width, Some(i), true);
            }
            InsertPosition::InColumn { column, pane } => {
                self.add_pane(column, Some(pane), id, true);
            }
        }
    }

    // --- focus ---

    /// The column on `side` becomes active; at the end, nothing. Whether it moved.
    pub fn focus_column(&mut self, side: Side) -> bool {
        let to = match side {
            Side::Left if self.active > 0 => self.active - 1,
            Side::Right if self.active + 1 < self.columns.len() => self.active + 1,
            _ => return false,
        };
        self.set_active(to);
        true
    }

    /// The first column becomes active.
    pub fn focus_column_first(&mut self) {
        self.set_active(0);
    }

    /// The last column becomes active.
    pub fn focus_column_last(&mut self) {
        self.set_active(self.columns.len().saturating_sub(1));
    }

    /// The pane above (`up`) or below in the active column (the neighbouring tab, tabbed); at the
    /// column's end, nothing (the WM crosses to the workspace above or below). Whether it moved.
    pub fn focus_pane(&mut self, up: bool) -> bool {
        let Some(col) = self.columns.get_mut(self.active) else {
            return false;
        };
        if up && col.active > 0 {
            col.active -= 1;
        } else if !up && col.active + 1 < col.panes.len() {
            col.active += 1;
        } else {
            return false;
        }
        true
    }

    /// `id` and its column active. Whether it is here.
    pub fn focus(&mut self, id: WindowId) -> bool {
        let Some((c, p)) = self.find(id) else {
            return false;
        };
        self.set_active(c);
        self.columns[c].active = p;
        true
    }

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

    /// All window IDs in `left_col` and `left_col + 1` whose width is coupled to that vertical seam.
    #[must_use]
    pub fn column_seam_windows(&self, left_col: usize) -> Vec<WindowId> {
        if left_col + 1 >= self.columns.len() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(
            self.columns[left_col].panes.len() + self.columns[left_col + 1].panes.len(),
        );
        out.extend(self.columns[left_col].panes.iter().map(|p| p.id));
        out.extend(self.columns[left_col + 1].panes.iter().map(|p| p.id));
        out
    }

    /// The two stacked window IDs (`top_idx` and `top_idx + 1`) in column `col_idx` coupled to
    /// that horizontal seam (empty if `col_idx` is out of range, tabbed, or `top_idx + 1` is absent).
    #[must_use]
    pub fn stack_seam_windows(&self, col_idx: usize, top_idx: usize) -> Vec<WindowId> {
        let Some(col) = self.columns.get(col_idx) else {
            return Vec::new();
        };
        if col.display == Display::Tabbed || top_idx + 1 >= col.panes.len() {
            return Vec::new();
        }
        vec![col.panes[top_idx].id, col.panes[top_idx + 1].id]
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
        let wa = input.working_area;
        if wa.width <= 0.0 || wa.height <= 0.0 || self.columns.is_empty() {
            return Vec::new();
        }
        let gap = input.gap;
        let pad = input.pad;
        let work_h = work_of(wa.height, pad);
        let band = gap.max(SPLIT_GUTTER_MIN_BAND_PX);
        let half_band = band * 0.5;
        let spans = self.column_spans(wa.width, gap, pad);
        let mut out = Vec::new();

        // Vertical seams between adjacent columns (emitted first so vertical seams win T-junctions).
        for (i, &(x, w)) in spans.iter().enumerate().take(spans.len().saturating_sub(1)) {
            let mid_x = wa.x + (x + w + gap * 0.5) - view_offset;
            if mid_x + half_band < wa.x || mid_x - half_band > wa.right() {
                continue;
            }
            out.push(SplitGutter {
                orientation: GutterOrientation::Vertical,
                col: i,
                row: None,
                rect: Rect2D::new(mid_x - half_band, wa.y + pad, band, work_h),
            });
        }

        // Horizontal seams between stacked panes inside non-tabbed multi-pane columns.
        for (c, (col, &(x, w))) in self.columns.iter().zip(&spans).enumerate() {
            if col.display == Display::Tabbed || col.panes.len() < 2 {
                continue;
            }
            let col_x0 = wa.x + x - view_offset;
            let vis_x0 = col_x0.max(wa.x);
            let vis_x1 = (col_x0 + w).min(wa.right());
            if vis_x1 <= vis_x0 {
                continue;
            }
            let heights = PaneHeightLayout::for_column(col, work_h, gap, &self.height_presets);
            let mut y = pad;
            let last_seam = col.panes.len() - 1;
            for (p, pane) in col.panes.iter().enumerate().take(last_seam) {
                let h = heights.height_at(p, pane);
                let mid_y = wa.y + y + h + gap * 0.5;
                out.push(SplitGutter {
                    orientation: GutterOrientation::Horizontal,
                    col: c,
                    row: Some(p),
                    rect: Rect2D::new(vis_x0, mid_y - half_band, vis_x1 - vis_x0, band),
                });
                y += h + gap;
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
        let wa = input.working_area;
        if wa.width <= 0.0 || wa.height <= 0.0 || self.columns.is_empty() {
            return None;
        }
        let gap = input.gap;
        let pad = input.pad;
        let work_w = work_of(wa.width, pad);
        let work_h = work_of(wa.height, pad);
        let band = gap.max(SPLIT_GUTTER_MIN_BAND_PX);
        let half_band = band * 0.5;

        // Pass 1: vertical seams between adjacent columns (checked first so vertical wins ties).
        if self.columns.len() > 1 && screen_px.y >= wa.y + pad && screen_px.y <= wa.y + pad + work_h
        {
            let mut x = pad;
            for (i, col) in self.columns.iter().enumerate().take(self.columns.len() - 1) {
                let w = column_width(col, work_w, gap);
                let mid_x = wa.x + (x + w + gap * 0.5) - view_offset;
                if mid_x + half_band >= wa.x && mid_x - half_band <= wa.right() {
                    let rect = Rect2D::new(mid_x - half_band, wa.y + pad, band, work_h);
                    if rect.contains(screen_px) {
                        return Some(SplitGutter {
                            orientation: GutterOrientation::Vertical,
                            col: i,
                            row: None,
                            rect,
                        });
                    }
                }
                x += w + gap;
            }
        }

        // Pass 2: horizontal seams inside the column containing `screen_px.x`.
        let mut x = pad;
        for (c, col) in self.columns.iter().enumerate() {
            let w = column_width(col, work_w, gap);
            let col_x0 = wa.x + x - view_offset;
            x += w + gap;
            if col.display == Display::Tabbed || col.panes.len() < 2 {
                continue;
            }
            let vis_x0 = col_x0.max(wa.x);
            let vis_x1 = (col_x0 + w).min(wa.right());
            if vis_x1 <= vis_x0 || screen_px.x < vis_x0 || screen_px.x > vis_x1 {
                continue;
            }
            let heights = PaneHeightLayout::for_column(col, work_h, gap, &self.height_presets);
            let mut y = pad;
            let last_seam = col.panes.len() - 1;
            for (p, pane) in col.panes.iter().enumerate().take(last_seam) {
                let h = heights.height_at(p, pane);
                let mid_y = wa.y + y + h + gap * 0.5;
                let rect = Rect2D::new(vis_x0, mid_y - half_band, vis_x1 - vis_x0, band);
                if rect.contains(screen_px) {
                    return Some(SplitGutter {
                        orientation: GutterOrientation::Horizontal,
                        col: c,
                        row: Some(p),
                        rect,
                    });
                }
                y += h + gap;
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

    // --- geometry ---

    /// Each column's left edge and width (strip x) for a view `view_w` wide.
    #[must_use]
    pub fn column_spans(&self, view_w: f32, gap: f32, pad: f32) -> Vec<(f32, f32)> {
        let work = work_of(view_w, pad);
        let mut x = pad;
        self.columns
            .iter()
            .map(|col| {
                let w = column_width(col, work, gap);
                let span = (x, w);
                x += w + gap;
                span
            })
            .collect()
    }

    /// Every pane's rect in strip coordinates for a view of `view` (w, h), with whether it is
    /// drawn and its tab info: columns side by side from `pad`, `gap` apart; panes down each
    /// column. A tabbed column's inactive panes come back `shown: false` with the active pane's
    /// rect (they take no room).
    #[must_use]
    pub fn place(&self, view: (f32, f32), gap: f32, pad: f32) -> Vec<PlacedPane> {
        let work_w = work_of(view.0, pad);
        let work_h = work_of(view.1, pad);
        let pane_count: usize = self.columns.iter().map(|c| c.panes.len()).sum();
        let mut out = Vec::with_capacity(pane_count);
        let mut x = pad;
        for col in &self.columns {
            let w = column_width(col, work_w, gap);
            if col.display == Display::Tabbed {
                let rect = Rect2D::new(x, pad, w, work_h);
                let tabs = Some((col.active, col.panes.len()));
                for (i, pane) in col.panes.iter().enumerate() {
                    out.push(PlacedPane {
                        id: pane.id,
                        rect,
                        shown: i == col.active,
                        tab_info: tabs,
                    });
                }
            } else {
                let heights = PaneHeightLayout::for_column(col, work_h, gap, &self.height_presets);
                let mut y = pad;
                for (i, pane) in col.panes.iter().enumerate() {
                    let h = heights.height_at(i, pane);
                    out.push(PlacedPane {
                        id: pane.id,
                        rect: Rect2D::new(x, y, w, h),
                        shown: true,
                        tab_info: None,
                    });
                    y += h + gap;
                }
            }
            x += w + gap;
        }
        out
    }

    /// The strip's whole width: every column, the gaps between, and `pad` at each end.
    #[must_use]
    pub fn strip_width(&self, view_w: f32, gap: f32, pad: f32) -> f32 {
        if self.columns.is_empty() {
            return 2.0 * pad;
        }
        let work = work_of(view_w, pad);
        let mut x = pad;
        let mut last_end = pad;
        for col in &self.columns {
            let w = column_width(col, work, gap);
            last_end = x + w;
            x += w + gap;
        }
        last_end + pad
    }

    /// Where the view's left edge goes (strip x) to show the active column by `centering`, from
    /// the view's left edge `now`.
    ///
    /// Fit: a column as wide as the view (with `pad`) or wider is left-aligned; a narrower one
    /// already in view (`min(pad, slack / 2)` clear of the edges) leaves the view where it is
    /// (clamped within `[0, max_offset]` so closing or moving columns never leaves stale overhang),
    /// else the nearer edge is brought into view. Centring puts the column in the middle.
    /// [`Centering::OnOverflow`] fits when the column focus came from ([`Self::came_from`]) and
    /// the active one both fit in the view, else centres clamped within `[0, max_offset]`.
    #[must_use]
    pub fn view_x_target(
        &self,
        view_w: f32,
        gap: f32,
        pad: f32,
        centering: Centering,
        now: f32,
    ) -> f32 {
        if self.active >= self.columns.len() {
            return 0.0;
        }
        let work = work_of(view_w, pad);
        let mut x_cur = pad;
        let mut active_span = (0.0_f32, 0.0_f32);
        let mut came_from_span = None;
        let mut last_end = pad;
        for (i, col) in self.columns.iter().enumerate() {
            let w = column_width(col, work, gap);
            if i == self.active {
                active_span = (x_cur, w);
            }
            if self.came_from == Some(i) && i != self.active {
                came_from_span = Some((x_cur, w));
            }
            last_end = x_cur + w;
            x_cur += w + gap;
        }
        let (x, w) = active_span;
        let strip_w = last_end + pad;
        let max_offset = (strip_w - view_w).max(0.0);
        if w + 2.0 * pad >= view_w {
            return (x - pad).clamp(0.0, max_offset);
        }
        let margin = pad.min((view_w - w) / 2.0);
        let centre = x + w / 2.0 - view_w / 2.0;
        let clamped_now = now.clamp(0.0, max_offset);
        let fit = || {
            if x - margin >= clamped_now - VIEW_FIT_EPS
                && x + w + margin <= clamped_now + view_w + VIEW_FIT_EPS
            {
                clamped_now
            } else if x < clamped_now {
                (x - margin).clamp(0.0, max_offset)
            } else {
                (x + w + margin - view_w).clamp(0.0, max_offset)
            }
        };
        match centering {
            Centering::Never => fit(),
            Centering::Always => centre,
            Centering::OnOverflow => {
                let both_fit = came_from_span.is_none_or(|(cx, cw)| {
                    let left = cx.min(x);
                    let right = (cx + cw).max(x + w);
                    right - left + 2.0 * margin <= view_w + VIEW_FIT_EPS
                });
                if both_fit {
                    fit()
                } else {
                    centre.clamp(0.0, max_offset)
                }
            }
        }
    }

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
    fn preview_drag_hint_parts(
        &self,
        dragged: Option<WindowId>,
        point: Vec2,
        view: (f32, f32),
        gap: f32,
        pad: f32,
    ) -> (InsertPosition, Rect2D) {
        let dragged_pos = dragged.and_then(|id| self.find(id));
        let (remove_col, skip_pane) = match dragged_pos {
            Some((c, _)) if self.columns[c].panes.len() <= 1 => (Some(c), None),
            Some((c, p)) => (None, Some((c, p))),
            None => (None, None),
        };
        let n_preview = self.columns.len() - usize::from(remove_col.is_some());
        if n_preview == 0 {
            return (
                InsertPosition::NewColumn(0),
                Rect2D::new(pad, pad, work_of(view.0, pad), work_of(view.1, pad)),
            );
        }

        const STACK_CAP: usize = 16;
        let fill_cols = |buf: &mut [PreviewCol]| {
            let mut dst = 0usize;
            for (i, col) in self.columns.iter().enumerate() {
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
                preview_after_remove_col(buf, self.columns[rc].split_group);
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
            self.eval_drag_hint_on_cols(slice, skip_pane, point, view, gap, pad)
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
            self.eval_drag_hint_on_cols(&heap, skip_pane, point, view, gap, pad)
        }
    }

    fn eval_drag_hint_on_cols(
        &self,
        cols: &[PreviewCol],
        skip_pane: Option<(usize, usize)>,
        point: Vec2,
        view: (f32, f32),
        gap: f32,
        pad: f32,
    ) -> (InsertPosition, Rect2D) {
        let work_w = work_of(view.0, pad);
        let work_h = work_of(view.1, pad);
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
        let orig_col = &self.columns[orig_idx];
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
                &self.height_presets,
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

impl LayoutEngine for StripLayout {
    fn mode(&self) -> LayoutMode {
        LayoutMode::Strip
    }

    fn insert_window(&mut self, id: WindowId, near: Option<WindowId>, activate: bool) {
        if self.find(id).is_some() {
            if activate {
                self.focus(id);
            }
            return;
        }
        let width = if self.columns.is_empty() {
            ColumnWidth::Proportion(1.0)
        } else {
            self.default_width
        };
        let at = near.and_then(|n| self.find(n)).map(|(c, _)| c + 1);
        self.add_column(id, width, at, activate);
    }

    fn insert_split_window(
        &mut self,
        id: WindowId,
        near: Option<WindowId>,
        split: SplitPlacement,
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
        match split {
            SplitPlacement::Default | SplitPlacement::Vertical => {
                let target_col = near
                    .and_then(|n| self.find(n))
                    .map(|(c, _)| c)
                    .or_else(|| (!self.columns.is_empty()).then_some(self.active));
                let insert_at = target_col.map(|c| c + 1);
                self.insert_column_into_viewport(
                    id,
                    target_col,
                    insert_at,
                    input,
                    current_view_offset,
                    activate,
                );
            }
            SplitPlacement::Horizontal => {
                let target = near.and_then(|n| self.find(n)).or_else(|| {
                    self.columns
                        .get(self.active)
                        .map(|col| (self.active, col.active))
                });
                let Some((c, p)) = target else {
                    let idx = self.add_column(id, ColumnWidth::Proportion(1.0), Some(0), activate);
                    self.columns[idx].preset = self.match_width_preset(1.0);
                    return;
                };
                if self.columns[c].display == Display::Tabbed {
                    self.columns[c].display = Display::Normal;
                }
                let work_h = work_of(input.working_area.height, input.pad);
                let reset_focused_height = if self.columns[c].panes.len() == 1 {
                    true
                } else {
                    let heights =
                        pane_heights(&self.columns[c], work_h, input.gap, &self.height_presets);
                    !matches!(self.columns[c].panes[p].height, PaneHeight::Auto(_))
                        && heights.get(p).copied().unwrap_or(0.0) >= work_h * 0.85
                };
                if reset_focused_height {
                    self.columns[c].panes[p].height = PaneHeight::Auto(1.0);
                }
                self.add_pane(c, Some(p + 1), id, activate);
            }
        }
    }

    fn insert_at_edge(
        &mut self,
        id: WindowId,
        edge: Side,
        input: LayoutInput,
        current_view_offset: f32,
        activate: bool,
    ) {
        if self.columns.is_empty() {
            self.insert_column_into_viewport(
                id,
                None,
                Some(0),
                input,
                current_view_offset,
                activate,
            );
            return;
        }
        let (anchor, at) = match edge {
            Side::Left => (0, 0),
            Side::Right => (self.columns.len() - 1, self.columns.len()),
        };
        self.insert_column_into_viewport(
            id,
            Some(anchor),
            Some(at),
            input,
            current_view_offset,
            activate,
        );
    }

    fn remove_window(&mut self, id: WindowId) -> bool {
        self.remove(id)
    }

    fn reflow_to_fill(&mut self, input: LayoutInput) {
        StripLayout::reflow_to_fill(self, input);
    }

    fn focus_window(&mut self, id: WindowId) -> bool {
        self.focus(id)
    }

    fn active_window(&self) -> Option<WindowId> {
        self.active_pane()
    }

    fn focus_dir(&mut self, dir: Direction) -> FocusResult {
        if self.columns.is_empty() {
            return FocusResult::Empty;
        }
        let moved = match dir {
            Direction::Left => self.focus_column(Side::Left),
            Direction::Right => self.focus_column(Side::Right),
            Direction::Up => self.focus_pane(true),
            Direction::Down => self.focus_pane(false),
        };
        match (moved, self.active_pane()) {
            (true, Some(id)) => FocusResult::Moved(id),
            _ => FocusResult::AtEdge(dir),
        }
    }

    fn focus_first(&mut self) -> Option<WindowId> {
        if self.columns.is_empty() {
            return None;
        }
        self.focus_column_first();
        self.active_pane()
    }

    fn focus_last(&mut self) -> Option<WindowId> {
        if self.columns.is_empty() {
            return None;
        }
        self.focus_column_last();
        self.active_pane()
    }

    fn move_dir(&mut self, dir: Direction) -> bool {
        match dir {
            Direction::Left => self.move_column(Side::Left),
            Direction::Right => self.move_column(Side::Right),
            Direction::Up => self.move_pane(true),
            Direction::Down => self.move_pane(false),
        }
    }

    fn consume_or_expel(&mut self, side: Side) -> bool {
        Self::consume_or_expel(self, side)
    }

    fn pivot_window(&mut self, side: Side, input: LayoutInput) -> PivotOutcome {
        Self::pivot_window(self, side, input)
    }

    fn resize_column_seam(&mut self, left_col: usize, delta_px: f32, input: LayoutInput) -> bool {
        Self::resize_column_seam(self, left_col, delta_px, input)
    }

    fn resize_stack_seam(
        &mut self,
        col: usize,
        top_idx: usize,
        delta_px: f32,
        input: LayoutInput,
    ) -> bool {
        Self::resize_stack_seam(self, col, top_idx, delta_px, input)
    }

    fn column_seam_windows(&self, left_col: usize) -> Vec<WindowId> {
        Self::column_seam_windows(self, left_col)
    }

    fn stack_seam_windows(&self, col: usize, top_idx: usize) -> Vec<WindowId> {
        Self::stack_seam_windows(self, col, top_idx)
    }

    fn resize_focused_coupled(&mut self, dx_px: f32, dy_px: f32, input: LayoutInput) -> bool {
        Self::resize_focused_coupled(self, dx_px, dy_px, input)
    }

    fn equalize_splits(&mut self, input: LayoutInput) -> bool {
        Self::equalize_splits(self, input)
    }

    fn split_gutters(&self, input: LayoutInput, view_offset: f32) -> Vec<SplitGutter> {
        Self::split_gutters(self, input, view_offset)
    }

    fn hit_test_split_gutter(
        &self,
        input: LayoutInput,
        view_offset: f32,
        screen_px: Vec2,
    ) -> Option<SplitGutter> {
        Self::hit_test_split_gutter(self, input, view_offset, screen_px)
    }

    fn cycle_width_preset(&mut self, forward: bool, input: LayoutInput) -> bool {
        self.cycle_width(forward, input.working_area.width, input.gap, input.pad)
    }

    fn cycle_height_preset(&mut self, forward: bool, input: LayoutInput) -> bool {
        self.cycle_height(forward, input.working_area.height, input.gap, input.pad)
    }

    fn toggle_full_width(&mut self) -> bool {
        if self.active >= self.columns.len() {
            return false;
        }
        self.dissolve_column_split_group(self.active);
        let col = &mut self.columns[self.active];
        col.full_width = !col.full_width;
        col.split_group = None;
        if !col.full_width {
            self.reflow_proportions_to_fill();
        }
        true
    }

    fn is_window_full_width(&self, id: WindowId) -> bool {
        self.columns
            .iter()
            .find(|c| c.panes.iter().any(|w| w.id == id))
            .is_some_and(|c| c.full_width)
    }

    fn set_window_full_width(&mut self, id: WindowId, full: bool) -> bool {
        let Some(idx) = self
            .columns
            .iter()
            .position(|c| c.panes.iter().any(|w| w.id == id))
        else {
            return false;
        };
        if self.columns[idx].full_width == full {
            return false;
        }
        self.dissolve_column_split_group(idx);
        let col = &mut self.columns[idx];
        col.full_width = full;
        col.split_group = None;
        if !full {
            self.reflow_proportions_to_fill();
        }
        true
    }

    fn toggle_tabbed(&mut self) -> bool {
        let Some(col) = self.columns.get_mut(self.active) else {
            return false;
        };
        col.display = match col.display {
            Display::Normal => Display::Tabbed,
            Display::Tabbed => Display::Normal,
        };
        true
    }

    fn layout(
        &self,
        input: LayoutInput,
        workspace_origin: Vec3,
        depth_of: &dyn Fn(WindowId) -> f32,
    ) -> Vec<PlacedWindow> {
        let pane_count: usize = self.columns.iter().map(|c| c.panes.len()).sum();
        let mut out = Vec::with_capacity(pane_count);
        self.layout_into(input, workspace_origin, depth_of, &mut out);
        out
    }

    fn layout_into(
        &self,
        input: LayoutInput,
        workspace_origin: Vec3,
        depth_of: &dyn Fn(WindowId) -> f32,
        out: &mut Vec<PlacedWindow>,
    ) {
        let work_w = work_of(input.working_area.width, input.pad);
        let work_h = work_of(input.working_area.height, input.pad);
        let gap = input.gap;
        let pad = input.pad;
        let mut x = pad;
        for col in &self.columns {
            let w = column_width(col, work_w, gap);
            if col.display == Display::Tabbed {
                let local_rect = Rect2D::new(x, pad, w, work_h);
                let tabs = Some((col.active, col.panes.len()));
                let pose = Transform3D::from_translation(Vec3::new(
                    workspace_origin.x + local_rect.x,
                    workspace_origin.y - local_rect.y,
                    workspace_origin.z,
                ));
                for (i, pane) in col.panes.iter().enumerate() {
                    let bounds = Bounds3D::volume(
                        local_rect.width,
                        local_rect.height,
                        depth_of(pane.id).max(0.0),
                    );
                    out.push(PlacedWindow {
                        id: pane.id,
                        local_rect,
                        pose,
                        bounds,
                        clip: ClipBox::from_slab(pose, bounds),
                        shown: i == col.active,
                        tab_info: tabs,
                    });
                }
            } else {
                let heights = PaneHeightLayout::for_column(col, work_h, gap, &self.height_presets);
                let mut y = pad;
                for (i, pane) in col.panes.iter().enumerate() {
                    let h = heights.height_at(i, pane);
                    let local_rect = Rect2D::new(x, y, w, h);
                    let pose = Transform3D::from_translation(Vec3::new(
                        workspace_origin.x + local_rect.x,
                        workspace_origin.y - local_rect.y,
                        workspace_origin.z,
                    ));
                    let bounds = Bounds3D::volume(
                        local_rect.width,
                        local_rect.height,
                        depth_of(pane.id).max(0.0),
                    );
                    out.push(PlacedWindow {
                        id: pane.id,
                        local_rect,
                        pose,
                        bounds,
                        clip: ClipBox::from_slab(pose, bounds),
                        shown: true,
                        tab_info: None,
                    });
                    y += h + gap;
                }
            }
            x += w + gap;
        }
    }

    fn view_target(&self, input: LayoutInput, current_offset: f32) -> f32 {
        self.view_x_target(
            input.working_area.width,
            input.gap,
            input.pad,
            input.centering,
            current_offset,
        )
    }

    fn content_width(&self, input: LayoutInput) -> f32 {
        self.strip_width(input.working_area.width, input.gap, input.pad)
    }

    fn drag_hint(&self, local_pt: Vec2, input: LayoutInput) -> Option<LayoutHint> {
        let view = (input.working_area.width, input.working_area.height);
        let (at, local_rect) =
            self.preview_drag_hint_parts(None, local_pt, view, input.gap, input.pad);
        let label = match at {
            InsertPosition::NewColumn(i) => format!("new column {i}"),
            InsertPosition::InColumn { column, pane } => format!("column {column}, pane {pane}"),
        };
        Some(LayoutHint { local_rect, label })
    }

    fn drag_hint_for(
        &self,
        dragged: WindowId,
        local_pt: Vec2,
        input: LayoutInput,
    ) -> Option<LayoutHint> {
        let view = (input.working_area.width, input.working_area.height);
        let (at, local_rect) =
            self.preview_drag_hint_parts(Some(dragged), local_pt, view, input.gap, input.pad);
        let label = match at {
            InsertPosition::NewColumn(i) => format!("new column {i}"),
            InsertPosition::InColumn { column, pane } => format!("column {column}, pane {pane}"),
        };
        Some(LayoutHint { local_rect, label })
    }

    fn drag_hint_rect_for(
        &self,
        dragged: WindowId,
        local_pt: Vec2,
        input: LayoutInput,
    ) -> Option<Rect2D> {
        let view = (input.working_area.width, input.working_area.height);
        Some(
            self.preview_drag_hint_parts(Some(dragged), local_pt, view, input.gap, input.pad)
                .1,
        )
    }

    fn tab_siblings(&self, id: WindowId) -> Vec<WindowId> {
        let Some((c, _)) = self.find(id) else {
            return Vec::new();
        };
        let col = &self.columns[c];
        if col.display == Display::Tabbed && col.panes.len() > 1 {
            col.panes.iter().map(|p| p.id).collect()
        } else {
            Vec::new()
        }
    }

    fn drop_window(&mut self, id: WindowId, local_pt: Vec2, input: LayoutInput) -> bool {
        self.remove(id);
        let view = (input.working_area.width, input.working_area.height);
        let at = self.insert_position(local_pt, view, input.gap, input.pad);
        match at {
            InsertPosition::NewColumn(i) => {
                let anchor = if self.columns.is_empty() {
                    None
                } else {
                    Some(i.min(self.columns.len() - 1))
                };
                let drop_view_offset = anchor
                    .and_then(|c| {
                        self.column_spans(view.0, input.gap, input.pad)
                            .get(c)
                            .copied()
                    })
                    .map_or(0.0, |(x, w)| {
                        if x + w + input.pad <= view.0 + VIEW_FIT_EPS {
                            0.0
                        } else {
                            (x - input.pad).max(0.0)
                        }
                    });
                self.insert_column_into_viewport(
                    id,
                    anchor,
                    Some(i),
                    input,
                    drop_view_offset,
                    true,
                );
            }
            InsertPosition::InColumn { column, pane } => {
                self.add_pane(column, Some(pane), id, true);
                self.reflow_to_fill(input);
            }
        }
        true
    }

    fn windows(&self) -> Vec<WindowId> {
        let pane_count: usize = self.columns.iter().map(|c| c.panes.len()).sum();
        let mut out = Vec::with_capacity(pane_count);
        for c in &self.columns {
            for p in &c.panes {
                out.push(p.id);
            }
        }
        out
    }

    fn for_each_window(&self, f: &mut dyn FnMut(WindowId)) {
        for c in &self.columns {
            for p in &c.panes {
                f(p.id);
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.columns.is_empty()
    }

    fn isolate_window(&mut self, id: WindowId) -> bool {
        self.isolate(id)
    }

    fn save_state(&self) -> Option<serde_json::Value> {
        serde_json::to_value(self).ok()
    }

    fn load_state(&mut self, state: &serde_json::Value) -> bool {
        if !state
            .as_object()
            .and_then(|o| o.get("columns"))
            .is_some_and(serde_json::Value::is_array)
        {
            return false;
        }
        match serde_json::from_value::<Self>(state.clone()) {
            Ok(mut loaded) => {
                sanitize_strip_settings(&mut loaded);
                loaded.columns.retain(|c| !c.panes.is_empty());
                if loaded.active >= loaded.columns.len() {
                    loaded.active = loaded.columns.len().saturating_sub(1);
                }
                loaded.prev_on_removal =
                    loaded.prev_on_removal.filter(|&p| p < loaded.columns.len());
                loaded.came_from = loaded.came_from.filter(|&p| p < loaded.columns.len());
                for col in &mut loaded.columns {
                    if col.active >= col.panes.len() {
                        col.active = col.panes.len().saturating_sub(1);
                    }
                    col.preset = col.preset.filter(|&p| p < loaded.width_presets.len());
                    col.width = sanitize_column_width(col.width);
                    col.split_group = col
                        .split_group
                        .map(|g| sanitize_split_group(g, loaded.width_presets.len()));
                    for pane in &mut col.panes {
                        pane.height =
                            sanitize_pane_height(pane.height, loaded.height_presets.len());
                    }
                }
                let max_gid = loaded
                    .columns
                    .iter()
                    .filter_map(|c| c.split_group.map(|g| g.group_id))
                    .max()
                    .unwrap_or(0);
                loaded.next_split_group_id = loaded
                    .next_split_group_id
                    .max(max_gid.saturating_add(1))
                    .max(1);
                *self = loaded;
                true
            }
            Err(_) => false,
        }
    }

    fn load_state_remapped(
        &mut self,
        state: &serde_json::Value,
        remap: &BTreeMap<WindowId, WindowId>,
        claimed: &mut BTreeSet<WindowId>,
    ) -> bool {
        if !state
            .as_object()
            .and_then(|o| o.get("columns"))
            .is_some_and(serde_json::Value::is_array)
        {
            return false;
        }
        let Ok(mut loaded) = serde_json::from_value::<Self>(state.clone()) else {
            return false;
        };
        sanitize_strip_settings(&mut loaded);
        let orig_cols = std::mem::take(&mut loaded.columns);
        let orig_active = loaded.active;
        let orig_prev = loaded.prev_on_removal;
        let orig_came_from = loaded.came_from;

        let mut kept_cols = Vec::with_capacity(orig_cols.len());
        let mut orig_to_new: Vec<Option<usize>> = vec![None; orig_cols.len()];
        for (orig_c, mut col) in orig_cols.into_iter().enumerate() {
            let mut new_panes = Vec::with_capacity(col.panes.len());
            let mut new_active: Option<usize> = None;
            for (orig_p, mut pane) in col.panes.into_iter().enumerate() {
                let Some(&live_id) = remap.get(&pane.id) else {
                    continue;
                };
                if !claimed.insert(live_id) {
                    continue;
                }
                if orig_p >= col.active && new_active.is_none() {
                    new_active = Some(new_panes.len());
                }
                pane.id = live_id;
                pane.height = sanitize_pane_height(pane.height, loaded.height_presets.len());
                new_panes.push(pane);
            }
            if !new_panes.is_empty() {
                col.active = new_active.unwrap_or_else(|| new_panes.len() - 1);
                col.panes = new_panes;
                col.preset = col.preset.filter(|&p| p < loaded.width_presets.len());
                col.width = sanitize_column_width(col.width);
                col.split_group = col
                    .split_group
                    .map(|g| sanitize_split_group(g, loaded.width_presets.len()));
                orig_to_new[orig_c] = Some(kept_cols.len());
                kept_cols.push(col);
            }
        }

        loaded.columns = kept_cols;
        let max_gid = loaded
            .columns
            .iter()
            .filter_map(|c| c.split_group.map(|g| g.group_id))
            .max()
            .unwrap_or(0);
        loaded.next_split_group_id = loaded
            .next_split_group_id
            .max(max_gid.saturating_add(1))
            .max(1);
        loaded.active = if loaded.columns.is_empty() {
            0
        } else if let Some(Some(mapped)) = orig_to_new.get(orig_active) {
            *mapped
        } else {
            orig_to_new
                .iter()
                .skip(orig_active)
                .flatten()
                .copied()
                .next()
                .or_else(|| {
                    orig_to_new
                        .iter()
                        .take(orig_active)
                        .rev()
                        .flatten()
                        .copied()
                        .next()
                })
                .unwrap_or(0)
        };
        loaded.prev_on_removal = orig_prev.and_then(|c| orig_to_new.get(c).copied().flatten());
        loaded.came_from = orig_came_from.and_then(|c| orig_to_new.get(c).copied().flatten());
        *self = loaded;
        true
    }
}

fn sanitize_strip_settings(strip: &mut StripLayout) {
    strip.width_presets.retain(|p| p.is_finite() && *p > 0.0);
    for p in &mut strip.width_presets {
        *p = p.clamp(0.05, 2.0);
    }
    if strip.width_presets.is_empty() {
        strip.width_presets = default_presets();
    }
    strip.height_presets.retain(|p| p.is_finite() && *p > 0.0);
    for p in &mut strip.height_presets {
        *p = p.clamp(0.05, 2.0);
    }
    if strip.height_presets.is_empty() {
        strip.height_presets = default_presets();
    }
    strip.default_width = sanitize_column_width(strip.default_width);
}

fn sanitize_column_width(w: ColumnWidth) -> ColumnWidth {
    match w {
        ColumnWidth::Proportion(p) if p.is_finite() && p > 0.0 => {
            ColumnWidth::Proportion(p.clamp(0.05, 2.0))
        }
        ColumnWidth::Fixed(px) if px.is_finite() && px > 0.0 => {
            ColumnWidth::Fixed(px.clamp(1.0, 16_384.0))
        }
        _ => DEFAULT_WIDTH,
    }
}

fn sanitize_pane_height(h: PaneHeight, preset_count: usize) -> PaneHeight {
    match h {
        PaneHeight::Auto(w) if w.is_finite() && w > 0.0 => PaneHeight::Auto(w.clamp(0.01, 1000.0)),
        PaneHeight::Fixed(px) if px.is_finite() && px > 0.0 => {
            PaneHeight::Fixed(px.clamp(1.0, 16_384.0))
        }
        PaneHeight::Preset(k) if k < preset_count => PaneHeight::Preset(k),
        _ => PaneHeight::Auto(1.0),
    }
}

fn sanitize_saved_width(saved: SavedColumnWidth, preset_count: usize) -> SavedColumnWidth {
    SavedColumnWidth {
        width: sanitize_column_width(saved.width),
        preset: saved.preset.filter(|&p| p < preset_count),
        full_width: saved.full_width,
    }
}

fn sanitize_split_group(group: ColumnSplitGroup, preset_count: usize) -> ColumnSplitGroup {
    ColumnSplitGroup {
        group_id: group.group_id.max(1),
        split_born: group.split_born,
        pre_split: group
            .pre_split
            .map(|s| sanitize_saved_width(s, preset_count)),
        fallback_single: group
            .fallback_single
            .map(|s| sanitize_saved_width(s, preset_count)),
    }
}

#[cfg(test)]
#[path = "strip_tests.rs"]
mod tests;
