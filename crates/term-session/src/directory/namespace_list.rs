//! Pure sans-IO namespace terminal list and label ordering state machine.

use std::collections::BTreeMap;

use termd_client::TermInfo;

use super::types::{NsState, Ticket};

/// A `Relabel` (or accepted local `set_label`) received before the terminal was present in
/// `NsState::Live(terms)` (either because the namespace was still `Connecting` or because the
/// terminal's `Created` / `Snapshot` had not arrived yet).
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingRelabel {
    handle: Option<u32>,
    label: String,
    seq: u64,
}

/// A local `TerminalDirectory::set_label` RPC currently in flight on this connection.
#[derive(Clone, Debug, PartialEq, Eq)]
struct InFlightLabel {
    id: String,
    label: String,
    observed_on_feed: bool,
}

pub(super) enum Edit {
    Replace {
        list: Vec<TermInfo>,
        as_of: Option<u64>,
    },
    Upsert(TermInfo),
    Relabel {
        id: String,
        handle: u32,
        label: String,
    },
    Remove(String),
}

/// Pure sans-IO state machine for one watched namespace's terminal list and labels.
///
/// Mirrors the namespace's [`NsState`] (`Connecting` / `Live` / `Down`) and reconciles
/// follow-feed edits (`Replace`, `Upsert`, `Relabel`, `Remove`) with locally queued `set_label`
/// replies and connection/generation transitions without performing any I/O.
#[derive(Clone, Debug)]
pub(super) struct NamespaceList {
    state: NsState,
    /// Active live connection number (`0` while initially `Connecting`).
    conn: u64,
    /// Monotonic sequence bumped on every label update (`Relabel` or accepted `set_label`).
    seq: u64,
    /// For terminals currently in `NsState::Live(terms)`, the `seq` at which their label was
    /// last updated by a `Relabel` or accepted `set_label`.
    label_seq: BTreeMap<String, u64>,
    /// Labels received while `Connecting` or before the terminal appeared in `terms`.
    pending_relabels: BTreeMap<String, PendingRelabel>,
    /// Local `set_label` calls currently in flight on `conn`.
    in_flight_labels: BTreeMap<Ticket, InFlightLabel>,
    /// Highest `set_label` ticket already applied per terminal on `conn` (prevents an older
    /// job thread waking late from overwriting a newer ticket's completion).
    last_acked_ticket: BTreeMap<String, Ticket>,
}

impl Default for NamespaceList {
    fn default() -> Self {
        Self::new(NsState::Connecting)
    }
}

impl NamespaceList {
    pub(super) fn new(state: NsState) -> Self {
        Self {
            state,
            conn: 0,
            seq: 0,
            label_seq: BTreeMap::new(),
            pending_relabels: BTreeMap::new(),
            in_flight_labels: BTreeMap::new(),
            last_acked_ticket: BTreeMap::new(),
        }
    }

    pub(super) fn state(&self) -> &NsState {
        &self.state
    }

    pub(super) fn seq(&self) -> u64 {
        self.seq
    }

    fn clear_conn_state(&mut self) {
        self.seq = 0;
        self.label_seq.clear();
        self.pending_relabels.clear();
        self.in_flight_labels.clear();
        self.last_acked_ticket.clear();
    }

    fn mark_observed_on_feed(&mut self, id: &str, label: &str) {
        for entry in self.in_flight_labels.values_mut() {
            if entry.id == id && entry.label == label {
                entry.observed_on_feed = true;
            }
        }
    }

    fn take_pending_for(&mut self, id: &str, handle: u32) -> Option<PendingRelabel> {
        if let Some(p) = self.pending_relabels.remove(id) {
            return Some(p);
        }
        if handle != 0 {
            let key = self
                .pending_relabels
                .iter()
                .find(|(_, p)| p.handle == Some(handle))
                .map(|(k, _)| k.clone());
            if let Some(k) = key {
                return self.pending_relabels.remove(&k);
            }
        }
        None
    }

    pub(super) fn go_live(&mut self, conn: u64, terms: Vec<TermInfo>, as_of: u64) -> bool {
        if self.conn != 0 && self.conn != conn {
            self.clear_conn_state();
        }
        self.conn = conn;
        let mut next_terms = sorted(terms);
        let mut next_label_seq = BTreeMap::new();
        for t in &mut next_terms {
            self.mark_observed_on_feed(&t.id, &t.label);
            if let Some(p) = self.take_pending_for(&t.id, t.handle) {
                if p.seq > as_of {
                    t.label = p.label;
                    next_label_seq.insert(t.id.clone(), p.seq);
                }
            }
        }
        self.pending_relabels.retain(|_, p| p.seq > as_of);
        self.label_seq = next_label_seq;
        let next = NsState::Live(next_terms);
        if self.state == next {
            return false;
        }
        self.state = next;
        true
    }

    pub(super) fn go_down(&mut self, reason: String, is_not_running: bool) -> bool {
        self.clear_conn_state();
        if is_not_running && matches!(self.state, NsState::Down(_)) {
            return false;
        }
        let next = NsState::Down(reason);
        if self.state == next {
            return false;
        }
        self.state = next;
        true
    }

    fn apply_relabel(&mut self, id: String, handle: u32, label: String, from_feed: bool) -> bool {
        if matches!(self.state, NsState::Down(_)) {
            return false;
        }
        if from_feed {
            self.mark_observed_on_feed(&id, &label);
        }
        self.seq += 1;
        let seq = self.seq;
        match &mut self.state {
            NsState::Live(terms) => {
                let idx = if !id.is_empty() {
                    terms.iter().position(|t| t.id == id)
                } else {
                    None
                }
                .or_else(|| {
                    (handle != 0)
                        .then(|| terms.iter().position(|t| t.handle == handle))
                        .flatten()
                });
                if let Some(t) = idx.map(|i| &mut terms[i]) {
                    let tid = t.id.clone();
                    let changed = t.label != label;
                    t.label = label;
                    self.label_seq.insert(tid.clone(), seq);
                    self.pending_relabels.remove(&tid);
                    changed
                } else {
                    self.pending_relabels.insert(
                        id,
                        PendingRelabel {
                            handle: (handle != 0).then_some(handle),
                            label,
                            seq,
                        },
                    );
                    false
                }
            }
            NsState::Connecting => {
                self.pending_relabels.insert(
                    id,
                    PendingRelabel {
                        handle: (handle != 0).then_some(handle),
                        label,
                        seq,
                    },
                );
                false
            }
            NsState::Down(_) => false,
        }
    }

    pub(super) fn apply_edit(&mut self, edit: Edit) -> bool {
        match edit {
            Edit::Relabel { id, handle, label } => self.apply_relabel(id, handle, label, true),
            Edit::Remove(id) => {
                self.pending_relabels.remove(&id);
                self.label_seq.remove(&id);
                self.last_acked_ticket.remove(&id);
                self.in_flight_labels.retain(|_, f| f.id != id);
                let NsState::Live(terms) = &mut self.state else {
                    return false;
                };
                let before = terms.len();
                terms.retain(|t| t.id != id);
                terms.len() != before
            }
            Edit::Upsert(mut info) => {
                if !matches!(self.state, NsState::Live(_)) {
                    return false;
                }
                self.mark_observed_on_feed(&info.id, &info.label);
                let pending = self.take_pending_for(&info.id, info.handle);
                let NsState::Live(terms) = &self.state else {
                    return false;
                };
                if let Some(p) = pending {
                    info.label = p.label;
                    self.label_seq.insert(info.id.clone(), p.seq);
                } else if let Some(existing) = terms.iter().find(|t| t.id == info.id) {
                    if info.label.is_empty() && !existing.label.is_empty() {
                        info.label = existing.label.clone();
                    } else if !info.label.is_empty() && info.label != existing.label {
                        self.seq += 1;
                        self.label_seq.insert(info.id.clone(), self.seq);
                    }
                }
                let mut next_terms = terms.clone();
                next_terms.retain(|t| t.id != info.id);
                next_terms.push(info);
                let next = NsState::Live(sorted(next_terms));
                if self.state == next {
                    return false;
                }
                self.state = next;
                true
            }
            Edit::Replace { list, as_of } => {
                if !matches!(self.state, NsState::Live(_)) {
                    return false;
                }
                let effective_as_of = as_of.unwrap_or(self.seq);
                let mut next_terms = sorted(list);
                let mut next_label_seq = BTreeMap::new();
                for t in &mut next_terms {
                    self.mark_observed_on_feed(&t.id, &t.label);
                    if let Some(p) = self.take_pending_for(&t.id, t.handle) {
                        if p.seq > effective_as_of {
                            t.label = p.label;
                            next_label_seq.insert(t.id.clone(), p.seq);
                        }
                    } else if let Some(&prev_seq) = self.label_seq.get(&t.id) {
                        // `effective_as_of` is a client-local pre-RPC sequence watermark captured
                        // before `terminals_follow` runs (`refresh()`, `Lagged`, `ended()`).
                        // Narrow multi-writer bound: without a daemon-side monotonic label
                        // generation, a pre-RPC `as_of` cannot distinguish a snapshot taken
                        // before vs after our own `set_label` ack if a second client also
                        // relabels the same terminal during that refresh window (our newer local
                        // `prev_seq` wins until a subsequent event or refresh).
                        if prev_seq > effective_as_of {
                            if let NsState::Live(old_terms) = &self.state {
                                if let Some(old) = old_terms.iter().find(|o| o.id == t.id) {
                                    t.label = old.label.clone();
                                    next_label_seq.insert(t.id.clone(), prev_seq);
                                }
                            }
                        }
                    }
                }
                self.pending_relabels.retain(|_, p| p.seq > effective_as_of);
                self.label_seq = next_label_seq;
                self.last_acked_ticket.retain(|id, _| {
                    next_terms.iter().any(|t| &t.id == id) || self.pending_relabels.contains_key(id)
                });
                let next = NsState::Live(next_terms);
                if self.state == next {
                    return false;
                }
                self.state = next;
                true
            }
        }
    }

    pub(super) fn queue_local_label(&mut self, ticket: Ticket, id: &str, label: &str) {
        let NsState::Live(terms) = &self.state else {
            return;
        };
        let has_other_in_flight = self.in_flight_labels.values().any(|f| f.id == id);
        let observed_on_feed =
            !has_other_in_flight && terms.iter().any(|t| t.id == id && t.label == label);
        self.in_flight_labels.insert(
            ticket,
            InFlightLabel {
                id: id.to_owned(),
                label: label.to_owned(),
                observed_on_feed,
            },
        );
    }

    pub(super) fn complete_local_label(
        &mut self,
        ticket: Ticket,
        result: Result<(String, String), ()>,
    ) -> bool {
        let entry = self.in_flight_labels.remove(&ticket);
        let Ok((id, label)) = result else {
            return false;
        };
        if matches!(self.state, NsState::Down(_)) {
            return false;
        }
        if let Some(entry) = entry {
            if entry.observed_on_feed {
                return false;
            }
        }
        if self
            .last_acked_ticket
            .get(&id)
            .is_some_and(|&prev| ticket < prev)
        {
            return false;
        }
        self.last_acked_ticket.insert(id.clone(), ticket);
        self.apply_relabel(id, 0, label, false)
    }

    #[cfg(test)]
    pub(super) fn pending_relabels_len(&self) -> usize {
        self.pending_relabels.len()
    }

    #[cfg(test)]
    pub(super) fn label_seq_len(&self) -> usize {
        self.label_seq.len()
    }

    #[cfg(test)]
    pub(super) fn in_flight_labels_len(&self) -> usize {
        self.in_flight_labels.len()
    }
}

fn sorted(mut terms: Vec<TermInfo>) -> Vec<TermInfo> {
    terms.sort_by(|a, b| a.id.cmp(&b.id));
    terms
}
