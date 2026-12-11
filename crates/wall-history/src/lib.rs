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

/// Fold a non-empty chronological run of burst steps into one step owned by
/// `owner`. If none of the steps belong to `owner`, clears their `burst_id`
/// and returns them unfolded in `Err`.
fn fold_chronological_run(mut steps: Vec<Step>, owner: &str) -> Result<Step, Vec<Step>> {
    let own = steps.iter().filter(|s| s.by == owner).count();
    if own == 0 {
        for s in &mut steps {
            s.burst_id = None;
        }
        return Err(steps);
    }
    let before = steps.first().expect("non-empty run").before.clone();
    let after = steps.last().expect("non-empty run").after.clone();
    let others: Vec<String> = steps
        .iter()
        .filter(|s| s.by != owner)
        .map(|s| s.by.clone())
        .collect();
    let what = steps
        .iter()
        .filter(|s| s.by == owner)
        .map(|s| s.what.as_str())
        .collect::<Vec<_>>()
        .join("; ");
    let bytes = snapshot_bytes(&after);
    Ok(Step {
        by: owner.to_owned(),
        what,
        before,
        after,
        burst: Some((own, others)),
        bytes,
        burst_id: None,
    })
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
    /// Steps of the burst that were already undone sit in `self.redo` (in
    /// reverse chronological order) and are folded there as well so a redo
    /// replays the burst as one step rather than step by step.
    /// `ended_by` names the maker whose begin cut it short, for the log.
    fn fold(&mut self, ended_by: Option<&str>) {
        let Some((owner, id)) = self.open.take() else {
            return;
        };
        if let Some(by) = ended_by {
            self.note(&format!("{owner}'s burst ended by {by}'s begin"));
        }

        // Fold any trailing steps of this burst still on the undo stack.
        let mark = self.undo.len()
            - self
                .undo
                .iter()
                .rev()
                .take_while(|s| s.burst_id == Some(id))
                .count();
        if mark < self.undo.len() {
            let steps: Vec<Step> = self.undo.drain(mark..).collect();
            match fold_chronological_run(steps, &owner) {
                Ok(folded) => self.undo.push(folded),
                Err(steps) => self.undo.extend(steps),
            }
        }

        // Fold any steps of this burst already undone onto the redo stack.
        // Because `record` clears `redo` and `undo`/`redo` move steps one by one,
        // all steps tagged with `id` in `self.redo` form one contiguous slice
        // stored in reverse chronological order.
        if let Some(lo) = self.redo.iter().position(|s| s.burst_id == Some(id)) {
            let hi = self
                .redo
                .iter()
                .rposition(|s| s.burst_id == Some(id))
                .expect("lo found above")
                + 1;
            let mut steps: Vec<Step> = self.redo.drain(lo..hi).collect();
            steps.reverse();
            match fold_chronological_run(steps, &owner) {
                Ok(folded) => self.redo.insert(lo, folded),
                Err(mut steps) => {
                    steps.reverse();
                    self.redo.splice(lo..lo, steps);
                }
            }
        }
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
        let terminals_changed = !from.terminals.keys().eq(to.terminals.keys());
        let sys_terminals = Actor::System("terminals".into()).label();
        if terminals_changed {
            self.note_as(&sys_terminals, what);
        }
        let moved = to
            .terminals
            .iter()
            .any(|(id, t)| from.terminals.get(id).is_some_and(|was| was != t));
        // The rows changing alone (a float, a slot that moved nothing yet) is a step too.
        let rearranged =
            moved || from.groups != to.groups || from.clips != to.clips || from.strips != to.strips;
        if rearranged && !(terminals_changed && by == sys_terminals) {
            self.note_as(by, what);
        }
    }

    /// Make `to` the last layout, as an undo or redo, keeping `self.last`
    /// restricted to terminals still live (undo/redo never resurrects or kills
    /// terminals, so it must not log bogus `sys:terminals` entries).
    fn go_to(&mut self, to: &LayoutProjection, verb: &str, said: &str) {
        self.note_as(verb, said);
        self.last = Arc::new(project_to_live(to, &self.last));
    }
}

/// Project `target` onto the terminals currently live in `live` so `self.last`
/// after an undo/redo reflects only surviving terminals.
fn project_to_live(target: &LayoutProjection, live: &LayoutProjection) -> LayoutProjection {
    let terminals = target
        .terminals
        .iter()
        .filter(|(id, _)| live.terminals.contains_key(*id))
        .map(|(id, t)| (id.clone(), t.clone()))
        .collect();
    let groups = target
        .groups
        .iter()
        .filter_map(|(gid, g)| {
            let mut g = g.clone();
            g.members.retain(|m| live.terminals.contains_key(m));
            (!g.members.is_empty()).then(|| (gid.clone(), g))
        })
        .collect();
    LayoutProjection {
        terminals,
        groups,
        clips: target.clips.clone(),
        strips: target.strips.clone(),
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
        let closed: Vec<&str> = step
            .before
            .terminals
            .keys()
            .filter(|id| !step.after.terminals.contains_key(*id))
            .map(String::as_str)
            .collect();
        let mut said = step.said();
        if !closed.is_empty() {
            said.push_str(&format!(
                " (closed terminal(s) not restored: {})",
                closed.join(", ")
            ));
        }
        self.go_to(&step.before, "undo", &said);
        let layout = (*step.before).clone();
        self.redo.push(step);
        Ok(Some(Undone { layout, said }))
    }

    fn redo(&mut self) -> Result<Option<Undone>, String> {
        let Some(step) = self.redo.pop() else {
            return Ok(None);
        };
        let said = step.said();
        self.go_to(&step.after, "redo", &said);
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
