//! A desktop's interior: niri's scrolling tiling, reimplemented from the rules in
//! `research/niri-layout-semantics-2026-12-11.md` (niri is GPL-3.0; no niri code here).
//!
//! A [`Desktop`] is an ordered strip of [`Column`]s; each column a stack of [`Pane`]s shown
//! [`Display::Normal`] (stacked) or [`Display::Tabbed`]. A pane names its content by an opaque
//! [`PaneId`] and never asks what it is (a terminal today, other viewers later).
//!
//! Plain data and pure functions. Coordinates are desktop-local: x right, y down, the origin at
//! the strip's top-left; the wall maps them to world (y up). A desktop's *view* is the canvas
//! viewport at reading zoom (beside the kit's covers) unless it has its own `size`: columns are
//! sized against that view, laid side by side along the strip, and the view scrolls along it
//! ([`Desktop::view_target`]).
//!
//! Spacing: `pad` around the strip's edge, `gap` between columns and between panes. The working
//! width is `view_w - 2 * pad`; a proportion `p` of it is `(work + gap) * p - gap` wide, so two
//! halves (or three thirds) and the gaps between them fill the working width exactly, and a
//! full-width column is the whole of it. Heights work the same way down a column.
#![allow(
    unused_variables,
    reason = "the signatures land first (desktops batch, lane D1); bodies follow"
)]

use serde::{Deserialize, Serialize};

use crate::geom::{Point, Rect};

/// What a pane shows, by id: a terminal's id today. The desktop never looks inside.
pub type PaneId = String;

/// A column's width.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Width {
    /// A proportion of the view's working width (`0.5` = half).
    Proportion(f64),
    /// Fixed, in desktop units.
    Fixed(f64),
}

/// A pane's height in its column.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Height {
    /// A share, by weight, of what the column has left after gaps and any fixed pane.
    Auto(f64),
    /// Fixed, in desktop units. At most one pane of a column is fixed or preset.
    Fixed(f64),
    /// The `i`-th of the desktop's [`Desktop::height_presets`] (a proportion of the working
    /// height), so it follows the view as it changes.
    Preset(usize),
}

/// How a column shows its panes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Display {
    /// Stacked top to bottom, every pane shown.
    #[default]
    Normal,
    /// One pane (the active one) shown at the column's full height; the others are tabs.
    Tabbed,
}

/// One pane of a column.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pane {
    pub id: PaneId,
    pub height: Height,
}

/// One column: a stack of panes, its width, and which pane is active.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Column {
    pub panes: Vec<Pane>,
    /// The active pane's index (remembered per column).
    #[serde(default)]
    pub active: usize,
    pub width: Width,
    /// The width preset last stepped to, for cycling from it ([`Desktop::cycle_width`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<usize>,
    /// The column at the view's full working width, whatever `width` says.
    #[serde(default)]
    pub full_width: bool,
    #[serde(default)]
    pub display: Display,
}

/// A desktop: the columns, the active one, and where its view sits.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Desktop {
    pub columns: Vec<Column>,
    /// The active column's index.
    #[serde(default)]
    pub active: usize,
    /// The view's left edge relative to the active column's left edge (niri's offset), so
    /// activating another column moves nothing until the view is asked to follow.
    #[serde(default)]
    pub view_offset: f64,
    /// The column that was active before the current one was opened from it: removing the
    /// current one goes back there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_on_removal: Option<usize>,
    /// The desktop's own view size; `None` fits the canvas viewport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<(f64, f64)>,
    /// Drawn larger or smaller than its layout (1.0 = as laid out).
    #[serde(default = "one")]
    pub scale: f64,
    /// The height presets [`Height::Preset`] indexes, as proportions of the working height
    /// (set by [`Desktop::cycle_height`] from the presets it was given).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub height_presets: Vec<f64>,
}

const fn one() -> f64 {
    1.0
}

/// The space around the strip (`pad`) and between columns and panes (`gap`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spacing {
    pub gap: f64,
    pub pad: f64,
}

/// Where a pane goes: its rect in strip coordinates, and whether it is drawn (a tabbed
/// column's inactive panes are not, and take no room).
#[derive(Clone, Debug, PartialEq)]
pub struct Placed {
    pub id: PaneId,
    pub rect: Rect,
    pub shown: bool,
}

/// Where something dropped or inserted lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Insert {
    /// A new column at this index.
    NewColumn(usize),
    /// Into column `column`, at pane index `pane`.
    InColumn { column: usize, pane: usize },
}

/// How the view follows the active column (niri's `center-focused-column`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Centering {
    /// Fit: move only as far as shows the column whole.
    #[default]
    Never,
    /// Always centre the active column.
    Always,
    /// Fit when the column come from and the new one both fit beside each other, else centre.
    OnOverflow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vert {
    Up,
    Down,
}

impl Column {
    /// A column of one pane, at `width`.
    pub fn of(id: impl Into<PaneId>, width: Width) -> Self {
        Self {
            panes: vec![Pane {
                id: id.into(),
                height: Height::Auto(1.0),
            }],
            active: 0,
            width,
            preset: None,
            full_width: false,
            display: Display::Normal,
        }
    }
}

impl Default for Desktop {
    fn default() -> Self {
        Self::new()
    }
}

impl Desktop {
    /// An empty desktop that fits the viewport.
    pub const fn new() -> Self {
        Self {
            columns: Vec::new(),
            active: 0,
            view_offset: 0.0,
            prev_on_removal: None,
            size: None,
            scale: 1.0,
            height_presets: Vec::new(),
        }
    }

    /// Every pane's id, column by column, top to bottom.
    pub fn pane_ids(&self) -> impl Iterator<Item = &PaneId> {
        self.columns
            .iter()
            .flat_map(|c| c.panes.iter().map(|p| &p.id))
    }

    /// The column and pane index of `id`.
    pub fn find(&self, id: &str) -> Option<(usize, usize)> {
        self.columns
            .iter()
            .enumerate()
            .find_map(|(c, col)| col.panes.iter().position(|p| p.id == id).map(|p| (c, p)))
    }

    // --- edits ---

    /// A new column of pane `id` at `width`, at index `at` (default: right of the active
    /// column); `activate` makes it the active column (remembering the one it was opened
    /// from). Its index.
    pub fn add_column(
        &mut self,
        id: impl Into<PaneId>,
        width: Width,
        at: Option<usize>,
        activate: bool,
    ) -> usize {
        todo!()
    }

    /// Pane `id` into column `column` at index `at` (default: the end); `activate` makes it
    /// the column's active pane and the column the active one.
    pub fn add_pane(
        &mut self,
        column: usize,
        at: Option<usize>,
        id: impl Into<PaneId>,
        activate: bool,
    ) {
        todo!()
    }

    /// Take pane `id` out; a column left empty goes. Whether it was here.
    pub fn remove(&mut self, id: &str) -> bool {
        todo!()
    }

    /// The active pane alone in its column joins the end of the column on `side`; one of
    /// several leaves as a new column on `side` of its own.
    pub fn consume_or_expel(&mut self, side: Side) {
        todo!()
    }

    /// The right neighbour's first pane joins the end of the active column.
    pub fn consume_into_column(&mut self) {
        todo!()
    }

    /// The active column's last pane leaves as a new column right of it.
    pub fn expel_from_column(&mut self) {
        todo!()
    }

    /// The active column one place to `side`; at the end, nothing. Whether it moved.
    pub fn move_column(&mut self, side: Side) -> bool {
        todo!()
    }

    /// The active column to index `to` (clamped).
    pub fn move_column_to(&mut self, to: usize) {
        todo!()
    }

    /// The active pane one place up or down in its column; at the end, nothing. Whether it
    /// moved.
    pub fn move_pane(&mut self, dir: Vert) -> bool {
        todo!()
    }

    /// Pane `id` (not already here) in at `at`, and active.
    pub fn insert(&mut self, id: impl Into<PaneId>, at: Insert) {
        todo!()
    }

    /// The active column stacked or tabbed.
    pub fn set_display(&mut self, display: Display) {
        todo!()
    }

    // --- focus ---

    /// The column on `side` becomes active; at the end, nothing. Whether it moved.
    pub fn focus_column(&mut self, side: Side) -> bool {
        todo!()
    }

    pub fn focus_column_first(&mut self) {
        todo!()
    }

    pub fn focus_column_last(&mut self) {
        todo!()
    }

    /// The pane above or below in the active column; at the column's end, nothing (the wall
    /// crosses to the desktop above or below). Whether it moved.
    pub fn focus_pane(&mut self, dir: Vert) -> bool {
        todo!()
    }

    /// Pane `id` and its column active. Whether it is here.
    pub fn focus(&mut self, id: &str) -> bool {
        todo!()
    }

    /// The active column's active pane.
    pub fn active_pane(&self) -> Option<&PaneId> {
        todo!()
    }

    // --- sizes ---

    /// Step the active column's width through `presets` (proportions): from a stored preset
    /// index with wraparound, else to the first preset wider (`forward`) or last narrower
    /// than now (1 unit tolerance). Clears full width.
    pub fn cycle_width(&mut self, presets: &[f64], forward: bool, view_w: f64, spacing: Spacing) {
        todo!()
    }

    /// The active column's width; clears its preset and full width.
    pub fn set_width(&mut self, width: Width) {
        todo!()
    }

    /// The active column at full width, or back to its width.
    pub fn toggle_full_width(&mut self) {
        todo!()
    }

    /// Step the active pane's height through `presets` (proportions of the working height),
    /// as [`Self::cycle_width`] does; the column's other panes become `Auto` weights in
    /// proportion to their heights now.
    pub fn cycle_height(&mut self, presets: &[f64], forward: bool, view_h: f64, spacing: Spacing) {
        todo!()
    }

    /// Every pane of the active column back to an equal `Auto` share.
    pub fn reset_height(&mut self) {
        todo!()
    }

    // --- geometry ---

    /// Every pane's rect in strip coordinates for a view of `view` (w, h): columns side by
    /// side from `pad`, `gap` apart; panes down each column. A tabbed column's inactive panes
    /// come back `shown: false` with no room of their own.
    pub fn layout(&self, view: (f64, f64), spacing: Spacing) -> Vec<Placed> {
        todo!()
    }

    /// The strip's whole width: every column, the gaps between, and `pad` at each end.
    pub fn strip_width(&self, view_w: f64, spacing: Spacing) -> f64 {
        todo!()
    }

    /// Where the view's left edge goes (strip x) to show the active column by `centering`,
    /// `came_from` being the column active before (for [`Centering::OnOverflow`]). The wall
    /// eases the camera there and stores it back as [`Self::view_offset`].
    pub fn view_target(
        &self,
        view_w: f64,
        spacing: Spacing,
        centering: Centering,
        came_from: Option<usize>,
    ) -> f64 {
        todo!()
    }

    /// The view's left edge now (strip x): the active column's left edge plus `view_offset`.
    /// TEMP seam stub (D1's body replaces it): store `x` (strip x of the view's left edge)
    /// back as the offset from the active column.
    pub fn set_view_x(&mut self, x: f64, view_w: f64, spacing: Spacing) {
        todo!()
    }

    pub fn view_x(&self, view_w: f64, spacing: Spacing) -> f64 {
        todo!()
    }

    /// Where a pane dropped at `point` (strip coordinates) would land: by the nearest column
    /// boundary a new column there, inside a column by the nearest pane boundary into it;
    /// boundaries win ties.
    pub fn insert_position(&self, point: Point, view: (f64, f64), spacing: Spacing) -> Insert {
        todo!()
    }
}
