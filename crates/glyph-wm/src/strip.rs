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

mod drag;
mod edit;
mod engine;
mod geometry;
mod resize;
mod splits;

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

/// One pane of a column: a front window (`id`) plus zero or more companion layers (`back`)
/// stacked behind it in `-Z` at the exact same XY slot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pane {
    pub id: WindowId,
    pub height: PaneHeight,
    /// Companion windows stacked behind `id` in Z-order (`back[0]` is immediately behind front).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub back: Vec<WindowId>,
}

impl Pane {
    /// Construct a single-layer pane with no back stack.
    #[must_use]
    pub const fn new(id: WindowId, height: PaneHeight) -> Self {
        Self {
            id,
            height,
            back: Vec::new(),
        }
    }

    /// Whether `window` is the front or any back layer of this pane.
    #[must_use]
    pub fn contains(&self, window: WindowId) -> bool {
        self.id == window || self.back.contains(&window)
    }

    /// 0-based Z-stack depth of `window` inside this pane (`0` = front, `1..` = back index + 1).
    #[must_use]
    pub fn depth_of(&self, window: WindowId) -> Option<usize> {
        if self.id == window {
            Some(0)
        } else {
            self.back.iter().position(|&w| w == window).map(|i| i + 1)
        }
    }

    /// Ordered layers `[front, ..back]`.
    pub fn iter_layers(&self) -> impl Iterator<Item = WindowId> + '_ {
        std::iter::once(self.id).chain(self.back.iter().copied())
    }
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
        Self::from_pane(Pane::new(id, PaneHeight::Auto(1.0)), width)
    }

    /// A column wrapping an existing [`Pane`] (preserving any Z-stack `back` layers), reset to
    /// `PaneHeight::Auto(1.0)`.
    #[must_use]
    pub fn from_pane(mut pane: Pane, width: ColumnWidth) -> Self {
        pane.height = PaneHeight::Auto(1.0);
        Self {
            panes: vec![pane],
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

    /// Make column `c` active, remembering the one focus came from.
    fn set_active(&mut self, c: usize) {
        if c != self.active {
            self.came_from = Some(self.active);
            self.prev_on_removal = None;
        }
        self.active = c;
    }

    /// The column and pane index of `id` (whether `id` is the front or a back layer).
    #[must_use]
    pub fn find(&self, id: WindowId) -> Option<(usize, usize)> {
        self.columns.iter().enumerate().find_map(|(c, col)| {
            col.panes
                .iter()
                .position(|p| p.contains(id))
                .map(|p| (c, p))
        })
    }

    /// The `(column, pane, z_depth)` coordinates of `id` (`z_depth == 0` for front, `1..` for back).
    #[must_use]
    pub fn find_depth(&self, id: WindowId) -> Option<(usize, usize, usize)> {
        self.columns.iter().enumerate().find_map(|(c, col)| {
            col.panes
                .iter()
                .enumerate()
                .find_map(|(p, pane)| pane.depth_of(id).map(|d| (c, p, d)))
        })
    }

    /// The active column's active pane.
    #[must_use]
    pub fn active_pane(&self) -> Option<WindowId> {
        self.columns.get(self.active)?.active_window()
    }
}

#[cfg(test)]
#[path = "strip_tests.rs"]
mod tests;
