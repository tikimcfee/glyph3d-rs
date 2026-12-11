//! The wall's strips, as a read-only view (`out/WALL-STRIPS-2026-12-11.md`).
//!
//! The wall lays its units (columns: a group, or a terminal on its own) out in rows,
//! each an ordered strip. [`StripsView`] is what a downstream reader (the kit's
//! minimap, the overview) sees of them: plain data, rebuilt by the wall each time it
//! is asked, never written back. Who owns what is in the design note's contract
//! (`out/wall-port/strips-contract-2026-12-11.md`).

use crate::geom::Rect;

/// One unit on a strip: a column (a group's id) or a terminal on its own.
#[derive(Clone, Debug, PartialEq)]
pub struct UnitView {
    /// The group id for a column, the terminal id for a lone terminal.
    pub id: String,
    /// Whether `id` names a group.
    pub group: bool,
    /// The name a person reads: the group's or terminal's shown name.
    pub label: String,
    /// The unit's box in world coordinates (frame, header and title bars included).
    pub rect: Rect,
    /// Whether the focused terminal is in this unit.
    pub focused: bool,
    /// Whether an agent in this unit is waiting on a person.
    pub attention: bool,
}

/// One row: a strip of units, left to right.
#[derive(Clone, Debug, PartialEq)]
pub struct RowView {
    /// Stable id of the row (`host:` for this host's agents, `host:<name>` for
    /// another host's, `shells`, `row:<n>` for one a person made).
    pub id: String,
    /// What the row is called on screen.
    pub label: String,
    pub units: Vec<UnitView>,
}

/// Everything a minimap needs: the rows, units off the rows, and where the camera is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StripsView {
    /// The rows, top to bottom.
    pub rows: Vec<RowView>,
    /// Units that sit on no row (floated by a person, or every unit while strips
    /// are off).
    pub floating: Vec<UnitView>,
    /// The part of the world the camera shows, beside the UI that covers the canvas.
    pub viewport: Rect,
    /// The union of every unit's rect and the viewport: the minimap's extent.
    pub bounds: Rect,
}

impl StripsView {
    /// Every unit, rows first (top to bottom, left to right), then floating ones.
    pub fn units(&self) -> impl Iterator<Item = &UnitView> {
        self.rows
            .iter()
            .flat_map(|r| r.units.iter())
            .chain(self.floating.iter())
    }
}

// ── what the store keeps, and the rules that place units (lane A, 2026-12-11) ──

/// A way along the strips (`wall.strip.focus`, `wall.strip.move`): the unit left or
/// right on the row, up or down within a column and past it to the next row, or the
/// row's first or last unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StripDir {
    Left,
    Right,
    Up,
    Down,
    First,
    Last,
}

impl StripDir {
    pub const fn as_str(self) -> &'static str {
        match self {
            StripDir::Left => "left",
            StripDir::Right => "right",
            StripDir::Up => "up",
            StripDir::Down => "down",
            StripDir::First => "first",
            StripDir::Last => "last",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [
            StripDir::Left,
            StripDir::Right,
            StripDir::Up,
            StripDir::Down,
            StripDir::First,
            StripDir::Last,
        ]
        .into_iter()
        .find(|d| d.as_str() == s)
    }
}

use std::collections::{BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::arrange::ArrangeBy;
use crate::geom::Point;

/// One row as the store keeps it: its id and its units' ids, left to right.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StripRow {
    pub id: String,
    pub slots: Vec<String>,
}

/// The rows and the units off them, as the store keeps them (`WallStore::strips`).
/// A unit id is a top-level group's id (a column) or the id of a terminal in no
/// group. Only verbs write it; [`reconcile`] keeps it in step with the wall.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StripsState {
    /// The rows, top to bottom.
    #[serde(default)]
    pub rows: Vec<StripRow>,
    /// Units a person took off the rows: they stay where they are put.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub floating: BTreeSet<String>,
    /// The top-left corner of the first row, world units: set once, when the rows
    /// are first laid out, at the top-left of what was on the wall then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<[f64; 2]>,
}

impl StripsState {
    /// Whether no unit is on a row or floating.
    pub fn is_empty(&self) -> bool {
        self.rows.iter().all(|r| r.slots.is_empty()) && self.floating.is_empty()
    }

    /// The row and slot `id` holds, if it is on a row.
    pub fn find(&self, id: &str) -> Option<(usize, usize)> {
        self.rows
            .iter()
            .enumerate()
            .find_map(|(r, row)| row.slots.iter().position(|s| s == id).map(|i| (r, i)))
    }

    /// Whether `id` is on a row or floating.
    pub fn holds(&self, id: &str) -> bool {
        self.floating.contains(id) || self.find(id).is_some()
    }

    /// Take `id` off its row (or off the floating set); whether it was there.
    pub fn remove(&mut self, id: &str) -> bool {
        let floated = self.floating.remove(id);
        let mut found = false;
        for row in &mut self.rows {
            let before = row.slots.len();
            row.slots.retain(|s| s != id);
            found |= row.slots.len() != before;
        }
        self.rows.retain(|r| !r.slots.is_empty());
        floated || found
    }

    /// Put `id` on row `row_id` at `slot` (clamped), making the row (at the place
    /// [`row_rank`] gives it) when there is none. Takes it off wherever it was first.
    pub fn insert(&mut self, id: &str, row_id: &str, slot: usize) {
        self.floating.remove(id);
        for row in &mut self.rows {
            row.slots.retain(|s| s != id);
        }
        let r = match self.rows.iter().position(|r| r.id == row_id) {
            Some(r) => r,
            None => self.add_row(row_id),
        };
        let row = &mut self.rows[r];
        let at = slot.min(row.slots.len());
        row.slots.insert(at, id.to_owned());
        self.rows.retain(|r| !r.slots.is_empty());
    }

    /// Add an empty row `row_id` where its rank puts it; its index.
    fn add_row(&mut self, row_id: &str) -> usize {
        let at = match row_rank(row_id) {
            Some(rank) => self
                .rows
                .iter()
                .position(|r| row_rank(&r.id).is_some_and(|other| other > rank))
                .unwrap_or(self.rows.len()),
            None => self.rows.len(),
        };
        self.rows.insert(
            at,
            StripRow {
                id: row_id.to_owned(),
                slots: Vec::new(),
            },
        );
        at
    }

    /// The id for a new row a person makes (`row:<n>`, the smallest unused `n` from 1).
    pub fn new_row_id(&self) -> String {
        (1..)
            .map(|n| format!("row:{n}"))
            .find(|id| self.rows.iter().all(|r| &r.id != id))
            .expect("an unused row id")
    }
}

/// The row a unit goes on when it first comes, from its section
/// ([`ArrangeBy::section_of`]): `host:` for this host's agents, `host:<name>` for
/// another host's, `shells` for terminals that are no agent's, `all` when arranging
/// by name.
pub fn row_for_section(by: ArrangeBy, section: &(u8, String)) -> String {
    match (by, section) {
        (ArrangeBy::Name, _) => "all".to_owned(),
        (_, (0, _)) => "host:".to_owned(),
        (_, (1, host)) => format!("host:{host}"),
        _ => "shells".to_owned(),
    }
}

/// What a row is called on screen.
pub fn row_label(row_id: &str) -> String {
    match row_id {
        "host:" => "here".to_owned(),
        "shells" | "all" => row_id.to_owned(),
        other => other
            .strip_prefix("host:")
            .or_else(|| other.strip_prefix("row:").map(|_| other))
            .unwrap_or(other)
            .to_owned(),
    }
}

/// Where a section's row stands among rows: this host's first, then each other
/// host's by name, then shells. A row a person made has none: it stays where it was
/// put, and a new section row never goes in by it.
pub fn row_rank(row_id: &str) -> Option<(u8, String)> {
    match row_id {
        "host:" | "all" => Some((0, String::new())),
        "shells" => Some((2, String::new())),
        other => other.strip_prefix("host:").map(|host| (1, host.to_owned())),
    }
}

/// One unit as the strips see it.
#[derive(Clone, Debug, PartialEq)]
pub struct StripUnit {
    /// A top-level group's id, or a lone terminal's.
    pub id: String,
    /// The row it goes on when it first comes ([`row_for_section`]).
    pub row: String,
    /// The shown terminals in it, in pane order.
    pub members: Vec<String>,
    /// Its outer size, world units, at the reading zoom.
    pub w: f64,
    pub h: f64,
}

/// What [`reconcile`] reads besides the units.
pub struct Hints<'a> {
    /// Whether a unit id still names a unit on the wall (shown or hidden).
    pub exists: &'a dyn Fn(&str) -> bool,
    /// The unit last focused that is on a row: a new unit on its row goes right of it.
    pub anchor: Option<&'a str>,
    /// The unit holding the agent that spawned a new unit's first agent, if any.
    pub spawner: &'a dyn Fn(&StripUnit) -> Option<String>,
    /// Each unit's terminals when the strips were last reconciled: a unit that went
    /// (a group dissolved, terminals gathered into a group) hands its slot to the
    /// units now holding them. A unit missing here held itself.
    pub members_before: &'a HashMap<String, Vec<String>>,
}

/// Bring `state` in step with `units` (the shown ones, in reading order): a unit
/// that went hands its slot to whatever now holds its terminals, or gives it up; a
/// new unit goes right of the anchor when that is on its row, else right of its
/// spawner's unit when that is, else at its row's end. Nothing else moves. Returns
/// whether `state` changed.
pub fn reconcile(state: &mut StripsState, units: &[StripUnit], hints: &Hints<'_>) -> bool {
    let before = state.clone();
    let shown: HashSet<&str> = units.iter().map(|u| u.id.as_str()).collect();
    let mut placed: HashSet<String> = HashSet::new();
    // What holds each terminal now, so a gone unit's slot goes to its heirs.
    let unit_of: HashMap<&str, &str> = units
        .iter()
        .flat_map(|u| u.members.iter().map(move |m| (m.as_str(), u.id.as_str())))
        .collect();
    let mut claimed: HashSet<String> = state
        .rows
        .iter()
        .flat_map(|r| r.slots.iter().cloned())
        .chain(state.floating.iter().cloned())
        .filter(|id| (hints.exists)(id))
        .collect();
    let heirs = |gone: &str, claimed: &mut HashSet<String>| -> Vec<String> {
        let held: Vec<String> = hints
            .members_before
            .get(gone)
            .cloned()
            .unwrap_or_else(|| vec![gone.to_owned()]);
        let mut out = Vec::new();
        for t in &held {
            if let Some(u) = unit_of.get(t.as_str()) {
                if !claimed.contains(*u) {
                    claimed.insert((*u).to_owned());
                    out.push((*u).to_owned());
                }
            }
        }
        out
    };
    for row in &mut state.rows {
        let mut slots = Vec::with_capacity(row.slots.len());
        for id in std::mem::take(&mut row.slots) {
            if (hints.exists)(&id) {
                if placed.insert(id.clone()) {
                    slots.push(id);
                }
            } else {
                for h in heirs(&id, &mut claimed) {
                    if placed.insert(h.clone()) {
                        slots.push(h);
                    }
                }
            }
        }
        row.slots = slots;
    }
    let floating = std::mem::take(&mut state.floating);
    for id in floating {
        if (hints.exists)(&id) {
            if placed.insert(id.clone()) {
                state.floating.insert(id);
            }
        } else {
            for h in heirs(&id, &mut claimed) {
                if placed.insert(h.clone()) {
                    state.floating.insert(h);
                }
            }
        }
    }
    state.rows.retain(|r| !r.slots.is_empty());
    // New units: right of the anchor, else of the spawner's unit, on their own row.
    let mut after: HashMap<String, String> = HashMap::new();
    for unit in units {
        if placed.contains(&unit.id) {
            continue;
        }
        let beside = |id: &str| {
            state
                .find(id)
                .filter(|(r, _)| state.rows[*r].id == unit.row)
        };
        let anchor = hints
            .anchor
            .filter(|a| shown.contains(a) || (hints.exists)(a))
            .and_then(|a| beside(a).map(|_| a.to_owned()))
            .or_else(|| (hints.spawner)(unit).filter(|s| beside(s).is_some()));
        match anchor {
            Some(a) => {
                // Several new units right of one anchor keep their own order.
                let last = after.get(&a).cloned().unwrap_or_else(|| a.clone());
                let (r, i) = beside(&last)
                    .or_else(|| beside(&a))
                    .expect("anchor on the row");
                let row_id = state.rows[r].id.clone();
                state.insert(&unit.id, &row_id, i + 1);
                after.insert(a, unit.id.clone());
            }
            None => {
                let end = state
                    .rows
                    .iter()
                    .find(|r| r.id == unit.row)
                    .map_or(0, |r| r.slots.len());
                state.insert(&unit.id, &unit.row, end);
            }
        }
        placed.insert(unit.id.clone());
    }
    *state != before
}

/// Where one unit goes ([`layout`]): the top-left corner of its outer box.
#[derive(Clone, Debug, PartialEq)]
pub struct Spot {
    pub id: String,
    pub top_left: Point,
}

/// One laid-out row: its id, its box (the units' extent), and its units' boxes.
#[derive(Clone, Debug, PartialEq)]
pub struct RowBand {
    pub id: String,
    pub rect: Rect,
    pub units: Vec<(String, Rect)>,
}

/// Lay the rows out from `origin` (the first row's top-left): each row one strip,
/// never wrapping, units `gap` apart, tops aligned; a row as tall as its tallest
/// unit, rows `row_gap` apart. A unit with no size in `sizes` (hidden) takes no
/// room; a row with nothing shown takes none.
pub fn layout(
    state: &StripsState,
    sizes: &HashMap<String, (f64, f64)>,
    origin: Point,
    gap: f64,
    row_gap: f64,
) -> Vec<RowBand> {
    let mut bands = Vec::new();
    let mut top = origin.y;
    for row in &state.rows {
        let mut x = origin.x;
        let mut h = 0.0_f64;
        let mut units = Vec::new();
        for id in &row.slots {
            let Some(&(w, uh)) = sizes.get(id) else {
                continue;
            };
            units.push((id.clone(), Rect::from_top_left(x, top, w, uh)));
            x += w + gap;
            h = h.max(uh);
        }
        if units.is_empty() {
            continue;
        }
        bands.push(RowBand {
            id: row.id.clone(),
            rect: Rect::new(origin.x, top - h, x - gap, top),
            units,
        });
        top -= h + row_gap;
    }
    bands
}

/// The spots [`layout`] gives every unit on a row.
pub fn spots(bands: &[RowBand]) -> Vec<Spot> {
    bands
        .iter()
        .flat_map(|b| {
            b.units.iter().map(|(id, r)| Spot {
                id: id.clone(),
                top_left: Point::new(r.min_x, r.max_y),
            })
        })
        .collect()
}

/// Where a unit dropped at `at` would go: the row whose band (its box, grown by
/// `reach_x` to the sides and `reach_y` up and down) holds `at`, and the slot among
/// that row's other units. `None`: off every row (the unit floats).
pub fn slot_at(
    bands: &[RowBand],
    unit: &str,
    at: Point,
    reach_x: f64,
    reach_y: f64,
) -> Option<(String, usize)> {
    let band = bands.iter().find(|b| {
        let r = b.rect;
        at.x >= r.min_x - reach_x
            && at.x <= r.max_x + reach_x
            && at.y >= r.min_y - reach_y
            && at.y <= r.max_y + reach_y
    })?;
    let slot = band
        .units
        .iter()
        .filter(|(id, _)| id != unit)
        .take_while(|(_, r)| r.centre().x < at.x)
        .count();
    Some((band.id.clone(), slot))
}

/// The insert hint for a unit dropped at `slot` of `band`: a bar `width` wide in the
/// gap where it would go, as tall as the row.
pub fn insert_hint(band: &RowBand, unit: &str, slot: usize, gap: f64, width: f64) -> Rect {
    let others: Vec<&Rect> = band
        .units
        .iter()
        .filter(|(id, _)| id != unit)
        .map(|(_, r)| r)
        .collect();
    let x = match (
        slot.checked_sub(1).and_then(|i| others.get(i)),
        others.get(slot),
    ) {
        (Some(left), _) => left.max_x + gap * 0.5,
        (None, Some(right)) => right.min_x - gap * 0.5,
        (None, None) => band.rect.min_x,
    };
    Rect::new(
        x - width * 0.5,
        band.rect.min_y,
        x + width * 0.5,
        band.rect.max_y,
    )
}

/// `state` with only the units `known` names, for comparing two layouts' rows: a
/// row left empty goes, and the origin is left out (it is set once, by the first
/// layout, and says nothing about order).
pub fn only_known(state: &StripsState, known: &dyn Fn(&str) -> bool) -> StripsState {
    StripsState {
        rows: state
            .rows
            .iter()
            .map(|r| StripRow {
                id: r.id.clone(),
                slots: r.slots.iter().filter(|s| known(s)).cloned().collect(),
            })
            .filter(|r| !r.slots.is_empty())
            .collect(),
        floating: state
            .floating
            .iter()
            .filter(|s| known(s))
            .cloned()
            .collect(),
        origin: None,
    }
}

/// `to` (an undo's rows) with every unit `now` holds that `to` does not know put
/// back where `now` has it: right of the nearest unit left of it on its row that
/// the result holds there, else first on that row; floating stays floating. An
/// older step never wipes a newer unit's place.
pub fn keep_unknown(
    to: &StripsState,
    now: &StripsState,
    known_to: &dyn Fn(&str) -> bool,
) -> StripsState {
    let mut out = to.clone();
    for row in &now.rows {
        for (i, id) in row.slots.iter().enumerate() {
            if known_to(id) || out.holds(id) {
                continue;
            }
            let after = row.slots[..i].iter().rev().find_map(|left| {
                out.rows
                    .iter()
                    .find(|r| r.id == row.id)
                    .and_then(|r| r.slots.iter().position(|s| s == left))
            });
            out.insert(id, &row.id, after.map_or(0, |p| p + 1));
        }
    }
    for id in &now.floating {
        if !known_to(id) && !out.holds(id) {
            out.floating.insert(id.clone());
        }
    }
    if out.origin.is_none() {
        out.origin = now.origin;
    }
    out
}

/// Put every row's units in name order (`wall.strip.sort`): `key` gives a unit's.
pub fn sort(state: &mut StripsState, key: &dyn Fn(&str) -> String) -> bool {
    let before = state.clone();
    for row in &mut state.rows {
        row.slots.sort_by_cached_key(|id| (key(id), id.clone()));
    }
    *state != before
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(id: &str, row: &str, w: f64, h: f64) -> StripUnit {
        StripUnit {
            id: id.into(),
            row: row.into(),
            members: vec![id.into()],
            w,
            h,
        }
    }

    fn slots(state: &StripsState) -> Vec<(String, Vec<String>)> {
        state
            .rows
            .iter()
            .map(|r| (r.id.clone(), r.slots.clone()))
            .collect()
    }

    fn run(state: &mut StripsState, units: &[StripUnit], anchor: Option<&str>) -> bool {
        let ids: HashSet<String> = units.iter().map(|u| u.id.clone()).collect();
        let exists = move |id: &str| ids.contains(id);
        let before = HashMap::new();
        reconcile(
            state,
            units,
            &Hints {
                exists: &exists,
                anchor,
                spawner: &|_| None,
                members_before: &before,
            },
        )
    }

    #[test]
    fn new_units_go_right_of_the_anchor_on_its_row_else_at_their_rows_end() {
        let mut state = StripsState::default();
        let mut units = vec![
            unit("a", "host:", 10.0, 10.0),
            unit("b", "host:", 10.0, 10.0),
            unit("s", "shells", 10.0, 10.0),
        ];
        assert!(run(&mut state, &units, None));
        assert_eq!(
            slots(&state),
            [
                ("host:".to_string(), vec!["a".to_string(), "b".into()]),
                ("shells".into(), vec!["s".into()]),
            ]
        );
        // Nothing new: nothing changes.
        assert!(!run(&mut state, &units, Some("a")));
        // Two new ones right of the anchor keep their order; one on another row goes
        // to that row's end.
        units.push(unit("c", "host:", 10.0, 10.0));
        units.push(unit("d", "host:", 10.0, 10.0));
        units.push(unit("t", "shells", 10.0, 10.0));
        assert!(run(&mut state, &units, Some("a")));
        assert_eq!(state.rows[0].slots, ["a", "c", "d", "b"]);
        assert_eq!(state.rows[1].slots, ["s", "t"]);
        // A host row goes between this host's and the shells.
        units.push(unit("r", "host:laptop", 10.0, 10.0));
        run(&mut state, &units, None);
        let ids: Vec<&str> = state.rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["host:", "host:laptop", "shells"]);
    }

    #[test]
    fn a_gone_unit_hands_its_slot_to_what_holds_its_terminals_now() {
        let mut state = StripsState::default();
        let units = vec![
            unit("a", "shells", 10.0, 10.0),
            unit("b", "shells", 10.0, 10.0),
            unit("c", "shells", 10.0, 10.0),
        ];
        run(&mut state, &units, None);
        // b and c gather into group g: g takes b's slot, and c's goes.
        let mut g = unit("g", "shells", 20.0, 10.0);
        g.members = vec!["b".into(), "c".into()];
        let now = vec![units[0].clone(), g];
        run(&mut state, &now, Some("a"));
        assert_eq!(state.rows[0].slots, ["a", "g"]);
        // g dissolves: its terminals take its slot, in order.
        let mut before = HashMap::new();
        before.insert("g".to_string(), vec!["b".to_string(), "c".to_string()]);
        let ids: HashSet<String> = units.iter().map(|u| u.id.clone()).collect();
        let exists = move |id: &str| ids.contains(id);
        let mut first = state.clone();
        first.rows[0].slots.insert(0, "z".into());
        reconcile(
            &mut first,
            &units,
            &Hints {
                exists: &exists,
                anchor: Some("a"),
                spawner: &|_| None,
                members_before: &before,
            },
        );
        assert_eq!(first.rows[0].slots, ["a", "b", "c"]);
    }

    #[test]
    fn rows_never_wrap_and_stack_from_the_origin() {
        let mut state = StripsState::default();
        let units = vec![
            unit("a", "host:", 100.0, 50.0),
            unit("b", "host:", 100.0, 70.0),
            unit("s", "shells", 80.0, 40.0),
        ];
        run(&mut state, &units, None);
        let sizes: HashMap<String, (f64, f64)> =
            units.iter().map(|u| (u.id.clone(), (u.w, u.h))).collect();
        let bands = layout(&state, &sizes, Point::new(5.0, 7.0), 10.0, 40.0);
        let at: HashMap<String, Point> = spots(&bands)
            .into_iter()
            .map(|s| (s.id, s.top_left))
            .collect();
        assert_eq!(at["a"], Point::new(5.0, 7.0));
        assert_eq!(at["b"], Point::new(115.0, 7.0));
        // The next row starts below the tallest unit of the first, a row gap down.
        assert_eq!(at["s"], Point::new(5.0, 7.0 - 70.0 - 40.0));
        assert_eq!(bands[0].rect, Rect::new(5.0, 7.0 - 70.0, 215.0, 7.0));
        // A unit with no size (hidden) takes no room and keeps its slot.
        let mut hidden = sizes.clone();
        hidden.remove("a");
        let bands = layout(&state, &hidden, Point::new(5.0, 7.0), 10.0, 40.0);
        assert_eq!(bands[0].units[0].0, "b");
        assert_eq!(state.rows[0].slots, ["a", "b"]);
    }

    #[test]
    fn a_drop_finds_its_row_and_slot_or_floats() {
        let mut state = StripsState::default();
        let units = vec![
            unit("a", "host:", 100.0, 50.0),
            unit("b", "host:", 100.0, 50.0),
            unit("c", "host:", 100.0, 50.0),
            unit("s", "shells", 100.0, 50.0),
        ];
        run(&mut state, &units, None);
        let sizes: HashMap<String, (f64, f64)> =
            units.iter().map(|u| (u.id.clone(), (u.w, u.h))).collect();
        let bands = layout(&state, &sizes, Point::new(0.0, 0.0), 10.0, 40.0);
        // c dropped between a and b, on the first row.
        assert_eq!(
            slot_at(&bands, "c", Point::new(105.0, -20.0), 20.0, 20.0),
            Some(("host:".into(), 1))
        );
        // a dropped past the row's end.
        assert_eq!(
            slot_at(&bands, "a", Point::new(330.0, -20.0), 20.0, 20.0),
            Some(("host:".into(), 2))
        );
        // Onto the shells row, before s.
        assert_eq!(
            slot_at(&bands, "a", Point::new(10.0, -110.0), 20.0, 20.0),
            Some(("shells".into(), 0))
        );
        // Far below every row: off them all.
        assert_eq!(
            slot_at(&bands, "a", Point::new(10.0, -900.0), 20.0, 20.0),
            None
        );
        // The hint sits in the gap between a and b.
        let hint = insert_hint(&bands[0], "c", 1, 10.0, 4.0);
        assert_eq!((hint.min_x, hint.max_x), (103.0, 107.0));
        assert_eq!((hint.min_y, hint.max_y), (-50.0, 0.0));
    }

    #[test]
    fn an_older_rows_state_keeps_the_newer_units_and_known_filters() {
        let mut to = StripsState::default();
        to.insert("a", "shells", 0);
        to.insert("b", "shells", 1);
        let mut now = StripsState::default();
        now.insert("b", "shells", 0);
        now.insert("a", "shells", 1);
        now.insert("n", "shells", 2);
        now.insert("m", "row:1", 0);
        now.floating.insert("f".into());
        let known = |id: &str| matches!(id, "a" | "b");
        let back = keep_unknown(&to, &now, &known);
        // The undo's order for what it knows; a newer unit right of the unit it
        // stood right of (n was right of a).
        assert_eq!(back.rows[0].slots, ["a", "n", "b"]);
        assert_eq!(back.rows[1].id, "row:1");
        assert_eq!(back.rows[1].slots, ["m"]);
        assert!(back.floating.contains("f"));
        let k = only_known(&now, &known);
        assert_eq!(k.rows.len(), 1, "row:1 had nothing known: gone");
        assert_eq!(k.rows[0].slots, ["b", "a"]);
        assert!(k.floating.is_empty());
    }

    #[test]
    fn insert_and_remove_keep_rows_tidy_and_sort_orders_by_name() {
        let mut state = StripsState::default();
        state.insert("b", "host:", 0);
        state.insert("a", "host:", 5);
        state.insert("x", "row:1", 0);
        assert_eq!(state.new_row_id(), "row:2");
        assert_eq!(state.rows[0].slots, ["b", "a"]);
        // A section row never goes in among by a person's row's place: after it.
        state.insert("s", "shells", 0);
        let ids: Vec<&str> = state.rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["host:", "row:1", "shells"]);
        assert!(sort(&mut state, &|id| id.to_owned()));
        assert_eq!(state.rows[0].slots, ["a", "b"]);
        assert!(!sort(&mut state, &|id| id.to_owned()));
        assert!(state.remove("x"));
        assert_eq!(state.rows.len(), 2, "an emptied row goes");
        state.floating.insert("f".into());
        state.insert("f", "shells", 0);
        assert!(
            state.floating.is_empty(),
            "putting a unit on a row unfloats it"
        );
        let json = serde_json::to_string(&state).unwrap();
        let back: StripsState = serde_json::from_str(&json).unwrap();
        assert_eq!(back, state);
        let old: StripsState = serde_json::from_str("{}").unwrap();
        assert!(old.is_empty());
    }
}
