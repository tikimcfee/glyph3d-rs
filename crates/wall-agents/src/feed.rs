//! The worker's feed: demand from the window, the model's effects as `control.sock` requests,
//! bus events, and the snapshot published back to the window.

use std::time::SystemTime;

use agent_manager_core::follow::{BusLine, Follow, HostRead, ItemKind, ViewRead};
use agent_manager_core::state::Effect as ModelEffect;
use agent_manager_core::tasks::TaskLine;
use agent_manager_core::Slice;
use agent_wire::is_all_slices;
use agent_wire::ControlEvent;

use crate::projection::{
    local_host_of, local_sessions, project_agent_offers, project_fleet_panel_data,
    view_to_bus_snapshot, view_to_fleet_work,
};
use crate::worker::{Demand, Pending, WorkerEvent, WorkerState};
use crate::{BusAgentChange, BusHostAlive};
use agent_wire::OP_VIEW;

impl WorkerState {
    // ── Demand ───────────────────────────────────────────────────────────────

    pub(crate) fn handle_demand(&mut self, d: Demand) {
        self.active_demand_seq = d.seq;
        let fresh_on_visible = d.visible_gen != self.active_visible_gen;
        self.active_visible_gen = d.visible_gen;

        if !d.want_fleet {
            if self.active_want_fleet {
                self.deactivate(true);
            } else {
                self.stop_followers();
            }
            return;
        }

        if !self.active_want_fleet {
            self.activate(d);
            return;
        }

        let sessions_changed = d.want_sessions != self.active_want_sessions;
        let work_changed = d.want_work != self.active_want_work;
        let tab_changed = d.wanted_tab_slice != self.active_tab_slice;
        if !(sessions_changed || work_changed || tab_changed || fresh_on_visible) {
            return;
        }
        let prev_tab = self.active_tab_slice;
        self.active_want_sessions = d.want_sessions;
        self.active_want_work = d.want_work;
        self.active_tab_slice = d.wanted_tab_slice;
        if work_changed {
            // A late pre-unwant read or an agents-only publish must not clear `stale` early.
            self.work_want_gen = self.work_want_gen.wrapping_add(1);
            self.work_fresh = false;
            if !d.want_work {
                self.loaded_slices.remove(&Slice::Tasks);
            }
        }
        if tab_changed {
            if self.active_tab_slice != Some(Slice::Friction) {
                self.pending_friction_refresh = false;
            }
            if let Some(old) = prev_tab {
                if old != Slice::Sessions || !d.want_sessions {
                    self.loaded_slices.remove(&old);
                }
            }
        }
        let mut emit_cached_sessions = false;
        if sessions_changed {
            self.last_sessions = None;
            if !d.want_sessions {
                self.pending_restart_follows = false;
                self.stop_followers();
                if self.active_tab_slice != Some(Slice::Sessions) {
                    self.loaded_slices.remove(&Slice::Sessions);
                    self.sessions_loaded = false;
                }
            } else {
                self.pending_restart_follows = true;
                if !fresh_on_visible && self.loaded_slices.contains(&Slice::Sessions) {
                    self.sessions_loaded = true;
                    emit_cached_sessions = true;
                } else {
                    self.sessions_loaded = false;
                }
            }
        }
        if fresh_on_visible && d.want_sessions {
            self.pending_restart_follows = true;
        }
        let desired = self.desired_slices();
        let eff = if fresh_on_visible {
            let _ = self.model.set_wanted_slices(desired.clone());
            ModelEffect::Refresh {
                slices: desired,
                fresh: true,
            }
        } else {
            self.model.set_wanted_slices(desired)
        };
        self.dispatch_effect(eff);
        if ((work_changed && !d.want_work) || tab_changed)
            && self.model.has_view
            && self.publish_snapshot(false)
        {
            (self.wake)();
        }
        if emit_cached_sessions {
            self.emit_sessions(true);
        }
    }

    fn activate(&mut self, d: Demand) {
        self.active_want_fleet = true;
        self.active_want_sessions = d.want_sessions;
        self.active_want_work = d.want_work;
        self.active_tab_slice = d.wanted_tab_slice;
        self.loaded_slices.clear();
        self.view_fresh_gen = self.view_fresh_gen.wrapping_add(1);
        self.view_fresh = false;
        self.work_want_gen = self.work_want_gen.wrapping_add(1);
        self.work_fresh = false;
        self.session_gen = self.session_gen.wrapping_add(1);
        self.snap_gen = 0;
        self.last_published_snapshot = None;
        self.last_published_work = None;
        self.last_published_panel_data = None;
        self.sessions_loaded = false;
        self.last_sessions = None;
        self.pending_restart_follows = d.want_sessions;
        self.pending_friction_refresh = false;
        let _ = self.model.set_wanted_slices(self.desired_slices());
        {
            let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
            state.active = true;
            state.session_gen = self.session_gen;
            state.has_fresh_snapshot = false;
            state.error = None;
            state.down_since = None;
            state.change_seq = state.change_seq.wrapping_add(1);
        }
        // Following starts now. A new subscription's `connected` event reads every wanted slice
        // (the bus sends one on subscribing, and after every reconnect); a connection still
        // subscribed from before reads now.
        let start = self.model.start_follow();
        if self.hello.is_some() {
            let hosts = self.opts.host_filter.hosts(&self.local_host);
            let _ = self.model.set_hosts(hosts);
            let subscribed_now = self
                .bus
                .as_ref()
                .is_some_and(|bus| bus.subscribe(self.model.follow_hosts()));
            if !subscribed_now {
                self.dispatch_effect(start);
            }
        } else {
            let why = if self.bus.is_some() {
                "the local bus (control.sock) is not connected"
            } else {
                "this wall has no bus connection (no control.sock)"
            };
            self.record_bus_outage(why.to_string());
        }
    }

    /// Stops following: the model stops, the subscription ends, followers stop, and the window is
    /// told the feed is idle. Answers still in flight are applied to the (non-following) model
    /// when they arrive and start nothing.
    pub(crate) fn deactivate(&mut self, wake_ui: bool) {
        self.active_want_fleet = false;
        self.active_want_sessions = false;
        self.active_want_work = false;
        self.active_tab_slice = None;
        self.loaded_slices.clear();
        self.pending_detail_item = None;
        self.pending_friction_refresh = false;
        self.view_fresh_gen = self.view_fresh_gen.wrapping_add(1);
        self.view_fresh = false;
        self.work_known = false;
        self.work_want_gen = self.work_want_gen.wrapping_add(1);
        self.work_fresh = false;
        self.last_published_work = None;
        self.last_published_panel_data = None;
        self.sessions_loaded = false;
        self.last_sessions = None;
        self.pending_restart_follows = false;
        self.model.stop_follow();
        self.model.load_error = None;
        // Events stop (or, on a bus without `events_unsubscribe`, are ignored while inactive).
        // Not when stopping: the connection is closing anyway, and a wedged bus would hold the
        // write.
        if wake_ui {
            if let Some(bus) = &self.bus {
                bus.unsubscribe();
            }
        }
        self.stop_followers();
        {
            let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
            state.active = false;
            state.has_fresh_snapshot = false;
            state.view = None;
            state.view_healthy = false;
            state.work_stale = true;
            state.loaded_slices.clear();
            state.in_flight_reads = 0;
            state.change_seq = state.change_seq.wrapping_add(1);
        }
        self.sync_reads_state();
        if wake_ui {
            (self.wake)();
        }
    }

    pub(crate) fn stop_followers(&self) {
        let drained: Vec<_> = self
            .followers
            .lock()
            .expect("agents followers mutex poisoned")
            .drain()
            .map(|(_, f)| f)
            .collect();
        for f in &drained {
            f.stop();
        }
    }

    // ── Effects ──────────────────────────────────────────────────────────────

    pub(crate) fn dispatch_effect(&mut self, effect: ModelEffect) {
        if !self.active_want_fleet {
            return;
        }
        match effect {
            // The model's own `Run` jobs belong to its CLI runner; the wall runs actions itself.
            ModelEffect::None | ModelEffect::Run(_) => {}
            ModelEffect::Refresh { slices, fresh } => {
                if let Some(read) = self.model.begin_refresh_with(&slices, fresh) {
                    self.read_view(read);
                }
            }
            ModelEffect::ReadHosts(reads) => {
                for read in reads {
                    self.read_host(read);
                }
            }
            ModelEffect::ReadItems(reads) => {
                for read in reads {
                    let rpc = read.to_rpc();
                    self.request(
                        rpc.target.as_str(),
                        rpc.op,
                        rpc.payload,
                        Pending::Item { read },
                    );
                }
            }
            ModelEffect::RestartFollow { hosts } => {
                if let Some(bus) = &self.bus {
                    // A new filter's `connected` event reads what it now covers.
                    let _ = bus.subscribe(hosts);
                }
            }
            ModelEffect::Batch(effects) => {
                for eff in effects {
                    self.dispatch_effect(eff);
                }
            }
        }
        self.sync_reads_state();
    }

    fn read_view(&mut self, read: ViewRead) {
        let payload = self.view_payload(&read.slices, read.fresh, true, None);
        let pending = Pending::Full {
            read,
            view_fresh_gen: self.view_fresh_gen,
            work_want_gen: self.work_want_gen,
        };
        self.request("", OP_VIEW, payload, pending);
    }

    fn read_host(&mut self, read: HostRead) {
        let payload = self.view_payload(
            &read.slices,
            read.fresh,
            read.departed,
            Some(vec![read.host.clone()]),
        );
        self.request("", OP_VIEW, payload, Pending::Host { read });
    }

    /// Request a fresh read of `Slice::Friction` if it is currently wanted, queueing it in
    /// `pending_friction_refresh` when a full read is already in flight so back-to-back
    /// `changed{tasks}` events or simultaneous `Tasks`+`Friction` refreshes are never dropped.
    fn request_friction_refresh(&mut self) {
        if !self.active_want_fleet || !self.desired_slices().contains(&Slice::Friction) {
            self.pending_friction_refresh = false;
            return;
        }
        if let Some(read) = self.model.begin_refresh_with(&[Slice::Friction], true) {
            self.pending_friction_refresh = false;
            self.read_view(read);
            self.sync_reads_state();
        } else {
            self.pending_friction_refresh = true;
        }
    }

    pub(crate) fn refresh_after_action(&mut self, refresh_slices: Vec<Slice>) {
        if !self.active_want_fleet || refresh_slices.is_empty() {
            return;
        }
        let wanted = self.desired_slices();
        let slices: Vec<Slice> = refresh_slices
            .into_iter()
            .filter(|s| wanted.contains(s))
            .collect();
        if !slices.is_empty() {
            self.dispatch_effect(ModelEffect::Refresh {
                slices,
                fresh: true,
            });
        }
    }

    pub(crate) fn flush_pending_detail_item(&mut self) {
        let Some((kind, id)) = self.pending_detail_item.clone() else {
            return;
        };
        if !self.active_want_fleet {
            return;
        }
        let eff = match kind {
            ItemKind::Task => {
                if self.model.task_details.contains_key(&id) {
                    self.pending_detail_item = None;
                    return;
                }
                let Some(i) = self.model.task_lines.iter().position(|line| {
                    matches!(line, TaskLine::Item { index } if self.model.view.tasks.get(*index).is_some_and(|t| t.id == id))
                }) else {
                    return;
                };
                self.pending_detail_item = None;
                self.model.select_task_line(i)
            }
        };
        self.dispatch_effect(eff);
    }

    // ── Events ───────────────────────────────────────────────────────────────

    /// Bus events were dropped for coming faster than the worker handled them: read every
    /// wanted slice afresh, as a new subscription does.
    pub(crate) fn resync_after_dropped_events(&mut self) {
        log::warn!("agents feed: too many bus events queued; dropped them and reading afresh");
        if !self.active_want_fleet {
            return;
        }
        self.view_fresh_gen = self.view_fresh_gen.wrapping_add(1);
        self.view_fresh = false;
        let eff = self.model.on_bus(&BusLine::Connected);
        self.dispatch_effect(eff);
    }

    pub(crate) fn on_event(&mut self, ev: &ControlEvent) {
        let Some(line) = BusLine::from_kinded(&ev.event) else {
            return;
        };
        let eff = self.model.on_bus_at(&line, &ev.bus_instance, ev.host_ver);
        match &line {
            BusLine::Waiting => {
                self.view_fresh_gen = self.view_fresh_gen.wrapping_add(1);
                self.view_fresh = false;
                self.work_want_gen = self.work_want_gen.wrapping_add(1);
                self.work_fresh = false;
                self.pending_friction_refresh = false;
            }
            BusLine::Connected => {
                // A (re)connected subscription: what changed meanwhile is unknown, so only the
                // read this event starts can mark the view fresh.
                self.view_fresh_gen = self.view_fresh_gen.wrapping_add(1);
                self.view_fresh = false;
                self.pending_friction_refresh = false;
            }
            _ => {}
        }
        // Follow-up reads go out before waiters see the event, so `in_flight_reads` already
        // counts them.
        self.dispatch_effect(eff);
        // Friction records are hub reports in the task store (schema v3): every report write
        // says `changed{tasks}` and never `changed{friction}`, and the model refreshes only
        // `Slice::Tasks` on it. The Friction tab reads the compat friction slice, so it is
        // read again here while it is wanted (queued if a full read is already in flight).
        if matches!(&line, BusLine::Changed { what, .. } if what == "tasks") {
            self.request_friction_refresh();
        }

        let mut should_wake = self.drain_model_messages();
        let local_host = self.effective_local_host();
        match &line {
            BusLine::Agent {
                host,
                agent,
                change,
                reason,
            } if self.opts.host_filter.includes(host, &local_host) => {
                push_bounded(
                    &mut self
                        .feed_state
                        .lock()
                        .expect("feed state mutex poisoned")
                        .pending_agent_changes,
                    [BusAgentChange {
                        host: host.clone(),
                        agent: agent.clone(),
                        change: change.clone(),
                        reason: reason.clone(),
                    }],
                );
                should_wake = true;
            }
            BusLine::Alive { host, up } if self.opts.host_filter.includes(host, &local_host) => {
                if *up {
                    // A host coming back: its sessions are worth re-following.
                    self.pending_restart_follows |= self.active_want_sessions;
                }
                push_bounded(
                    &mut self
                        .feed_state
                        .lock()
                        .expect("feed state mutex poisoned")
                        .pending_host_alive,
                    [BusHostAlive {
                        host: host.clone(),
                        up: *up,
                    }],
                );
                should_wake = true;
            }
            _ => {}
        }
        match &line {
            BusLine::Waiting => {
                self.record_bus_outage("waiting for the agent bus".to_string());
            }
            BusLine::Connected => {
                self.feed_state
                    .lock()
                    .expect("feed state mutex poisoned")
                    .pending_bus_connected = true;
                should_wake = true;
            }
            BusLine::Status(_)
            | BusLine::Agent { .. }
            | BusLine::Alive { .. }
            | BusLine::Message(_) => {
                if self.model.has_view {
                    should_wake |= self.publish_snapshot(false);
                }
                if self.sessions_loaded {
                    should_wake |= self.emit_sessions(false);
                }
            }
            BusLine::Session { .. } | BusLine::Changed { .. } => {
                if self.sessions_loaded {
                    should_wake |= self.emit_sessions(false);
                }
            }
        }
        if should_wake {
            (self.wake)();
        }
    }

    // ── Read completions ─────────────────────────────────────────────────────

    pub(crate) fn after_full_read(
        &mut self,
        read: &ViewRead,
        ok: bool,
        eff: ModelEffect,
        view_fresh_gen: u64,
        work_want_gen: u64,
    ) {
        let had_sessions = is_all_slices(&read.slices) || read.slices.contains(&Slice::Sessions);
        let had_work = is_all_slices(&read.slices) || read.slices.contains(&Slice::Tasks);
        if !ok {
            self.view_fresh = false;
            self.pending_friction_refresh = false;
            if had_work {
                self.work_fresh = false;
            }
            let err = self
                .model
                .load_error
                .clone()
                .unwrap_or_else(|| "reading the fleet view failed".to_string());
            self.dispatch_effect(eff);
            if had_sessions && self.active_want_sessions && self.last_sessions.is_none() {
                self.push_event(WorkerEvent::SessionsError(err.clone()));
            }
            // No retry timer: the next bus event (a reconnect's `connected`, a change) reads
            // again.
            self.record_bus_outage(err);
            self.sync_reads_state();
            return;
        }
        self.record_loaded_slices(&read.slices);
        if view_fresh_gen == self.view_fresh_gen {
            self.view_fresh = true;
        }
        let view = &self.model.view;
        if had_work && view.tasks_error.is_empty() {
            self.work_known = true;
        }
        // Accept a fresh read covering the work slice even if `work_want_gen` moved during a
        // `true -> false -> true` bounce: the model reuses that in-flight read instead of
        // queueing a duplicate, so rejecting it would leave work stale for good (friction #135).
        let authoritative = work_want_gen == self.work_want_gen
            || (read.fresh
                && view_fresh_gen == self.view_fresh_gen
                && !effect_refreshes_work(&eff));
        if had_work && authoritative {
            self.work_fresh = self.active_want_work && self.model.view.tasks_error.is_empty();
        } else if had_work && !self.model.view.tasks_error.is_empty() {
            self.work_fresh = false;
        }
        self.dispatch_effect(eff);
        if self.pending_friction_refresh {
            self.request_friction_refresh();
        }
        self.flush_pending_detail_item();
        let mut should_wake = self.drain_model_messages();
        should_wake |= self.publish_snapshot(true);
        if had_sessions && self.active_want_sessions {
            self.sessions_loaded = true;
            should_wake |= self.emit_sessions(false);
        }
        let departed = is_all_slices(&read.slices) || read.slices.contains(&Slice::Agents);
        {
            let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
            if departed {
                state.pending_departed_reads.full = true;
                should_wake = true;
            }
        }
        self.sync_reads_state();
        if should_wake {
            (self.wake)();
        }
    }

    pub(crate) fn after_host_read(&mut self, read: &HostRead, ok: bool, eff: ModelEffect) {
        let had_sessions = is_all_slices(&read.slices) || read.slices.contains(&Slice::Sessions);
        self.dispatch_effect(eff);
        let mut should_wake = false;
        if ok && self.model.has_view {
            should_wake |= self.drain_model_messages();
            if read.departed
                && (is_all_slices(&read.slices) || read.slices.contains(&Slice::Agents))
            {
                self.feed_state
                    .lock()
                    .expect("feed state mutex poisoned")
                    .pending_departed_reads
                    .hosts
                    .insert(read.host.clone());
                should_wake = true;
            }
            should_wake |= self.publish_snapshot(false);
            if had_sessions && self.active_want_sessions {
                self.sessions_loaded = true;
                should_wake |= self.emit_sessions(false);
            }
        }
        self.sync_reads_state();
        if should_wake {
            (self.wake)();
        }
    }

    // ── Publishing ───────────────────────────────────────────────────────────

    pub(crate) fn record_bus_outage(&mut self, reason: String) {
        let changed = {
            let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
            let was_down = state.down_since.is_some();
            let reason_changed = state.error.as_deref() != Some(reason.as_str());
            state.view_healthy = false;
            if state.work.known {
                state.work_stale = true;
            }
            state.error = Some(reason);
            state.down_since.get_or_insert_with(SystemTime::now);
            if !was_down || reason_changed {
                state.change_seq = state.change_seq.wrapping_add(1);
                true
            } else {
                false
            }
        };
        if changed {
            (self.wake)();
        }
    }

    fn effective_local_host(&self) -> String {
        let from_view = local_host_of(&self.model.view);
        if from_view.is_empty() {
            self.local_host.clone()
        } else {
            from_view.to_string()
        }
    }

    fn drain_model_messages(&mut self) -> bool {
        let local_host = self.effective_local_host();
        let filter = &self.opts.host_filter;
        let drained: Vec<_> = self
            .model
            .take_messages()
            .into_iter()
            .filter(|(m, _)| {
                let host = match m.host() {
                    "" => m.origin.as_str(),
                    h => h,
                };
                filter.includes(host, &local_host)
            })
            .collect();
        if drained.is_empty() {
            return false;
        }
        push_bounded(
            &mut self
                .feed_state
                .lock()
                .expect("feed state mutex poisoned")
                .pending_messages,
            drained,
        );
        true
    }

    /// Publishes the latest snapshot, work and panel data into `feed_state`, returning `true`
    /// iff anything the window shows changed.
    pub(crate) fn publish_snapshot(&mut self, mark_confirmed: bool) -> bool {
        let offers = project_agent_offers(&self.model.view);
        let mut snap = view_to_bus_snapshot(&self.model.view, &self.opts.host_filter, &offers);
        let snap_changed =
            self.snap_gen == 0 || self.last_published_snapshot.as_ref() != Some(&snap);
        if snap_changed {
            self.snap_gen = self.snap_gen.saturating_add(1).max(1);
            self.last_published_snapshot = Some(snap.clone());
        }
        snap.gen = self.snap_gen;
        let healthy = matches!(self.model.following, Follow::On)
            && self.hello.is_some()
            && self.view_fresh
            && self.model.load_error.is_none();
        let work_err = !self.model.view.tasks_error.is_empty();
        let work_stale =
            self.work_known && (!healthy || work_err || !self.active_want_work || !self.work_fresh);
        let work = view_to_fleet_work(&self.model.view, self.work_known, work_stale);
        let work_changed = self.last_published_work.as_ref() != Some(&work);
        if work_changed {
            self.last_published_work = Some(work.clone());
        }
        let mut panel_data = project_fleet_panel_data(
            &self.model.view,
            &self.model.task_details,
            &self.loaded_slices,
            self.model.load_error.as_deref(),
        );
        if let (Some(p), Some(e)) = (panel_data.practice.as_mut(), &self.practice_read_error) {
            p.read_error.clone_from(e);
        }
        if self.bus_offers(agent_wire::CAP_PRACTICE) == Some(false) {
            panel_data
                .unavailable_tabs
                .push(wall_core::fleet::FleetTab::Practice);
        }
        let panel_changed = self.last_published_panel_data.as_ref() != Some(&panel_data);
        if panel_changed {
            self.last_published_panel_data = Some(panel_data.clone());
        }
        let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
        state.view = Some(self.model.view.clone());
        state.view_healthy = healthy;
        state.work_stale = work_stale;
        state.loaded_slices = self.loaded_slices.clone();
        let newly_confirmed = mark_confirmed && !state.has_fresh_snapshot;
        if mark_confirmed {
            state.has_fresh_snapshot = true;
        }
        let cleared_outage = healthy
            && state.has_fresh_snapshot
            && (state.down_since.is_some() || state.error.is_some());
        if healthy && state.has_fresh_snapshot {
            state.down_since = None;
            state.error = None;
        }
        if snap_changed || work_changed || panel_changed || newly_confirmed || cleared_outage {
            state.snapshot = Some(snap);
            state.work = work;
            state.panel_data = panel_data;
            state.change_seq = state.change_seq.wrapping_add(1);
            true
        } else {
            false
        }
    }

    /// Hands the window this host's sessions when they changed (or `force`), with whether to
    /// re-arm transcript follows. Returns `true` if it did.
    pub(crate) fn emit_sessions(&mut self, force: bool) -> bool {
        if !self.active_want_sessions {
            return false;
        }
        let sessions = local_sessions(&self.model.view);
        let restart_follows = std::mem::take(&mut self.pending_restart_follows);
        let changed = self.last_sessions.as_ref() != Some(&sessions);
        if !(force || changed || restart_follows) {
            return false;
        }
        self.last_sessions = Some(sessions.clone());
        self.push_event(WorkerEvent::Sessions {
            sessions,
            restart_follows,
        });
        true
    }
}

fn effect_refreshes_work(effect: &ModelEffect) -> bool {
    match effect {
        ModelEffect::Refresh { slices, .. } => {
            is_all_slices(slices) || slices.contains(&Slice::Tasks)
        }
        ModelEffect::Batch(items) => items.iter().any(effect_refreshes_work),
        _ => false,
    }
}

/// Notices held for the window beyond which the oldest are dropped: they only grow while the
/// window is shown but not pumping, and the snapshot (not these) holds the facts.
pub(crate) const MAX_PENDING_NOTICES: usize = 1024;

/// Appends `items` to `list`, keeping at most [`MAX_PENDING_NOTICES`] (the newest).
fn push_bounded<T>(list: &mut Vec<T>, items: impl IntoIterator<Item = T>) {
    list.extend(items);
    if list.len() > MAX_PENDING_NOTICES {
        let excess = list.len() - MAX_PENDING_NOTICES;
        list.drain(..excess);
    }
}
