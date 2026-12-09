//! The worker's feed: demand from the window, the model's effects and internal events,
//! reconnects and read retries, and the snapshot published back to the window.

use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::time::{Instant, SystemTime};

use agent_feed::{
    is_all_slices, local_host_of, local_sessions_from_view, message_matches_filter,
    resolve_session_in_list, session_shape, view_to_fleet_snapshot, BusLine, FleetMessage,
    FleetSnapshot, Follow, HostFilter, ModelEffect, SessionInfo, Slice, Utc,
};

use super::projection::{project_agent_offers, project_fleet_panel_data, view_to_fleet_work};
use super::reads::{run_view_bounded, ViewReadSpec};
use super::worker::{PublishedSnapBody, WorkerEvent, WorkerMsg, WorkerState};
use super::{BusAgentChange, BusHostAlive};

impl WorkerState {
    pub(super) fn dispatch_effect(&mut self, effect: ModelEffect) {
        if !self.active_want_fleet {
            return;
        }
        match effect {
            ModelEffect::None | ModelEffect::Run(_) => {}
            ModelEffect::ReadItems(reads) => {
                for read in reads {
                    self.spawn_item_read(read);
                }
            }
            ModelEffect::Refresh { slices, fresh } => {
                if let Some(read) = self.model.begin_refresh_with(&slices, fresh) {
                    self.spawn_view_read(read);
                }
            }
            ModelEffect::ReadHosts(reads) => {
                for read in reads {
                    self.spawn_host_read(read);
                }
            }
            ModelEffect::RestartFollow { hosts } => {
                if let Err(why) = self.start_bus_stream_hosts(&hosts) {
                    self.model.following = Follow::Ended(why.clone());
                    self.awaiting_bus_connected = true;
                    self.record_bus_outage(why);
                    self.schedule_reconnect();
                }
            }
            ModelEffect::Batch(effects) => {
                for eff in effects {
                    self.dispatch_effect(eff);
                }
            }
        }
    }

    pub(super) fn record_bus_outage(&mut self, reason: String) {
        self.record_bus_outage_inner(reason, false);
    }

    fn record_bus_outage_and_sync_reads(&mut self, reason: String) {
        self.record_bus_outage_inner(reason, true);
    }

    fn record_bus_outage_inner(&mut self, reason: String, sync_reads: bool) {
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
            if sync_reads {
                state.in_flight_reads = self.in_flight_reads.len();
                #[cfg(test)]
                {
                    state.model_reads_busy = self.model.reads.busy();
                }
            }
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

    pub(super) fn schedule_reconnect(&mut self) {
        let delay = self.reconnect_delay;
        self.reconnect_at = Some(Instant::now() + delay);
        self.reconnect_delay = delay.saturating_mul(2).min(self.max_backoff());
    }

    fn schedule_read_retry(&mut self) {
        let delay = self.retry_read_delay;
        self.retry_read_at = Some(Instant::now() + delay);
        self.retry_read_delay = delay.saturating_mul(2).min(self.max_backoff());
    }

    fn drain_model_messages(&mut self) -> bool {
        let local_host = local_host_of(&self.model.view).to_string();
        let drained: Vec<(FleetMessage, bool)> = self
            .model
            .take_messages()
            .into_iter()
            .filter(|(m, _)| message_matches_filter(m, &local_host, &self.opts.host_filter))
            .collect();
        if drained.is_empty() {
            return false;
        }
        self.feed_state
            .lock()
            .expect("feed state mutex poisoned")
            .pending_messages
            .extend(drained);
        true
    }

    fn project_snapshot(&mut self) -> (FleetSnapshot, bool) {
        let mut snap = view_to_fleet_snapshot(&self.model.view, &self.opts.host_filter, 0);
        for a in &mut snap.agents {
            if !a.live {
                continue;
            }
            let key = (
                a.host.clone().unwrap_or_default(),
                a.name.clone(),
                a.created_at.clone(),
            );
            // Keep the last known model per live agent instance (`host`, `name`, `created_at`)
            // so closing an Agent View (which unloads `Slice::Sessions`) never flips a live
            // agent's model back to `None`, while departing or reusing a name never inherits a
            // previous agent's model.
            if let Some(m) = a.model.as_deref().filter(|m| !m.is_empty()) {
                self.last_known_model.insert(key, m.to_string());
            } else if let Some(cached) = self.last_known_model.get(&key) {
                a.model = Some(cached.clone());
            }
        }
        // Prune against the unfiltered live agent set in `model.view` rather than the
        // host-filtered snapshot.
        let live_keys: HashSet<(String, String, String)> = self
            .model
            .view
            .hosts
            .iter()
            .flat_map(|hv| {
                hv.agents
                    .iter()
                    .filter(|a| a.live)
                    .map(move |a| (hv.host.clone(), a.name.clone(), a.created_at.clone()))
            })
            .collect();
        self.last_known_model.retain(|k, _| live_keys.contains(k));
        let body = PublishedSnapBody {
            host: snap.host.clone(),
            dirs: snap.dirs.clone(),
            agents: snap.agents.clone(),
            hosts: snap.hosts.clone(),
            unreachable_hosts: snap.unreachable_hosts.clone(),
        };
        let body_changed = self.snap_gen == 0 || self.last_published_body.as_ref() != Some(&body);
        if body_changed {
            self.snap_gen = self.snap_gen.saturating_add(1).max(1);
            self.last_published_body = Some(body);
        }
        snap.gen = self.snap_gen;
        (snap, body_changed)
    }

    fn effective_local_host(&self) -> String {
        let from_view = local_host_of(&self.model.view);
        if !from_view.is_empty() {
            from_view.to_owned()
        } else {
            self.local_host.clone().unwrap_or_default()
        }
    }

    fn flush_pending_bus_events(&mut self) -> bool {
        if self.pending_unfiltered_changes.is_empty() && self.pending_unfiltered_alive.is_empty() {
            return false;
        }
        let local_host = self.effective_local_host();
        if local_host.is_empty() && !matches!(self.opts.host_filter, HostFilter::All) {
            return false;
        }
        let changes: Vec<BusAgentChange> = std::mem::take(&mut self.pending_unfiltered_changes)
            .into_iter()
            .filter(|ev| self.opts.host_filter.includes(&ev.host, &local_host))
            .collect();
        let alives: Vec<BusHostAlive> = std::mem::take(&mut self.pending_unfiltered_alive)
            .into_iter()
            .filter(|ev| self.opts.host_filter.includes(&ev.host, &local_host))
            .collect();
        if changes.is_empty() && alives.is_empty() {
            return false;
        }
        let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
        state.pending_agent_changes.extend(changes);
        state.pending_host_alive.extend(alives);
        true
    }

    /// Publish the latest projected snapshot and fleet work into `feed_state`, returning `true`
    /// iff any observable snapshot, work, confirmation, or health state changed (avoiding
    /// redundant wakes on no-op bus lines).
    pub(super) fn publish_snapshot(&mut self, mark_confirmed: bool) -> bool {
        let (snap, body_changed) = self.project_snapshot();
        let offers = project_agent_offers(&self.model.view);
        let offers_changed = self.last_published_offers.as_ref() != Some(&offers);
        if offers_changed {
            self.last_published_offers = Some(offers.clone());
        }
        let healthy = matches!(self.model.following, Follow::On)
            && !self.awaiting_bus_connected
            && self.view_fresh
            && self.model.load_error.is_none();
        let work_err =
            !self.model.view.tasks_error.is_empty() || !self.model.view.decisions_error.is_empty();
        let work_stale =
            self.work_known && (!healthy || work_err || !self.active_want_work || !self.work_fresh);
        let work = view_to_fleet_work(&self.model.view, self.work_known, work_stale);
        let work_changed = self.last_published_work.as_ref() != Some(&work);
        if work_changed {
            self.last_published_work = Some(work.clone());
        }
        let panel_data = project_fleet_panel_data(
            &self.model.view,
            &self.model.task_details,
            &self.model.decision_details,
            &self.loaded_slices,
            self.model.load_error.as_deref(),
        );
        let panel_changed = self.last_published_panel_data.as_ref() != Some(&panel_data);
        if panel_changed {
            self.last_published_panel_data = Some(panel_data.clone());
        }
        let changed = {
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
            if body_changed
                || offers_changed
                || work_changed
                || panel_changed
                || newly_confirmed
                || cleared_outage
            {
                state.snapshot = Some(snap);
                state.agent_offers = offers;
                state.work = work;
                state.panel_data = panel_data;
                state.change_seq = state.change_seq.wrapping_add(1);
                true
            } else {
                false
            }
        };
        if healthy {
            self.reconnect_delay = self.initial_backoff();
        }
        changed
    }

    pub(super) fn maybe_emit_sessions(&mut self, force: bool) -> bool {
        if !self.active_want_sessions {
            return false;
        }
        let sessions = local_sessions_from_view(&self.model.view);
        let shape = session_shape(&sessions);
        let restart_follows = std::mem::take(&mut self.pending_restart_follows);
        let changed = !self.ever_delivered_sessions
            || self.last_sessions_shape.as_deref() != Some(shape.as_str());
        self.cached_sessions.clone_from(&sessions);
        if force || changed || restart_follows {
            self.ever_delivered_sessions = true;
            self.last_sessions_shape = Some(shape);
            self.inbox
                .lock()
                .expect("agents inbox mutex poisoned")
                .events
                .push_back(WorkerEvent::Sessions {
                    sessions,
                    restart_follows,
                });
            true
        } else {
            false
        }
    }

    fn force_effect_fresh(effect: ModelEffect) -> ModelEffect {
        match effect {
            ModelEffect::Refresh { slices, .. } => ModelEffect::Refresh {
                slices,
                fresh: true,
            },
            ModelEffect::Batch(items) => {
                ModelEffect::Batch(items.into_iter().map(Self::force_effect_fresh).collect())
            }
            other => other,
        }
    }

    fn effect_refreshes_both_work(effect: &ModelEffect) -> bool {
        match effect {
            ModelEffect::Refresh { slices, .. } => {
                is_all_slices(slices)
                    || (slices.contains(&Slice::Tasks) && slices.contains(&Slice::Decisions))
            }
            ModelEffect::Batch(items) => items.iter().any(Self::effect_refreshes_both_work),
            _ => false,
        }
    }

    pub(super) fn stop_all_feeds(&mut self, wake_ui: bool, immediate_kill: bool) {
        self.active_want_fleet = false;
        self.active_want_sessions = false;
        self.active_want_work = false;
        self.active_tab_slice = None;
        self.pending_visible_fresh = false;
        self.loaded_slices.clear();
        self.pending_detail_item = None;
        self.view_fresh_gen = self.view_fresh_gen.wrapping_add(1);
        self.view_fresh = false;
        self.work_known = false;
        self.work_want_gen = self.work_want_gen.wrapping_add(1);
        self.work_fresh = false;
        self.last_published_offers = None;
        self.last_published_work = None;
        self.last_published_panel_data = None;
        self.pending_unfiltered_changes.clear();
        self.pending_unfiltered_alive.clear();
        self.probing_local_host = false;
        self.local_only_view = false;
        self.awaiting_bus_connected = false;
        self.reconnect_at = None;
        self.reconnect_delay = self.initial_backoff();
        self.retry_read_at = None;
        self.retry_read_delay = self.initial_backoff();
        self.sessions_loaded = false;
        self.ever_delivered_sessions = false;
        self.last_sessions_shape = None;
        self.pending_restart_follows = false;
        self.model.stop_follow();
        self.follower.stop_follow();
        self.stop_transcript_followers();
        self.join_all_reads_bounded(immediate_kill);
        // Drain every completion from the joined in-flight read threads and hand it to
        // `model` (with `model.follow == false`) so `model.reads.full` and `model.reads.hosts`
        // clear cleanly and the next `start_follow()` can issue a fresh read immediately.
        let drained: Vec<WorkerMsg> = {
            let (lock, _) = &*self.control;
            let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
            ctrl.internal.drain(..).collect()
        };
        for msg in drained {
            match msg {
                WorkerMsg::FullReadDone { read, result, .. } => {
                    if !self.detached_read_seqs.remove(&read.seq) {
                        let _ = self.model.full_read_done(&read, result, Utc::now());
                    }
                }
                WorkerMsg::HostReadDone { read, result, .. } => {
                    if !self.detached_read_seqs.remove(&read.seq) {
                        let _ = self.model.host_read_done(&read, result, Utc::now());
                    }
                }
                WorkerMsg::ItemReadDone { read, result, .. } => {
                    if !self.detached_read_seqs.remove(&read.seq) {
                        let _ = self.model.item_read_done(&read, result, Utc::now());
                    }
                }
                WorkerMsg::LocalProbeDone { .. }
                | WorkerMsg::ActionDone { .. }
                | WorkerMsg::BusLine(_, _)
                | WorkerMsg::BusEnded(_, _) => {}
            }
        }
        self.model.load_error = None;
        self.sync_reads_busy();
        {
            let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
            state.active = false;
            state.has_fresh_snapshot = false;
            state.view = None;
            state.view_healthy = false;
            state.work_stale = true;
            state.loaded_slices.clear();
            state.in_flight_reads = 0;
            state.follower_pid = None;
            state.change_seq = state.change_seq.wrapping_add(1);
        }
        if wake_ui {
            (self.wake)();
        }
    }

    pub(super) fn handle_demand(
        &mut self,
        want_fleet: bool,
        want_sessions: bool,
        want_work: bool,
        wanted_tab_slice: Option<Slice>,
        visible_gen: u64,
    ) {
        let fresh_on_visible = visible_gen != self.active_visible_gen;
        self.active_visible_gen = visible_gen;

        if !want_fleet {
            if self.active_want_fleet {
                self.stop_all_feeds(true, false);
            } else {
                self.stop_transcript_followers();
            }
            return;
        }

        if !self.active_want_fleet {
            self.active_want_fleet = true;
            self.active_want_sessions = want_sessions;
            self.active_want_work = want_work;
            self.active_tab_slice = wanted_tab_slice;
            self.loaded_slices.clear();
            self.view_fresh_gen = self.view_fresh_gen.wrapping_add(1);
            self.view_fresh = false;
            self.work_want_gen = self.work_want_gen.wrapping_add(1);
            self.work_fresh = false;
            self.session_gen = self.session_gen.wrapping_add(1);
            self.snap_gen = 0;
            self.last_published_body = None;
            self.last_published_offers = None;
            self.last_published_work = None;
            self.last_published_panel_data = None;
            self.probing_local_host = false;
            self.local_only_view = false;
            self.pending_visible_fresh = false;
            self.awaiting_bus_connected = false;
            self.reconnect_at = None;
            self.reconnect_delay = self.initial_backoff();
            self.retry_read_at = None;
            self.retry_read_delay = self.initial_backoff();
            self.sessions_loaded = false;
            self.ever_delivered_sessions = false;
            self.last_sessions_shape = None;
            self.pending_restart_follows = want_sessions;

            let slices = self.desired_slices();
            let _ = self.model.set_wanted_slices(slices);

            {
                let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
                state.active = true;
                state.session_gen = self.session_gen;
                state.has_fresh_snapshot = false;
                state.error = None;
                state.down_since = None;
                state.change_seq = state.change_seq.wrapping_add(1);
            }

            if let Some(cli_hosts) = self
                .opts
                .host_filter
                .resolve_cli_hosts(self.local_host.as_deref())
            {
                self.manager_cli.hosts.clone_from(&cli_hosts);
                let _ = self.model.set_hosts(cli_hosts);
                let eff = self.model.start_follow();
                let eff = if fresh_on_visible {
                    Self::force_effect_fresh(eff)
                } else {
                    eff
                };
                if let Err(why) = self.start_bus_stream() {
                    self.model.following = Follow::Ended(why.clone());
                    self.awaiting_bus_connected = true;
                    self.record_bus_outage(why);
                    self.schedule_reconnect();
                }
                self.dispatch_effect(eff);
                self.sync_reads_state();
            } else {
                // Non-`All` host filter before `local_host` is known: run a fast local-only
                // `manage view --local` probe first so we include this host in `--hosts` and
                // never contact unrequested remote peers.
                self.probing_local_host = true;
                self.local_only_view = matches!(self.opts.host_filter, HostFilter::LocalOnly);
                self.pending_visible_fresh = fresh_on_visible;
                self.spawn_local_probe();
                self.sync_reads_state();
            }
            return;
        }

        let sessions_changed = want_sessions != self.active_want_sessions;
        let work_changed = want_work != self.active_want_work;
        let tab_changed = wanted_tab_slice != self.active_tab_slice;
        if sessions_changed || work_changed || tab_changed || fresh_on_visible {
            let prev_tab = self.active_tab_slice;
            self.active_want_sessions = want_sessions;
            self.active_want_work = want_work;
            self.active_tab_slice = wanted_tab_slice;
            if work_changed {
                // Bump `work_want_gen` and clear `work_fresh` both when unwanting and while
                // re-wanted work is still refreshing so a late pre-unwant read or an unrelated
                // agents-only publish never clears `stale` early.
                self.work_want_gen = self.work_want_gen.wrapping_add(1);
                self.work_fresh = false;
                if !want_work {
                    self.loaded_slices.remove(&Slice::Tasks);
                    self.loaded_slices.remove(&Slice::Decisions);
                }
            }
            if tab_changed {
                if let Some(old_slice) = prev_tab {
                    if old_slice != Slice::Sessions || !want_sessions {
                        self.loaded_slices.remove(&old_slice);
                    }
                }
            }
            let mut emit_cached_sessions = false;
            if sessions_changed {
                self.ever_delivered_sessions = false;
                self.last_sessions_shape = None;
                if !want_sessions {
                    self.pending_restart_follows = false;
                    self.stop_transcript_followers();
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
            if fresh_on_visible && want_sessions {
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
            if self.probing_local_host {
                self.pending_visible_fresh |= fresh_on_visible;
            } else {
                self.dispatch_effect(eff);
            }
            self.sync_reads_state();
            if (work_changed && !want_work || tab_changed)
                && self.model.has_view
                && self.publish_snapshot(false)
            {
                (self.wake)();
            }
            if emit_cached_sessions && self.maybe_emit_sessions(true) {
                (self.wake)();
            }
        }
    }

    pub(super) fn handle_internal(&mut self, msg: WorkerMsg) {
        // Do NOT call `reap_finished_reads()` here: each read removes and joins itself via
        // `take_in_flight_read(read_id)` when its own `*ReadDone` message is processed. Reaping
        // finished threads on an earlier `BusLine` would drop `feed_state.in_flight_reads` to 0
        // while the read's `*ReadDone` is still queued in `ctrl.internal`.
        match msg {
            WorkerMsg::BusLine(stream_gen, line) => {
                if !self.active_want_fleet || stream_gen != self.follower.generation() {
                    return;
                }
                // Clear stale `tool_input` on `waiting -> waiting` transitions while the fresh
                // `Slice::Agents` host read fetches the new prompt's redacted `tool_input`.
                if let BusLine::Status(e) = &line {
                    if e.status == "waiting" || e.event == "PermissionRequest" {
                        if let Some(h) = self.model.view.hosts.iter_mut().find(|h| h.host == e.host)
                        {
                            if let Some(a) = h.agents.iter_mut().find(|a| a.name == e.agent) {
                                a.tool_input.clear();
                            }
                        }
                    }
                }
                let eff = self.model.on_bus(&line);
                // When an agent is removed mid-stream, `Model::on_bus` immediately flips
                // `live = false` and starts a `HostRead { departed: true }`. Populate `status`
                // and `end_reason` on that row right away so `wall.attach` sees the reason even
                // before the departed host read returns.
                if let BusLine::Agent {
                    host,
                    agent,
                    change,
                    reason,
                    ..
                } = &line
                {
                    if change == "removed" {
                        if let Some(h) = self.model.view.hosts.iter_mut().find(|h| h.host == *host)
                        {
                            if let Some(a) =
                                h.agents.iter_mut().find(|a| !a.live && a.name == *agent)
                            {
                                a.status = "ended".to_string();
                                if a.end_reason.is_empty() {
                                    a.end_reason = if !reason.is_empty() {
                                        reason.clone()
                                    } else {
                                        "closed".to_string()
                                    };
                                }
                            }
                        }
                    }
                }
                match &line {
                    BusLine::Waiting => {
                        self.awaiting_bus_connected = true;
                        self.view_fresh_gen = self.view_fresh_gen.wrapping_add(1);
                        self.view_fresh = false;
                        self.work_want_gen = self.work_want_gen.wrapping_add(1);
                        self.work_fresh = false;
                        self.retry_read_at = None;
                    }
                    BusLine::Connected => {
                        let recovering = self.awaiting_bus_connected || !self.view_fresh;
                        self.awaiting_bus_connected = false;
                        self.reconnect_at = None;
                        self.reconnect_delay = self.initial_backoff();
                        self.retry_read_at = None;
                        self.retry_read_delay = self.initial_backoff();
                        if recovering && self.model.has_view {
                            // Bump `view_fresh_gen` before dispatching the post-reconnect refresh
                            // so no pre-outage or mid-outage read can clear `down_since` ahead of
                            // the fresh view.
                            self.view_fresh_gen = self.view_fresh_gen.wrapping_add(1);
                            self.view_fresh = false;
                        }
                    }
                    _ => {}
                }
                // Dispatch follow-up reads (`Connected` refresh, `Agent`/`Alive` host reads) BEFORE
                // publishing `pending_*` events and waking callers so `feed_state.in_flight_reads`
                // already reflects the new read when waiters observe the event.
                self.dispatch_effect(eff);
                self.sync_reads_state();

                let mut should_wake = self.drain_model_messages();
                let local_host = self.effective_local_host();
                let need_local_host_for_filter =
                    local_host.is_empty() && !matches!(self.opts.host_filter, HostFilter::All);
                match &line {
                    BusLine::Agent {
                        host,
                        agent,
                        change,
                        reason,
                    } => {
                        let ev = BusAgentChange {
                            host: host.clone(),
                            agent: agent.clone(),
                            change: change.clone(),
                            reason: reason.clone(),
                        };
                        if need_local_host_for_filter {
                            self.pending_unfiltered_changes.push(ev);
                        } else if self.opts.host_filter.includes(host, &local_host) {
                            self.feed_state
                                .lock()
                                .expect("feed state mutex poisoned")
                                .pending_agent_changes
                                .push(ev);
                            should_wake = true;
                        }
                    }
                    BusLine::Alive { host, up } => {
                        let ev = BusHostAlive {
                            host: host.clone(),
                            up: *up,
                        };
                        if need_local_host_for_filter {
                            self.pending_unfiltered_alive.push(ev);
                        } else if self.opts.host_filter.includes(host, &local_host) {
                            self.feed_state
                                .lock()
                                .expect("feed state mutex poisoned")
                                .pending_host_alive
                                .push(ev);
                            should_wake = true;
                        }
                    }
                    _ => {}
                }
                match &line {
                    BusLine::Waiting => {
                        self.record_bus_outage("waiting for the agent bus".to_string());
                        should_wake = false; // already woke inside `record_bus_outage` if changed
                    }
                    BusLine::Connected => {
                        self.feed_state
                            .lock()
                            .expect("feed state mutex poisoned")
                            .pending_bus_connected = true;
                        should_wake = true;
                    }
                    BusLine::Status(_) | BusLine::Agent { .. } | BusLine::Alive { .. } => {
                        if self.model.has_view {
                            should_wake |= self.publish_snapshot(false);
                        }
                        if self.sessions_loaded && self.maybe_emit_sessions(false) {
                            should_wake = true;
                        }
                    }
                    BusLine::Message(_) => {
                        if self.model.has_view {
                            should_wake |= self.publish_snapshot(false);
                        }
                    }
                    BusLine::Session { .. } | BusLine::Changed { .. } => {
                        if self.sessions_loaded && self.maybe_emit_sessions(false) {
                            should_wake = true;
                        }
                    }
                }
                if should_wake {
                    (self.wake)();
                }
            }
            WorkerMsg::BusEnded(stream_gen, ended) => {
                if !self.follower.on_ended(stream_gen) || !self.active_want_fleet {
                    return;
                }
                self.retry_read_at = None;
                self.view_fresh_gen = self.view_fresh_gen.wrapping_add(1);
                self.view_fresh = false;
                self.work_want_gen = self.work_want_gen.wrapping_add(1);
                self.work_fresh = false;
                self.feed_state
                    .lock()
                    .expect("feed state mutex poisoned")
                    .follower_pid = None;
                if self.model.bus_ended(&ended) {
                    if let Err(why) = self.start_bus_stream() {
                        self.model.following = Follow::Ended(why.clone());
                        self.awaiting_bus_connected = true;
                        self.record_bus_outage(why);
                        self.schedule_reconnect();
                    }
                } else {
                    self.awaiting_bus_connected = true;
                    self.record_bus_outage(ended.why);
                    self.schedule_reconnect();
                }
            }
            WorkerMsg::LocalProbeDone {
                read_id,
                session_gen,
                view_fresh_gen,
                work_want_gen,
                slices: probe_slices,
                result,
            } => {
                self.take_in_flight_read(read_id);
                if !self.active_want_fleet
                    || session_gen != self.session_gen
                    || !self.probing_local_host
                {
                    self.sync_reads_state();
                    return;
                }
                self.probing_local_host = false;
                match result {
                    Ok(view) => {
                        self.retry_read_at = None;
                        self.retry_read_delay = self.initial_backoff();
                        let lh = local_host_of(&view);
                        if !lh.is_empty() {
                            self.local_host = Some(lh.to_string());
                        }
                        let cli_hosts = self
                            .opts
                            .host_filter
                            .resolve_cli_hosts(self.local_host.as_deref())
                            .unwrap_or_else(|| self.opts.host_filter.fallback_cli_hosts());
                        self.local_only_view =
                            matches!(self.opts.host_filter, HostFilter::LocalOnly)
                                && cli_hosts.is_empty();
                        self.manager_cli.hosts.clone_from(&cli_hosts);
                        let _ = self.model.set_hosts(cli_hosts);
                        let eff = self.model.start_follow();
                        let visible_fresh = std::mem::take(&mut self.pending_visible_fresh);
                        if matches!(self.opts.host_filter, HostFilter::LocalOnly) {
                            // The local-only probe fetched `probe_slices` (not whatever slices
                            // were turned on while the probe was in flight). Apply it using the
                            // exact issued `probe_slices`, then merge any newly wanted slices
                            // into a single Refresh effect so none are dropped.
                            let had_work = is_all_slices(&probe_slices)
                                || probe_slices.contains(&Slice::Tasks)
                                || probe_slices.contains(&Slice::Decisions);
                            let had_both_work = is_all_slices(&probe_slices)
                                || (probe_slices.contains(&Slice::Tasks)
                                    && probe_slices.contains(&Slice::Decisions));
                            let had_sessions = is_all_slices(&probe_slices)
                                || probe_slices.contains(&Slice::Sessions);
                            let mut probe_applied = false;
                            let mut follow_eff = if let Some(read) =
                                self.model.begin_refresh_with(&probe_slices, false)
                            {
                                probe_applied = true;
                                let next = self.model.full_read_done(&read, Ok(view), Utc::now());
                                self.record_loaded_slices(&probe_slices);
                                if view_fresh_gen == self.view_fresh_gen {
                                    self.view_fresh = true;
                                }
                                if had_work
                                    && (self.model.view.tasks_error.is_empty()
                                        || self.model.view.decisions_error.is_empty())
                                {
                                    self.work_known = true;
                                }
                                next
                            } else {
                                eff
                            };
                            let missing: Vec<Slice> = self
                                .desired_slices()
                                .into_iter()
                                .filter(|s| {
                                    !is_all_slices(&probe_slices) && !probe_slices.contains(s)
                                })
                                .collect();
                            follow_eff = Self::merge_missing_refresh(follow_eff, missing);
                            if visible_fresh {
                                follow_eff = Self::force_effect_fresh(follow_eff);
                            }
                            if probe_applied
                                && had_both_work
                                && (work_want_gen == self.work_want_gen
                                    || (view_fresh_gen == self.view_fresh_gen
                                        && !Self::effect_refreshes_both_work(&follow_eff)))
                            {
                                self.work_fresh = self.active_want_work
                                    && self.model.view.tasks_error.is_empty()
                                    && self.model.view.decisions_error.is_empty();
                            }
                            if let Err(why) = self.start_bus_stream() {
                                self.model.following = Follow::Ended(why.clone());
                                self.awaiting_bus_connected = true;
                                self.record_bus_outage(why);
                                self.schedule_reconnect();
                            }
                            self.dispatch_effect(follow_eff);
                            self.flush_pending_detail_item();
                            let mut should_wake = self.drain_model_messages();
                            should_wake |= self.flush_pending_bus_events();
                            should_wake |= self.publish_snapshot(true);
                            if had_sessions && self.active_want_sessions {
                                self.sessions_loaded = true;
                                should_wake |= self.maybe_emit_sessions(false);
                            }
                            let mark_full_departed = self.manager_cli.departed
                                && (is_all_slices(&probe_slices)
                                    || probe_slices.contains(&Slice::Agents));
                            {
                                let mut state =
                                    self.feed_state.lock().expect("feed state mutex poisoned");
                                if mark_full_departed {
                                    state.pending_departed_reads.full = true;
                                    should_wake = true;
                                }
                                state.in_flight_reads = self.in_flight_reads.len();
                                #[cfg(test)]
                                {
                                    state.model_reads_busy = self.model.reads.busy();
                                }
                            }
                            if should_wake {
                                (self.wake)();
                            }
                        } else {
                            let eff = if visible_fresh {
                                Self::force_effect_fresh(eff)
                            } else {
                                eff
                            };
                            if let Err(why) = self.start_bus_stream() {
                                self.model.following = Follow::Ended(why.clone());
                                self.awaiting_bus_connected = true;
                                self.record_bus_outage(why);
                                self.schedule_reconnect();
                            }
                            self.dispatch_effect(eff);
                            self.sync_reads_state();
                        }
                    }
                    Err(err) => {
                        self.view_fresh = false;
                        if self.active_want_sessions && !self.ever_delivered_sessions {
                            self.inbox
                                .lock()
                                .expect("agents inbox mutex poisoned")
                                .events
                                .push_back(WorkerEvent::SessionsError(err.clone()));
                        }
                        self.record_bus_outage_and_sync_reads(err);
                        self.schedule_read_retry();
                    }
                }
            }
            WorkerMsg::FullReadDone {
                read_id,
                session_gen,
                view_fresh_gen,
                work_want_gen,
                read,
                result,
            } => {
                self.take_in_flight_read(read_id);
                if !self.active_want_fleet || session_gen != self.session_gen {
                    // `stop_all_feeds` already cleared every joined and detached read's marker
                    // in `model.reads` before `session_gen` can advance; drop late arrivals
                    // without calling `full_read_done(Err)` (which would clear `reads.stale` /
                    // `came_up` / `items_stale` and take `full_again` regardless of `seq`).
                    self.detached_read_seqs.remove(&read.seq);
                    self.sync_reads_state();
                    return;
                }
                let ok = result.is_ok();
                if let Ok(view) = &result {
                    let lh = local_host_of(view);
                    if !lh.is_empty() {
                        self.local_host = Some(lh.to_string());
                    }
                }
                let had_sessions = read.slices.is_empty() || read.slices.contains(&Slice::Sessions);
                let had_work = is_all_slices(&read.slices)
                    || read.slices.contains(&Slice::Tasks)
                    || read.slices.contains(&Slice::Decisions);
                let had_both_work = is_all_slices(&read.slices)
                    || (read.slices.contains(&Slice::Tasks)
                        && read.slices.contains(&Slice::Decisions));
                let eff = self.model.full_read_done(&read, result, Utc::now());
                if ok {
                    self.record_loaded_slices(&read.slices);
                    if view_fresh_gen == self.view_fresh_gen {
                        self.view_fresh = true;
                    }
                    if had_work
                        && (self.model.view.tasks_error.is_empty()
                            || self.model.view.decisions_error.is_empty())
                    {
                        self.work_known = true;
                    }
                    // Accept an in-flight `fresh` read covering both work slices even if
                    // `work_want_gen` bumped during a `true -> false -> true` bounce:
                    // `Model::set_wanted_slices` reuses that in-flight fresh read instead of
                    // queueing a duplicate work refresh in `full_again`, so rejecting it would
                    // leave `work.stale == true` permanently (friction #135).
                    let work_read_authoritative = work_want_gen == self.work_want_gen
                        || (read.fresh
                            && view_fresh_gen == self.view_fresh_gen
                            && !Self::effect_refreshes_both_work(&eff));
                    if had_both_work && work_read_authoritative {
                        self.work_fresh = self.active_want_work
                            && self.model.view.tasks_error.is_empty()
                            && self.model.view.decisions_error.is_empty();
                    } else if had_work
                        && (!self.model.view.tasks_error.is_empty()
                            || !self.model.view.decisions_error.is_empty())
                    {
                        self.work_fresh = false;
                    }
                    self.retry_read_at = None;
                    self.retry_read_delay = self.initial_backoff();
                    // Dispatch any follow-up reads (`full_again`, stale hosts, pending item
                    // detail) BEFORE lowering `feed_state.in_flight_reads` or waking waiters so
                    // `in_flight_reads` never transiently dips to 0 while a follow-up read is
                    // pending.
                    self.dispatch_effect(eff);
                    self.flush_pending_detail_item();
                    let mut should_wake = self.drain_model_messages();
                    should_wake |= self.flush_pending_bus_events();
                    should_wake |= self.publish_snapshot(true);
                    if had_sessions && self.active_want_sessions {
                        self.sessions_loaded = true;
                        should_wake |= self.maybe_emit_sessions(false);
                    }
                    let mark_full_departed = self.manager_cli.departed
                        && (is_all_slices(&read.slices) || read.slices.contains(&Slice::Agents));
                    {
                        let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
                        if mark_full_departed {
                            state.pending_departed_reads.full = true;
                            should_wake = true;
                        }
                        state.in_flight_reads = self.in_flight_reads.len();
                        #[cfg(test)]
                        {
                            state.model_reads_busy = self.model.reads.busy();
                        }
                    }
                    if should_wake {
                        (self.wake)();
                    }
                } else {
                    self.view_fresh = false;
                    if had_work {
                        self.work_fresh = false;
                    }
                    let err = self
                        .model
                        .load_error
                        .clone()
                        .unwrap_or_else(|| "manage view failed".to_string());
                    let no_follow_up = matches!(eff, ModelEffect::None);
                    self.dispatch_effect(eff);
                    if had_sessions && self.active_want_sessions && !self.ever_delivered_sessions {
                        self.inbox
                            .lock()
                            .expect("agents inbox mutex poisoned")
                            .events
                            .push_back(WorkerEvent::SessionsError(err.clone()));
                    }
                    self.record_bus_outage_and_sync_reads(err);
                    // While the bus stream stays up, recover from a failed full read via bounded
                    // exponential backoff (stops on first success and while idle).
                    if matches!(self.model.following, Follow::On)
                        && !self.awaiting_bus_connected
                        && no_follow_up
                    {
                        self.schedule_read_retry();
                    }
                }
            }
            WorkerMsg::HostReadDone {
                read_id,
                session_gen,
                read,
                result,
            } => {
                self.take_in_flight_read(read_id);
                if !self.active_want_fleet || session_gen != self.session_gen {
                    self.detached_read_seqs.remove(&read.seq);
                    self.sync_reads_state();
                    return;
                }
                let ok = result.is_ok();
                let had_sessions = read.slices.is_empty() || read.slices.contains(&Slice::Sessions);
                let eff = self.model.host_read_done(&read, result, Utc::now());
                self.dispatch_effect(eff);
                let mut should_wake = false;
                let mut departed_host = None;
                if ok && self.model.has_view {
                    should_wake |= self.drain_model_messages();
                    should_wake |= self.flush_pending_bus_events();
                    if self.manager_cli.departed
                        && read.departed
                        && (is_all_slices(&read.slices) || read.slices.contains(&Slice::Agents))
                    {
                        departed_host = Some(read.host.clone());
                        should_wake = true;
                    }
                    should_wake |= self.publish_snapshot(false);
                    if had_sessions && self.active_want_sessions {
                        self.sessions_loaded = true;
                        should_wake |= self.maybe_emit_sessions(false);
                    }
                }
                {
                    let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
                    if let Some(host) = departed_host {
                        state.pending_departed_reads.hosts.insert(host);
                    }
                    state.in_flight_reads = self.in_flight_reads.len();
                    #[cfg(test)]
                    {
                        state.model_reads_busy = self.model.reads.busy();
                    }
                }
                if should_wake {
                    (self.wake)();
                }
            }
            WorkerMsg::ItemReadDone {
                read_id,
                session_gen,
                read,
                result,
            } => {
                self.take_in_flight_read(read_id);
                if !self.active_want_fleet || session_gen != self.session_gen {
                    self.detached_read_seqs.remove(&read.seq);
                    self.sync_reads_state();
                    return;
                }
                let ok = result.is_ok();
                let eff = self.model.item_read_done(&read, result, Utc::now());
                self.dispatch_effect(eff);
                let should_wake = ok && self.model.has_view && self.publish_snapshot(false);
                self.sync_reads_state();
                if should_wake {
                    (self.wake)();
                }
            }
            WorkerMsg::ActionDone { refresh_slices } => {
                if !self.active_want_fleet || self.probing_local_host || refresh_slices.is_empty() {
                    return;
                }
                let wanted = self.desired_slices();
                let to_refresh: Vec<Slice> = refresh_slices
                    .into_iter()
                    .filter(|s| wanted.contains(s))
                    .collect();
                if !to_refresh.is_empty() {
                    self.dispatch_effect(ModelEffect::Refresh {
                        slices: to_refresh,
                        fresh: true,
                    });
                    self.sync_reads_busy();
                }
            }
        }
    }

    pub(super) fn handle_reconnect(&mut self) {
        if !self.active_want_fleet || self.probing_local_host {
            return;
        }
        self.model.bus_started();
        self.awaiting_bus_connected = true;
        self.view_fresh_gen = self.view_fresh_gen.wrapping_add(1);
        self.view_fresh = false;
        if let Err(why) = self.start_bus_stream() {
            self.model.following = Follow::Ended(why.clone());
            self.record_bus_outage(why);
            self.schedule_reconnect();
        }
    }

    pub(super) fn handle_retry_read(&mut self) {
        if !self.active_want_fleet {
            return;
        }
        if self.local_host.is_none() && self.opts.host_filter != HostFilter::All {
            if !self.probing_local_host {
                self.probing_local_host = true;
                self.spawn_local_probe();
            }
            return;
        }
        if !matches!(self.model.following, Follow::On)
            || self.awaiting_bus_connected
            || self.model.reads.busy()
        {
            return;
        }
        let slices = self.model.wanted_slices_vec();
        if !slices.is_empty() {
            self.dispatch_effect(ModelEffect::Refresh {
                slices,
                fresh: true,
            });
        }
    }

    pub(super) fn resolve_session(&mut self, session_id: &str) -> Result<SessionInfo, String> {
        if let Ok(found) = resolve_session_in_list(&self.cached_sessions, session_id) {
            return Ok(found);
        }
        let local_host = local_host_of(&self.model.view);
        if let Some(local) = self.model.view.hosts.iter().find(|h| h.host == local_host) {
            for a in &local.agents {
                if a.transcript.is_empty() {
                    continue;
                }
                let derived_sid = if !a.session_id.is_empty() {
                    a.session_id.as_str()
                } else if a.harness == "claude" {
                    a.transcript
                        .rsplit(['/', '\\'])
                        .next()
                        .and_then(|b| b.strip_suffix(".jsonl"))
                        .unwrap_or("")
                } else {
                    ""
                };
                if derived_sid == session_id || a.transcript == session_id {
                    return Ok(SessionInfo {
                        session_id: if derived_sid.is_empty() {
                            session_id.to_string()
                        } else {
                            derived_sid.to_string()
                        },
                        harness: a.harness.clone(),
                        path: a.transcript.clone(),
                        size: u64::try_from(a.transcript_size).unwrap_or(0),
                        mtime: a.transcript_mtime.clone(),
                        cwd: a.cwd.clone(),
                        status: a.status.clone(),
                        end_reason: a.end_reason.clone(),
                        ..SessionInfo::default()
                    });
                }
            }
        }
        if self.active_want_fleet {
            let no_cancel = AtomicBool::new(false);
            let spec = ViewReadSpec {
                slices: &[Slice::Sessions],
                host: None,
                fresh: false,
                departed: false,
                local_only: true,
            };
            let view = run_view_bounded(
                &self.manager_cli,
                &spec,
                self.view_read_timeout(),
                &no_cancel,
                &self.shutdown_cancel,
            )?;
            self.cached_sessions = local_sessions_from_view(&view);
            return resolve_session_in_list(&self.cached_sessions, session_id)
                .map_err(|e| e.to_string());
        }
        Err(format!("session not found: {session_id}"))
    }
}
