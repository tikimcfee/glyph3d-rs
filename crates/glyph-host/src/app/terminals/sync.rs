//! Directory reconciliation: drains completed `TerminalDirectory` acks/sessions, executes
//! [`crate::terminal_plan::plan`] steps, prunes stale zoom keys, and releases unused group holds.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use glyph_wm::{SurfaceId, WmAction};
use term_session::{NsState, Snapshot, Target};

use super::{group_key, term_zoom_key, TERM_ERR};
use crate::app::StageApp;
use crate::providers::HostProvider;
use crate::terminal_plan::{
    arm_holds, groups_let_go, note_known_local, note_live, plan, route_done, settle_asked,
    skip_asked, Step, WindowView,
};

impl StageApp {
    /// Brings terminal windows in line with the directory: finished requests attach or say why,
    /// then [`crate::terminal_plan::plan`]'s steps run. Returns whether anything changed.
    #[cfg(test)]
    pub(in crate::app) fn sync_terminals(&mut self) -> bool {
        self.sync_terminals_with_attached().0
    }

    fn is_terminal_sync_steady(&self) -> bool {
        let providers = &self.providers;
        let held = &self.terms.sync.held;
        let steady_providers = providers.values().all(|p| match p {
            HostProvider::Terminal(t) => t.is_live() && held.contains(t.target()),
            _ => true,
        });
        let steady_held = steady_providers
            && held.iter().all(|target| {
                providers
                    .values()
                    .any(|p| matches!(p, HostProvider::Terminal(t) if t.target() == target))
            });
        steady_held
            && self
                .terms
                .unseen
                .iter()
                .all(|sid| providers.contains_key(sid))
            && self
                .terms
                .pending_spawn_labels
                .keys()
                .all(|sid| providers.contains_key(sid))
            && self
                .terms
                .pending_agent_spawns
                .iter()
                .all(|sid| providers.contains_key(sid))
            && self
                .terms
                .failed_agent_spawns
                .iter()
                .all(|sid| providers.contains_key(sid))
    }

    /// Prune saved zoom sizes for terminals that no longer exist in any live namespace
    /// (permanently killed/exited, including hidden ones), while preserving hidden live
    /// terminals, unborn/in-flight spawns, offline remote groups, and Viewer/Guide keys.
    fn prune_dead_pane_font_sizes(&mut self, snapshot: &Snapshot) {
        if self.terms.boot.is_some() {
            return;
        }
        let open_term_keys: HashSet<String> = self
            .providers
            .values()
            .filter_map(|p| match p {
                HostProvider::Terminal(t) => Some(term_zoom_key(t.target(), t.id())),
                _ => None,
            })
            .collect();
        let mut live_by_group: HashMap<String, HashSet<&str>> = HashMap::new();
        for (target, ns_state) in &snapshot.namespaces {
            if let NsState::Live(terms) = ns_state {
                let gkey = group_key(target);
                let set = live_by_group.entry(gkey).or_default();
                for info in terms {
                    set.insert(info.id.as_str());
                }
            }
        }
        let local_group = group_key(&self.terms.local);
        let asked = &self.terms.asked;
        let before_len = self.pane_font_sizes.len();
        self.pane_font_sizes.retain(|key, _| {
            let Some(rest) = key.strip_prefix("term:") else {
                return true;
            };
            if open_term_keys.contains(key) {
                return true;
            }
            let Some((gkey, tid)) = rest.split_once('/') else {
                return true;
            };
            if gkey == local_group && asked.contains(tid) {
                return true;
            }
            match live_by_group.get(gkey) {
                Some(live_ids) => live_ids.contains(tid),
                None => true,
            }
        });
        if self.pane_font_sizes.len() != before_len {
            self.mark_state_dirty();
        }
    }

    /// Brings terminal windows in line with the directory, returning `(changed, attached_any)`
    /// where `attached_any` is true when at least one `Live` session attached on this call.
    pub(in crate::app) fn sync_terminals_with_attached(&mut self) -> (bool, bool) {
        let dir_ver = self.terms.dir.snapshot_version();
        let moved = dir_ver != self.terms.sync.snapshot.version;
        let has_pending = self.terms.dir.has_pending();
        if !moved && !has_pending && self.terms.boot.is_none() && self.is_terminal_sync_steady() {
            return (false, false);
        }

        let snapshot = if moved {
            self.terms.dir.snapshot()
        } else {
            Arc::clone(&self.terms.sync.snapshot)
        };
        let moved = snapshot.version != self.terms.sync.snapshot.version;
        if moved {
            let live = |s: &Snapshot| {
                matches!(s.namespaces.get(&self.terms.local), Some(NsState::Live(_)))
            };
            if live(&snapshot)
                && !live(&self.terms.sync.snapshot)
                && self
                    .diagnostics
                    .notice()
                    .is_some_and(|(label, _)| label == TERM_ERR)
            {
                // What failed while the local group was away is retried now; the notice is stale.
                self.diagnostics.clear_notice();
            }
            note_live(
                &self.terms.sync.snapshot,
                &snapshot,
                &mut self.terms.sync.live_since,
            );
            self.terms.sync.snapshot = Arc::clone(&snapshot);
        }
        let mut changed = moved;

        // A refused kill or stop leaves its windows as they were and says why; an accepted one
        // changes the list when termd reports the terminals closed.
        for acked in self.terms.dir.take_acked() {
            // A refused label change says why; an accepted one arrives as a `labeled` event.
            if let Some(key) = self.terms.labels.remove(&acked.ticket) {
                if let Err(err) = acked.result {
                    changed = true;
                    self.record_diagnostic_error("terminal", "LABEL ERR", format!("{key}: {err}"));
                }
                continue;
            }
            let window = self.terms.sync.kills.remove(&acked.ticket);
            if let Err(err) = acked.result {
                changed = true;
                if let Some(term) = window.and_then(|sid| self.terminal_mut(sid)) {
                    term.set_closing(false);
                }
                self.record_diagnostic_error("terminal", "KILL ERR", err);
            }
        }

        let mut attached_any = false;
        let mut attached_to_label: Vec<(Target, String, String)> = Vec::new();
        for done in self.terms.dir.take_done() {
            changed = true;
            let providers = &self.providers;
            let Some(sid) = route_done(&mut self.terms.requests, done.ticket, |sid| {
                providers.contains_key(&sid)
            }) else {
                continue; // its window was closed meanwhile; the session drops here
            };
            let Some(HostProvider::Terminal(term)) = self.providers.get_mut(&sid) else {
                continue;
            };
            match done.result {
                Ok(session) => {
                    term.attach(session);
                    attached_any = true;
                    if let Some(pending_label) = self.terms.pending_spawn_labels.remove(&sid) {
                        attached_to_label.push((
                            term.target().clone(),
                            term.id().to_owned(),
                            pending_label,
                        ));
                    }
                }
                Err(err) => {
                    if term.spawn_options().is_some() {
                        self.terms.asked.remove(term.id());
                    }
                    self.terms.pending_spawn_labels.remove(&sid);
                    term.wait(&err);
                    self.terms.sync.tried.insert(sid, snapshot.version);
                    tracing::warn!(target: "glyph_host::terminal", error = %err, "terminal request failed");
                    self.record_diagnostic_error("terminal", TERM_ERR, err);
                }
            }
        }
        for (target, id, pending_label) in attached_to_label {
            if let Err(err) = self.rename_terminal(&target, &id, &pending_label) {
                tracing::debug!(
                    target: "glyph_host::terminal",
                    %id,
                    error = %err,
                    "deferred post-spawn set_label skipped"
                );
            }
        }

        let in_flight: HashSet<SurfaceId> = self.terms.requests.values().copied().collect();
        let views: Vec<WindowView<'_>> = self
            .providers
            .iter()
            .filter_map(|(&sid, p)| match p {
                HostProvider::Terminal(t) => Some(WindowView {
                    surface: sid,
                    target: t.target(),
                    id: t.id(),
                    live: t.is_live(),
                    waiting_why: t.waiting_why(),
                    in_flight: in_flight.contains(&sid)
                        || self.terms.pending_agent_spawns.contains(&sid)
                        || self.terms.failed_agent_spawns.contains(&sid),
                    tried_at: self.terms.sync.tried.get(&sid).copied(),
                    unborn: t.spawn_options().is_some(),
                    live_since: self.terms.sync.live_since.get(t.target()).copied(),
                }),
                _ => None,
            })
            .collect();
        let mut steps = plan(
            &snapshot,
            &self.terms.local,
            &views,
            &mut self.terms.boot,
            self.terms.known_local.as_ref(),
        );
        drop(views);
        skip_asked(&mut steps, &self.terms.asked);
        for step in steps {
            changed = true;
            self.apply_terminal_step(step, snapshot.version);
        }
        if changed {
            self.sync_terminal_labels();
        }

        if moved {
            let local_state = snapshot.namespaces.get(&self.terms.local);
            note_known_local(&mut self.terms.known_local, local_state);
            if let Some(NsState::Live(terms)) = local_state {
                settle_asked(&mut self.terms.asked, terms);
            }
            let still_armed = self
                .kill_arm
                .armed_target(Instant::now())
                .is_none_or(|arm| arm_holds(arm, &snapshot, &self.terms.sync.live_since));
            if !still_armed {
                let _ = self.kill_arm.cancel();
            }
            let providers = &self.providers;
            self.terms
                .sync
                .tried
                .retain(|sid, _| providers.contains_key(sid));
            self.prune_dead_pane_font_sizes(&snapshot);
        }
        // A window closed before it was ever focused is no longer new.
        let providers = &self.providers;
        self.terms.unseen.retain(|sid| providers.contains_key(sid));
        self.terms
            .pending_spawn_labels
            .retain(|sid, _| providers.contains_key(sid));
        self.terms
            .pending_agent_spawns
            .retain(|sid| providers.contains_key(sid));
        self.terms
            .failed_agent_spawns
            .retain(|sid| providers.contains_key(sid));
        let held: HashSet<Target> = providers
            .values()
            .filter_map(|p| match p {
                HostProvider::Terminal(t) => Some(t.target().clone()),
                _ => None,
            })
            .collect();
        for target in groups_let_go(&self.terms.sync.held, &held, &self.terms.local) {
            self.terms.dir.release(target);
        }
        self.terms.sync.held = held;
        if attached_any {
            self.sync_provider_output_state();
        }
        (changed, attached_any)
    }

    pub(super) fn apply_terminal_step(&mut self, step: Step, version: u64) {
        match step {
            Step::Attach { surface } => {
                let (target, id) = match self.providers.get(&surface) {
                    Some(HostProvider::Terminal(t)) => (t.target().clone(), t.id().to_owned()),
                    _ => return,
                };
                let pace_hz = Some(self.pace_hz_for_surface(surface));
                let ticket = self.terms.dir.attach_with_pace(&target, &id, pace_hz);
                self.terms.requests.insert(ticket, surface);
                self.terms.sync.tried.insert(surface, version);
            }
            Step::Respawn { surface } => {
                let (target, id, mut opts) = match self.providers.get(&surface) {
                    Some(HostProvider::Terminal(t)) => {
                        let Some(opts) = t.spawn_options().cloned() else {
                            return;
                        };
                        (t.target().clone(), t.id().to_owned(), opts)
                    }
                    _ => return,
                };
                if target == self.terms.local {
                    // Asked for again: if its window closes before termd lists it, it stays closed.
                    self.terms.asked.insert(id);
                }
                opts.pace_hz = Some(self.pace_hz_for_surface(surface));
                let ticket = self.terms.dir.spawn(&target, opts);
                self.terms.requests.insert(ticket, surface);
                self.terms.sync.tried.insert(surface, version);
            }
            Step::Wait { surface, why } => {
                if let Some(term) = self.terminal_mut(surface) {
                    term.wait(&why);
                }
            }
            Step::Drop { surface } => {
                if let Some(HostProvider::Terminal(t)) = self.providers.get(&surface) {
                    tracing::info!(
                        target: "glyph_host::terminal",
                        termd_id = %t.id(),
                        "terminal gone from its live namespace; closing its window"
                    );
                    let zoom_key = term_zoom_key(t.target(), t.id());
                    if self.pane_font_sizes.remove(&zoom_key).is_some() {
                        self.mark_state_dirty();
                    }
                }
                if let Some(&win_id) = self.wm.surface_window.get(&surface) {
                    self.wm.dispatch(WmAction::CloseWindow(win_id));
                    self.drain_wm_effects();
                }
            }
            Step::Open { id, new } => {
                // Someone may be typing elsewhere: the window opens beside the others and takes
                // focus only when it is the first. A new one is marked in the dock until focused.
                let focus = self.wm.windows.is_empty();
                let local = self.terms.local.clone();
                if let Some((_, sid)) = self.open_listed_terminal(&local, &id, focus) {
                    if new && !focus {
                        self.terms.unseen.insert(sid);
                    }
                    self.terms.sync.tried.insert(sid, version);
                }
            }
            Step::SpawnInitial => {
                let _ = self.spawn_terminal(None, None);
            }
        }
    }

    /// Asks the directory for fresh lists (titles change without a follow event) and for one
    /// connection attempt where a namespace is down. Results arrive through the snapshot.
    pub(in crate::app) fn refresh_groups(&self) {
        self.terms.dir.refresh();
    }
}
