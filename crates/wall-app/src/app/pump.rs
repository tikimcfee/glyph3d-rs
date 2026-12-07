//! The per-wake pump: terminal news, termd state and the agent feeds into the wall.

use std::collections::BTreeSet;
use std::time::Instant;

use term_cells::Screen;
use wall_agents::{BusAgentChange, BusHostAlive};
use wall_core::bus::AgentsSnapshot;
use wall_core::status::TermdState;
use wall_core::wall::{ScreenFillDelta, TerminalAppeared, Wall};

use term_session::News;

use super::{
    epoch_now_ms,
    lifecycle::{adopt_returned_termd, revive_gone_termd},
    map_panel_role, restored_remote_failure_state, App, Terminals,
};

/// Tracks fleet host down/stale state so returning hosts fire an `Alive` mux probe.
///
/// Zero heuristics: agent auto-open and panel release are driven strictly by explicit
/// `BusEvent::Agent` (`BusAgentChange`) events (`spawned`, `removed` + `cleanup` /
/// `failed_spawn` / `replaced`). Snapshots seed host reachability and only release a panel
/// when a reachable, error-free host explicitly reports `live: false` (never by absence).
#[derive(Default, Debug)]
pub(super) struct FleetHostSync {
    down_hosts: BTreeSet<String>,
    was_stale: bool,
}

#[derive(Default, Debug, PartialEq, Eq)]
struct AgentChangeActions {
    auto_attach_remote: Vec<String>,
    replace_remote: Vec<String>,
    reattach_local: Vec<String>,
    release_cleaned_up: Vec<String>,
    close_failed_spawn: Vec<String>,
}

#[derive(Default, Debug, PartialEq, Eq)]
struct FleetLivenessActions {
    probe_alive: bool,
    release_cleaned_up: Vec<String>,
}

fn canonical_agent_target(name: &str, host: &str) -> String {
    format!("{name}@{host}")
}

fn agent_identity_of_panel(panel_id: &str, local_host: &str) -> Option<(String, String)> {
    if let Some(name) = panel_id.strip_prefix("gx-").filter(|s| !s.is_empty()) {
        if !local_host.is_empty() {
            return Some((name.to_owned(), local_host.to_owned()));
        }
        return None;
    }
    let (host, ns, term) = wall_core::conn::parse_remote_terminal_id(panel_id)?;
    if ns == "agents" {
        if let Some(name) = term.strip_prefix("agent-").filter(|s| !s.is_empty()) {
            return Some((name.to_owned(), host.to_owned()));
        }
    }
    None
}

fn has_non_empty_err(err: Option<&str>) -> bool {
    err.is_some_and(|s| !s.trim().is_empty())
}

fn push_unique(list: &mut Vec<String>, id: String) {
    if !list.contains(&id) {
        list.push(id);
    }
}

/// Maps explicit `BusEvent::Agent` lifecycle events onto panel actions with zero heuristics:
/// - `change == "spawned"`: remote agents auto-open (or swap in place when their panel is
///   already mounted, e.g. right after `reason == "replaced"`); already-mounted local `gx-*`
///   panels swap in place.
/// - `change == "removed"` + `reason == "cleanup"`: release the panel and store/group entry on
///   every host (local and remote, including kept `[exited]` cards).
/// - `change == "removed"` + `reason == "failed_spawn"`: cancel/close the pending or mounted
///   panel on every host.
/// - `change == "removed"` + `reason == "replaced"`: swap in place (keep panel, store, and group
///   untouched for the incoming `spawned` run).
fn plan_agent_change_events(
    wall: &Wall,
    local_host: &str,
    changes: &[BusAgentChange],
) -> AgentChangeActions {
    let mut actions = AgentChangeActions::default();
    if local_host.is_empty() {
        return actions;
    }
    for ev in changes {
        if ev.host.is_empty() || ev.agent.is_empty() {
            continue;
        }
        let is_local = ev.host == local_host;
        let panel_id = if is_local {
            wall_core::bus::agent_screen_id(&ev.agent)
        } else {
            format!("{}/agents/agent-{}", ev.host, ev.agent)
        };
        match ev.change.as_str() {
            "spawned" => {
                actions.release_cleaned_up.retain(|x| x != &panel_id);
                actions.close_failed_spawn.retain(|x| x != &panel_id);
                if is_local {
                    if wall.model().terminal(&panel_id).is_some() {
                        push_unique(&mut actions.reattach_local, panel_id);
                    }
                } else if wall.model().terminal(&panel_id).is_some() {
                    push_unique(&mut actions.replace_remote, panel_id);
                } else {
                    push_unique(&mut actions.auto_attach_remote, panel_id);
                }
            }
            "removed" => match ev.reason.as_str() {
                "cleanup" => {
                    actions.auto_attach_remote.retain(|x| x != &panel_id);
                    actions.replace_remote.retain(|x| x != &panel_id);
                    actions.reattach_local.retain(|x| x != &panel_id);
                    push_unique(&mut actions.release_cleaned_up, panel_id);
                }
                "failed_spawn" => {
                    actions.auto_attach_remote.retain(|x| x != &panel_id);
                    actions.replace_remote.retain(|x| x != &panel_id);
                    actions.reattach_local.retain(|x| x != &panel_id);
                    push_unique(&mut actions.close_failed_spawn, panel_id);
                }
                "replaced" => {
                    // Resume or revive closed the old run before opening the next: keep panel,
                    // position, and group in place for the incoming `spawned` event.
                }
                _ => {}
            },
            _ => {}
        }
    }
    actions
}

/// Reconciles explicit `BusEvent::Alive` host transitions and fresh snapshots:
/// - Tracks down/stale hosts and triggers an `Alive` mux probe whenever a down host comes back
///   online or a stale fleet recovers.
/// - Releases a panel ONLY when a reachable, error-free host explicitly reports `live: false`
///   for that agent (e.g. a boot-restored `[exited]` card cleaned up while the wall was off).
/// - NEVER decides spawn or removal by absence in a snapshot.
fn reconcile_fleet_liveness(
    wall: &Wall,
    sync: &mut FleetHostSync,
    snap: Option<&AgentsSnapshot>,
    stale: bool,
    alive_events: &[BusHostAlive],
) -> FleetLivenessActions {
    let mut actions = FleetLivenessActions::default();

    for ev in alive_events {
        if ev.host.is_empty() {
            continue;
        }
        if ev.up {
            if sync.down_hosts.remove(&ev.host) {
                actions.probe_alive = true;
            }
        } else {
            sync.down_hosts.insert(ev.host.clone());
        }
    }

    if stale {
        sync.was_stale = true;
        return actions;
    }
    if sync.was_stale {
        sync.was_stale = false;
        actions.probe_alive = true;
    }

    let Some(snap) = snap else {
        return actions;
    };
    let local_host = snap.host.as_deref().unwrap_or("");
    let mut known_hosts: BTreeSet<String> = BTreeSet::new();
    let mut errored_hosts: BTreeSet<String> = BTreeSet::new();

    if !local_host.is_empty() {
        known_hosts.insert(local_host.to_owned());
    }
    for u in &snap.unreachable_hosts {
        if !u.host.is_empty() {
            known_hosts.insert(u.host.clone());
            errored_hosts.insert(u.host.clone());
            sync.down_hosts.insert(u.host.clone());
        }
    }
    for h in &snap.hosts {
        if h.host.is_empty() {
            continue;
        }
        known_hosts.insert(h.host.clone());
        if !h.reachable {
            errored_hosts.insert(h.host.clone());
            sync.down_hosts.insert(h.host.clone());
        } else if has_non_empty_err(h.error.as_deref()) {
            errored_hosts.insert(h.host.clone());
        }
    }
    for a in &snap.agents {
        let host = a.host.as_deref().unwrap_or(local_host);
        if host.is_empty() {
            continue;
        }
        known_hosts.insert(host.to_owned());
        if !a.host_reachable {
            errored_hosts.insert(host.to_owned());
            sync.down_hosts.insert(host.to_owned());
        } else if has_non_empty_err(a.host_error.as_deref()) {
            errored_hosts.insert(host.to_owned());
        }
    }

    let healthy_reachable: BTreeSet<String> = known_hosts
        .iter()
        .filter(|h| !errored_hosts.contains(h.as_str()))
        .cloned()
        .collect();

    for host in &healthy_reachable {
        if sync.down_hosts.remove(host) {
            actions.probe_alive = true;
        }
    }

    // Explicit departed state (`live: false`) on a reachable, error-free host releases a mounted
    // panel or saved store entry (for example a boot-restored `[exited]` card whose agent was
    // cleaned up while the wall was off). Never removes by absence.
    let mut live_on_healthy: BTreeSet<String> = BTreeSet::new();
    let mut departed_on_healthy: BTreeSet<String> = BTreeSet::new();
    for a in &snap.agents {
        let host = a.host.as_deref().unwrap_or(local_host);
        if host.is_empty() || !healthy_reachable.contains(host) {
            continue;
        }
        let target = canonical_agent_target(&a.name, host);
        if a.live {
            live_on_healthy.insert(target);
        } else {
            departed_on_healthy.insert(target);
        }
    }

    let mut candidate_panels: BTreeSet<String> = wall.model().order().iter().cloned().collect();
    candidate_panels.extend(wall.store().known_terminal_ids());
    for panel_id in &candidate_panels {
        let Some((name, host)) = agent_identity_of_panel(panel_id, local_host) else {
            continue;
        };
        if !healthy_reachable.contains(&host) {
            continue;
        }
        let target = canonical_agent_target(&name, &host);
        if departed_on_healthy.contains(&target) && !live_on_healthy.contains(&target) {
            push_unique(&mut actions.release_cleaned_up, panel_id.clone());
        }
    }

    actions
}

struct RemoteAttachedItem {
    id: String,
    cols: u16,
    rows: u16,
    conn_state: wall_core::conn::PanelConnState,
    role: term_session::Role,
    restored: bool,
}

struct RemoteAttachFailedItem {
    id: String,
    error: term_session::RemoteAttachError,
    restored: bool,
}

#[derive(Default)]
struct SessionNewsOutcome {
    heard: bool,
    ui_heard: bool,
    ended_any: bool,
    remote_attached: Vec<RemoteAttachedItem>,
    remote_attach_failed: Vec<RemoteAttachFailedItem>,
}

fn apply_session_news<'a>(
    wall: &mut Wall,
    news: Vec<News>,
    now_ms: u64,
    screen_for: impl Fn(&str) -> Option<&'a Screen>,
    mut on_scrolled: impl FnMut(&str, u32, bool, bool, bool),
    mut on_unmounted: impl FnMut(&str),
) -> SessionNewsOutcome {
    let mut out = SessionNewsOutcome::default();
    for n in news {
        match n {
            News::Filled {
                id,
                resized,
                scrolled_top,
                within_margins,
                rewritten_cols,
            } => {
                wall_render::startup::mark_once("first_repaint_applied");
                if let Some(screen) = screen_for(&id) {
                    on_scrolled(
                        &id,
                        scrolled_top,
                        resized,
                        within_margins,
                        screen.modes.alt_screen,
                    );
                    let gen_before = wall.model().generation();
                    let meta_changed = wall.terminal_screen_filled(
                        &id,
                        screen,
                        ScreenFillDelta {
                            resized,
                            scrolled_top,
                            within_margins,
                            rewritten_cols: &rewritten_cols,
                        },
                    );
                    out.heard |= meta_changed;
                    if wall.model().generation() != gen_before {
                        out.ui_heard = true;
                    }
                }
            }
            News::Resized { id, cols, rows } => {
                wall.terminal_resized(&id, u32::from(cols), u32::from(rows));
                out.heard = true;
                out.ui_heard = true;
            }
            News::Title { id, title } => {
                wall.terminal_title(&id, title);
                out.heard = true;
                out.ui_heard = true;
            }
            News::Modes { id, modes } => {
                wall.terminal_modes(&id, modes);
                out.heard = true;
            }
            News::ConnState { id, state } => {
                if wall.terminal_conn_state(&id, state) {
                    out.heard = true;
                    out.ui_heard = true;
                }
            }
            News::Role { id, role, owner } => {
                log::debug!("terminal {id} role -> {role:?} (owner={owner:?})");
                if wall.terminal_role(&id, map_panel_role(role)) {
                    out.heard = true;
                    out.ui_heard = true;
                }
            }
            News::Reconnecting { planned, reason } => {
                log::warn!("termd reconnecting (planned={planned}): {reason}");
                wall.set_connected(false);
                if planned {
                    wall.on_termd_disconnected(true, now_ms);
                } else {
                    wall.on_termd_holder_waiting(now_ms);
                }
                out.heard = true;
                out.ui_heard = true;
            }
            News::Reconnected { instance, features } => {
                wall.on_termd_welcome(&instance, &features, now_ms);
                wall.set_connected(true);
                out.heard = true;
                out.ui_heard = true;
                out.ended_any = true;
            }
            News::Ended { id } => {
                // `g3d-termd` `Ended` means the program exited (not that an agent was cleaned up).
                // Route through `terminal_ended` so local `gx-` agents keep their store position
                // and group if resumed, and remote dismissible `[exited]` cards stay mounted until
                // explicitly dismissed or released by `reconcile_fleet_agents` on cleanup.
                wall.terminal_ended(&id);
                if wall.model().terminal(&id).is_none() {
                    on_unmounted(&id);
                }
                out.heard = true;
                out.ui_heard = true;
                out.ended_any = true;
            }
            News::Status(doc) => {
                let status_open = wall.store().status_window().open;
                let prev_state = wall.termd().state();
                let prev_terms = wall.termd().doc().map_or(0, |d| d.terminals.len());
                let prev_errors = wall.termd().doc().map_or(0, |d| d.errors.len());
                let _ = wall.on_termd_status(doc, now_ms);
                let next_state = wall.termd().state();
                if next_state == TermdState::Ok {
                    wall.set_connected(true);
                }
                let next_terms = wall.termd().doc().map_or(0, |d| d.terminals.len());
                let next_errors = wall.termd().doc().map_or(0, |d| d.errors.len());
                if status_open
                    || next_state != prev_state
                    || next_terms != prev_terms
                    || next_errors != prev_errors
                {
                    out.heard = true;
                    out.ui_heard = true;
                }
            }
            News::Disconnected { code, message } => {
                log::error!("termd is gone (code={code:?}): {message}");
                wall.set_connected(false);
                match code.as_deref() {
                    Some(term_session::code::BRAIN_FAILED) => wall.on_termd_brain_failed(now_ms),
                    Some(term_session::code::HOLDER_LOST) => wall.on_termd_socket_absent(now_ms),
                    Some(term_session::code::UNAVAILABLE) => {
                        wall.on_termd_socket_unreachable(now_ms)
                    }
                    // A namespace that left on purpose (`exiting`, or close after `daemon.exiting`)
                    // is distinguished from unexpected loss inside `TermdStatus::on_gone`.
                    _ => wall.on_termd_gone(now_ms),
                }
                out.heard = true;
                out.ui_heard = true;
            }
            News::RemoteAttached {
                id,
                cols,
                rows,
                conn_state,
                role,
                restored,
            } => {
                out.remote_attached.push(RemoteAttachedItem {
                    id,
                    cols,
                    rows,
                    conn_state,
                    role,
                    restored,
                });
                out.heard = true;
                out.ui_heard = true;
            }
            News::RemoteAttachFailed {
                id,
                error,
                restored,
            } => {
                out.remote_attach_failed.push(RemoteAttachFailedItem {
                    id,
                    error,
                    restored,
                });
                out.heard = true;
                out.ui_heard = true;
            }
            News::Notice { id, message } => {
                let label = wall.model().name_of(&id);
                wall.notify(&format!("{label}: {message}"));
                out.heard = true;
                out.ui_heard = true;
            }
        }
    }
    out
}

impl App {
    /// Take in what the terminals' reader thread queued.
    pub(super) fn pump(&mut self, request_redraw: bool) {
        let _perf = self.perf.pump_scope();
        let mut changed = false;
        let mut heard = false;
        let mut ui_heard = false;
        let mut ended_any = false;
        if let (Some(wall), Some(Terminals::Live(sessions))) = (&mut self.wall, &mut self.terms) {
            if let Some(ref rx) = self.mux_socket_rx {
                if let Ok(found) = rx.try_recv() {
                    self.mux_socket_rx = None;
                    if let Some(path) = found {
                        sessions.set_remote_mux_socket(path);
                    }
                }
            }
            sessions.set_live_status_updates(wall.store().status_window().open);
            let (sess_changed, news) = sessions.pump();
            changed = sess_changed;
            if changed {
                self.latency.pumped(Instant::now(), |id| {
                    sessions.screen(id).map(|s| s.generation)
                });
            }
            wall.set_agents_extra_connected(sessions.is_extra_connected("agents"));
            // Catch metadata-only scrollback updates (`ViewReply` offset/max or
            // `status_follow` scrollback_rows arriving after `Event::Repaint`).
            // Only request a redraw when a visible scrollback indicator (`viewing || offset > 0`)
            // changes; quiet live-bottom `max` updates must not wake/redraw an idle canvas.
            let mut live_count = 0usize;
            for id in sessions.ids() {
                live_count += 1;
                if let Some(sb) = sessions.scrollback(id) {
                    let next = wall_render::describe::TerminalScrollback {
                        offset: sb.offset,
                        max: sb.max,
                        viewing: sb.viewing,
                    };
                    let prev = self.scrollback_snapshot.get(id).copied();
                    if prev != Some(next) {
                        self.scrollback_snapshot.insert(id.to_owned(), next);
                        let was_visible = prev.is_some_and(|p| p.viewing || p.offset > 0);
                        let now_visible = next.viewing || next.offset > 0;
                        if was_visible || now_visible {
                            changed = true;
                        }
                    }
                }
            }
            if self.scrollback_snapshot.len() != live_count {
                let mut removed_visible = false;
                self.scrollback_snapshot.retain(|id, prev| {
                    let keep = sessions.screen(id).is_some();
                    if !keep && (prev.viewing || prev.offset > 0) {
                        removed_visible = true;
                    }
                    keep
                });
                if removed_visible {
                    changed = true;
                }
            }
            let now_ms = epoch_now_ms();
            let news_out = apply_session_news(
                wall,
                news,
                now_ms,
                |id| sessions.screen(id),
                |id, scrolled_top, resized, within_margins, alt_screen| {
                    if let Some(agents) = &mut self.agents {
                        agents.note_terminal_scrolled(
                            id,
                            scrolled_top,
                            resized,
                            within_margins,
                            alt_screen,
                        );
                    }
                },
                |id| {
                    self.render_ids
                        .remove_from(id, self.gfx.as_mut().map(|g| &mut g.renderer));
                },
            );
            heard |= news_out.heard;
            ui_heard |= news_out.ui_heard;
            ended_any |= news_out.ended_any;
            for item in news_out.remote_attached {
                self.pending_remote_attaches.remove(&item.id);
                if wall.model().terminal(&item.id).is_some() {
                    wall.terminal_role(&item.id, map_panel_role(item.role));
                    wall.terminal_conn_state(&item.id, item.conn_state);
                    wall.terminal_resized(&item.id, u32::from(item.cols), u32::from(item.rows));
                } else {
                    let mut appeared = if item.restored {
                        TerminalAppeared::adopted(
                            item.id.clone(),
                            u32::from(item.cols),
                            u32::from(item.rows),
                        )
                    } else {
                        TerminalAppeared::new(
                            item.id.clone(),
                            u32::from(item.cols),
                            u32::from(item.rows),
                        )
                    }
                    .with_conn_state(item.conn_state)
                    .with_role(map_panel_role(item.role));
                    if let Some(title) = sessions.default_title_for(&item.id) {
                        appeared = appeared.with_title(title);
                    }
                    wall.terminal_appeared(appeared);
                }
                ended_any = true;
            }
            for item in news_out.remote_attach_failed {
                let pending = self.pending_remote_attaches.remove(&item.id);
                if item.restored {
                    let fail_state = restored_remote_failure_state(&item.id, &item.error, now_ms);
                    if wall.model().terminal(&item.id).is_some() {
                        wall.terminal_conn_state(&item.id, fail_state);
                    } else {
                        let mut appeared = TerminalAppeared::adopted(item.id.clone(), 80, 24)
                            .with_role(wall_core::conn::PanelRole::Attach)
                            .with_conn_state(fail_state);
                        if let Some(title) = sessions.default_title_for(&item.id) {
                            appeared = appeared.with_title(title);
                        }
                        wall.terminal_appeared(appeared);
                    }
                } else if item.error.allows_unlinked_fallback() {
                    if let Some(fb) = pending
                        .and_then(|p| p.unlinked_fallback_argv.map(|argv| (argv, p.cols, p.rows)))
                    {
                        let (fallback_argv, cols, rows) = fb;
                        log::info!(
                            "remote mux attach of {} unavailable ({}); falling back to unlinked attach shell",
                            item.id,
                            item.error
                        );
                        revive_gone_termd(
                            wall,
                            sessions,
                            &mut self.render_ids,
                            self.gfx.as_mut().map(|g| &mut g.renderer),
                        );
                        match sessions.spawn(
                            Some(fallback_argv),
                            cols.min(u32::from(u16::MAX)) as u16,
                            rows.min(u32::from(u16::MAX)) as u16,
                        ) {
                            Ok((spawn_id, c, r)) => {
                                wall.rekey_pending_spawn(&item.id, &spawn_id);
                                wall.terminal_appeared(TerminalAppeared::new(
                                    spawn_id,
                                    u32::from(c),
                                    u32::from(r),
                                ));
                            }
                            Err(spawn_err) => {
                                wall.cancel_pending_spawn_for(&item.id);
                                log::error!(
                                    "the wall could not attach terminal {}: {spawn_err}",
                                    item.id
                                );
                                wall.notify(&format!("could not attach {}: {spawn_err}", item.id));
                            }
                        }
                    } else if matches!(
                        item.error,
                        term_session::RemoteAttachError::BridgeUnavailable(_)
                    ) {
                        // Direct `terminal.attach <host>/<ns>/<terminal>` while `agent bus run` is
                        // down: missing `mux.sock` is a link state, never a dead failure. Mount in
                        // `Reconnecting(BusDropped)` and keep queued on `SocketWatcher`.
                        let host = wall_core::conn::parse_remote_terminal_id(&item.id)
                            .map(|(h, _, _)| h.to_owned());
                        let recon = wall_core::conn::PanelConnState::Reconnecting {
                            reason: wall_core::conn::ReconnectReason::BusDropped,
                            host,
                        };
                        if wall.model().terminal(&item.id).is_some() {
                            wall.terminal_conn_state(&item.id, recon);
                        } else {
                            let mut appeared = TerminalAppeared::new(item.id.clone(), 80, 24)
                                .with_role(wall_core::conn::PanelRole::Attach)
                                .with_conn_state(recon);
                            if let Some(title) = sessions.default_title_for(&item.id) {
                                appeared = appeared.with_title(title);
                            }
                            wall.terminal_appeared(appeared);
                        }
                        let _ = sessions.attach_remote_restored(&item.id);
                    } else {
                        wall.cancel_pending_spawn_for(&item.id);
                        log::warn!(
                            "could not attach remote terminal {}: {}",
                            item.id,
                            item.error
                        );
                        wall.notify(&format!("could not attach {}: {}", item.id, item.error));
                    }
                } else {
                    wall.cancel_pending_spawn_for(&item.id);
                    log::warn!(
                        "could not attach remote terminal {}: {}",
                        item.id,
                        item.error
                    );
                    wall.notify(&format!("could not attach {}: {}", item.id, item.error));
                }
                ended_any = true;
            }
            if adopt_returned_termd(
                wall,
                sessions,
                &mut self.render_ids,
                self.gfx.as_mut().map(|g| &mut g.renderer),
            ) {
                heard = true;
                ui_heard = true;
                ended_any = true;
            }
            for id in sessions.take_external_appeared() {
                match sessions.adopt(&id) {
                    Ok((cols, rows)) => {
                        if wall.model().terminal(&id).is_some() {
                            // Swap in place (e.g. local `gx-*` `[exited]` card resumed/revived)
                            // without disturbing its canvas position or group cell.
                            if let Some(role) = sessions.role(&id) {
                                wall.terminal_role(&id, map_panel_role(role));
                            }
                            if let Some(state) = sessions.conn_state(&id) {
                                wall.terminal_conn_state(&id, state.clone());
                            }
                            wall.terminal_resized(&id, u32::from(cols), u32::from(rows));
                        } else {
                            let mut appeared = TerminalAppeared::adopted(
                                id.clone(),
                                u32::from(cols),
                                u32::from(rows),
                            );
                            if let Some(title) = sessions.default_title_for(&id) {
                                appeared = appeared.with_title(title);
                            }
                            if let Some(state) = sessions.conn_state(&id) {
                                appeared = appeared.with_conn_state(state.clone());
                            }
                            if let Some(role) = sessions.role(&id) {
                                appeared = appeared.with_role(map_panel_role(role));
                            }
                            wall.terminal_appeared(appeared);
                        }
                        heard = true;
                        ui_heard = true;
                    }
                    Err(e) => log::error!("{e}"),
                }
            }
        }
        if ended_any {
            self.refresh_termd_status();
        }
        if heard {
            self.apply_effects();
        }
        let mut agents_changed = false;
        let mut agents_ui_relevant = false;
        let now_ms = self.now_ms();
        let visible = self.agents_see_window();
        if let (Some(wall), Some(agents)) = (&mut self.wall, &mut self.agents) {
            if agents.has_open_views(wall) {
                if let Some(Terminals::Live(sessions)) = &self.terms {
                    agents.sync_sessions(sessions);
                }
            }
            agents.set_topbar_badge_shown(!wall.fullscreen().active());
            agents.set_visible(visible);
            agents_changed = agents.pump(wall, now_ms);
            if let Some(msg) = agents.take_notice() {
                wall.notify(&msg);
            }
            let agent_changes = agents.drain_agent_changes();
            let alive_events = agents.drain_host_alive();
            if agents_changed || !agent_changes.is_empty() || !alive_events.is_empty() {
                let snap = wall.bus_snapshot().cloned();
                let stale = wall.bus_stale().is_some();
                let local_host = snap.as_ref().and_then(|s| s.host.as_deref()).unwrap_or("");

                let change_actions = plan_agent_change_events(wall, local_host, &agent_changes);
                let liveness_actions = reconcile_fleet_liveness(
                    wall,
                    &mut self.fleet_sync,
                    snap.as_ref(),
                    stale,
                    &alive_events,
                );

                if liveness_actions.probe_alive {
                    if let Some(Terminals::Live(sessions)) = &self.terms {
                        sessions.probe_with_reason(Some("alive"));
                    }
                }
                let spawned_now: BTreeSet<String> = change_actions
                    .auto_attach_remote
                    .iter()
                    .chain(change_actions.replace_remote.iter())
                    .chain(change_actions.reattach_local.iter())
                    .cloned()
                    .collect();
                for id in change_actions.release_cleaned_up.into_iter().chain(
                    liveness_actions
                        .release_cleaned_up
                        .into_iter()
                        .filter(|id| !spawned_now.contains(id)),
                ) {
                    if wall.release_terminal(&id) {
                        self.pending_remote_attaches.remove(&id);
                        if let Some(Terminals::Live(sessions)) = &mut self.terms {
                            sessions.dismiss(&id);
                        }
                        self.render_ids
                            .remove_from(&id, self.gfx.as_mut().map(|g| &mut g.renderer));
                        agents_changed = true;
                        ui_heard = true;
                    }
                }
                for id in change_actions.close_failed_spawn {
                    self.pending_remote_attaches.remove(&id);
                    wall.cancel_pending_spawn_for(&id);
                    if let Some(Terminals::Live(sessions)) = &mut self.terms {
                        sessions.dismiss(&id);
                    }
                    if wall.release_terminal(&id) {
                        self.render_ids
                            .remove_from(&id, self.gfx.as_mut().map(|g| &mut g.renderer));
                        agents_changed = true;
                        ui_heard = true;
                    }
                }
                for remote_id in change_actions.replace_remote {
                    if let Some(Terminals::Live(sessions)) = &mut self.terms {
                        match sessions.replace_remote(&remote_id) {
                            Ok(term_session::RemoteAttachOutcome::Attached {
                                cols,
                                rows,
                                conn_state,
                                role,
                            }) => {
                                wall.terminal_role(&remote_id, map_panel_role(role));
                                wall.terminal_conn_state(&remote_id, conn_state);
                                wall.terminal_resized(&remote_id, u32::from(cols), u32::from(rows));
                                agents_changed = true;
                                ui_heard = true;
                            }
                            Ok(term_session::RemoteAttachOutcome::Pending) => {}
                            Err(err) => {
                                log::warn!("could not replace remote agent {remote_id}: {err}");
                            }
                        }
                    }
                }
                for local_id in change_actions.reattach_local {
                    if let Some(Terminals::Live(sessions)) = &mut self.terms {
                        if let Ok((cols, rows)) = sessions.reattach(&local_id) {
                            if let Some(role) = sessions.role(&local_id) {
                                wall.terminal_role(&local_id, map_panel_role(role));
                            }
                            if let Some(state) = sessions.conn_state(&local_id) {
                                wall.terminal_conn_state(&local_id, state.clone());
                            }
                            wall.terminal_resized(&local_id, u32::from(cols), u32::from(rows));
                            agents_changed = true;
                            ui_heard = true;
                        }
                    }
                }
                for remote_id in change_actions.auto_attach_remote {
                    let _ = wall.attach_terminal(&remote_id);
                    agents_changed = true;
                    ui_heard = true;
                }
                agents_ui_relevant = wall.store().sidebar().open
                    || wall.palette_open()
                    || wall.fleet_panel().open
                    || !wall.fullscreen().active()
                    || agents.has_open_views(wall);
            }
        }
        if let (Some(wall), Some(fp)) = (&mut self.wall, &mut self.focus_publisher) {
            let fp_changed = fp.update(wall);
            agents_changed |= fp_changed;
            agents_ui_relevant |= fp_changed;
        }
        if agents_changed {
            self.apply_effects();
        }
        if ui_heard || agents_ui_relevant {
            self.ui_epoch += 1;
        }
        if request_redraw && (changed || heard || agents_changed) {
            self.redraw();
        }
    }

    /// Whether the host window is currently visible on screen (not OS-occluded and not minimised
    /// or zero-sized). Independent of key-window focus (`WindowEvent::Focused`) and swapchain
    /// `Cst::Timeout` / `Cst::Occluded` draw throttling.
    fn is_window_visible(&self) -> bool {
        window_is_visible(
            self.window_occluded,
            self.win.is_minimized_or_zero(),
            self.gfx
                .as_ref()
                .is_some_and(|g| g.window.is_minimized() == Some(true)),
        )
    }

    /// Whether the agents feed takes the window as visible: it is, or
    /// `GLYPH_WALL_VISIBILITY=always` says to act as if it were.
    fn agents_see_window(&self) -> bool {
        self.agents_ignore_visibility || self.is_window_visible()
    }

    /// `app.where`'s `window` line: the window's visibility now, how many times it has been
    /// covered since it opened, and whether the agents feed follows it.
    pub(super) fn window_where_line(&self) -> String {
        format!(
            "window visible={} occluded={} covered={} agents_feed={}",
            u8::from(self.is_window_visible()),
            u8::from(self.window_occluded),
            self.times_covered,
            if self.agents_ignore_visibility {
                "always"
            } else {
                "window"
            }
        )
    }

    /// Push window visibility transitions to [`WallAgents`] immediately (without waiting for a
    /// redraw) so minimising or occluding an idle wall tears down pixel-only feeds at once and
    /// restoring visibility kicks off its single fresh read right away.
    pub(super) fn sync_agents_visibility(&mut self) {
        let visible = self.agents_see_window();
        let now_ms = self.now_ms();
        let mut agents_changed = false;
        if let (Some(wall), Some(agents)) = (&mut self.wall, &mut self.agents) {
            if agents.is_visible() == visible {
                return;
            }
            agents.set_visible(visible);
            agents_changed = agents.pump(wall, now_ms);
            if let Some(msg) = agents.take_notice() {
                wall.notify(&msg);
            }
        }
        if agents_changed {
            self.apply_effects();
            self.ui_epoch += 1;
        }
    }
}

/// `GLYPH_WALL_VISIBILITY`'s value: `always` keeps the agents feed running while the window is
/// covered or minimised, for smoke scripts on a person's desktop, where any window may cover
/// theirs; unset, empty or `window` leaves the feed following the window. Any other value is
/// an `Err` with the warning to print: the caller falls back to following the window, so a
/// typo is said out loud rather than bringing back a covered smoke's failures in silence.
pub(super) fn agents_ignore_visibility(value: Option<&str>) -> Result<bool, String> {
    match value.map(str::trim) {
        None | Some("") => Ok(false),
        Some(v) if v.eq_ignore_ascii_case("window") => Ok(false),
        Some(v) if v.eq_ignore_ascii_case("always") => Ok(true),
        Some(v) => Err(format!(
            "wall: GLYPH_WALL_VISIBILITY={v:?} is not `always` or `window`; \
             the agents feed follows the window (it stops while the window is covered)"
        )),
    }
}

/// Whether the host window is currently visible on screen (not occluded and not minimised or
/// zero-sized). Independent of key-window focus (`WindowEvent::Focused`).
fn window_is_visible(occluded: bool, minimized_or_zero: bool, window_minimized: bool) -> bool {
    !occluded && !minimized_or_zero && !window_minimized
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_visibility_tracks_occlusion_and_minimise() {
        assert!(window_is_visible(false, false, false));
        assert!(!window_is_visible(true, false, false));
        assert!(!window_is_visible(false, true, false));
        assert!(!window_is_visible(false, false, true));
        assert!(!window_is_visible(true, true, true));
    }

    #[test]
    fn only_glyph_wall_visibility_always_keeps_the_agents_feed_on_a_hidden_window() {
        assert_eq!(agents_ignore_visibility(Some("always")), Ok(true));
        assert_eq!(agents_ignore_visibility(Some("ALWAYS")), Ok(true));
        assert_eq!(agents_ignore_visibility(Some(" always ")), Ok(true));
        assert_eq!(agents_ignore_visibility(None), Ok(false));
        assert_eq!(agents_ignore_visibility(Some("")), Ok(false));
        assert_eq!(agents_ignore_visibility(Some("window")), Ok(false));
        assert_eq!(agents_ignore_visibility(Some(" Window ")), Ok(false));
        // Anything else is said out loud, naming the value and what the wall does instead.
        for typo in ["alwyas", "yes", "1", "true", "always,"] {
            let warning = agents_ignore_visibility(Some(typo)).expect_err(typo);
            assert!(
                warning.contains(&format!("{typo:?}")) && warning.contains("follows the window"),
                "{typo}: {warning}"
            );
        }
    }

    #[test]
    fn session_news_wires_conn_state_reconnecting_disconnected_and_dismissible_ended_into_wall() {
        use wall_core::conn::{LostReason, PanelConnState, PanelExitInfo, ReconnectReason};
        use wall_core::model::WallEffect;
        use wall_core::status::TermdState;
        use wall_core::store::{Storage, WallStore};
        use wall_core::wall::{Wall, WallOptions};

        struct NullStorage;
        impl Storage for NullStorage {
            fn load(&self, _scope: &str) -> std::io::Result<Option<Vec<u8>>> {
                Ok(None)
            }
            fn save(&self, _scope: &str, _bytes: &[u8]) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut wall = Wall::new(
            WallStore::with_storage(Box::new(NullStorage), "test"),
            WallOptions::default(),
        );
        wall.set_connected(true);
        wall.on_termd_welcome("inst-1", &["raw", "key", "paste"], 1_000);
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
        wall.terminal_appeared(TerminalAppeared::new("peer-a/rs-wall/t2", 80, 24));
        wall.drain_effects();

        let mut unmounted: Vec<String> = Vec::new();
        let no_screen = |_: &str| None;

        // 1. Primary reconnect: `News::Reconnecting` + `News::ConnState` drive Wall state so
        //    `terminal.retry` succeeds, `terminal.dismiss` refuses local primary reconnecting,
        //    and `termd` enters `Restarting` with `connected == false`.
        let out = apply_session_news(
            &mut wall,
            vec![
                News::Reconnecting {
                    planned: true,
                    reason: "upgrade".into(),
                },
                News::ConnState {
                    id: "t1".into(),
                    state: PanelConnState::Reconnecting {
                        reason: ReconnectReason::TermdRestart,
                        host: None,
                    },
                },
            ],
            2_000,
            no_screen,
            |_, _, _, _, _| {},
            |id| unmounted.push(id.to_owned()),
        );
        assert!(out.heard && out.ui_heard);
        assert!(!wall.model().connected());
        assert_eq!(wall.termd().state(), TermdState::Restarting);
        assert!(matches!(
            wall.model().terminal("t1").unwrap().conn_state,
            PanelConnState::Reconnecting {
                reason: ReconnectReason::TermdRestart,
                host: None,
            }
        ));
        wall.drain_effects();
        let retry_reply = wall.run("terminal.retry t1");
        assert!(!retry_reply.is_err(), "{}", retry_reply.text);
        assert!(wall
            .drain_effects()
            .contains(&WallEffect::RetryTerminal { id: "t1".into() }));
        assert!(
            wall.run("terminal.dismiss t1").is_err(),
            "local primary Reconnecting terminal must not be dismissed"
        );

        // 2. Primary recovers: `News::Reconnected` + `News::ConnState(Live)` restore Live state.
        apply_session_news(
            &mut wall,
            vec![
                News::Reconnected {
                    instance: "inst-1".into(),
                    features: vec!["raw".into(), "key".into(), "paste".into()],
                },
                News::ConnState {
                    id: "t1".into(),
                    state: PanelConnState::Live {
                        instance: "inst-1".into(),
                        generation: 2,
                    },
                },
            ],
            3_000,
            no_screen,
            |_, _, _, _, _| {},
            |id| unmounted.push(id.to_owned()),
        );
        assert!(wall.model().connected());
        assert_eq!(wall.termd().state(), TermdState::Ok);
        assert!(wall.model().terminal("t1").unwrap().conn_state.is_live());
        assert!(wall.run("terminal.retry t1").is_err());

        // 3. `brain_failed`: `News::Disconnected { code: BRAIN_FAILED }` + `News::ConnState(Lost)`
        //    sets `TermdState::Failed` and keeps `t1` mounted in `Lost(BrainFailed)`.
        apply_session_news(
            &mut wall,
            vec![
                News::Disconnected {
                    code: Some(term_session::code::BRAIN_FAILED.into()),
                    message: "brain crashed 5 times".into(),
                },
                News::ConnState {
                    id: "t1".into(),
                    state: PanelConnState::Lost {
                        reason: LostReason::BrainFailed,
                        host: None,
                        detail: "brain crashed 5 times".into(),
                    },
                },
            ],
            4_000,
            no_screen,
            |_, _, _, _, _| {},
            |id| unmounted.push(id.to_owned()),
        );
        assert!(!wall.model().connected());
        assert_eq!(wall.termd().state(), TermdState::Failed);
        assert!(matches!(
            wall.model().terminal("t1").unwrap().conn_state,
            PanelConnState::Lost {
                reason: LostReason::BrainFailed,
                ..
            }
        ));

        // 4. Remote `[exited]` card: `News::ConnState(Ended { dismissible: true })` + `News::Ended`
        //    keeps the panel mounted AND does not invoke `on_unmounted` (keeping render_ids),
        //    and `wall.close` emits `DismissTerminal` (never `KillTerminal`).
        apply_session_news(
            &mut wall,
            vec![
                News::ConnState {
                    id: "peer-a/rs-wall/t2".into(),
                    state: PanelConnState::Ended {
                        exit: Some(PanelExitInfo {
                            code: Some(0),
                            signal: None,
                        }),
                        ended_at_ms: Some(1_796_662_800_000),
                        ended_at_approx: false,
                        dismissible: true,
                    },
                },
                News::Ended {
                    id: "peer-a/rs-wall/t2".into(),
                },
            ],
            5_000,
            no_screen,
            |_, _, _, _, _| {},
            |id| unmounted.push(id.to_owned()),
        );
        assert!(
            wall.model().terminal("peer-a/rs-wall/t2").is_some(),
            "dismissible remote [exited] card must stay mounted across News::Ended"
        );
        assert!(
            unmounted.is_empty(),
            "render_ids must not be freed while dismissible [exited] card remains mounted"
        );
        wall.drain_effects();
        let close_reply = wall.run("wall.close peer-a/rs-wall/t2");
        assert!(!close_reply.is_err(), "{}", close_reply.text);
        let eff = wall.drain_effects();
        assert!(eff.contains(&WallEffect::DismissTerminal {
            id: "peer-a/rs-wall/t2".into(),
        }));
        assert!(!eff
            .iter()
            .any(|e| matches!(e, WallEffect::KillTerminal { .. })));

        // 5. `UNAVAILABLE` and `HOLDER_LOST` route to `Unreachable` and `Absent`/`Lost`.
        apply_session_news(
            &mut wall,
            vec![News::Disconnected {
                code: Some(term_session::code::UNAVAILABLE.into()),
                message: "unsafe socket dir".into(),
            }],
            6_000,
            no_screen,
            |_, _, _, _, _| {},
            |id| unmounted.push(id.to_owned()),
        );
        assert_eq!(wall.termd().state(), TermdState::Unreachable);

        // 6. `News::Role` updates `wall-core` panel role, and `restored_remote_failure_state`
        //    preserves boot-restored panels as `Lost` / dismissible `Ended` cards.
        apply_session_news(
            &mut wall,
            vec![News::Role {
                id: "t1".into(),
                role: term_session::Role::Attach,
                owner: None,
            }],
            7_000,
            no_screen,
            |_, _, _, _, _| {},
            |id| unmounted.push(id.to_owned()),
        );
        assert_eq!(
            wall.model().terminal("t1").unwrap().role,
            wall_core::conn::PanelRole::Attach
        );
        assert!(matches!(
            restored_remote_failure_state(
                "peer-a/rs-wall/t1",
                &term_session::RemoteAttachError::NoHost("not linked".into()),
                7_000,
            ),
            PanelConnState::Lost {
                reason: LostReason::HostUnreachable,
                host: Some(h),
                ..
            } if h == "peer-a"
        ));
        assert!(matches!(
            restored_remote_failure_state(
                "peer-a/rs-wall/t1",
                &term_session::RemoteAttachError::NoTerminal("gone".into()),
                7_000,
            ),
            PanelConnState::Ended {
                ended_at_ms: Some(7_000),
                ended_at_approx: true,
                dismissible: true,
                ..
            }
        ));

        // 7. `News::Notice` surfaces a user-visible notice (e.g. refused `take` before resize).
        apply_session_news(
            &mut wall,
            vec![News::Notice {
                id: "t1".into(),
                message: "owned by another viewer".into(),
            }],
            8_000,
            no_screen,
            |_, _, _, _, _| {},
            |id| unmounted.push(id.to_owned()),
        );
        assert!(
            wall.snapshot()
                .notice
                .as_deref()
                .is_some_and(|s| s.contains("owned by another viewer")),
            "News::Notice must surface in wall notice: {:?}",
            wall.snapshot().notice
        );

        // 8. Missing `mux.sock` (`BridgeUnavailable`) restores as a link state
        //    `Reconnecting(BusDropped)`, never a fatal `Lost` card.
        assert!(matches!(
            restored_remote_failure_state(
                "peer-a/rs-wall/t1",
                &term_session::RemoteAttachError::BridgeUnavailable("bus down".into()),
                8_000,
            ),
            PanelConnState::Reconnecting {
                reason: ReconnectReason::BusDropped,
                host: Some(h),
            } if h == "peer-a"
        ));
    }

    #[test]
    fn explicit_agent_change_events_drive_spawn_replace_failed_spawn_and_cleanup_with_zero_heuristics(
    ) {
        use wall_core::bus::{AgentRecord, BusHostStatus, HostUnreachable};
        use wall_core::conn::{PanelConnState, PanelExitInfo, PanelRole};
        use wall_core::store::{Storage, WallStore};
        use wall_core::wall::{Wall, WallOptions};

        struct NullStorage;
        impl Storage for NullStorage {
            fn load(&self, _scope: &str) -> std::io::Result<Option<Vec<u8>>> {
                Ok(None)
            }
            fn save(&self, _scope: &str, _bytes: &[u8]) -> std::io::Result<()> {
                Ok(())
            }
        }

        let agent_ev = |host: &str, agent: &str, change: &str, reason: &str| BusAgentChange {
            host: host.into(),
            agent: agent.into(),
            change: change.into(),
            reason: reason.into(),
        };

        let mut wall = Wall::new(
            WallStore::with_storage(Box::new(NullStorage), "explicit-events"),
            WallOptions::default(),
        );
        // Saved remote panel plus local `gx-coder` panel in a group.
        wall.terminal_appeared(
            TerminalAppeared::adopted("peer-b/agents/agent-saved", 80, 24)
                .with_role(PanelRole::Attach),
        );
        wall.terminal_appeared(
            TerminalAppeared::adopted("gx-coder", 80, 24).with_role(PanelRole::Attach),
        );
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
        assert!(wall.run("wall.group gx-coder t1").text.starts_with("OK"));
        let saved_group = wall
            .groups()
            .group_of("gx-coder")
            .expect("gx-coder grouped")
            .to_owned();
        wall.drain_effects();

        // 1. Explicit `spawned` on a remote host auto-opens even if that host had zero prior agents!
        let a_spawn = plan_agent_change_events(
            &wall,
            "host-a",
            &[agent_ev("peer-empty", "first", "spawned", "")],
        );
        assert_eq!(
            a_spawn.auto_attach_remote,
            vec!["peer-empty/agents/agent-first"]
        );
        assert!(a_spawn.release_cleaned_up.is_empty());
        wall.terminal_appeared(
            TerminalAppeared::new("peer-empty/agents/agent-first", 80, 24)
                .with_role(PanelRole::Attach),
        );

        // 2. Local `gx-coder` AND remote `peer-empty/agents/agent-first` exit without cleanup:
        //    both hold dismissible `[exited]` cards and stay mounted across `News::Ended`.
        let ended_card = PanelConnState::Ended {
            exit: Some(PanelExitInfo {
                code: Some(0),
                signal: None,
            }),
            ended_at_ms: Some(1_796_662_800_000),
            ended_at_approx: false,
            dismissible: true,
        };
        apply_session_news(
            &mut wall,
            vec![
                News::ConnState {
                    id: "gx-coder".into(),
                    state: ended_card.clone(),
                },
                News::Ended {
                    id: "gx-coder".into(),
                },
                News::ConnState {
                    id: "peer-empty/agents/agent-first".into(),
                    state: ended_card,
                },
                News::Ended {
                    id: "peer-empty/agents/agent-first".into(),
                },
            ],
            1_000,
            |_| None,
            |_, _, _, _, _| {},
            |_| {},
        );
        assert!(wall.model().terminal("gx-coder").is_some());
        assert!(wall
            .model()
            .terminal("peer-empty/agents/agent-first")
            .is_some());

        // 3. `removed` with `reason: "replaced"` + `spawned` (resume/revive):
        //    MUST NOT release layout/group; MUST swap in place on BOTH local and remote!
        let a_replace = plan_agent_change_events(
            &wall,
            "host-a",
            &[
                agent_ev("host-a", "coder", "removed", "replaced"),
                agent_ev("host-a", "coder", "spawned", ""),
                agent_ev("peer-empty", "first", "removed", "replaced"),
                agent_ev("peer-empty", "first", "spawned", ""),
            ],
        );
        assert!(a_replace.release_cleaned_up.is_empty());
        assert!(a_replace.close_failed_spawn.is_empty());
        assert!(a_replace.auto_attach_remote.is_empty());
        assert_eq!(a_replace.reattach_local, vec!["gx-coder"]);
        assert_eq!(
            a_replace.replace_remote,
            vec!["peer-empty/agents/agent-first"]
        );
        assert_eq!(
            wall.groups().group_of("gx-coder").as_deref(),
            Some(saved_group.as_str())
        );

        // 4. `spawned` followed by `removed` with `reason: "failed_spawn"` in the same batch:
        //    cancels the auto-open and closes the pending panel.
        let a_fail = plan_agent_change_events(
            &wall,
            "host-a",
            &[
                agent_ev("peer-b", "boom", "spawned", ""),
                agent_ev("peer-b", "boom", "removed", "failed_spawn"),
            ],
        );
        assert!(a_fail.auto_attach_remote.is_empty());
        assert_eq!(a_fail.close_failed_spawn, vec!["peer-b/agents/agent-boom"]);

        // 5. `removed` with `reason: "cleanup"` releases on EVERY host (local & remote, including
        //    kept `[exited]` cards!).
        let a_cleanup = plan_agent_change_events(
            &wall,
            "host-a",
            &[
                agent_ev("host-a", "coder", "removed", "cleanup"),
                agent_ev("peer-empty", "first", "removed", "cleanup"),
            ],
        );
        assert_eq!(
            a_cleanup.release_cleaned_up,
            vec!["gx-coder", "peer-empty/agents/agent-first"]
        );
        for id in &a_cleanup.release_cleaned_up {
            assert!(wall.release_terminal(id));
        }
        assert!(wall.model().terminal("gx-coder").is_none());
        assert!(wall.groups().group_of("gx-coder").is_none());
        assert!(wall
            .model()
            .terminal("peer-empty/agents/agent-first")
            .is_none());

        // 6. Snapshots NEVER remove by absence — even ten consecutive empty snapshots on a
        //    reachable host release ZERO panels!
        let mut host_sync = FleetHostSync::default();
        let empty_snap = AgentsSnapshot {
            gen: 1,
            host: Some("host-a".into()),
            hosts: vec![BusHostStatus {
                host: "peer-b".into(),
                reachable: true,
                error: None,
            }],
            agents: Vec::new(),
            ..AgentsSnapshot::default()
        };
        for _ in 0..10 {
            let liveness =
                reconcile_fleet_liveness(&wall, &mut host_sync, Some(&empty_snap), false, &[]);
            assert!(
                liveness.release_cleaned_up.is_empty(),
                "snapshots must never remove panels by absence"
            );
        }

        // 7. Explicit `BusHostAlive { up: false }` followed by `up: true` fires `probe_alive`
        //    (while initial `up: true` on connect does NOT spuriously probe).
        let init_alive = reconcile_fleet_liveness(
            &wall,
            &mut host_sync,
            None,
            false,
            &[BusHostAlive {
                host: "peer-b".into(),
                up: true,
            }],
        );
        assert!(!init_alive.probe_alive);
        let down_alive = reconcile_fleet_liveness(
            &wall,
            &mut host_sync,
            None,
            false,
            &[BusHostAlive {
                host: "peer-b".into(),
                up: false,
            }],
        );
        assert!(!down_alive.probe_alive);
        let back_alive = reconcile_fleet_liveness(
            &wall,
            &mut host_sync,
            None,
            false,
            &[BusHostAlive {
                host: "peer-b".into(),
                up: true,
            }],
        );
        assert!(back_alive.probe_alive);

        // 8. Explicit `live: false` in a healthy snapshot releases a boot-restored `[exited]`
        //    card cleaned up while the wall was off, while skipping hosts with `error.is_some()`
        //    or in `unreachable_hosts`.
        let errored_snap = AgentsSnapshot {
            gen: 2,
            host: Some("host-a".into()),
            hosts: vec![BusHostStatus {
                host: "peer-b".into(),
                reachable: true,
                error: Some("read error".into()),
            }],
            unreachable_hosts: vec![HostUnreachable {
                host: "peer-down".into(),
                error: Some("offline".into()),
            }],
            agents: vec![AgentRecord {
                name: "saved".into(),
                host: Some("peer-b".into()),
                live: false,
                status: Some("ended".into()),
                host_reachable: true,
                ..AgentRecord::default()
            }],
            ..AgentsSnapshot::default()
        };
        let err_act =
            reconcile_fleet_liveness(&wall, &mut host_sync, Some(&errored_snap), false, &[]);
        assert!(err_act.release_cleaned_up.is_empty());

        let healthy_departed = AgentsSnapshot {
            gen: 3,
            host: Some("host-a".into()),
            hosts: vec![BusHostStatus {
                host: "peer-b".into(),
                reachable: true,
                error: None,
            }],
            agents: vec![AgentRecord {
                name: "saved".into(),
                host: Some("peer-b".into()),
                live: false,
                status: Some("ended".into()),
                host_reachable: true,
                ..AgentRecord::default()
            }],
            ..AgentsSnapshot::default()
        };
        let dep_act =
            reconcile_fleet_liveness(&wall, &mut host_sync, Some(&healthy_departed), false, &[]);
        assert_eq!(
            dep_act.release_cleaned_up,
            vec!["peer-b/agents/agent-saved"]
        );
    }
}
