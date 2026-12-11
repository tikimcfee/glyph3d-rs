//! The wall's layout history seam (`wall.undo`, `wall.redo`, `wall.history`,
//! 2026-12-02): what of the wall is undoable, and the trait a history keeps it
//! behind.
//!
//! The live model stays the source of truth. After each verb, gesture or chord
//! the wall takes its [`LayoutProjection`] and hands it to its
//! [`LayoutHistory`], if one is set: the history records a step when the
//! projection changed and nothing otherwise, so no verb needs to say whether
//! it mutates. Undo and redo hand back the projection to return to, which the
//! wall applies through its own setters (positions, resizes asked of termd,
//! hidden, names, groups).
//!
//! The history itself is another crate's (`wall-history`, linear and in
//! memory), so this crate keeps to `serde` and `term-cells`; a history that
//! syncs, if one comes, goes behind the same trait. Spawning and
//! closing a terminal are not undoable (a closed program does not come back):
//! a terminal the wall no longer has is skipped when a step is applied, and one
//! the step does not know is left where it is.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::store::WallGroup;

/// One terminal's undoable layout.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TermLayout {
    /// Top-left corner of the body panel, world units (y up).
    pub x: f64,
    pub y: f64,
    pub cols: u32,
    pub rows: u32,
    /// The name a person or agent gave it; `None` when it has none.
    pub name: Option<String>,
    pub hidden: bool,
}

/// Everything of the wall that undo returns to.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LayoutProjection {
    pub terminals: BTreeMap<String, TermLayout>,
    pub groups: BTreeMap<String, WallGroup>,
    /// The clips on the graph's wires (`wall.clip.*`, 2026-12-04).
    #[serde(default)]
    pub clips: BTreeMap<String, crate::clips::Clip>,
    /// The rows and the units off them (`wall.strip.*`, 2026-12-11).
    #[serde(default)]
    pub strips: crate::strips::StripsState,
}

/// Who made a step: a person (and, when named, where), an agent, or the system
/// settling what it was asked (termd answering a resize, an undo applied).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Actor {
    Person(String),
    Agent(String),
    /// Not undoable on its own: the history keeps it so the document matches
    /// the wall, and leaves it off the undo stack.
    System(String),
}

impl Actor {
    /// The label a history entry carries: `person`, `agent:NAME`, `sys:WHAT`.
    pub fn label(&self) -> String {
        match self {
            Actor::Person(who) if who.is_empty() => "person".into(),
            Actor::Person(who) => format!("person:{who}"),
            Actor::Agent(name) => format!("agent:{name}"),
            Actor::System(what) => format!("sys:{what}"),
        }
    }
}

/// One recorded step, as `wall.history` lists it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// Opaque entry id, rising with each entry.
    pub id: String,
    /// Who made it ([`Actor::label`]).
    pub by: String,
    /// What was run: the verb line, the gesture or the group's label.
    pub what: String,
    /// Unix seconds.
    pub at: i64,
}

/// What an undo or redo hands back: the layout to put the wall in, and what
/// it took back or replayed, in words.
#[derive(Clone, Debug, PartialEq)]
pub struct Undone {
    pub layout: LayoutProjection,
    pub said: String,
}

/// A layout history the wall records into and undoes from.
pub trait LayoutHistory {
    /// Record `layout` as the state after `what`, by `by`. Returns whether it
    /// differed from the last recorded state (and so made a step).
    fn record(&mut self, layout: &LayoutProjection, what: &str, by: &Actor) -> bool;
    /// Undo the newest step: the layout to return to and what was undone, or
    /// `None` when there is nothing to undo.
    fn undo(&mut self) -> Result<Option<Undone>, String>;
    /// Redo the last undone step.
    fn redo(&mut self) -> Result<Option<Undone>, String>;
    /// Open a burst for `by`: from here to [`LayoutHistory::end`] is one step,
    /// whoever else changes the layout in between. An open burst, anyone's,
    /// is ended first.
    fn begin(&mut self, by: &Actor) -> Result<(), String>;
    /// End the open burst, folding it into one step.
    fn end(&mut self);
    /// How many steps undo and redo can take.
    fn depth(&self) -> (usize, usize);
    /// The newest `n` entries, newest first; only `by`'s when given (a prefix of
    /// [`Actor::label`], so `agent` matches every agent).
    fn log(&self, n: usize, by: Option<&str>) -> Vec<HistoryEntry>;
}
