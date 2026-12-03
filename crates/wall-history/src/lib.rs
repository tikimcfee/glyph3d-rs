//! The wall's layout history over a Loro document (2026-12-02): undo, redo and
//! a log a person or the wall agent can read, and the document other devices
//! will sync.
//!
//! The document mirrors [`LayoutProjection`], each wall's entries keyed
//! `<host>/<ns>/<id>` (multiview SPEC §3.1): a root map `terminals` of one map
//! per terminal (`x`, `y`, `cols`, `rows`, `name`, `hidden`), so two devices
//! changing different fields of one terminal both keep theirs, and a root map
//! `groups` of each group as its JSON (a group changes as one value). Each
//! step is one Loro commit whose message is `BY\tWHAT` ([`Actor::label`] and
//! the verb line), with its origin `BY`.
//!
//! Loro's `UndoManager` undoes only this peer's commits, rebased over anything
//! imported since, and leaves out every commit whose origin starts `sys:`: a
//! terminal appearing or going (a barrier, not undoable), termd answering a
//! resize, and the wall settling after an undo is applied.

use std::ops::ControlFlow;

use loro::{LoroDoc, LoroMap, LoroValue, UndoManager, ValueOrContainer};
use wall_core::history::{Actor, HistoryEntry, LayoutHistory, LayoutProjection, TermLayout};
use wall_core::store::WallGroup;

const TERMINALS: &str = "terminals";
const GROUPS: &str = "groups";
/// Commits with an origin under this prefix never reach the undo stack.
const SYSTEM: &str = "sys:";
/// How many steps undo keeps.
const MAX_STEPS: usize = 500;

/// A layout history kept in a Loro document.
pub struct LoroHistory {
    doc: LoroDoc,
    undo: UndoManager,
    /// `<host>/<ns>/`: this wall's keys in the shared document (multiview SPEC
    /// §3.1), so walls of several hosts and namespaces can share one doc.
    prefix: String,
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
        let mut undo = UndoManager::new(&doc);
        undo.add_exclude_origin_prefix(SYSTEM);
        undo.set_max_undo_steps(MAX_STEPS);
        Self { doc, undo, prefix: format!("{host}/{ns}/") }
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

    /// Write `layout` into the document; true when a step was made. Terminals
    /// appearing and going are committed apart, as a system commit.
    fn write(&self, layout: &LayoutProjection, what: &str, by: &Actor) -> bool {
        let terms = self.doc.get_map(TERMINALS);
        // Barriers first: a terminal that appeared or went is not anyone's step.
        let mut barrier = false;
        let key = |id: &str| format!("{}{id}", self.prefix);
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
            if terms.get(&key(id)).is_none() {
                if let Ok(m) = terms.insert_container(&key(id), LoroMap::new()) {
                    write_term(&m, t, None);
                    barrier = true;
                }
            }
        }
        if barrier {
            self.commit(&Actor::System("terminals".into()), what);
        }

        let mut changed = false;
        for (id, t) in &layout.terminals {
            let Some(m) = child_map(&terms, &key(id)) else { continue };
            let before = read_term(&m);
            if before.as_ref() != Some(t) {
                write_term(&m, t, before.as_ref());
                changed = true;
            }
        }
        let groups = self.doc.get_map(GROUPS);
        let had: Vec<String> = groups
            .keys()
            .filter(|k| k.starts_with(self.prefix.as_str()))
            .map(|k| k.to_string())
            .collect();
        for key in &had {
            if !layout.groups.contains_key(&key[self.prefix.len()..]) {
                let _ = groups.delete(key);
                changed = true;
            }
        }
        for (gid, g) in &layout.groups {
            let Ok(json) = serde_json::to_string(g) else { continue };
            let same = match groups.get(&key(gid)) {
                Some(ValueOrContainer::Value(LoroValue::String(s))) => *s == *json,
                _ => false,
            };
            if !same {
                let _ = groups.insert(&key(gid), json);
                changed = true;
            }
        }
        if changed {
            self.commit(by, what);
        }
        changed && !matches!(by, Actor::System(_))
    }

    fn commit(&self, by: &Actor, what: &str) {
        let label = by.label();
        self.doc.set_next_commit_message(&format!("{label}\t{what}"));
        self.doc.set_next_commit_origin(&label);
        self.doc.commit();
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

/// Write only the fields that differ from `before`, so a field another device
/// changed meanwhile is not overwritten with the value it already had here.
fn write_term(m: &LoroMap, t: &TermLayout, before: Option<&TermLayout>) {
    let differs = |same: &dyn Fn(&TermLayout) -> bool| before.is_none_or(|b| !same(b));
    if differs(&|b| b.x == t.x) {
        let _ = m.insert("x", t.x);
    }
    if differs(&|b| b.y == t.y) {
        let _ = m.insert("y", t.y);
    }
    if differs(&|b| b.cols == t.cols) {
        let _ = m.insert("cols", i64::from(t.cols));
    }
    if differs(&|b| b.rows == t.rows) {
        let _ = m.insert("rows", i64::from(t.rows));
    }
    if differs(&|b| b.name == t.name) {
        let _ = match &t.name {
            Some(n) => m.insert("name", n.as_str()),
            None => m.insert("name", LoroValue::Null),
        };
    }
    if differs(&|b| b.hidden == t.hidden) {
        let _ = m.insert("hidden", t.hidden);
    }
}

impl LayoutHistory for LoroHistory {
    fn record(&mut self, layout: &LayoutProjection, what: &str, by: &Actor) -> bool {
        self.write(layout, what, by)
    }

    fn undo(&mut self) -> Result<Option<LayoutProjection>, String> {
        // An item whose every op touched a terminal since closed applies
        // nothing (Loro answers false and spends it): go on to the next.
        while self.undo.can_undo() {
            if self.undo.undo().map_err(|e| format!("undo: {e}"))? {
                return Ok(Some(self.layout()));
            }
        }
        Ok(None)
    }

    fn redo(&mut self) -> Result<Option<LayoutProjection>, String> {
        while self.undo.can_redo() {
            if self.undo.redo().map_err(|e| format!("redo: {e}"))? {
                return Ok(Some(self.layout()));
            }
        }
        Ok(None)
    }

    fn begin(&mut self) -> Result<(), String> {
        self.undo
            .group_start()
            .map_err(|e| format!("a history group is already open: {e}"))
    }

    fn end(&mut self) {
        self.undo.group_end();
    }

    fn depth(&self) -> (usize, usize) {
        (self.undo.undo_count(), self.undo.redo_count())
    }

    fn log(&self, n: usize, by: Option<&str>) -> Vec<HistoryEntry> {
        let mut out = Vec::new();
        let heads: Vec<_> = self.doc.oplog_frontiers().iter().collect();
        if n == 0 || heads.is_empty() {
            return out;
        }
        let _ = self.doc.travel_change_ancestors(&heads, &mut |change| {
            let msg = change.message.as_deref().unwrap_or("");
            let (who, what) = msg.split_once('\t').unwrap_or(("undo/redo", msg));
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
