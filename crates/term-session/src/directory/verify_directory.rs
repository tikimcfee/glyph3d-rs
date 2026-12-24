//! Verification suite for `TerminalDirectory`'s namespace list and label ordering:
//! - Pure sans-IO `NamespaceList` PBT and targeted promise tests against an independent reference
//!   daemon model.
//! - Threaded `TerminalDirectory` tests over an in-process mock `g3d-termd` Unix socket covering
//!   `set_label` queueing/completion, `go_live` pre-connect watermarking, `refresh()` handoff
//!   fencing, and `Lagged` refollow fencing.
//!
//! Together these guard `TerminalDirectory` label ordering against the `t566` slow-boot/refresh
//! races (zero wall-clock sleeps, zero `unsafe`).

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, VecDeque};

use glyph_verify::pbt::{replay_simulate, simulate, TrialOptions};
use glyph_verify::reach::{ReachKind, ReachTracker};
use glyph_verify::{Proof, Tape, Witness};

use super::{
    Edit, HubOptions, NamespaceList, NsState, Place, Shared, Snapshot, State, Target, TermInfo,
    TerminalDirectory, Ticket,
};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Condvar, Mutex};

const TERM_IDS: &[&str] = &["t1", "t2", "t3"];
const LABELS: &[&str] = &["", "alpha", "beta", "gamma"];

fn make_term_info(id: &str, handle: u32, label: &str) -> TermInfo {
    serde_json::from_value(serde_json::json!({
        "id": id,
        "handle": handle,
        "pid": 100 + handle,
        "argv": ["sh"],
        "cwd": "/",
        "cols": 80,
        "rows": 24,
        "title": id,
        "label": label,
        "alt": false,
        "seq": 0,
        "created_at": 0,
        "subscribers": { "own": 0, "attach": 0, "watch": 0 }
    }))
    .expect("valid TermInfo json")
}

type LocalLabelReply = (Ticket, Result<(String, String), ()>);

/// Independent reference daemon and in-flight reorderable network/thread queues for one
/// watched namespace.
///
/// Models real `g3d-termd` + `TerminalDirectory` concurrency:
/// - `Created` (`Edit::Upsert`) and `Labeled` (`Edit::Relabel`) can arrive in either order, or
///   while the namespace is still `Connecting`.
/// - `refresh()` / `refollow()` captures a snapshot (`Edit::Replace { list, as_of }`) at the
///   moment the RPC starts and may deliver it after newer `Relabel` / `SetLabel` events.
/// - Local `set_label` jobs execute off-thread and can succeed (with a follow-feed `Labeled`
///   event when the terminal is already announced, or without one when the terminal is still
///   starting / unchanged — matching `g3d-termd/src/feed.rs`) or fail (`Err`), and multiple job
///   completions can wake in arbitrary order.
/// - Disconnect (`GoDown`) and daemon swap (`GoLive` with a higher `conn`) start a brand-new
///   daemon instance whose terminals must never inherit stale labels from the dead connection.
struct RefHarness {
    sut: NamespaceList,
    conn: u64,
    next_handle: u32,
    next_ticket: u64,
    daemon_live: bool,
    /// Authoritative daemon terminal table for the current connection.
    daemon_terms: BTreeMap<String, TermInfo>,
    /// Queued `Created` snapshots captured at creation time (may carry pre-rename labels).
    pending_upserts: VecDeque<TermInfo>,
    /// FIFO follow-feed `Labeled` events per connection (may overtake `Created` or `GoLive`).
    pending_relabels: VecDeque<(String, u32, String)>,
    /// Queued `Closed` events.
    pending_removes: VecDeque<String>,
    /// In-flight `refresh` / `refollow` snapshots paired with the `as_of` seq at RPC start.
    pending_replaces: VecDeque<(Vec<TermInfo>, Option<u64>)>,
    /// In-flight local `set_label` RPC replies `(ticket, outcome)`.
    pending_local_replies: Vec<LocalLabelReply>,
    /// Whether `GoLive` has been delivered for the current connection yet.
    delivered_go_live: bool,
    /// `as_of` captured before `connect()` began for the current `Connecting` attempt.
    connect_as_of: u64,
    /// Terminal IDs whose label changed after connect began (so the initial `GoLive` snapshot
    /// captured at connect start can legitimately carry the pre-relabel `""` label).
    stale_on_initial_go_live: Vec<String>,
    /// Diagnostic trace of actions for witness debugging.
    trace: Vec<String>,
}

impl RefHarness {
    fn new() -> Self {
        Self {
            sut: NamespaceList::new(NsState::Connecting),
            conn: 1,
            next_handle: 1,
            next_ticket: 0,
            daemon_live: true,
            daemon_terms: BTreeMap::new(),
            pending_upserts: VecDeque::new(),
            pending_relabels: VecDeque::new(),
            pending_removes: VecDeque::new(),
            pending_replaces: VecDeque::new(),
            pending_local_replies: Vec::new(),
            delivered_go_live: false,
            connect_as_of: 0,
            stale_on_initial_go_live: Vec::new(),
            trace: Vec::new(),
        }
    }

    fn alloc_handle(&mut self) -> u32 {
        let h = self.next_handle;
        self.next_handle += 1;
        h
    }

    fn alloc_ticket(&mut self) -> Ticket {
        self.next_ticket += 1;
        Ticket(self.next_ticket)
    }

    fn is_listed_in_sut(&self, id: &str) -> bool {
        matches!(self.sut.state(), NsState::Live(terms) if terms.iter().any(|t| t.id == id))
    }

    fn check_step_invariants(&self) -> Result<(), String> {
        match self.sut.state() {
            NsState::Live(terms) => {
                for w in terms.windows(2) {
                    if w[0].id >= w[1].id {
                        return Err(format!(
                            "terms not strictly sorted/unique: {:?} >= {:?}\ntrace: {:?}",
                            w[0].id, w[1].id, self.trace
                        ));
                    }
                }
                if self.sut.label_seq_len() > terms.len() {
                    return Err(format!(
                        "label_seq leaked removed terminals: {} > {}\ntrace: {:?}",
                        self.sut.label_seq_len(),
                        terms.len(),
                        self.trace
                    ));
                }
            }
            NsState::Down(_) => {
                if self.sut.pending_relabels_len() != 0
                    || self.sut.label_seq_len() != 0
                    || self.sut.in_flight_labels_len() != 0
                {
                    return Err(format!(
                        "Down state retained stale metadata (pending={}, label_seq={}, in_flight={})\ntrace: {:?}",
                        self.sut.pending_relabels_len(),
                        self.sut.label_seq_len(),
                        self.sut.in_flight_labels_len(),
                        self.trace
                    ));
                }
            }
            NsState::Connecting => {}
        }
        Ok(())
    }

    /// Drains all in-flight events for the current live connection, checks exact label equality
    /// against `daemon_terms`, and verifies a fresh authoritative refresh leaves zero leaked
    /// `pending_relabels`.
    fn drain_and_verify(&mut self, reach: &mut ReachTracker) -> Result<(), String> {
        if !self.daemon_live {
            return self.check_step_invariants();
        }
        if !self.delivered_go_live {
            let init_list: Vec<TermInfo> = self
                .daemon_terms
                .values()
                .map(|t| {
                    let mut c = t.clone();
                    if self.pending_relabels.iter().any(|(id, _, _)| id == &c.id)
                        || self.stale_on_initial_go_live.iter().any(|id| id == &c.id)
                    {
                        c.label.clear();
                    }
                    c
                })
                .collect();
            self.pending_upserts
                .retain(|u| !init_list.iter().any(|t| t.id == u.id));
            self.trace.push(format!(
                "drain:go_live(conn={}, as_of={})",
                self.conn, self.connect_as_of
            ));
            self.sut.go_live(self.conn, init_list, self.connect_as_of);
            self.delivered_go_live = true;
            self.check_step_invariants()?;
        }
        while let Some((list, as_of)) = self.pending_replaces.pop_front() {
            if as_of.is_some_and(|s| s < self.sut.seq()) {
                reach.reachable("stale_replace_delivered");
            }
            self.trace.push(format!("drain:replace(as_of={as_of:?})"));
            self.sut.apply_edit(Edit::Replace { list, as_of });
            self.check_step_invariants()?;
        }
        while let Some(info) = self.pending_upserts.pop_front() {
            self.trace
                .push(format!("drain:upsert({}:{})", info.id, info.label));
            self.sut.apply_edit(Edit::Upsert(info));
            self.check_step_invariants()?;
        }
        while let Some((id, handle, label)) = self.pending_relabels.pop_front() {
            self.trace
                .push(format!("drain:relabel({id}#{handle}={label:?})"));
            self.sut.apply_edit(Edit::Relabel { id, handle, label });
            self.check_step_invariants()?;
        }
        let replies = std::mem::take(&mut self.pending_local_replies);
        for (ticket, res) in replies {
            self.trace
                .push(format!("drain:local_reply({ticket:?}, {res:?})"));
            self.sut.complete_local_label(ticket, res);
            self.check_step_invariants()?;
        }
        while let Some(id) = self.pending_removes.pop_front() {
            self.trace.push(format!("drain:remove({id})"));
            self.sut.apply_edit(Edit::Remove(id));
            self.check_step_invariants()?;
        }

        // Verify exact match with daemon ground truth BEFORE any fresh refresh.
        let NsState::Live(terms) = self.sut.state() else {
            return Err(format!(
                "expected Live after drain, got {:?}\ntrace: {:?}",
                self.sut.state(),
                self.trace
            ));
        };
        let sut_map: BTreeMap<&str, &str> = terms
            .iter()
            .map(|t| (t.id.as_str(), t.label.as_str()))
            .collect();
        let ref_map: BTreeMap<&str, &str> = self
            .daemon_terms
            .iter()
            .map(|(id, t)| (id.as_str(), t.label.as_str()))
            .collect();
        if sut_map != ref_map {
            return Err(format!(
                "t566 label/list mismatch!\n  sut: {sut_map:?}\n  ref: {ref_map:?}\n  trace: {:?}",
                self.trace
            ));
        }

        // A fresh authoritative refresh after quiescence must keep exact equality and reclaim any
        // leftover pending entries.
        let as_of = self.sut.seq();
        let fresh: Vec<TermInfo> = self.daemon_terms.values().cloned().collect();
        self.sut.apply_edit(Edit::Replace {
            list: fresh,
            as_of: Some(as_of),
        });
        if self.sut.pending_relabels_len() != 0 {
            return Err(format!(
                "pending_relabels leaked after authoritative refresh: {}\ntrace: {:?}",
                self.sut.pending_relabels_len(),
                self.trace
            ));
        }
        self.check_step_invariants()
    }
}

fn run_tape_scenario(tape: &mut Tape, reach: &mut ReachTracker) {
    let mut h = RefHarness::new();
    let steps = tape.uint_span(1, 24) as usize;

    for _ in 0..steps {
        if !h.daemon_live {
            // Reconnect to a brand-new daemon instance (`conn + 1`).
            h.conn += 1;
            h.daemon_live = true;
            let handle = h.alloc_handle();
            let fresh = make_term_info("t1", handle, "");
            h.daemon_terms.insert("t1".to_owned(), fresh.clone());
            h.connect_as_of = h.sut.seq();
            h.stale_on_initial_go_live.clear();
            h.trace
                .push(format!("reconnect_fresh_daemon(conn={})", h.conn));
            h.sut.go_live(h.conn, vec![fresh], h.connect_as_of);
            h.delivered_go_live = true;
            reach.reachable("reconnect_fresh_daemon");
        } else if !h.delivered_go_live {
            // Connecting phase: create, relabel-while-connecting, remove, go_live, or disconnect.
            let op = tape.uint_span(0, 4);
            match op {
                0 => {
                    let id = TERM_IDS[tape.uint_span(0, (TERM_IDS.len() - 1) as u64) as usize];
                    if !h.daemon_terms.contains_key(id)
                        && !h.pending_removes.iter().any(|r| r == id)
                    {
                        let handle = h.alloc_handle();
                        let info = make_term_info(id, handle, "");
                        h.daemon_terms.insert(id.to_owned(), info.clone());
                        h.trace.push(format!("queue_upsert({id}#{handle})"));
                        h.pending_upserts.push_back(info);
                    }
                }
                1 => {
                    let id = TERM_IDS[tape.uint_span(0, (TERM_IDS.len() - 1) as u64) as usize];
                    let lbl = LABELS[tape.uint_span(0, (LABELS.len() - 1) as u64) as usize];
                    if let Some(t) = h.daemon_terms.get_mut(id) {
                        let handle = t.handle;
                        t.label = lbl.to_owned();
                        let has_earlier = h.pending_relabels.iter().any(|(rid, _, _)| rid == id);
                        if !has_earlier && tape.pick(2) != 0 {
                            reach.reachable("relabel_while_connecting");
                            if lbl.is_empty() {
                                reach.reachable("relabel_clear_empty");
                            }
                            h.stale_on_initial_go_live.push(id.to_owned());
                            h.trace.push(format!("relabel_now({id}#{handle}={lbl:?})"));
                            h.sut.apply_edit(Edit::Relabel {
                                id: id.to_owned(),
                                handle,
                                label: lbl.to_owned(),
                            });
                        } else {
                            h.trace
                                .push(format!("queue_relabel({id}#{handle}={lbl:?})"));
                            h.pending_relabels
                                .push_back((id.to_owned(), handle, lbl.to_owned()));
                        }
                    }
                }
                2 => {
                    let include_unupserted = tape.pick(2) != 0;
                    let list: Vec<TermInfo> = h
                        .daemon_terms
                        .values()
                        .filter(|t| {
                            include_unupserted || !h.pending_upserts.iter().any(|u| u.id == t.id)
                        })
                        .map(|t| {
                            let mut c = t.clone();
                            if (h.pending_relabels.iter().any(|(id, _, _)| id == &c.id)
                                || h.stale_on_initial_go_live.iter().any(|id| id == &c.id))
                                && tape.pick(2) != 0
                            {
                                c.label.clear();
                            }
                            c
                        })
                        .collect();
                    if include_unupserted {
                        h.pending_upserts
                            .retain(|u| !list.iter().any(|t| t.id == u.id));
                    }
                    h.trace.push(format!(
                        "go_live(conn={}, n={}, as_of={})",
                        h.conn,
                        list.len(),
                        h.connect_as_of
                    ));
                    h.sut.go_live(h.conn, list, h.connect_as_of);
                    h.delivered_go_live = true;
                    reach.reachable("go_live");
                }
                3 => {
                    let id = TERM_IDS[tape.uint_span(0, (TERM_IDS.len() - 1) as u64) as usize];
                    if h.daemon_terms.remove(id).is_some() {
                        reach.reachable("terminal_closed_before_appearing");
                        h.pending_upserts.retain(|u| u.id != id);
                        h.pending_relabels.retain(|(rid, _, _)| rid != id);
                        h.trace.push(format!("remove_connecting({id})"));
                        h.sut.apply_edit(Edit::Remove(id.to_owned()));
                    }
                }
                _ => {
                    let is_not_running = tape.pick(2) != 0;
                    h.trace
                        .push(format!("go_down(not_running={is_not_running})"));
                    h.sut.go_down("daemon lost".to_owned(), is_not_running);
                    h.daemon_live = false;
                    h.daemon_terms.clear();
                    h.pending_upserts.clear();
                    h.pending_relabels.clear();
                    h.pending_removes.clear();
                    h.stale_on_initial_go_live.clear();
                    reach.reachable("disconnect");
                }
            }
        } else {
            // Live phase: all concurrent edit, refresh, local set_label, remove, lag, and disconnect ops.
            let op = tape.uint_span(0, 11);
            match op {
                // 0: Daemon creates a terminal (may defer `Upsert` so `Relabel` arrives first!).
                0 => {
                    let id = TERM_IDS[tape.uint_span(0, (TERM_IDS.len() - 1) as u64) as usize];
                    if !h.daemon_terms.contains_key(id)
                        && !h.pending_removes.iter().any(|r| r == id)
                    {
                        let handle = h.alloc_handle();
                        let info = make_term_info(id, handle, "");
                        h.daemon_terms.insert(id.to_owned(), info.clone());
                        let deliver_now = h.pending_replaces.is_empty() && tape.pick(2) != 0;
                        if deliver_now {
                            h.trace.push(format!("upsert_now({id}#{handle})"));
                            h.sut.apply_edit(Edit::Upsert(info));
                        } else {
                            h.trace.push(format!("queue_upsert({id}#{handle})"));
                            h.pending_upserts.push_back(info);
                        }
                    }
                }
                // 1: Daemon labels a terminal (may overtake `Upsert` or an in-flight `refresh()`!).
                1 => {
                    let id = TERM_IDS[tape.uint_span(0, (TERM_IDS.len() - 1) as u64) as usize];
                    let lbl = LABELS[tape.uint_span(0, (LABELS.len() - 1) as u64) as usize];
                    if let Some(t) = h.daemon_terms.get_mut(id) {
                        let handle = t.handle;
                        t.label = lbl.to_owned();
                        let has_earlier = h.pending_relabels.iter().any(|(rid, _, _)| rid == id);
                        if !has_earlier && tape.pick(2) != 0 {
                            if !h.is_listed_in_sut(id) {
                                reach.reachable("relabel_before_listed");
                            }
                            if lbl.is_empty() {
                                reach.reachable("relabel_clear_empty");
                            }
                            h.trace.push(format!("relabel_now({id}#{handle}={lbl:?})"));
                            h.sut.apply_edit(Edit::Relabel {
                                id: id.to_owned(),
                                handle,
                                label: lbl.to_owned(),
                            });
                        } else {
                            h.trace
                                .push(format!("queue_relabel({id}#{handle}={lbl:?})"));
                            h.pending_relabels
                                .push_back((id.to_owned(), handle, lbl.to_owned()));
                        }
                    }
                }
                // 2: Deliver next queued `Upsert` (`Created` with creation-time empty label).
                2 if h.pending_replaces.is_empty() => {
                    if let Some(info) = h.pending_upserts.pop_front() {
                        h.trace.push(format!(
                            "deliver_upsert({}#{}, lbl={:?})",
                            info.id, info.handle, info.label
                        ));
                        h.sut.apply_edit(Edit::Upsert(info));
                    }
                }
                // 3: Deliver next queued `Relabel` (`Labeled`).
                3 => {
                    if let Some((id, handle, label)) = h.pending_relabels.pop_front() {
                        if !h.is_listed_in_sut(&id) {
                            reach.reachable("relabel_before_listed");
                        }
                        if label.is_empty() {
                            reach.reachable("relabel_clear_empty");
                        }
                        h.trace
                            .push(format!("deliver_relabel({id}#{handle}={label:?})"));
                        h.sut.apply_edit(Edit::Relabel { id, handle, label });
                    }
                }
                // 4: Start a `refresh()` snapshot RPC (captures pre-rename snapshot + `as_of`).
                4 => {
                    let as_of = h.sut.seq();
                    let snap: Vec<TermInfo> = h.daemon_terms.values().cloned().collect();
                    h.trace
                        .push(format!("start_refresh(n={}, as_of={as_of})", snap.len()));
                    h.pending_replaces.push_back((snap, Some(as_of)));
                }
                // 5: Deliver a queued `refresh()` snapshot (may be stale relative to newer labels!).
                5 => {
                    if let Some((list, as_of)) = h.pending_replaces.pop_front() {
                        if as_of.is_some_and(|s| s < h.sut.seq()) {
                            reach.reachable("stale_replace_delivered");
                        }
                        h.trace.push(format!(
                            "deliver_replace(n={}, as_of={as_of:?})",
                            list.len()
                        ));
                        h.sut.apply_edit(Edit::Replace { list, as_of });
                    }
                }
                // 6: Queue a local `set_label` RPC (succeeds or fails; matches `feed.rs` rules).
                6 => {
                    let id = TERM_IDS[tape.uint_span(0, (TERM_IDS.len() - 1) as u64) as usize];
                    let lbl = LABELS[tape.uint_span(0, (LABELS.len() - 1) as u64) as usize];
                    let will_succeed = h.daemon_terms.contains_key(id) && tape.pick(2) != 0;
                    let ticket = h.alloc_ticket();
                    h.sut.queue_local_label(ticket, id, lbl);
                    if will_succeed {
                        let unlisted =
                            !h.is_listed_in_sut(id) || h.pending_upserts.iter().any(|u| u.id == id);
                        let t = h.daemon_terms.get_mut(id).expect("checked");
                        let handle = t.handle;
                        let changed = t.label != lbl;
                        t.label = lbl.to_owned();
                        // Real `g3d-termd` (`feed.rs`) omits `Labeled` if the terminal is not yet
                        // announced in `g.live` or if the label did not change; otherwise pushes it.
                        let emit_feed = changed && !unlisted;
                        if emit_feed {
                            h.pending_relabels
                                .push_back((id.to_owned(), handle, lbl.to_owned()));
                        } else if changed {
                            reach.reachable("local_set_label_without_feed_event");
                        }
                        h.pending_local_replies
                            .push((ticket, Ok((id.to_owned(), lbl.to_owned()))));
                        h.trace.push(format!(
                            "queue_local_set_label({ticket:?}, {id}={lbl:?}, feed={emit_feed})"
                        ));
                    } else {
                        h.pending_local_replies.push((ticket, Err(())));
                        reach.reachable("local_set_label_failed");
                        h.trace.push(format!(
                            "queue_local_set_label_fail({ticket:?}, {id}={lbl:?})"
                        ));
                    }
                }
                // 7: Deliver any pending local `set_label` reply (arbitrary thread wakeup order).
                7 => {
                    if !h.pending_local_replies.is_empty() {
                        let idx =
                            tape.uint_span(0, (h.pending_local_replies.len() - 1) as u64) as usize;
                        let (ticket, res) = h.pending_local_replies.remove(idx);
                        h.trace
                            .push(format!("complete_local_label({ticket:?}, {res:?})"));
                        h.sut.complete_local_label(ticket, res);
                    }
                }
                // 8: Daemon closes a terminal (including closing before its `Created` arrives!).
                8 => {
                    let id = TERM_IDS[tape.uint_span(0, (TERM_IDS.len() - 1) as u64) as usize];
                    if h.daemon_terms.remove(id).is_some() {
                        if !h.is_listed_in_sut(id) {
                            reach.reachable("terminal_closed_before_appearing");
                        }
                        h.pending_upserts.retain(|u| u.id != id);
                        h.pending_relabels.retain(|(rid, _, _)| rid != id);
                        h.pending_local_replies
                            .retain(|(_, res)| !matches!(res, Ok((rid, _)) if rid == id));
                        if h.pending_replaces.is_empty() && tape.pick(2) != 0 {
                            h.trace.push(format!("remove_now({id})"));
                            h.sut.apply_edit(Edit::Remove(id.to_owned()));
                        } else {
                            h.trace.push(format!("queue_remove({id})"));
                            h.pending_removes.push_back(id.to_owned());
                        }
                    }
                }
                // 9: Deliver queued `Remove` (`Closed`).
                9 if h.pending_replaces.is_empty() => {
                    if let Some(id) = h.pending_removes.pop_front() {
                        h.trace.push(format!("deliver_remove({id})"));
                        h.sut.apply_edit(Edit::Remove(id));
                    }
                }
                // 10: External client changes/clears a label while lagged -> fresh authoritative Replace.
                10 if h.pending_local_replies.is_empty() => {
                    let id = TERM_IDS[tape.uint_span(0, (TERM_IDS.len() - 1) as u64) as usize];
                    let lbl = LABELS[tape.uint_span(0, (LABELS.len() - 1) as u64) as usize];
                    if let Some(t) = h.daemon_terms.get_mut(id) {
                        h.pending_upserts.clear();
                        h.pending_relabels.clear();
                        h.pending_removes.clear();
                        h.pending_replaces.clear();
                        let as_of = h.sut.seq();
                        t.label = lbl.to_owned();
                        let fresh: Vec<TermInfo> = h.daemon_terms.values().cloned().collect();
                        h.trace.push(format!(
                            "lagged_external_relabel_then_fresh_replace({id}={lbl:?}, as_of={as_of})"
                        ));
                        h.sut.apply_edit(Edit::Replace {
                            list: fresh,
                            as_of: Some(as_of),
                        });
                        if lbl.is_empty() {
                            reach.reachable("external_clear_via_fresh_replace");
                        }
                    }
                }
                // 11: Disconnect (`GoDown`) or direct daemon swap (`conn + 1`).
                11 => {
                    if tape.pick(2) != 0 {
                        let is_not_running = tape.pick(2) != 0;
                        h.trace
                            .push(format!("go_down(not_running={is_not_running})"));
                        h.sut.go_down("daemon lost".to_owned(), is_not_running);
                        h.daemon_live = false;
                        h.delivered_go_live = false;
                        h.daemon_terms.clear();
                        h.pending_upserts.clear();
                        h.pending_relabels.clear();
                        h.pending_removes.clear();
                        h.pending_replaces.clear();
                        h.pending_local_replies.clear();
                        h.stale_on_initial_go_live.clear();
                        reach.reachable("disconnect");
                    } else {
                        // Direct daemon swap without an intermediate GoDown (`conn + 1`).
                        h.conn += 1;
                        h.daemon_terms.clear();
                        h.pending_upserts.clear();
                        h.pending_relabels.clear();
                        h.pending_removes.clear();
                        h.pending_replaces.clear();
                        h.pending_local_replies.clear();
                        h.stale_on_initial_go_live.clear();
                        let handle = h.alloc_handle();
                        let fresh = make_term_info("t1", handle, "");
                        h.daemon_terms.insert("t1".to_owned(), fresh.clone());
                        h.trace.push(format!("direct_daemon_swap(conn={})", h.conn));
                        h.sut.go_live(h.conn, vec![fresh], 0);
                        reach.reachable("direct_daemon_swap");
                    }
                }
                _ => {}
            }
        }

        if let Err(err) = h.check_step_invariants() {
            tape.show("trace", format!("{:?}", h.trace));
            tape.show("error", &err);
            reach.always("step_invariants", false);
            return;
        }
        reach.always("step_invariants", true);
    }

    match h.drain_and_verify(reach) {
        Ok(()) => {
            reach.always("labels_match_reference", true);
        }
        Err(err) => {
            tape.show("trace", format!("{:?}", h.trace));
            tape.show("error", &err);
            reach.always("labels_match_reference", false);
        }
    }
}

fn reach_template() -> ReachTracker {
    let mut rt = ReachTracker::new();
    for name in [
        "relabel_while_connecting",
        "relabel_before_listed",
        "relabel_clear_empty",
        "go_live",
        "stale_replace_delivered",
        "local_set_label_without_feed_event",
        "local_set_label_failed",
        "terminal_closed_before_appearing",
        "external_clear_via_fresh_replace",
        "disconnect",
        "reconnect_fresh_daemon",
        "direct_daemon_swap",
    ] {
        rt.expect(ReachKind::Reachable, name);
    }
    rt
}

/// Promise: a label set on a terminal shows once that terminal appears, whatever order
/// `Connecting`/`Live`/`Down`, `Upsert`, `Relabel`, `Replace`, and local `set_label` completions
/// arrive in — without stale snapshots clobbering newer labels or dead connections leaking into
/// fresh daemon instances.
///
/// Method: ShortLex-shrinking `glyph_verify::Tape` PBT + `ReachTracker` driving real production
/// `NamespaceList` against an independent reference daemon model over 600 trials.
#[test]
fn a_label_set_on_a_terminal_shows_once_it_appears_in_any_event_order() {
    let template = reach_template();
    let outcome = simulate(
        &TrialOptions {
            name: "directory_label_order".to_owned(),
            seed: 0x5660_2026_u64,
            trials: 1500,
            shrink_replays: 512,
            ..TrialOptions::default()
        },
        &template,
        run_tape_scenario,
    );
    if let Proof::Violated {
        detail,
        witness: Witness::Tape(tw),
        ..
    } = &outcome.verdict
    {
        panic!(
            "violation: {detail}\n  token: {}\n  notes: {:#?}",
            tw.token, tw.notes
        );
    }
    outcome.verdict.assert_ok();
}

/// Promise: a `Relabel` arriving before the terminal's `Upsert` or while the namespace is still
/// `Connecting` is retained and applied once the terminal appears (guarding `TerminalDirectory`
/// label ordering against slow-boot `t566` races).
///
/// Method: deterministic checks on production `NamespaceList` plus strict `bt1_` replay of the
/// minimal 3-step `Connecting` -> `Relabel` -> stale `go_live` witness.
#[test]
fn relabel_before_upsert_or_while_connecting_preserves_label() {
    // 1. Relabel arrives BEFORE terminal is listed (`Upsert` arrives later with empty label).
    let mut ns = NamespaceList::new(NsState::Connecting);
    ns.go_live(1, vec![], 0);
    ns.apply_edit(Edit::Relabel {
        id: "t1".into(),
        handle: 7,
        label: "builder".into(),
    });
    assert_eq!(ns.pending_relabels_len(), 1);
    ns.apply_edit(Edit::Upsert(make_term_info("t1", 7, "")));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t1", 7, "builder")])
    );
    assert_eq!(ns.pending_relabels_len(), 0);

    // 2. Relabel arrives while namespace is still `Connecting`, then `go_live` brings stale `""`.
    let mut ns = NamespaceList::new(NsState::Connecting);
    ns.apply_edit(Edit::Relabel {
        id: "t1".into(),
        handle: 1,
        label: "alpha".into(),
    });
    ns.go_live(1, vec![make_term_info("t1", 1, "")], 0);
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t1", 1, "alpha")])
    );

    // 3. Strict `bt1_` replay of the minimal 3-step race witness:
    //    create t1 -> relabel while Connecting -> go_live carrying stale `""` -> label survives.
    let mut probe_reach = ReachTracker::new();
    let tok = glyph_verify::encode_token("t566_minimal", &[2, 0, 1, 2]);
    let verified = replay_simulate(&tok, &ReachTracker::new(), |t, r| {
        let mut h = RefHarness::new();
        let steps = t.uint_span(1, 4) as usize;
        for _ in 0..steps {
            let op = t.uint_span(0, 2);
            match op {
                0 => {
                    let info = make_term_info("t1", 1, "");
                    h.daemon_terms.entry("t1".into()).or_insert(info);
                }
                1 => {
                    if let Some(term) = h.daemon_terms.get_mut("t1") {
                        term.label = "alpha".into();
                        h.stale_on_initial_go_live.push("t1".into());
                        h.sut.apply_edit(Edit::Relabel {
                            id: "t1".into(),
                            handle: 1,
                            label: "alpha".into(),
                        });
                    }
                }
                _ => {
                    if !h.delivered_go_live {
                        h.sut.go_live(1, vec![make_term_info("t1", 1, "")], 0);
                        h.delivered_go_live = true;
                    }
                }
            }
        }
        let ok = h.drain_and_verify(&mut probe_reach).is_ok();
        r.always("t566_replay_ok", ok);
    });
    verified.verdict.assert_ok();
}

/// Promise: a stale `Replace` snapshot (`as_of < seq`) never clobbers a newer rename or clear,
/// while a genuinely fresh `Replace` (`as_of >= seq`) applies an external clear.
///
/// Method: deterministic `Edit::Replace` watermark checks on production `NamespaceList`.
#[test]
fn stale_refresh_replace_never_clobbers_newer_label_while_fresh_replace_applies() {
    let mut ns = NamespaceList::new(NsState::Connecting);
    ns.go_live(1, vec![make_term_info("t1", 1, "")], 0);
    let stale_as_of = ns.seq();
    ns.apply_edit(Edit::Relabel {
        id: "t1".into(),
        handle: 1,
        label: "A".into(),
    });
    ns.apply_edit(Edit::Relabel {
        id: "t1".into(),
        handle: 1,
        label: "B".into(),
    });
    // Stale refresh from before the renames arrives late with `""`: "B" survives.
    ns.apply_edit(Edit::Replace {
        list: vec![make_term_info("t1", 1, "")],
        as_of: Some(stale_as_of),
    });
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t1", 1, "B")])
    );

    // Clear back to `""` and deliver a stale snapshot still carrying `"B"`: clear survives.
    let pre_clear_as_of = ns.seq();
    ns.apply_edit(Edit::Relabel {
        id: "t1".into(),
        handle: 1,
        label: String::new(),
    });
    ns.apply_edit(Edit::Replace {
        list: vec![make_term_info("t1", 1, "B")],
        as_of: Some(pre_clear_as_of),
    });
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t1", 1, "")])
    );

    // Rename again, then deliver a genuinely newer `Replace` (`as_of == ns.seq()`) carrying `""`:
    // external clear MUST take effect.
    ns.apply_edit(Edit::Relabel {
        id: "t1".into(),
        handle: 1,
        label: "C".into(),
    });
    let fresh_as_of = ns.seq();
    ns.apply_edit(Edit::Replace {
        list: vec![make_term_info("t1", 1, "")],
        as_of: Some(fresh_as_of),
    });
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t1", 1, "")])
    );
}

/// Promise: a feed `Upsert` carrying a fresh non-empty label after a completed relabel updates to
/// the newer feed label, while an empty `Upsert` preserves an existing non-empty label and an
/// `Upsert` during a pending or in-flight local relabel preserves the pending/local label.
///
/// Method: direct both-direction checks on production `NamespaceList::apply_edit(Edit::Upsert)`.
#[test]
fn upsert_updates_fresh_non_empty_label_while_preserving_existing_and_pending() {
    // 1. Fresh non-empty `Upsert` AFTER a completed `Relabel` updates to the newer feed label.
    let mut ns = NamespaceList::new(NsState::Connecting);
    ns.go_live(1, vec![make_term_info("t1", 1, "")], 0);
    ns.apply_edit(Edit::Relabel {
        id: "t1".into(),
        handle: 1,
        label: "alpha".into(),
    });
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t1", 1, "alpha")])
    );
    assert!(ns.apply_edit(Edit::Upsert(make_term_info("t1", 1, "beta"))));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t1", 1, "beta")])
    );

    // 2. Fresh non-empty `Upsert` AFTER a completed local `set_label` also updates cleanly.
    ns.queue_local_label(Ticket(1), "t1", "local-done");
    ns.complete_local_label(Ticket(1), Ok(("t1".into(), "local-done".into())));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t1", 1, "local-done")])
    );
    assert!(ns.apply_edit(Edit::Upsert(make_term_info("t1", 1, "newer-feed"))));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t1", 1, "newer-feed")])
    );

    // 3. Empty `Upsert` preserves an existing non-empty label (both after `Relabel` and after
    //    `Replace` already listed the terminal with its label).
    assert!(!ns.apply_edit(Edit::Upsert(make_term_info("t1", 1, ""))));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t1", 1, "newer-feed")])
    );
    let as_of = ns.seq();
    ns.apply_edit(Edit::Replace {
        list: vec![make_term_info("t1", 1, "from-replace")],
        as_of: Some(as_of),
    });
    assert!(!ns.apply_edit(Edit::Upsert(make_term_info("t1", 1, ""))));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t1", 1, "from-replace")])
    );

    // 4. `Upsert` when a `pending_relabels` entry exists preserves the pending label over the
    //    `Upsert`'s older creation-time label.
    let mut ns = NamespaceList::new(NsState::Connecting);
    ns.go_live(1, vec![], 0);
    ns.queue_local_label(Ticket(2), "t2", "pending-local");
    ns.complete_local_label(Ticket(2), Ok(("t2".into(), "pending-local".into())));
    assert_eq!(ns.pending_relabels_len(), 1);
    ns.apply_edit(Edit::Upsert(make_term_info("t2", 2, "stale-created")));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t2", 2, "pending-local")])
    );
    assert_eq!(ns.pending_relabels_len(), 0);

    // 5. `Upsert` while a local `set_label` is still un-acked in `in_flight_labels` does not mark
    //    it observed when labels differ, so the subsequent local completion still applies.
    let mut ns = NamespaceList::new(NsState::Connecting);
    ns.go_live(1, vec![], 0);
    ns.queue_local_label(Ticket(3), "t3", "unacked-local");
    ns.apply_edit(Edit::Upsert(make_term_info("t3", 3, "created-initial")));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t3", 3, "created-initial")])
    );
    assert!(ns.complete_local_label(Ticket(3), Ok(("t3".into(), "unacked-local".into()))));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t3", 3, "unacked-local")])
    );
}

/// Promise: a fresh non-empty `Edit::Upsert` that updates an existing terminal's label advances
/// `seq` and records `label_seq`, so a subsequent stale `Edit::Replace` captured at an earlier
/// pre-RPC `as_of` watermark cannot clobber the newer `Upsert` label.
///
/// Method: direct watermark check on production `NamespaceList::apply_edit(Edit::Upsert)` followed
/// by a stale `Edit::Replace`.
#[test]
fn stale_replace_after_upsert_relabel_preserves_newer_upsert_label() {
    // Case 1: terminal listed with initial label from `go_live` (no prior `label_seq` entry).
    let mut ns = NamespaceList::new(NsState::Connecting);
    ns.go_live(1, vec![make_term_info("t1", 1, "old-label")], 0);
    let as_of = ns.seq();

    assert!(ns.apply_edit(Edit::Upsert(make_term_info("t1", 1, "fresh-upsert"))));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t1", 1, "fresh-upsert")])
    );

    // Stale `Replace` snapshot captured at pre-RPC `as_of` still carries `"old-label"`.
    ns.apply_edit(Edit::Replace {
        list: vec![make_term_info("t1", 1, "old-label")],
        as_of: Some(as_of),
    });
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t1", 1, "fresh-upsert")]),
        "stale Replace at pre-Upsert watermark must not clobber fresh Upsert label"
    );

    // Case 2: terminal already had an older `label_seq` entry from an earlier `Relabel` before
    // `as_of` was captured; the newer `Upsert` must bump `seq` and refresh `label_seq` past `as_of`.
    let mut ns2 = NamespaceList::new(NsState::Connecting);
    ns2.go_live(1, vec![make_term_info("t1", 1, "")], 0);
    assert!(ns2.apply_edit(Edit::Relabel {
        id: "t1".into(),
        handle: 1,
        label: "earlier-relabel".into(),
    }));
    let as_of_after_relabel = ns2.seq();

    assert!(ns2.apply_edit(Edit::Upsert(make_term_info("t1", 1, "newer-upsert"))));
    ns2.apply_edit(Edit::Replace {
        list: vec![make_term_info("t1", 1, "earlier-relabel")],
        as_of: Some(as_of_after_relabel),
    });
    assert_eq!(
        ns2.state(),
        &NsState::Live(vec![make_term_info("t1", 1, "newer-upsert")]),
        "stale Replace after prior Relabel watermark must preserve newer Upsert label"
    );
}

/// Promise: local `set_label` completions apply for unlisted terminals without a feed event, leave
/// no phantom label on error, ignore stale replies already observed on the feed, and reject
/// out-of-order completions whose ticket is older than an already-acked ticket (`ticket < prev`).
///
/// Method: deterministic `queue_local_label` / `complete_local_label` checks on production
/// `NamespaceList`.
#[test]
fn local_set_label_completion_handles_unlisted_failure_feed_race_and_out_of_order_tickets() {
    // 1. Local `set_label` completes while terminal is still unlisted (no `Labeled` feed event),
    //    and a failed `set_label` leaves no phantom label.
    let mut ns = NamespaceList::new(NsState::Connecting);
    ns.go_live(1, vec![], 0);
    ns.queue_local_label(Ticket(1), "t1", "starting-name");
    ns.queue_local_label(Ticket(2), "t2", "should-fail");
    ns.complete_local_label(Ticket(1), Ok(("t1".into(), "starting-name".into())));
    ns.complete_local_label(Ticket(2), Err(()));
    ns.apply_edit(Edit::Upsert(make_term_info("t1", 1, "")));
    ns.apply_edit(Edit::Upsert(make_term_info("t2", 2, "")));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![
            make_term_info("t1", 1, "starting-name"),
            make_term_info("t2", 2, ""),
        ])
    );
    assert_eq!(ns.in_flight_labels_len(), 0);

    // 2. Late local `set_label` reply never overwrites a newer external feed label once observed.
    let mut ns = NamespaceList::new(NsState::Connecting);
    ns.go_live(1, vec![make_term_info("t1", 1, "")], 0);
    ns.queue_local_label(Ticket(10), "t1", "mine");
    ns.apply_edit(Edit::Relabel {
        id: "t1".into(),
        handle: 1,
        label: "mine".into(),
    });
    ns.apply_edit(Edit::Relabel {
        id: "t1".into(),
        handle: 1,
        label: "theirs".into(),
    });
    assert!(!ns.complete_local_label(Ticket(10), Ok(("t1".into(), "mine".into()))));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t1", 1, "theirs")])
    );

    // 3. Out-of-order ticket completion (`ticket 2` completes before `ticket 1` without any feed
    //    event): `ticket < prev` drops late `ticket 1` so `"second"` is never reverted to `"first"`.
    let mut ns = NamespaceList::new(NsState::Connecting);
    ns.go_live(1, vec![make_term_info("t1", 1, "")], 0);
    ns.queue_local_label(Ticket(1), "t1", "first");
    ns.queue_local_label(Ticket(2), "t1", "second");
    assert!(ns.complete_local_label(Ticket(2), Ok(("t1".into(), "second".into()))));
    assert!(!ns.complete_local_label(Ticket(1), Ok(("t1".into(), "first".into()))));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t1", 1, "second")])
    );
    assert_eq!(ns.in_flight_labels_len(), 0);

    // 4. Same out-of-order ticket guard when the terminal is still unlisted (pending relabel).
    let mut ns = NamespaceList::new(NsState::Connecting);
    ns.go_live(1, vec![], 0);
    ns.queue_local_label(Ticket(1), "t1", "first");
    ns.queue_local_label(Ticket(2), "t1", "second");
    ns.complete_local_label(Ticket(2), Ok(("t1".into(), "second".into())));
    ns.complete_local_label(Ticket(1), Ok(("t1".into(), "first".into())));
    ns.apply_edit(Edit::Upsert(make_term_info("t1", 1, "")));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t1", 1, "second")])
    );
}

/// Promise: a `handle == 0` relabel (including local `complete_local_label` completions) never
/// aliases another terminal whose `handle == 0`, while non-zero handles still match both live
/// terminals and pending relabels.
///
/// Method: direct handle-0 vs non-zero handle matching checks on production `NamespaceList`.
#[test]
fn handle_zero_relabel_never_matches_another_handle_zero_terminal() {
    // Existing listed terminal has `handle == 0` (e.g. older/synthetic info); a relabel with
    // `handle == 0` for a different unlisted terminal `"t_new"` (as produced by
    // `complete_local_label`) must NOT clobber `"t_other"` and must stash pending for `"t_new"`.
    let mut ns = NamespaceList::new(NsState::Connecting);
    ns.go_live(1, vec![make_term_info("t_other", 0, "keep")], 0);
    ns.queue_local_label(Ticket(1), "t_new", "for-new");
    assert!(!ns.complete_local_label(Ticket(1), Ok(("t_new".into(), "for-new".into()))));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t_other", 0, "keep")]),
        "handle == 0 fallback must never match an unrelated handle == 0 terminal"
    );
    assert_eq!(ns.pending_relabels_len(), 1);
    ns.apply_edit(Edit::Upsert(make_term_info("t_new", 5, "")));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![
            make_term_info("t_new", 5, "for-new"),
            make_term_info("t_other", 0, "keep"),
        ])
    );

    // An empty-id `Relabel` with `handle == 0` must also never clobber a handle-0 terminal.
    assert!(!ns.apply_edit(Edit::Relabel {
        id: String::new(),
        handle: 0,
        label: "bogus".into(),
    }));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![
            make_term_info("t_new", 5, "for-new"),
            make_term_info("t_other", 0, "keep"),
        ])
    );

    // Contrast: a non-zero handle DOES match a live terminal even when `id` is empty, and DOES
    // match a pending relabel via `take_pending_for` when `Upsert` arrives with that handle.
    assert!(ns.apply_edit(Edit::Relabel {
        id: String::new(),
        handle: 5,
        label: "matched-by-handle".into(),
    }));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![
            make_term_info("t_new", 5, "matched-by-handle"),
            make_term_info("t_other", 0, "keep"),
        ])
    );
    assert!(!ns.apply_edit(Edit::Relabel {
        id: String::new(),
        handle: 9,
        label: "pending-by-handle".into(),
    }));
    assert!(ns.apply_edit(Edit::Upsert(make_term_info("t_by_h", 9, ""))));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![
            make_term_info("t_by_h", 9, "pending-by-handle"),
            make_term_info("t_new", 5, "matched-by-handle"),
            make_term_info("t_other", 0, "keep"),
        ])
    );
}

/// Promise: a `set_label` completion from an earlier place generation or an earlier connection
/// never modifies the current place's snapshot.
///
/// Method: direct fencing assertions on production `Shared::complete_set_label` and `Shared::edit`.
#[test]
fn stale_generation_and_old_connection_label_completions_change_nothing() {
    let sh = Shared {
        options: HubOptions::default(),
        wake: Arc::new(|| {}),
        state: Mutex::new(State::default()),
        changed: Condvar::new(),
        snapshot_version: AtomicU64::new(0),
        has_done: AtomicBool::new(false),
        has_acked: AtomicBool::new(false),
        has_captured: AtomicBool::new(false),
    };
    let key = Target::Socket("/nonexistent/g3d-label-gen.sock".into());
    {
        let mut st = sh.lock();
        st.next_generation = 2;
        let mut list = NamespaceList::new(NsState::Connecting);
        list.go_live(2, vec![make_term_info("t1", 1, "current")], 0);
        let snap_state = list.state().clone();
        st.places.insert(
            key.clone(),
            Place {
                generation: 2,
                conn: 2,
                list,
                ..Place::default()
            },
        );
        sh.publish(&mut st, &key, snap_state);
    }
    // Stale generation (1 != 2) and stale connection (1 != 2) must both be ignored.
    sh.complete_set_label(&key, 1, 2, Ticket(1), Ok(("t1".into(), "stale-gen".into())));
    sh.complete_set_label(
        &key,
        2,
        1,
        Ticket(2),
        Ok(("t1".into(), "stale-conn".into())),
    );
    assert_eq!(
        sh.lock().snapshot.namespaces.get(&key),
        Some(&NsState::Live(vec![make_term_info("t1", 1, "current")]))
    );
    // Current (generation=2, conn=2) applies cleanly and publishes to snapshot.
    sh.complete_set_label(&key, 2, 2, Ticket(3), Ok(("t1".into(), "updated".into())));
    assert_eq!(
        sh.lock().snapshot.namespaces.get(&key),
        Some(&NsState::Live(vec![make_term_info("t1", 1, "updated")]))
    );
}

/// Promise: closing a terminal before it appears never leaks pending labels or poisons a reused
/// id, and disconnecting or reconnecting to a fresh daemon instance clears all stale label state.
///
/// Method: direct edge-case assertions on real production `NamespaceList`.
#[test]
fn reconnecting_to_a_fresh_daemon_clears_stale_labels_and_closed_terminals_never_leak() {
    // 1. Terminal relabeled before appearing, then closed (`Remove`), then id reused: fresh empty label!
    let mut ns = NamespaceList::new(NsState::Connecting);
    ns.go_live(1, vec![], 0);
    ns.apply_edit(Edit::Relabel {
        id: "t1".into(),
        handle: 1,
        label: "dead-term-label".into(),
    });
    assert_eq!(ns.pending_relabels_len(), 1);
    ns.apply_edit(Edit::Remove("t1".into()));
    assert_eq!(ns.pending_relabels_len(), 0);
    ns.apply_edit(Edit::Upsert(make_term_info("t1", 2, "")));
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t1", 2, "")])
    );

    // 2. Disconnect (`GoDown`) clears pending/live/in-flight label state so fresh daemon starts clean.
    let mut ns = NamespaceList::new(NsState::Connecting);
    ns.go_live(1, vec![make_term_info("t1", 1, "")], 0);
    ns.apply_edit(Edit::Relabel {
        id: "t1".into(),
        handle: 1,
        label: "old-daemon".into(),
    });
    ns.apply_edit(Edit::Relabel {
        id: "t2".into(),
        handle: 2,
        label: "pending-old".into(),
    });
    ns.queue_local_label(Ticket(1), "t1", "queued-old");
    ns.go_down("daemon crashed".into(), false);
    assert_eq!(ns.pending_relabels_len(), 0);
    assert_eq!(ns.label_seq_len(), 0);
    assert_eq!(ns.in_flight_labels_len(), 0);
    // Stray relabel while Down must be ignored.
    assert!(!ns.apply_edit(Edit::Relabel {
        id: "t1".into(),
        handle: 1,
        label: "stray-while-down".into(),
    }));
    assert_eq!(ns.pending_relabels_len(), 0);
    // Fresh daemon on conn 2 with empty-label t1 and t2 must not inherit anything from conn 1.
    ns.go_live(
        2,
        vec![make_term_info("t1", 10, ""), make_term_info("t2", 11, "")],
        0,
    );
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![
            make_term_info("t1", 10, ""),
            make_term_info("t2", 11, ""),
        ])
    );

    // 3. Direct daemon swap (`conn 1 -> conn 2` without `GoDown`) also clears stale label state.
    ns.apply_edit(Edit::Relabel {
        id: "t9".into(),
        handle: 99,
        label: "old-conn2-pending".into(),
    });
    ns.go_live(3, vec![make_term_info("t9", 200, "")], 0);
    assert_eq!(
        ns.state(),
        &NsState::Live(vec![make_term_info("t9", 200, "")])
    );
    assert_eq!(ns.pending_relabels_len(), 0);

    // 4. Orphaned unknown-id relabel is reclaimed on the next authoritative `Replace` (`as_of >= seq`).
    ns.apply_edit(Edit::Relabel {
        id: "ghost".into(),
        handle: 77,
        label: "ephemeral".into(),
    });
    assert_eq!(ns.pending_relabels_len(), 1);
    let as_of = ns.seq();
    ns.apply_edit(Edit::Replace {
        list: vec![make_term_info("t9", 200, "")],
        as_of: Some(as_of),
    });
    assert_eq!(ns.pending_relabels_len(), 0);
}

// ═══════════════════════════════════════════════════════════════════════════════════════════════
// Threaded `TerminalDirectory` wiring tests over an in-process mock `g3d-termd` Unix socket
// (zero wall-clock sleeps — all synchronization via channels and directory wake callbacks)
// ═══════════════════════════════════════════════════════════════════════════════════════════════

#[cfg(unix)]
mod threaded_wiring {
    use std::fs;
    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::mpsc::{self, Receiver};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use termd_client::frame::{self, ty, FrameDecoder};
    use termd_client::Welcome;

    use super::{
        make_term_info, Edit, HubOptions, NsState, Snapshot, Target, TermInfo, TerminalDirectory,
        Ticket,
    };

    const WAIT: Duration = Duration::from_secs(5);
    static NEXT_SOCK_ID: AtomicU64 = AtomicU64::new(1);

    struct MockReq {
        req_id: serde_json::Value,
        op: String,
        raw: serde_json::Value,
    }

    /// Deterministic in-process mock `g3d-termd` over a Unix socket: a background reader forwards
    /// every `ty::REQUEST` frame onto `req_rx`, while the test thread writes replies and follow
    /// events directly so concurrent RPC / feed interleavings are controlled lock-step.
    struct MockTermd {
        dir: PathBuf,
        sock: PathBuf,
        accepted: Arc<AtomicBool>,
        writer_rx: Receiver<Arc<Mutex<UnixStream>>>,
        writer: Option<Arc<Mutex<UnixStream>>>,
        req_rx: Receiver<MockReq>,
        reader_thread: Option<JoinHandle<()>>,
    }

    fn read_frame(s: &mut UnixStream, dec: &mut FrameDecoder) -> Option<frame::Frame> {
        let mut buf = [0u8; 4096];
        loop {
            if let Some(f) = dec.next_frame().ok()? {
                return Some(f);
            }
            match s.read(&mut buf) {
                Ok(0) | Err(_) => return None,
                Ok(n) => dec.feed(&buf[..n]),
            }
        }
    }

    fn mock_welcome() -> Welcome {
        Welcome {
            proto: [1, 15],
            daemon: "g3d-termd/mock".into(),
            engine: "mock".into(),
            ns: Some("mock".into()),
            pid: Some(std::process::id()),
            features: [
                "raw",
                "view",
                "status",
                "state_table",
                "cells",
                "suspend",
                "pace",
                "terminals_follow",
                "label",
            ]
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
            max_frame: 16 << 20,
            instance: Some("mock-inst".into()),
            generation: Some(1),
            holder: None,
            conn: Some(1),
        }
    }

    impl MockTermd {
        fn start(tag: &str) -> Self {
            let id = NEXT_SOCK_ID.fetch_add(1, Ordering::Relaxed);
            let dir = PathBuf::from(format!("/tmp/g3d-vdir-{tag}-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)
                .expect("create mock socket dir");
            let sock = dir.join("termd.sock");
            let listener = UnixListener::bind(&sock).expect("bind mock socket");
            let accepted = Arc::new(AtomicBool::new(false));
            let accepted_bg = Arc::clone(&accepted);
            let (writer_tx, writer_rx) = mpsc::channel();
            let (req_tx, req_rx) = mpsc::channel();
            let reader_thread = thread::spawn(move || {
                let Ok((mut s, _)) = listener.accept() else {
                    return;
                };
                accepted_bg.store(true, Ordering::Release);
                let mut dec = FrameDecoder::default();
                if read_frame(&mut s, &mut dec).is_none() {
                    return;
                }
                if s.write_all(&frame::encode_json(ty::WELCOME, 0, &mock_welcome()))
                    .is_err()
                {
                    return;
                }
                let Ok(clone) = s.try_clone() else {
                    return;
                };
                if writer_tx.send(Arc::new(Mutex::new(clone))).is_err() {
                    return;
                }
                while let Some(f) = read_frame(&mut s, &mut dec) {
                    if f.ty != ty::REQUEST {
                        continue;
                    }
                    let Ok(raw) = serde_json::from_slice::<serde_json::Value>(&f.payload) else {
                        continue;
                    };
                    let op = raw["op"].as_str().unwrap_or_default().to_owned();
                    let req_id = raw["req"].clone();
                    if req_tx.send(MockReq { req_id, op, raw }).is_err() {
                        break;
                    }
                }
            });
            Self {
                dir,
                sock,
                accepted,
                writer_rx,
                writer: None,
                req_rx,
                reader_thread: Some(reader_thread),
            }
        }

        fn sock(&self) -> PathBuf {
            self.sock.clone()
        }

        fn ensure_connected(&mut self) {
            if self.writer.is_none() {
                let w = self
                    .writer_rx
                    .recv_timeout(WAIT)
                    .expect("mock daemon accepted connection");
                self.writer = Some(w);
            }
        }

        fn expect_op(&mut self, expected_op: &str) -> MockReq {
            self.ensure_connected();
            let req = self
                .req_rx
                .recv_timeout(WAIT)
                .unwrap_or_else(|e| panic!("timed out waiting for op {expected_op:?}: {e}"));
            assert_eq!(req.op, expected_op, "unexpected op in request: {}", req.raw);
            req
        }

        fn send_frame(&mut self, ty_code: u8, body: &serde_json::Value) {
            self.ensure_connected();
            let bytes = frame::encode_json(ty_code, 0, body);
            self.writer
                .as_ref()
                .expect("connected")
                .lock()
                .unwrap()
                .write_all(&bytes)
                .expect("write mock frame");
        }

        fn reply_follow(&mut self, req: &MockReq, terminals: &[TermInfo]) {
            self.send_frame(
                ty::REPLY,
                &serde_json::json!({
                    "req": req.req_id,
                    "ok": true,
                    "terminals": terminals,
                }),
            );
        }

        fn reply_set_label(&mut self, req: &MockReq, id: &str, label: &str) {
            self.send_frame(
                ty::REPLY,
                &serde_json::json!({
                    "req": req.req_id,
                    "ok": true,
                    "id": id,
                    "label": label,
                }),
            );
        }

        fn push_labeled(&mut self, id: &str, handle: u32, label: &str) {
            self.send_frame(
                ty::EVENT,
                &serde_json::json!({
                    "ev": "terminal",
                    "change": "labeled",
                    "id": id,
                    "handle": handle,
                    "label": label,
                }),
            );
        }

        fn push_created(&mut self, info: &TermInfo) {
            let mut body = serde_json::to_value(info).expect("serialize TermInfo");
            body["ev"] = serde_json::json!("terminal");
            body["change"] = serde_json::json!("created");
            self.send_frame(ty::EVENT, &body);
        }

        fn push_lagged(&mut self) {
            self.send_frame(ty::EVENT, &serde_json::json!({ "ev": "terminals_lagged" }));
        }
    }

    impl Drop for MockTermd {
        fn drop(&mut self) {
            if let Some(w) = self.writer.take() {
                let _ = w.lock().unwrap().shutdown(Shutdown::Both);
            } else if let Ok(w) = self.writer_rx.try_recv() {
                let _ = w.lock().unwrap().shutdown(Shutdown::Both);
            } else if !self.accepted.load(Ordering::Acquire) {
                let _ = UnixStream::connect(&self.sock);
            }
            if let Some(handle) = self.reader_thread.take() {
                let _ = handle.join();
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn mock_directory() -> (TerminalDirectory, Receiver<()>) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let dir = TerminalDirectory::new(
            HubOptions {
                client_name: "verify-directory".into(),
                ..HubOptions::default()
            },
            Arc::new(move || {
                let _ = tx.lock().unwrap().send(());
            }),
        );
        (dir, rx)
    }

    fn term_label<'a>(snap: &'a Snapshot, target: &Target, id: &str) -> Option<&'a str> {
        match snap.namespaces.get(target)? {
            NsState::Live(terms) => terms.iter().find(|t| t.id == id).map(|t| t.label.as_str()),
            _ => None,
        }
    }

    fn wait_snapshot(
        dir: &TerminalDirectory,
        wakes: &Receiver<()>,
        what: &str,
        pred: impl Fn(&Snapshot) -> bool,
    ) -> Arc<Snapshot> {
        loop {
            let snap = dir.snapshot();
            if pred(&snap) {
                return snap;
            }
            wakes
                .recv_timeout(WAIT)
                .unwrap_or_else(|e| panic!("timed out waiting for snapshot ({what}): {e}"));
        }
    }

    fn wait_acked(
        dir: &TerminalDirectory,
        wakes: &Receiver<()>,
        ticket: Ticket,
    ) -> Result<(), String> {
        loop {
            if let Some(acked) = dir.take_acked().into_iter().find(|a| a.ticket == ticket) {
                return acked.result;
            }
            wakes
                .recv_timeout(WAIT)
                .unwrap_or_else(|e| panic!("timed out waiting for acked {ticket:?}: {e}"));
        }
    }

    /// Promise: `TerminalDirectory::set_label` -> `run_job` -> `complete_set_label` applies an
    /// `Ok` daemon reply to the published snapshot even when the follow feed omits a `Labeled`
    /// event.
    ///
    /// Method: threaded `TerminalDirectory` over in-process `MockTermd` Unix socket.
    #[test]
    fn threaded_set_label_applies_ok_reply_when_feed_omits_labeled_event() {
        let mut mock = MockTermd::start("set-label-no-feed");
        let (dir, wakes) = mock_directory();
        let target = Target::socket(mock.sock());
        dir.watch(&target);

        let follow1 = mock.expect_op("terminals_follow");
        mock.reply_follow(&follow1, &[make_term_info("t1", 1, "")]);
        wait_snapshot(&dir, &wakes, "initial live", |s| {
            term_label(s, &target, "t1") == Some("")
        });

        let ticket = dir.set_label(&target, "t1", "reply-only").unwrap();
        let set_req = mock.expect_op("set_label");
        assert_eq!(set_req.raw["id"], "t1");
        assert_eq!(set_req.raw["label"], "reply-only");
        // Reply Ok with NO `Labeled` feed event: `run_job` must still publish the accepted label.
        mock.reply_set_label(&set_req, "t1", "reply-only");
        wait_acked(&dir, &wakes, ticket).expect("set_label acked ok");

        let snap = dir.snapshot();
        assert_eq!(term_label(&snap, &target, "t1"), Some("reply-only"));
        drop(dir);
    }

    /// Promise: `TerminalDirectory::set_label` records the in-flight label via `queue_local_label`
    /// so a delayed `set_label` reply never overwrites a newer label already delivered by the
    /// follow feed.
    ///
    /// Method: threaded `TerminalDirectory` over in-process `MockTermd` Unix socket holding the
    /// `set_label` reply until `Labeled("mine")` and `Labeled("theirs")` have both published.
    #[test]
    fn threaded_set_label_ignores_late_reply_after_feed_already_advanced() {
        let mut mock = MockTermd::start("set-label-observed");
        let (dir, wakes) = mock_directory();
        let target = Target::socket(mock.sock());
        dir.watch(&target);

        let follow1 = mock.expect_op("terminals_follow");
        mock.reply_follow(&follow1, &[make_term_info("t1", 1, "")]);
        wait_snapshot(&dir, &wakes, "initial live", |s| {
            term_label(s, &target, "t1") == Some("")
        });

        let ticket = dir.set_label(&target, "t1", "mine").unwrap();
        let set_req = mock.expect_op("set_label");

        // Feed delivers our label and then another client's newer label before our RPC reply lands.
        mock.push_labeled("t1", 1, "mine");
        mock.push_labeled("t1", 1, "theirs");
        wait_snapshot(&dir, &wakes, "feed advanced to theirs", |s| {
            term_label(s, &target, "t1") == Some("theirs")
        });

        // Releasing the delayed RPC reply must NOT revert `"theirs"` back to `"mine"`.
        mock.reply_set_label(&set_req, "t1", "mine");
        wait_acked(&dir, &wakes, ticket).expect("set_label acked ok");

        let snap = dir.snapshot();
        assert_eq!(term_label(&snap, &target, "t1"), Some("theirs"));
        drop(dir);
    }

    /// Promise: `run_controller` -> `Shared::go_live` passes the pre-connect `as_of` watermark so
    /// a relabel recorded while `Connecting` survives a stale initial `terminals_follow` snapshot.
    ///
    /// Method: threaded `TerminalDirectory` over in-process `MockTermd` pausing the initial
    /// `terminals_follow` reply while a `Connecting` relabel bumps `seq` past `as_of`.
    #[test]
    fn threaded_go_live_preserves_connecting_relabel_past_pre_connect_watermark() {
        let mut mock = MockTermd::start("go-live-watermark");
        let (dir, wakes) = mock_directory();
        let target = Target::socket(mock.sock());
        dir.watch(&target);

        // Controller has captured `as_of = 0` in `begin_attempt` and is waiting on `terminals_follow`.
        let follow1 = mock.expect_op("terminals_follow");
        let generation = dir.shared.lock().places[&target].generation;
        assert!(dir.shared.edit(
            &target,
            generation,
            Edit::Relabel {
                id: "t1".into(),
                handle: 1,
                label: "during-connect".into(),
            },
        ));

        // Deliver stale empty initial snapshot: `go_live` must retain `"during-connect"`.
        mock.reply_follow(&follow1, &[make_term_info("t1", 1, "")]);
        let snap = wait_snapshot(&dir, &wakes, "live after connect", |s| {
            matches!(s.namespaces.get(&target), Some(NsState::Live(_)))
        });
        assert_eq!(term_label(&snap, &target, "t1"), Some("during-connect"));
        drop(dir);
    }

    /// Promise: `TerminalDirectory::refresh()` preserves its pre-RPC `as_of` watermark across the
    /// controller's `take_handoff` -> `Edit::Replace`, so a concurrent `set_label` is never
    /// clobbered by a stale refresh snapshot.
    ///
    /// Method: threaded `TerminalDirectory` over in-process `MockTermd` holding the refresh
    /// `terminals_follow` reply while `set_label` completes, then fencing handoff completion with
    /// a FIFO sentinel `Created(t2)` event on the new feed.
    #[test]
    fn threaded_refresh_handoff_preserves_concurrent_set_label_across_stale_snapshot() {
        let mut mock = MockTermd::start("refresh-handoff");
        let (dir, wakes) = mock_directory();
        let target = Target::socket(mock.sock());
        dir.watch(&target);

        let follow1 = mock.expect_op("terminals_follow");
        mock.reply_follow(&follow1, &[make_term_info("t1", 1, "")]);
        wait_snapshot(&dir, &wakes, "initial live", |s| {
            term_label(s, &target, "t1") == Some("")
        });

        // Start `refresh()`: captures pre-RPC `as_of = 0` and sends a second `terminals_follow`.
        dir.refresh();
        let follow2 = mock.expect_op("terminals_follow");

        // While refresh is in flight, rename `t1` via `TerminalDirectory::set_label`.
        let ticket = dir
            .set_label(&target, "t1", "renamed-during-refresh")
            .unwrap();
        let set_req = mock.expect_op("set_label");
        mock.push_labeled("t1", 1, "renamed-during-refresh");
        mock.reply_set_label(&set_req, "t1", "renamed-during-refresh");
        wait_acked(&dir, &wakes, ticket).expect("set_label acked ok");
        wait_snapshot(&dir, &wakes, "renamed before stale refresh", |s| {
            term_label(s, &target, "t1") == Some("renamed-during-refresh")
        });

        // Release stale refresh reply (`t1` still `""`) followed by sentinel `Created(t2)`.
        mock.reply_follow(&follow2, &[make_term_info("t1", 1, "")]);
        mock.push_created(&make_term_info("t2", 2, ""));
        let snap = wait_snapshot(&dir, &wakes, "sentinel t2 after refresh handoff", |s| {
            term_label(s, &target, "t2") == Some("")
        });
        assert_eq!(
            term_label(&snap, &target, "t1"),
            Some("renamed-during-refresh")
        );
        drop(dir);
    }

    /// Promise: a `TerminalsFollowEvent::Lagged` refollow preserves its pre-RPC `as_of` watermark
    /// so a concurrent `set_label` is never clobbered by a stale refollow snapshot.
    ///
    /// Method: threaded `TerminalDirectory` over in-process `MockTermd` pushing
    /// `terminals_lagged`, holding the refollow reply during `set_label`, and fencing completion
    /// with a FIFO sentinel `Created(t2)`.
    #[test]
    fn threaded_lagged_refollow_preserves_concurrent_set_label_across_stale_snapshot() {
        let mut mock = MockTermd::start("lagged-refollow");
        let (dir, wakes) = mock_directory();
        let target = Target::socket(mock.sock());
        dir.watch(&target);

        let follow1 = mock.expect_op("terminals_follow");
        mock.reply_follow(&follow1, &[make_term_info("t1", 1, "")]);
        wait_snapshot(&dir, &wakes, "initial live", |s| {
            term_label(s, &target, "t1") == Some("")
        });

        // Push `terminals_lagged`: controller captures pre-RPC `as_of = 0` and sends refollow.
        mock.push_lagged();
        let follow2 = mock.expect_op("terminals_follow");

        // While refollow is in flight, complete a local `set_label` (no feed event while lagged).
        let ticket = dir.set_label(&target, "t1", "renamed-during-lag").unwrap();
        let set_req = mock.expect_op("set_label");
        mock.reply_set_label(&set_req, "t1", "renamed-during-lag");
        wait_acked(&dir, &wakes, ticket).expect("set_label acked ok");
        assert_eq!(
            term_label(&dir.snapshot(), &target, "t1"),
            Some("renamed-during-lag")
        );

        // Release stale refollow snapshot (`t1` still `""`) followed by sentinel `Created(t2)`.
        mock.reply_follow(&follow2, &[make_term_info("t1", 1, "")]);
        mock.push_created(&make_term_info("t2", 2, ""));
        let snap = wait_snapshot(&dir, &wakes, "sentinel t2 after lagged refollow", |s| {
            term_label(s, &target, "t2") == Some("")
        });
        assert_eq!(term_label(&snap, &target, "t1"), Some("renamed-during-lag"));
        drop(dir);
    }
}
