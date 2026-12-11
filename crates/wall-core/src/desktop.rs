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
    #[serde(default)]
    pub columns: Vec<Column>,
    /// The active column's index (`activeColumn` in a store, beside a group's other fields).
    #[serde(default, rename = "activeColumn")]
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

/// The width a new column gets when none is asked for: half the view.
pub const DEFAULT_WIDTH: Width = Width::Proportion(0.5);

/// The smallest a column or pane is laid out, in desktop units.
const MIN_SIZE: f64 = 1.0;

/// A proportion `p` of `work` with `gap`s between: `(work + gap) * p - gap`.
fn share(work: f64, gap: f64, p: f64) -> f64 {
    ((work + gap) * p - gap).max(MIN_SIZE)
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

    /// Pane `old` takes id `new` where it is (a terminal rekeyed). Whether it was here;
    /// a `new` already here leaves `old` where it is untouched (remove one first).
    pub fn rename(&mut self, old: &str, new: &str) -> bool {
        if self.find(new).is_some() {
            return false;
        }
        let Some((c, p)) = self.find(old) else {
            return false;
        };
        self.columns[c].panes[p].id = new.to_owned();
        true
    }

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
        let len = self.columns.len();
        let idx = at
            .unwrap_or(if len == 0 { 0 } else { self.active + 1 })
            .min(len);
        self.columns.insert(idx, Column::of(id, width));
        if len == 0 {
            self.active = 0;
            self.prev_on_removal = None;
        } else if activate {
            self.prev_on_removal = Some(if self.active >= idx {
                self.active + 1
            } else {
                self.active
            });
            self.active = idx;
        } else if idx <= self.active {
            self.active += 1;
            self.prev_on_removal = None;
        }
        idx
    }

    /// Pane `id` into column `column` at index `at` (default: the end); `activate` makes it
    /// the column's active pane and the column the active one. With no such column, a new
    /// column at the end.
    pub fn add_pane(
        &mut self,
        column: usize,
        at: Option<usize>,
        id: impl Into<PaneId>,
        activate: bool,
    ) {
        if column >= self.columns.len() {
            self.add_column(id, DEFAULT_WIDTH, Some(self.columns.len()), activate);
            return;
        }
        let col = &mut self.columns[column];
        let at = at.unwrap_or(col.panes.len()).min(col.panes.len());
        col.panes.insert(
            at,
            Pane {
                id: id.into(),
                height: Height::Auto(1.0),
            },
        );
        if activate {
            col.active = at;
            if self.active != column {
                self.prev_on_removal = None;
            }
            self.active = column;
        } else if at <= col.active && col.panes.len() > 1 {
            col.active += 1;
        }
    }

    /// Take pane `id` out; a column left empty goes. Whether it was here.
    ///
    /// The column's next pane becomes active (the previous one when it was the last). An
    /// active column that goes gives way to the column it was opened from, else to the one
    /// now at its index (its right neighbour), else to its left neighbour.
    pub fn remove(&mut self, id: &str) -> bool {
        let Some((c, p)) = self.find(id) else {
            return false;
        };
        let col = &mut self.columns[c];
        col.panes.remove(p);
        if !col.panes.is_empty() {
            if p < col.active || col.active >= col.panes.len() {
                col.active = col.active.saturating_sub(1);
            }
            return true;
        }
        self.columns.remove(c);
        let prev = self.prev_on_removal.take();
        if self.columns.is_empty() {
            self.active = 0;
            self.view_offset = 0.0;
        } else if c == self.active {
            self.active = match prev {
                Some(prev) if prev != c => {
                    if prev > c {
                        prev - 1
                    } else {
                        prev
                    }
                }
                _ => c.min(self.columns.len() - 1),
            };
        } else if c < self.active {
            self.active -= 1;
        }
        true
    }

    /// The active pane alone in its column joins the end of the column on `side`; one of
    /// several leaves as a new column on `side` of its own, at its column's width. The pane
    /// stays active either way. Whether anything moved.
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
            let mut pane = self.columns.remove(c).panes.remove(0);
            pane.height = Height::Auto(1.0);
            let target = if target > c { target - 1 } else { target };
            let into = &mut self.columns[target];
            into.panes.push(pane);
            into.active = into.panes.len() - 1;
            self.active = target;
            self.prev_on_removal = None;
            return true;
        }
        let width = col.width;
        let p = col.active;
        let col = &mut self.columns[c];
        let mut pane = col.panes.remove(p);
        if col.active >= col.panes.len() {
            col.active = col.panes.len() - 1;
        }
        pane.height = Height::Auto(1.0);
        let at = match side {
            Side::Left => c,
            Side::Right => c + 1,
        };
        let mut new = Column::of(pane.id, width);
        new.panes[0].height = pane.height;
        self.columns.insert(at, new);
        self.active = at;
        self.prev_on_removal = None;
        true
    }

    /// The right neighbour's first pane joins the end of the active column (the neighbour
    /// goes when that was its last). The active pane stays active. Whether anything moved.
    pub fn consume_into_column(&mut self) -> bool {
        let c = self.active;
        if c + 1 >= self.columns.len() {
            return false;
        }
        let right = &mut self.columns[c + 1];
        let mut pane = right.panes.remove(0);
        if right.panes.is_empty() {
            self.columns.remove(c + 1);
        } else if right.active > 0 {
            right.active -= 1;
        }
        pane.height = Height::Auto(1.0);
        self.columns[c].panes.push(pane);
        true
    }

    /// The active column's last pane leaves as a new column right of it, at its width. The
    /// active column stays active. Whether anything moved.
    pub fn expel_from_column(&mut self) -> bool {
        let c = self.active;
        let Some(col) = self.columns.get_mut(c) else {
            return false;
        };
        if col.panes.len() < 2 {
            return false;
        }
        let pane = col.panes.pop().expect("two or more");
        if col.active >= col.panes.len() {
            col.active = col.panes.len() - 1;
        }
        let width = col.width;
        self.columns.insert(c + 1, Column::of(pane.id, width));
        true
    }

    /// The active column one place to `side`; at the end, nothing (no wrap). Whether it
    /// moved.
    pub fn move_column(&mut self, side: Side) -> bool {
        let c = self.active;
        let to = match side {
            Side::Left if c > 0 => c - 1,
            Side::Right if c + 1 < self.columns.len() => c + 1,
            _ => return false,
        };
        self.columns.swap(c, to);
        self.active = to;
        self.prev_on_removal = None;
        true
    }

    /// The active column to index `to` (clamped to the last).
    pub fn move_column_to(&mut self, to: usize) {
        if self.columns.is_empty() {
            return;
        }
        let to = to.min(self.columns.len() - 1);
        let col = self.columns.remove(self.active);
        self.columns.insert(to, col);
        self.active = to;
        self.prev_on_removal = None;
    }

    /// The active pane one place up or down in its column; at the end, nothing. Whether it
    /// moved.
    pub fn move_pane(&mut self, dir: Vert) -> bool {
        let Some(col) = self.columns.get_mut(self.active) else {
            return false;
        };
        let p = col.active;
        let to = match dir {
            Vert::Up if p > 0 => p - 1,
            Vert::Down if p + 1 < col.panes.len() => p + 1,
            _ => return false,
        };
        col.panes.swap(p, to);
        col.active = to;
        true
    }

    /// Pane `id` in at `at`, and active: a new column ([`DEFAULT_WIDTH`]) or into a column.
    pub fn insert(&mut self, id: impl Into<PaneId>, at: Insert) {
        match at {
            Insert::NewColumn(i) => {
                self.add_column(id, DEFAULT_WIDTH, Some(i), true);
            }
            Insert::InColumn { column, pane } => self.add_pane(column, Some(pane), id, true),
        }
    }

    /// The active column stacked or tabbed.
    pub fn set_display(&mut self, display: Display) {
        if let Some(col) = self.columns.get_mut(self.active) {
            col.display = display;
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
        self.active = to;
        self.prev_on_removal = None;
        true
    }

    pub fn focus_column_first(&mut self) {
        if self.active != 0 {
            self.prev_on_removal = None;
        }
        self.active = 0;
    }

    pub fn focus_column_last(&mut self) {
        let last = self.columns.len().saturating_sub(1);
        if self.active != last {
            self.prev_on_removal = None;
        }
        self.active = last;
    }

    /// The pane above or below in the active column (the next tab, tabbed); at the column's
    /// end, nothing (the wall crosses to the desktop above or below). Whether it moved.
    pub fn focus_pane(&mut self, dir: Vert) -> bool {
        let Some(col) = self.columns.get_mut(self.active) else {
            return false;
        };
        match dir {
            Vert::Up if col.active > 0 => col.active -= 1,
            Vert::Down if col.active + 1 < col.panes.len() => col.active += 1,
            _ => return false,
        }
        true
    }

    /// Pane `id` and its column active. Whether it is here.
    pub fn focus(&mut self, id: &str) -> bool {
        let Some((c, p)) = self.find(id) else {
            return false;
        };
        if c != self.active {
            self.prev_on_removal = None;
        }
        self.active = c;
        self.columns[c].active = p;
        true
    }

    /// The active column's active pane.
    pub fn active_pane(&self) -> Option<&PaneId> {
        let col = self.columns.get(self.active)?;
        col.panes.get(col.active).map(|p| &p.id)
    }

    // --- sizes ---

    /// Step the active column's width through `presets` (proportions): from a stored preset
    /// index with wraparound, else to the first preset wider (`forward`) or last narrower
    /// than now (1 unit tolerance), wrapping to the first (last) when none is. Clears full
    /// width.
    pub fn cycle_width(&mut self, presets: &[f64], forward: bool, view_w: f64, spacing: Spacing) {
        if presets.is_empty() {
            return;
        }
        let work = work_of(view_w, spacing);
        let Some(col) = self.columns.get(self.active) else {
            return;
        };
        let now = column_width(col, work, spacing.gap);
        let px = |i: usize| share(work, spacing.gap, presets[i]);
        let next = step_preset(col.preset, presets.len(), forward, now, px);
        let col = &mut self.columns[self.active];
        col.width = Width::Proportion(presets[next]);
        col.preset = Some(next);
        col.full_width = false;
    }

    /// The active column's width; clears its preset and full width.
    pub fn set_width(&mut self, width: Width) {
        if let Some(col) = self.columns.get_mut(self.active) {
            col.width = width;
            col.preset = None;
            col.full_width = false;
        }
    }

    /// The active column at full width, or back to its width.
    pub fn toggle_full_width(&mut self) {
        if let Some(col) = self.columns.get_mut(self.active) {
            col.full_width = !col.full_width;
        }
    }

    /// Step the active pane's height through `presets` (proportions of the working height),
    /// as [`Self::cycle_width`] does; the column's other panes become `Auto` weights in
    /// proportion to their heights now, so only this one is set.
    pub fn cycle_height(&mut self, presets: &[f64], forward: bool, view_h: f64, spacing: Spacing) {
        if presets.is_empty() {
            return;
        }
        let work = work_of(view_h, spacing);
        let Some(col) = self.columns.get(self.active) else {
            return;
        };
        let heights = pane_heights(col, work, spacing.gap, &self.height_presets);
        let p = col.active;
        let stored = match col.panes[p].height {
            // A preset index means the same proportion only against the same presets.
            Height::Preset(i) if self.height_presets == presets => Some(i),
            _ => None,
        };
        let px = |i: usize| share(work, spacing.gap, presets[i]);
        let next = step_preset(stored, presets.len(), forward, heights[p], px);
        self.height_presets = presets.to_vec();
        let col = &mut self.columns[self.active];
        for (i, pane) in col.panes.iter_mut().enumerate() {
            pane.height = if i == p {
                Height::Preset(next)
            } else {
                Height::Auto(heights[i].max(MIN_SIZE))
            };
        }
    }

    /// Every pane of the active column back to an equal `Auto` share.
    pub fn reset_height(&mut self) {
        if let Some(col) = self.columns.get_mut(self.active) {
            for pane in &mut col.panes {
                pane.height = Height::Auto(1.0);
            }
        }
    }

    // --- geometry ---

    /// Each column's left edge and width (strip x) for a view `view_w` wide.
    fn column_spans(&self, view_w: f64, spacing: Spacing) -> Vec<(f64, f64)> {
        let work = work_of(view_w, spacing);
        let mut x = spacing.pad;
        self.columns
            .iter()
            .map(|col| {
                let w = column_width(col, work, spacing.gap);
                let span = (x, w);
                x += w + spacing.gap;
                span
            })
            .collect()
    }

    /// Every pane's rect in strip coordinates for a view of `view` (w, h): columns side by
    /// side from `pad`, `gap` apart; panes down each column. A tabbed column's inactive panes
    /// come back `shown: false` with no room of their own (the active pane's rect).
    pub fn layout(&self, view: (f64, f64), spacing: Spacing) -> Vec<Placed> {
        let work_h = work_of(view.1, spacing);
        let mut out = Vec::new();
        for (col, (x, w)) in self.columns.iter().zip(self.column_spans(view.0, spacing)) {
            if col.display == Display::Tabbed {
                let rect = Rect::new(x, spacing.pad, x + w, spacing.pad + work_h);
                for (i, pane) in col.panes.iter().enumerate() {
                    out.push(Placed {
                        id: pane.id.clone(),
                        rect,
                        shown: i == col.active,
                    });
                }
                continue;
            }
            let heights = pane_heights(col, work_h, spacing.gap, &self.height_presets);
            let mut y = spacing.pad;
            for (pane, h) in col.panes.iter().zip(heights) {
                out.push(Placed {
                    id: pane.id.clone(),
                    rect: Rect::new(x, y, x + w, y + h),
                    shown: true,
                });
                y += h + spacing.gap;
            }
        }
        out
    }

    /// The strip's whole width: every column, the gaps between, and `pad` at each end.
    pub fn strip_width(&self, view_w: f64, spacing: Spacing) -> f64 {
        let spans = self.column_spans(view_w, spacing);
        spans
            .last()
            .map_or(2.0 * spacing.pad, |(x, w)| x + w + spacing.pad)
    }

    /// The left edge of column `c` (strip x), the strip's start past the last.
    fn column_x(&self, c: usize, view_w: f64, spacing: Spacing) -> f64 {
        self.column_spans(view_w, spacing)
            .get(c)
            .map_or(spacing.pad, |(x, _)| *x)
    }

    /// The view's left edge now (strip x): the active column's left edge plus `view_offset`.
    pub fn view_x(&self, view_w: f64, spacing: Spacing) -> f64 {
        self.column_x(self.active, view_w, spacing) + self.view_offset
    }

    /// Keep the view's left edge at strip x `x`, as an offset from the active column.
    pub fn set_view_x(&mut self, x: f64, view_w: f64, spacing: Spacing) {
        self.view_offset = x - self.column_x(self.active, view_w, spacing);
    }

    /// Where the view's left edge goes (strip x) to show the active column by `centering`.
    ///
    /// `came_from` is the column active before a focus move, when the view was last set
    /// for it: the view now is read from it ([`Self::view_offset`] still being relative to
    /// it), and [`Centering::OnOverflow`] fits only when it and the active column both fit
    /// in the view. Without it the view now is read from the active column.
    ///
    /// Fit: a column as wide as the view (with `pad`) or wider is left-aligned; a narrower one
    /// already in view (`min(pad, slack / 2)` clear of the edges) leaves the view where it is,
    /// else the nearer edge is brought into view. Centring puts the column in the middle.
    pub fn view_target(
        &self,
        view_w: f64,
        spacing: Spacing,
        centering: Centering,
        came_from: Option<usize>,
    ) -> f64 {
        let spans = self.column_spans(view_w, spacing);
        let Some(&(x, w)) = spans.get(self.active) else {
            return 0.0;
        };
        let anchor = came_from
            .and_then(|c| spans.get(c))
            .map_or(x, |(ax, _)| *ax);
        let now = anchor + self.view_offset;
        if w + 2.0 * spacing.pad >= view_w {
            return x - spacing.pad;
        }
        let margin = spacing.pad.min((view_w - w) / 2.0);
        let centre = x + w / 2.0 - view_w / 2.0;
        let fit = || {
            if x - margin >= now && x + w + margin <= now + view_w {
                now
            } else if x < now {
                x - margin
            } else {
                x + w + margin - view_w
            }
        };
        match centering {
            Centering::Never => fit(),
            Centering::Always => centre,
            Centering::OnOverflow => {
                let both_fit = came_from
                    .and_then(|c| spans.get(c))
                    .is_none_or(|&(cx, cw)| {
                        let left = cx.min(x);
                        let right = (cx + cw).max(x + w);
                        right - left + 2.0 * margin <= view_w
                    });
                if both_fit {
                    fit()
                } else {
                    centre
                }
            }
        }
    }

    /// Where a pane dropped at `point` (strip coordinates) would land, judged at the point
    /// plus half a gap: the nearer of the nearest column boundary (a new column there) and,
    /// inside a column, the nearest pane boundary (into that column there); boundaries
    /// between columns win ties. Past either end of the strip, a new column at that end.
    pub fn insert_position(&self, point: Point, view: (f64, f64), spacing: Spacing) -> Insert {
        let spans = self.column_spans(view.0, spacing);
        if spans.is_empty() {
            return Insert::NewColumn(0);
        }
        let half = spacing.gap / 2.0;
        let (px, py) = (point.x + half, point.y + half);
        // Column boundaries sit mid-gap; judged at the point plus half a gap, they fall on
        // each column's left edge, and one gap past the last column's right edge. Pane
        // boundaries likewise fall on each pane's top and one gap past the last's bottom.
        let mut bounds: Vec<f64> = spans.iter().map(|(x, _)| *x).collect();
        let (lx, lw) = spans[spans.len() - 1];
        bounds.push(lx + lw + spacing.gap);
        let (col_i, col_d) = bounds
            .iter()
            .enumerate()
            .map(|(i, b)| (i, (px - b).abs()))
            .fold((0, f64::INFINITY), |a, b| if b.1 < a.1 { b } else { a });
        let inside = spans
            .iter()
            .position(|&(x, w)| px >= x + half && px <= x + w + half);
        let Some(c) = inside else {
            return Insert::NewColumn(col_i);
        };
        let col = &self.columns[c];
        let work_h = work_of(view.1, spacing);
        let mut rows = vec![spacing.pad];
        if col.display == Display::Tabbed {
            rows.push(spacing.pad + work_h + spacing.gap);
        } else {
            let mut y = spacing.pad;
            for h in pane_heights(col, work_h, spacing.gap, &self.height_presets) {
                y += h + spacing.gap;
                rows.push(y);
            }
        }
        let (pane_i, pane_d) = rows
            .iter()
            .enumerate()
            .map(|(i, b)| (i, (py - b).abs()))
            .fold((0, f64::INFINITY), |a, b| if b.1 < a.1 { b } else { a });
        if col_d <= pane_d {
            Insert::NewColumn(col_i)
        } else {
            let pane = if col.display == Display::Tabbed && pane_i > 0 {
                col.panes.len()
            } else {
                pane_i
            };
            Insert::InColumn { column: c, pane }
        }
    }
}

/// The view's working extent: less `pad` at each side.
fn work_of(view: f64, spacing: Spacing) -> f64 {
    (view - 2.0 * spacing.pad).max(MIN_SIZE)
}

/// A column's width against a working width `work`.
fn column_width(col: &Column, work: f64, gap: f64) -> f64 {
    if col.full_width {
        return work;
    }
    match col.width {
        Width::Proportion(p) => share(work, gap, p),
        Width::Fixed(w) => w.max(MIN_SIZE),
    }
}

/// Each pane's height down a stacked column of working height `work`: the one fixed (or
/// preset) pane takes its height (at most what the column has), the `Auto` panes share
/// the rest by weight. A second fixed or preset pane counts as `Auto(1.0)`. A lone pane
/// takes the whole column.
fn pane_heights(col: &Column, work: f64, gap: f64, presets: &[f64]) -> Vec<f64> {
    let n = col.panes.len();
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![work];
    }
    let avail = (work - gap * (n - 1) as f64).max(MIN_SIZE * n as f64);
    let mut fixed_at = None;
    let mut sizes: Vec<Option<f64>> = Vec::with_capacity(n);
    for (i, pane) in col.panes.iter().enumerate() {
        let set = match pane.height {
            Height::Fixed(h) => Some(h),
            Height::Preset(k) => presets.get(k).map(|p| share(work, gap, *p)),
            Height::Auto(_) => None,
        };
        match set {
            Some(h) if fixed_at.is_none() => {
                fixed_at = Some(i);
                let room = avail - MIN_SIZE * (n - 1) as f64;
                sizes.push(Some(h.clamp(MIN_SIZE, room.max(MIN_SIZE))));
            }
            _ => sizes.push(None),
        }
    }
    let taken: f64 = sizes.iter().flatten().sum();
    let weight = |i: usize| match col.panes[i].height {
        Height::Auto(w) if w > 0.0 => w,
        _ => 1.0,
    };
    let total: f64 = (0..n).filter(|i| sizes[*i].is_none()).map(weight).sum();
    let rest = (avail - taken).max(0.0);
    (0..n)
        .map(|i| sizes[i].unwrap_or_else(|| (rest * weight(i) / total).max(MIN_SIZE)))
        .collect()
}

/// The next preset index: from `stored` by one with wraparound, else the first whose size
/// (`px`) is more than `now` + 1 (`forward`; the first when none is) or the last less than
/// `now` - 1 (else the last).
fn step_preset(
    stored: Option<usize>,
    len: usize,
    forward: bool,
    now: f64,
    px: impl Fn(usize) -> f64,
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

#[cfg(test)]
mod tests {
    //! One test per rule of `research/niri-layout-semantics-2026-12-11.md`, named for it.
    use super::*;

    const SP: Spacing = Spacing {
        gap: 10.0,
        pad: 10.0,
    };
    /// A 1000 x 600 view: working width 980, height 580.
    const VIEW: (f64, f64) = (1000.0, 600.0);

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "{a} != {b}");
    }

    /// Columns `a`, `b`, `c`… of one pane each, at half width, the first active.
    fn desk(ids: &[&str]) -> Desktop {
        let mut d = Desktop::new();
        for id in ids {
            d.add_column(*id, DEFAULT_WIDTH, Some(d.columns.len()), false);
        }
        d
    }

    fn rect_of(d: &Desktop, id: &str) -> Rect {
        d.layout(VIEW, SP)
            .into_iter()
            .find(|p| p.id == id)
            .expect("laid out")
            .rect
    }

    fn ids(d: &Desktop) -> Vec<Vec<&str>> {
        d.columns
            .iter()
            .map(|c| c.panes.iter().map(|p| p.id.as_str()).collect())
            .collect()
    }

    // --- sizes ---

    #[test]
    fn two_halves_and_the_gaps_fill_the_working_width() {
        let d = desk(&["a", "b"]);
        let (a, b) = (rect_of(&d, "a"), rect_of(&d, "b"));
        close(a.min_x, 10.0);
        close(a.width(), 485.0);
        close(b.min_x - a.max_x, 10.0);
        close(b.max_x, 990.0);
        close(d.strip_width(VIEW.0, SP), 1000.0);
    }

    #[test]
    fn three_thirds_fill_it_too_and_full_width_is_all_of_it() {
        let mut d = desk(&["a", "b", "c"]);
        for c in &mut d.columns {
            c.width = Width::Proportion(1.0 / 3.0);
        }
        close(rect_of(&d, "c").max_x, 990.0);
        d.toggle_full_width();
        close(rect_of(&d, "a").width(), 980.0);
    }

    #[test]
    fn a_fixed_width_is_its_own() {
        let mut d = desk(&["a"]);
        d.set_width(Width::Fixed(300.0));
        close(rect_of(&d, "a").width(), 300.0);
    }

    #[test]
    fn preset_cycling_steps_from_a_stored_index_with_wraparound() {
        let presets = [1.0 / 3.0, 0.5, 2.0 / 3.0];
        let mut d = desk(&["a"]);
        d.columns[0].preset = Some(2);
        d.cycle_width(&presets, true, VIEW.0, SP);
        assert_eq!(d.columns[0].preset, Some(0), "wraps forward");
        d.cycle_width(&presets, false, VIEW.0, SP);
        assert_eq!(d.columns[0].preset, Some(2), "wraps back");
        assert_eq!(d.columns[0].width, Width::Proportion(2.0 / 3.0));
    }

    #[test]
    fn preset_cycling_without_an_index_jumps_to_the_next_wider_or_narrower() {
        let presets = [1.0 / 3.0, 0.5, 2.0 / 3.0];
        let mut d = desk(&["a"]);
        // Half now: forward skips the half (not wider by more than 1) to two thirds.
        d.cycle_width(&presets, true, VIEW.0, SP);
        assert_eq!(d.columns[0].preset, Some(2));
        let mut d = desk(&["a"]);
        d.cycle_width(&presets, false, VIEW.0, SP);
        assert_eq!(d.columns[0].preset, Some(0), "back: the last narrower");
        let mut d = desk(&["a"]);
        d.set_width(Width::Fixed(970.0));
        d.cycle_width(&presets, true, VIEW.0, SP);
        assert_eq!(d.columns[0].preset, Some(0), "none wider: the first");
    }

    #[test]
    fn setting_a_preset_clears_full_width() {
        let mut d = desk(&["a"]);
        d.toggle_full_width();
        d.cycle_width(&[0.5], true, VIEW.0, SP);
        assert!(!d.columns[0].full_width);
    }

    #[test]
    fn auto_heights_share_what_is_left_by_weight_after_gaps_and_the_fixed_pane() {
        let mut d = desk(&["a"]);
        d.add_pane(0, None, "b", false);
        d.add_pane(0, None, "c", false);
        d.columns[0].panes[0].height = Height::Fixed(100.0);
        d.columns[0].panes[1].height = Height::Auto(1.0);
        d.columns[0].panes[2].height = Height::Auto(3.0);
        // 580 working, two gaps: 560; 100 fixed; 460 shared 1:3.
        close(rect_of(&d, "a").height(), 100.0);
        close(rect_of(&d, "b").height(), 115.0);
        close(rect_of(&d, "c").height(), 345.0);
        close(rect_of(&d, "c").max_y, 590.0);
    }

    #[test]
    fn only_one_fixed_pane_counts_per_column() {
        let mut d = desk(&["a"]);
        d.add_pane(0, None, "b", false);
        d.columns[0].panes[0].height = Height::Fixed(100.0);
        d.columns[0].panes[1].height = Height::Fixed(100.0);
        close(rect_of(&d, "b").height(), 470.0);
    }

    #[test]
    fn setting_one_pane_height_turns_the_others_into_proportional_auto_weights() {
        let presets = [1.0 / 3.0, 0.5, 2.0 / 3.0];
        let mut d = desk(&["a"]);
        d.add_pane(0, None, "b", false);
        d.add_pane(0, None, "c", true);
        let before = (rect_of(&d, "a").height(), rect_of(&d, "b").height());
        d.cycle_height(&presets, true, VIEW.1, SP);
        assert!(matches!(d.columns[0].panes[2].height, Height::Preset(_)));
        let (Height::Auto(wa), Height::Auto(wb)) =
            (d.columns[0].panes[0].height, d.columns[0].panes[1].height)
        else {
            panic!("the others are Auto");
        };
        close(wa / wb, before.0 / before.1);
        // The preset follows the view: half of a 580 working height less a gap.
        let Height::Preset(i) = d.columns[0].panes[2].height else {
            unreachable!()
        };
        close(rect_of(&d, "c").height(), share(580.0, 10.0, presets[i]));
        d.reset_height();
        assert!(d.columns[0]
            .panes
            .iter()
            .all(|p| p.height == Height::Auto(1.0)));
    }

    #[test]
    fn a_tabbed_column_shows_its_active_pane_at_full_height_and_the_rest_take_no_room() {
        let mut d = desk(&["a"]);
        d.add_pane(0, None, "b", true);
        d.set_display(Display::Tabbed);
        let placed = d.layout(VIEW, SP);
        let b = placed.iter().find(|p| p.id == "b").unwrap();
        let a = placed.iter().find(|p| p.id == "a").unwrap();
        assert!(b.shown && !a.shown);
        close(b.rect.height(), 580.0);
        assert_eq!(a.rect, b.rect);
    }

    // --- insertion and removal ---

    #[test]
    fn a_new_column_opens_right_of_the_active_one_and_is_activated() {
        let mut d = desk(&["a", "b", "c"]);
        d.focus("b");
        let at = d.add_column("n", DEFAULT_WIDTH, None, true);
        assert_eq!(at, 2);
        assert_eq!(ids(&d), [["a"], ["b"], ["n"], ["c"]]);
        assert_eq!(d.active_pane().map(String::as_str), Some("n"));
    }

    #[test]
    fn removing_it_straight_away_returns_to_the_column_it_was_opened_from() {
        let mut d = desk(&["a", "b", "c"]);
        d.focus("c");
        d.add_column("n", DEFAULT_WIDTH, Some(0), true);
        assert!(d.remove("n"));
        assert_eq!(d.active_pane().map(String::as_str), Some("c"));
    }

    #[test]
    fn a_focus_move_forgets_where_the_column_was_opened_from() {
        let mut d = desk(&["a", "b", "c"]);
        d.focus("a");
        d.add_column("n", DEFAULT_WIDTH, None, true);
        d.focus_column(Side::Right);
        d.focus_column(Side::Left);
        d.remove("n");
        // Not back to a: the same index clamped, now b.
        assert_eq!(d.active_pane().map(String::as_str), Some("b"));
    }

    #[test]
    fn removing_the_active_column_activates_the_right_neighbour_or_the_left_when_last() {
        let mut d = desk(&["a", "b", "c"]);
        d.focus("b");
        d.remove("b");
        assert_eq!(d.active_pane().map(String::as_str), Some("c"));
        d.remove("c");
        assert_eq!(d.active_pane().map(String::as_str), Some("a"));
        d.remove("a");
        assert!(d.columns.is_empty());
        assert_eq!(d.active_pane(), None);
    }

    #[test]
    fn removing_a_column_left_of_the_active_one_keeps_the_same_column_active() {
        let mut d = desk(&["a", "b", "c"]);
        d.focus("c");
        d.remove("a");
        assert_eq!(d.active_pane().map(String::as_str), Some("c"));
    }

    #[test]
    fn adding_a_pane_appends_it_by_default() {
        let mut d = desk(&["a"]);
        d.add_pane(0, None, "b", false);
        d.add_pane(0, None, "c", false);
        assert_eq!(ids(&d), [["a", "b", "c"]]);
        assert_eq!(d.active_pane().map(String::as_str), Some("a"));
        d.add_pane(0, Some(0), "z", false);
        assert_eq!(d.active_pane().map(String::as_str), Some("a"), "stays on a");
    }

    #[test]
    fn removing_a_columns_last_pane_removes_the_column() {
        let mut d = desk(&["a", "b"]);
        d.remove("b");
        assert_eq!(ids(&d), [["a"]]);
    }

    #[test]
    fn removing_the_active_pane_activates_the_next_or_the_previous_when_last() {
        let mut d = desk(&["a"]);
        d.add_pane(0, None, "b", false);
        d.add_pane(0, None, "c", false);
        d.focus("b");
        d.remove("b");
        assert_eq!(d.active_pane().map(String::as_str), Some("c"));
        d.remove("c");
        assert_eq!(d.active_pane().map(String::as_str), Some("a"));
    }

    #[test]
    fn insert_puts_a_pane_in_a_new_column_or_into_one_and_activates_it() {
        let mut d = desk(&["a", "b"]);
        d.insert("n", Insert::NewColumn(0));
        assert_eq!(ids(&d), [vec!["n"], vec!["a"], vec!["b"]]);
        d.insert("m", Insert::InColumn { column: 2, pane: 0 });
        assert_eq!(ids(&d)[2], ["m", "b"]);
        assert_eq!(d.active_pane().map(String::as_str), Some("m"));
    }

    // --- consume and expel ---

    #[test]
    fn consume_or_expel_a_lone_pane_joins_the_end_of_the_column_beside() {
        let mut d = desk(&["a", "b", "c"]);
        d.add_pane(0, None, "a2", false);
        d.focus("b");
        assert!(d.consume_or_expel(Side::Left));
        assert_eq!(ids(&d), [vec!["a", "a2", "b"], vec!["c"]]);
        assert_eq!(d.active_pane().map(String::as_str), Some("b"));
        d.focus("c");
        assert!(d.consume_or_expel(Side::Left));
        assert_eq!(ids(&d), [["a", "a2", "b", "c"]]);
        let mut lone = desk(&["a"]);
        assert!(!lone.consume_or_expel(Side::Left), "nothing beside");
    }

    #[test]
    fn consume_or_expel_a_stacked_pane_leaves_as_its_own_column_on_that_side() {
        let mut d = desk(&["a", "z"]);
        d.add_pane(0, None, "b", true);
        assert!(d.consume_or_expel(Side::Right));
        assert_eq!(ids(&d), [["a"], ["b"], ["z"]]);
        assert_eq!(d.active_pane().map(String::as_str), Some("b"));
        let mut d = desk(&["a"]);
        d.add_pane(0, None, "b", true);
        d.consume_or_expel(Side::Left);
        assert_eq!(ids(&d), [["b"], ["a"]]);
    }

    #[test]
    fn consume_into_column_pulls_the_right_neighbours_first_pane() {
        let mut d = desk(&["a", "b"]);
        d.add_pane(1, None, "b2", false);
        assert!(d.consume_into_column());
        assert_eq!(ids(&d), [vec!["a", "b"], vec!["b2"]]);
        assert!(d.consume_into_column());
        assert_eq!(ids(&d), [["a", "b", "b2"]]);
        assert_eq!(d.active_pane().map(String::as_str), Some("a"));
        assert!(!d.consume_into_column());
    }

    #[test]
    fn expel_from_column_pushes_the_last_pane_out_right() {
        let mut d = desk(&["a", "z"]);
        d.add_pane(0, None, "b", false);
        assert!(d.expel_from_column());
        assert_eq!(ids(&d), [["a"], ["b"], ["z"]]);
        assert!(!d.expel_from_column(), "a lone pane stays");
    }

    #[test]
    fn moving_a_column_stops_at_the_ends() {
        let mut d = desk(&["a", "b", "c"]);
        assert!(!d.move_column(Side::Left));
        assert!(d.move_column(Side::Right));
        assert_eq!(ids(&d), [["b"], ["a"], ["c"]]);
        d.move_column_to(9);
        assert_eq!(ids(&d), [["b"], ["c"], ["a"]]);
        assert!(!d.move_column(Side::Right));
        assert_eq!(d.active_pane().map(String::as_str), Some("a"));
    }

    #[test]
    fn moving_a_pane_swaps_within_its_column() {
        let mut d = desk(&["a"]);
        d.add_pane(0, None, "b", false);
        assert!(!d.move_pane(Vert::Up));
        assert!(d.move_pane(Vert::Down));
        assert_eq!(ids(&d), [["b", "a"]]);
        assert!(!d.move_pane(Vert::Down));
    }

    // --- focus ---

    #[test]
    fn focus_left_and_right_stop_at_the_ends() {
        let mut d = desk(&["a", "b"]);
        assert!(!d.focus_column(Side::Left));
        assert!(d.focus_column(Side::Right));
        assert!(!d.focus_column(Side::Right));
        d.focus_column_first();
        assert_eq!(d.active, 0);
        d.focus_column_last();
        assert_eq!(d.active, 1);
    }

    #[test]
    fn focus_up_and_down_step_within_the_column_and_stop_at_its_ends() {
        let mut d = desk(&["a"]);
        d.add_pane(0, None, "b", false);
        assert!(!d.focus_pane(Vert::Up));
        assert!(d.focus_pane(Vert::Down));
        assert_eq!(d.active_pane().map(String::as_str), Some("b"));
        assert!(!d.focus_pane(Vert::Down), "the wall crosses desktops");
        assert!(d.focus("a") && !d.focus("nope"));
    }

    // --- the view ---

    #[test]
    fn fit_left_aligns_a_column_as_wide_as_the_view() {
        let mut d = desk(&["a", "b"]);
        d.focus("b");
        d.columns[1].full_width = true;
        let x = rect_of(&d, "b").min_x;
        close(d.view_target(VIEW.0, SP, Centering::Never, None), x - 10.0);
    }

    #[test]
    fn fit_leaves_a_column_already_in_view_where_it_is() {
        let mut d = desk(&["a", "b", "c"]);
        for c in &mut d.columns {
            c.width = Width::Proportion(1.0 / 3.0);
        }
        d.set_view_x(0.0, VIEW.0, SP);
        d.focus_column(Side::Right);
        close(d.view_target(VIEW.0, SP, Centering::Never, Some(0)), 0.0);
    }

    #[test]
    fn fit_brings_the_nearer_edge_into_view() {
        let mut d = desk(&["a", "b", "c"]);
        d.set_view_x(0.0, VIEW.0, SP);
        d.focus_column(Side::Right);
        d.focus_column(Side::Right);
        // c's right edge, pad clear of the view's: 1495 + 10 - 1000.
        let c = rect_of(&d, "c");
        close(
            d.view_target(VIEW.0, SP, Centering::Never, Some(0)),
            c.max_x + 10.0 - 1000.0,
        );
        // And back left: a's left edge, pad clear.
        let mut back = d.clone();
        back.set_view_x(505.0, VIEW.0, SP);
        back.focus_column_first();
        close(back.view_target(VIEW.0, SP, Centering::Never, Some(2)), 0.0);
    }

    #[test]
    fn centring_always_puts_the_column_in_the_middle() {
        let mut d = desk(&["a", "b"]);
        d.focus("b");
        let b = rect_of(&d, "b");
        close(
            d.view_target(VIEW.0, SP, Centering::Always, None),
            b.min_x + b.width() / 2.0 - 500.0,
        );
    }

    #[test]
    fn on_overflow_fits_when_both_columns_fit_and_centres_when_not() {
        let mut d = desk(&["a", "b", "c"]);
        d.set_view_x(0.0, VIEW.0, SP);
        d.focus_column(Side::Right);
        close(
            d.view_target(VIEW.0, SP, Centering::OnOverflow, Some(0)),
            0.0,
        );
        let mut far = desk(&["a", "b", "c"]);
        far.set_view_x(0.0, VIEW.0, SP);
        far.columns[1].width = Width::Proportion(2.0 / 3.0);
        far.focus_column(Side::Right);
        let b = rect_of(&far, "b");
        close(
            far.view_target(VIEW.0, SP, Centering::OnOverflow, Some(0)),
            b.min_x + b.width() / 2.0 - 500.0,
        );
    }

    #[test]
    fn the_view_offset_is_kept_relative_to_the_active_column() {
        let mut d = desk(&["a", "b"]);
        d.focus("b");
        d.set_view_x(300.0, VIEW.0, SP);
        close(d.view_offset, 300.0 - rect_of(&d, "b").min_x);
        close(d.view_x(VIEW.0, SP), 300.0);
    }

    // --- the drop rule ---

    #[test]
    fn a_drop_near_a_column_boundary_makes_a_new_column_there() {
        let d = desk(&["a", "b"]);
        // The gap between a (10..495) and b (505..990), mid-height.
        let at = d.insert_position(Point::new(499.0, 300.0), VIEW, SP);
        assert_eq!(at, Insert::NewColumn(1));
        assert_eq!(
            d.insert_position(Point::new(-50.0, 300.0), VIEW, SP),
            Insert::NewColumn(0),
            "before the strip"
        );
        assert_eq!(
            d.insert_position(Point::new(2000.0, 300.0), VIEW, SP),
            Insert::NewColumn(2),
            "past its end"
        );
    }

    #[test]
    fn a_drop_inside_a_column_near_a_pane_boundary_joins_it_there() {
        let mut d = desk(&["a", "b"]);
        d.add_pane(0, None, "a2", false);
        // a (10..290 tall) over a2 (300..590); x mid-column.
        let mid = Point::new(250.0, 294.0);
        assert_eq!(
            d.insert_position(mid, VIEW, SP),
            Insert::InColumn { column: 0, pane: 1 }
        );
        assert_eq!(
            d.insert_position(Point::new(250.0, 20.0), VIEW, SP),
            Insert::InColumn { column: 0, pane: 0 },
            "near the top"
        );
        assert_eq!(
            d.insert_position(Point::new(250.0, 585.0), VIEW, SP),
            Insert::InColumn { column: 0, pane: 2 },
            "near the bottom: the end"
        );
    }

    #[test]
    fn a_tie_between_a_column_and_a_pane_boundary_goes_to_the_column() {
        let d = desk(&["a", "b"]);
        // Judged at (40, 40): 30 from a's left edge (x = 10) and 30 from its top (y = 10).
        let p = Point::new(35.0, 35.0);
        assert_eq!(d.insert_position(p, VIEW, SP), Insert::NewColumn(0));
    }
}
