//! Terminal group model — tiling, freeform and split layouts — ported from
//! `wall/WallGroups.js` (model half, without Three.js `GroupFrame` meshes or
//! relay transport).
//!
//! A group gathers terminals under an optional name, an ordered member list,
//! and one of three layouts:
//! - [`GroupLayout::Tile`]: fills one world-space rectangle with an even grid
//!   of shown members, rows of `columns` cells `gap` apart (the last row's
//!   cells spread across its width), each member re-wrapped in whole cells to
//!   fill its own (2026-12-03; before, members packed at their own sizes and
//!   left holes). A tile is a split whose tree is that grid
//!   ([`crate::split::from_members`]), made again on every layout: its rect,
//!   its frame resize and its fill are a split's, and it has no dividers.
//! - [`GroupLayout::Freeform`]: leaves each member at its own canvas spot while
//!   moving them together when the group's header is dragged.
//! - [`GroupLayout::Split`]: partitions one world-space rectangle into binary
//!   panes ([`crate::split`]), re-wrapping each shown member in whole character
//!   cells inside its pane below optional title-bar room.
//!
//! A tile group can hold other groups (2026-12-03, `wall.group.nest`): each
//! nested group takes one cell of its parent's grid, after the parent's own
//! shown members, in creation order, and fills it as a tile or split fills
//! its rect, its frame and header inside the cell. Laying out any group lays
//! out its outermost one, cells first, then each nested group in its cell, so
//! nesting goes as deep as `groupNestDepth` allows with no other limit. A
//! nested group is still a flat entry in the store, linked by
//! [`Group::parent`]; deleting one lifts what it held one level up. A
//! group's header dragged onto another group's frame nests it there, and a
//! nested group's header drags it out of its cell (dropped on no group it
//! is unnested where it lands; [`Groups::drop_group`]).
//!
//! Host queries and side effects (terminal bounds, cell counts, cell stride,
//! visibility, resizing, placing a body, remembering positions, title-bar room)
//! flow through [`WallHost`].

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::str::FromStr;

use crate::geom::{Point, Rect};
use crate::layout::{self, Edges, Size, TileOptions, BAR_ROOM};
use crate::split::{
    self, Axis, BranchSide, Direction, Divider, DropZone, InsertSide, PaneMap, SplitDir, SplitNode,
    SplitPath,
};

/// Smallest cell grid a split pane allows (`MIN_PANE.cols` in `WallGroups.js`).
pub const MIN_PANE_COLS: u32 = 20;

/// Smallest row count a split pane allows (`MIN_PANE.rows` in `WallGroups.js`).
pub const MIN_PANE_ROWS: u32 = 5;

/// Fallback world Z for a group's backdrop frame before Z-stack assignment
/// (`DEFAULT_GROUP_Z` in `GroupFrame.js`).
pub const DEFAULT_GROUP_Z: f64 = -4.0;

/// Tolerance in world units for boundary/minimum comparisons (`EDGE_EPS`).
const EDGE_EPS: f64 = 1e-6;

/// Error returned when a group operation is refused (unknown group or terminal,
/// invalid column count or gap, split under `20×5`, or invalid layout move).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupError {
    message: String,
}

impl GroupError {
    pub fn new(message: impl Into<String>) -> GroupError {
        GroupError {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for GroupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GroupError {}

/// How a group arranges its members (unified with [`crate::config::GroupLayout`]).
pub use crate::config::GroupLayout;

/// Direction along which [`Groups::can_split`] and [`Groups::insert_pane`] cut
/// an existing pane (`'right' | 'down'`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SplitInsertDir {
    Right,
    Down,
}

impl SplitInsertDir {
    pub const fn as_str(self) -> &'static str {
        match self {
            SplitInsertDir::Right => "right",
            SplitInsertDir::Down => "down",
        }
    }

    const fn split_dir(self) -> SplitDir {
        match self {
            SplitInsertDir::Right => SplitDir::Row,
            SplitInsertDir::Down => SplitDir::Col,
        }
    }
}

impl FromStr for SplitInsertDir {
    type Err = GroupError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "right" => Ok(SplitInsertDir::Right),
            "down" => Ok(SplitInsertDir::Down),
            other => Err(GroupError::new(format!(
                "a split goes right or down, not '{other}'"
            ))),
        }
    }
}

/// Split-specific state stored on a [`Group`] (unified with [`crate::store::WallSplit`]).
pub use crate::store::WallSplit as GroupSplit;

/// Durable data shape of a terminal group (unified with [`crate::store::WallGroup`]).
pub use crate::store::WallGroup as Group;

/// Group-related wall configuration knobs (`WALL_CONFIG` subset read by `WallGroups.js`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GroupConfig {
    /// Default layout for newly created groups (`groupLayout`: `'tile'`).
    pub group_layout: GroupLayout,
    /// Default column count for new tiled groups (`0` = `ceil(sqrt(n))`).
    pub group_columns: usize,
    /// Default world-unit gap between tiled members (`groupGap`: `2.0`).
    pub group_gap: f64,
    /// World-unit padding around shown member footprints for the group backdrop (`groupPad`: `3.0`).
    pub group_pad: f64,
    /// World-unit gap between neighbouring panes in a split (`splitGap`: `0.5`).
    pub split_gap: f64,
    /// Title-bar room reserved above each split pane in terminal rows (`splitBarRows`: `1.25`).
    pub split_bar_rows: f64,
    /// Whether newly created splits show pane title bars (`splitBars`: `true`).
    pub split_bars: bool,
    /// How many levels of groups may nest, the outermost included
    /// (`groupNestDepth`: `3`).
    pub nest_depth: usize,
}

impl From<&crate::config::WallConfig> for GroupConfig {
    fn from(cfg: &crate::config::WallConfig) -> GroupConfig {
        GroupConfig {
            group_layout: cfg.group_layout,
            group_columns: cfg.group_columns.max(0.0) as usize,
            group_gap: cfg.group_gap,
            group_pad: cfg.group_pad,
            split_gap: cfg.split_gap,
            split_bar_rows: cfg.split_bar_rows,
            split_bars: cfg.split_bars,
            nest_depth: cfg.group_nest_depth.max(1.0) as usize,
        }
    }
}

impl Default for GroupConfig {
    fn default() -> GroupConfig {
        GroupConfig {
            group_layout: GroupLayout::Tile,
            group_columns: 0,
            group_gap: 2.0,
            group_pad: 3.0,
            split_gap: 0.5,
            split_bar_rows: 1.25,
            split_bars: true,
            nest_depth: 3,
        }
    }
}

/// Optional overrides passed to [`Groups::create`].
#[derive(Clone, Debug, Default)]
pub struct CreateGroupOptions {
    pub name: Option<String>,
    pub layout: Option<GroupLayout>,
    pub columns: Option<usize>,
    pub gap: Option<f64>,
}

/// Optional overrides passed to [`Groups::set_layout`].
#[derive(Clone, Copy, Debug, Default)]
pub struct SetLayoutOptions {
    pub columns: Option<usize>,
    pub gap: Option<f64>,
}

/// Per-edge world-unit room reserved inside a split pane beside its terminal
/// (used when an attached Agent View is open on that terminal).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PaneInset {
    pub left: f64,
    pub right: f64,
    pub top: f64,
    pub bottom: f64,
}

/// Tiling footprint metrics of one member (`_metricsOf` in `WallGroups.js`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TileMetrics {
    pub w: f64,
    pub h: f64,
    pub shift_x: f64,
    pub shift_y: f64,
    pub tile_box: Rect,
}

/// Snapshot of a terminal's live geometry on the wall.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerminalGeometry {
    /// Body top-left position (`grid.position` in JS).
    pub position: Point,
    /// World bounds of the terminal's body/panel (`wall.terminalRect(id)`).
    pub rect: Rect,
    /// Current character column count.
    pub cols: u32,
    /// Current character row count.
    pub rows: u32,
    /// World units per character cell (`grid.cellStride`).
    pub cell_stride: Point,
}

/// Host interface through which [`Groups`] queries and updates terminals on the wall.
pub trait WallHost {
    /// Group and split configuration knobs currently active on the wall.
    fn group_config(&self) -> GroupConfig {
        GroupConfig::default()
    }

    /// Live geometry of terminal `id`, or `None` if no such terminal exists on the wall.
    fn terminal(&self, id: &str) -> Option<TerminalGeometry>;

    /// Ordered list of terminal ids currently registered on the wall (`wall.order`).
    fn terminal_ids(&self) -> Vec<String> {
        Vec::new()
    }

    /// Whether terminal `id` is on the wall and not hidden (`wall.isShown(id)`).
    fn is_shown(&self, id: &str) -> bool {
        self.terminal(id).is_some()
    }

    /// Whether terminal `id` is currently drawn on the canvas (`wall.onCanvas(id)`).
    fn on_canvas(&self, id: &str) -> bool {
        self.is_shown(id)
    }

    /// Move terminal `id`'s body top-left to `pos` (`wall.placeBody(id, pos)`).
    fn place_body(&mut self, id: &str, pos: Point);

    /// Persist terminal `id`'s current position in durable state (`wall.rememberPosition(id)`).
    fn remember_position(&mut self, _id: &str) {}

    /// Resize terminal `id` to `cols × rows` character cells (`terminal.resize`).
    fn resize_terminal(&mut self, _id: &str, _cols: u32, _rows: u32) {}

    /// Restore terminal `id`'s visual box size after leaving a group (no-op for owned
    /// terminals; restores non-owner `Attach`/`Watch` panels to their durable canvas size).
    fn restore_terminal_box(&mut self, _id: &str) {}

    /// Set or clear the capped title-bar world height on terminal `id`
    /// (`wall.names?.setBarRoom(id, room)`).
    fn set_bar_room(&mut self, _id: &str, _room: Option<f64>) {}

    /// Solo fullscreen terminal id (`wall.fullscreen?.id`), if single-pane fullscreen is active.
    fn fullscreen_terminal_id(&self) -> Option<&str> {
        None
    }

    /// Fullscreen group id (`wall.fullscreen?.groupId`), if group fullscreen is active.
    fn fullscreen_group_id(&self) -> Option<&str> {
        None
    }

    /// Active fullscreen split rectangle override (`wall.fullscreen?.splitRectForGroup(g)`).
    fn fullscreen_split_rect(&self, _group: &Group) -> Option<Rect> {
        None
    }

    /// Re-fit active fullscreen view when its fullscreen group changes (`wall.fullscreen.refit()`).
    fn refit_fullscreen(&mut self) {}

    /// Per-edge inset reserved inside `id`'s split pane for an open Agent View.
    fn agent_inset(&self, _id: &str) -> PaneInset {
        PaneInset::default()
    }

    /// Custom tile footprint metrics when an Agent View is attached to `id`.
    fn agent_tile_metrics(&self, _id: &str) -> Option<TileMetrics> {
        None
    }

    /// Window rectangle (body + title bar) of `id` on the canvas at `zoom` for `frame_rect`.
    fn canvas_window_rect(&self, id: &str, _zoom: f64) -> Option<Rect> {
        let term = self.terminal(id)?;
        Some(Rect {
            max_y: term.rect.max_y + BAR_ROOM,
            ..term.rect
        })
    }

    /// Full footprint rectangle (window + open Agent View) of `id` on the canvas at `zoom`.
    fn canvas_footprint_rect(&self, id: &str, zoom: f64) -> Option<Rect> {
        self.canvas_window_rect(id, zoom)
    }

    /// World height of group `gid`'s header bar at `zoom` (defaults to [`BAR_ROOM`]).
    fn group_header_height(&self, _gid: &str, _zoom: f64) -> f64 {
        BAR_ROOM
    }
}

/// Captured state at the start of dragging a group by its header (`dragStart`).
#[derive(Clone, Debug, PartialEq)]
pub struct GroupDrag {
    pub gid: String,
    pub members: Vec<(String, Point)>,
    pub origin: Option<Point>,
    pub delta: Option<Point>,
    /// The groups nested in it and where each started: they move with it.
    pub nested: Vec<(String, Point)>,
}

/// Preview and target index for a dragged tiled member (`tileDrop`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TileDrop {
    pub to: usize,
    pub rect: Rect,
}

/// Divider hit returned by [`Groups::divider_at`].
#[derive(Clone, Debug, PartialEq)]
pub struct GroupDivider {
    pub gid: String,
    pub divider: Divider,
}

/// Inner divider reference returned by [`Groups::split_edge`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DividerTarget {
    pub path: SplitPath,
    pub axis: Axis,
}

/// Classification of a border press on a split pane (`splitEdge`): either an
/// outer boundary edge of the whole split or an inner divider next to the pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitEdgeTarget {
    pub gid: String,
    pub outer: Option<Edges>,
    pub divider: Option<DividerTarget>,
}

/// Preview and resulting tree when dropping split pane `id` at a world point (`paneDrop`).
#[derive(Clone, Debug, PartialEq)]
pub struct PaneDrop {
    pub gid: String,
    pub at: String,
    pub zone: DropZone,
    pub tree: SplitNode,
    pub rect: Rect,
    pub fits: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct SplitShape {
    tree: SplitNode,
    w: f64,
    h: f64,
}

#[derive(Clone, Debug, PartialEq)]
struct FitMemo {
    before: SplitShape,
    after: SplitShape,
}

struct SplitPlan {
    gid: String,
    next: Group,
    touched: Vec<String>,
}

/// Natural numeric suffix of a group id (`"g-3"` -> `3`, else `0`).
fn group_numeral(gid: &str) -> u64 {
    gid.chars()
        .skip(2)
        .collect::<String>()
        .trim()
        .parse::<u64>()
        .unwrap_or(0)
}

/// Collection of terminal groups and the operations that create, arrange, resize,
/// and rearrange them on a [`WallHost`].
#[derive(Clone, Debug, Default)]
pub struct Groups {
    groups: HashMap<String, Group>,
    group_z: HashMap<String, f64>,
    fit_memo: HashMap<String, FitMemo>,
    /// Allocated column count that each top-level tile group's `split.w` is currently sized for.
    /// Kept intact across hides and explicit `set_columns` reflows so hiding/showing or reflowing
    /// never ratchets `split.w`; updated inside [`Groups::tile_grid`] when member/child count
    /// grows past or drops below the allocated columns.
    tile_cols: HashMap<String, usize>,
    /// Groups that held a group since deleted, whose cells are laid out again
    /// at the end of the change ([`Groups::relayout_stale`]).
    stale: Vec<String>,
}

impl Groups {
    /// Create an empty group model.
    pub fn new() -> Groups {
        Groups::default()
    }

    /// Hydrate `Groups` from persisted `WallStore` group entries, normalizing
    /// a freeform entry's `split` field to `None` (a split and a tile keep
    /// their rect).
    pub fn from_map(mut groups: HashMap<String, Group>) -> Groups {
        for group in groups.values_mut() {
            if !matches!(group.layout, GroupLayout::Split | GroupLayout::Tile) {
                group.split = None;
            }
        }
        // A parent that is gone, or a chain that comes back round (a hand-edited
        // store), leaves the group unnested; a loop is broken at its oldest.
        let mut gids: Vec<String> = groups.keys().cloned().collect();
        gids.sort_by(|a, b| {
            group_numeral(a)
                .cmp(&group_numeral(b))
                .then_with(|| a.cmp(b))
        });
        for gid in gids {
            let mut at = groups[&gid].parent.clone();
            let mut seen = HashSet::from([gid.clone()]);
            let mut sound = true;
            while let Some(p) = at {
                if !seen.insert(p.clone()) || !groups.contains_key(&p) {
                    sound = false;
                    break;
                }
                at = groups[&p].parent.clone();
            }
            if !sound {
                if let Some(group) = groups.get_mut(&gid) {
                    group.parent = None;
                }
            }
        }
        let mut tile_cols = HashMap::new();
        for (gid, group) in &groups {
            if group.layout == GroupLayout::Tile && group.parent.is_none() {
                if let Some(split) = group.split.as_ref() {
                    let child_count = groups
                        .values()
                        .filter(|c| c.parent.as_deref() == Some(gid.as_str()))
                        .count();
                    let target =
                        Self::tile_target_cols(group.columns, group.members.len(), child_count);
                    let cols = Self::tile_tree_cols(&split.tree).max(target);
                    tile_cols.insert(gid.clone(), cols);
                }
            }
        }
        Groups {
            groups,
            group_z: HashMap::new(),
            fit_memo: HashMap::new(),
            tile_cols,
            stale: Vec::new(),
        }
    }

    /// Borrow all stored groups by group id (for persistence / inspection).
    pub fn as_map(&self) -> &HashMap<String, Group> {
        &self.groups
    }

    /// Consume `Groups` and return its underlying group map.
    pub fn into_map(self) -> HashMap<String, Group> {
        self.groups
    }

    /// Parse a cardinal movement direction (`"left"`, `"right"`, `"up"`, `"down"`)
    /// with the exact error message of `WallGroups.movePane`.
    pub fn parse_move_dir(raw: &str) -> Result<Direction, GroupError> {
        match raw {
            "left" => Ok(Direction::Left),
            "right" => Ok(Direction::Right),
            "up" => Ok(Direction::Up),
            "down" => Ok(Direction::Down),
            other => Err(GroupError::new(format!(
                "a pane moves left, right, up or down, not '{other}'"
            ))),
        }
    }

    // ── reading ──────────────────────────────────────────────────────────────

    /// Every group id in creation/numeral order (`g-1`, `g-2`, ...).
    pub fn ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.groups.keys().cloned().collect();
        ids.sort_by(|a, b| {
            group_numeral(a)
                .cmp(&group_numeral(b))
                .then_with(|| a.cmp(b))
        });
        ids
    }

    /// Non-failing group lookup (`WallStore.group(gid)`).
    pub fn group(&self, gid: &str) -> Option<&Group> {
        self.groups.get(gid)
    }

    /// Lookup group `gid`, returning an error when it does not exist (`WallGroups.get(gid)`).
    pub fn get(&self, gid: &str) -> Result<&Group, GroupError> {
        self.groups
            .get(gid)
            .ok_or_else(|| GroupError::new(format!("no group '{gid}'")))
    }

    /// Group id containing terminal `id`, if any (`WallStore.groupOf(id)`).
    pub fn group_of(&self, id: &str) -> Option<String> {
        for gid in self.ids() {
            if let Some(group) = self.groups.get(&gid) {
                if group.members.iter().any(|member| member == id) {
                    return Some(gid);
                }
            }
        }
        None
    }

    /// Display name of group `gid`: its custom name when non-empty, else named
    /// for its first shown terminal and how many other cells are shown in it,
    /// nested groups included (`"planner +3"`, or `"planner"` alone; 2026-12-08);
    /// `shown_name` names a terminal, `None` when it is gone or hidden. A group
    /// whose terminals are all out of sight is named for its first nested group
    /// that has a name to give (`lead_name`, counted once), and one with
    /// nothing shown is `"group N"`. A team's group carries its lead's name as
    /// its custom name.
    pub fn name_of(
        &self,
        gid: &str,
        shown_name: &dyn Fn(&str) -> Option<String>,
    ) -> Result<String, GroupError> {
        let group = self.get(gid)?;
        if !group.name.is_empty() {
            return Ok(group.name.clone());
        }
        let terminals: Vec<String> = group
            .members
            .iter()
            .filter_map(|id| shown_name(id))
            .collect();
        let children: Vec<String> = self
            .children(gid)
            .iter()
            .filter_map(|child| self.lead_name(child, shown_name))
            .collect();
        let shown = terminals.len() + children.len();
        let Some(first) = terminals.first().or(children.first()) else {
            return Ok(format!("group {}", group_numeral(gid)));
        };
        Ok(match shown {
            1 => first.clone(),
            n => format!("{first} +{}", n - 1),
        })
    }

    /// The name a nested group lends its parent's: its custom name, else its
    /// first shown terminal's, else its first nested group's; `None` when
    /// nothing in it is shown. No count: the parent counts the group as one cell.
    fn lead_name(&self, gid: &str, shown_name: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        let group = self.groups.get(gid)?;
        let shown = group
            .members
            .iter()
            .find_map(|id| shown_name(id))
            // Bounded: `from_map` and `nest` keep chains acyclic.
            .or_else(|| {
                self.children(gid)
                    .iter()
                    .find_map(|child| self.lead_name(child, shown_name))
            })?;
        Some(if group.name.is_empty() {
            shown
        } else {
            group.name.clone()
        })
    }

    /// Whether terminal `id`'s spot is owned by a tiled group.
    pub fn tiles(&self, id: &str) -> bool {
        self.group_of(id)
            .and_then(|gid| self.groups.get(&gid))
            .is_some_and(|group| group.layout == GroupLayout::Tile)
    }

    /// Whether terminal `id` is a pane of a split group.
    pub fn splits(&self, id: &str) -> bool {
        self.group_of(id)
            .and_then(|gid| self.groups.get(&gid))
            .is_some_and(|group| group.layout == GroupLayout::Split)
    }

    /// Members of group `gid` that are currently on the wall and shown, in tiling order.
    pub fn shown_members<W: WallHost>(
        &self,
        wall: &W,
        gid: &str,
    ) -> Result<Vec<String>, GroupError> {
        let group = self.get(gid)?;
        Ok(group
            .members
            .iter()
            .filter(|id| wall.is_shown(id))
            .cloned()
            .collect())
    }

    /// The group `gid` is nested in, if any.
    pub fn parent_of(&self, gid: &str) -> Option<&str> {
        self.groups.get(gid)?.parent.as_deref()
    }

    /// The groups nested directly in `gid`, in creation order.
    pub fn children(&self, gid: &str) -> Vec<String> {
        self.ids()
            .into_iter()
            .filter(|g| self.parent_of(g) == Some(gid))
            .collect()
    }

    /// The outermost group holding `gid` (`gid` itself when it is not nested).
    pub fn root_of(&self, gid: &str) -> String {
        let mut at = gid.to_string();
        // Bounded: `from_map` and `nest` keep chains acyclic.
        for _ in 0..=self.groups.len() {
            match self.parent_of(&at) {
                Some(p) => at = p.to_string(),
                None => break,
            }
        }
        at
    }

    /// How many groups hold `gid`: 0 when it is not nested.
    pub fn nest_level(&self, gid: &str) -> usize {
        let mut level = 0;
        let mut at = gid;
        while let Some(p) = self.parent_of(at) {
            level += 1;
            at = p;
            if level > self.groups.len() {
                break;
            }
        }
        level
    }

    /// `gid` and every group nested in it, outermost first.
    pub fn subtree(&self, gid: &str) -> Vec<String> {
        let mut out = vec![gid.to_string()];
        let mut i = 0;
        while i < out.len() {
            let kids = self.children(&out[i]);
            out.extend(kids);
            i += 1;
        }
        out
    }

    /// How many levels of groups `gid` makes, itself included.
    fn nest_height(&self, gid: &str) -> usize {
        1 + self
            .children(gid)
            .iter()
            .map(|c| self.nest_height(c))
            .max()
            .unwrap_or(0)
    }

    /// Whether `gid`, or a group nested in it, has a shown member.
    pub fn has_shown<W: WallHost>(&self, wall: &W, gid: &str) -> bool {
        self.subtree(gid).iter().any(|g| {
            self.groups
                .get(g)
                .is_some_and(|group| group.members.iter().any(|id| wall.is_shown(id)))
        })
    }

    /// The cells group `gid` lays out: its shown members, then the groups
    /// nested in it that show anything, in creation order.
    pub fn cells<W: WallHost>(&self, wall: &W, gid: &str) -> Result<Vec<String>, GroupError> {
        let mut cells = self.shown_members(wall, gid)?;
        cells.extend(
            self.children(gid)
                .into_iter()
                .filter(|child| self.has_shown(wall, child)),
        );
        Ok(cells)
    }

    /// Whether a shown member of `gid`, or of a group nested in it, has an
    /// agent view open to make room for.
    fn viewing<W: WallHost>(&self, wall: &W, gid: &str) -> bool {
        self.subtree(gid).iter().any(|g| {
            self.groups.get(g).is_some_and(|group| {
                group
                    .members
                    .iter()
                    .filter(|id| wall.is_shown(id))
                    .any(|id| {
                        let inset = wall.agent_inset(id);
                        inset.left + inset.right + inset.top + inset.bottom > 0.0
                    })
            })
        })
    }

    /// Whether `leaf` of `group`'s grid is a nested group's cell.
    fn is_nested_cell(&self, group: &Group, leaf: &str) -> bool {
        !group.members.iter().any(|m| m == leaf) && self.groups.contains_key(leaf)
    }

    /// Forget a terminal completely (called when `WallStore.forget` / `prune`
    /// drops a dead terminal): removes it from any group, collapses any split
    /// tree so its sibling takes the room, and deletes any group left empty.
    pub fn forget_terminal(&mut self, id: &str) {
        if let Some(gid) = self.group_of(id) {
            self.drop_members_from_store(&gid, &[id.to_string()]);
        }
    }

    /// The group agent `lead`'s team is (`wall.agents.teams`), if any.
    pub fn team_of(&self, lead: &str) -> Option<String> {
        self.ids().into_iter().find(|g| {
            self.groups
                .get(g)
                .is_some_and(|x| x.team.as_deref() == Some(lead))
        })
    }

    /// Mark group `gid` as agent `lead`'s team, or as no team's.
    pub fn set_team(&mut self, gid: &str, lead: Option<&str>) -> Result<(), GroupError> {
        let group = self
            .groups
            .get_mut(gid)
            .ok_or_else(|| GroupError::new(format!("no group '{gid}'")))?;
        group.team = lead.map(str::to_owned);
        Ok(())
    }

    /// Put member `id` of tile group `gid` in its first cell (a team's lead
    /// whose terminal came after its team formed). Other layouts are left.
    pub fn put_first<W: WallHost>(
        &mut self,
        wall: &mut W,
        gid: &str,
        id: &str,
    ) -> Result<(), GroupError> {
        let mut group = self.get(gid)?.clone();
        if group.layout != GroupLayout::Tile
            || group.members.first().map(String::as_str) == Some(id)
        {
            return Ok(());
        }
        let Some(at) = group.members.iter().position(|m| m == id) else {
            return Ok(());
        };
        let member = group.members.remove(at);
        group.members.insert(0, member);
        self.commit(wall, gid, group, &[])
    }

    // ── changing ─────────────────────────────────────────────────────────────

    /// Gather terminals `ids` into a new group (moving them out of any existing
    /// groups) and lay them out. Returns the new group's id (`"g-1"`, ...).
    pub fn create<W: WallHost, S: AsRef<str>>(
        &mut self,
        wall: &mut W,
        ids: &[S],
        options: CreateGroupOptions,
    ) -> Result<String, GroupError> {
        self.create_with_children(wall, ids, &[] as &[&str], options)
    }

    /// Gather terminals `ids` and initial nested child groups `children` into a new
    /// group, packing members and children together in a single `tile_grid` pass so
    /// neither members nor nested sub-teams are clamped to a narrower initial width.
    pub fn create_with_children<W: WallHost, S: AsRef<str>, C: AsRef<str>>(
        &mut self,
        wall: &mut W,
        ids: &[S],
        children: &[C],
        options: CreateGroupOptions,
    ) -> Result<String, GroupError> {
        let members = self.validate_terminals(wall, ids)?;
        if members.is_empty() {
            return Err(GroupError::new("a group needs at least one terminal"));
        }
        let cfg = wall.group_config();
        let gid = self.new_group_id();
        let layout = options.layout.unwrap_or(cfg.group_layout);
        let max_depth = cfg.nest_depth.max(1);
        let mut valid_children: Vec<String> = Vec::new();
        if layout == GroupLayout::Tile {
            for child_ref in children {
                let child_id = child_ref.as_ref();
                if child_id == gid || valid_children.iter().any(|c| c == child_id) {
                    continue;
                }
                if self.groups.contains_key(child_id) && self.nest_height(child_id) < max_depth {
                    valid_children.push(child_id.to_string());
                }
            }
        }
        let total_cells = members.len() + valid_children.len();
        let columns = options.columns.unwrap_or_else(|| {
            if cfg.group_columns > 0 {
                cfg.group_columns
            } else {
                ((total_cells as f64).sqrt().ceil()) as usize
            }
        });
        let name = options.name.unwrap_or_default().trim().to_string();
        let gap = options.gap.unwrap_or(cfg.group_gap);

        let mut group = Group {
            parent: None,
            team: None,
            name,
            layout,
            columns,
            gap,
            origin: None,
            members: members.clone(),
            split: None,
        };
        if layout == GroupLayout::Split {
            if !members.iter().any(|id| wall.is_shown(id)) {
                return Err(GroupError::new("a split needs its terminals on the wall"));
            }
            for id in &members {
                if self.group_of(id).is_some() {
                    wall.restore_terminal_box(id);
                }
            }
            let probe = Group {
                layout: GroupLayout::Tile,
                ..group
            };
            group = self.as_split(wall, probe)?;
        } else {
            Self::check_group(&group)?;
            for id in &members {
                if self.group_of(id).is_some() {
                    wall.restore_terminal_box(id);
                }
            }
            group.origin = self.origin_of(wall, &members);
        }

        let mut prev_parents: Vec<String> = Vec::new();
        for child_id in &valid_children {
            if let Some(c) = self.groups.get(child_id).cloned() {
                if c.layout == GroupLayout::Freeform {
                    let _ = self.set_layout(
                        wall,
                        child_id,
                        GroupLayout::Tile,
                        SetLayoutOptions::default(),
                    );
                }
            }
            if let Some(c) = self.groups.get(child_id).cloned() {
                if let Some(was) = c.parent.clone() {
                    if !prev_parents.contains(&was) {
                        prev_parents.push(was);
                    }
                }
                self.groups.insert(
                    child_id.clone(),
                    Group {
                        parent: Some(gid.clone()),
                        ..c
                    },
                );
            }
        }

        let mut touched = self.groups_of(&members);
        for was in prev_parents {
            if !touched.contains(&was) {
                touched.push(was);
            }
        }
        self.commit(wall, &gid, group, &touched)?;
        for was in &touched {
            if self.groups.contains_key(was) {
                self.prune_empty(was);
            }
        }
        self.relayout_stale(wall)?;
        Ok(gid)
    }

    /// Append terminals `ids` to group `gid` (removing them from any other
    /// group they belonged to).
    pub fn add<W: WallHost, S: AsRef<str>>(
        &mut self,
        wall: &mut W,
        gid: &str,
        ids: &[S],
    ) -> Result<(), GroupError> {
        let group = self.get(gid)?.clone();
        let validated = self.validate_terminals(wall, ids)?;
        let more: Vec<String> = validated
            .into_iter()
            .filter(|id| !group.members.contains(id))
            .collect();

        if group.layout == GroupLayout::Split {
            let split = group
                .split
                .as_ref()
                .ok_or_else(|| GroupError::new("a split needs its rect"))?;
            let mut tree = split.tree.clone();
            for id in &more {
                let current_leaves = split::leaves(&tree);
                let Some(last) = current_leaves.last() else {
                    return Err(GroupError::new("a split needs at least one terminal"));
                };
                let probe_group = Group {
                    split: Some(GroupSplit {
                        tree: tree.clone(),
                        ..split.clone()
                    }),
                    ..group.clone()
                };
                let panes = self.pane_rects_of(wall, &probe_group);
                let dir = match panes.get(last) {
                    Some(rect) if rect.width() >= rect.height() => SplitDir::Row,
                    _ => SplitDir::Col,
                };
                tree = split::insert(&tree, last, id, dir, InsertSide::After);
            }
            let next_members = split::leaves(&tree);
            let next = Group {
                members: next_members,
                split: Some(GroupSplit {
                    tree,
                    ..split.clone()
                }),
                ..group
            };
            self.ensure_fits(
                wall,
                &next,
                &format!("no room in group '{gid}' for {} more pane(s)", more.len()),
            )?;
            let touched = self.groups_of(&more);
            self.commit(wall, gid, next, &touched)?;
            return Ok(());
        }

        let mut members = group.members.clone();
        members.extend(more.iter().cloned());
        let touched = self.groups_of(&more);
        self.commit(wall, gid, Group { members, ..group }, &touched)
    }

    /// Remove terminals `ids` from whichever groups they belong to, leaving
    /// their positions untouched and deleting any group left with no members.
    pub fn remove<W: WallHost, S: AsRef<str>>(
        &mut self,
        wall: &mut W,
        ids: &[S],
    ) -> Result<(), GroupError> {
        let mut by_group: Vec<(String, Vec<String>)> = Vec::new();
        for id_ref in ids {
            let id = id_ref.as_ref();
            let Some(gid) = self.group_of(id) else {
                return Err(GroupError::new(format!("'{id}' is in no group")));
            };
            if let Some((_, list)) = by_group.iter_mut().find(|(g, _)| *g == gid) {
                list.push(id.to_string());
            } else {
                by_group.push((gid, vec![id.to_string()]));
            }
        }

        for (gid, out) in by_group {
            let group = self.get(&gid)?.clone();
            let members: Vec<String> = group
                .members
                .iter()
                .filter(|id| !out.contains(id))
                .cloned()
                .collect();
            let children = self.children(&gid);
            if members.is_empty() && children.is_empty() {
                self.delete_group_from_store(&gid);
                for id in &out {
                    wall.restore_terminal_box(id);
                }
                continue;
            }
            let any_shown = members.iter().any(|id| wall.is_shown(id))
                || children.iter().any(|c| self.has_shown(wall, c));
            let next_split = if group.layout == GroupLayout::Tile {
                if any_shown {
                    // Let `tile_grid` (the single owner of tile geometry) diff `old_rows -> new_rows`
                    // from the previous `split.tree` and resize `split.h` cleanly on `commit`.
                    group.split
                } else {
                    let tile_tree =
                        split::from_members(&members, group.columns.min(members.len()).max(1)).ok();
                    group.split.map(|mut split| {
                        if let Some(next_tree) = tile_tree {
                            let old_rows = Self::tile_tree_rows(&split.tree);
                            let new_rows = Self::tile_tree_rows(&next_tree);
                            Self::resize_tile_height_for_rows(
                                &mut split,
                                group.parent.as_deref(),
                                group.gap,
                                old_rows,
                                new_rows,
                            );
                            let target_cols = Self::tile_target_cols(
                                group.columns,
                                members.len(),
                                children.len(),
                            );
                            let alloc_cols =
                                self.tile_cols.get(&gid).copied().unwrap_or_else(|| {
                                    Self::tile_tree_cols(&split.tree).max(target_cols)
                                });
                            if group.parent.is_none()
                                && target_cols < alloc_cols
                                && group.columns >= alloc_cols
                            {
                                Self::resize_tile_width_for_cols(
                                    &mut split,
                                    group.parent.as_deref(),
                                    group.gap,
                                    alloc_cols,
                                    target_cols,
                                );
                                self.tile_cols.insert(gid.clone(), target_cols);
                            }
                            split.tree = next_tree;
                        }
                        split
                    })
                }
            } else {
                group.split.map(|split| {
                    let next_tree = out.iter().fold(split.tree, |tree, id| {
                        split::remove(&tree, id).unwrap_or(tree)
                    });
                    GroupSplit {
                        tree: next_tree,
                        ..split
                    }
                })
            };
            self.commit(
                wall,
                &gid,
                Group {
                    members,
                    split: next_split,
                    ..group
                },
                &[],
            )?;
            for id in &out {
                wall.restore_terminal_box(id);
            }
        }
        self.relayout_stale(wall)?;
        self.sync_bars(wall);
        Ok(())
    }

    /// Dissolve group `gid` while leaving all its member terminals where they
    /// sit. What it held goes one level up: the groups nested in it to its
    /// parent, or unnested; and when it is nested, its terminals to its
    /// parent, which fills the cell with them.
    pub fn ungroup<W: WallHost>(&mut self, wall: &mut W, gid: &str) -> Result<(), GroupError> {
        let group = self.get(gid)?.clone();
        // Its terminals go up first, so a parent holding nothing else is
        // not pruned with it.
        if let Some(up) = group.parent.as_deref().and_then(|p| self.groups.get_mut(p)) {
            up.members.extend(group.members.iter().cloned());
        } else {
            for id in &group.members {
                wall.restore_terminal_box(id);
            }
        }
        self.delete_group_from_store(gid);
        self.relayout_stale(wall)?;
        self.sync_bars(wall);
        Ok(())
    }

    /// Nest group `child` in group `parent`, where it takes one cell after
    /// the parent's own members (`wall.group.nest`). A freeform parent or
    /// child is tiled first; a split parent is refused (its panes are
    /// terminals). Refused past `groupNestDepth` levels, or when `parent`
    /// is `child` or nested in it.
    pub fn nest<W: WallHost>(
        &mut self,
        wall: &mut W,
        child: &str,
        parent: &str,
    ) -> Result<(), GroupError> {
        let c = self.get(child)?.clone();
        let p = self.get(parent)?.clone();
        if child == parent {
            return Err(GroupError::new(format!("'{child}' cannot hold itself")));
        }
        if self.subtree(child).iter().any(|g| g == parent) {
            return Err(GroupError::new(format!(
                "'{parent}' is inside '{child}': unnest it first"
            )));
        }
        if c.parent.as_deref() == Some(parent) {
            return Ok(());
        }
        if p.layout == GroupLayout::Split {
            return Err(GroupError::new(format!(
                "a split's panes are terminals: tile '{parent}' to nest in it"
            )));
        }
        let max = wall.group_config().nest_depth.max(1);
        let levels = self.nest_level(parent) + 1 + self.nest_height(child);
        if levels > max {
            return Err(GroupError::new(format!(
                "nesting '{child}' in '{parent}' makes {levels} levels; groupNestDepth is {max}"
            )));
        }
        if p.layout == GroupLayout::Freeform {
            self.set_layout(wall, parent, GroupLayout::Tile, SetLayoutOptions::default())?;
        }
        if c.layout == GroupLayout::Freeform {
            self.set_layout(wall, child, GroupLayout::Tile, SetLayoutOptions::default())?;
        }
        let was = c.parent.clone();
        let c = self.get(child)?.clone();
        self.tile_cols.remove(child);
        self.groups.insert(
            child.to_string(),
            Group {
                parent: Some(parent.to_string()),
                ..c
            },
        );
        if let Some(was) = was.filter(|w| self.groups.contains_key(w)) {
            self.relayout(wall, &was)?;
            self.prune_empty(&was);
        }
        self.relayout(wall, parent)?;
        self.relayout_stale(wall)?;
        self.sync_bars(wall);
        Ok(())
    }

    /// The group group `gid`, dragged by its header, would nest in if dropped
    /// at `world`: the frontmost frame holding `world` that is not `gid`'s or
    /// one nested in it.
    pub fn group_drop_target<W: WallHost>(
        &self,
        wall: &W,
        gid: &str,
        world: Point,
        zoom: f64,
    ) -> Option<String> {
        let dragged = self.subtree(gid);
        self.ids()
            .into_iter()
            .filter(|g| !dragged.contains(g))
            .filter(|g| {
                self.frame_rect(wall, g, zoom, None)
                    .ok()
                    .flatten()
                    .is_some_and(|r| r.contains(world))
            })
            .max_by(|a, b| self.depth_of(a).total_cmp(&self.depth_of(b)))
    }

    /// Finish dragging group `gid` by its header (after
    /// [`Groups::drag_end`]), let go over group `into`'s frame or none.
    ///
    /// `nest` is the grouping key held at release (`⌃⌥`, 2026-12-04):
    /// the only drop that changes what holds a group. With it, over another
    /// group it nests there, and over no group a nested one comes out to the
    /// top level where it was dropped; a refused nest puts it back where it
    /// was, a nested group in its cell and an outermost one moved back by
    /// `moved_by`, how far the drag took it. Without it nothing changes
    /// hands: a nested group goes back to its cell wherever it was dropped,
    /// and an outermost one stays where it was moved. Over its own parent it
    /// goes back to its cell either way.
    pub fn drop_group<W: WallHost>(
        &mut self,
        wall: &mut W,
        gid: &str,
        into: Option<&str>,
        nest: bool,
        moved_by: Option<Point>,
    ) -> Result<(), GroupError> {
        let parent = self.get(gid)?.parent.clone();
        match into {
            Some(target) if parent.as_deref() == Some(target) => self.relayout(wall, gid)?,
            Some(target) if nest => {
                if let Err(err) = self.nest(wall, gid, target) {
                    match (parent.is_none(), moved_by) {
                        (true, Some(by)) => self.move_group(wall, gid, -by.x, -by.y)?,
                        _ => self.relayout(wall, gid)?,
                    }
                    return Err(err);
                }
            }
            None if nest => {
                let Some(parent) = parent else {
                    return Ok(());
                };
                if let Some(group) = self.groups.get_mut(gid) {
                    group.parent = None;
                }
                self.relayout(wall, &parent)?;
                self.prune_empty(&parent);
                self.relayout(wall, gid)?;
                self.relayout_stale(wall)?;
                self.sync_bars(wall);
            }
            // A plain drop: a nested group back in its cell.
            _ if parent.is_some() => self.relayout(wall, gid)?,
            _ => {}
        }
        Ok(())
    }

    /// Take group `child` out of the group it is nested in, one level up
    /// (`wall.group.unnest`). Out of its outermost group, it is set beside
    /// that group's frame, its top level with it.
    pub fn unnest<W: WallHost>(&mut self, wall: &mut W, child: &str) -> Result<(), GroupError> {
        let c = self.get(child)?.clone();
        let Some(parent) = c.parent.clone() else {
            return Err(GroupError::new(format!("'{child}' is not nested")));
        };
        let grand = self.parent_of(&parent).map(str::to_string);
        let root = self.root_of(&parent);
        self.groups.insert(
            child.to_string(),
            Group {
                parent: grand.clone(),
                ..c
            },
        );
        self.relayout(wall, &parent)?;
        self.prune_empty(&parent);
        if grand.is_none() && self.groups.contains_key(&root) {
            let beside = (
                self.frame_rect(wall, &root, 1.0, None)?,
                self.frame_rect(wall, child, 1.0, None)?,
            );
            if let (Some(outer), Some(own)) = beside {
                let gap = wall
                    .group_config()
                    .group_gap
                    .max(wall.group_config().group_pad);
                self.move_group(
                    wall,
                    child,
                    outer.max_x + gap - own.min_x,
                    outer.max_y - own.max_y,
                )?;
            }
        }
        self.relayout_stale(wall)?;
        self.sync_bars(wall);
        Ok(())
    }

    /// Switch group `gid`'s layout (`tile`, `freeform`, or `split`), optionally
    /// updating `columns` and `gap`.
    pub fn set_layout<W: WallHost>(
        &mut self,
        wall: &mut W,
        gid: &str,
        layout: GroupLayout,
        options: SetLayoutOptions,
    ) -> Result<(), GroupError> {
        let current = self.get(gid)?.clone();
        if layout != GroupLayout::Tile && !self.children(gid).is_empty() {
            return Err(GroupError::new(format!(
                "'{gid}' holds groups, so it tiles: unnest them first"
            )));
        }
        if layout == GroupLayout::Freeform && current.parent.is_some() {
            return Err(GroupError::new(format!(
                "'{gid}' is nested, so it fills its cell: unnest it first"
            )));
        }
        let mut next = Group {
            layout,
            columns: options.columns.unwrap_or(current.columns),
            gap: options.gap.unwrap_or(current.gap),
            // A tile keeps a split's rect, and a split a tile's.
            split: if matches!(layout, GroupLayout::Split | GroupLayout::Tile) {
                current.split.clone()
            } else {
                None
            },
            ..current.clone()
        };
        if layout == GroupLayout::Split && current.layout != GroupLayout::Split {
            next = match next.split.clone() {
                // A tile's rect carries over whole (rebuilding it from the
                // bodies dropped agent-view insets and cell slack, so each
                // tile -> split -> tile round shrank it).
                Some(rect) => {
                    let columns = next.columns.min(next.members.len()).max(1);
                    let tree = split::from_members(&next.members, columns)
                        .map_err(|err| GroupError::new(err.to_string()))?;
                    Group {
                        split: Some(GroupSplit { tree, ..rect }),
                        ..next
                    }
                }
                None => self.as_split(
                    wall,
                    Group {
                        layout: GroupLayout::Tile,
                        ..next
                    },
                )?,
            };
        }
        Self::check_group(&next)?;
        if layout != GroupLayout::Tile {
            self.tile_cols.remove(gid);
        }
        if layout == GroupLayout::Freeform && current.layout != GroupLayout::Freeform {
            for id in &next.members {
                wall.restore_terminal_box(id);
            }
        }
        if layout == GroupLayout::Tile && next.split.is_none() {
            next.origin = None;
        }
        self.commit(wall, gid, next, &[])?;
        self.sync_bars(wall);
        Ok(())
    }

    // ── splits ───────────────────────────────────────────────────────────────

    /// Verify that terminal `at` can be split along `dir` while keeping every
    /// resulting pane at or above `20×5` cells. Mutates nothing.
    pub fn can_split<W: WallHost>(
        &self,
        wall: &W,
        at: &str,
        dir: SplitInsertDir,
    ) -> Result<(), GroupError> {
        self.split_plan(wall, at, "\0new", dir).map(|_| ())
    }

    /// Cut pane `at` in two along `dir` and place terminal `id` into the new
    /// right or lower half. Creates a single-terminal split around `at`'s
    /// window first if `at` is not already in a split group.
    pub fn insert_pane<W: WallHost>(
        &mut self,
        wall: &mut W,
        at: &str,
        id: &str,
        dir: SplitInsertDir,
    ) -> Result<String, GroupError> {
        if wall.terminal(id).is_none() {
            return Err(GroupError::new(format!("no terminal '{id}'")));
        }
        let plan = self.split_plan(wall, at, id, dir)?;
        self.commit(wall, &plan.gid, plan.next, &plan.touched)?;
        Ok(plan.gid)
    }

    /// Divider under `point` inside split group `gid` (within `tol` world units
    /// of the divider gap), or `None` when `gid` is not a visible split.
    pub fn group_divider_at<W: WallHost>(
        &self,
        wall: &W,
        gid: &str,
        point: Point,
        tol: f64,
    ) -> Option<Divider> {
        let group = self.groups.get(gid)?;
        if group.layout != GroupLayout::Split {
            return None;
        }
        let split = group.split.as_ref()?;
        let is_fs_group = wall.fullscreen_group_id() == Some(gid);
        let any_visible = group.members.iter().any(|id| {
            if is_fs_group {
                wall.is_shown(id)
            } else {
                wall.on_canvas(id)
            }
        });
        if !any_visible {
            return None;
        }
        let rect = self.split_rect_of(wall, group)?;
        split::divider_at(&split.tree, rect, wall.group_config().split_gap, point, tol)
    }

    /// Frontmost split divider under `point` across all split groups, widened
    /// by `tol` world units.
    pub fn divider_at<W: WallHost>(
        &self,
        wall: &W,
        point: Point,
        tol: f64,
    ) -> Option<GroupDivider> {
        let mut ordered = self.ids();
        ordered.sort_by(|a, b| {
            self.depth_of(b)
                .partial_cmp(&self.depth_of(a))
                .unwrap_or(Ordering::Equal)
        });
        for gid in ordered {
            if let Some(divider) = self.group_divider_at(wall, &gid, point, tol) {
                return Some(GroupDivider { gid, divider });
            }
        }
        None
    }

    /// Drag the split divider at `path` inside group `gid` to world coordinate
    /// `coord` (`x` for an upright row divider, `y` for a level col divider),
    /// clamped so every pane retains at least `20×5` cells.
    pub fn drag_divider<W: WallHost>(
        &mut self,
        wall: &mut W,
        gid: &str,
        path: &[BranchSide],
        coord: f64,
    ) -> Result<(), GroupError> {
        let group = self.get(gid)?.clone();
        let split = group
            .split
            .as_ref()
            .ok_or_else(|| GroupError::new(format!("group '{gid}' is not a split")))?;
        let rect = self
            .split_rect_of(wall, &group)
            .ok_or_else(|| GroupError::new("a split needs its rect"))?;
        let split_gap = wall.group_config().split_gap;
        let ratio = split::ratio_for(&split.tree, rect, split_gap, path, coord, |id| {
            self.min_pane_size(wall, &group, id)
        })
        .map_err(|err| GroupError::new(err.to_string()))?;
        let current_ratio = Self::node_ratio(&split.tree, path)?;
        if (ratio - current_ratio).abs() < 1e-9 {
            return Ok(());
        }
        let next_tree = split::set_ratio(&split.tree, path, ratio)
            .map_err(|err| GroupError::new(err.to_string()))?;
        self.commit(
            wall,
            gid,
            Group {
                split: Some(GroupSplit {
                    tree: next_tree,
                    ..split.clone()
                }),
                ..group
            },
            &[],
        )
    }

    /// Determine what grabbing `edges` on split pane `id` drags: outer boundary
    /// edges resize the whole split, while an inner edge drags the adjacent divider.
    pub fn split_edge<W: WallHost>(
        &self,
        wall: &W,
        id: &str,
        edges: Edges,
    ) -> Result<SplitEdgeTarget, GroupError> {
        let gid = self
            .group_of(id)
            .ok_or_else(|| GroupError::new(format!("'{id}' is in no group")))?;
        let group = self.get(&gid)?;
        let split = group
            .split
            .as_ref()
            .ok_or_else(|| GroupError::new(format!("group '{gid}' is not a split")))?;
        let pane_rects = self.pane_rects_of(wall, group);
        let pane_rect = *pane_rects
            .get(id)
            .ok_or_else(|| GroupError::new(format!("no pane '{id}' in group '{gid}'")))?;
        let split_rect = self
            .split_rect_of(wall, group)
            .ok_or_else(|| GroupError::new("a split needs its rect"))?;

        let on_outer = Edges {
            left: pane_rect.min_x <= split_rect.min_x + EDGE_EPS,
            right: pane_rect.max_x >= split_rect.max_x - EDGE_EPS,
            top: pane_rect.max_y >= split_rect.max_y - EDGE_EPS,
            bottom: pane_rect.min_y <= split_rect.min_y + EDGE_EPS,
        };
        let outer = Edges {
            left: edges.left && on_outer.left,
            right: edges.right && on_outer.right,
            top: edges.top && on_outer.top,
            bottom: edges.bottom && on_outer.bottom,
        };
        if outer.left || outer.right || outer.top || outer.bottom {
            return Ok(SplitEdgeTarget {
                gid,
                outer: Some(outer),
                divider: None,
            });
        }
        if group.layout == GroupLayout::Tile {
            // A tile's cells are even: no divider between them to drag.
            return Ok(SplitEdgeTarget {
                gid,
                outer: None,
                divider: None,
            });
        }

        let gap = wall.group_config().split_gap;
        let tol = gap + self.cell_stride_of(wall, group).x;
        let mid_x = (pane_rect.min_x + pane_rect.max_x) / 2.0;
        let mid_y = (pane_rect.min_y + pane_rect.max_y) / 2.0;
        let probe = if edges.right {
            Point::new(pane_rect.max_x + gap / 2.0, mid_y)
        } else if edges.left {
            Point::new(pane_rect.min_x - gap / 2.0, mid_y)
        } else if edges.bottom {
            Point::new(mid_x, pane_rect.min_y - gap / 2.0)
        } else {
            Point::new(mid_x, pane_rect.max_y + gap / 2.0)
        };
        let divider =
            split::divider_at(&split.tree, split_rect, gap, probe, tol).map(|d| DividerTarget {
                path: d.path,
                axis: d.axis,
            });
        Ok(SplitEdgeTarget {
            gid,
            outer: None,
            divider,
        })
    }

    /// Preview dropping split pane `id` at world point `point`: returns the
    /// target pane, drop zone (`Center` swaps, an edge docks), resulting tree,
    /// preview rectangle for `id`, and whether every pane still fits `20×5`.
    pub fn pane_drop<W: WallHost>(&self, wall: &W, id: &str, point: Point) -> Option<PaneDrop> {
        let gid = self.group_of(id)?;
        let group = self.groups.get(&gid)?;
        if group.layout != GroupLayout::Split {
            return None;
        }
        let split = group.split.as_ref()?;
        for (at, &pane_rect) in &self.pane_rects_of(wall, group) {
            if at == id
                || point.x < pane_rect.min_x
                || point.x > pane_rect.max_x
                || point.y < pane_rect.min_y
                || point.y > pane_rect.max_y
            {
                continue;
            }
            let zone = split::drop_zone(pane_rect, point);
            let tree = match zone.direction() {
                None => split::swap(&split.tree, id, at),
                Some(side) => split::dock(&split.tree, id, at, side).ok()?,
            };
            let next = Group {
                members: split::leaves(&tree),
                split: Some(GroupSplit {
                    tree: tree.clone(),
                    ..split.clone()
                }),
                ..group.clone()
            };
            let fits = self.ensure_fits(wall, &next, "").is_ok();
            let rect = *self.pane_rects_of(wall, &next).get(id)?;
            return Some(PaneDrop {
                gid,
                at: at.to_string(),
                zone,
                tree,
                rect,
                fits,
            });
        }
        None
    }

    /// Execute a title-bar drop of split pane `id` at world point `point`. When
    /// dropped outside other panes or into a layout where panes would fall
    /// below `20×5`, snaps `id` back to its existing pane and returns `Ok(None)`.
    pub fn drop_pane<W: WallHost>(
        &mut self,
        wall: &mut W,
        id: &str,
        point: Point,
    ) -> Result<Option<PaneDrop>, GroupError> {
        let Some(drop) = self.pane_drop(wall, id, point) else {
            self.relayout_of(wall, id)?;
            return Ok(None);
        };
        if !drop.fits {
            self.relayout_of(wall, id)?;
            return Ok(None);
        }
        let group = self.get(&drop.gid)?.clone();
        let split = group
            .split
            .ok_or_else(|| GroupError::new("a split needs its rect"))?;
        let next = Group {
            members: split::leaves(&drop.tree),
            split: Some(GroupSplit {
                tree: drop.tree.clone(),
                ..split
            }),
            ..group
        };
        self.commit(wall, &drop.gid, next, &[])?;
        Ok(Some(drop))
    }

    /// Move member `id` one step in `dir` within its group: swaps with the
    /// neighbouring pane in a split, or with the adjacent shown tile in a tiled
    /// group. Returns the id of the member it traded places with, or `Ok(None)`
    /// at the group's boundary.
    pub fn move_pane<W: WallHost>(
        &mut self,
        wall: &mut W,
        id: &str,
        dir: Direction,
    ) -> Result<Option<String>, GroupError> {
        let gid = self
            .group_of(id)
            .ok_or_else(|| GroupError::new(format!("'{id}' is in no group")))?;
        let group = self.get(&gid)?.clone();

        if group.layout == GroupLayout::Split {
            let split = group
                .split
                .as_ref()
                .ok_or_else(|| GroupError::new("a split needs its rect"))?;
            let Some(other) = split::neighbor(&self.pane_rects_of(wall, &group), id, dir) else {
                return Ok(None);
            };
            let tree = split::swap(&split.tree, id, &other);
            let next = Group {
                members: split::leaves(&tree),
                split: Some(GroupSplit {
                    tree,
                    ..split.clone()
                }),
                ..group
            };
            self.commit(wall, &gid, next, &[])?;
            return Ok(Some(other));
        }

        if group.layout != GroupLayout::Tile {
            return Err(GroupError::new(format!(
                "group '{gid}' is {}: its members have no places to trade",
                group.layout.as_str()
            )));
        }

        let shown = self.shown_members(wall, &gid)?;
        let Some(index) = shown.iter().position(|member| member == id) else {
            return Err(GroupError::new(format!("'{id}' is hidden")));
        };
        let cols = group.columns.min(shown.len());
        let target_index = match dir {
            Direction::Left => (index % cols != 0).then(|| index - 1),
            Direction::Right => {
                ((index + 1) % cols != 0 && index + 1 < shown.len()).then_some(index + 1)
            }
            Direction::Up => index.checked_sub(cols),
            Direction::Down => (index + cols < shown.len()).then_some(index + cols),
        };
        let Some(other_index) = target_index else {
            return Ok(None);
        };
        let other_id = shown[other_index].clone();
        let mut order = shown;
        order.swap(index, other_index);
        let members = self.with_hidden(wall, &group, &order);
        self.commit(wall, &gid, Group { members, ..group }, &[])?;
        Ok(Some(other_id))
    }

    /// World-space rectangle of split group `gid`.
    pub fn split_rect<W: WallHost>(&self, wall: &W, gid: &str) -> Result<Rect, GroupError> {
        let group = self.get(gid)?;
        self.split_rect_of(wall, group)
            .ok_or_else(|| GroupError::new(format!("group '{gid}' is not a split")))
    }

    /// Resize split group `gid`'s outer rectangle to `rect`, clamping width and
    /// height so every pane retains its `20×5` minimum and anchoring any
    /// clamped edge against its opposite stationary edge.
    pub fn resize_split<W: WallHost>(
        &mut self,
        wall: &mut W,
        gid: &str,
        rect: Rect,
    ) -> Result<(), GroupError> {
        let group = self.get(gid)?.clone();
        let split = group
            .split
            .as_ref()
            .ok_or_else(|| GroupError::new(format!("group '{gid}' is not a split")))?;
        let origin = group
            .origin
            .ok_or_else(|| GroupError::new("a split needs its rect"))?;
        let min = split::min_size(
            &split.tree,
            |id| self.min_pane_size(wall, &group, id),
            Self::pane_gap(wall, &group),
        );
        let w = min.w.max(rect.max_x - rect.min_x);
        let h = min.h.max(rect.max_y - rect.min_y);
        let old = self
            .split_rect_of(wall, &group)
            .ok_or_else(|| GroupError::new("a split needs its rect"))?;

        let x = if rect.min_x != old.min_x {
            rect.max_x - w
        } else {
            rect.min_x
        };
        let y = if rect.max_y != old.max_y {
            rect.min_y + h
        } else {
            rect.max_y
        };
        if x == origin.x && y == origin.y && w == split.w && h == split.h {
            return Ok(());
        }
        if group.layout == GroupLayout::Tile && group.parent.is_none() {
            let cols = Self::tile_target_cols(
                group.columns,
                group.members.len(),
                self.children(gid).len(),
            );
            self.tile_cols.insert(gid.to_owned(), cols);
        }
        self.commit(
            wall,
            gid,
            Group {
                origin: Some(Point::new(x, y)),
                split: Some(GroupSplit {
                    w,
                    h,
                    ..split.clone()
                }),
                ..group
            },
            &[],
        )
    }

    /// Show or hide pane title bars inside split group `gid`.
    pub fn set_bars<W: WallHost>(
        &mut self,
        wall: &mut W,
        gid: &str,
        on: bool,
    ) -> Result<(), GroupError> {
        let group = self.get(gid)?.clone();
        if !matches!(group.layout, GroupLayout::Split | GroupLayout::Tile) {
            return Err(GroupError::new(format!(
                "group '{gid}' is not a split or a tile"
            )));
        }
        let split = group
            .split
            .ok_or_else(|| GroupError::new("a split needs its rect"))?;
        self.commit(
            wall,
            gid,
            Group {
                split: Some(GroupSplit { bars: on, ..split }),
                ..group
            },
            &[],
        )
    }

    /// World-space rectangle of each pane in split group `gid`, in reading order.
    pub fn pane_rects<W: WallHost>(&self, wall: &W, gid: &str) -> Result<PaneMap, GroupError> {
        let group = self.get(gid)?;
        if !matches!(group.layout, GroupLayout::Split | GroupLayout::Tile) {
            return Err(GroupError::new(format!(
                "group '{gid}' is not a split or a tile"
            )));
        }
        Ok(self.pane_rects_of(wall, group))
    }

    /// Update group `gid`'s column count (`>= 1`) and re-layout.
    pub fn set_columns<W: WallHost>(
        &mut self,
        wall: &mut W,
        gid: &str,
        columns: usize,
    ) -> Result<(), GroupError> {
        let group = self.get(gid)?.clone();
        let next = Group { columns, ..group };
        Self::check_group(&next)?;
        self.commit(wall, gid, next, &[])
    }

    /// Update group `gid`'s gap (`>= 0`, finite) and re-layout.
    pub fn set_gap<W: WallHost>(
        &mut self,
        wall: &mut W,
        gid: &str,
        gap: f64,
    ) -> Result<(), GroupError> {
        let group = self.get(gid)?.clone();
        let next = Group { gap, ..group };
        Self::check_group(&next)?;
        self.commit(wall, gid, next, &[])
    }

    /// Rename group `gid` (an empty/whitespace name goes back to one named for its
    /// members: [`Self::name_of`]).
    pub fn rename<W: WallHost>(
        &mut self,
        wall: &mut W,
        gid: &str,
        name: &str,
    ) -> Result<(), GroupError> {
        let group = self.get(gid)?.clone();
        let next = Group {
            name: name.trim().to_string(),
            ..group
        };
        self.commit(wall, gid, next, &[])
    }

    /// Translate an entire group — all members (shown or hidden) and its origin —
    /// by `(dx, dy)` world units (`WallGroups.move`).
    pub fn move_group<W: WallHost>(
        &mut self,
        wall: &mut W,
        gid: &str,
        dx: f64,
        dy: f64,
    ) -> Result<(), GroupError> {
        if !dx.is_finite() || !dy.is_finite() {
            return Err(GroupError::new(format!(
                "a move takes two numbers, not {dx} {dy}"
            )));
        }
        let mut drag = self.drag_start(wall, gid)?;
        self.drag_to(wall, &mut drag, dx, dy);
        self.drag_end(wall, &drag);
        Ok(())
    }

    /// Begin a header drag on group `gid`, recording every member's starting
    /// position and the group's origin.
    pub fn drag_start<W: WallHost>(&self, wall: &W, gid: &str) -> Result<GroupDrag, GroupError> {
        // The groups nested in it move with it; a nested group dragged by its
        // header comes out of its cell (where it lands is
        // [`Groups::drop_group`]'s).
        let group = self.get(gid)?;
        let mut members = Vec::with_capacity(group.members.len());
        let mut nested = Vec::new();
        for (i, g) in self.subtree(gid).iter().enumerate() {
            let Some(held) = self.groups.get(g) else {
                continue;
            };
            for id in &held.members {
                if let Some(term) = wall.terminal(id) {
                    members.push((id.clone(), term.position));
                }
            }
            if let (true, Some(origin)) = (i > 0, held.origin) {
                nested.push((g.clone(), origin));
            }
        }
        Ok(GroupDrag {
            gid: gid.to_string(),
            members,
            origin: group.origin,
            delta: None,
            nested,
        })
    }

    /// Pose the dragged group at `(dx, dy)` from where `drag` started. The
    /// origin moves with the members at every step, since a split's backdrop
    /// and header are drawn from it ([`Groups::frame_rect`]).
    pub fn drag_to<W: WallHost>(&mut self, wall: &mut W, drag: &mut GroupDrag, dx: f64, dy: f64) {
        for (id, start_pos) in &drag.members {
            if wall.terminal(id).is_some() {
                wall.place_body(id, Point::new(start_pos.x + dx, start_pos.y + dy));
            }
        }
        drag.delta = Some(Point::new(dx, dy));
        if let (Some(orig), Some(group)) = (drag.origin, self.groups.get_mut(&drag.gid)) {
            group.origin = Some(Point::new(orig.x + dx, orig.y + dy));
        }
        for (g, orig) in &drag.nested {
            if let Some(group) = self.groups.get_mut(g) {
                group.origin = Some(Point::new(orig.x + dx, orig.y + dy));
            }
        }
    }

    /// Commit a completed header drag: remember member positions and shift the
    /// group's stored `origin` (no-op if the group disappeared mid-drag).
    pub fn drag_end<W: WallHost>(&mut self, wall: &mut W, drag: &GroupDrag) {
        let Some(group) = self.groups.get(&drag.gid).cloned() else {
            return;
        };
        for (id, _) in &drag.members {
            if wall.terminal(id).is_some() {
                wall.remember_position(id);
            }
        }
        let origin = match (drag.origin, drag.delta) {
            (Some(orig), Some(delta)) => Some(Point::new(orig.x + delta.x, orig.y + delta.y)),
            _ => group.origin,
        };
        self.set_group_in_store(&drag.gid, Group { origin, ..group });
        if let Some(delta) = drag.delta {
            for (g, orig) in &drag.nested {
                if let Some(group) = self.groups.get_mut(g) {
                    group.origin = Some(Point::new(orig.x + delta.x, orig.y + delta.y));
                }
            }
        }
    }

    /// Where tiled member `id` dragged by its title bar would drop right now:
    /// index in `shown_members` of the nearest tile centre and that tile's rect.
    pub fn tile_drop<W: WallHost>(&self, wall: &W, id: &str) -> Option<TileDrop> {
        let gid = self.group_of(id)?;
        let group = self.groups.get(&gid)?;
        if group.layout != GroupLayout::Tile {
            return None;
        }
        let shown = self.shown_members(wall, &gid).ok()?;
        let panes = self.pane_rects_of(wall, group);
        let rects: Vec<Rect> = shown
            .iter()
            .map(|m| panes.get(m).copied())
            .collect::<Option<_>>()?;
        let dragged_rect = wall.terminal(id)?.rect;
        let centres: Vec<Point> = rects.iter().map(Rect::centre).collect();
        let to = layout::nearest_place(&centres, dragged_rect.centre())?;
        Some(TileDrop {
            to,
            rect: rects[to],
        })
    }

    /// Finish dragging member `id` by its title bar: in a tiled group, inserts
    /// `id` into the nearest tile and re-tiles; in a freeform group, remembers
    /// `id`'s new spot.
    pub fn drop_member<W: WallHost>(&mut self, wall: &mut W, id: &str) -> Result<(), GroupError> {
        let Some(drop) = self.tile_drop(wall, id) else {
            wall.remember_position(id);
            return Ok(());
        };
        let gid = self
            .group_of(id)
            .ok_or_else(|| GroupError::new(format!("'{id}' is in no group")))?;
        let group = self.get(&gid)?.clone();
        let shown = self.shown_members(wall, &gid)?;
        let mut order: Vec<String> = shown.into_iter().filter(|m| m != id).collect();
        order.insert(drop.to, id.to_string());
        let members = self.with_hidden(wall, &group, &order);
        self.commit(wall, &gid, Group { members, ..group }, &[])
    }

    /// Re-layout group `gid` over its currently shown members (`tile` or `split`).
    ///
    /// A nested group is laid out with the outermost group holding it: that
    /// group's cells first, then each group nested in it in its cell, down.
    pub fn relayout<W: WallHost>(&mut self, wall: &mut W, gid: &str) -> Result<(), GroupError> {
        self.get(gid)?;
        let root = self.root_of(gid);
        self.relayout_tree(wall, &root)
    }

    /// Lay out `gid`, give each group nested in it its cell, and lay those out.
    fn relayout_tree<W: WallHost>(&mut self, wall: &mut W, gid: &str) -> Result<(), GroupError> {
        let cells = self.relayout_one(wall, gid)?;
        let config = wall.group_config();
        for (child, cell) in cells {
            let Some(group) = self.groups.get(&child).cloned() else {
                continue;
            };
            // The child's frame sits `group_pad` inside its cell, and its
            // header (at most `BAR_ROOM` tall) above that.
            let pad = config.group_pad;
            let w = (cell.width() - 2.0 * pad).max(0.0);
            let h = (cell.height() - 2.0 * pad - BAR_ROOM).max(0.0);
            let origin = Point::new(cell.min_x + pad, cell.max_y - pad - BAR_ROOM);
            let split = match group.split.clone() {
                Some(split) => GroupSplit { w, h, ..split },
                None => {
                    let cells = self.cells(wall, &child)?;
                    let columns = group.columns.min(cells.len()).max(1);
                    let tree = split::from_members(&cells, columns)
                        .map_err(|err| GroupError::new(err.to_string()))?;
                    GroupSplit {
                        w,
                        h,
                        bars: config.split_bars,
                        tree,
                    }
                }
            };
            self.groups.insert(
                child.clone(),
                Group {
                    origin: Some(origin),
                    split: Some(split),
                    ..group
                },
            );
        }
        for child in self.children(gid) {
            self.relayout_tree(wall, &child)?;
        }
        Ok(())
    }

    /// Lay out `gid` alone, returning the cells of the groups nested in it.
    fn relayout_one<W: WallHost>(
        &mut self,
        wall: &mut W,
        gid: &str,
    ) -> Result<Vec<(String, Rect)>, GroupError> {
        let group = self.get(gid)?.clone();
        if wall.fullscreen_group_id() == Some(gid) {
            wall.refit_fullscreen();
            return Ok(Vec::new());
        }
        if group.layout == GroupLayout::Split {
            let fitted = self.fitted_split(wall, gid, group);
            return Ok(self.layout_split(wall, &fitted));
        }
        if group.layout != GroupLayout::Tile {
            return Ok(Vec::new());
        }
        if let Some(fs_id) = wall.fullscreen_terminal_id() {
            if group.members.iter().any(|m| m == fs_id) {
                return Ok(Vec::new());
            }
        }
        let cells = self.cells(wall, gid)?;
        if cells.is_empty() {
            return Ok(Vec::new());
        }
        let gridded = self.tile_grid(wall, gid, group.clone(), &cells)?;
        if gridded != group {
            self.set_group_in_store(gid, gridded.clone());
        }
        let fitted = self.fitted_split(wall, gid, gridded);
        Ok(self.layout_split(wall, &fitted))
    }

    /// Re-layout whichever group terminal `id` belongs to, if any.
    pub fn relayout_of<W: WallHost>(&mut self, wall: &mut W, id: &str) -> Result<(), GroupError> {
        if let Some(gid) = self.group_of(id) {
            self.relayout(wall, &gid)?;
        }
        Ok(())
    }

    /// Re-layout every group in creation order (e.g. after pruning dead sessions).
    pub fn relayout_all<W: WallHost>(&mut self, wall: &mut W) -> Result<(), GroupError> {
        for gid in self.ids() {
            if self.parent_of(&gid).is_none() {
                self.relayout_tree(wall, &gid)?;
            }
        }
        Ok(())
    }

    // ── frame, header & Z-depth geometry ─────────────────────────────────────

    /// Group `gid`'s backdrop rectangle at `zoom` (padded union of shown member
    /// footprints, or padded split rectangle), or `None` when no member is shown.
    /// `bare` names a member whose open Agent View is excluded.
    pub fn frame_rect<W: WallHost>(
        &self,
        wall: &W,
        gid: &str,
        zoom: f64,
        bare: Option<&str>,
    ) -> Result<Option<Rect>, GroupError> {
        let shown = self.shown_members(wall, gid)?;
        if !self.has_shown(wall, gid) {
            return Ok(None);
        }
        let group = self.get(gid)?;
        let pad = wall.group_config().group_pad;
        if group.layout == GroupLayout::Split
            || (group.layout == GroupLayout::Tile && group.split.is_some())
        {
            let (Some(origin), Some(split)) = (group.origin, group.split.as_ref()) else {
                return Ok(None);
            };
            let rect = Rect::from_top_left(origin.x, origin.y, split.w, split.h);
            return Ok(Some(layout::pad_rect(rect, pad)));
        }
        let rects: Vec<Rect> = shown
            .iter()
            .filter_map(|id| {
                if bare == Some(id.as_str()) {
                    wall.canvas_window_rect(id, zoom)
                } else {
                    wall.canvas_footprint_rect(id, zoom)
                }
            })
            .collect();
        Ok(layout::union_rect(&rects).map(|u| layout::pad_rect(u, pad)))
    }

    /// Header bar rectangle above group `gid`'s backdrop at `zoom`, or `None`
    /// when no member is shown.
    pub fn header_rect<W: WallHost>(
        &self,
        wall: &W,
        gid: &str,
        zoom: f64,
        bare: Option<&str>,
    ) -> Result<Option<Rect>, GroupError> {
        let Some(frame) = self.frame_rect(wall, gid, zoom, bare)? else {
            return Ok(None);
        };
        let header_h = wall.group_header_height(gid, zoom);
        Ok(Some(Rect {
            min_x: frame.min_x,
            min_y: frame.max_y,
            max_x: frame.max_x,
            max_y: frame.max_y + header_h,
        }))
    }

    /// Combined canvas bounds (backdrop frame + header) of group `gid` at `zoom`.
    pub fn box_rect<W: WallHost>(
        &self,
        wall: &W,
        gid: &str,
        zoom: f64,
        bare: Option<&str>,
    ) -> Result<Option<Rect>, GroupError> {
        let frame = self.frame_rect(wall, gid, zoom, bare)?;
        let header = self.header_rect(wall, gid, zoom, bare)?;
        Ok(match (frame, header) {
            (Some(f), Some(h)) => layout::union_rect(&[f, h]),
            (f, _) => f,
        })
    }

    /// Record world Z depths assigned to each group's backdrop frame
    /// ([`crate::layout::z_stack_layout`]).
    pub fn set_depths(&mut self, depths: HashMap<String, f64>) {
        self.group_z = depths;
    }

    /// World Z depth of group `gid`'s backdrop frame (defaults to [`DEFAULT_GROUP_Z`]).
    pub fn depth_of(&self, gid: &str) -> f64 {
        self.group_z.get(gid).copied().unwrap_or(DEFAULT_GROUP_Z)
    }

    /// Frontmost group whose header strip contains world `point` at `zoom`.
    pub fn header_at<W: WallHost>(&self, wall: &W, point: Point, zoom: f64) -> Option<String> {
        let mut ordered = self.ids();
        ordered.sort_by(|a, b| {
            self.depth_of(b)
                .partial_cmp(&self.depth_of(a))
                .unwrap_or(Ordering::Equal)
        });
        for gid in ordered {
            if let Ok(Some(header)) = self.header_rect(wall, &gid, zoom, None) {
                if header.contains(point) {
                    return Some(gid);
                }
            }
        }
        None
    }

    // ── internals ────────────────────────────────────────────────────────────

    fn new_group_id(&self) -> String {
        let mut n = 1u64;
        while self.groups.contains_key(&format!("g-{n}")) {
            n += 1;
        }
        format!("g-{n}")
    }

    fn set_group_in_store(&mut self, gid: &str, group: Group) -> Vec<String> {
        let other_ids: Vec<String> = self
            .groups
            .keys()
            .filter(|other| other.as_str() != gid)
            .cloned()
            .collect();
        let mut all_taken = Vec::new();
        for other in other_ids {
            let taken: Vec<String> = self.groups[&other]
                .members
                .iter()
                .filter(|id| group.members.contains(id))
                .cloned()
                .collect();
            if !taken.is_empty() {
                self.drop_members_from_store(&other, &taken);
                all_taken.extend(taken);
            }
        }
        self.groups.insert(gid.to_string(), group);
        all_taken
    }

    /// Delete `gid`, lifting the groups nested in it one level up, then its
    /// parent too if that is left holding nothing.
    fn delete_group_from_store(&mut self, gid: &str) {
        let parent = self.groups.get(gid).and_then(|g| g.parent.clone());
        self.groups.remove(gid);
        self.fit_memo.remove(gid);
        self.group_z.remove(gid);
        self.tile_cols.remove(gid);
        for group in self.groups.values_mut() {
            if group.parent.as_deref() == Some(gid) {
                group.parent = parent.clone();
            }
        }
        if let Some(parent) = parent {
            self.stale.push(parent.clone());
            self.prune_empty(&parent);
        }
    }

    /// Lay out again each group that lost a nested group during the change
    /// just made (its cell would stay empty), if it is still there.
    pub fn relayout_stale<W: WallHost>(&mut self, wall: &mut W) -> Result<(), GroupError> {
        for gid in std::mem::take(&mut self.stale) {
            if self.groups.contains_key(&gid) {
                self.relayout(wall, &gid)?;
            }
        }
        Ok(())
    }

    /// Delete `gid` if it holds no terminal and no group.
    fn prune_empty(&mut self, gid: &str) {
        let empty = self.groups.get(gid).is_some_and(|g| g.members.is_empty());
        if empty && self.children(gid).is_empty() {
            self.delete_group_from_store(gid);
        }
    }

    fn drop_members_from_store(&mut self, gid: &str, drop_ids: &[String]) {
        let Some(group) = self.groups.get_mut(gid) else {
            return;
        };
        group.members.retain(|id| !drop_ids.contains(id));
        let tile = group.layout == GroupLayout::Tile;
        if let Some(split) = group.split.as_mut() {
            if !tile {
                for id in drop_ids {
                    if let Some(next_tree) = split::remove(&split.tree, id) {
                        split.tree = next_tree;
                    }
                }
            }
            // For `GroupLayout::Tile`, leave `split.tree` for `tile_grid` (the single owner of
            // tile geometry) so the next `relayout` sees the previous row count and resizes
            // `split.h` cleanly when rows drop.
        }
        if group.members.is_empty() {
            self.prune_empty(gid);
        }
    }

    fn validate_terminals<W: WallHost, S: AsRef<str>>(
        &self,
        wall: &W,
        ids: &[S],
    ) -> Result<Vec<String>, GroupError> {
        let mut out = Vec::with_capacity(ids.len());
        for id_ref in ids {
            let id = id_ref.as_ref();
            if wall.terminal(id).is_none() {
                return Err(GroupError::new(format!("no terminal '{id}'")));
            }
            if !out.iter().any(|existing| existing == id) {
                out.push(id.to_string());
            }
        }
        Ok(out)
    }

    fn groups_of(&self, ids: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for id in ids {
            if let Some(gid) = self.group_of(id) {
                if seen.insert(gid.clone()) {
                    out.push(gid);
                }
            }
        }
        out
    }

    fn with_hidden<W: WallHost>(
        &self,
        wall: &W,
        group: &Group,
        shown_order: &[String],
    ) -> Vec<String> {
        let mut shown_iter = shown_order.iter();
        group
            .members
            .iter()
            .map(|member| {
                if wall.is_shown(member) {
                    shown_iter.next().cloned().unwrap_or_else(|| member.clone())
                } else {
                    member.clone()
                }
            })
            .collect()
    }

    fn check_group(group: &Group) -> Result<(), GroupError> {
        if group.layout == GroupLayout::Split {
            let Some(split) = group.split.as_ref() else {
                return Err(GroupError::new("a split needs its rect"));
            };
            if split.w <= 0.0
                || split.w.is_nan()
                || split.h <= 0.0
                || split.h.is_nan()
                || group.origin.is_none()
            {
                return Err(GroupError::new("a split needs its rect"));
            }
            split::check_tree(&split.tree, &group.members)
                .map_err(|err| GroupError::new(err.to_string()))?;
        }
        if group.columns < 1 {
            return Err(GroupError::new(format!(
                "columns must be a whole number ≥ 1, not '{}'",
                group.columns
            )));
        }
        if !group.gap.is_finite() || group.gap < 0.0 {
            return Err(GroupError::new(format!(
                "gap must be a number ≥ 0, not '{}'",
                group.gap
            )));
        }
        Ok(())
    }

    fn metrics_of<W: WallHost>(&self, wall: &W, id: &str) -> Option<TileMetrics> {
        if let Some(metrics) = wall.agent_tile_metrics(id) {
            return Some(metrics);
        }
        let rect = wall.terminal(id)?.rect;
        Some(TileMetrics {
            w: rect.width(),
            h: rect.height(),
            shift_x: 0.0,
            shift_y: 0.0,
            tile_box: Rect {
                max_y: rect.max_y + BAR_ROOM,
                ..rect
            },
        })
    }

    fn origin_of<W: WallHost>(&self, wall: &W, ids: &[String]) -> Option<Point> {
        let boxes: Vec<Rect> = ids
            .iter()
            .filter_map(|id| self.metrics_of(wall, id).map(|m| m.tile_box))
            .collect();
        let u = layout::union_rect(&boxes)?;
        Some(Point::new(u.min_x, u.max_y))
    }

    fn commit<W: WallHost>(
        &mut self,
        wall: &mut W,
        gid: &str,
        group: Group,
        touched: &[String],
    ) -> Result<(), GroupError> {
        let taken = self.set_group_in_store(gid, group);
        for id in &taken {
            wall.restore_terminal_box(id);
        }
        self.relayout(wall, gid)?;
        for other in touched {
            if other != gid && self.groups.contains_key(other) {
                self.relayout(wall, other)?;
            }
        }
        self.relayout_stale(wall)?;
        self.sync_bars(wall);
        Ok(())
    }

    // ── split internals ──────────────────────────────────────────────────────

    fn split_rect_of<W: WallHost>(&self, wall: &W, group: &Group) -> Option<Rect> {
        if let Some(fs_rect) = wall.fullscreen_split_rect(group) {
            return Some(fs_rect);
        }
        let origin = group.origin?;
        let split = group.split.as_ref()?;
        Some(Rect::from_top_left(origin.x, origin.y, split.w, split.h))
    }

    fn pane_rects_of<W: WallHost>(&self, wall: &W, group: &Group) -> PaneMap {
        let (Some(split), Some(rect)) = (group.split.as_ref(), self.split_rect_of(wall, group))
        else {
            return PaneMap::new();
        };
        split::panes(&split.tree, rect, Self::pane_gap(wall, group))
    }

    fn cell_stride_of<W: WallHost>(&self, wall: &W, group: &Group) -> Point {
        group
            .members
            .iter()
            .find_map(|id| wall.terminal(id).map(|t| t.cell_stride))
            .unwrap_or(Point::new(1.0, 1.0))
    }

    fn bar_room_of<W: WallHost>(&self, wall: &W, group: &Group) -> f64 {
        let Some(split) = group.split.as_ref() else {
            return 0.0;
        };
        if split.bars {
            wall.group_config().split_bar_rows * self.cell_stride_of(wall, group).y
        } else {
            0.0
        }
    }

    fn frame_padding_of<W: WallHost>(&self, wall: &W, id: &str) -> Point {
        let Some(term) = wall.terminal(id) else {
            return Point::new(0.0, 0.0);
        };
        Point::new(
            term.rect.width() - (term.cols as f64) * term.cell_stride.x,
            term.rect.height() - (term.rows as f64) * term.cell_stride.y,
        )
    }

    fn min_pane_size<W: WallHost>(&self, wall: &W, group: &Group, id: &str) -> Size {
        if self.is_nested_cell(group, id) {
            return self.cell_min_size(wall, id);
        }
        let stride = self.cell_stride_of(wall, group);
        let room = self.bar_room_of(wall, group);
        let frame = group
            .members
            .iter()
            .find(|member| wall.terminal(member).is_some())
            .map(|member| self.frame_padding_of(wall, member))
            .unwrap_or(Point::new(0.0, 0.0));
        let inset = wall.agent_inset(id);
        Size::new(
            (MIN_PANE_COLS as f64) * stride.x + frame.x + inset.left + inset.right,
            (MIN_PANE_ROWS as f64) * stride.y + frame.y + room + inset.top + inset.bottom,
        )
    }

    /// The least cell nested group `gid` fits in: its panes' least, its frame
    /// padding all round and its header's room above.
    fn cell_min_size<W: WallHost>(&self, wall: &W, gid: &str) -> Size {
        let Some(group) = self.groups.get(gid) else {
            return Size::new(0.0, 0.0);
        };
        let tree = if group.layout == GroupLayout::Split {
            group.split.as_ref().map(|s| s.tree.clone())
        } else {
            let cells = self.cells(wall, gid).unwrap_or_default();
            split::from_members(&cells, group.columns.min(cells.len()).max(1)).ok()
        };
        let inner = tree.map_or(Size::new(0.0, 0.0), |tree| {
            split::min_size(
                &tree,
                |id| self.min_pane_size(wall, group, id),
                Self::pane_gap(wall, group),
            )
        });
        let pad = wall.group_config().group_pad;
        Size::new(inner.w + 2.0 * pad, inner.h + 2.0 * pad + BAR_ROOM)
    }

    /// The gap between a group's panes: a tile's own `gap`, a split's the
    /// wall's `splitGap`.
    fn pane_gap<W: WallHost>(wall: &W, group: &Group) -> f64 {
        if group.layout == GroupLayout::Tile {
            group.gap
        } else {
            wall.group_config().split_gap
        }
    }

    fn fitted_split<W: WallHost>(&mut self, wall: &W, gid: &str, group: Group) -> Group {
        let Some(split) = group.split.as_ref().cloned() else {
            return group;
        };
        let split_gap = Self::pane_gap(wall, &group);
        let current_shape = SplitShape {
            tree: split.tree.clone(),
            w: split.w,
            h: split.h,
        };

        if let Some(memo) = self.fit_memo.get(gid).cloned() {
            if memo.after == current_shape {
                let old_group = Group {
                    split: Some(GroupSplit {
                        tree: memo.before.tree.clone(),
                        w: memo.before.w,
                        h: memo.before.h,
                        bars: split.bars,
                    }),
                    ..group.clone()
                };
                let min_old = split::min_size(
                    &memo.before.tree,
                    |id| self.min_pane_size(wall, &old_group, id),
                    split_gap,
                );
                if let Some(old_rect) = self.split_rect_of(wall, &old_group) {
                    let refitted =
                        split::fit_ratios(&memo.before.tree, old_rect, split_gap, |id| {
                            self.min_pane_size(wall, &old_group, id)
                        });
                    if min_old.w <= memo.before.w + EDGE_EPS
                        && min_old.h <= memo.before.h + EDGE_EPS
                        && refitted == memo.before.tree
                    {
                        self.fit_memo.remove(gid);
                        self.set_group_in_store(gid, old_group.clone());
                        return old_group;
                    }
                }
                // The shape to give back no longer fits (a gap or font changed
                // while a view was open). With no view left to close it never
                // will: forget it, or a tile keeps the fit's ratios for good.
                if !self.viewing(wall, gid) {
                    self.fit_memo.remove(gid);
                }
            } else {
                self.fit_memo.remove(gid);
            }
        }

        let min = split::min_size(
            &split.tree,
            |id| self.min_pane_size(wall, &group, id),
            split_gap,
        );
        let mut next = group.clone();
        if min.w > split.w + EDGE_EPS || min.h > split.h + EDGE_EPS {
            next.split = Some(GroupSplit {
                w: split.w.max(min.w),
                h: split.h.max(min.h),
                ..split.clone()
            });
        }
        if let (Some(next_split), Some(next_rect)) =
            (next.split.clone(), self.split_rect_of(wall, &next))
        {
            let fitted_tree = split::fit_ratios(&next_split.tree, next_rect, split_gap, |id| {
                self.min_pane_size(wall, &next, id)
            });
            if fitted_tree != next_split.tree {
                next.split = Some(GroupSplit {
                    tree: fitted_tree,
                    ..next_split
                });
            }
        }

        if next != group {
            if let Some(next_split) = next.split.as_ref() {
                let kept = self
                    .fit_memo
                    .get(gid)
                    .map(|m| m.before.clone())
                    .unwrap_or(current_shape);
                self.fit_memo.insert(
                    gid.to_string(),
                    FitMemo {
                        before: kept,
                        after: SplitShape {
                            tree: next_split.tree.clone(),
                            w: next_split.w,
                            h: next_split.h,
                        },
                    },
                );
            }
            self.set_group_in_store(gid, next.clone());
        }
        next
    }

    fn ensure_fits<W: WallHost>(
        &self,
        wall: &W,
        group: &Group,
        why: &str,
    ) -> Result<(), GroupError> {
        let split = group
            .split
            .as_ref()
            .ok_or_else(|| GroupError::new("a split needs its rect"))?;
        let min = split::min_size(
            &split.tree,
            |id| self.min_pane_size(wall, group, id),
            Self::pane_gap(wall, group),
        );
        if min.w > split.w + EDGE_EPS || min.h > split.h + EDGE_EPS {
            return Err(GroupError::new(format!(
                "{why}: each pane needs at least {MIN_PANE_COLS}×{MIN_PANE_ROWS}"
            )));
        }
        Ok(())
    }

    fn node_ratio(tree: &SplitNode, path: &[BranchSide]) -> Result<f64, GroupError> {
        let mut node = tree;
        for step in path {
            match node {
                SplitNode::Leaf { .. } => {
                    return Err(GroupError::new("a pane has no divider"));
                }
                SplitNode::Branch { a, b, .. } => {
                    node = match step {
                        BranchSide::A => a,
                        BranchSide::B => b,
                    };
                }
            }
        }
        match node {
            SplitNode::Leaf { .. } => Err(GroupError::new("a pane has no divider")),
            SplitNode::Branch { ratio, .. } => Ok(*ratio),
        }
    }

    fn split_plan<W: WallHost>(
        &self,
        wall: &W,
        at: &str,
        id: &str,
        dir: SplitInsertDir,
    ) -> Result<SplitPlan, GroupError> {
        if wall.terminal(at).is_none() {
            return Err(GroupError::new(format!("no terminal '{at}'")));
        }
        let existing_gid = self.group_of(at);
        let existing_group = existing_gid
            .as_deref()
            .and_then(|gid| self.groups.get(gid))
            .cloned();
        let mut touched = Vec::new();
        let (gid, base_group) = match (existing_gid, existing_group) {
            (Some(gid), Some(group)) if group.layout == GroupLayout::Split => (gid, group),
            (maybe_gid, _) => {
                if let Some(old_gid) = maybe_gid {
                    touched.push(old_gid);
                }
                let new_gid = self.new_group_id();
                let seed = Group {
                    parent: None,
                    team: None,
                    name: String::new(),
                    layout: GroupLayout::Tile,
                    columns: 1,
                    gap: wall.group_config().group_gap,
                    origin: None,
                    members: vec![at.to_string()],
                    split: None,
                };
                (new_gid, self.as_split(wall, seed)?)
            }
        };
        if let Some(id_gid) = self.group_of(id) {
            if id_gid != gid && !touched.contains(&id_gid) {
                touched.push(id_gid);
            }
        }

        let split = base_group
            .split
            .as_ref()
            .ok_or_else(|| GroupError::new("a split needs its rect"))?;
        let tree = split::insert(&split.tree, at, id, dir.split_dir(), InsertSide::After);
        let next = Group {
            members: split::leaves(&tree),
            split: Some(GroupSplit {
                tree,
                ..split.clone()
            }),
            ..base_group
        };
        self.ensure_fits(
            wall,
            &next,
            &format!("no room to split '{at}' {}", dir.as_str()),
        )?;
        Ok(SplitPlan { gid, next, touched })
    }

    fn as_split<W: WallHost>(&self, wall: &W, group: Group) -> Result<Group, GroupError> {
        if group.members.is_empty() {
            return Err(GroupError::new("a split needs at least one terminal"));
        }
        let bars = wall.group_config().split_bars;
        let probe = Group {
            split: Some(GroupSplit {
                w: 1.0,
                h: 1.0,
                bars,
                tree: SplitNode::leaf(group.members[0].clone()),
            }),
            ..group.clone()
        };
        let room = self.bar_room_of(wall, &probe);
        let rects: Vec<Rect> = group
            .members
            .iter()
            .filter_map(|id| wall.terminal(id).map(|t| t.rect))
            .collect();
        let u = layout::union_rect(&rects)
            .ok_or_else(|| GroupError::new("a split needs its terminals on the wall"))?;
        let columns = group.columns.min(group.members.len()).max(1);
        let tree = split::from_members(&group.members, columns)
            .map_err(|err| GroupError::new(err.to_string()))?;
        Ok(Group {
            layout: GroupLayout::Split,
            origin: Some(Point::new(u.min_x, u.max_y + room)),
            split: Some(GroupSplit {
                w: u.width(),
                h: u.height() + room,
                bars,
                tree,
            }),
            ..group
        })
    }

    /// Number of horizontal rows in a tile group's right-leaning `SplitDir::Col` grid tree.
    fn tile_tree_rows(node: &SplitNode) -> usize {
        match node {
            SplitNode::Branch {
                dir: SplitDir::Col,
                b,
                ..
            } => 1 + Self::tile_tree_rows(b),
            _ => 1,
        }
    }

    /// Number of columns in the first (fullest) row of a tile group's grid tree.
    fn tile_tree_cols(node: &SplitNode) -> usize {
        fn row_len(n: &SplitNode) -> usize {
            match n {
                SplitNode::Branch {
                    dir: SplitDir::Row,
                    b,
                    ..
                } => 1 + row_len(b),
                _ => 1,
            }
        }
        match node {
            SplitNode::Branch {
                dir: SplitDir::Col,
                a,
                ..
            } => row_len(a),
            other => row_len(other),
        }
    }

    /// Resize a top-level tile group's `split.w` proportionally when its allocated column count
    /// changes (`old_cols` -> `new_cols`), preserving each cell's world width and `gap`.
    /// Nested tile groups take their rect from their parent cell.
    fn resize_tile_width_for_cols(
        split: &mut GroupSplit,
        parent: Option<&str>,
        gap: f64,
        old_cols: usize,
        new_cols: usize,
    ) {
        if parent.is_some() || new_cols == old_cols || old_cols == 0 || new_cols == 0 {
            return;
        }
        let gap = gap.max(0.0);
        let cell_w = (split.w - (old_cols.saturating_sub(1) as f64) * gap) / (old_cols as f64);
        if cell_w > 0.0 {
            split.w = (new_cols as f64) * cell_w + (new_cols.saturating_sub(1) as f64) * gap;
        }
    }

    /// Resize a top-level tile group's `split.h` proportionally when its row count
    /// changes (`old_rows` -> `new_rows`), preserving each cell's world height and `gap`.
    /// Nested tile groups take their rect from their parent cell.
    fn resize_tile_height_for_rows(
        split: &mut GroupSplit,
        parent: Option<&str>,
        gap: f64,
        old_rows: usize,
        new_rows: usize,
    ) {
        if parent.is_some() || old_rows == new_rows || old_rows == 0 || new_rows == 0 {
            return;
        }
        let gap = gap.max(0.0);
        let cell_h = (split.h - (old_rows.saturating_sub(1) as f64) * gap) / (old_rows as f64);
        if cell_h > 0.0 {
            split.h = (new_rows as f64) * cell_h + (new_rows.saturating_sub(1) as f64) * gap;
        }
    }

    /// Target column count for a top-level tile group given its configured `columns`
    /// and total cell count (members + nested children).
    fn tile_target_cols(columns: usize, member_count: usize, child_count: usize) -> usize {
        columns.min(member_count + child_count).max(1)
    }

    /// Reconcile a top-level tile group's `split.h` and `split.w` after `WallStore::prune` drops
    /// dead members before boot adoption (its `split::remove` can collapse a row or column in
    /// `split.tree` without scaling `split.h`/`split.w`). Returns `true` if `pruned.split` changed.
    pub(crate) fn reconcile_pruned_tile(
        &self,
        gid: &str,
        pruned: &mut Group,
        child_count: usize,
    ) -> bool {
        if pruned.layout != GroupLayout::Tile || pruned.parent.is_some() {
            return false;
        }
        let Some(old_split) = self.groups.get(gid).and_then(|g| g.split.as_ref()) else {
            return false;
        };
        let Some(new_split) = pruned.split.as_mut() else {
            return false;
        };
        let mut changed = false;
        let old_rows = Self::tile_tree_rows(&old_split.tree);
        let new_rows = Self::tile_tree_rows(&new_split.tree);
        if old_rows != new_rows {
            Self::resize_tile_height_for_rows(
                new_split,
                pruned.parent.as_deref(),
                pruned.gap,
                old_rows,
                new_rows,
            );
            changed = true;
        }
        let old_cols = self
            .tile_cols
            .get(gid)
            .copied()
            .unwrap_or_else(|| Self::tile_tree_cols(&old_split.tree));
        let new_cols = Self::tile_target_cols(pruned.columns, pruned.members.len(), child_count);
        if new_cols < old_cols && pruned.columns >= old_cols {
            Self::resize_tile_width_for_cols(
                new_split,
                pruned.parent.as_deref(),
                pruned.gap,
                old_cols,
                new_cols,
            );
            changed = true;
        }
        changed
    }

    /// Tile group `group` as an even grid over its shown members: its rect
    /// (its members' union, the first time), rows of `columns` cells filling
    /// it, the last row's cells spread across its width. Tile is a split whose
    /// tree is this grid, made again on every layout. When a top-level tile's
    /// row count changes (members or nested groups added/removed, or column
    /// count changed), `split.h` scales proportionally to preserve cell height;
    /// when its member/child count grows past or drops below its allocated column
    /// count, `split.w` scales symmetrically so repeated remove/add cycles stay stable.
    fn tile_grid<W: WallHost>(
        &mut self,
        wall: &W,
        gid: &str,
        group: Group,
        shown: &[String],
    ) -> Result<Group, GroupError> {
        let columns = group.columns.min(shown.len()).max(1);
        let tree =
            split::from_members(shown, columns).map_err(|err| GroupError::new(err.to_string()))?;
        if let Some(split) = group.split.as_ref() {
            // The same cells keep the ratios a fit gave them while a member
            // has an agent view to make room for, or while the fit's memo
            // still holds the shape to give back (it restores rect and ratios
            // together). Otherwise, and for new members or columns, they are
            // even again: a fit's ratios outlived the view, uneven for good,
            // when they were kept regardless.
            let viewing = self.viewing(wall, gid);
            if (viewing || self.fit_memo.contains_key(gid)) && split::same_shape(&split.tree, &tree)
            {
                return Ok(group);
            }
            let old_rows = Self::tile_tree_rows(&split.tree);
            let new_rows = Self::tile_tree_rows(&tree);
            let mut next_split = GroupSplit {
                tree,
                ..split.clone()
            };
            Self::resize_tile_height_for_rows(
                &mut next_split,
                group.parent.as_deref(),
                group.gap,
                old_rows,
                new_rows,
            );
            if group.parent.is_none() {
                let target_cols = Self::tile_target_cols(
                    group.columns,
                    group.members.len(),
                    self.children(gid).len(),
                );
                let alloc_cols = self
                    .tile_cols
                    .get(gid)
                    .copied()
                    .unwrap_or_else(|| Self::tile_tree_cols(&split.tree).max(target_cols));
                if target_cols > alloc_cols
                    || (target_cols < alloc_cols && group.columns >= alloc_cols)
                {
                    Self::resize_tile_width_for_cols(
                        &mut next_split,
                        group.parent.as_deref(),
                        group.gap,
                        alloc_cols,
                        target_cols,
                    );
                    self.tile_cols.insert(gid.to_owned(), target_cols);
                } else {
                    self.tile_cols.entry(gid.to_owned()).or_insert(alloc_cols);
                }
            }
            return Ok(Group {
                split: Some(next_split),
                ..group
            });
        }
        // The first time: the rect the members packed at their own sizes
        // took, open agent views and title bars included.
        let rect = self
            .packed_extent(wall, &group, shown)
            .ok_or_else(|| GroupError::new("a tile needs its terminals on the wall"))?;
        if group.parent.is_none() {
            self.tile_cols.insert(gid.to_owned(), columns);
        }
        Ok(Group {
            origin: Some(Point::new(rect.min_x, rect.max_y)),
            split: Some(GroupSplit {
                w: rect.width(),
                h: rect.height(),
                bars: wall.group_config().split_bars,
                tree,
            }),
            ..group
        })
    }

    /// The rect `shown` take packed row-major at their own sizes (each row as
    /// tall as its tallest, each column as wide as its widest), with the
    /// title-bar room the tile's cells keep, so grouping resizes no one.
    fn packed_extent<W: WallHost>(
        &self,
        wall: &W,
        group: &Group,
        shown: &[String],
    ) -> Option<Rect> {
        let config = wall.group_config();
        let pad = config.group_pad;
        // A nested group's cell is its frame and header as they are.
        let nested_box = |gid: &str| {
            let held = self.groups.get(gid)?;
            match held.split.as_ref() {
                Some(split) => Some(Size::new(
                    split.w + 2.0 * pad,
                    split.h + 2.0 * pad + BAR_ROOM,
                )),
                None => Some(self.cell_min_size(wall, gid)),
            }
        };
        let sizes: Vec<Size> = shown
            .iter()
            .map(|id| {
                if self.is_nested_cell(group, id) {
                    nested_box(id)
                } else {
                    self.metrics_of(wall, id).map(|m| Size::new(m.w, m.h))
                }
            })
            .collect::<Option<_>>()?;
        let bar_room = if config.split_bars {
            config.split_bar_rows * self.cell_stride_of(wall, group).y
        } else {
            0.0
        };
        // Where the members are now, with the cells' bar room above them in
        // place of the packing's BAR_ROOM, so no one moves (an old store's
        // tile origin, made with BAR_ROOM, is not used). A group holding only
        // groups starts where the first one's header does.
        let boxes = self.origin_of(wall, shown).or_else(|| {
            let first = shown.iter().find_map(|id| self.groups.get(id)?.origin)?;
            Some(Point::new(
                first.x - pad,
                first.y + pad + BAR_ROOM + BAR_ROOM - bar_room,
            ))
        })?;
        let origin = Point::new(boxes.x, boxes.y - BAR_ROOM + bar_room);
        let options = TileOptions {
            origin,
            columns: group.columns.max(1),
            gap: group.gap,
            bar_room,
        };
        layout::tile_layout(&sizes, options).ok()?.extent
    }

    /// Fit each shown member of `group` to its pane; returns the cells of the
    /// groups nested in it, for the caller to lay out.
    fn layout_split<W: WallHost>(&self, wall: &mut W, group: &Group) -> Vec<(String, Rect)> {
        let mut nested = Vec::new();
        if let Some(fs_id) = wall.fullscreen_terminal_id() {
            if group.members.iter().any(|m| m == fs_id) {
                return nested;
            }
        }
        let room = self.bar_room_of(wall, group);
        for (id, &pane_rect) in &self.pane_rects_of(wall, group) {
            if self.is_nested_cell(group, id) {
                nested.push((id.to_string(), pane_rect));
                continue;
            }
            let Some(term) = wall.terminal(id) else {
                continue;
            };
            let stride = term.cell_stride;
            let frame = self.frame_padding_of(wall, id);
            let inset = wall.agent_inset(id);
            let raw_cols = ((pane_rect.width() - inset.left - inset.right - frame.x) / stride.x
                + EDGE_EPS)
                .floor() as i64;
            let raw_rows = ((pane_rect.height() - room - inset.top - inset.bottom - frame.y)
                / stride.y
                + EDGE_EPS)
                .floor() as i64;
            let cols = raw_cols.max(MIN_PANE_COLS as i64) as u32;
            let rows = raw_rows.max(MIN_PANE_ROWS as i64) as u32;
            if cols != term.cols || rows != term.rows {
                wall.resize_terminal(id, cols, rows);
            }
            wall.place_body(
                id,
                Point::new(
                    pane_rect.min_x + inset.left,
                    pane_rect.max_y - room - inset.top,
                ),
            );
            wall.remember_position(id);
            wall.set_bar_room(id, Some(room));
        }
        nested
    }

    fn sync_bars<W: WallHost>(&self, wall: &mut W) {
        for id in wall.terminal_ids() {
            if !self.splits(&id) && !self.tiles(&id) {
                wall.set_bar_room(&id, None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Stand-in wall for tools/wall-groups.test.mjs (`w × h` body rects) ────

    #[derive(Clone, Debug)]
    struct RectTerm {
        position: Point,
        w: f64,
        h: f64,
    }

    struct FakeTileWall {
        terminals: HashMap<String, RectTerm>,
        order: Vec<String>,
        hidden: HashSet<String>,
        remembered: HashMap<String, Point>,
        config: GroupConfig,
    }

    impl FakeTileWall {
        fn new(specs: &[(&str, f64, f64, f64, f64)]) -> (FakeTileWall, Groups) {
            let mut terminals = HashMap::new();
            let mut order = Vec::new();
            for &(id, w, h, x, y) in specs {
                terminals.insert(
                    id.to_string(),
                    RectTerm {
                        position: Point::new(x, y),
                        w,
                        h,
                    },
                );
                order.push(id.to_string());
            }
            (
                FakeTileWall {
                    terminals,
                    order,
                    hidden: HashSet::new(),
                    remembered: HashMap::new(),
                    config: GroupConfig {
                        group_gap: 2.0,
                        ..GroupConfig::default()
                    },
                },
                Groups::new(),
            )
        }

        fn at(&self, id: &str) -> Point {
            self.terminals[id].position
        }

        fn set_hidden(&mut self, id: &str, on: bool) {
            if on {
                self.hidden.insert(id.to_string());
            } else {
                self.hidden.remove(id);
            }
        }
    }

    impl WallHost for FakeTileWall {
        fn group_config(&self) -> GroupConfig {
            self.config
        }

        fn terminal(&self, id: &str) -> Option<TerminalGeometry> {
            let t = self.terminals.get(id)?;
            Some(TerminalGeometry {
                position: t.position,
                rect: Rect::from_top_left(t.position.x, t.position.y, t.w, t.h),
                cols: 80,
                rows: 24,
                cell_stride: Point::new(1.0, 1.0),
            })
        }

        fn terminal_ids(&self) -> Vec<String> {
            self.order.clone()
        }

        fn is_shown(&self, id: &str) -> bool {
            self.terminals.contains_key(id) && !self.hidden.contains(id)
        }

        fn place_body(&mut self, id: &str, pos: Point) {
            if let Some(t) = self.terminals.get_mut(id) {
                t.position = pos;
            }
        }

        fn remember_position(&mut self, id: &str) {
            if let Some(t) = self.terminals.get(id) {
                self.remembered.insert(id.to_string(), t.position);
            }
        }
    }

    // ── Stand-in wall for tools/wall-split.test.mjs (cell grids + PAD) ───────

    const PAD: f64 = 0.3;
    const SX: f64 = 1.0;
    const SY: f64 = 2.0;

    #[derive(Clone, Debug)]
    struct GridTerm {
        cols: u32,
        rows: u32,
        position: Point,
    }

    struct FakeSplitWall {
        terminals: HashMap<String, GridTerm>,
        order: Vec<String>,
        hidden: HashSet<String>,
        remembered: HashMap<String, Point>,
        bars: HashMap<String, f64>,
        insets: HashMap<String, PaneInset>,
        config: GroupConfig,
    }

    impl FakeSplitWall {
        fn new(specs: &[(&str, u32, u32, f64, f64)]) -> (FakeSplitWall, Groups) {
            let mut terminals = HashMap::new();
            let mut order = Vec::new();
            for &(id, cols, rows, x, y) in specs {
                terminals.insert(
                    id.to_string(),
                    GridTerm {
                        cols,
                        rows,
                        position: Point::new(x, y),
                    },
                );
                order.push(id.to_string());
            }
            (
                FakeSplitWall {
                    terminals,
                    order,
                    hidden: HashSet::new(),
                    remembered: HashMap::new(),
                    bars: HashMap::new(),
                    insets: HashMap::new(),
                    config: GroupConfig {
                        split_gap: 0.5,
                        split_bar_rows: 1.5,
                        split_bars: true,
                        ..GroupConfig::default()
                    },
                },
                Groups::new(),
            )
        }

        fn add(&mut self, id: &str, cols: u32, rows: u32) {
            self.terminals.insert(
                id.to_string(),
                GridTerm {
                    cols,
                    rows,
                    position: Point::new(999.0, 999.0),
                },
            );
            self.order.push(id.to_string());
        }

        fn terminal_rect(&self, id: &str) -> Rect {
            let g = &self.terminals[id];
            Rect {
                min_x: g.position.x,
                max_x: g.position.x + (g.cols as f64) * SX + 2.0 * PAD,
                min_y: g.position.y - (g.rows as f64) * SY - 2.0 * PAD,
                max_y: g.position.y,
            }
        }

        fn forget(&mut self, groups: &mut Groups, id: &str) {
            self.remembered.remove(id);
            self.hidden.remove(id);
            groups.forget_terminal(id);
        }
    }

    impl WallHost for FakeSplitWall {
        fn group_config(&self) -> GroupConfig {
            self.config
        }

        fn terminal(&self, id: &str) -> Option<TerminalGeometry> {
            let g = self.terminals.get(id)?;
            Some(TerminalGeometry {
                position: g.position,
                rect: self.terminal_rect(id),
                cols: g.cols,
                rows: g.rows,
                cell_stride: Point::new(SX, SY),
            })
        }

        fn terminal_ids(&self) -> Vec<String> {
            self.order.clone()
        }

        fn is_shown(&self, id: &str) -> bool {
            self.terminals.contains_key(id) && !self.hidden.contains(id)
        }

        fn place_body(&mut self, id: &str, pos: Point) {
            if let Some(g) = self.terminals.get_mut(id) {
                g.position = pos;
            }
        }

        fn remember_position(&mut self, id: &str) {
            if let Some(g) = self.terminals.get(id) {
                self.remembered.insert(id.to_string(), g.position);
            }
        }

        fn resize_terminal(&mut self, id: &str, cols: u32, rows: u32) {
            if let Some(g) = self.terminals.get_mut(id) {
                g.cols = cols;
                g.rows = rows;
            }
        }

        fn set_bar_room(&mut self, id: &str, room: Option<f64>) {
            match room {
                None => {
                    self.bars.remove(id);
                }
                Some(r) => {
                    self.bars.insert(id.to_string(), r);
                }
            }
        }

        fn agent_inset(&self, id: &str) -> PaneInset {
            self.insets.get(id).copied().unwrap_or_default()
        }
    }

    /// Port of `expectFilled(wall, gid)` in `tools/wall-split.test.mjs`.
    fn assert_filled(wall: &FakeSplitWall, groups: &Groups, gid: &str) {
        let g = groups.get(gid).unwrap();
        let split = g.split.as_ref().unwrap();
        let room = if split.bars {
            wall.config.split_bar_rows * SY
        } else {
            0.0
        };
        for (id, &pr) in &groups.pane_rects(wall, gid).unwrap() {
            if groups.group(id).is_some() {
                continue; // a nested group's cell (`assert_nested_in_cell`)
            }
            let r = wall.terminal_rect(id);
            assert_eq!(
                (id, r.min_x, r.max_y),
                (id, pr.min_x, pr.max_y - room),
                "pane '{id}' top-left mismatch"
            );
            assert!(r.max_x <= pr.max_x + 1e-9);
            assert!(r.min_y >= pr.min_y - 1e-9);
            assert!(pr.max_x - r.max_x < SX);
            assert!(r.min_y - pr.min_y < SY);
        }
    }

    // ── All 8 test blocks from tools/wall-groups.test.mjs ────────────────────

    #[test]
    fn new_group_tiles_members_in_ceil_sqrt_n_columns_filling_its_rect() {
        let (mut wall, mut groups) = FakeSplitWall::new(&[
            ("a", 80, 24, 300.0, -40.0),
            ("b", 80, 24, 500.0, -90.0),
            ("c", 80, 24, 310.0, -200.0),
            ("d", 80, 24, 50.0, -60.0),
        ]);
        let gid = groups
            .create(
                &mut wall,
                &["a", "b", "c", "d"],
                CreateGroupOptions::default(),
            )
            .unwrap();
        assert_eq!(gid, "g-1");
        let g = groups.get(&gid).unwrap().clone();
        assert_eq!(g.columns, 2);
        assert_eq!(
            g.split.as_ref().unwrap().tree,
            split::from_members(&["a", "b", "c", "d"], 2).unwrap()
        );
        assert_filled(&wall, &groups, &gid);
        let pr = groups.pane_rects(&wall, &gid).unwrap();
        assert_eq!(
            split::neighbor(&pr, "a", Direction::Right),
            Some("b".to_string())
        );
        assert_eq!(
            split::neighbor(&pr, "a", Direction::Down),
            Some("c".to_string())
        );
        let size = |id: &str| (wall.terminals[id].cols, wall.terminals[id].rows);
        assert!(
            ["b", "c", "d"].iter().all(|id| size(id) == size("a")),
            "even cells"
        );
        assert_eq!(
            wall.remembered.get("d").copied(),
            Some(wall.terminals["d"].position)
        );
        assert_eq!(groups.name_of(&gid, &upper).unwrap(), "A +3");
        assert!(groups.tiles("a"));
    }

    #[test]
    fn columns_hiding_and_showing_regrid_and_restored_member_reclaims_its_cell() {
        let (mut wall, mut groups) = FakeSplitWall::new(&[
            ("a", 80, 24, 0.0, 0.0),
            ("b", 80, 24, 0.0, 0.0),
            ("c", 80, 24, 0.0, 0.0),
        ]);
        let gid = groups
            .create(
                &mut wall,
                &["a", "b", "c"],
                CreateGroupOptions {
                    columns: Some(3),
                    ..CreateGroupOptions::default()
                },
            )
            .unwrap();
        let at = |wall: &FakeSplitWall, id: &str| wall.terminals[id].position;
        let before: Vec<Point> = ["a", "b", "c"].iter().map(|id| at(&wall, id)).collect();
        assert_eq!(before[1].y, before[0].y); // one row

        groups.set_columns(&mut wall, &gid, 1).unwrap();
        assert_eq!(at(&wall, "b").x, at(&wall, "a").x); // one column
        assert_filled(&wall, &groups, &gid);

        groups.set_columns(&mut wall, &gid, 3).unwrap();
        let third = wall.terminals["c"].cols;
        wall.hidden.insert("b".into());
        groups.relayout_of(&mut wall, "b").unwrap();
        assert_eq!(at(&wall, "c").y, before[0].y);
        assert!(
            wall.terminals["c"].cols > third,
            "a and c share the row b left"
        );
        assert_filled(&wall, &groups, &gid);

        wall.hidden.remove("b");
        groups.relayout_of(&mut wall, "b").unwrap();
        let restored: Vec<Point> = ["a", "b", "c"].iter().map(|id| at(&wall, id)).collect();
        assert_eq!(restored, before);
        assert_eq!(wall.terminals["c"].cols, third);
    }

    #[test]
    fn group_moves_whole_members_and_tiling_and_keeps_where_left() {
        let (mut wall, mut groups) =
            FakeTileWall::new(&[("a", 100.0, 50.0, 0.0, 0.0), ("b", 100.0, 50.0, 0.0, 0.0)]);
        let gid = groups
            .create(&mut wall, &["a", "b"], CreateGroupOptions::default())
            .unwrap();
        let a0 = wall.at("a");
        let o0 = groups.get(&gid).unwrap().origin.unwrap();

        groups.move_group(&mut wall, &gid, 30.0, -20.0).unwrap();
        assert_eq!(wall.at("a"), Point::new(a0.x + 30.0, a0.y - 20.0));
        assert_eq!(
            groups.get(&gid).unwrap().origin,
            Some(Point::new(o0.x + 30.0, o0.y - 20.0))
        );
        assert_eq!(wall.remembered.get("a").copied(), Some(wall.at("a")));

        groups.relayout(&mut wall, &gid).unwrap();
        assert_eq!(wall.at("a"), Point::new(a0.x + 30.0, a0.y - 20.0));
    }

    #[test]
    fn tiled_member_dropped_elsewhere_takes_nearest_cell_and_others_shift() {
        let (mut wall, mut groups) = FakeSplitWall::new(&[
            ("a", 80, 24, 0.0, 0.0),
            ("b", 80, 24, 0.0, 0.0),
            ("c", 80, 24, 0.0, 0.0),
        ]);
        let gid = groups
            .create(
                &mut wall,
                &["a", "b", "c"],
                CreateGroupOptions {
                    columns: Some(3),
                    ..CreateGroupOptions::default()
                },
            )
            .unwrap();
        let places: Vec<Point> = ["a", "b", "c"]
            .iter()
            .map(|id| wall.terminals[*id].position)
            .collect();
        let third_cell = *groups.pane_rects(&wall, &gid).unwrap().get("c").unwrap();

        // Dragged over the third cell.
        wall.place_body("a", Point::new(places[2].x + 10.0, places[2].y - 5.0));
        assert_eq!(
            groups.tile_drop(&wall, "a"),
            Some(TileDrop {
                to: 2,
                rect: third_cell
            })
        );

        groups.drop_member(&mut wall, "a").unwrap();
        assert_eq!(groups.get(&gid).unwrap().members, vec!["b", "c", "a"]);
        let after: Vec<Point> = ["b", "c", "a"]
            .iter()
            .map(|id| wall.terminals[*id].position)
            .collect();
        assert_eq!(after, places);
    }

    #[test]
    fn tiled_member_steps_across_row_or_column_and_hidden_members_keep_places() {
        let (mut wall, mut groups) = FakeTileWall::new(&[
            ("a", 100.0, 50.0, 0.0, 0.0),
            ("b", 100.0, 50.0, 0.0, 0.0),
            ("c", 100.0, 50.0, 0.0, 0.0),
            ("d", 100.0, 50.0, 0.0, 0.0),
            ("e", 100.0, 50.0, 0.0, 0.0),
        ]);
        let gid = groups
            .create(
                &mut wall,
                &["a", "b", "c", "d", "e"],
                CreateGroupOptions {
                    columns: Some(2),
                    ..CreateGroupOptions::default()
                },
            )
            .unwrap();
        let places: Vec<Point> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|id| wall.at(id))
            .collect();

        assert_eq!(
            groups.move_pane(&mut wall, "a", Direction::Left).unwrap(),
            None
        );
        assert_eq!(
            groups.move_pane(&mut wall, "b", Direction::Right).unwrap(),
            None
        );
        assert_eq!(
            groups.move_pane(&mut wall, "e", Direction::Right).unwrap(),
            None
        );
        assert_eq!(
            groups.move_pane(&mut wall, "d", Direction::Up).unwrap(),
            Some("b".to_string())
        );
        assert_eq!(
            groups.get(&gid).unwrap().members,
            vec!["a", "d", "c", "b", "e"]
        );
        assert_eq!(wall.at("d"), places[1]);

        assert_eq!(
            groups.move_pane(&mut wall, "c", Direction::Down).unwrap(),
            Some("e".to_string())
        );
        assert_eq!(
            groups.move_pane(&mut wall, "a", Direction::Right).unwrap(),
            Some("d".to_string())
        );
        assert_eq!(
            groups.get(&gid).unwrap().members,
            vec!["d", "a", "e", "b", "c"]
        );

        wall.set_hidden("e", true);
        assert_eq!(
            groups.move_pane(&mut wall, "c", Direction::Left).unwrap(),
            Some("b".to_string())
        );
        assert_eq!(
            groups.get(&gid).unwrap().members,
            vec!["d", "a", "e", "c", "b"]
        );

        let freeform_gid = groups
            .create(
                &mut wall,
                &["a"],
                CreateGroupOptions {
                    layout: Some(GroupLayout::Freeform),
                    ..CreateGroupOptions::default()
                },
            )
            .unwrap();
        let err = groups.move_pane(&mut wall, "a", Direction::Up).unwrap_err();
        assert!(err.message().contains("freeform"));
        assert!(!freeform_gid.is_empty());
    }

    #[test]
    fn removing_ungrouping_and_regrouping_leaves_spots_and_drops_empty_group() {
        let (mut wall, mut groups) = FakeTileWall::new(&[
            ("a", 100.0, 50.0, 0.0, 0.0),
            ("b", 100.0, 50.0, 0.0, 0.0),
            ("c", 100.0, 50.0, 0.0, 0.0),
        ]);
        let g1 = groups
            .create(
                &mut wall,
                &["a", "b", "c"],
                CreateGroupOptions {
                    columns: Some(3),
                    ..CreateGroupOptions::default()
                },
            )
            .unwrap();
        let c_at = wall.at("c");
        groups.remove(&mut wall, &["c"]).unwrap();
        assert_eq!(groups.get(&g1).unwrap().members, vec!["a", "b"]);
        assert_eq!(wall.at("c"), c_at);

        let g2 = groups
            .create(
                &mut wall,
                &["a", "b"],
                CreateGroupOptions {
                    layout: Some(GroupLayout::Freeform),
                    ..CreateGroupOptions::default()
                },
            )
            .unwrap();
        assert_eq!(groups.group(&g1), None);
        assert_eq!(groups.group_of("a"), Some(g2.clone()));

        let a_at = wall.at("a");
        groups.ungroup(&mut wall, &g2).unwrap();
        assert_eq!(groups.group_of("a"), None);
        assert_eq!(wall.at("a"), a_at);
    }

    #[test]
    fn freeform_leaves_members_in_place_and_switching_to_tile_fills_from_their_top_left() {
        let (mut wall, mut groups) =
            FakeSplitWall::new(&[("a", 80, 24, 0.0, 0.0), ("b", 60, 20, 400.0, -300.0)]);
        let gid = groups
            .create(
                &mut wall,
                &["a", "b"],
                CreateGroupOptions {
                    layout: Some(GroupLayout::Freeform),
                    ..CreateGroupOptions::default()
                },
            )
            .unwrap();
        assert_eq!(wall.terminals["b"].position, Point::new(400.0, -300.0));
        assert!(!groups.tiles("b"));

        groups
            .set_layout(
                &mut wall,
                &gid,
                GroupLayout::Tile,
                SetLayoutOptions {
                    columns: Some(2),
                    gap: None,
                },
            )
            .unwrap();
        let (a, b) = (wall.terminal_rect("a"), wall.terminal_rect("b"));
        assert_eq!(a.min_x, 0.0, "the tile starts at the members' left");
        assert_eq!(a.max_y, b.max_y, "one row");
        assert!(b.min_x > a.max_x);
        assert_eq!(
            wall.terminals["a"].rows, wall.terminals["b"].rows,
            "b fills a cell as tall as a's"
        );
        assert_filled(&wall, &groups, &gid);

        groups
            .set_layout(
                &mut wall,
                &gid,
                GroupLayout::Freeform,
                SetLayoutOptions::default(),
            )
            .unwrap();
        assert_eq!(groups.get(&gid).unwrap().split, None);
        assert_eq!(
            wall.terminal_rect("b"),
            b,
            "freeform leaves them where they are"
        );
    }

    #[test]
    fn groups_refuses_invalid_requests_with_diagnostic_messages() {
        let (mut wall, mut groups) = FakeTileWall::new(&[("a", 100.0, 50.0, 0.0, 0.0)]);
        let empty: [&str; 0] = [];
        assert!(groups
            .create(&mut wall, &empty, CreateGroupOptions::default())
            .unwrap_err()
            .message()
            .contains("at least one"));
        assert!(groups
            .create(&mut wall, &["nope"], CreateGroupOptions::default())
            .unwrap_err()
            .message()
            .contains("no terminal 'nope'"));

        let gid = groups
            .create(&mut wall, &["a"], CreateGroupOptions::default())
            .unwrap();
        assert!(groups
            .set_columns(&mut wall, &gid, 0)
            .unwrap_err()
            .message()
            .contains("columns"));
        assert!(GroupLayout::from_str("grid")
            .unwrap_err()
            .contains("'tile', 'freeform' or 'split'"));
        assert!(groups
            .get("g-9")
            .unwrap_err()
            .message()
            .contains("no group 'g-9'"));
        assert!(groups.remove(&mut wall, &["a", "a"]).is_ok());
        assert!(groups
            .remove(&mut wall, &["a"])
            .unwrap_err()
            .message()
            .contains("in no group"));
    }

    // ── All 11 non-Agent-View WallGroups tests from tools/wall-split.test.mjs ─

    #[test]
    fn splitting_terminal_right_makes_split_round_window_and_rewraps_both_halves() {
        let (mut wall, mut groups) = FakeSplitWall::new(&[("a", 80, 24, 10.0, -5.0)]);
        wall.add("b", 80, 24);
        let gid = groups
            .insert_pane(&mut wall, "a", "b", SplitInsertDir::Right)
            .unwrap();
        let g = groups.get(&gid).unwrap().clone();
        assert_eq!(g.layout, GroupLayout::Split);
        assert_eq!(g.members, vec!["a", "b"]);
        assert_eq!(g.origin, Some(Point::new(10.0, -5.0 + 1.5 * SY)));
        assert!((g.split.as_ref().unwrap().w - (80.0 * SX + 2.0 * PAD)).abs() < 1e-9);
        assert_filled(&wall, &groups, &gid);
        assert_eq!(wall.terminals["a"].cols, wall.terminals["b"].cols);
        let expected_cols = (((80.0 + 2.0 * PAD - 0.5) / 2.0 - 2.0 * PAD) / SX).floor() as u32;
        assert_eq!(wall.terminals["a"].cols, expected_cols);
        assert_eq!(wall.bars.get("a").copied(), Some(1.5 * SY));

        wall.add("c", 80, 24);
        groups
            .insert_pane(&mut wall, "b", "c", SplitInsertDir::Down)
            .unwrap();
        assert_eq!(groups.get(&gid).unwrap().members, vec!["a", "b", "c"]);
        assert_filled(&wall, &groups, &gid);
        assert_eq!(
            split::neighbor(
                &groups.pane_rects(&wall, &gid).unwrap(),
                "b",
                Direction::Down
            ),
            Some("c".to_string())
        );
    }

    #[test]
    fn split_leaving_half_under_20x5_is_refused_without_changing_anything() {
        let (mut wall, mut groups) = FakeSplitWall::new(&[("a", 30, 24, 0.0, 0.0)]);
        wall.add("b", 30, 24);
        assert!(groups
            .can_split(&wall, "a", SplitInsertDir::Right)
            .unwrap_err()
            .message()
            .contains("no room to split 'a' right"));
        assert!(groups
            .insert_pane(&mut wall, "a", "b", SplitInsertDir::Right)
            .unwrap_err()
            .message()
            .contains("at least 20×5"));
        assert!(groups.as_map().is_empty());
        assert!(groups.can_split(&wall, "a", SplitInsertDir::Down).is_ok());
    }

    #[test]
    fn pane_that_leaves_gives_room_to_sibling_and_split_rewraps() {
        let (mut wall, mut groups) = FakeSplitWall::new(&[("a", 80, 24, 0.0, 0.0)]);
        wall.add("b", 80, 24);
        let gid = groups
            .insert_pane(&mut wall, "a", "b", SplitInsertDir::Right)
            .unwrap();
        groups.remove(&mut wall, &["b"]).unwrap();
        assert_eq!(groups.get(&gid).unwrap().members, vec!["a"]);
        assert_eq!(
            groups.get(&gid).unwrap().split.as_ref().unwrap().tree,
            SplitNode::leaf("a")
        );
        assert_filled(&wall, &groups, &gid);
        assert_eq!(wall.terminals["a"].cols, 80);

        wall.add("c", 80, 24);
        groups
            .insert_pane(&mut wall, "a", "c", SplitInsertDir::Down)
            .unwrap();
        wall.forget(&mut groups, "a");
        assert_eq!(
            groups.group(&gid).unwrap().split.as_ref().unwrap().tree,
            SplitNode::leaf("c")
        );
    }

    #[test]
    fn divider_drag_moves_cut_within_minimums_and_outer_resize_grows_panes() {
        let (mut wall, mut groups) = FakeSplitWall::new(&[("a", 100, 24, 0.0, 0.0)]);
        wall.add("b", 80, 24);
        let gid = groups
            .insert_pane(&mut wall, "a", "b", SplitInsertDir::Right)
            .unwrap();
        let sr = groups.split_rect(&wall, &gid).unwrap();

        groups
            .drag_divider(&mut wall, &gid, &[], sr.min_x + 30.0)
            .unwrap();
        assert_filled(&wall, &groups, &gid);
        assert!(wall.terminals["a"].cols < wall.terminals["b"].cols);

        groups
            .drag_divider(&mut wall, &gid, &[], sr.min_x + 1.0)
            .unwrap();
        assert_eq!(wall.terminals["a"].cols, 20);

        let before = wall.terminals["b"].cols;
        groups
            .resize_split(
                &mut wall,
                &gid,
                Rect {
                    max_x: sr.max_x + 10.0 * SX,
                    ..sr
                },
            )
            .unwrap();
        assert!(wall.terminals["b"].cols > before);
        assert_filled(&wall, &groups, &gid);

        groups
            .resize_split(
                &mut wall,
                &gid,
                Rect {
                    max_x: sr.min_x + 1.0,
                    ..sr
                },
            )
            .unwrap();
        let min = split::min_size(
            &groups.get(&gid).unwrap().split.as_ref().unwrap().tree,
            |_| Size::new(20.0 * SX + 2.0 * PAD, 5.0 * SY + 2.0 * PAD + 1.5 * SY),
            0.5,
        );
        assert!((groups.get(&gid).unwrap().split.as_ref().unwrap().w - min.w).abs() < 1e-9);
    }

    #[test]
    fn inner_border_drags_adjacent_divider_and_outer_border_resizes_split() {
        let (mut wall, mut groups) = FakeSplitWall::new(&[("a", 80, 24, 0.0, 0.0)]);
        wall.add("b", 80, 24);
        let gid = groups
            .insert_pane(&mut wall, "a", "b", SplitInsertDir::Right)
            .unwrap();

        assert_eq!(
            groups
                .split_edge(
                    &wall,
                    "a",
                    Edges {
                        right: true,
                        ..Edges::default()
                    }
                )
                .unwrap(),
            SplitEdgeTarget {
                gid: gid.clone(),
                outer: None,
                divider: Some(DividerTarget {
                    path: Vec::new(),
                    axis: Axis::X,
                }),
            }
        );
        assert_eq!(
            groups
                .split_edge(
                    &wall,
                    "b",
                    Edges {
                        left: true,
                        ..Edges::default()
                    }
                )
                .unwrap()
                .divider,
            Some(DividerTarget {
                path: Vec::new(),
                axis: Axis::X,
            })
        );
        assert_eq!(
            groups
                .split_edge(
                    &wall,
                    "a",
                    Edges {
                        left: true,
                        top: true,
                        ..Edges::default()
                    }
                )
                .unwrap(),
            SplitEdgeTarget {
                gid,
                outer: Some(Edges {
                    left: true,
                    right: false,
                    top: true,
                    bottom: false,
                }),
                divider: None,
            }
        );
    }

    #[test]
    fn bars_toggle_frees_bar_room_for_extra_row_and_restores_it() {
        let (mut wall, mut groups) = FakeSplitWall::new(&[("a", 80, 24, 0.0, 0.0)]);
        wall.add("b", 80, 24);
        let gid = groups
            .insert_pane(&mut wall, "a", "b", SplitInsertDir::Right)
            .unwrap();
        let rows = wall.terminals["a"].rows;

        groups.set_bars(&mut wall, &gid, false).unwrap();
        assert_eq!(wall.bars.get("a").copied(), Some(0.0));
        assert_eq!(wall.terminals["a"].rows, rows + 1);
        assert_filled(&wall, &groups, &gid);

        groups.set_bars(&mut wall, &gid, true).unwrap();
        assert_eq!(wall.terminals["a"].rows, rows);
    }

    #[test]
    fn tiled_group_converts_to_even_split_and_back_keeping_its_rect() {
        let (mut wall, mut groups) = FakeSplitWall::new(&[
            ("a", 80, 24, 0.0, 0.0),
            ("b", 80, 24, 90.0, 0.0),
            ("c", 80, 24, 0.0, -60.0),
            ("d", 80, 24, 90.0, -60.0),
        ]);
        let gid = groups
            .create(
                &mut wall,
                &["a", "b", "c", "d"],
                CreateGroupOptions {
                    layout: Some(GroupLayout::Tile),
                    columns: Some(2),
                    ..CreateGroupOptions::default()
                },
            )
            .unwrap();

        groups
            .set_layout(
                &mut wall,
                &gid,
                GroupLayout::Split,
                SetLayoutOptions::default(),
            )
            .unwrap();
        let g = groups.get(&gid).unwrap();
        assert_eq!(
            split::leaves(&g.split.as_ref().unwrap().tree),
            vec!["a", "b", "c", "d"]
        );
        assert_filled(&wall, &groups, &gid);
        let pr = groups.pane_rects(&wall, &gid).unwrap();
        assert_eq!(
            split::neighbor(&pr, "a", Direction::Right),
            Some("b".to_string())
        );
        assert_eq!(
            split::neighbor(&pr, "a", Direction::Down),
            Some("c".to_string())
        );

        let rect = groups.split_rect(&wall, &gid).unwrap();
        groups
            .set_layout(
                &mut wall,
                &gid,
                GroupLayout::Tile,
                SetLayoutOptions::default(),
            )
            .unwrap();
        assert!(groups.tiles("a"));
        assert_eq!(
            groups.split_rect(&wall, &gid).unwrap(),
            rect,
            "a tile keeps the split's rect"
        );
        assert_filled(&wall, &groups, &gid);
        assert!(
            wall.bars.contains_key("a"),
            "a tile's members keep their title bars"
        );
    }

    #[test]
    fn group_map_round_trips_split_whole_across_reload() {
        let (mut wall, mut groups) = FakeSplitWall::new(&[("a", 80, 24, 0.0, 0.0)]);
        wall.add("b", 80, 24);
        let gid = groups
            .insert_pane(&mut wall, "a", "b", SplitInsertDir::Down)
            .unwrap();
        let reloaded = Groups::from_map(groups.as_map().clone());
        assert_eq!(reloaded.group(&gid), groups.group(&gid));
        assert_eq!(
            reloaded.group(&gid).unwrap().split.as_ref().unwrap().tree,
            SplitNode::branch(
                SplitDir::Col,
                0.5,
                SplitNode::leaf("a"),
                SplitNode::leaf("b")
            )
        );
    }

    #[test]
    fn pane_dropped_on_another_swaps_or_docks_and_rewraps_both() {
        let (mut wall, mut groups) = FakeSplitWall::new(&[("a", 120, 40, 0.0, 0.0)]);
        wall.add("b", 80, 24);
        let gid = groups
            .insert_pane(&mut wall, "a", "b", SplitInsertDir::Right)
            .unwrap();
        wall.add("c", 80, 24);
        groups
            .insert_pane(&mut wall, "b", "c", SplitInsertDir::Down)
            .unwrap();

        let ps = groups.pane_rects(&wall, &gid).unwrap();
        let a_rect = *ps.get("a").unwrap();
        let swap_plan = groups.pane_drop(&wall, "c", a_rect.centre()).unwrap();
        assert_eq!(swap_plan.gid, gid);
        assert_eq!(swap_plan.at, "a");
        assert_eq!(swap_plan.zone, DropZone::Center);
        assert!(swap_plan.fits);
        assert_eq!(swap_plan.rect, a_rect);
        assert_eq!(
            groups.group(&gid).unwrap().split.as_ref().unwrap().tree,
            split::insert(
                &split::insert(
                    &SplitNode::leaf("a"),
                    "a",
                    "b",
                    SplitDir::Row,
                    InsertSide::After
                ),
                "b",
                "c",
                SplitDir::Col,
                InsertSide::After,
            )
        );

        groups.drop_pane(&mut wall, "c", a_rect.centre()).unwrap();
        assert_eq!(groups.get(&gid).unwrap().members, vec!["c", "b", "a"]);
        assert_eq!(
            groups.pane_rects(&wall, &gid).unwrap().get("c").copied(),
            Some(a_rect)
        );
        assert_filled(&wall, &groups, &gid);
        assert!(wall.terminals["c"].rows > wall.terminals["a"].rows);

        // Drop 'a' near 'b's top edge: docks 'a' above 'b'.
        let pb = *groups.pane_rects(&wall, &gid).unwrap().get("b").unwrap();
        let near_top = Point::new(
            (pb.min_x + pb.max_x) / 2.0,
            pb.max_y - (pb.max_y - pb.min_y) * 0.1,
        );
        let dock_plan = groups.pane_drop(&wall, "a", near_top).unwrap();
        assert_eq!(dock_plan.at, "b");
        assert_eq!(dock_plan.zone, DropZone::Up);

        groups.drop_pane(&mut wall, "a", near_top).unwrap();
        assert_eq!(
            groups.get(&gid).unwrap().split.as_ref().unwrap().tree,
            SplitNode::branch(
                SplitDir::Row,
                0.5,
                SplitNode::leaf("c"),
                SplitNode::branch(
                    SplitDir::Col,
                    0.5,
                    SplitNode::leaf("a"),
                    SplitNode::leaf("b")
                ),
            )
        );
        assert_eq!(groups.get(&gid).unwrap().members, vec!["c", "a", "b"]);
        let final_rects = groups.pane_rects(&wall, &gid).unwrap();
        assert_eq!(
            split::neighbor(&final_rects, "a", Direction::Down),
            Some("b".to_string())
        );
        assert_eq!(
            split::neighbor(&final_rects, "a", Direction::Left),
            Some("c".to_string())
        );
        assert_filled(&wall, &groups, &gid);
    }

    #[test]
    fn drop_off_other_panes_or_squeezing_under_20x5_sends_pane_back() {
        let (mut wall, mut groups) = FakeSplitWall::new(&[("a", 60, 30, 0.0, 0.0)]);
        wall.add("b", 60, 30);
        let gid = groups
            .insert_pane(&mut wall, "a", "b", SplitInsertDir::Down)
            .unwrap();
        let before_tree = groups
            .group(&gid)
            .unwrap()
            .split
            .as_ref()
            .unwrap()
            .tree
            .clone();
        let pa = *groups.pane_rects(&wall, &gid).unwrap().get("a").unwrap();

        wall.terminals.get_mut("b").unwrap().position.x += 500.0;
        assert_eq!(groups.pane_drop(&wall, "b", Point::new(999.0, 999.0)), None);
        assert_eq!(
            groups
                .drop_pane(&mut wall, "b", Point::new(999.0, 999.0))
                .unwrap(),
            None
        );
        assert_filled(&wall, &groups, &gid);

        let sr = groups.split_rect(&wall, &gid).unwrap();
        groups
            .resize_split(
                &mut wall,
                &gid,
                Rect {
                    max_x: sr.min_x + 30.0 * SX,
                    ..sr
                },
            )
            .unwrap();
        let drop_pt = Point::new(pa.min_x + 1.0, (pa.min_y + pa.max_y) / 2.0);
        let plan = groups.pane_drop(&wall, "b", drop_pt).unwrap();
        assert_eq!(plan.at, "a");
        assert_eq!(plan.zone, DropZone::Left);
        assert!(!plan.fits);
        assert_eq!(groups.drop_pane(&mut wall, "b", drop_pt).unwrap(), None);
        assert_eq!(
            groups.group(&gid).unwrap().split.as_ref().unwrap().tree,
            before_tree
        );
        assert_filled(&wall, &groups, &gid);
    }

    #[test]
    fn a_split_backdrop_follows_its_panes_through_a_header_drag() {
        // The split's backdrop is drawn from its origin: a drag that moved only
        // the panes left the background behind until the button came up.
        let (mut wall, mut groups) = FakeSplitWall::new(&[("a", 120, 40, 0.0, 0.0)]);
        wall.add("b", 80, 24);
        let gid = groups
            .insert_pane(&mut wall, "a", "b", SplitInsertDir::Right)
            .unwrap();
        let frame0 = groups.frame_rect(&wall, &gid, 1.0, None).unwrap().unwrap();
        let a0 = wall.terminals["a"].position;

        let mut drag = groups.drag_start(&wall, &gid).unwrap();
        groups.drag_to(&mut wall, &mut drag, 12.0, -7.0);
        let mid = groups.frame_rect(&wall, &gid, 1.0, None).unwrap().unwrap();
        assert_eq!(
            wall.terminals["a"].position,
            Point::new(a0.x + 12.0, a0.y - 7.0)
        );
        assert_eq!(
            (mid.min_x, mid.min_y),
            (frame0.min_x + 12.0, frame0.min_y - 7.0)
        );
        assert_eq!(
            (mid.max_x, mid.max_y),
            (frame0.max_x + 12.0, frame0.max_y - 7.0)
        );

        // A second step is measured from where the drag started, not stacked.
        groups.drag_to(&mut wall, &mut drag, 20.0, 0.0);
        groups.drag_end(&mut wall, &drag);
        let end = groups.frame_rect(&wall, &gid, 1.0, None).unwrap().unwrap();
        assert_eq!((end.min_x, end.min_y), (frame0.min_x + 20.0, frame0.min_y));
    }

    #[test]
    fn split_pane_moves_stepwise_to_neighbour_and_stops_at_edge() {
        let (mut wall, mut groups) = FakeSplitWall::new(&[("a", 120, 40, 0.0, 0.0)]);
        wall.add("b", 80, 24);
        let gid = groups
            .insert_pane(&mut wall, "a", "b", SplitInsertDir::Right)
            .unwrap();
        wall.add("c", 80, 24);
        groups
            .insert_pane(&mut wall, "b", "c", SplitInsertDir::Down)
            .unwrap();

        assert_eq!(
            groups.move_pane(&mut wall, "a", Direction::Left).unwrap(),
            None
        );
        assert_eq!(
            groups.move_pane(&mut wall, "c", Direction::Up).unwrap(),
            Some("b".to_string())
        );
        assert_eq!(groups.get(&gid).unwrap().members, vec!["a", "c", "b"]);
        assert_eq!(
            groups.move_pane(&mut wall, "c", Direction::Left).unwrap(),
            Some("a".to_string())
        );
        assert_eq!(groups.get(&gid).unwrap().members, vec!["c", "a", "b"]);
        assert_filled(&wall, &groups, &gid);

        assert!(Groups::parse_move_dir("sideways")
            .unwrap_err()
            .message()
            .contains("left, right, up or down"));
    }

    #[test]
    fn pane_inset_grows_split_to_fit_minimum_and_restores_when_cleared() {
        // Exercises `_fitted` / `fit_memo` directly via `PaneInset` without needing `wallAgentView`.
        let (mut wall, mut groups) = FakeSplitWall::new(&[("a", 44, 24, 0.0, 0.0)]);
        wall.add("b", 44, 24);
        let gid = groups
            .insert_pane(&mut wall, "a", "b", SplitInsertDir::Right)
            .unwrap();
        let w0 = groups.get(&gid).unwrap().split.as_ref().unwrap().w;

        wall.insets.insert(
            "a".to_string(),
            PaneInset {
                left: 30.5,
                ..PaneInset::default()
            },
        );
        groups.relayout(&mut wall, &gid).unwrap();
        assert!(groups.get(&gid).unwrap().split.as_ref().unwrap().w > w0);
        let pa = *groups.pane_rects(&wall, &gid).unwrap().get("a").unwrap();
        let body = wall.terminal_rect("a");
        assert!((body.min_x - pa.min_x - 30.5).abs() < 1e-9);
        assert!(wall.terminals["a"].cols >= 20);
        assert!(body.max_x <= pa.max_x + 1e-9);

        wall.insets.clear();
        groups.relayout(&mut wall, &gid).unwrap();
        assert_eq!(groups.get(&gid).unwrap().split.as_ref().unwrap().w, w0);
        if let SplitNode::Branch { ratio, .. } =
            &groups.get(&gid).unwrap().split.as_ref().unwrap().tree
        {
            assert_eq!(*ratio, 0.5);
        } else {
            panic!("expected branch");
        }
        assert_eq!(wall.terminals["a"].cols, wall.terminals["b"].cols);
        assert_filled(&wall, &groups, &gid);
    }

    #[test]
    fn a_tile_split_round_trip_keeps_its_rect_with_an_agent_view_inset() {
        let (mut wall, mut groups) =
            FakeSplitWall::new(&[("a", 80, 24, 0.0, 0.0), ("b", 80, 24, 90.0, 0.0)]);
        wall.insets.insert(
            "b".into(),
            PaneInset {
                right: 12.0,
                ..PaneInset::default()
            },
        );
        let gid = groups
            .create(
                &mut wall,
                &["a", "b"],
                CreateGroupOptions {
                    layout: Some(GroupLayout::Tile),
                    columns: Some(2),
                    ..CreateGroupOptions::default()
                },
            )
            .unwrap();
        let rect = groups.split_rect(&wall, &gid).unwrap();
        for round in 0..4 {
            for layout in [GroupLayout::Split, GroupLayout::Tile] {
                groups
                    .set_layout(&mut wall, &gid, layout, SetLayoutOptions::default())
                    .unwrap();
                assert_eq!(
                    groups.split_rect(&wall, &gid).unwrap(),
                    rect,
                    "round {round}, {layout:?}"
                );
            }
        }
    }

    #[test]
    fn removing_a_tile_member_while_the_rest_are_hidden_leaves_no_stale_cell() {
        let (mut wall, mut groups) =
            FakeSplitWall::new(&[("a", 80, 24, 0.0, 0.0), ("b", 80, 24, 90.0, 0.0)]);
        let gid = groups
            .create(
                &mut wall,
                &["a", "b"],
                CreateGroupOptions {
                    layout: Some(GroupLayout::Tile),
                    ..CreateGroupOptions::default()
                },
            )
            .unwrap();
        wall.hidden.insert("b".into());
        groups.relayout(&mut wall, &gid).unwrap();
        groups.remove(&mut wall, &["a"]).unwrap();
        let g = groups.get(&gid).unwrap();
        assert_eq!(g.members, ["b"]);
        assert_eq!(split::leaves(&g.split.as_ref().unwrap().tree), ["b"]);
    }

    #[test]
    fn tiling_equal_terminals_side_by_side_moves_and_resizes_no_one_and_its_bars_toggle() {
        let (mut wall, mut groups) =
            FakeSplitWall::new(&[("a", 80, 24, 0.0, 0.0), ("b", 80, 24, 90.0, 0.0)]);
        let gid = groups
            .create(
                &mut wall,
                &["a", "b"],
                CreateGroupOptions {
                    layout: Some(GroupLayout::Tile),
                    columns: Some(2),
                    ..CreateGroupOptions::default()
                },
            )
            .unwrap();
        assert_eq!(wall.terminals["a"].position, Point::new(0.0, 0.0));
        assert_eq!(
            (wall.terminals["a"].cols, wall.terminals["a"].rows),
            (80, 24)
        );
        groups.set_bars(&mut wall, &gid, false).unwrap();
        assert!(
            wall.terminals["a"].rows > 24,
            "the bar's room goes to the cell"
        );
    }

    // ── nesting (2026-12-03) ─────────────────────────────────────────────────

    /// g-1 tiles a and b, g-2 tiles c and d, each two across.
    /// Names shown terminals in tests: `a` is `A`.
    fn upper(id: &str) -> Option<String> {
        Some(id.to_uppercase())
    }

    /// An unnamed group is named for its first terminal and how many others it
    /// holds, nested groups included (2026-12-08); a person's name comes first.
    #[test]
    fn an_unnamed_group_is_named_for_its_first_terminal_and_the_count_of_the_rest() {
        let (mut wall, mut groups) = two_tiles();
        assert_eq!(groups.name_of("g-1", &upper).unwrap(), "A +1");
        groups.nest(&mut wall, "g-2", "g-1").unwrap();
        assert_eq!(groups.name_of("g-1", &upper).unwrap(), "A +2");
        assert_eq!(groups.name_of("g-2", &upper).unwrap(), "C +1");
        groups.rename(&mut wall, "g-1", "plans").unwrap();
        assert_eq!(groups.name_of("g-1", &upper).unwrap(), "plans");
        groups.rename(&mut wall, "g-1", " ").unwrap();
        assert_eq!(groups.name_of("g-1", &upper).unwrap(), "A +2");

        // Only shown terminals name and count: a gone or hidden first member
        // hands the name on; a group of nested groups alone is named once.
        let without = |gone: &'static [&'static str]| {
            move |id: &str| (!gone.contains(&id)).then(|| id.to_uppercase())
        };
        assert_eq!(groups.name_of("g-1", &without(&["a"])).unwrap(), "B +1");
        assert_eq!(
            groups.name_of("g-1", &without(&["a", "b"])).unwrap(),
            "C" // one shown cell left, the nested g-2: its name, no count
        );
        assert_eq!(groups.name_of("g-2", &without(&["c"])).unwrap(), "D");
        assert_eq!(
            groups
                .name_of("g-1", &without(&["a", "b", "c", "d"]))
                .unwrap(),
            "group 1"
        );
    }

    #[test]
    fn a_group_of_nested_groups_alone_is_named_once() {
        let (mut wall, mut groups) = FakeSplitWall::new(&[
            ("a", 80, 24, 0.0, 0.0),
            ("b", 80, 24, 90.0, 0.0),
            ("c", 60, 20, 0.0, -200.0),
            ("d", 60, 20, 70.0, -200.0),
            ("x", 60, 20, 0.0, -400.0),
        ]);
        let tile = CreateGroupOptions {
            layout: Some(GroupLayout::Tile),
            columns: Some(2),
            ..CreateGroupOptions::default()
        };
        let g1 = groups.create(&mut wall, &["a", "b"], tile.clone()).unwrap();
        let g2 = groups.create(&mut wall, &["c", "d"], tile.clone()).unwrap();
        let g3 = groups.create(&mut wall, &["x"], tile).unwrap();
        groups.nest(&mut wall, &g1, &g3).unwrap();
        groups.nest(&mut wall, &g2, &g3).unwrap();
        let no_x = |id: &str| (id != "x").then(|| id.to_uppercase());
        assert_eq!(groups.name_of(&g3, &no_x).unwrap(), "A +1");
        groups.rename(&mut wall, &g1, "front").unwrap();
        assert_eq!(groups.name_of(&g3, &no_x).unwrap(), "front +1");
        // A named nested group with nothing shown lends no name and no cell.
        let without = |gone: &'static [&'static str]| {
            move |id: &str| (!gone.contains(&id)).then(|| id.to_uppercase())
        };
        assert_eq!(
            groups.name_of(&g3, &without(&["x", "a", "b"])).unwrap(),
            "C"
        );
        assert_eq!(groups.name_of(&g3, &without(&["a", "b"])).unwrap(), "X +1");
        assert_eq!(
            groups
                .name_of(&g3, &without(&["x", "a", "b", "c", "d"]))
                .unwrap(),
            "group 3"
        );
    }

    fn two_tiles() -> (FakeSplitWall, Groups) {
        let (mut wall, mut groups) = FakeSplitWall::new(&[
            ("a", 80, 24, 0.0, 0.0),
            ("b", 80, 24, 90.0, 0.0),
            ("c", 60, 20, 0.0, -200.0),
            ("d", 60, 20, 70.0, -200.0),
        ]);
        let tile = CreateGroupOptions {
            layout: Some(GroupLayout::Tile),
            columns: Some(2),
            ..CreateGroupOptions::default()
        };
        assert_eq!(
            groups.create(&mut wall, &["a", "b"], tile.clone()).unwrap(),
            "g-1"
        );
        assert_eq!(groups.create(&mut wall, &["c", "d"], tile).unwrap(), "g-2");
        (wall, groups)
    }

    /// `gid`'s frame and header lie inside its cell in its parent's grid, and
    /// its own panes are filled.
    fn assert_nested_in_cell(wall: &FakeSplitWall, groups: &Groups, gid: &str) {
        let parent = groups.parent_of(gid).expect("nested").to_string();
        let cell = groups
            .pane_rects(wall, &parent)
            .unwrap()
            .get(gid)
            .copied()
            .expect("a cell");
        let frame = groups.frame_rect(wall, gid, 1.0, None).unwrap().unwrap();
        let header = groups.header_rect(wall, gid, 1.0, None).unwrap().unwrap();
        let eps = 1e-9;
        assert!(
            frame.min_x >= cell.min_x - eps && frame.max_x <= cell.max_x + eps,
            "{gid} frame {frame:?} in cell {cell:?}"
        );
        assert!(
            frame.min_y >= cell.min_y - eps && header.max_y <= cell.max_y + eps,
            "{gid} frame and header {header:?} in cell {cell:?}"
        );
        assert!(
            (frame.min_x - cell.min_x).abs() < eps && (cell.max_x - frame.max_x).abs() < eps,
            "{gid} fills its cell's width"
        );
        assert_filled(wall, groups, gid);
    }

    #[test]
    fn a_nested_group_takes_the_cell_after_its_parents_terminals_and_fills_it() {
        let (mut wall, mut groups) = two_tiles();
        let outer = groups.frame_rect(&wall, "g-1", 1.0, None).unwrap().unwrap();
        groups.nest(&mut wall, "g-2", "g-1").unwrap();
        assert_eq!(groups.parent_of("g-2"), Some("g-1"));
        assert_eq!(groups.children("g-1"), ["g-2"]);
        let tree = &groups.get("g-1").unwrap().split.as_ref().unwrap().tree;
        assert_eq!(split::leaves(tree), ["a", "b", "g-2"]);
        assert_eq!(
            groups.get("g-1").unwrap().members,
            ["a", "b"],
            "members stay terminals"
        );
        assert_filled(&wall, &groups, "g-1");
        assert_nested_in_cell(&wall, &groups, "g-2");
        // Adding a 2nd row grows the parent's height proportionally (preserving
        // each cell's row height and the parent's width) rather than crushing its members.
        let grown = groups.frame_rect(&wall, "g-1", 1.0, None).unwrap().unwrap();
        assert_eq!(
            (grown.min_x, grown.max_x, grown.max_y),
            (outer.min_x, outer.max_x, outer.max_y)
        );
        assert!(grown.height() > outer.height(), "{outer:?} -> {grown:?}");
        assert_eq!(groups.nest_level("g-2"), 1);
        assert_eq!(groups.nest_level("g-1"), 0);
    }

    #[test]
    fn a_nested_cell_too_small_for_its_group_grows_the_parent() {
        let (mut wall, mut groups) = FakeSplitWall::new(&[
            ("a", 12, 4, 0.0, 0.0),
            ("c", 60, 20, 0.0, -200.0),
            ("d", 60, 20, 70.0, -200.0),
            ("e", 60, 20, 0.0, -300.0),
            ("f", 60, 20, 70.0, -300.0),
        ]);
        let one = CreateGroupOptions {
            layout: Some(GroupLayout::Tile),
            columns: Some(1),
            ..CreateGroupOptions::default()
        };
        let g1 = groups.create(&mut wall, &["a"], one).unwrap();
        let g2 = groups
            .create(
                &mut wall,
                &["c", "d", "e", "f"],
                CreateGroupOptions::default(),
            )
            .unwrap();
        let small = groups.split_rect(&wall, &g1).unwrap();
        groups.nest(&mut wall, &g2, &g1).unwrap();
        let grown = groups.split_rect(&wall, &g1).unwrap();
        assert!(grown.height() > small.height(), "{small:?} -> {grown:?}");
        assert_nested_in_cell(&wall, &groups, &g2);
        for id in ["c", "d", "e", "f"] {
            let t = &wall.terminals[id];
            assert!(
                t.cols >= MIN_PANE_COLS && t.rows >= MIN_PANE_ROWS,
                "{id} {}x{}",
                t.cols,
                t.rows
            );
        }
    }

    #[test]
    fn nesting_refuses_itself_a_loop_a_split_parent_and_past_the_depth() {
        let (mut wall, mut groups) = two_tiles();
        wall.add("e", 40, 10);
        wall.add("f", 40, 10);
        let g3 = groups
            .create(&mut wall, &["e"], CreateGroupOptions::default())
            .unwrap();
        let g4 = groups
            .create(&mut wall, &["f"], CreateGroupOptions::default())
            .unwrap();
        assert!(groups.nest(&mut wall, "g-1", "g-1").is_err());
        groups.nest(&mut wall, "g-2", "g-1").unwrap();
        let looped = groups.nest(&mut wall, "g-1", "g-2").unwrap_err();
        assert!(looped.message().contains("inside"), "{looped}");
        wall.config.nest_depth = 2;
        let deep = groups.nest(&mut wall, &g3, "g-2").unwrap_err();
        assert!(deep.message().contains("groupNestDepth is 2"), "{deep}");
        groups
            .set_layout(
                &mut wall,
                &g4,
                GroupLayout::Split,
                SetLayoutOptions::default(),
            )
            .unwrap();
        let split = groups.nest(&mut wall, &g3, &g4).unwrap_err();
        assert!(split.message().contains("split"), "{split}");
        // Refusals change nothing.
        assert_eq!(groups.parent_of(&g3), None);
        assert_eq!(groups.parent_of("g-1"), None);
        // Deeper once the knob allows it.
        wall.config.nest_depth = 3;
        groups.nest(&mut wall, &g3, "g-2").unwrap();
        assert_eq!(groups.nest_level(&g3), 2);
        assert_nested_in_cell(&wall, &groups, &g3);
        assert_nested_in_cell(&wall, &groups, "g-2");
        // A group holding groups tiles; a nested one fills its cell.
        assert!(groups
            .set_layout(
                &mut wall,
                "g-1",
                GroupLayout::Split,
                SetLayoutOptions::default()
            )
            .is_err());
        assert!(groups
            .set_layout(
                &mut wall,
                &g3,
                GroupLayout::Freeform,
                SetLayoutOptions::default()
            )
            .is_err());
    }

    #[test]
    fn groups_nest_three_levels_by_default_and_refuse_a_fourth() {
        let from_knobs = GroupConfig::from(&crate::config::WallConfig::default());
        assert_eq!(from_knobs.nest_depth, 3);
        assert_eq!(GroupConfig::default().nest_depth, from_knobs.nest_depth);
        let (mut wall, mut groups) = two_tiles();
        wall.config = from_knobs;
        wall.add("e", 40, 10);
        wall.add("f", 40, 10);
        let g3 = groups
            .create(&mut wall, &["e"], CreateGroupOptions::default())
            .unwrap();
        let g4 = groups
            .create(&mut wall, &["f"], CreateGroupOptions::default())
            .unwrap();
        groups.nest(&mut wall, "g-2", "g-1").unwrap();
        groups.nest(&mut wall, &g3, "g-2").unwrap();
        let deep = groups.nest(&mut wall, &g4, &g3).unwrap_err();
        assert!(deep.message().contains("groupNestDepth is 3"), "{deep}");
        assert_eq!(groups.parent_of(&g4), None);
    }

    #[test]
    fn a_freeform_parent_or_child_is_tiled_to_nest() {
        let (mut wall, mut groups) = two_tiles();
        groups
            .set_layout(
                &mut wall,
                "g-1",
                GroupLayout::Freeform,
                SetLayoutOptions::default(),
            )
            .unwrap();
        groups
            .set_layout(
                &mut wall,
                "g-2",
                GroupLayout::Freeform,
                SetLayoutOptions::default(),
            )
            .unwrap();
        groups.nest(&mut wall, "g-2", "g-1").unwrap();
        assert_eq!(groups.get("g-1").unwrap().layout, GroupLayout::Tile);
        assert_eq!(groups.get("g-2").unwrap().layout, GroupLayout::Tile);
        assert_nested_in_cell(&wall, &groups, "g-2");
    }

    #[test]
    fn the_outer_header_drags_all_it_holds_and_a_nested_header_drags_its_group_out() {
        let (mut wall, mut groups) = two_tiles();
        groups.nest(&mut wall, "g-2", "g-1").unwrap();
        let at = |wall: &FakeSplitWall, id: &str| wall.terminals[id].position;
        let near = |p: Point, q: Point| (p.x - q.x).abs() < 1e-9 && (p.y - q.y).abs() < 1e-9;
        let before: Vec<Point> = ["a", "c"].iter().map(|id| at(&wall, id)).collect();
        let origins = |g: &Groups| {
            (
                g.get("g-1").unwrap().origin.unwrap(),
                g.get("g-2").unwrap().origin.unwrap(),
            )
        };
        let (o1, o2) = origins(&groups);
        let mut drag = groups.drag_start(&wall, "g-1").unwrap();
        groups.drag_to(&mut wall, &mut drag, 10.0, -5.0);
        groups.drag_end(&mut wall, &drag);
        groups
            .drop_group(&mut wall, "g-1", None, false, None)
            .unwrap();
        for (id, was) in ["a", "c"].iter().zip(&before) {
            assert_eq!(at(&wall, id), Point::new(was.x + 10.0, was.y - 5.0), "{id}");
        }
        let (n1, n2) = origins(&groups);
        assert_eq!(
            (n1, n2),
            (
                Point::new(o1.x + 10.0, o1.y - 5.0),
                Point::new(o2.x + 10.0, o2.y - 5.0)
            )
        );
        groups.relayout(&mut wall, "g-1").unwrap();
        let (r1, r2) = origins(&groups);
        assert!(
            near(r1, n1) && near(r2, n2),
            "a relayout keeps the moved cells"
        );
        assert_nested_in_cell(&wall, &groups, "g-2");

        // The nested header moves only its own group, which drops back into
        // its cell on its own parent...
        let a_at = at(&wall, "a");
        let mut drag = groups.drag_start(&wall, "g-2").unwrap();
        assert_eq!(drag.gid, "g-2");
        groups.drag_to(&mut wall, &mut drag, 3.0, -2.0);
        assert_eq!(at(&wall, "a"), a_at, "the outer group stays");
        groups.drag_end(&mut wall, &drag);
        groups
            .drop_group(&mut wall, "g-2", Some("g-1"), true, None)
            .unwrap();
        assert_nested_in_cell(&wall, &groups, "g-2");
        // ...dropped plainly on no group, back into its cell too...
        let mut drag = groups.drag_start(&wall, "g-2").unwrap();
        groups.drag_to(&mut wall, &mut drag, 400.0, 0.0);
        groups.drag_end(&mut wall, &drag);
        groups
            .drop_group(&mut wall, "g-2", None, false, None)
            .unwrap();
        assert_eq!(
            groups.parent_of("g-2"),
            Some("g-1"),
            "a plain drop never unnests"
        );
        assert_nested_in_cell(&wall, &groups, "g-2");
        // ...and with the grouping key held, out where it was dropped.
        let mut drag = groups.drag_start(&wall, "g-2").unwrap();
        groups.drag_to(&mut wall, &mut drag, 400.0, 0.0);
        groups.drag_end(&mut wall, &drag);
        let dropped = groups.get("g-2").unwrap().origin.unwrap();
        groups
            .drop_group(&mut wall, "g-2", None, true, None)
            .unwrap();
        assert_eq!(groups.parent_of("g-2"), None);
        assert!(
            near(groups.get("g-2").unwrap().origin.unwrap(), dropped),
            "stays where dropped"
        );
        assert_eq!(cells_of(&groups, "g-1"), ["a", "b"]);
        assert_filled(&wall, &groups, "g-1");
        assert_filled(&wall, &groups, "g-2");
    }

    #[test]
    fn a_refused_drop_moves_an_outermost_group_back_where_the_drag_started() {
        let (mut wall, mut groups) = two_tiles();
        wall.add("f", 40, 10);
        let split = groups
            .create(
                &mut wall,
                &["f"],
                CreateGroupOptions {
                    layout: Some(GroupLayout::Split),
                    ..CreateGroupOptions::default()
                },
            )
            .unwrap();
        let start = (
            groups.get("g-2").unwrap().origin.unwrap(),
            wall.terminals["c"].position,
        );
        let drag_and_drop = |wall: &mut FakeSplitWall, groups: &mut Groups, into: &str| {
            let mut drag = groups.drag_start(wall, "g-2").unwrap();
            groups.drag_to(wall, &mut drag, 25.0, 140.0);
            groups.drag_end(wall, &drag);
            groups
                .drop_group(wall, "g-2", Some(into), true, drag.delta)
                .unwrap_err()
        };
        // Onto a split.
        let err = drag_and_drop(&mut wall, &mut groups, &split);
        assert!(err.message().contains("split"), "{err}");
        assert_eq!(
            (
                groups.get("g-2").unwrap().origin.unwrap(),
                wall.terminals["c"].position
            ),
            start
        );
        // Past the depth.
        wall.config.nest_depth = 1;
        let err = drag_and_drop(&mut wall, &mut groups, "g-1");
        assert!(err.message().contains("groupNestDepth"), "{err}");
        assert_eq!(
            (
                groups.get("g-2").unwrap().origin.unwrap(),
                wall.terminals["c"].position
            ),
            start
        );
        assert_eq!(groups.parent_of("g-2"), None);
        assert_filled(&wall, &groups, "g-2");
    }

    #[test]
    fn a_header_dropped_on_another_groups_frame_nests_there_unless_refused() {
        let (mut wall, mut groups) = two_tiles();
        wall.add("e", 40, 10);
        let g3 = groups
            .create(&mut wall, &["e"], CreateGroupOptions::default())
            .unwrap();
        // The target is the frontmost frame under the point, never the
        // dragged group's own or one it holds.
        groups.nest(&mut wall, &g3, "g-2").unwrap();
        let inner = groups.frame_rect(&wall, &g3, 1.0, None).unwrap().unwrap();
        let outer = groups.frame_rect(&wall, "g-1", 1.0, None).unwrap().unwrap();
        assert_eq!(
            groups.group_drop_target(&wall, "g-1", inner.centre(), 1.0),
            Some(g3.clone())
        );
        assert_eq!(
            groups.group_drop_target(&wall, "g-2", inner.centre(), 1.0),
            None,
            "its own"
        );
        assert_eq!(
            groups.group_drop_target(&wall, "g-2", outer.centre(), 1.0),
            Some("g-1".to_string())
        );
        // Dropped on g-1's frame, g-2 nests there, holding g-3 still.
        groups
            .drop_group(&mut wall, "g-2", Some("g-1"), true, None)
            .unwrap();
        assert_eq!(groups.parent_of("g-2"), Some("g-1"));
        assert_eq!(groups.parent_of(&g3), Some("g-2"));
        assert_nested_in_cell(&wall, &groups, "g-2");
        assert_nested_in_cell(&wall, &groups, &g3);
        // A refused drop (a split) says why and lays the group out again.
        wall.add("f", 40, 10);
        let g4 = groups
            .create(
                &mut wall,
                &["f"],
                CreateGroupOptions {
                    layout: Some(GroupLayout::Split),
                    ..CreateGroupOptions::default()
                },
            )
            .unwrap();
        let err = groups
            .drop_group(&mut wall, "g-2", Some(&g4), true, None)
            .unwrap_err();
        assert!(err.message().contains("split"), "{err}");
        assert_eq!(groups.parent_of("g-2"), Some("g-1"));
        assert_nested_in_cell(&wall, &groups, "g-2");
    }

    #[test]
    fn unnesting_sets_the_group_beside_its_old_outer_group_which_refills() {
        let (mut wall, mut groups) = two_tiles();
        groups.nest(&mut wall, "g-2", "g-1").unwrap();
        assert!(
            groups.unnest(&mut wall, "g-1").is_err(),
            "g-1 is not nested"
        );
        groups.unnest(&mut wall, "g-2").unwrap();
        assert_eq!(groups.parent_of("g-2"), None);
        let tree = &groups.get("g-1").unwrap().split.as_ref().unwrap().tree;
        assert_eq!(split::leaves(tree), ["a", "b"]);
        assert_filled(&wall, &groups, "g-1");
        assert_filled(&wall, &groups, "g-2");
        let outer = groups.frame_rect(&wall, "g-1", 1.0, None).unwrap().unwrap();
        let out = groups.frame_rect(&wall, "g-2", 1.0, None).unwrap().unwrap();
        assert!(out.min_x > outer.max_x, "beside: {outer:?} {out:?}");
        assert!((out.max_y - outer.max_y).abs() < 1e-9, "tops level");
    }

    #[test]
    fn ungrouping_lifts_what_a_group_held_one_level() {
        let (mut wall, mut groups) = two_tiles();
        wall.add("e", 40, 10);
        let g3 = groups
            .create(&mut wall, &["e"], CreateGroupOptions::default())
            .unwrap();
        groups.nest(&mut wall, "g-2", "g-1").unwrap();
        groups.nest(&mut wall, &g3, "g-2").unwrap();
        // A nested group's terminals and groups go to its parent.
        groups.ungroup(&mut wall, "g-2").unwrap();
        assert!(groups.group("g-2").is_none());
        assert_eq!(groups.parent_of(&g3), Some("g-1"));
        assert_eq!(groups.get("g-1").unwrap().members, ["a", "b", "c", "d"]);
        assert_filled(&wall, &groups, "g-1");
        assert_nested_in_cell(&wall, &groups, &g3);
        // An outermost group's are left unnested where they are.
        let held = groups.frame_rect(&wall, &g3, 1.0, None).unwrap();
        groups.ungroup(&mut wall, "g-1").unwrap();
        assert_eq!(groups.parent_of(&g3), None);
        assert_eq!(groups.frame_rect(&wall, &g3, 1.0, None).unwrap(), held);
    }

    #[test]
    fn a_group_holding_only_groups_stays_until_it_holds_nothing() {
        let (mut wall, mut groups) = two_tiles();
        groups.nest(&mut wall, "g-2", "g-1").unwrap();
        groups.remove(&mut wall, &["a", "b"]).unwrap();
        assert!(groups.get("g-1").unwrap().members.is_empty());
        assert!(
            groups
                .frame_rect(&wall, "g-1", 1.0, None)
                .unwrap()
                .is_some(),
            "framed by what it holds"
        );
        assert_nested_in_cell(&wall, &groups, "g-2");
        // The last terminal of the nested group going takes both.
        wall.forget(&mut groups, "c");
        wall.forget(&mut groups, "d");
        assert!(groups.group("g-2").is_none());
        assert!(groups.group("g-1").is_none());
    }

    /// The leaves of `gid`'s grid.
    fn cells_of(groups: &Groups, gid: &str) -> Vec<String> {
        split::leaves(&groups.get(gid).unwrap().split.as_ref().unwrap().tree)
    }

    #[test]
    fn a_nested_group_emptied_out_gives_its_cell_back_at_once() {
        // Its terminals taken out.
        let (mut wall, mut groups) = two_tiles();
        groups.nest(&mut wall, "g-2", "g-1").unwrap();
        groups.remove(&mut wall, &["c", "d"]).unwrap();
        assert!(groups.group("g-2").is_none());
        assert_eq!(cells_of(&groups, "g-1"), ["a", "b"]);
        assert_filled(&wall, &groups, "g-1");
        // Gathered into a new group.
        let (mut wall, mut groups) = two_tiles();
        groups.nest(&mut wall, "g-2", "g-1").unwrap();
        groups
            .create(&mut wall, &["c", "d"], CreateGroupOptions::default())
            .unwrap();
        assert!(groups.group("g-2").is_none());
        assert_eq!(cells_of(&groups, "g-1"), ["a", "b"]);
        // Moved one by one into another group (a title-bar drop).
        let (mut wall, mut groups) = two_tiles();
        wall.add("e", 40, 10);
        let g3 = groups
            .create(&mut wall, &["e"], CreateGroupOptions::default())
            .unwrap();
        groups.nest(&mut wall, "g-2", "g-1").unwrap();
        groups.add(&mut wall, &g3, &["c"]).unwrap();
        groups.add(&mut wall, &g3, &["d"]).unwrap();
        assert!(groups.group("g-2").is_none());
        assert_eq!(cells_of(&groups, "g-1"), ["a", "b"]);
        assert_filled(&wall, &groups, "g-1");
    }

    #[test]
    fn unnesting_from_a_nested_container_that_empties_relays_out_the_outer_group() {
        let (mut wall, mut groups) = two_tiles();
        wall.add("e", 40, 10);
        let g3 = groups
            .create(&mut wall, &["e"], CreateGroupOptions::default())
            .unwrap();
        groups.nest(&mut wall, "g-2", "g-1").unwrap();
        groups.nest(&mut wall, &g3, "g-2").unwrap();
        groups.remove(&mut wall, &["c", "d"]).unwrap();
        assert!(groups.group("g-2").is_some(), "g-2 holds g-3");
        groups.unnest(&mut wall, &g3).unwrap();
        // g-2 held nothing more and went; g-3 now takes g-1's cell.
        assert!(groups.group("g-2").is_none());
        assert_eq!(groups.parent_of(&g3), Some("g-1"));
        assert_eq!(cells_of(&groups, "g-1"), ["a", "b", g3.as_str()]);
        assert_nested_in_cell(&wall, &groups, &g3);
    }

    #[test]
    fn ungrouping_the_only_thing_a_container_holds_gives_it_the_terminals() {
        let (mut wall, mut groups) = two_tiles();
        groups.nest(&mut wall, "g-2", "g-1").unwrap();
        groups.remove(&mut wall, &["a", "b"]).unwrap();
        groups.ungroup(&mut wall, "g-2").unwrap();
        assert!(groups.group("g-2").is_none());
        assert_eq!(
            groups.get("g-1").unwrap().members,
            ["c", "d"],
            "c and d went up"
        );
        assert_eq!(cells_of(&groups, "g-1"), ["c", "d"]);
        assert_filled(&wall, &groups, "g-1");
    }

    #[test]
    fn a_stored_parent_that_is_gone_or_loops_is_dropped_on_load() {
        let (mut wall, mut groups) = two_tiles();
        wall.add("e", 40, 10);
        groups
            .create(&mut wall, &["e"], CreateGroupOptions::default())
            .unwrap();
        let mut map = groups.as_map().clone();
        map.get_mut("g-1").unwrap().parent = Some("g-2".into());
        map.get_mut("g-2").unwrap().parent = Some("g-1".into());
        map.get_mut("g-3").unwrap().parent = Some("g-9".into());
        let loaded = Groups::from_map(map);
        assert_eq!(
            loaded.parent_of("g-1"),
            None,
            "the loop is broken at its oldest"
        );
        assert_eq!(loaded.parent_of("g-2"), Some("g-1"));
        assert_eq!(loaded.parent_of("g-3"), None, "its parent is gone");
        let mut map = groups.as_map().clone();
        map.get_mut("g-2").unwrap().parent = Some("g-1".into());
        assert_eq!(
            Groups::from_map(map).parent_of("g-2"),
            Some("g-1"),
            "a sound one stays"
        );
    }
}
