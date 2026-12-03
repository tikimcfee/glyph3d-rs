//! The wall's layout history (2026-12-02): undo, redo and a log a person or
//! the wall agent can read. Kept in memory, for one wall: nothing syncs or
//! persists. Sync, when it comes, comes back behind
//! [`wall_core::history::LayoutHistory`].
//!
//! Undo is linear and exact (2026-12-03). A step is the whole layout
//! before and after one change; undo puts back the newest step's before,
//! redo its after, and nothing else: the wall only ever returns to a state
//! it was in (less terminals since closed). An agent's burst
//! (`wall.history.begin` ... `.end`) is folded into one step from the layout
//! at its begin to the layout at its end, a person's steps made during it
//! included, and undoing it says how many of those it took back. Merging
//! field by field instead made states the wall was never in (a terminal in
//! two groups).
//!
//! The log is a bounded list of who changed the layout and with what
//! ([`Actor::label`] and the verb line), newest last. A `sys:` change (a
//! terminal appearing or going, termd answering a resize, the wall settling
//! after an undo) is logged and is no step: it is part of the next step's
//! before. Undo and redo are logged by `undo` / `redo`, and terminals
//! appearing or going by `sys:terminals`, apart from the change they came
//! with.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use wall_core::history::{Actor, HistoryEntry, LayoutHistory, LayoutProjection, Undone};

/// How many steps undo keeps, at most.
const MAX_STEPS: usize = 500;
/// And how much memory their snapshots may take (2026-12-03: a 200-terminal
/// wall's snapshot is ~32 KB, so ~250 steps there, all 500 at 100 or fewer).
const MAX_BYTES: usize = 8 << 20;
/// How many log entries are kept, at most; the oldest go first.
const MAX_LOG: usize = 2000;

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
        .map(|(gid, g)| {
            gid.len() + g.name.len() + 160 + g.members.iter().map(|m| m.len() + 88).sum::<usize>()
        })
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

/// A layout history kept in memory.
#[derive(Default)]
pub struct LinearHistory {
    undo: Vec<Step>,
    redo: Vec<Step>,
    /// The layout as last recorded, `sys:` changes included: the next step's
    /// before. Steps next to each other share it.
    last: Arc<LayoutProjection>,
    /// The open burst: its maker and id.
    open: Option<(String, u64)>,
    next_burst: u64,
    /// Who changed what, newest last, at most [`MAX_LOG`].
    log: VecDeque<HistoryEntry>,
    /// The next log entry's id.
    next_entry: u64,
}

impl LinearHistory {
    /// An empty history; the wall's first record takes its layout.
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold the open burst into one step: from the layout at its begin to
    /// the layout now, the other makers' steps made during it included.
    /// `ended_by` names the maker whose begin cut it short, for the log.
    fn fold(&mut self, ended_by: Option<&str>) {
        let Some((owner, id)) = self.open.take() else {
            return;
        };
        let mark = self.undo.len()
            - self
                .undo
                .iter()
                .rev()
                .take_while(|s| s.burst_id == Some(id))
                .count();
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
        let others: Vec<String> = steps
            .iter()
            .filter(|s| s.by != owner)
            .map(|s| s.by.clone())
            .collect();
        if own == 0 {
            // Nothing of the agent's: the steps stay as they were.
            self.undo.extend(steps);
            return;
        }
        let what = steps
            .iter()
            .filter(|s| s.by == owner)
            .map(|s| s.what.as_str())
            .collect::<Vec<_>>()
            .join("; ");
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

    /// Log one line.
    fn note_as(&mut self, by: &str, what: &str) {
        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        self.log.push_back(HistoryEntry {
            id: self.next_entry.to_string(),
            by: by.to_string(),
            what: what.to_string(),
            at,
        });
        self.next_entry += 1;
        if self.log.len() > MAX_LOG {
            self.log.pop_front();
        }
    }

    /// A line in the log that changes no layout.
    fn note(&mut self, text: &str) {
        self.note_as("sys:history", text);
    }

    /// Log the change from the last layout to `to` as `by`'s: terminals
    /// appearing or going first, as `sys:terminals`, then the rest of it.
    fn log_change(&mut self, to: &LayoutProjection, what: &str, by: &str) {
        let from = self.last.clone();
        if !from.terminals.keys().eq(to.terminals.keys()) {
            self.note_as(&Actor::System("terminals".into()).label(), what);
        }
        let moved = to
            .terminals
            .iter()
            .any(|(id, t)| from.terminals.get(id).is_some_and(|was| was != t));
        if moved || from.groups != to.groups {
            self.note_as(by, what);
        }
    }

    /// Make `to` the last layout, as an undo or redo.
    fn go_to(&mut self, to: Arc<LayoutProjection>, verb: &str, said: &str) {
        self.log_change(&to, said, verb);
        self.last = to;
    }
}

impl LayoutHistory for LinearHistory {
    fn record(&mut self, layout: &LayoutProjection, what: &str, by: &Actor) -> bool {
        if *self.last == *layout {
            return false;
        }
        self.log_change(layout, what, &by.label());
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
        let Some(step) = self.undo.pop() else {
            return Ok(None);
        };
        let said = step.said();
        self.go_to(step.before.clone(), "undo", &said);
        let layout = (*step.before).clone();
        self.redo.push(step);
        Ok(Some(Undone { layout, said }))
    }

    fn redo(&mut self) -> Result<Option<Undone>, String> {
        let Some(step) = self.redo.pop() else {
            return Ok(None);
        };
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
        self.log
            .iter()
            .rev()
            .filter(|e| by.is_none_or(|p| e.by.starts_with(p)))
            .take(n)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests;
