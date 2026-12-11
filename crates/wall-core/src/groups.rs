//! Terminal groups as columns (the strips batch, 2026-12-11; first ported
//! from `wall/WallGroups.js`, model half, without Three.js `GroupFrame`
//! meshes or relay transport).
//!
//! A group is a column, one level deep: an optional name and an ordered
//! member list, shown one of two ways ([`GroupLayout`]):
//! - `stack`: its shown members top to bottom, filling one world-space
//!   rectangle in even cells `gap` apart, each member re-wrapped in whole
//!   character cells to fill its own below optional title-bar room;
//! - `tabs`: one member shown ([`Group::shown_tab`]), filling the column's
//!   one cell; the others are not laid out and keep their spots and sizes.
//!
//! A column is a split whose tree is that stack ([`crate::split::from_members`],
//! one column wide), made again on every layout: its rect, its frame resize
//! and its fill are a split's, and it has no dividers. A column left with one
//! member or none dissolves.
//!
//! Host queries and side effects (terminal bounds, cell counts, cell stride,
//! visibility, resizing, placing a body, remembering positions, title-bar room)
//! flow through [`WallHost`].

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::str::FromStr;

use crate::desktop::{Desktop, Spacing, Width};
use crate::geom::{Point, Rect};
use crate::layout::{self, Edges, Size, TileOptions, BAR_ROOM};
use crate::split::{self, Direction, PaneMap, SplitDir, SplitNode};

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

/// Where `wall.split` puts a new terminal (`'right' | 'down'`): `down` below
/// one in its column ([`Groups::insert_below`]), `right` as a column of its
/// own to the right.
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
    /// Default world-unit gap between tiled members (`groupGap`).
    pub group_gap: f64,
    /// World-unit padding around shown member footprints for the group backdrop (`groupPad`).
    pub group_pad: f64,
    /// World-unit gap between neighbouring panes in a split (`splitGap`: `0.5`).
    pub split_gap: f64,
    /// Title-bar room reserved above each split pane in terminal rows (`splitBarRows`: `1.25`).
    pub split_bar_rows: f64,
    /// Whether newly created splits show pane title bars (`splitBars`: `true`).
    pub split_bars: bool,
    /// A desktop's spacing between and around its columns (`deskGap`, `deskPad`).
    pub desk_spacing: crate::desktop::Spacing,
    /// The width a column opened in a desktop gets (`deskNewWidth`).
    pub desk_new_width: f64,
}

impl From<&crate::config::WallConfig> for GroupConfig {
    fn from(cfg: &crate::config::WallConfig) -> GroupConfig {
        GroupConfig {
            group_layout: cfg.group_layout,
            group_gap: cfg.group_gap,
            group_pad: cfg.group_pad,
            split_gap: cfg.split_gap,
            split_bar_rows: cfg.split_bar_rows,
            split_bars: cfg.split_bars,
            desk_spacing: cfg.desk_spacing(),
            desk_new_width: cfg.desk_new_width,
        }
    }
}

impl Default for GroupConfig {
    /// The wall's defaults ([`crate::config::WallConfig`], their one home).
    fn default() -> GroupConfig {
        GroupConfig::from(&crate::config::WallConfig::default())
    }
}

/// Optional overrides passed to [`Groups::create`].
#[derive(Clone, Debug, Default)]
pub struct CreateGroupOptions {
    pub name: Option<String>,
    pub layout: Option<GroupLayout>,
    pub gap: Option<f64>,
}

/// Optional overrides passed to [`Groups::set_layout`].
#[derive(Clone, Copy, Debug, Default)]
pub struct SetLayoutOptions {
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

    /// The view a desktop lays its columns out for, in world units: the canvas viewport
    /// beside the wall's docked panels and covers, at reading zoom. `(0, 0)` when the wall
    /// has none (no window yet): a group is then left where it is.
    fn desk_view(&self) -> (f64, f64) {
        (0.0, 0.0)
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
}

/// Preview and target index for a dragged tiled member (`tileDrop`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TileDrop {
    pub to: usize,
    pub rect: Rect,
}

/// Classification of a border press on a column member (`splitEdge`): an
/// outer boundary edge of the whole column, or `None` for an inner one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitEdgeTarget {
    pub gid: String,
    pub outer: Option<Edges>,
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
}

impl Groups {
    /// Create an empty group model.
    pub fn new() -> Groups {
        Groups::default()
    }

    /// Hydrate `Groups` from persisted `WallStore` group entries.
    pub fn from_map(mut groups: HashMap<String, Group>) -> Groups {
        for group in groups.values_mut() {
            group.sync_desk();
        }
        Groups {
            groups,
            group_z: HashMap::new(),
            fit_memo: HashMap::new(),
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
    /// for its first shown terminal and how many others are shown in it
    /// (`"planner +3"`, or `"planner"` alone; 2026-12-08); `shown_name` names a
    /// terminal, `None` when it is gone or hidden. One with nothing shown is
    /// `"group N"`. A team's group carries its lead's name as its custom name.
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
        let shown = terminals.len();
        let Some(first) = terminals.first() else {
            return Ok(format!("group {}", group_numeral(gid)));
        };
        Ok(match shown {
            1 => first.clone(),
            n => format!("{first} +{}", n - 1),
        })
    }

    /// Whether terminal `id`'s spot is owned by a column (any group).
    pub fn tiles(&self, id: &str) -> bool {
        self.group_of(id).is_some()
    }

    /// Members of group `gid` that are currently on the wall and shown, top
    /// to bottom: a stack's shown members, or the one tab a `tabs` column
    /// shows ([`Group::shown_tab`]).
    pub fn shown_members<W: WallHost>(
        &self,
        wall: &W,
        gid: &str,
    ) -> Result<Vec<String>, GroupError> {
        Ok(self.get(gid)?.desk_shown(|id| wall.is_shown(id)))
    }

    /// The tab column `gid` shows, if it is a `tabs` column showing one.
    pub fn shown_tab<W: WallHost>(&self, wall: &W, gid: &str) -> Option<String> {
        self.groups
            .get(gid)?
            .shown_tab(|id| wall.is_shown(id))
            .map(str::to_owned)
    }

    /// Whether `gid` has a shown member.
    pub fn has_shown<W: WallHost>(&self, wall: &W, gid: &str) -> bool {
        self.groups
            .get(gid)
            .is_some_and(|group| group.members.iter().any(|id| wall.is_shown(id)))
    }

    /// Whether a shown member of `gid` has an agent view open to make room for.
    fn viewing<W: WallHost>(&self, wall: &W, gid: &str) -> bool {
        self.groups.get(gid).is_some_and(|group| {
            group
                .members
                .iter()
                .filter(|id| wall.is_shown(id))
                .any(|id| {
                    let inset = wall.agent_inset(id);
                    inset.left + inset.right + inset.top + inset.bottom > 0.0
                })
        })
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
        if group.members.first().map(String::as_str) == Some(id) {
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

    /// Gather terminals `ids` into a new column (moving them out of any
    /// existing one) and lay it out. Returns the new group's id (`"g-1"`, ...).
    pub fn create<W: WallHost, S: AsRef<str>>(
        &mut self,
        wall: &mut W,
        ids: &[S],
        options: CreateGroupOptions,
    ) -> Result<String, GroupError> {
        let members = self.validate_terminals(wall, ids)?;
        if members.is_empty() {
            return Err(GroupError::new("a group needs at least one terminal"));
        }
        let cfg = wall.group_config();
        let gid = self.new_group_id();
        let layout = options.layout.unwrap_or(cfg.group_layout);
        let name = options.name.unwrap_or_default().trim().to_string();
        let gap = options.gap.unwrap_or(cfg.group_gap);
        let mut group = Group {
            desk: Default::default(),
            team: None,
            name,
            layout,
            columns: 1,
            gap,
            origin: None,
            members: members.clone(),
            split: None,
            active: None,
        };
        Self::check_group(&group)?;
        for id in &members {
            if self.group_of(id).is_some() {
                wall.restore_terminal_box(id);
            }
        }
        group.origin = self.origin_of(wall, &members);
        let touched = self.groups_of(&members);
        self.commit(wall, &gid, group, &touched)?;
        for was in &touched {
            if self.groups.contains_key(was) {
                self.prune_empty(was);
            }
        }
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
        self.add_at(wall, gid, ids, None)
    }

    /// Put terminals `ids` into group `gid` before its member at index `at` of
    /// `members` (`None`, or past the end: after the last), removing them from any
    /// other group they belonged to.
    pub fn add_at<W: WallHost, S: AsRef<str>>(
        &mut self,
        wall: &mut W,
        gid: &str,
        ids: &[S],
        at: Option<usize>,
    ) -> Result<(), GroupError> {
        let group = self.get(gid)?.clone();
        let validated = self.validate_terminals(wall, ids)?;
        let more: Vec<String> = validated
            .into_iter()
            .filter(|id| !group.members.contains(id))
            .collect();

        let mut members = group.members.clone();
        let at = at.map_or(members.len(), |i| i.min(members.len()));
        members.splice(at..at, more.iter().cloned());
        let touched = self.groups_of(&more);
        self.commit(wall, gid, Group { members, ..group }, &touched)
    }

    /// Remove terminals `ids` from whichever groups they belong to, leaving
    /// their positions untouched and dissolving any group left with one
    /// member or none.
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
            // Left with one member or none, the column dissolves.
            if members.len() <= 1 {
                self.delete_group_from_store(&gid);
                for id in out.iter().chain(&members) {
                    wall.restore_terminal_box(id);
                }
                // A maximize on it ends ([`crate::fullscreen::WallFullscreen::refresh`]).
                if wall.fullscreen_group_id() == Some(gid.as_str()) {
                    wall.refit_fullscreen();
                }
                continue;
            }
            let any_shown = members.iter().any(|id| wall.is_shown(id));
            // Shown members left: `tile_grid` (the one owner of a column's
            // geometry) diffs the rows and resizes on `commit`. None shown:
            // the rect keeps its row height for when they come back.
            let next_split = if any_shown {
                group.split
            } else {
                let tile_tree = split::from_members(&members, 1).ok();
                group.split.map(|mut split| {
                    if let Some(next_tree) = tile_tree {
                        let old_rows = Self::tile_tree_rows(&split.tree);
                        let new_rows = Self::tile_tree_rows(&next_tree);
                        Self::resize_tile_height_for_rows(
                            &mut split, group.gap, old_rows, new_rows,
                        );
                        split.tree = next_tree;
                    }
                    split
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
        self.sync_bars(wall);
        Ok(())
    }

    /// Dissolve group `gid` while leaving all its member terminals where they
    /// sit.
    pub fn ungroup<W: WallHost>(&mut self, wall: &mut W, gid: &str) -> Result<(), GroupError> {
        let group = self.get(gid)?.clone();
        for id in &group.members {
            wall.restore_terminal_box(id);
        }
        self.delete_group_from_store(gid);
        // A maximize on it ends ([`crate::fullscreen::WallFullscreen::refresh`]).
        if wall.fullscreen_group_id() == Some(gid) {
            wall.refit_fullscreen();
        }
        self.sync_bars(wall);
        Ok(())
    }

    /// Switch column `gid` between `stack` and `tabs`, optionally updating
    /// its `gap`. A column turned to tabs shows the tab it was asked to
    /// ([`Self::show_tab`]), else its first shown member.
    pub fn set_layout<W: WallHost>(
        &mut self,
        wall: &mut W,
        gid: &str,
        layout: GroupLayout,
        options: SetLayoutOptions,
    ) -> Result<(), GroupError> {
        let current = self.get(gid)?.clone();
        let mut next = Group {
            // A desktop's columns carry the display; the group's own layout stays a stack.
            layout: GroupLayout::Stack,
            columns: 1,
            gap: options.gap.unwrap_or(current.gap),
            ..current.clone()
        };
        // The column API's layout on a desktop: tabs gathers every pane into one tabbed
        // column (the active pane its shown tab); stack shows every column stacked.
        match layout {
            GroupLayout::Tabs => {
                let shown = next.desk.active_pane().cloned();
                let width = next
                    .desk
                    .columns
                    .first()
                    .map_or(crate::desktop::DEFAULT_WIDTH, |c| c.width);
                let panes: Vec<crate::desktop::Pane> = next
                    .desk
                    .columns
                    .drain(..)
                    .flat_map(|c| c.panes)
                    .map(|p| crate::desktop::Pane {
                        height: crate::desktop::Height::Auto(1.0),
                        ..p
                    })
                    .collect();
                let active = shown
                    .and_then(|id| panes.iter().position(|p| p.id == id))
                    .unwrap_or(0);
                if !panes.is_empty() {
                    next.desk.columns.push(crate::desktop::Column {
                        panes,
                        active,
                        width,
                        preset: None,
                        full_width: false,
                        display: crate::desktop::Display::Tabbed,
                    });
                }
                next.desk.active = 0;
                next.desk.prev_on_removal = None;
            }
            GroupLayout::Stack => {
                for col in &mut next.desk.columns {
                    col.display = crate::desktop::Display::Normal;
                }
            }
        }
        next.members = next.desk.pane_ids().cloned().collect();
        Self::check_group(&next)?;
        // A tab not shown keeps its size and spot (no resize while tabs
        // switch); only the shown tab is laid out.
        self.commit(wall, gid, next, &[])?;
        self.sync_bars(wall);
        Ok(())
    }

    /// Show member `id` of `tabs` column `gid` (its tab is clicked, or focus
    /// went to it). Returns whether the shown tab changed. A stack, or a
    /// member already shown, changes nothing.
    pub fn show_tab<W: WallHost>(
        &mut self,
        wall: &mut W,
        gid: &str,
        id: &str,
    ) -> Result<bool, GroupError> {
        let group = self.get(gid)?.clone();
        if !group.members.iter().any(|m| m == id) {
            return Err(GroupError::new(format!("'{id}' is not in group '{gid}'")));
        }
        if group.layout != GroupLayout::Tabs {
            // A desktop: its pane's column makes it active (a tabbed one shows it).
            if group
                .desk_shown(|m| wall.is_shown(m))
                .iter()
                .any(|m| m == id)
            {
                return Ok(false);
            }
            let pane = id.to_owned();
            self.edit_desktop(wall, gid, |d| d.focus(&pane))?;
            return Ok(true);
        }
        if group.shown_tab(|m| wall.is_shown(m)) == Some(id) {
            return Ok(false);
        }
        let next = Group {
            active: Some(id.to_owned()),
            ..group
        };
        self.commit(wall, gid, next, &[])?;
        Ok(true)
    }

    /// The member `steps` along column `gid` from `from` (negative is up),
    /// in member order, stopping at the ends: `None` past them. A `tabs`
    /// column steps through every member, shown tab or not; a stack only
    /// through its shown ones. The hook `⌘↑`/`⌘↓` (`wall.strip.focus
    /// up|down`) goes through, a tab switch being what focus on the member
    /// then does ([`crate::wall`]'s focus shows its tab).
    pub fn column_step<W: WallHost>(
        &self,
        wall: &W,
        gid: &str,
        from: &str,
        steps: isize,
    ) -> Option<String> {
        let group = self.groups.get(gid)?;
        let order: Vec<&String> = group.members.iter().filter(|m| wall.is_shown(m)).collect();
        let at = order.iter().position(|m| *m == from)? as isize;
        let to = at + steps;
        (0..order.len() as isize)
            .contains(&to)
            .then(|| order[to as usize].clone())
    }

    /// Put terminal `id` in column `gid` just below member `at` (`⌘D`),
    /// taking it out of any other group. A `tabs` column shows it.
    pub fn insert_below<W: WallHost>(
        &mut self,
        wall: &mut W,
        gid: &str,
        at: &str,
        id: &str,
    ) -> Result<(), GroupError> {
        let group = self.get(gid)?.clone();
        if wall.terminal(id).is_none() {
            return Err(GroupError::new(format!("no terminal '{id}'")));
        }
        let mut members: Vec<String> = group.members.iter().filter(|m| *m != id).cloned().collect();
        let after = members
            .iter()
            .position(|m| m == at)
            .map_or(members.len(), |i| i + 1);
        members.insert(after, id.to_owned());
        let active = if group.layout == GroupLayout::Tabs {
            Some(id.to_owned())
        } else {
            group.active.clone()
        };
        let touched = self.groups_of(&[id.to_owned()]);
        self.commit(
            wall,
            gid,
            Group {
                members,
                active,
                ..group
            },
            &touched,
        )?;
        for was in &touched {
            if was != gid && self.groups.contains_key(was) {
                self.prune_empty(was);
            }
        }
        Ok(())
    }

    // ── splits ───────────────────────────────────────────────────────────────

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
        if group.split.is_none() {
            return Err(GroupError::new(format!("group '{gid}' has no rect yet")));
        }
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
        // A column's cells are even: no divider between them to drag.
        Ok(SplitEdgeTarget {
            gid,
            outer: (outer.left || outer.right || outer.top || outer.bottom).then_some(outer),
        })
    }

    /// Move member `id` one step up or down its column, trading places with
    /// the member there (left and right go nowhere: a column is one wide).
    /// Returns the id of the member it traded places with, or `Ok(None)`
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

        // Up and down along the column, its tabs included; a column has
        // nothing to either side.
        let order: Vec<String> = group
            .members
            .iter()
            .filter(|m| wall.is_shown(m))
            .cloned()
            .collect();
        let Some(index) = order.iter().position(|member| member == id) else {
            return Err(GroupError::new(format!("'{id}' is hidden")));
        };
        let target_index = match dir {
            Direction::Left | Direction::Right => None,
            Direction::Up => index.checked_sub(1),
            Direction::Down => (index + 1 < order.len()).then_some(index + 1),
        };
        let Some(other_index) = target_index else {
            return Ok(None);
        };
        let other_id = order[other_index].clone();
        let mut order = order;
        order.swap(index, other_index);
        let members = Self::with_hidden(&group, &order);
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

    /// World-space rectangle of each cell in column `gid`, top to bottom.
    pub fn pane_rects<W: WallHost>(&self, wall: &W, gid: &str) -> Result<PaneMap, GroupError> {
        let group = self.get(gid)?;
        Ok(self.pane_rects_of(wall, group))
    }

    /// Show or hide the title bars above column `gid`'s terminals.
    pub fn set_bars<W: WallHost>(
        &mut self,
        wall: &mut W,
        gid: &str,
        on: bool,
    ) -> Result<(), GroupError> {
        let group = self.get(gid)?.clone();
        let split = group
            .split
            .ok_or_else(|| GroupError::new(format!("group '{gid}' has no rect yet")))?;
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
        let group = self.get(gid)?;
        let members = group
            .members
            .iter()
            .filter_map(|id| Some((id.clone(), wall.terminal(id)?.position)))
            .collect();
        Ok(GroupDrag {
            gid: gid.to_string(),
            members,
            origin: group.origin,
            delta: None,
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
    }

    /// Where tiled member `id` dragged by its title bar would drop right now:
    /// index in `shown_members` of the nearest tile centre and that tile's rect.
    pub fn tile_drop<W: WallHost>(&self, wall: &W, id: &str) -> Option<TileDrop> {
        let gid = self.group_of(id)?;
        let group = self.groups.get(&gid)?;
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
        // A tabs column has one cell: a tab dropped goes back to it.
        if group.layout == GroupLayout::Tabs {
            return self.relayout(wall, &gid);
        }
        let shown = self.shown_members(wall, &gid)?;
        let mut order: Vec<String> = shown.into_iter().filter(|m| m != id).collect();
        order.insert(drop.to, id.to_string());
        let members = Self::with_hidden(&group, &order);
        self.commit(wall, &gid, Group { members, ..group }, &[])
    }

    /// Re-layout column `gid` over its currently shown members (a stack's,
    /// or its one shown tab).
    pub fn relayout<W: WallHost>(&mut self, wall: &mut W, gid: &str) -> Result<(), GroupError> {
        let group = self.get(gid)?.clone();
        if wall.fullscreen_group_id() == Some(gid) {
            wall.refit_fullscreen();
            return Ok(());
        }
        if let Some(fs_id) = wall.fullscreen_terminal_id() {
            if group.members.iter().any(|m| m == fs_id) {
                return Ok(());
            }
        }
        let cells = self.shown_members(wall, gid)?;
        if cells.is_empty() {
            return Ok(());
        }
        if let Some(view) = Self::view_of(wall, &group) {
            return self.layout_desktop(wall, gid, group, &cells, view);
        }
        let gridded = self.tile_grid(wall, gid, group.clone(), &cells)?;
        if gridded != group {
            self.set_group_in_store(gid, gridded.clone());
        }
        let fitted = self.fitted_split(wall, gid, gridded);
        self.layout_split(wall, &fitted);
        Ok(())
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
            self.relayout(wall, &gid)?;
        }
        Ok(())
    }

    // ── desktops ─────────────────────────────────────────────────────────────

    /// A desktop's spacing between and around its columns (`deskGap`, `deskPad`).
    pub fn spacing<W: WallHost>(&self, wall: &W) -> Spacing {
        wall.group_config().desk_spacing
    }

    /// Group `gid` as a desktop.
    pub fn desktop(&self, gid: &str) -> Option<&Desktop> {
        self.groups.get(gid).map(|g| &g.desk)
    }

    /// The view group `group`'s desktop lays out for: its own size, else the wall's; `None`
    /// while the wall has no view (the group then stays where it is).
    fn view_of<W: WallHost>(wall: &W, group: &Group) -> Option<(f64, f64)> {
        let view = group.desk.size.unwrap_or_else(|| wall.desk_view());
        (view.0 > 0.0 && view.1 > 0.0).then_some(view)
    }

    /// Edit group `gid`'s desktop with `f`, then lay it out again: the one way a desktop's
    /// columns change from outside (focus, moves, sizes, panes in and out). Its members
    /// follow the columns; one left with no pane goes. What `f` returned.
    pub fn edit_desktop<W: WallHost, R>(
        &mut self,
        wall: &mut W,
        gid: &str,
        f: impl FnOnce(&mut Desktop) -> R,
    ) -> Result<R, GroupError> {
        let mut group = self.get(gid)?.clone();
        let before = group.members.clone();
        let out = f(&mut group.desk);
        group.members = group.desk.pane_ids().cloned().collect();
        let left: Vec<String> = before
            .iter()
            .filter(|m| !group.members.contains(m))
            .cloned()
            .collect();
        if group.members.is_empty() {
            self.delete_group_from_store(gid);
        } else {
            let taken = self.set_group_in_store(gid, group);
            for id in &taken {
                wall.restore_terminal_box(id);
            }
            self.relayout(wall, gid)?;
        }
        for id in &left {
            wall.restore_terminal_box(id);
        }
        self.sync_bars(wall);
        Ok(out)
    }

    /// A desktop of terminal `id` alone (taken out of any other first), where `id` is; a
    /// desktop of one stays one, it never dissolves. Its id.
    pub fn create_desktop<W: WallHost>(
        &mut self,
        wall: &mut W,
        id: &str,
    ) -> Result<String, GroupError> {
        if wall.terminal(id).is_none() {
            return Err(GroupError::new(format!("no terminal '{id}'")));
        }
        if let Some(gid) = self.group_of(id) {
            if self.get(&gid)?.members.len() == 1 {
                return Ok(gid);
            }
            self.edit_desktop(wall, &gid, |d| d.remove(id))?;
        }
        let gid = self.new_group_id();
        let mut desk = Desktop::new();
        desk.add_column(
            id,
            Width::Proportion(wall.group_config().desk_new_width),
            None,
            true,
        );
        let group = Group {
            name: String::new(),
            layout: GroupLayout::Stack,
            columns: 1,
            gap: wall.group_config().group_gap,
            origin: self.origin_of(wall, &[id.to_owned()]),
            members: vec![id.to_owned()],
            split: None,
            team: None,
            active: None,
            desk,
        };
        self.set_group_in_store(&gid, group);
        self.relayout(wall, &gid)?;
        self.sync_bars(wall);
        Ok(gid)
    }

    /// Lay desktop `gid` out for `view`: every shown pane fitted to its place
    /// ([`Desktop::layout`]), the strip hanging from the group's origin (its top-left,
    /// set where its members were the first time). A desktop is no split: its old tree
    /// goes.
    fn layout_desktop<W: WallHost>(
        &mut self,
        wall: &mut W,
        gid: &str,
        group: Group,
        shown: &[String],
        view: (f64, f64),
    ) -> Result<(), GroupError> {
        let mut next = group.clone();
        if next.origin.is_none() {
            next.origin = self.origin_of(wall, shown);
        }
        next.split = None;
        if next != group {
            self.set_group_in_store(gid, next.clone());
        }
        let Some(origin) = next.origin else {
            return Err(GroupError::new("a desktop needs its terminals on the wall"));
        };
        // Panes not shown (hidden terminals) take no room.
        let mut desk = next.desk.clone();
        let unseen: Vec<String> = desk
            .pane_ids()
            .filter(|id| !wall.is_shown(id))
            .cloned()
            .collect();
        for id in unseen {
            desk.remove(&id);
        }
        let room = self.bar_room_of(wall, &next);
        for placed in desk.layout(view, self.spacing(wall)) {
            if !placed.shown {
                continue;
            }
            let r = placed.rect;
            let pane = Rect {
                min_x: origin.x + r.min_x,
                max_x: origin.x + r.max_x,
                min_y: origin.y - r.max_y,
                max_y: origin.y - r.min_y,
            };
            self.fit_pane(wall, &placed.id, pane, room);
        }
        Ok(())
    }

    /// Desktop `gid`'s strip in world units (its whole width by its view's height, from its
    /// origin), or `None` when it is not laid out as a desktop.
    pub fn desktop_rect<W: WallHost>(&self, wall: &W, gid: &str) -> Option<Rect> {
        let group = self.groups.get(gid)?;
        let view = Self::view_of(wall, group)?;
        let origin = group.origin?;
        let w = group.desk.strip_width(view.0, self.spacing(wall));
        Some(Rect::from_top_left(origin.x, origin.y, w, view.1))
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
        if shown.is_empty() {
            return Ok(None);
        }
        let group = self.get(gid)?;
        if let Some(strip) = self.desktop_rect(wall, gid) {
            return Ok(Some(strip));
        }
        let pad = wall.group_config().group_pad;
        if group.split.is_some() {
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
        let mut group = group;
        group.sync_desk();
        self.groups.insert(gid.to_string(), group);
        all_taken
    }

    /// Delete `gid` from the model.
    fn delete_group_from_store(&mut self, gid: &str) {
        self.groups.remove(gid);
        self.fit_memo.remove(gid);
        self.group_z.remove(gid);
    }

    /// Dissolve `gid` when it is left with one member or none: a column of
    /// one is just a terminal (its unit, on a strip, goes on as that
    /// terminal's).
    fn prune_empty(&mut self, gid: &str) {
        if self.groups.get(gid).is_some_and(|g| g.members.len() <= 1) {
            self.delete_group_from_store(gid);
        }
    }

    fn drop_members_from_store(&mut self, gid: &str, drop_ids: &[String]) {
        let Some(group) = self.groups.get_mut(gid) else {
            return;
        };
        // `split.tree` stays for `tile_grid` (the one owner of a column's
        // geometry), so the next `relayout` sees the previous row count and
        // resizes `split.h` cleanly when rows drop.
        group.members.retain(|id| !drop_ids.contains(id));
        group.sync_desk();
        self.prune_empty(gid);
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

    /// `group`'s members with the ones `order` names put in `order`'s order,
    /// in the places those members held; every other member stays where it
    /// is. A member is never lost or doubled, whatever `order` holds.
    fn with_hidden(group: &Group, order: &[String]) -> Vec<String> {
        let named: HashSet<&str> = order
            .iter()
            .map(String::as_str)
            .filter(|id| group.members.iter().any(|m| m == id))
            .collect();
        let mut next = order.iter().filter(|id| named.contains(id.as_str()));
        group
            .members
            .iter()
            .map(|member| {
                if named.contains(member.as_str()) {
                    next.next().cloned().unwrap_or_else(|| member.clone())
                } else {
                    member.clone()
                }
            })
            .collect()
    }

    fn check_group(group: &Group) -> Result<(), GroupError> {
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
        let before: Vec<(String, Vec<String>)> = self
            .groups
            .iter()
            .filter(|(g, _)| g.as_str() != gid)
            .map(|(g, x)| (g.clone(), x.members.clone()))
            .collect();
        let taken = self.set_group_in_store(gid, group);
        for id in &taken {
            wall.restore_terminal_box(id);
        }
        // A column the steal left with one member dissolved: the one left is
        // no column's any more and gets its own box back.
        for (g, members) in before {
            if !self.groups.contains_key(&g) {
                for m in members.iter().filter(|m| !taken.contains(m)) {
                    wall.restore_terminal_box(m);
                }
            }
        }
        self.relayout(wall, gid)?;
        for other in touched {
            if other != gid && self.groups.contains_key(other) {
                self.relayout(wall, other)?;
            }
        }
        self.sync_bars(wall);
        Ok(())
    }

    // ── split internals ──────────────────────────────────────────────────────

    fn split_rect_of<W: WallHost>(&self, _wall: &W, group: &Group) -> Option<Rect> {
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
        // A desktop's panes keep a title bar each (`splitBars`).
        let bars = group
            .split
            .as_ref()
            .map_or(wall.group_config().split_bars, |split| split.bars);
        if bars {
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

    /// The gap between a column's cells: its own `gap`.
    fn pane_gap<W: WallHost>(_wall: &W, group: &Group) -> f64 {
        group.gap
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

    /// Resize a column's `split.h` proportionally when its row count changes
    /// (`old_rows` -> `new_rows`), preserving each cell's world height and `gap`.
    fn resize_tile_height_for_rows(
        split: &mut GroupSplit,
        gap: f64,
        old_rows: usize,
        new_rows: usize,
    ) {
        if old_rows == new_rows || old_rows == 0 || new_rows == 0 {
            return;
        }
        let gap = gap.max(0.0);
        let cell_h = (split.h - (old_rows.saturating_sub(1) as f64) * gap) / (old_rows as f64);
        if cell_h > 0.0 {
            split.h = (new_rows as f64) * cell_h + (new_rows.saturating_sub(1) as f64) * gap;
        }
    }

    /// Reconcile a column's `split.h` after `WallStore::prune` drops dead
    /// members before boot adoption (its `split::remove` can collapse a row
    /// in `split.tree` without scaling `split.h`). Returns `true` if
    /// `pruned.split` changed.
    pub(crate) fn reconcile_pruned_tile(&self, gid: &str, pruned: &mut Group) -> bool {
        let Some(old_split) = self.groups.get(gid).and_then(|g| g.split.as_ref()) else {
            return false;
        };
        let Some(new_split) = pruned.split.as_mut() else {
            return false;
        };
        let old_rows = Self::tile_tree_rows(&old_split.tree);
        let new_rows = Self::tile_tree_rows(&new_split.tree);
        if old_rows == new_rows {
            return false;
        }
        Self::resize_tile_height_for_rows(new_split, pruned.gap, old_rows, new_rows);
        true
    }

    /// Lay column `group` out as an even stack of `shown` (its shown
    /// members, or its one shown tab): its rect (its members' union, the
    /// first time), one cell a row filling it. A column is a split whose
    /// tree is this stack, made again on every layout. When its row count
    /// changes (members added, removed, hidden or shown, or a stack turned
    /// to tabs), `split.h` scales to keep each cell's height.
    fn tile_grid<W: WallHost>(
        &mut self,
        wall: &W,
        gid: &str,
        group: Group,
        shown: &[String],
    ) -> Result<Group, GroupError> {
        let tree = split::from_members(shown, 1).map_err(|err| GroupError::new(err.to_string()))?;
        if let Some(split) = group.split.as_ref() {
            // The same cells keep the ratios a fit gave them while a member
            // has an agent view to make room for, or while the fit's memo
            // still holds the shape to give back (it restores rect and ratios
            // together). Otherwise, and for new members, they are even
            // again: a fit's ratios outlived the view, uneven for good, when
            // they were kept regardless.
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
            Self::resize_tile_height_for_rows(&mut next_split, group.gap, old_rows, new_rows);
            return Ok(Group {
                split: Some(next_split),
                ..group
            });
        }
        // The first time: the rect the members packed at their own sizes
        // took, open agent views and title bars included.
        let rect = self
            .packed_extent(wall, &group, shown)
            .ok_or_else(|| GroupError::new("a column needs its terminals on the wall"))?;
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
        let sizes: Vec<Size> = shown
            .iter()
            .map(|id| self.metrics_of(wall, id).map(|m| Size::new(m.w, m.h)))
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

    /// Fit each shown member of `group` to its pane.
    fn layout_split<W: WallHost>(&self, wall: &mut W, group: &Group) {
        if let Some(fs_id) = wall.fullscreen_terminal_id() {
            if group.members.iter().any(|m| m == fs_id) {
                return;
            }
        }
        let room = self.bar_room_of(wall, group);
        for (id, &pane_rect) in &self.pane_rects_of(wall, group) {
            self.fit_pane(wall, id, pane_rect, room);
        }
    }

    /// Fit terminal `id` to world rect `pane_rect` (its title bar's `room` at the top, any
    /// Agent View inset beside): the size its cells take there, through the wall's resize
    /// path, and its body placed.
    fn fit_pane<W: WallHost>(&self, wall: &mut W, id: &str, pane_rect: Rect, room: f64) {
        {
            let Some(term) = wall.terminal(id) else {
                return;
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
    }

    pub(crate) fn sync_bars<W: WallHost>(&self, wall: &mut W) {
        for id in wall.terminal_ids() {
            if !self.tiles(&id) {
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
    fn a_new_column_stacks_its_members_top_to_bottom_filling_its_rect() {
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
        assert_eq!(g.layout, GroupLayout::Stack);
        assert_eq!(g.columns, 1);
        assert_eq!(
            g.split.as_ref().unwrap().tree,
            split::from_members(&["a", "b", "c", "d"], 1).unwrap()
        );
        assert_filled(&wall, &groups, &gid);
        let pr = groups.pane_rects(&wall, &gid).unwrap();
        assert_eq!(split::neighbor(&pr, "a", Direction::Right), None);
        assert_eq!(
            split::neighbor(&pr, "a", Direction::Down),
            Some("b".to_string())
        );
        let x = |id: &str| wall.terminals[id].position.x;
        assert!(
            ["b", "c", "d"].iter().all(|id| x(id) == x("a")),
            "one column"
        );
        // Cells as even as whole rows allow (a chain's ratios leave out the
        // gaps, so a deeper cell can be a row short).
        let cols = |id: &str| wall.terminals[id].cols;
        let rows = |id: &str| wall.terminals[id].rows;
        assert!(["b", "c", "d"].iter().all(|id| cols(id) == cols("a")));
        assert!(["b", "c", "d"].iter().all(|id| rows("a") - rows(id) <= 1));
        assert_eq!(
            wall.remembered.get("d").copied(),
            Some(wall.terminals["d"].position)
        );
        assert_eq!(groups.name_of(&gid, &upper).unwrap(), "A +3");
        assert!(groups.tiles("a"));
    }

    #[test]
    fn hiding_and_showing_a_member_restacks_and_it_reclaims_its_cell() {
        let (mut wall, mut groups) = FakeSplitWall::new(&[
            ("a", 80, 24, 0.0, 0.0),
            ("b", 80, 24, 0.0, 0.0),
            ("c", 80, 24, 0.0, 0.0),
        ]);
        let gid = groups
            .create(&mut wall, &["a", "b", "c"], CreateGroupOptions::default())
            .unwrap();
        let at = |wall: &FakeSplitWall, id: &str| wall.terminals[id].position;
        let before: Vec<Point> = ["a", "b", "c"].iter().map(|id| at(&wall, id)).collect();
        let rows = wall.terminals["c"].rows;
        let h = groups.get(&gid).unwrap().split.as_ref().unwrap().h;

        wall.hidden.insert("b".into());
        groups.relayout_of(&mut wall, "b").unwrap();
        let second = *groups.pane_rects(&wall, &gid).unwrap().get("c").unwrap();
        assert_eq!(
            at(&wall, "c").y,
            second.max_y - 1.5 * SY,
            "c moves up a cell"
        );
        assert!((at(&wall, "c").y - before[1].y).abs() < 1.0);
        assert!(
            rows.abs_diff(wall.terminals["c"].rows) <= 1,
            "cells keep their height"
        );
        assert!(groups.get(&gid).unwrap().split.as_ref().unwrap().h < h);
        assert_filled(&wall, &groups, &gid);

        wall.hidden.remove("b");
        groups.relayout_of(&mut wall, "b").unwrap();
        let restored: Vec<Point> = ["a", "b", "c"].iter().map(|id| at(&wall, id)).collect();
        assert_eq!(restored, before);
        assert_eq!(groups.get(&gid).unwrap().split.as_ref().unwrap().h, h);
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
    fn a_member_dropped_elsewhere_takes_the_nearest_cell_and_others_shift() {
        let (mut wall, mut groups) = FakeSplitWall::new(&[
            ("a", 80, 24, 0.0, 0.0),
            ("b", 80, 24, 0.0, 0.0),
            ("c", 80, 24, 0.0, 0.0),
        ]);
        let gid = groups
            .create(&mut wall, &["a", "b", "c"], CreateGroupOptions::default())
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
    fn a_member_steps_up_and_down_its_column_never_sideways_hidden_ones_kept() {
        let (mut wall, mut groups) = FakeTileWall::new(&[
            ("a", 100.0, 50.0, 0.0, 0.0),
            ("b", 100.0, 50.0, 0.0, 0.0),
            ("c", 100.0, 50.0, 0.0, 0.0),
            ("d", 100.0, 50.0, 0.0, 0.0),
        ]);
        let gid = groups
            .create(
                &mut wall,
                &["a", "b", "c", "d"],
                CreateGroupOptions::default(),
            )
            .unwrap();
        let places: Vec<Point> = ["a", "b", "c", "d"].iter().map(|id| wall.at(id)).collect();

        assert_eq!(
            groups.move_pane(&mut wall, "a", Direction::Up).unwrap(),
            None
        );
        assert_eq!(
            groups.move_pane(&mut wall, "d", Direction::Down).unwrap(),
            None
        );
        assert_eq!(
            groups.move_pane(&mut wall, "b", Direction::Left).unwrap(),
            None
        );
        assert_eq!(
            groups.move_pane(&mut wall, "b", Direction::Right).unwrap(),
            None
        );
        assert_eq!(
            groups.move_pane(&mut wall, "c", Direction::Up).unwrap(),
            Some("b".to_string())
        );
        assert_eq!(groups.get(&gid).unwrap().members, vec!["a", "c", "b", "d"]);
        assert_eq!(wall.at("c"), places[1]);

        wall.set_hidden("b", true);
        assert_eq!(
            groups.move_pane(&mut wall, "d", Direction::Up).unwrap(),
            Some("c".to_string())
        );
        assert_eq!(groups.get(&gid).unwrap().members, vec!["a", "d", "b", "c"]);
    }

    #[test]
    fn removing_ungrouping_and_regrouping_leaves_spots_and_drops_empty_group() {
        let (mut wall, mut groups) = FakeTileWall::new(&[
            ("a", 100.0, 50.0, 0.0, 0.0),
            ("b", 100.0, 50.0, 0.0, 0.0),
            ("c", 100.0, 50.0, 0.0, 0.0),
        ]);
        let g1 = groups
            .create(&mut wall, &["a", "b", "c"], CreateGroupOptions::default())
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
                    layout: Some(GroupLayout::Tabs),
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
            .set_gap(&mut wall, &gid, -1.0)
            .unwrap_err()
            .message()
            .contains("gap"));
        for old in ["tile", "freeform", "split", "grid"] {
            assert!(GroupLayout::from_str(old)
                .unwrap_err()
                .contains("'stack' or 'tabs'"));
        }
        assert!(groups
            .get("g-9")
            .unwrap_err()
            .message()
            .contains("no group 'g-9'"));
        assert!(groups
            .show_tab(&mut wall, &gid, "nope")
            .unwrap_err()
            .message()
            .contains("not in group"));
        assert!(groups.remove(&mut wall, &["a", "a"]).is_ok());
        assert!(groups
            .remove(&mut wall, &["a"])
            .unwrap_err()
            .message()
            .contains("in no group"));
    }

    #[test]
    fn bars_toggle_frees_bar_room_for_extra_row_and_restores_it() {
        let (mut wall, mut groups) =
            FakeSplitWall::new(&[("a", 80, 24, 0.0, 0.0), ("b", 80, 24, 0.0, -60.0)]);
        let gid = groups
            .create(&mut wall, &["a", "b"], CreateGroupOptions::default())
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
    fn a_member_inset_grows_its_column_to_fit_and_restores_when_cleared() {
        // Exercises `fitted_split` / `fit_memo` through `PaneInset`, as an
        // open agent view beside a member does.
        let (mut wall, mut groups) =
            FakeSplitWall::new(&[("a", 30, 24, 0.0, 0.0), ("b", 30, 24, 0.0, -60.0)]);
        let gid = groups
            .create(&mut wall, &["a", "b"], CreateGroupOptions::default())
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
        assert!(wall.terminals["a"].cols >= MIN_PANE_COLS);
        assert!(body.max_x <= pa.max_x + 1e-9);

        wall.insets.clear();
        groups.relayout(&mut wall, &gid).unwrap();
        assert_eq!(groups.get(&gid).unwrap().split.as_ref().unwrap().w, w0);
        assert_eq!(wall.terminals["a"].cols, wall.terminals["b"].cols);
        assert_filled(&wall, &groups, &gid);
    }

    #[test]
    fn removing_a_member_while_the_rest_are_hidden_leaves_no_stale_cell() {
        let (mut wall, mut groups) = FakeSplitWall::new(&[
            ("a", 80, 24, 0.0, 0.0),
            ("b", 80, 24, 90.0, 0.0),
            ("c", 80, 24, 180.0, 0.0),
        ]);
        let gid = groups
            .create(&mut wall, &["a", "b", "c"], CreateGroupOptions::default())
            .unwrap();
        wall.hidden.insert("b".into());
        wall.hidden.insert("c".into());
        groups.relayout(&mut wall, &gid).unwrap();
        groups.remove(&mut wall, &["a"]).unwrap();
        let g = groups.get(&gid).unwrap();
        assert_eq!(g.members, ["b", "c"]);
        assert_eq!(split::leaves(&g.split.as_ref().unwrap().tree), ["b", "c"]);
    }

    #[test]
    fn a_column_left_with_one_member_dissolves_into_a_lone_terminal() {
        let (mut wall, mut groups, gid) = three_stacked();
        groups.remove(&mut wall, &["c"]).unwrap();
        assert_eq!(groups.get(&gid).unwrap().members, ["a", "b"]);
        groups.remove(&mut wall, &["b"]).unwrap();
        assert_eq!(
            groups.group(&gid),
            None,
            "a column of one is just a terminal"
        );
        assert_eq!(groups.group_of("a"), None);

        // Taken by another column, or forgotten, alike.
        let (mut wall, mut groups, gid) = three_stacked();
        let g2 = groups
            .create(&mut wall, &["a", "b"], CreateGroupOptions::default())
            .unwrap();
        assert_eq!(groups.group(&gid), None, "c alone was left: dissolved");
        assert_eq!(groups.group_of("c"), None);
        groups.forget_terminal("b");
        assert_eq!(groups.group(&g2), None);
    }

    #[test]
    fn stacking_equal_terminals_one_above_the_other_moves_and_resizes_no_one() {
        let gap = GroupConfig::default().group_gap;
        let (mut wall, mut groups) = FakeSplitWall::new(&[
            ("a", 80, 24, 0.0, 0.0),
            ("b", 80, 24, 0.0, -(24.0 * SY + 2.0 * PAD + 1.5 * SY + gap)),
        ]);
        let b0 = wall.terminals["b"].position;
        groups
            .create(&mut wall, &["a", "b"], CreateGroupOptions::default())
            .unwrap();
        assert_eq!(wall.terminals["a"].position, Point::new(0.0, 0.0));
        assert!((wall.terminals["b"].position.y - b0.y).abs() < 1e-9);
        assert_eq!(wall.terminals["b"].position.x, b0.x);
        assert_eq!(
            (wall.terminals["a"].cols, wall.terminals["a"].rows),
            (80, 24)
        );
        assert_eq!(
            (wall.terminals["b"].cols, wall.terminals["b"].rows),
            (80, 24)
        );
    }

    // ── tabs (2026-12-11) ────────────────────────────────────────────────────

    /// A column of a, b and c, stacked.
    fn three_stacked() -> (FakeSplitWall, Groups, String) {
        let (mut wall, mut groups) = FakeSplitWall::new(&[
            ("a", 80, 24, 0.0, 0.0),
            ("b", 80, 24, 0.0, -60.0),
            ("c", 80, 24, 0.0, -120.0),
        ]);
        let gid = groups
            .create(&mut wall, &["a", "b", "c"], CreateGroupOptions::default())
            .unwrap();
        (wall, groups, gid)
    }

    #[test]
    fn a_tabs_column_lays_out_its_shown_tab_alone_and_the_others_keep_their_spots() {
        let (mut wall, mut groups, gid) = three_stacked();
        let b_at = wall.terminals["b"].position;
        let rows = wall.terminals["a"].rows;
        let h = groups.get(&gid).unwrap().split.as_ref().unwrap().h;

        groups
            .set_layout(
                &mut wall,
                &gid,
                GroupLayout::Tabs,
                SetLayoutOptions::default(),
            )
            .unwrap();
        assert_eq!(groups.shown_members(&wall, &gid).unwrap(), ["a"]);
        assert_eq!(groups.shown_tab(&wall, &gid).as_deref(), Some("a"));
        let panes = groups.pane_rects(&wall, &gid).unwrap();
        assert_eq!(panes.len(), 1, "one cell: the shown tab");
        assert_eq!(
            panes.get("a").unwrap().max_y,
            wall.terminals["a"].position.y + 1.5 * SY
        );
        assert!(
            rows.abs_diff(wall.terminals["a"].rows) <= 1,
            "the tab keeps its size"
        );
        assert_eq!(
            wall.terminals["b"].position, b_at,
            "a tab not shown stays put"
        );
        let tabs_h = groups.get(&gid).unwrap().split.as_ref().unwrap().h;
        assert!(
            tabs_h < h / 2.0,
            "the column is one cell tall: {tabs_h} of {h}"
        );

        groups
            .set_layout(
                &mut wall,
                &gid,
                GroupLayout::Stack,
                SetLayoutOptions::default(),
            )
            .unwrap();
        assert_eq!(groups.shown_members(&wall, &gid).unwrap(), ["a", "b", "c"]);
        assert_eq!(groups.get(&gid).unwrap().split.as_ref().unwrap().h, h);
        assert_filled(&wall, &groups, &gid);
    }

    #[test]
    fn showing_a_tab_puts_it_in_the_cell_and_a_hidden_shown_tab_hands_on() {
        let (mut wall, mut groups, gid) = three_stacked();
        groups
            .set_layout(
                &mut wall,
                &gid,
                GroupLayout::Tabs,
                SetLayoutOptions::default(),
            )
            .unwrap();
        let cell = *groups.pane_rects(&wall, &gid).unwrap().get("a").unwrap();

        assert!(groups.show_tab(&mut wall, &gid, "c").unwrap());
        assert!(
            !groups.show_tab(&mut wall, &gid, "c").unwrap(),
            "already shown"
        );
        assert_eq!(groups.get(&gid).unwrap().active.as_deref(), Some("c"));
        assert_eq!(groups.shown_members(&wall, &gid).unwrap(), ["c"]);
        assert_eq!(
            groups.pane_rects(&wall, &gid).unwrap().get("c").copied(),
            Some(cell),
            "the shown tab takes the one cell"
        );
        assert_eq!(wall.terminals["c"].position.y, cell.max_y - 1.5 * SY);

        // The shown tab hidden: the first shown member shows, and back.
        wall.hidden.insert("c".into());
        groups.relayout(&mut wall, &gid).unwrap();
        assert_eq!(groups.shown_tab(&wall, &gid).as_deref(), Some("a"));
        wall.hidden.remove("c");
        assert_eq!(groups.shown_tab(&wall, &gid).as_deref(), Some("c"));
    }

    #[test]
    fn column_step_walks_the_members_in_order_tabs_included_and_stops_at_the_ends() {
        let (mut wall, mut groups, gid) = three_stacked();
        assert_eq!(
            groups.column_step(&wall, &gid, "a", 1).as_deref(),
            Some("b")
        );
        assert_eq!(
            groups.column_step(&wall, &gid, "b", 1).as_deref(),
            Some("c")
        );
        assert_eq!(groups.column_step(&wall, &gid, "c", 1), None);
        assert_eq!(groups.column_step(&wall, &gid, "a", -1), None);
        assert_eq!(
            groups.column_step(&wall, &gid, "c", -2).as_deref(),
            Some("a")
        );
        // A tab not shown is still a step; a hidden member is not.
        groups
            .set_layout(
                &mut wall,
                &gid,
                GroupLayout::Tabs,
                SetLayoutOptions::default(),
            )
            .unwrap();
        assert_eq!(
            groups.column_step(&wall, &gid, "a", 1).as_deref(),
            Some("b")
        );
        wall.hidden.insert("b".into());
        assert_eq!(
            groups.column_step(&wall, &gid, "a", 1).as_deref(),
            Some("c")
        );
        assert_eq!(groups.column_step(&wall, &gid, "zz", 1), None);
    }

    #[test]
    fn a_terminal_put_below_a_member_joins_its_column_there_and_a_tabs_column_shows_it() {
        let (mut wall, mut groups, gid) = three_stacked();
        wall.add("n", 80, 24);
        groups.insert_below(&mut wall, &gid, "a", "n").unwrap();
        assert_eq!(groups.get(&gid).unwrap().members, ["a", "n", "b", "c"]);
        assert_filled(&wall, &groups, &gid);
        let x = |id: &str| wall.terminals[id].position.x;
        assert_eq!(x("n"), x("a"));

        groups
            .set_layout(
                &mut wall,
                &gid,
                GroupLayout::Tabs,
                SetLayoutOptions::default(),
            )
            .unwrap();
        wall.add("m", 80, 24);
        groups.insert_below(&mut wall, &gid, "c", "m").unwrap();
        assert_eq!(groups.get(&gid).unwrap().members, ["a", "n", "b", "c", "m"]);
        assert_eq!(groups.shown_tab(&wall, &gid).as_deref(), Some("m"));

        // One taken from another column leaves it, emptied, gone.
        let (mut wall2, mut groups2) =
            FakeSplitWall::new(&[("a", 80, 24, 0.0, 0.0), ("b", 80, 24, 100.0, 0.0)]);
        let g1 = groups2
            .create(&mut wall2, &["a"], CreateGroupOptions::default())
            .unwrap();
        let g2 = groups2
            .create(&mut wall2, &["b"], CreateGroupOptions::default())
            .unwrap();
        groups2.insert_below(&mut wall2, &g1, "a", "b").unwrap();
        assert_eq!(groups2.get(&g1).unwrap().members, ["a", "b"]);
        assert_eq!(groups2.group(&g2), None);
    }

    #[test]
    fn a_tab_dragged_and_dropped_keeps_every_member_once() {
        let (mut wall, mut groups, gid) = three_stacked();
        groups
            .set_layout(
                &mut wall,
                &gid,
                GroupLayout::Tabs,
                SetLayoutOptions::default(),
            )
            .unwrap();
        groups.show_tab(&mut wall, &gid, "b").unwrap();
        let cell = wall.terminals["b"].position;
        wall.place_body("b", Point::new(cell.x + 500.0, cell.y - 300.0));
        groups.drop_member(&mut wall, "b").unwrap();
        assert_eq!(groups.get(&gid).unwrap().members, ["a", "b", "c"]);
        assert_eq!(wall.terminals["b"].position, cell, "back in its cell");
        groups
            .set_layout(
                &mut wall,
                &gid,
                GroupLayout::Stack,
                SetLayoutOptions::default(),
            )
            .unwrap();
        assert_eq!(groups.shown_members(&wall, &gid).unwrap(), ["a", "b", "c"]);
    }

    /// Names shown terminals in tests: `a` is `A`.
    fn upper(id: &str) -> Option<String> {
        Some(id.to_uppercase())
    }

    /// An unnamed group is named for its first terminal and how many others it
    /// holds (2026-12-08); a person's name comes first.
    #[test]
    fn an_unnamed_group_is_named_for_its_first_terminal_and_the_count_of_the_rest() {
        let (mut wall, mut groups, gid) = three_stacked();
        assert_eq!(groups.name_of(&gid, &upper).unwrap(), "A +2");
        groups.rename(&mut wall, &gid, "plans").unwrap();
        assert_eq!(groups.name_of(&gid, &upper).unwrap(), "plans");
        groups.rename(&mut wall, &gid, " ").unwrap();
        assert_eq!(groups.name_of(&gid, &upper).unwrap(), "A +2");

        // Only shown terminals name and count: a gone or hidden first member
        // hands the name on.
        let without = |gone: &'static [&'static str]| {
            move |id: &str| (!gone.contains(&id)).then(|| id.to_uppercase())
        };
        assert_eq!(groups.name_of(&gid, &without(&["a"])).unwrap(), "B +1");
        assert_eq!(groups.name_of(&gid, &without(&["a", "b"])).unwrap(), "C");
        assert_eq!(
            groups.name_of(&gid, &without(&["a", "b", "c"])).unwrap(),
            "group 1"
        );
    }
}
