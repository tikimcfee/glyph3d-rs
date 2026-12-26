//! Phase 2 bounded micro-drain reconciler for [`LiveEffect`]s, in-frame IPC delivery, and
//! hardened terminal & fleet agent live syscalls.

use std::sync::Arc;

use glyph_live_api::{HookKind, LiveEffect, EVENT_IPC};
use glyph_port::{validate_live_name, WmEvent};
use glyph_wm::{SplitPlacement, WindowId, WmAction};
use term_session::Target;

use crate::app::{terminals, StageApp};
use crate::fleet_spawn::{
    build_spawn_request_for_stage, validate_local_cwd as validate_safe_cwd,
    validate_spawn_agent_args, AgentModelSelection, AgentSpawnRequest, PendingAgentSpawn,
};
use crate::metrics::NOTICE_ACTION_WARN_COLOR;
use crate::providers::HostProvider;

/// Maximum micro-drain passes in Phase 2 (`reconcile_live_effects`) to prevent IPC cycles.
pub(in crate::app) const MAX_LIVE_RECONCILE_PASSES: usize = 3;
/// Maximum total effects reconciled in one Phase 2 micro-drain turn (anti-amplification guard).
pub(in crate::app) const MAX_LIVE_RECONCILE_EFFECTS: usize = 128;
/// Maximum `LiveEffect::SpawnTerminal` syscalls processed in one Phase 2 reconcile turn.
pub(in crate::app) const MAX_SPAWN_TERMINALS_PER_RECONCILE: usize = 4;
/// Maximum `LiveEffect::SpawnAgent` syscalls processed in one Phase 2 reconcile turn.
pub(in crate::app) const MAX_SPAWN_AGENTS_PER_RECONCILE: usize = 2;

/// Outcome of one Phase 2 immediate reconciliation pass (`reconcile_live_effects`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::app) struct ReconcileSummary {
    pub applied_effects: usize,
    pub ipc_delivered: usize,
    pub passes: usize,
    pub capped: bool,
    pub need_redraw: bool,
    pub last_reply: Option<String>,
}

/// Queued in-memory IPC delivery emitted during one Phase 2 reconciliation pass.
struct PendingIpcMessage {
    sender: String,
    target: String,
    topic: String,
    payload: String,
}

/// Cross-pass anti-amplification budget and summary accumulator for `reconcile_live_effects`.
#[derive(Default)]
struct ReconcileBudget {
    summary: ReconcileSummary,
    spawned_terminals: usize,
    spawned_agents: usize,
}

impl ReconcileBudget {
    fn try_begin_effect(&mut self) -> bool {
        if self.summary.applied_effects >= MAX_LIVE_RECONCILE_EFFECTS {
            self.summary.capped = true;
            return false;
        }
        self.summary.applied_effects += 1;
        true
    }

    fn try_consume_spawn_terminal(&mut self) -> bool {
        if self.spawned_terminals >= MAX_SPAWN_TERMINALS_PER_RECONCILE {
            return false;
        }
        self.spawned_terminals += 1;
        true
    }

    fn try_consume_spawn_agent(&mut self) -> bool {
        if self.spawned_agents >= MAX_SPAWN_AGENTS_PER_RECONCILE {
            return false;
        }
        self.spawned_agents += 1;
        true
    }
}

/// Per-pass side-effect accumulator shared while applying one batch of [`LiveEffect`]s.
#[derive(Default)]
struct ReconcilePassState {
    pending_ipc: Vec<PendingIpcMessage>,
    projection_changed: bool,
}

fn validate_termd_id(raw: &str) -> Result<String, String> {
    let tid = raw.trim();
    if tid.is_empty() || tid.len() > 64 {
        return Err(format!("invalid terminal id {raw:?}"));
    }
    if tid.contains('/') || tid.chars().any(char::is_control) {
        return Err(format!(
            "invalid terminal id {raw:?}: must not contain '/' or control characters"
        ));
    }
    Ok(tid.to_owned())
}

impl StageApp {
    /// Test convenience: apply a flat list of [`LiveEffect`]s through Phase 2 reconciliation.
    #[cfg(test)]
    pub(in crate::app) fn apply_live_effects(
        &mut self,
        effects: Vec<LiveEffect>,
    ) -> ReconcileSummary {
        self.reconcile_live_effects(vec![("host".to_owned(), effects)])
    }

    /// Phase 2: Immediate bounded micro-drain reconciler (cap = [`MAX_LIVE_RECONCILE_PASSES`]).
    ///
    /// Applies WM, process-table, `termd`, and `fleet` syscalls immediately and delivers
    /// 0-frame in-memory `SendMessage` IPC to peer resident programs within the exact same
    /// tick/frame, re-snapshotting once before each IPC delivery pass so recipients see
    /// post-effect truth immediately.
    pub(in crate::app) fn reconcile_live_effects(
        &mut self,
        initial: Vec<(String, Vec<LiveEffect>)>,
    ) -> ReconcileSummary {
        let mut budget = ReconcileBudget::default();
        let mut batch: Vec<(String, Vec<LiveEffect>)> = initial
            .into_iter()
            .filter(|(_, fx)| !fx.is_empty())
            .collect();

        while !batch.is_empty() {
            budget.summary.passes += 1;
            let mut pass = ReconcilePassState::default();

            for (sender, effects) in batch.drain(..) {
                for effect in effects {
                    if !budget.try_begin_effect() {
                        break;
                    }
                    self.apply_single_live_effect(&sender, effect, &mut budget, &mut pass);
                }
                if budget.summary.capped {
                    break;
                }
            }

            if pass.projection_changed {
                self.sync_cameras_all();
            }

            if pass.pending_ipc.is_empty() || budget.summary.capped {
                break;
            }

            if budget.summary.passes >= MAX_LIVE_RECONCILE_PASSES {
                budget.summary.capped = true;
                log::warn!(
                    "glyph-host live: Phase 2 IPC micro-drain hit cap of {MAX_LIVE_RECONCILE_PASSES} passes; dropping {} remaining message(s)",
                    pass.pending_ipc.len()
                );
                break;
            }

            // Re-snapshot ONCE before delivering this pass's IPC messages so every recipient
            // immediately observes post-effect truth within the same frame!
            let ipc_snap = self.build_live_snapshot(None, 0.0);
            let mut next_batch: Vec<(String, Vec<LiveEffect>)> = Vec::new();
            for msg in pass.pending_ipc {
                match self.live.dispatch_event(
                    &msg.target,
                    EVENT_IPC,
                    &msg.sender,
                    &msg.topic,
                    &msg.payload,
                    Arc::clone(&ipc_snap),
                ) {
                    Ok((target_effects, target_reply)) => {
                        budget.summary.ipc_delivered += 1;
                        budget.summary.need_redraw = true;
                        if let Some(r) = target_reply {
                            budget.summary.last_reply = Some(r);
                        }
                        if !target_effects.is_empty() {
                            next_batch.push((msg.target, target_effects));
                        }
                    }
                    Err(err) => {
                        log::debug!(
                            "glyph-host live: IPC {} -> {} ({}) not delivered: {err}",
                            msg.sender,
                            msg.target,
                            msg.topic
                        );
                    }
                }
            }
            batch = next_batch;
        }

        let _ = self.flush_live_fault_events();
        if budget.summary.need_redraw {
            self.screens.mark_redraw_all();
        }
        budget.summary
    }

    fn apply_single_live_effect(
        &mut self,
        sender: &str,
        effect: LiveEffect,
        budget: &mut ReconcileBudget,
        pass: &mut ReconcilePassState,
    ) {
        match effect {
            LiveEffect::Notice { label, color } => {
                self.record_diagnostic_notice("info", "live", &label, label.clone(), color);
                budget.summary.need_redraw = true;
            }
            LiveEffect::Reply(text) => {
                budget.summary.last_reply = Some(text);
            }
            LiveEffect::Redraw => {
                budget.summary.need_redraw = true;
            }
            LiveEffect::TogglePerspective => {
                self.wm.dispatch(WmAction::ToggleProjection);
                self.drain_wm_effects();
                pass.projection_changed = true;
                budget.summary.need_redraw = true;
            }
            LiveEffect::FocusWindow(id) => {
                if self.wm.windows.contains_key(&WindowId(id)) {
                    self.world_field.set_focused(false);
                    self.wm.dispatch(WmAction::FocusWindow(WindowId(id)));
                    self.drain_wm_effects();
                    budget.summary.need_redraw = true;
                }
            }
            LiveEffect::FocusWorld(focused) => {
                self.world_field.set_focused(focused);
                budget.summary.need_redraw = true;
            }
            LiveEffect::ToggleDock => {
                if let Some(out_id) = self.active_control_output() {
                    if let Some(dock) = self.dock_for_mut(out_id) {
                        dock.toggle_collapsed();
                    }
                    self.commit_dock_config_for(out_id);
                    self.drain_wm_effects();
                    budget.summary.need_redraw = true;
                }
            }
            LiveEffect::SetProgramEnabled { name, enabled } => {
                if validate_live_name(&name).is_ok() {
                    match self.live.set_enabled(&name, enabled) {
                        Ok(info) => {
                            self.persist_live_program_state(&name);
                            if !self.live.has_active_hook(HookKind::World) {
                                self.world_field.clear_active();
                            }
                            if let Some(srv) = self.control_server.as_ref() {
                                srv.broadcast_event(&WmEvent::LiveChanged {
                                    name: info.name,
                                    what: if enabled { "enabled" } else { "disabled" }.to_owned(),
                                    gen: info.gen,
                                    error: None,
                                });
                            }
                            budget.summary.need_redraw = true;
                        }
                        Err(err) => {
                            log::debug!(
                                "glyph-host live: SetProgramEnabled({name}, {enabled}) ignored: {err}"
                            );
                        }
                    }
                }
            }
            LiveEffect::SetHookMuted { name, hook, muted } => {
                if validate_live_name(&name).is_ok() {
                    match self.live.set_hook_muted(&name, hook, muted) {
                        Ok(info) => {
                            self.persist_live_program_state(&name);
                            if !self.live.has_active_hook(HookKind::World) {
                                self.world_field.clear_active();
                            }
                            if let Some(srv) = self.control_server.as_ref() {
                                srv.broadcast_event(&WmEvent::LiveChanged {
                                    name: info.name,
                                    what: if muted { "hook_muted" } else { "hook_unmuted" }
                                        .to_owned(),
                                    gen: info.gen,
                                    error: None,
                                });
                            }
                            budget.summary.need_redraw = true;
                        }
                        Err(err) => {
                            log::debug!(
                                "glyph-host live: SetHookMuted({name}, {:?}, {muted}) ignored: {err}",
                                hook
                            );
                        }
                    }
                }
            }
            LiveEffect::SendMessage {
                target,
                topic,
                payload,
            } => {
                if validate_live_name(&target).is_ok() {
                    pass.pending_ipc.push(PendingIpcMessage {
                        sender: sender.to_owned(),
                        target,
                        topic,
                        payload,
                    });
                }
            }
            LiveEffect::SpawnTerminal { title, cwd, group } => {
                if !budget.try_consume_spawn_terminal() {
                    let msg =
                        format!("spawn_terminal cap ({MAX_SPAWN_TERMINALS_PER_RECONCILE}) reached");
                    self.record_diagnostic_notice(
                        "warn",
                        "live",
                        &msg,
                        msg.clone(),
                        NOTICE_ACTION_WARN_COLOR,
                    );
                } else {
                    self.apply_live_spawn_terminal(title, cwd, group);
                    self.drain_wm_effects();
                }
                budget.summary.need_redraw = true;
            }
            LiveEffect::SetTerminalLabel {
                group,
                termd_id,
                label,
            } => {
                self.apply_live_set_terminal_label(&group, &termd_id, &label);
                budget.summary.need_redraw = true;
            }
            LiveEffect::FocusTerminal { group, termd_id } => {
                self.apply_live_focus_terminal(&group, &termd_id);
                self.drain_wm_effects();
                budget.summary.need_redraw = true;
            }
            LiveEffect::SpawnAgent {
                name,
                backend,
                model,
                cwd,
            } => {
                if !budget.try_consume_spawn_agent() {
                    let msg = format!("spawn_agent cap ({MAX_SPAWN_AGENTS_PER_RECONCILE}) reached");
                    self.record_diagnostic_notice(
                        "warn",
                        "live",
                        &msg,
                        msg.clone(),
                        NOTICE_ACTION_WARN_COLOR,
                    );
                } else {
                    self.apply_live_spawn_agent(
                        &name,
                        backend.as_deref(),
                        model.as_deref(),
                        cwd.as_deref(),
                    );
                }
                budget.summary.need_redraw = true;
            }
        }
    }

    /// Resolves an already-known terminal group (`self.terms.local` or present in `terms.snapshot`).
    /// Never invents arbitrary `Target::Namespace(...)` daemons.
    fn resolve_existing_terminal_target(&self, group: &str) -> Result<Target, String> {
        let trimmed = group.trim();
        if trimmed.is_empty() || trimmed == terminals::group_key(&self.terms.local) {
            return Ok(self.terms.local.clone());
        }
        self.terms
            .group_target(trimmed)
            .ok_or_else(|| format!("unknown terminal group {trimmed:?}"))
    }

    /// Resolves a terminal group permitted for `LiveEffect::SpawnTerminal`: ONLY `self.terms.local`
    /// or an already-known *local* namespace (refuses remote SSH `BusStream` `ns@host` targets,
    /// foreign socket paths, and invented namespaces). Under `--stage-isolated`, restricts spawns
    /// strictly to `self.terms.local` so an isolated Stage never injects popup windows into
    /// another Stage's home namespace.
    fn resolve_spawn_terminal_target(&self, group: &str) -> Result<Target, String> {
        let target = self.resolve_existing_terminal_target(group)?;
        if target == self.terms.local {
            return Ok(target);
        }
        if self.opts.isolated {
            return Err(format!(
                "isolated Stage only spawns terminals in its own namespace '{}' (refused '{}')",
                terminals::group_key(&self.terms.local),
                terminals::group_key(&target)
            ));
        }
        if matches!(target, Target::Namespace(_) | Target::NamespaceIn { .. }) {
            Ok(target)
        } else {
            Err(format!(
                "remote or non-local terminal group '{}' is not permitted for spawn",
                terminals::group_key(&target)
            ))
        }
    }

    fn apply_live_spawn_terminal(
        &mut self,
        title: Option<String>,
        cwd: Option<String>,
        group: Option<String>,
    ) {
        let clean_title = title.and_then(|t| {
            let s: String = t.chars().filter(|c| !c.is_control()).take(128).collect();
            let s = s.trim().to_owned();
            (!s.is_empty()).then_some(s)
        });
        let resolved_cwd = match cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => match validate_safe_cwd(raw) {
                Ok(p) => Some(p.to_string_lossy().into_owned()),
                Err(err) => {
                    self.record_diagnostic_notice(
                        "warn",
                        "live",
                        format!("spawn cwd rejected: {err}"),
                        err,
                        NOTICE_ACTION_WARN_COLOR,
                    );
                    return;
                }
            },
            None => None,
        };
        let target = match group.as_deref() {
            Some(g) if !g.trim().is_empty() => match self.resolve_spawn_terminal_target(g) {
                Ok(t) => t,
                Err(err) => {
                    self.record_diagnostic_notice(
                        "warn",
                        "live",
                        format!("spawn group rejected: {err}"),
                        err,
                        NOTICE_ACTION_WARN_COLOR,
                    );
                    return;
                }
            },
            _ => self.terms.local.clone(),
        };
        match self.spawn_terminal_with_placement_in(
            clean_title.clone(),
            None,
            resolved_cwd,
            SplitPlacement::Default,
            target,
        ) {
            Ok((_win_id, sid)) => {
                if let Some(label) = clean_title {
                    let clean = term_session::sanitize_label(&label);
                    if !clean.is_empty() {
                        self.terms.pending_spawn_labels.insert(sid, clean);
                    }
                }
            }
            Err(err) => {
                log::warn!("glyph-host live: SpawnTerminal failed: {err}");
            }
        }
    }

    fn apply_live_set_terminal_label(&mut self, group: &str, termd_id: &str, label: &str) {
        let resolved = if termd_id.trim().is_empty() {
            self.wm
                .seat
                .keyboard_focus
                .and_then(|w| self.window_terminal(w))
                .ok_or_else(|| "no focused terminal to label".to_owned())
        } else {
            validate_termd_id(termd_id).and_then(|tid| {
                let target = self.resolve_existing_terminal_target(group)?;
                let exists = self.terminal_surface(&target, &tid).is_some()
                    || self.terms.terminals_of(&target).iter().any(|t| t.id == tid);
                if !exists {
                    return Err(format!(
                        "terminal '{tid}' not found in group '{}'",
                        terminals::group_key(&target)
                    ));
                }
                Ok((target, tid))
            })
        };
        let (target, id) = match resolved {
            Ok(pair) => pair,
            Err(err) => {
                self.record_diagnostic_notice(
                    "warn",
                    "live",
                    format!("label rejected: {err}"),
                    err,
                    NOTICE_ACTION_WARN_COLOR,
                );
                return;
            }
        };
        // If this terminal is still spawning in-flight, queue the label until `attach` completes
        // so `SetLabel` never races ahead of `Spawn` on a separate job thread.
        if let Some(sid) = self.terminal_surface(&target, &id) {
            let is_spawning = matches!(
                self.providers.get(&sid),
                Some(HostProvider::Terminal(t)) if !t.is_live() && t.spawn_options().is_some()
            );
            if is_spawning {
                let clean = term_session::sanitize_label(label);
                self.terms.pending_spawn_labels.insert(sid, clean.clone());
                if let Some(HostProvider::Terminal(t)) = self.providers.get_mut(&sid) {
                    if let Some(new_title) = t.set_label(&clean) {
                        if let Some(win) = self
                            .wm
                            .surface_window
                            .get(&sid)
                            .and_then(|w| self.wm.windows.get_mut(w))
                        {
                            win.title = new_title;
                        }
                    }
                }
                return;
            }
        }
        if let Err(err) = self.rename_terminal(&target, &id, label) {
            self.record_diagnostic_notice(
                "warn",
                "live",
                format!("label failed: {err}"),
                err,
                NOTICE_ACTION_WARN_COLOR,
            );
        }
    }

    fn apply_live_focus_terminal(&mut self, group: &str, termd_id: &str) {
        let tid = match validate_termd_id(termd_id) {
            Ok(t) => t,
            Err(err) => {
                self.record_diagnostic_notice(
                    "warn",
                    "live",
                    format!("focus terminal rejected: {err}"),
                    err,
                    NOTICE_ACTION_WARN_COLOR,
                );
                return;
            }
        };
        let target = match self.resolve_existing_terminal_target(group) {
            Ok(t) => t,
            Err(err) => {
                self.record_diagnostic_notice(
                    "warn",
                    "live",
                    format!("focus terminal rejected: {err}"),
                    err,
                    NOTICE_ACTION_WARN_COLOR,
                );
                return;
            }
        };
        if let Some(&win_id) = self
            .terminal_surface(&target, &tid)
            .and_then(|sid| self.wm.surface_window.get(&sid))
        {
            self.world_field.set_focused(false);
            self.focus_and_raise(win_id);
            return;
        }
        if !self.terms.terminals_of(&target).iter().any(|t| t.id == tid) {
            let err = format!(
                "terminal '{tid}' not found in group '{}'",
                terminals::group_key(&target)
            );
            self.record_diagnostic_notice(
                "warn",
                "live",
                format!("focus terminal rejected: {err}"),
                err,
                NOTICE_ACTION_WARN_COLOR,
            );
            return;
        }
        let key = format!("{}/{tid}", terminals::group_key(&target));
        self.attach_hidden_terminal(&key);
    }

    pub(super) fn apply_live_spawn_agent(
        &mut self,
        name: &str,
        backend: Option<&str>,
        model: Option<&str>,
        cwd: Option<&str>,
    ) {
        let validated = match validate_spawn_agent_args(name, backend, model, cwd) {
            Ok(v) => v,
            Err(err) => {
                self.record_diagnostic_notice(
                    "warn",
                    "live",
                    format!("spawn_agent rejected: {err}"),
                    err,
                    NOTICE_ACTION_WARN_COLOR,
                );
                return;
            }
        };
        const MAX_IN_FLIGHT_LIVE_SPAWNS: usize = 2;
        let in_flight_guest = self
            .pending_agent_spawns
            .values()
            .filter(|p| p.is_live_guest)
            .count();
        if in_flight_guest >= MAX_IN_FLIGHT_LIVE_SPAWNS {
            let err = format!(
                "too many agent spawns in flight (cap {MAX_IN_FLIGHT_LIVE_SPAWNS}): skipped '{}'",
                validated.name
            );
            self.record_diagnostic_notice(
                "warn",
                "live",
                "spawn_agent in-flight cap",
                err,
                NOTICE_ACTION_WARN_COLOR,
            );
            return;
        }
        if !self.fleet.is_enabled() {
            let err = format!("fleet disabled: skipped spawn '{}'", validated.name);
            self.record_diagnostic_notice(
                "warn",
                "live",
                format!("fleet off: {}", validated.name),
                err,
                NOTICE_ACTION_WARN_COLOR,
            );
            return;
        }
        let roster = self.fleet.roster();
        let local_host = self.fleet.local_host();
        let selection = match validated.backend {
            Some(ref b) => AgentModelSelection::Explicit {
                backend: b.clone(),
                model: validated.model.clone(),
                effort: None,
            },
            None => {
                let Some(host_key) = local_host.as_deref().filter(|s| !s.trim().is_empty()) else {
                    let err = format!(
                        "spawn_agent '{}': local host roster not loaded yet",
                        validated.name
                    );
                    self.record_diagnostic_notice(
                        "warn",
                        "live",
                        "spawn_agent: no roster",
                        err,
                        NOTICE_ACTION_WARN_COLOR,
                    );
                    return;
                };
                let Some((backend, model, effort)) =
                    roster.resolve_guest_default(host_key, validated.model.as_deref())
                else {
                    let err = format!(
                        "spawn_agent '{}': no default harness in local roster for '{host_key}'",
                        validated.name
                    );
                    self.record_diagnostic_notice(
                        "warn",
                        "live",
                        "spawn_agent: no roster",
                        err,
                        NOTICE_ACTION_WARN_COLOR,
                    );
                    return;
                };
                AgentModelSelection::Explicit {
                    backend,
                    model,
                    effort,
                }
            }
        };
        let prepared = match build_spawn_request_for_stage(
            &AgentSpawnRequest {
                name: validated.name.clone(),
                host: local_host,
                is_local: true,
                selection,
                cwd: validated.cwd.as_ref().map(|p| p.display().to_string()),
                trust_workspace: false,
                skip_permissions: false,
            },
            &roster,
        ) {
            Ok(p) => p,
            Err(err) => {
                self.record_diagnostic_notice(
                    "warn",
                    "live",
                    format!("spawn_agent rejected: {err}"),
                    err,
                    NOTICE_ACTION_WARN_COLOR,
                );
                return;
            }
        };
        let agent_name = prepared.request.name.clone();
        match self.fleet.spawn_agent(&prepared.request) {
            Ok(ticket) => {
                self.pending_agent_spawns.insert(
                    ticket,
                    PendingAgentSpawn {
                        surface_id: None,
                        target: None,
                        term_id: format!("agent-{agent_name}"),
                        name: agent_name.clone(),
                        host_label: prepared.host_label,
                        is_live_guest: true,
                    },
                );
                let spawn_label = format!("spawning agent '{agent_name}'...");
                self.record_diagnostic_notice(
                    "info",
                    "live",
                    &spawn_label,
                    spawn_label.clone(),
                    [0.24, 0.78, 0.96, 1.0],
                );
            }
            Err(err) => {
                let label = if err.contains("fleet disabled") {
                    format!("fleet off: {agent_name}")
                } else {
                    err.clone()
                };
                self.record_diagnostic_notice("warn", "live", label, err, NOTICE_ACTION_WARN_COLOR);
            }
        }
    }
}
