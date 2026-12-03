//! The wall's layout history over a Loro document (2026-12-02): undo, redo and
//! a log a person or the wall agent can read, and the document other devices
//! will sync.
//!
//! The document mirrors [`LayoutProjection`], each wall's entries keyed
//! `<host>/<ns>/<id>` (multiview SPEC §3.1): a root map `terminals` of one map
//! per terminal (`x`, `y`, `cols`, `rows`, `name`, `hidden`), so two devices
//! changing different fields of one terminal both keep theirs, and a root map
//! `groups` of each group as its JSON (a group changes as one value). Every
//! change is one Loro commit whose message is `BY\tWHAT` ([`Actor::label`] and
//! the verb line): the log `wall.history` reads, and what devices sync.
//!
//! Undo is this history's own, not Loro's `UndoManager` (2026-12-03): Loro's
//! groups split whenever another commit lands between two of a group's (an
//! agent's burst interrupted by a person's drag became two undo items), and
//! its map undo puts a field back even after someone else changed it since
//! (measured: `tests/loro_two_managers.rs`). Here a step is the fields one
//! change set, each with its value before and after, and an agent's whole
//! burst is one step however many changes interleave with it. Undoing a step
//! puts back only the fields that still hold its value: a field another
//! actor, a device or termd has changed since stays as it is. A step none of
//! whose fields can be put back (its terminals closed) is passed over. Steps
//! are this device's: another device's changes reach here as imports and are
//! never undone from here.
//!
//! A `sys:` change (a terminal appearing or going, termd answering a resize,
//! the wall settling after an undo) is kept in the document and the log and
//! is no step; a field it changes becomes the value the step that last set it
//! came to, so termd rounding an ask does not stop that ask being undone. An
//! undo or redo is logged by `undo` / `redo`, with the step's maker in what.

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use loro::{LoroDoc, LoroMap, LoroValue, ValueOrContainer};
use serde_json::Value;
use wall_core::history::{Actor, HistoryEntry, LayoutHistory, LayoutProjection, TermLayout};
use wall_core::store::WallGroup;

const TERMINALS: &str = "terminals";
const GROUPS: &str = "groups";
/// How many steps undo keeps.
const MAX_STEPS: usize = 500;

/// One field of the layout: a terminal's `x`, `y`, `cols`, `rows`, `name` or
/// `hidden`, or a whole group.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Field {
    Term(String, &'static str),
    Group(String),
}

/// What one step changed: each field's value before and after. `Null` for a
/// group means it did not exist.
type Changes = BTreeMap<Field, (Value, Value)>;

/// One undoable step: one person's change, or an agent's whole burst.
#[derive(Clone, Debug)]
struct Step {
    serial: u64,
    by: String,
    what: String,
    changes: Changes,
}

/// A layout history kept in a Loro document.
pub struct LoroHistory {
    doc: LoroDoc,
    /// `<host>/<ns>/`: this wall's keys in the shared document (multiview SPEC
    /// §3.1), so walls of several hosts and namespaces can share one doc.
    prefix: String,
    undo: Vec<Step>,
    redo: Vec<Step>,
    /// The open group: its maker, and the serial of the step its changes go
    /// into (none until its first change, or after that step is undone).
    open: Option<(String, Option<u64>)>,
    next_serial: u64,
}

impl Default for LoroHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl LoroHistory {
    /// An empty history for a wall with no host or namespace (tests, a
    /// scratch wall): its keys are `local/-/<id>`.
    pub fn new() -> Self {
        Self::for_wall("local", "-")
    }

    /// An empty history for the wall of termd namespace `ns` on `host`
    /// (rmuxai's bus host name); the wall's first record takes its layout.
    pub fn for_wall(host: &str, ns: &str) -> Self {
        let doc = LoroDoc::new();
        doc.set_record_timestamp(true);
        Self {
            doc,
            prefix: format!("{host}/{ns}/"),
            undo: Vec::new(),
            redo: Vec::new(),
            open: None,
            next_serial: 0,
        }
    }

    /// The document, for syncing it with other devices.
    pub fn doc(&self) -> &LoroDoc {
        &self.doc
    }

    /// The layout the document holds now.
    pub fn layout(&self) -> LayoutProjection {
        let mut out = LayoutProjection::default();
        let terms = self.doc.get_map(TERMINALS);
        for key in terms.keys() {
            let Some(id) = key.strip_prefix(self.prefix.as_str()) else { continue };
            if let Some(m) = child_map(&terms, &key) {
                if let Some(t) = read_term(&m) {
                    out.terminals.insert(id.to_string(), t);
                }
            }
        }
        let groups = self.doc.get_map(GROUPS);
        for key in groups.keys() {
            let Some(gid) = key.strip_prefix(self.prefix.as_str()) else { continue };
            if let Some(ValueOrContainer::Value(LoroValue::String(s))) = groups.get(&key) {
                if let Ok(g) = serde_json::from_str::<WallGroup>(&s) {
                    out.groups.insert(gid.to_string(), g);
                }
            }
        }
        out
    }

    fn key(&self, id: &str) -> String {
        format!("{}{id}", self.prefix)
    }

    /// A field's value in the document now; `None` when its terminal is gone.
    fn get(&self, f: &Field) -> Option<Value> {
        match f {
            Field::Term(id, name) => {
                let m = child_map(&self.doc.get_map(TERMINALS), &self.key(id))?;
                Some(match m.get(name) {
                    Some(ValueOrContainer::Value(v)) => loro_to_json(&v),
                    _ => Value::Null,
                })
            }
            Field::Group(gid) => Some(match self.doc.get_map(GROUPS).get(&self.key(gid)) {
                Some(ValueOrContainer::Value(LoroValue::String(s))) => Value::String(s.to_string()),
                _ => Value::Null,
            }),
        }
    }

    /// Set a field; false when its terminal is gone.
    fn set(&self, f: &Field, v: &Value) -> bool {
        match f {
            Field::Term(id, name) => {
                let Some(m) = child_map(&self.doc.get_map(TERMINALS), &self.key(id)) else {
                    return false;
                };
                m.insert(name, json_to_loro(v)).is_ok()
            }
            Field::Group(gid) => {
                let groups = self.doc.get_map(GROUPS);
                match v {
                    Value::String(s) => groups.insert(&self.key(gid), s.as_str()).is_ok(),
                    _ => groups.delete(&self.key(gid)).is_ok(),
                }
            }
        }
    }

    /// Write `layout` into the document and commit it as `by`'s; the fields
    /// it changed. Terminals appearing and going are committed apart, as a
    /// system change, and are never in a step.
    fn write(&self, layout: &LayoutProjection, what: &str, by: &Actor) -> Changes {
        let terms = self.doc.get_map(TERMINALS);
        let mut barrier = false;
        let present: Vec<String> = terms
            .keys()
            .filter(|k| k.starts_with(self.prefix.as_str()))
            .map(|k| k.to_string())
            .collect();
        for key in &present {
            if !layout.terminals.contains_key(&key[self.prefix.len()..]) {
                let _ = terms.delete(key);
                barrier = true;
            }
        }
        for (id, t) in &layout.terminals {
            if terms.get(&self.key(id)).is_none() {
                if let Ok(m) = terms.insert_container(&self.key(id), LoroMap::new()) {
                    for (name, v) in term_values(t) {
                        let _ = m.insert(name, json_to_loro(&v));
                    }
                    barrier = true;
                }
            }
        }
        if barrier {
            self.commit(&Actor::System("terminals".into()).label(), what);
        }

        let mut changes = Changes::new();
        for (id, t) in &layout.terminals {
            for (name, after) in term_values(t) {
                let f = Field::Term(id.clone(), name);
                let Some(before) = self.get(&f) else { continue };
                if before != after && self.set(&f, &after) {
                    changes.insert(f, (before, after));
                }
            }
        }
        let had: Vec<String> = self
            .doc
            .get_map(GROUPS)
            .keys()
            .filter(|k| k.starts_with(self.prefix.as_str()))
            .map(|k| k[self.prefix.len()..].to_string())
            .collect();
        let mut gids: Vec<String> = layout.groups.keys().cloned().collect();
        gids.extend(had.into_iter().filter(|g| !layout.groups.contains_key(g)));
        for gid in gids {
            let after = layout
                .groups
                .get(&gid)
                .and_then(|g| serde_json::to_string(g).ok())
                .map_or(Value::Null, Value::String);
            let f = Field::Group(gid);
            let before = self.get(&f).unwrap_or(Value::Null);
            if before != after && self.set(&f, &after) {
                changes.insert(f, (before, after));
            }
        }
        if !changes.is_empty() {
            self.commit(&by.label(), what);
        }
        changes
    }

    fn commit(&self, by: &str, what: &str) {
        self.doc.set_next_commit_message(&format!("{by}\t{what}"));
        self.doc.commit();
    }

    /// Put back each field of `step` that still holds its `from` value
    /// (`before` when redoing, `after` when undoing) to its other value; how
    /// many were put back.
    fn replay(&self, step: &Step, undoing: bool) -> usize {
        let mut put = 0;
        for (f, (before, after)) in &step.changes {
            let (from, to) = if undoing { (after, before) } else { (before, after) };
            if self.get(f).as_ref() == Some(from) && self.set(f, to) {
                put += 1;
            }
        }
        if put > 0 {
            let verb = if undoing { "undo" } else { "redo" };
            self.commit(verb, &format!("{}: {}", step.by, step.what));
        }
        put
    }
}

fn term_values(t: &TermLayout) -> [(&'static str, Value); 6] {
    [
        ("x", serde_json::json!(t.x)),
        ("y", serde_json::json!(t.y)),
        ("cols", serde_json::json!(i64::from(t.cols))),
        ("rows", serde_json::json!(i64::from(t.rows))),
        ("name", t.name.clone().map_or(Value::Null, Value::String)),
        ("hidden", Value::Bool(t.hidden)),
    ]
}

fn loro_to_json(v: &LoroValue) -> Value {
    match v {
        LoroValue::Double(d) => serde_json::json!(*d),
        LoroValue::I64(i) => serde_json::json!(*i),
        LoroValue::Bool(b) => Value::Bool(*b),
        LoroValue::String(s) => Value::String(s.to_string()),
        _ => Value::Null,
    }
}

fn json_to_loro(v: &Value) -> LoroValue {
    match v {
        Value::Bool(b) => LoroValue::Bool(*b),
        Value::Number(n) if n.is_i64() => LoroValue::I64(n.as_i64().unwrap_or(0)),
        Value::Number(n) => LoroValue::Double(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => LoroValue::from(s.as_str()),
        _ => LoroValue::Null,
    }
}

fn child_map(parent: &LoroMap, key: &str) -> Option<LoroMap> {
    match parent.get(key) {
        Some(ValueOrContainer::Container(c)) => c.into_map().ok(),
        _ => None,
    }
}

fn read_term(m: &LoroMap) -> Option<TermLayout> {
    let num = |k: &str| match m.get(k) {
        Some(ValueOrContainer::Value(LoroValue::Double(v))) => Some(v),
        Some(ValueOrContainer::Value(LoroValue::I64(v))) => Some(v as f64),
        _ => None,
    };
    let name = match m.get("name") {
        Some(ValueOrContainer::Value(LoroValue::String(s))) => Some(s.to_string()),
        _ => None,
    };
    let hidden = matches!(m.get("hidden"), Some(ValueOrContainer::Value(LoroValue::Bool(true))));
    Some(TermLayout {
        x: num("x")?,
        y: num("y")?,
        cols: num("cols")? as u32,
        rows: num("rows")? as u32,
        name,
        hidden,
    })
}

impl LayoutHistory for LoroHistory {
    fn record(&mut self, layout: &LayoutProjection, what: &str, by: &Actor) -> bool {
        let changes = self.write(layout, what, by);
        if changes.is_empty() {
            return false;
        }
        if matches!(by, Actor::System(_)) {
            // termd answering an ask, or the wall settling an undo: the field
            // is now what the step that set it came to, so undo still finds
            // it the step's, and redo the undo's.
            for (f, (before, after)) in &changes {
                if let Some(s) = self.undo.iter_mut().rev().find(|s| s.changes.contains_key(f)) {
                    if let Some(e) = s.changes.get_mut(f) {
                        if e.1 == *before {
                            e.1 = after.clone();
                        }
                    }
                }
                if let Some(s) = self.redo.iter_mut().rev().find(|s| s.changes.contains_key(f)) {
                    if let Some(e) = s.changes.get_mut(f) {
                        if e.0 == *before {
                            e.0 = after.clone();
                        }
                    }
                }
            }
            return false;
        }
        let label = by.label();
        // An open group's maker adds to its step, wherever it sits now, and
        // the step moves to the top: its last change is the newest.
        if let Some((owner, step)) = self.open.as_mut() {
            if *owner == label {
                let at = step.and_then(|serial| self.undo.iter().position(|s| s.serial == serial));
                if let Some(at) = at {
                    let mut s = self.undo.remove(at);
                    for (f, (before, after)) in changes {
                        s.changes
                            .entry(f)
                            .and_modify(|e| e.1 = after.clone())
                            .or_insert((before, after));
                    }
                    s.what = what.to_string();
                    self.undo.push(s);
                    self.redo.clear();
                    return true;
                }
                *step = Some(self.next_serial);
            }
        }
        self.undo.push(Step { serial: self.next_serial, by: label, what: what.to_string(), changes });
        self.next_serial += 1;
        self.redo.clear();
        if self.undo.len() > MAX_STEPS {
            self.undo.remove(0);
        }
        true
    }

    fn undo(&mut self) -> Result<Option<LayoutProjection>, String> {
        while let Some(step) = self.undo.pop() {
            if let Some((_, open)) = self.open.as_mut() {
                if *open == Some(step.serial) {
                    // The group stays open; its next change starts a new step.
                    *open = None;
                }
            }
            if self.replay(&step, true) > 0 {
                self.redo.push(step);
                return Ok(Some(self.layout()));
            }
        }
        Ok(None)
    }

    fn redo(&mut self) -> Result<Option<LayoutProjection>, String> {
        while let Some(step) = self.redo.pop() {
            if self.replay(&step, false) > 0 {
                self.undo.push(step);
                return Ok(Some(self.layout()));
            }
        }
        Ok(None)
    }

    fn begin(&mut self, by: &Actor) -> Result<(), String> {
        self.open = Some((by.label(), None));
        Ok(())
    }

    fn end(&mut self) {
        self.open = None;
    }

    fn depth(&self) -> (usize, usize) {
        (self.undo.len(), self.redo.len())
    }

    fn log(&self, n: usize, by: Option<&str>) -> Vec<HistoryEntry> {
        let mut out = Vec::new();
        let heads: Vec<_> = self.doc.oplog_frontiers().iter().collect();
        if n == 0 || heads.is_empty() {
            return out;
        }
        let _ = self.doc.travel_change_ancestors(&heads, &mut |change| {
            let msg = change.message.as_deref().unwrap_or("");
            let (who, what) = msg.split_once('\t').unwrap_or(("", msg));
            if by.is_none_or(|p| who.starts_with(p)) {
                out.push(HistoryEntry {
                    id: format!("{}:{}", change.id.peer, change.id.counter),
                    by: who.to_string(),
                    what: what.to_string(),
                    at: change.timestamp,
                });
            }
            if out.len() >= n {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        out
    }
}

#[cfg(test)]
mod tests;
