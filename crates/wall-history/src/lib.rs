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
//! Undo is linear and exact (2026-12-03). A step is the whole layout
//! before and after one change; undo puts back the newest step's before,
//! redo its after, and nothing else: the wall only ever returns to a state
//! it was in (less terminals since closed). An agent's burst
//! (`wall.history.begin` ... `.end`) is folded into one step from the layout
//! at its begin to the layout at its end, a person's steps made during it
//! included, and undoing it says how many of those it took back. Loro's own
//! `UndoManager` is not used: its groups split around any commit landing
//! inside them, and its map undo puts a field back over someone else's later
//! change (`tests/loro_two_managers.rs`); merging field by field above it
//! made states the wall was never in (a terminal in two groups). Undo that
//! leaves another device's changes alone comes back with sync.
//!
//! A `sys:` change (a terminal appearing or going, termd answering a resize,
//! the wall settling after an undo) is kept in the document and the log and
//! is no step: it is part of the next step's before. Undo and redo are logged
//! by `undo` / `redo`.

use std::ops::ControlFlow;
use std::sync::Arc;

use loro::{LoroDoc, LoroMap, LoroValue, ValueOrContainer};
use serde_json::Value;
use wall_core::history::{Actor, HistoryEntry, LayoutHistory, LayoutProjection, TermLayout, Undone};
use wall_core::store::WallGroup;

const TERMINALS: &str = "terminals";
const GROUPS: &str = "groups";
/// A root map whose one key a log note writes, so the note is a commit.
const NOTES: &str = "notes";
/// How many steps undo keeps, at most.
const MAX_STEPS: usize = 500;
/// And how much memory their snapshots may take (2026-12-03: a 200-terminal
/// wall's snapshot is ~32 KB, so ~250 steps there, all 500 at 100 or fewer).
const MAX_BYTES: usize = 8 << 20;

/// One field of the layout: a terminal's `x`, `y`, `cols`, `rows`, `name` or
/// `hidden`, or a whole group.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Field {
    Term(String, &'static str),
    Group(String),
}

/// One undoable step: the whole layout before and after it.
#[derive(Clone, Debug)]
struct Step {
    by: String,
    what: String,
    before: Arc<LayoutProjection>,
    after: Arc<LayoutProjection>,
    /// For an agent's folded burst: how many of its own changes it holds,
    /// and the makers of the other steps folded into it.
    burst: Option<(usize, Vec<String>)>,
    /// About how much memory `after` holds (`before` is the step below's).
    bytes: usize,
    /// The burst open when the step was made, if any: the steps `end` folds
    /// are the newest ones carrying its id, whatever was undone and redone.
    burst_id: Option<u64>,
}

/// About how much memory a snapshot holds.
fn snapshot_bytes(p: &LayoutProjection) -> usize {
    let terms: usize = p
        .terminals
        .iter()
        .map(|(id, t)| id.len() + t.name.as_ref().map_or(0, String::len) + 96)
        .sum();
    let groups: usize = p
        .groups
        .iter()
        .map(|(gid, g)| gid.len() + g.name.len() + 160 + g.members.iter().map(|m| m.len() + 88).sum::<usize>())
        .sum();
    terms + groups
}

impl Step {
    fn said(&self) -> String {
        match &self.burst {
            None => format!("{}: {}", self.by, self.what),
            Some((own, others)) => {
                let mut said = format!("{}'s burst ({own} change(s))", self.by);
                if !others.is_empty() {
                    let mut makers: Vec<&str> = others.iter().map(String::as_str).collect();
                    makers.sort_unstable();
                    makers.dedup();
                    said.push_str(&format!(
                        ", and {} change(s) by {} made during it",
                        others.len(),
                        makers.join(", ")
                    ));
                }
                said
            }
        }
    }
}

/// A layout history kept in a Loro document.
pub struct LoroHistory {
    doc: LoroDoc,
    /// `<host>/<ns>/`: this wall's keys in the shared document (multiview SPEC
    /// §3.1), so walls of several hosts and namespaces can share one doc.
    prefix: String,
    undo: Vec<Step>,
    redo: Vec<Step>,
    /// The layout as last recorded, `sys:` changes included: the next step's
    /// before. Steps next to each other share it.
    last: Arc<LayoutProjection>,
    /// The open burst: its maker and id.
    open: Option<(String, u64)>,
    next_burst: u64,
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
            last: Arc::new(LayoutProjection::default()),
            open: None,
            next_burst: 0,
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
    fn write(&self, layout: &LayoutProjection, what: &str, by: &str) -> bool {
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

        let mut changed = false;
        for (id, t) in &layout.terminals {
            for (name, after) in term_values(t) {
                let f = Field::Term(id.clone(), name);
                let Some(before) = self.get(&f) else { continue };
                if before != after && self.set(&f, &after) {
                    changed = true;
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
                changed = true;
            }
        }
        if changed {
            self.commit(by, what);
        }
        changed
    }

    fn commit(&self, by: &str, what: &str) {
        self.doc.set_next_commit_message(&format!("{by}\t{what}"));
        self.doc.commit();
    }

    /// Fold the open burst into one step: from the layout at its begin to
    /// the layout now, the other makers' steps made during it included.
    /// `ended_by` names the maker whose begin cut it short, for the log.
    fn fold(&mut self, ended_by: Option<&str>) {
        let Some((owner, id)) = self.open.take() else { return };
        let mark = self.undo.len()
            - self.undo.iter().rev().take_while(|s| s.burst_id == Some(id)).count();
        if let Some(by) = ended_by {
            self.note(&format!("{owner}'s burst ended by {by}'s begin"));
        }
        let steps: Vec<Step> = self.undo.drain(mark..).collect();
        let (Some(before), Some(after)) = (
            steps.first().map(|s| s.before.clone()),
            steps.last().map(|s| s.after.clone()),
        ) else {
            return;
        };
        let own = steps.iter().filter(|s| s.by == owner).count();
        let others: Vec<String> = steps.iter().filter(|s| s.by != owner).map(|s| s.by.clone()).collect();
        if own == 0 {
            // Nothing of the agent's: the steps stay as they were.
            self.undo.extend(steps);
            return;
        }
        let what = steps.iter().filter(|s| s.by == owner).map(|s| s.what.as_str()).collect::<Vec<_>>().join("; ");
        let bytes = snapshot_bytes(&after);
        let folded = Step {
            by: owner,
            what,
            before,
            after,
            burst: Some((own, others)),
            bytes,
            burst_id: None,
        };
        self.undo.push(folded);
    }

    /// A line in the log that changes no layout.
    fn note(&self, text: &str) {
        let _ = self.doc.get_map(NOTES).insert("last", text);
        self.commit("sys:history", text);
    }

    /// Put `to` in the document as an undo or redo, and make it the last.
    fn go_to(&mut self, to: Arc<LayoutProjection>, verb: &str, said: &str) {
        self.write(&to, said, verb);
        self.last = to;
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
        self.write(layout, what, &by.label());
        if *self.last == *layout {
            return false;
        }
        let after = Arc::new(layout.clone());
        if matches!(by, Actor::System(_)) {
            self.last = after;
            return false;
        }
        self.undo.push(Step {
            by: by.label(),
            what: what.to_string(),
            before: self.last.clone(),
            after: after.clone(),
            burst: None,
            bytes: snapshot_bytes(&after),
            burst_id: self.open.as_ref().map(|(_, id)| *id),
        });
        self.last = after;
        self.redo.clear();
        let mut total: usize = self.undo.iter().map(|s| s.bytes).sum();
        while self.undo.len() > 1 && (self.undo.len() > MAX_STEPS || total > MAX_BYTES) {
            total -= self.undo.remove(0).bytes;
        }
        true
    }

    fn undo(&mut self) -> Result<Option<Undone>, String> {
        let Some(step) = self.undo.pop() else { return Ok(None) };
        let said = step.said();
        self.go_to(step.before.clone(), "undo", &said);
        let layout = (*step.before).clone();
        self.redo.push(step);
        Ok(Some(Undone { layout, said }))
    }

    fn redo(&mut self) -> Result<Option<Undone>, String> {
        let Some(step) = self.redo.pop() else { return Ok(None) };
        let said = step.said();
        self.go_to(step.after.clone(), "redo", &said);
        let layout = (*step.after).clone();
        self.undo.push(step);
        Ok(Some(Undone { layout, said }))
    }

    fn begin(&mut self, by: &Actor) -> Result<(), String> {
        let label = by.label();
        self.fold(Some(&label));
        self.open = Some((label, self.next_burst));
        self.next_burst += 1;
        Ok(())
    }

    fn end(&mut self) {
        self.fold(None);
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
