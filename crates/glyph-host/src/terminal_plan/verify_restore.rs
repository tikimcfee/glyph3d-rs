//! Formal verification suite for Stage's boot, restore, and daemon-recovery lifecycle
//! (`crates/glyph-host/src/terminal_plan.rs`).
//!
//! Every test drives the **real production `terminal_plan` types and functions directly**
//! (`plan`, `note_known_local`, `note_live`, `skip_asked`, `settle_asked`, `route_done`,
//! `group_rows`) inside test-local step-application drivers (`StageDriver` / `BootRecoveryModel`)
//! — zero sleeps, zero `unsafe`. (`groups_let_go` is unit-tested in `terminal_plan.rs`.)

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use glyph_verify::conform::{ConformOptions, Refused, Sut};
use glyph_verify::liveness::{Fairness, LivenessOptions, Property, Temporal};
use glyph_verify::model::{spec, FailureId, Model, Named, Proof, Witness};
use glyph_verify::pbt::{simulate, TrialOptions};
use glyph_verify::reach::{ReachKind, ReachTracker};
use glyph_verify::space::ExploreOptions;
use glyph_verify::Tape;
use glyph_wm::SurfaceId;
use term_session::{NsState, Snapshot, Target, TermInfo, Ticket};

use super::{
    group_rows, note_known_local, note_live, plan, route_done, settle_asked, skip_asked,
    BootPending, GroupRow, Step, WindowView,
};

fn term_info(id: &str) -> TermInfo {
    serde_json::from_value(serde_json::json!({
        "id": id,
        "handle": 1,
        "pid": 2,
        "argv": [],
        "cwd": "/",
        "cols": 80,
        "rows": 24,
        "title": id,
        "alt": false,
        "seq": 0,
        "created_at": 0,
        "subscribers": { "own": 0, "attach": 0, "watch": 0 }
    }))
    .expect("valid TermInfo json")
}

fn live_ns(ids: &[&str]) -> NsState {
    let mut list: Vec<TermInfo> = ids.iter().map(|id| term_info(id)).collect();
    list.sort_by(|a, b| a.id.cmp(&b.id));
    NsState::Live(list)
}

fn live_ns_owned(ids: &BTreeSet<String>) -> NsState {
    NsState::Live(ids.iter().map(|id| term_info(id)).collect())
}

fn local_target() -> Target {
    Target::namespace("default")
}

fn other_local_target() -> Target {
    Target::namespace("rs-stage")
}

fn remote_target() -> Target {
    Target::bus_stream("/run/bus/stream.sock", "peer", "agents")
}

// =============================================================================
// Shared stateful Stage driver wrapping REAL `terminal_plan` production functions
// =============================================================================

#[derive(Clone, Debug)]
struct OpenWin {
    surface: SurfaceId,
    target: Target,
    id: String,
    live: bool,
    waiting_why: Option<String>,
    in_flight: bool,
    tried_at: Option<u64>,
    unborn: bool,
}

#[derive(Clone, Debug)]
struct StageDriver {
    local: Target,
    snapshot: Snapshot,
    windows: Vec<OpenWin>,
    boot: Option<BootPending>,
    known_local: Option<HashSet<String>>,
    asked: HashSet<String>,
    live_since: HashMap<Target, u64>,
    pending_tickets: HashMap<Ticket, SurfaceId>,
    next_surface: u64,
    next_ticket: u64,
    next_shell_seq: u64,
    initial_shells_spawned: u32,
    ever_adopted_saved: bool,
    spurious_shell_after_saved: bool,
    trace: Vec<String>,
}

impl StageDriver {
    fn new_boot(
        saved_bindings: &[(Target, &str)],
        has_saved_state: bool,
        saved_known_local: Option<HashSet<String>>,
        watched_targets: &[Target],
    ) -> Self {
        let local = local_target();
        let mut windows = Vec::new();
        let mut next_surface = 1u64;
        let mut saved_local_ids = HashSet::new();
        let mut saved_elsewhere = false;

        for (target, id) in saved_bindings {
            windows.push(OpenWin {
                surface: SurfaceId(next_surface),
                target: target.clone(),
                id: (*id).to_owned(),
                live: false,
                waiting_why: Some("connecting".to_owned()),
                in_flight: false,
                tried_at: None,
                unborn: false,
            });
            next_surface += 1;
            if *target == local {
                saved_local_ids.insert((*id).to_owned());
            } else {
                saved_elsewhere = true;
            }
        }

        let mut namespaces = BTreeMap::new();
        namespaces.insert(local.clone(), NsState::Connecting);
        for t in watched_targets {
            namespaces.entry(t.clone()).or_insert(NsState::Connecting);
        }
        for (t, _) in saved_bindings {
            namespaces.entry(t.clone()).or_insert(NsState::Connecting);
        }

        let boot = Some(BootPending {
            saved: has_saved_state.then_some(saved_local_ids),
            shell_decided: false,
            saved_elsewhere,
        });

        Self {
            local,
            snapshot: Snapshot {
                version: 1,
                namespaces,
            },
            windows,
            boot,
            known_local: saved_known_local,
            asked: HashSet::new(),
            live_since: HashMap::new(),
            pending_tickets: HashMap::new(),
            next_surface,
            next_ticket: 0,
            next_shell_seq: 0,
            initial_shells_spawned: 0,
            ever_adopted_saved: false,
            spurious_shell_after_saved: false,
            trace: Vec::new(),
        }
    }

    fn alloc_surface(&mut self) -> SurfaceId {
        let s = SurfaceId(self.next_surface);
        self.next_surface += 1;
        s
    }

    fn alloc_ticket(&mut self) -> Ticket {
        self.next_ticket += 1;
        Ticket(self.next_ticket)
    }

    fn set_namespace(&mut self, target: Target, state: NsState) {
        let prev = self.snapshot.clone();
        let went_down = matches!(state, NsState::Down(_));
        self.snapshot.version += 1;
        self.snapshot.namespaces.insert(target.clone(), state);
        note_live(&prev, &self.snapshot, &mut self.live_since);
        if went_down {
            // Live windows in a down namespace detach and wait in place with the same SurfaceId.
            for w in &mut self.windows {
                if w.target == target && w.live {
                    w.live = false;
                }
            }
        }
    }

    /// Runs REAL `terminal_plan::plan`, `skip_asked`, `note_known_local`, `settle_asked`, and
    /// applies every emitted `Step` just like `app/terminals.rs::sync_terminals_with_attached`.
    fn sync(&mut self) -> Result<Vec<Step>, String> {
        let views: Vec<WindowView<'_>> = self
            .windows
            .iter()
            .map(|w| WindowView {
                surface: w.surface,
                target: &w.target,
                id: &w.id,
                live: w.live,
                waiting_why: w.waiting_why.as_deref(),
                in_flight: w.in_flight,
                tried_at: w.tried_at,
                unborn: w.unborn,
                live_since: self.live_since.get(&w.target).copied(),
            })
            .collect();
        let mut steps = plan(
            &self.snapshot,
            &self.local,
            &views,
            &mut self.boot,
            self.known_local.as_ref(),
        );
        skip_asked(&mut steps, &self.asked);

        // Verify no duplicate target/surface step within a single plan pass.
        let mut seen_surfaces = BTreeSet::new();
        let mut seen_opens = BTreeSet::new();
        let mut spawn_initial_count = 0usize;
        for step in &steps {
            match step {
                Step::Attach { surface }
                | Step::Respawn { surface }
                | Step::Wait { surface, .. }
                | Step::Drop { surface } => {
                    if !seen_surfaces.insert(*surface) {
                        return Err(format!(
                            "duplicate step for surface {surface:?} in {steps:?}\ntrace: {:?}",
                            self.trace
                        ));
                    }
                }
                Step::Open { id, .. } => {
                    if !seen_opens.insert(id.clone()) {
                        return Err(format!(
                            "duplicate Step::Open for {id:?} in {steps:?}\ntrace: {:?}",
                            self.trace
                        ));
                    }
                }
                Step::SpawnInitial => spawn_initial_count += 1,
            }
        }
        if spawn_initial_count > 1 {
            return Err(format!(
                "plan emitted {spawn_initial_count} SpawnInitial steps in one pass\ntrace: {:?}",
                self.trace
            ));
        }

        let ver = self.snapshot.version;
        for step in &steps {
            match step {
                Step::Attach { surface } => {
                    let ticket = self.alloc_ticket();
                    if let Some(w) = self.windows.iter_mut().find(|w| w.surface == *surface) {
                        w.in_flight = true;
                        w.tried_at = Some(ver);
                        self.ever_adopted_saved = true;
                        self.pending_tickets.insert(ticket, *surface);
                    }
                }
                Step::Respawn { surface } => {
                    let ticket = self.alloc_ticket();
                    if let Some(w) = self.windows.iter_mut().find(|w| w.surface == *surface) {
                        if w.target == self.local {
                            self.asked.insert(w.id.clone());
                        }
                        w.in_flight = true;
                        w.tried_at = Some(ver);
                        self.pending_tickets.insert(ticket, *surface);
                    }
                }
                Step::Wait { surface, why } => {
                    if let Some(w) = self.windows.iter_mut().find(|w| w.surface == *surface) {
                        w.waiting_why = Some(why.clone());
                    }
                }
                Step::Drop { surface } => {
                    self.windows.retain(|w| w.surface != *surface);
                }
                Step::Open { id, .. } => {
                    let surface = self.alloc_surface();
                    let ticket = self.alloc_ticket();
                    self.windows.push(OpenWin {
                        surface,
                        target: self.local.clone(),
                        id: id.clone(),
                        live: false,
                        waiting_why: Some("attaching".to_owned()),
                        in_flight: true,
                        tried_at: Some(ver),
                        unborn: false,
                    });
                    self.pending_tickets.insert(ticket, surface);
                }
                Step::SpawnInitial => {
                    if self.ever_adopted_saved {
                        self.spurious_shell_after_saved = true;
                    }
                    self.initial_shells_spawned += 1;
                    self.next_shell_seq += 1;
                    let id = format!("stage-shell-{}", self.next_shell_seq);
                    let surface = self.alloc_surface();
                    let ticket = self.alloc_ticket();
                    self.asked.insert(id.clone());
                    self.windows.push(OpenWin {
                        surface,
                        target: self.local.clone(),
                        id,
                        live: false,
                        waiting_why: Some("starting".to_owned()),
                        in_flight: true,
                        tried_at: Some(ver),
                        unborn: true,
                    });
                    self.pending_tickets.insert(ticket, surface);
                }
            }
        }

        // Mirror `sync_terminals_with_attached` post-step updates.
        let local_state = self.snapshot.namespaces.get(&self.local);
        note_known_local(&mut self.known_local, local_state);
        if let Some(NsState::Live(terms)) = local_state {
            settle_asked(&mut self.asked, terms);
        }

        // Global uniqueness & group-row consistency invariants after EVERY sync!
        self.check_window_uniqueness_and_group_rows()?;
        Ok(steps)
    }

    fn complete_ticket(&mut self, ticket: Ticket, ok: bool) -> Option<SurfaceId> {
        let open_ids: HashSet<SurfaceId> = self.windows.iter().map(|w| w.surface).collect();
        let sid = route_done(&mut self.pending_tickets, ticket, |s| open_ids.contains(&s))?;
        if let Some(w) = self.windows.iter_mut().find(|w| w.surface == sid) {
            w.in_flight = false;
            if ok {
                w.live = true;
                w.unborn = false;
                w.waiting_why = None;
            } else {
                if w.unborn {
                    self.asked.remove(&w.id);
                }
                w.waiting_why = Some("attach failed".to_owned());
                w.tried_at = Some(self.snapshot.version);
            }
        }
        Some(sid)
    }

    fn close_window(&mut self, surface: SurfaceId) -> Option<(Target, String)> {
        let idx = self.windows.iter().position(|w| w.surface == surface)?;
        let w = self.windows.remove(idx);
        Some((w.target, w.id))
    }

    fn check_window_uniqueness_and_group_rows(&self) -> Result<(), String> {
        // 1. Every `(target, id)` has at most ONE open window.
        let mut seen = BTreeSet::new();
        for w in &self.windows {
            if !seen.insert((w.target.clone(), w.id.clone())) {
                return Err(format!(
                    "duplicate open window for ({:?}, {:?})\nwindows: {:?}\ntrace: {:?}",
                    w.target, w.id, self.windows, self.trace
                ));
            }
        }
        // 2. `group_rows` lists every open window under its exact owning group.
        let open: HashSet<(Target, String)> = self
            .windows
            .iter()
            .map(|w| (w.target.clone(), w.id.clone()))
            .collect();
        let rows = group_rows(&self.snapshot, &self.local, &open, &HashSet::new());
        let mut current_group: Option<&Target> = None;
        let mut listed_open = HashSet::new();
        for row in &rows {
            match row {
                GroupRow::Group { target, .. } => current_group = Some(target),
                GroupRow::Terminal {
                    target,
                    id,
                    open: is_open,
                    ..
                } => {
                    if current_group != Some(target) {
                        return Err(format!(
                            "group_rows placed terminal {id:?} of {target:?} under {current_group:?}"
                        ));
                    }
                    if *is_open {
                        listed_open.insert((target.clone(), id.clone()));
                    }
                }
            }
        }
        if listed_open != open {
            return Err(format!(
                "group_rows open set {listed_open:?} != actual open {open:?}"
            ));
        }
        Ok(())
    }
}

// =============================================================================
// Promise 1: Every saved terminal is restored at most once in its own group,
// whatever order local and remote daemons come up (+ order confluence!).
// =============================================================================

fn run_boot_order_trial(tape: &mut Tape, reach: &mut ReachTracker) {
    let local = local_target();
    let other = other_local_target();
    let remote = remote_target();

    // Generate saved layout across local, other-local, and remote groups.
    let save_l1 = tape.pick(2) != 0;
    let save_l2 = tape.pick(2) != 0;
    let save_o1 = tape.pick(2) != 0;
    let save_r1 = tape.pick(2) != 0;
    let has_saved_state = save_l1 || save_l2 || save_o1 || save_r1 || tape.pick(2) != 0;

    // Generate what actually exists on each daemon.
    let l1_alive = tape.pick(2) != 0;
    let l2_alive = tape.pick(2) != 0;
    let hid_alive = tape.pick(2) != 0;
    let o1_alive = tape.pick(2) != 0;
    let r1_alive = tape.pick(2) != 0;

    let mut saved_bindings: Vec<(Target, &str)> = Vec::new();
    if save_l1 {
        saved_bindings.push((local.clone(), "l1"));
    }
    if save_l2 {
        saved_bindings.push((local.clone(), "l2"));
    }
    if save_o1 {
        saved_bindings.push((other.clone(), "o1"));
    }
    if save_r1 {
        saved_bindings.push((remote.clone(), "r1"));
    }

    let mut local_ids = BTreeSet::new();
    if l1_alive {
        local_ids.insert("l1".to_owned());
    }
    if l2_alive {
        local_ids.insert("l2".to_owned());
    }
    if hid_alive {
        local_ids.insert("hid".to_owned());
    }
    let mut other_ids = BTreeSet::new();
    if o1_alive {
        other_ids.insert("o1".to_owned());
    }
    let mut remote_ids = BTreeSet::new();
    if r1_alive {
        remote_ids.insert("r1".to_owned());
    }

    // State file's known_local contains l1/l2/hid if saved state exists.
    let saved_known = has_saved_state.then(|| {
        let mut s = HashSet::new();
        if save_l1 {
            s.insert("l1".to_owned());
        }
        if save_l2 {
            s.insert("l2".to_owned());
        }
        if hid_alive {
            s.insert("hid".to_owned());
        }
        s
    });

    let all_targets = [local.clone(), other.clone(), remote.clone()];
    let mut drv = StageDriver::new_boot(
        &saved_bindings,
        has_saved_state,
        saved_known.clone(),
        &all_targets,
    );

    let mut local_ever_answered = false;
    let mut remote_ever_answered = false;
    let mut saw_local_before_remote = false;
    let mut saw_remote_before_local = false;
    let mut saw_local_down = false;
    let mut had_flap = false;

    let steps = tape.uint_span(2, 16) as usize;
    for _ in 0..steps {
        let op = tape.uint_span(0, 8);
        match op {
            // 0: local goes Live (full or partial snapshot).
            0 => {
                let partial = tape.pick(2) != 0 && local_ids.len() > 1;
                let state = if partial {
                    reach.reachable("partial_snapshot_then_full");
                    let first = local_ids.iter().next().cloned();
                    let sub: BTreeSet<String> = first.into_iter().collect();
                    live_ns_owned(&sub)
                } else {
                    live_ns_owned(&local_ids)
                };
                if !local_ever_answered && !remote_ever_answered && save_r1 {
                    saw_local_before_remote = true;
                }
                if saw_local_down {
                    reach.reachable("local_down_then_live");
                }
                local_ever_answered = true;
                drv.trace.push(format!("local_live(partial={partial})"));
                drv.set_namespace(local.clone(), state);
            }
            // 1: local goes Down.
            1 => {
                if local_ever_answered
                    && !remote_ever_answered
                    && drv.boot.as_ref().is_some_and(|b| b.saved_elsewhere)
                {
                    reach.reachable("local_flapped_down_while_remote_connecting");
                    had_flap = true;
                }
                saw_local_down = true;
                local_ever_answered = true;
                drv.trace.push("local_down".to_owned());
                drv.set_namespace(local.clone(), NsState::Down("not running".to_owned()));
            }
            // 2: other_local goes Live or Down.
            2 => {
                if tape.pick(2) != 0 {
                    drv.trace.push("other_live".to_owned());
                    drv.set_namespace(other.clone(), live_ns_owned(&other_ids));
                } else {
                    drv.trace.push("other_down".to_owned());
                    drv.set_namespace(other.clone(), NsState::Down("not running".to_owned()));
                }
            }
            // 3: remote goes Live or Down.
            3 => {
                if !remote_ever_answered && !local_ever_answered && save_r1 {
                    saw_remote_before_local = true;
                }
                remote_ever_answered = true;
                if tape.pick(2) != 0 {
                    drv.trace.push("remote_live".to_owned());
                    drv.set_namespace(remote.clone(), live_ns_owned(&remote_ids));
                } else {
                    drv.trace.push("remote_down".to_owned());
                    drv.set_namespace(remote.clone(), NsState::Down("offline".to_owned()));
                }
            }
            // 4: Complete an in-flight ticket (success or transient failure).
            4 => {
                let mut tickets: Vec<Ticket> = drv.pending_tickets.keys().copied().collect();
                tickets.sort();
                if !tickets.is_empty() {
                    let idx = tape.uint_span(0, (tickets.len() - 1) as u64) as usize;
                    let ok = tape.pick(2) != 0;
                    if !ok {
                        reach.reachable("failed_attach_retried_on_next_version");
                    }
                    drv.trace
                        .push(format!("complete_ticket({:?}, ok={ok})", tickets[idx]));
                    drv.complete_ticket(tickets[idx], ok);
                }
            }
            // 5..=8: Re-run sync (idempotence check on same snapshot).
            _ => {
                drv.trace.push("sync_idempotent".to_owned());
            }
        }

        if let Err(err) = drv.sync() {
            tape.show("error", &err);
            reach.always("restore_safety", false);
            return;
        }
        // Check at most one initial shell is EVER spawned!
        if drv.initial_shells_spawned > 1 {
            tape.show(
                "error",
                format!(
                    "spawned {} initial shells!\ntrace: {:?}",
                    drv.initial_shells_spawned, drv.trace
                ),
            );
            reach.always("at_most_one_initial_shell", false);
            return;
        }
        // If a saved window ALREADY attached/adopted, a subsequent local flap MUST NOT spawn an
        // initial shell!
        if drv.spurious_shell_after_saved {
            tape.show(
                "error",
                format!(
                    "spurious SpawnInitial after saved window already adopted (had_flap={had_flap})!\ntrace: {:?}",
                    drv.trace
                ),
            );
            reach.always("no_spurious_shell_after_saved_adoption", false);
            return;
        }
    }

    if saw_local_before_remote {
        reach.reachable("local_live_before_remote");
    }
    if saw_remote_before_local {
        reach.reachable("remote_live_before_local");
    }
    if drv.initial_shells_spawned == 1 {
        reach.reachable("initial_shell_spawned_once");
    }

    // Order-confluence check on the SAME generated layout + live sets:
    // Run local-first vs remote-first to completion with zero flaps, and require identical final
    // `(target, id)` window sets AND identical `initial_shells_spawned`!
    if has_saved_state && save_l1 && save_r1 && !l1_alive && !r1_alive && hid_alive {
        reach.reachable("all_saved_dead_with_hidden_local");
    }

    let run_order = |order: &[(&Target, &BTreeSet<String>)]| -> Result<(BTreeSet<(Target, String)>, u32), String> {
        let mut d = StageDriver::new_boot(
            &saved_bindings,
            has_saved_state,
            saved_known.clone(),
            &all_targets,
        );
        for (tgt, ids) in order {
            d.set_namespace((*tgt).clone(), live_ns_owned(ids));
            d.sync()?;
            let mut tickets: Vec<Ticket> = d.pending_tickets.keys().copied().collect();
            tickets.sort();
            for t in tickets {
                d.complete_ticket(t, true);
            }
            d.sync()?;
        }
        let open: BTreeSet<(Target, String)> = d
            .windows
            .iter()
            .map(|w| (w.target.clone(), w.id.clone()))
            .collect();
        Ok((open, d.initial_shells_spawned))
    };

    let local_first = run_order(&[
        (&local, &local_ids),
        (&other, &other_ids),
        (&remote, &remote_ids),
    ]);
    let remote_first = run_order(&[
        (&remote, &remote_ids),
        (&other, &other_ids),
        (&local, &local_ids),
    ]);
    match (local_first, remote_first) {
        (Ok(a), Ok(b)) => {
            if a != b {
                tape.show(
                    "error",
                    format!(
                        "daemon-order non-confluence!\n  saved={saved_bindings:?}, has_saved={has_saved_state}\n  local_ids={local_ids:?}, other_ids={other_ids:?}, remote_ids={remote_ids:?}\n  local_first={a:?}\n  remote_first={b:?}"
                    ),
                );
                reach.always("daemon_order_confluent", false);
                return;
            }
            reach.always("daemon_order_confluent", true);
        }
        (Err(e), _) | (_, Err(e)) => {
            tape.show("error", &e);
            reach.always("restore_safety", false);
            return;
        }
    }

    reach.always("restore_safety", true);
    reach.always("at_most_one_initial_shell", true);
    reach.always("no_spurious_shell_after_saved_adoption", true);
}

/// Promise: every saved terminal is restored at most once in its own group, whatever order local
/// and remote daemons come up (including partial snapshots, transient failures, flaps, and hidden
/// terminals), and the settled restore outcome is independent of daemon arrival order.
///
/// Method: ShortLex-shrinking `glyph_verify::Tape` PBT + `ReachTracker` driving real production
/// `terminal_plan::plan`, `note_known_local`, `note_live`, `route_done`, `skip_asked`,
/// `settle_asked`, and `group_rows` across 600 trials.
#[test]
fn every_saved_terminal_is_restored_at_most_once_in_its_own_group_regardless_of_daemon_order() {
    let mut template = ReachTracker::new();
    for name in [
        "local_live_before_remote",
        "remote_live_before_local",
        "local_down_then_live",
        "local_flapped_down_while_remote_connecting",
        "all_saved_dead_with_hidden_local",
        "partial_snapshot_then_full",
        "failed_attach_retried_on_next_version",
        "initial_shell_spawned_once",
    ] {
        template.expect(ReachKind::Reachable, name);
    }

    let outcome = simulate(
        &TrialOptions {
            name: "restore_at_most_once".to_owned(),
            seed: 0x6191_2026_u64,
            trials: 600,
            shrink_replays: 512,
            ..TrialOptions::default()
        },
        &template,
        run_boot_order_trial,
    );
    if let Proof::Violated {
        detail,
        witness: Witness::Tape(tw),
        ..
    } = &outcome.verdict
    {
        panic!(
            "Promise 1 violated: {detail}\n  token: {}\n  notes: {:#?}",
            tw.token, tw.notes
        );
    }
    outcome.verdict.assert_ok();
}

// =============================================================================
// Promise 2: Under fair daemon recovery, every saved terminal whose daemon stays
// live eventually attaches (no stranded boot waits, no duplicate shells spawned).
// Exhaustive BFS + Tarjan SCC Fairness Liveness + exact SUT conformance driving
// REAL `terminal_plan::plan`!
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum DaemonPhase {
    Connecting,
    Down,
    Live,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum WinPhase {
    Waiting,
    InFlight,
    Live,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct RecoveryState {
    local_ns: DaemonPhase,
    remote_ns: DaemonPhase,
    /// Whether each daemon has already used its single allowed recovery-regime crash/flap
    /// (models "whose daemon eventually stays live").
    local_flapped: bool,
    remote_flapped: bool,
    l1: WinPhase,
    r1: WinPhase,
    /// Compact mirror of `Option<BootPending>` produced by REAL `terminal_plan::plan`.
    boot_active: bool,
    boot_saved_l1: bool,
    boot_shell_decided: bool,
    boot_saved_elsewhere: bool,
    /// Number of initial shells emitted by REAL `terminal_plan::plan`.
    initial_shells: u8,
    /// Whether a saved window has ever started attaching or reached `Live`.
    ever_adopted_saved: bool,
    /// Safety fault latches populated directly from REAL `terminal_plan::plan` outputs.
    spurious_shell_after_adopted: bool,
    dropped_live_saved: bool,
    duplicate_open_l1: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum RecoveryAct {
    LocalGoDown,
    LocalGoLive,
    RemoteGoDown,
    RemoteGoLive,
    AttachL1Done,
    AttachR1Done,
    Idle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoveryPred {
    BothAttachedAndBootDone,
    WaitingForRecovery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoveryLaw {
    LocalRecover,
    RemoteRecover,
    FinishAttachL1,
    FinishAttachR1,
}

struct BootRecoveryModel;

impl BootRecoveryModel {
    fn ns_state(phase: DaemonPhase, id: &str) -> NsState {
        match phase {
            DaemonPhase::Connecting => NsState::Connecting,
            DaemonPhase::Down => NsState::Down("offline".to_owned()),
            DaemonPhase::Live => live_ns(&[id]),
        }
    }

    fn to_boot_pending(s: &RecoveryState) -> Option<BootPending> {
        if !s.boot_active {
            return None;
        }
        let mut saved = HashSet::new();
        if s.boot_saved_l1 {
            saved.insert("l1".to_owned());
        }
        Some(BootPending {
            saved: Some(saved),
            shell_decided: s.boot_shell_decided,
            saved_elsewhere: s.boot_saved_elsewhere,
        })
    }

    fn apply_real_plan(s: &mut RecoveryState) {
        let local = local_target();
        let remote = remote_target();
        let snap = Snapshot {
            version: 2,
            namespaces: BTreeMap::from([
                (local.clone(), Self::ns_state(s.local_ns, "l1")),
                (remote.clone(), Self::ns_state(s.remote_ns, "r1")),
            ]),
        };
        let l1_wait = (s.local_ns == DaemonPhase::Down).then_some("offline");
        let r1_wait = (s.remote_ns == DaemonPhase::Down).then_some("offline");
        let windows = [
            WindowView {
                surface: SurfaceId(1),
                target: &local,
                id: "l1",
                live: s.l1 == WinPhase::Live,
                waiting_why: l1_wait,
                in_flight: s.l1 == WinPhase::InFlight,
                tried_at: None,
                unborn: false,
                live_since: (s.local_ns == DaemonPhase::Live).then_some(2),
            },
            WindowView {
                surface: SurfaceId(2),
                target: &remote,
                id: "r1",
                live: s.r1 == WinPhase::Live,
                waiting_why: r1_wait,
                in_flight: s.r1 == WinPhase::InFlight,
                tried_at: None,
                unborn: false,
                live_since: (s.remote_ns == DaemonPhase::Live).then_some(2),
            },
        ];
        let mut boot = Self::to_boot_pending(s);
        let known: HashSet<String> = ["l1".to_owned()].into();
        let steps = plan(&snap, &local, &windows, &mut boot, Some(&known));
        match boot {
            None => {
                s.boot_active = false;
                s.boot_saved_l1 = false;
                s.boot_shell_decided = false;
                s.boot_saved_elsewhere = false;
            }
            Some(b) => {
                s.boot_active = true;
                s.boot_saved_l1 = b.saved.as_ref().is_some_and(|set| set.contains("l1"));
                s.boot_shell_decided = b.shell_decided;
                s.boot_saved_elsewhere = b.saved_elsewhere;
            }
        }
        for step in steps {
            match step {
                Step::Attach {
                    surface: SurfaceId(1),
                } => {
                    s.l1 = WinPhase::InFlight;
                    s.ever_adopted_saved = true;
                }
                Step::Attach {
                    surface: SurfaceId(2),
                } => {
                    s.r1 = WinPhase::InFlight;
                    s.ever_adopted_saved = true;
                }
                Step::Drop { .. } => s.dropped_live_saved = true,
                Step::Open { id, .. } if id == "l1" => s.duplicate_open_l1 = true,
                Step::SpawnInitial => {
                    if s.ever_adopted_saved {
                        s.spurious_shell_after_adopted = true;
                    }
                    s.initial_shells = s.initial_shells.saturating_add(1);
                }
                Step::Wait { .. }
                | Step::Attach { .. }
                | Step::Respawn { .. }
                | Step::Open { .. } => {}
            }
        }
    }
}

impl Named<RecoveryAct> for BootRecoveryModel {
    fn action_name(&self, a: &RecoveryAct) -> String {
        format!("{a:?}")
    }
}

impl Model<RecoveryState, RecoveryAct> for BootRecoveryModel {
    fn init(&self, out: &mut Vec<RecoveryState>) {
        out.push(RecoveryState {
            local_ns: DaemonPhase::Connecting,
            remote_ns: DaemonPhase::Connecting,
            local_flapped: false,
            remote_flapped: false,
            l1: WinPhase::Waiting,
            r1: WinPhase::Waiting,
            boot_active: true,
            boot_saved_l1: true,
            boot_shell_decided: false,
            boot_saved_elsewhere: true,
            initial_shells: 0,
            ever_adopted_saved: false,
            spurious_shell_after_adopted: false,
            dropped_live_saved: false,
            duplicate_open_l1: false,
        });
    }

    fn actions(&self, s: &RecoveryState, out: &mut Vec<RecoveryAct>) {
        if s.local_ns != DaemonPhase::Down && !s.local_flapped {
            out.push(RecoveryAct::LocalGoDown);
        }
        if s.local_ns != DaemonPhase::Live {
            out.push(RecoveryAct::LocalGoLive);
        }
        if s.remote_ns != DaemonPhase::Down && !s.remote_flapped {
            out.push(RecoveryAct::RemoteGoDown);
        }
        if s.remote_ns != DaemonPhase::Live {
            out.push(RecoveryAct::RemoteGoLive);
        }
        if s.l1 == WinPhase::InFlight && s.local_ns == DaemonPhase::Live {
            out.push(RecoveryAct::AttachL1Done);
        }
        if s.r1 == WinPhase::InFlight && s.remote_ns == DaemonPhase::Live {
            out.push(RecoveryAct::AttachR1Done);
        }
        if s.local_ns == DaemonPhase::Live
            && s.remote_ns == DaemonPhase::Live
            && s.l1 == WinPhase::Live
            && s.r1 == WinPhase::Live
            && !s.boot_active
        {
            out.push(RecoveryAct::Idle);
        }
    }

    fn step(&self, s: &RecoveryState, a: &RecoveryAct) -> Option<RecoveryState> {
        let mut n = *s;
        match *a {
            RecoveryAct::LocalGoDown => {
                if n.local_ns == DaemonPhase::Down || n.local_flapped {
                    return None;
                }
                if n.local_ns == DaemonPhase::Live {
                    n.local_flapped = true;
                }
                n.local_ns = DaemonPhase::Down;
                n.l1 = WinPhase::Waiting;
                Self::apply_real_plan(&mut n);
            }
            RecoveryAct::LocalGoLive => {
                if n.local_ns == DaemonPhase::Live {
                    return None;
                }
                n.local_ns = DaemonPhase::Live;
                Self::apply_real_plan(&mut n);
            }
            RecoveryAct::RemoteGoDown => {
                if n.remote_ns == DaemonPhase::Down || n.remote_flapped {
                    return None;
                }
                if n.remote_ns == DaemonPhase::Live {
                    n.remote_flapped = true;
                }
                n.remote_ns = DaemonPhase::Down;
                n.r1 = WinPhase::Waiting;
                Self::apply_real_plan(&mut n);
            }
            RecoveryAct::RemoteGoLive => {
                if n.remote_ns == DaemonPhase::Live {
                    return None;
                }
                n.remote_ns = DaemonPhase::Live;
                Self::apply_real_plan(&mut n);
            }
            RecoveryAct::AttachL1Done => {
                if n.l1 != WinPhase::InFlight || n.local_ns != DaemonPhase::Live {
                    return None;
                }
                n.l1 = WinPhase::Live;
                n.ever_adopted_saved = true;
                Self::apply_real_plan(&mut n);
            }
            RecoveryAct::AttachR1Done => {
                if n.r1 != WinPhase::InFlight || n.remote_ns != DaemonPhase::Live {
                    return None;
                }
                n.r1 = WinPhase::Live;
                Self::apply_real_plan(&mut n);
            }
            RecoveryAct::Idle => {
                if !(n.local_ns == DaemonPhase::Live
                    && n.remote_ns == DaemonPhase::Live
                    && n.l1 == WinPhase::Live
                    && n.r1 == WinPhase::Live
                    && !n.boot_active)
                {
                    return None;
                }
            }
        }
        Some(n)
    }

    fn check(&self, s: &RecoveryState, out: &mut Vec<FailureId>) {
        if s.dropped_live_saved {
            out.push(FailureId::custom("restore", "dropped_live_saved_terminal"));
        }
        if s.duplicate_open_l1 {
            out.push(FailureId::custom("restore", "duplicate_open_for_saved_l1"));
        }
        if s.initial_shells > 1 {
            out.push(FailureId::custom("restore", "duplicate_initial_shell"));
        }
        if s.spurious_shell_after_adopted {
            out.push(FailureId::custom(
                "restore",
                "spurious_initial_shell_after_saved_adopted",
            ));
        }
    }
}

impl Temporal<RecoveryState, RecoveryAct, RecoveryPred, RecoveryLaw> for BootRecoveryModel {
    fn holds(&self, p: &RecoveryPred, s: &RecoveryState) -> bool {
        match p {
            RecoveryPred::BothAttachedAndBootDone => {
                s.local_ns == DaemonPhase::Live
                    && s.remote_ns == DaemonPhase::Live
                    && s.l1 == WinPhase::Live
                    && s.r1 == WinPhase::Live
                    && !s.boot_active
            }
            RecoveryPred::WaitingForRecovery => s.l1 != WinPhase::Live || s.r1 != WinPhase::Live,
        }
    }

    fn law(&self, a: &RecoveryAct) -> Option<RecoveryLaw> {
        match a {
            RecoveryAct::LocalGoLive => Some(RecoveryLaw::LocalRecover),
            RecoveryAct::RemoteGoLive => Some(RecoveryLaw::RemoteRecover),
            RecoveryAct::AttachL1Done => Some(RecoveryLaw::FinishAttachL1),
            RecoveryAct::AttachR1Done => Some(RecoveryLaw::FinishAttachR1),
            _ => None,
        }
    }

    fn law_bit(&self, l: &RecoveryLaw) -> u8 {
        match l {
            RecoveryLaw::LocalRecover => 0,
            RecoveryLaw::RemoteRecover => 1,
            RecoveryLaw::FinishAttachL1 => 2,
            RecoveryLaw::FinishAttachR1 => 3,
        }
    }

    fn properties(
        &self,
        props: &mut Vec<Property<RecoveryPred>>,
        fair: &mut Vec<Fairness<RecoveryLaw>>,
    ) {
        props.push(Property::LeadsTo {
            trigger: RecoveryPred::WaitingForRecovery,
            response: RecoveryPred::BothAttachedAndBootDone,
        });
        props.push(Property::AlwaysEventually {
            pred: RecoveryPred::BothAttachedAndBootDone,
        });
        fair.push(Fairness::Weak {
            law: RecoveryLaw::LocalRecover,
        });
        fair.push(Fairness::Weak {
            law: RecoveryLaw::RemoteRecover,
        });
        fair.push(Fairness::Weak {
            law: RecoveryLaw::FinishAttachL1,
        });
        fair.push(Fairness::Weak {
            law: RecoveryLaw::FinishAttachR1,
        });
    }
}

/// Real production `Sut` wrapping `StageDriver` (with real `Snapshot`, `HashMap<Ticket, SurfaceId>`,
/// `note_live`, `note_known_local`, `route_done`, `skip_asked`, `settle_asked`, `plan`) checked
/// against every reachable transition of the BFS state space via `Spec::conform`.
struct RealStageBootSut {
    drv: StageDriver,
    local_flapped: bool,
    remote_flapped: bool,
    dropped_live_saved: bool,
    duplicate_open_l1: bool,
}

impl RealStageBootSut {
    fn fresh() -> Self {
        let local = local_target();
        let remote = remote_target();
        let known: HashSet<String> = ["l1".to_owned()].into();
        let drv = StageDriver::new_boot(
            &[(local.clone(), "l1"), (remote.clone(), "r1")],
            true,
            Some(known),
            &[local, remote],
        );
        Self {
            drv,
            local_flapped: false,
            remote_flapped: false,
            dropped_live_saved: false,
            duplicate_open_l1: false,
        }
    }

    fn ns_phase(&self, target: &Target) -> DaemonPhase {
        match self.drv.snapshot.namespaces.get(target) {
            Some(NsState::Live(_)) => DaemonPhase::Live,
            Some(NsState::Down(_)) => DaemonPhase::Down,
            Some(NsState::Connecting) | None => DaemonPhase::Connecting,
        }
    }

    fn win_phase(&self, surface: SurfaceId) -> WinPhase {
        match self.drv.windows.iter().find(|w| w.surface == surface) {
            Some(w) if w.live => WinPhase::Live,
            Some(w) if w.in_flight => WinPhase::InFlight,
            _ => WinPhase::Waiting,
        }
    }

    fn sync_and_record(&mut self) {
        let steps = self.drv.sync().expect("real StageDriver sync");
        for step in steps {
            match step {
                Step::Drop { .. } => self.dropped_live_saved = true,
                Step::Open { id, .. } if id == "l1" => self.duplicate_open_l1 = true,
                _ => {}
            }
        }
    }

    fn drop_tickets_for(&mut self, surface: SurfaceId) {
        self.drv.pending_tickets.retain(|_, &mut s| s != surface);
        if let Some(w) = self.drv.windows.iter_mut().find(|w| w.surface == surface) {
            w.in_flight = false;
            w.live = false;
        }
    }
}

impl Sut<RecoveryState, RecoveryAct> for RealStageBootSut {
    fn reset(&mut self) {
        *self = Self::fresh();
    }

    fn apply(&mut self, action: &RecoveryAct) -> Result<(), Refused> {
        let local = local_target();
        let remote = remote_target();
        let cur = self.observe();
        match *action {
            RecoveryAct::LocalGoDown => {
                if cur.local_ns == DaemonPhase::Down || self.local_flapped {
                    return Err(Refused);
                }
                if cur.local_ns == DaemonPhase::Live {
                    self.local_flapped = true;
                }
                self.drop_tickets_for(SurfaceId(1));
                self.drv
                    .set_namespace(local, NsState::Down("offline".to_owned()));
                self.sync_and_record();
            }
            RecoveryAct::LocalGoLive => {
                if cur.local_ns == DaemonPhase::Live {
                    return Err(Refused);
                }
                self.drv.set_namespace(local, live_ns(&["l1"]));
                self.sync_and_record();
            }
            RecoveryAct::RemoteGoDown => {
                if cur.remote_ns == DaemonPhase::Down || self.remote_flapped {
                    return Err(Refused);
                }
                if cur.remote_ns == DaemonPhase::Live {
                    self.remote_flapped = true;
                }
                self.drop_tickets_for(SurfaceId(2));
                self.drv
                    .set_namespace(remote, NsState::Down("offline".to_owned()));
                self.sync_and_record();
            }
            RecoveryAct::RemoteGoLive => {
                if cur.remote_ns == DaemonPhase::Live {
                    return Err(Refused);
                }
                self.drv.set_namespace(remote, live_ns(&["r1"]));
                self.sync_and_record();
            }
            RecoveryAct::AttachL1Done => {
                if cur.l1 != WinPhase::InFlight || cur.local_ns != DaemonPhase::Live {
                    return Err(Refused);
                }
                let ticket = self
                    .drv
                    .pending_tickets
                    .iter()
                    .find(|(_, &s)| s == SurfaceId(1))
                    .map(|(&t, _)| t)
                    .ok_or(Refused)?;
                self.drv.complete_ticket(ticket, true);
                self.sync_and_record();
            }
            RecoveryAct::AttachR1Done => {
                if cur.r1 != WinPhase::InFlight || cur.remote_ns != DaemonPhase::Live {
                    return Err(Refused);
                }
                let ticket = self
                    .drv
                    .pending_tickets
                    .iter()
                    .find(|(_, &s)| s == SurfaceId(2))
                    .map(|(&t, _)| t)
                    .ok_or(Refused)?;
                self.drv.complete_ticket(ticket, true);
                self.sync_and_record();
            }
            RecoveryAct::Idle => {
                if !(cur.local_ns == DaemonPhase::Live
                    && cur.remote_ns == DaemonPhase::Live
                    && cur.l1 == WinPhase::Live
                    && cur.r1 == WinPhase::Live
                    && !cur.boot_active)
                {
                    return Err(Refused);
                }
            }
        }
        Ok(())
    }

    fn observe(&self) -> RecoveryState {
        let local = local_target();
        let remote = remote_target();
        let (boot_active, boot_saved_l1, boot_shell_decided, boot_saved_elsewhere) =
            match &self.drv.boot {
                None => (false, false, false, false),
                Some(b) => (
                    true,
                    b.saved.as_ref().is_some_and(|s| s.contains("l1")),
                    b.shell_decided,
                    b.saved_elsewhere,
                ),
            };
        RecoveryState {
            local_ns: self.ns_phase(&local),
            remote_ns: self.ns_phase(&remote),
            local_flapped: self.local_flapped,
            remote_flapped: self.remote_flapped,
            l1: self.win_phase(SurfaceId(1)),
            r1: self.win_phase(SurfaceId(2)),
            boot_active,
            boot_saved_l1,
            boot_shell_decided,
            boot_saved_elsewhere,
            initial_shells: self.drv.initial_shells_spawned as u8,
            ever_adopted_saved: self.drv.ever_adopted_saved,
            spurious_shell_after_adopted: self.drv.spurious_shell_after_saved,
            dropped_live_saved: self.dropped_live_saved,
            duplicate_open_l1: self.duplicate_open_l1,
        }
    }
}

/// Promise: under fair daemon recovery, every saved terminal whose daemon stays live eventually
/// attaches with no stranded boot waits and no duplicate or spurious initial shells.
///
/// Method: exhaustive BFS state-space exploration + iterative Tarjan SCC liveness under weak
/// fairness + exact `Sut` conformance directly driving real production `terminal_plan` functions.
#[test]
fn under_fair_daemon_recovery_every_saved_terminal_whose_daemon_stays_live_eventually_attaches() {
    let model = spec(BootRecoveryModel);
    let space = model.explore(&ExploreOptions {
        name: "boot_recovery_bfs".to_owned(),
        deadlock: true,
        ..ExploreOptions::default()
    });
    assert!(space.is_exhausted());
    assert!(
        space.states_len() >= 30,
        "boot recovery space too small: {}",
        space.states_len()
    );

    model.liveness(
        &space,
        &LivenessOptions {
            name: "boot_recovery_liveness".to_owned(),
        },
    );

    let mut sut = RealStageBootSut::fresh();
    model.conform(
        &space,
        &mut sut,
        &ConformOptions {
            name: "boot_recovery_real_sut_conform".to_owned(),
            ..ConformOptions::default()
        },
    );
}

// =============================================================================
// Promise 3: A terminal closed by the user while its daemon is down stays closed
// when the daemon returns, and a daemon crash/return reattaches live windows in
// place.
// =============================================================================

fn run_close_and_reattach_trial(tape: &mut Tape, reach: &mut ReachTracker) {
    let local = local_target();
    let remote = remote_target();

    let include_known_local = tape.pick(2) != 0;
    let saved_known = include_known_local.then(|| {
        ["l1".to_owned(), "l2".to_owned()]
            .into_iter()
            .collect::<HashSet<_>>()
    });
    let mut drv = StageDriver::new_boot(
        &[
            (local.clone(), "l1"),
            (local.clone(), "l2"),
            (remote.clone(), "r1"),
            (remote.clone(), "r2"),
        ],
        true,
        saved_known,
        &[local.clone(), remote.clone()],
    );

    let mut local_daemon_terms: BTreeSet<String> = ["l1".to_owned(), "l2".to_owned()].into();
    let mut remote_daemon_terms: BTreeSet<String> = ["r1".to_owned(), "r2".to_owned()].into();
    let mut local_up = false;
    let mut remote_up = false;
    let mut user_closed: BTreeSet<(Target, String)> = BTreeSet::new();
    // Live windows whose original `SurfaceId` must survive a daemon crash/return in place.
    let mut expected_live_surface: BTreeMap<(Target, String), SurfaceId> = BTreeMap::new();

    let steps = tape.uint_span(4, 24) as usize;
    for _ in 0..steps {
        let op = tape.uint_span(0, 7);
        match op {
            // 0: Toggle local daemon Down <-> Live.
            0 => {
                if local_up {
                    local_up = false;
                    // Optionally exit l2 while down.
                    if local_daemon_terms.contains("l2") && tape.pick(2) != 0 {
                        local_daemon_terms.remove("l2");
                    }
                    drv.trace.push("local_down".to_owned());
                    drv.set_namespace(local.clone(), NsState::Down("daemon lost".to_owned()));
                } else {
                    local_up = true;
                    drv.trace
                        .push(format!("local_live({local_daemon_terms:?})"));
                    drv.set_namespace(local.clone(), live_ns_owned(&local_daemon_terms));
                }
            }
            // 1: Toggle remote daemon Down <-> Live.
            1 => {
                if remote_up {
                    remote_up = false;
                    if remote_daemon_terms.contains("r2") && tape.pick(2) != 0 {
                        remote_daemon_terms.remove("r2");
                    }
                    drv.trace.push("remote_down".to_owned());
                    drv.set_namespace(remote.clone(), NsState::Down("link lost".to_owned()));
                } else {
                    remote_up = true;
                    drv.trace
                        .push(format!("remote_live({remote_daemon_terms:?})"));
                    drv.set_namespace(remote.clone(), live_ns_owned(&remote_daemon_terms));
                }
            }
            // 2: User closes an open/waiting window (possibly while its daemon is Down or during boot!).
            2 => {
                if !drv.windows.is_empty() {
                    let idx = tape.uint_span(0, (drv.windows.len() - 1) as u64) as usize;
                    let w = &drv.windows[idx];
                    let target = w.target.clone();
                    let id = w.id.clone();
                    let sid = w.surface;
                    let is_down =
                        matches!(drv.snapshot.namespaces.get(&target), Some(NsState::Down(_)));
                    let in_boot = drv.boot.is_some();
                    if is_down {
                        if target == local {
                            if in_boot {
                                reach.reachable("closed_local_saved_at_boot_while_down");
                            } else {
                                reach.reachable("closed_local_post_boot_while_down");
                            }
                        } else {
                            reach.reachable("closed_remote_while_down");
                        }
                    }
                    drv.trace.push(format!(
                        "user_close({sid:?}, {target:?}/{id}, down={is_down})"
                    ));
                    drv.close_window(sid);
                    user_closed.insert((target.clone(), id.clone()));
                    expected_live_surface.remove(&(target, id));
                }
            }
            // 3: Complete an in-flight ticket (including late tickets for user-closed windows!).
            3 => {
                let mut tickets: Vec<Ticket> = drv.pending_tickets.keys().copied().collect();
                tickets.sort();
                if !tickets.is_empty() {
                    let idx = tape.uint_span(0, (tickets.len() - 1) as u64) as usize;
                    let ticket = tickets[idx];
                    let target_sid = drv.pending_tickets[&ticket];
                    let was_open = drv.windows.iter().any(|w| w.surface == target_sid);
                    let routed = drv.complete_ticket(ticket, true);
                    if !was_open {
                        if routed.is_some() {
                            tape.show(
                                "error",
                                format!("route_done routed late ticket {ticket:?} to closed surface {target_sid:?}"),
                            );
                            reach.always("late_ticket_never_routes_to_closed", false);
                            return;
                        }
                        reach.reachable("late_ticket_discarded_for_closed_window");
                    } else if let Some(sid) = routed {
                        if let Some(w) = drv.windows.iter().find(|w| w.surface == sid) {
                            let key = (w.target.clone(), w.id.clone());
                            if let Some(&prev_sid) = expected_live_surface.get(&key) {
                                if prev_sid != sid {
                                    tape.show(
                                        "error",
                                        format!("reattached {key:?} on new surface {sid:?} != {prev_sid:?}"),
                                    );
                                    reach.always("reattached_in_place_same_surface", false);
                                    return;
                                }
                                if w.target == local {
                                    reach.reachable("crashed_live_local_reattached_in_place");
                                } else {
                                    reach.reachable("crashed_live_remote_reattached_in_place");
                                }
                            } else {
                                expected_live_surface.insert(key, sid);
                            }
                        }
                    }
                }
            }
            // 4: Stage spawns a local terminal ("spawned-x"), user closes its window before termd lists it.
            4 if local_up && !local_daemon_terms.contains("spawned-x") => {
                drv.asked.insert("spawned-x".to_owned());
                user_closed.insert((local.clone(), "spawned-x".to_owned()));
                local_daemon_terms.insert("spawned-x".to_owned());
                drv.trace.push("spawn_then_close_before_listed".to_owned());
                drv.set_namespace(local.clone(), live_ns_owned(&local_daemon_terms));
                reach.reachable("closed_in_flight_spawn_stayed_closed");
            }
            // 5..=7: Sync idempotence / daemon down initial state.
            _ => {
                if !local_up
                    && matches!(
                        drv.snapshot.namespaces.get(&local),
                        Some(NsState::Connecting)
                    )
                {
                    drv.trace.push("local_initial_down".to_owned());
                    drv.set_namespace(local.clone(), NsState::Down("not running".to_owned()));
                }
            }
        }

        let steps_out = match drv.sync() {
            Ok(s) => s,
            Err(err) => {
                tape.show("error", &err);
                reach.always("closed_stays_closed", false);
                return;
            }
        };

        for step in &steps_out {
            if let Step::Drop { surface } = step {
                // Only terminals that actually exited from their live daemon may be dropped.
                if let Some((key, _)) = expected_live_surface
                    .iter()
                    .find(|(_, &s)| s == *surface)
                    .map(|(k, s)| (k.clone(), *s))
                {
                    let still_on_daemon = if key.0 == local {
                        local_daemon_terms.contains(&key.1)
                    } else {
                        remote_daemon_terms.contains(&key.1)
                    };
                    if still_on_daemon {
                        tape.show(
                            "error",
                            format!("dropped live window {key:?} ({surface:?}) even though daemon still lists it!"),
                        );
                        reach.always("reattached_in_place_same_surface", false);
                        return;
                    }
                    expected_live_surface.remove(&key);
                }
                reach.reachable("exited_while_down_dropped_on_return");
            }
        }

        // Core Promise 3 check: NO user-closed `(target, id)` may EVER reappear in `drv.windows`!
        for w in &drv.windows {
            let key = (w.target.clone(), w.id.clone());
            if user_closed.contains(&key) {
                tape.show(
                    "error",
                    format!(
                        "user-closed terminal {key:?} was resurrected as {:?}!\ntrace: {:?}",
                        w.surface, drv.trace
                    ),
                );
                reach.always("closed_stays_closed", false);
                return;
            }
        }
    }

    reach.always("closed_stays_closed", true);
    reach.always("late_ticket_never_routes_to_closed", true);
    reach.always("reattached_in_place_same_surface", true);
}

/// Promise: a terminal closed by the user while its daemon is down (either during boot or after
/// boot, local or remote) stays closed when the daemon returns, late tickets for closed windows
/// are discarded, and a daemon crash/return reattaches still-open live windows in place under the
/// same `SurfaceId`.
///
/// Method: ShortLex-shrinking `glyph_verify::Tape` PBT + `ReachTracker` driving real production
/// `terminal_plan::plan`, `note_known_local`, `note_live`, `route_done`, `skip_asked`, and
/// `settle_asked` across 600 trials.
#[test]
fn closed_terminals_stay_closed_when_daemon_returns_and_crashed_live_windows_reattach_in_place() {
    let mut template = ReachTracker::new();
    for name in [
        "closed_local_saved_at_boot_while_down",
        "closed_local_post_boot_while_down",
        "closed_remote_while_down",
        "late_ticket_discarded_for_closed_window",
        "crashed_live_local_reattached_in_place",
        "crashed_live_remote_reattached_in_place",
        "exited_while_down_dropped_on_return",
        "closed_in_flight_spawn_stayed_closed",
    ] {
        template.expect(ReachKind::Reachable, name);
    }

    let outcome = simulate(
        &TrialOptions {
            name: "close_and_reattach".to_owned(),
            seed: 0x6193_2026_u64,
            trials: 600,
            shrink_replays: 512,
            ..TrialOptions::default()
        },
        &template,
        run_close_and_reattach_trial,
    );
    if let Proof::Violated {
        detail,
        witness: Witness::Tape(tw),
        ..
    } = &outcome.verdict
    {
        panic!(
            "Promise 3 violated: {detail}\n  token: {}\n  notes: {:#?}",
            tw.token, tw.notes
        );
    }
    outcome.verdict.assert_ok();
}

// =============================================================================
// Promise 4: Adopting a local terminal while other groups are still connecting
// latches `shell_decided`, so a later local flap down or empty re-list never
// emits a spurious `SpawnInitial`.
// =============================================================================

/// Promise: once `plan` adopts a local terminal while `saved_elsewhere` is still waiting on other
/// groups (including the `saved: None` path where no pre-opened local waiting window exists yet),
/// `boot.shell_decided` is latched immediately so neither a subsequent local daemon flap down nor
/// an empty local re-list emits a spurious `Step::SpawnInitial` when the other groups finish.
#[test]
fn local_adoption_while_other_groups_connect_latches_shell_decided_against_later_flap_or_empty() {
    let local = local_target();
    let remote = remote_target();
    let windows = [WindowView {
        surface: SurfaceId(1),
        target: &remote,
        id: "r1",
        live: false,
        waiting_why: Some("connecting"),
        in_flight: false,
        tried_at: None,
        unborn: false,
        live_since: None,
    }];
    let mut boot = Some(BootPending {
        saved: None,
        shell_decided: false,
        saved_elsewhere: true,
    });

    // Step 1: local answers live with `l1` while remote is still connecting -> adopts `l1` via
    // `Step::Open` and must latch `shell_decided = true` immediately.
    let s1 = Snapshot {
        version: 2,
        namespaces: BTreeMap::from([
            (local.clone(), live_ns(&["l1"])),
            (remote.clone(), NsState::Connecting),
        ]),
    };
    let steps1 = plan(&s1, &local, &windows, &mut boot, None);
    assert_eq!(
        steps1,
        vec![Step::Open {
            id: "l1".to_owned(),
            new: false,
        }]
    );
    let pending = boot.as_ref().expect("still waiting on remote group");
    assert!(
        pending.shell_decided,
        "local adoption must latch shell_decided = true while saved_elsewhere is pending"
    );
    assert!(pending.saved_elsewhere);
    assert_eq!(pending.saved, Some(HashSet::new()));

    // Step 2a: local flaps Down and remote answers Down (no local window attached) -> must NOT
    // emit `Step::SpawnInitial`.
    let mut boot_down = boot.clone();
    let s2_down = Snapshot {
        version: 3,
        namespaces: BTreeMap::from([
            (local.clone(), NsState::Down("daemon lost".to_owned())),
            (remote.clone(), NsState::Down("offline".to_owned())),
        ]),
    };
    let steps_down = plan(&s2_down, &local, &windows, &mut boot_down, None);
    assert!(
        !steps_down.contains(&Step::SpawnInitial),
        "must not emit SpawnInitial after prior local adoption when local goes down: {steps_down:?}"
    );

    // Step 2b: local re-lists empty (`l1` exited) and remote answers empty -> must NOT emit
    // `Step::SpawnInitial`.
    let mut boot_empty = boot;
    let s2_empty = Snapshot {
        version: 3,
        namespaces: BTreeMap::from([
            (local.clone(), live_ns(&[])),
            (remote.clone(), live_ns(&[])),
        ]),
    };
    let steps_empty = plan(&s2_empty, &local, &windows, &mut boot_empty, None);
    assert_eq!(
        steps_empty,
        vec![Step::Drop {
            surface: SurfaceId(1),
        }],
        "must not emit SpawnInitial after prior local adoption when local re-lists empty"
    );
    assert!(boot_empty.is_none());
}

// =============================================================================
// Promise 5: A saved local terminal whose waiting window the user closed before
// the daemon answered is NOT counted as locally adopted while other groups still
// connect, and closing all waiting saved windows intentionally stays closed when
// the terminal remains live.
// =============================================================================

/// Promise: when a saved layout has a local terminal whose waiting window was closed by the user
/// before the daemon answered, `plan` does not treat that closed terminal as `adopted_local` (so
/// `shell_decided` stays `false` while other groups connect, allowing `SpawnInitial` if all
/// groups subsequently go down or empty); meanwhile, if the closed terminal stays live on local,
/// it intentionally stays closed with no `Step::Open` and no `Step::SpawnInitial`.
#[test]
fn closed_waiting_local_window_is_not_counted_as_adopted_local_while_other_groups_connect() {
    let local = local_target();
    let remote = remote_target();
    let known: HashSet<String> = ["l1".to_owned()].into();
    // User closed `l1`'s waiting window before either daemon answered; only remote `r1` remains.
    let windows = [WindowView {
        surface: SurfaceId(2),
        target: &remote,
        id: "r1",
        live: false,
        waiting_why: Some("connecting"),
        in_flight: false,
        tried_at: None,
        unborn: false,
        live_since: None,
    }];
    let mut boot = Some(BootPending {
        saved: Some(["l1".to_owned()].into()),
        shell_decided: false,
        saved_elsewhere: true,
    });

    // Step 1: local lists `l1`, but no waiting local window matches `l1`. `plan` must neither
    // reopen `l1` nor latch `shell_decided = true`.
    let s1 = Snapshot {
        version: 2,
        namespaces: BTreeMap::from([
            (local.clone(), live_ns(&["l1"])),
            (remote.clone(), NsState::Connecting),
        ]),
    };
    let steps1 = plan(&s1, &local, &windows, &mut boot, Some(&known));
    assert!(
        steps1.is_empty(),
        "user-closed waiting saved window must not reopen: {steps1:?}"
    );
    let pending = boot.as_ref().expect("still waiting on remote group");
    assert!(
        !pending.shell_decided,
        "adopted_local must be false when no waiting local window matches saved id `l1`"
    );
    assert!(pending.saved_elsewhere);
    assert_eq!(pending.saved, Some(HashSet::new()));

    // Step 2a: local then goes Down and remote answers Down -> nothing was ever adopted and no
    // daemon is live, so Stage must still spawn an initial shell.
    let mut boot_down = boot.clone();
    let s2_down = Snapshot {
        version: 3,
        namespaces: BTreeMap::from([
            (local.clone(), NsState::Down("daemon lost".to_owned())),
            (remote.clone(), NsState::Down("offline".to_owned())),
        ]),
    };
    let steps_down = plan(&s2_down, &local, &windows, &mut boot_down, Some(&known));
    assert!(
        steps_down.contains(&Step::SpawnInitial),
        "must still emit SpawnInitial when no window was adopted and both daemons go down: {steps_down:?}"
    );

    // Step 2b: `l1` exits so local re-lists empty and remote answers empty -> nothing is live
    // anywhere and nothing was adopted, so Stage spawns an initial shell.
    let mut boot_empty = boot.clone();
    let s2_empty = Snapshot {
        version: 3,
        namespaces: BTreeMap::from([
            (local.clone(), live_ns(&[])),
            (remote.clone(), live_ns(&[])),
        ]),
    };
    let steps_empty = plan(&s2_empty, &local, &windows, &mut boot_empty, Some(&known));
    assert_eq!(
        steps_empty,
        vec![
            Step::SpawnInitial,
            Step::Drop {
                surface: SurfaceId(2),
            },
        ]
    );
    assert!(boot_empty.is_none());

    // Step 2c: by contrast, if `l1` stays live on local while remote answers empty, `l1` was
    // closed by the user and intentionally stays hidden/closed with no `SpawnInitial`.
    let mut boot_stays_closed = boot;
    let s2_stays_closed = Snapshot {
        version: 3,
        namespaces: BTreeMap::from([
            (local.clone(), live_ns(&["l1"])),
            (remote.clone(), live_ns(&[])),
        ]),
    };
    let steps_stays_closed = plan(
        &s2_stays_closed,
        &local,
        &windows,
        &mut boot_stays_closed,
        Some(&known),
    );
    assert_eq!(
        steps_stays_closed,
        vec![Step::Drop {
            surface: SurfaceId(2),
        }]
    );
    assert!(boot_stays_closed.is_none());

    // Step 3: single-group saved layout where the user closed every waiting saved window before
    // the local daemon answered -> intentionally stays closed (no `Open`, no `SpawnInitial`).
    let mut single_boot = Some(BootPending {
        saved: Some(["l1".to_owned()].into()),
        shell_decided: false,
        saved_elsewhere: false,
    });
    let s_single = Snapshot {
        version: 2,
        namespaces: BTreeMap::from([(local.clone(), live_ns(&["l1"]))]),
    };
    assert!(plan(&s_single, &local, &[], &mut single_boot, Some(&known)).is_empty());
    assert!(single_boot.is_none());
}
