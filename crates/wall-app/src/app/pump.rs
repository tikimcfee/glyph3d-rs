//! The per-wake pump: terminal news, termd state and the agent feeds into the wall.

use std::collections::{BTreeSet, HashMap};
use std::time::Instant;

use term_cells::Screen;
use wall_agents::{BusAgentChange, BusHostAlive, DepartedReads};
use wall_core::bus::AgentsSnapshot;
use wall_core::status::TermdState;
use wall_core::wall::{ScreenFillDelta, TerminalAppeared, TerminalStateUpdate, Wall};

use term_session::{News, Sessions};

use super::{
    epoch_now_ms, is_local_agent_panel_id,
    lifecycle::{adopt_returned_termd, revive_gone_termd},
    local_agent_panel_id, restored_remote_failure_state, App, PendingRemoteFallback, Terminals,
};

/// Tracks fleet host reachability, initial/reconnect/host-back seed gates, and early events
/// drained before `local_host` is known.
///
/// Zero heuristics:
/// - Live auto-open and panel release are driven strictly by explicit `BusEvent::Agent`
///   (`BusAgentChange`) events (`spawned`, `removed` + `cleanup` / `failed_spawn` / `replaced`).
/// - Routine snapshots NEVER release panels (neither by absence nor by `agent-manager-core`'s
///   in-place `live = false` flip on `removed(replaced)`).
/// - ONLY explicit departed rows (`!a.live && !a.ended_at.is_empty()` from a `--departed` read)
///   during an initial connect seed, a `BusLine::Connected` reconnect seed, or a host-back seed
///   release panels whose agents were cleaned up while the wall was off or disconnected.
#[derive(Default, Debug)]
pub(super) struct FleetHostSync {
    down_hosts: BTreeSet<String>,
    seeded_hosts: BTreeSet<String>,
    has_connected_once: bool,
    was_stale: bool,
    probed_reconnect: bool,
    pending_full_seed: bool,
    pending_host_seed: BTreeSet<String>,
    /// Panel ids that received an explicit `BusAgentChange { change: "spawned" }` and have not yet
    /// appeared as `live: true` in a snapshot (or been cleaned up), so an older in-flight
    /// `--departed` seed for a reused name cannot release the newly spawned panel.
    spawned_awaiting_live: BTreeSet<String>,
    deferred_changes: Vec<BusAgentChange>,
}

#[derive(Default, Debug, PartialEq, Eq)]
struct AgentChangeActions {
    auto_attach_remote: Vec<String>,
    /// `(remote_id, restored)`: `restored == true` when replacing a pending boot restore present
    /// in `WallStore` before it has mounted in `WallModel`.
    replace_remote: Vec<(String, bool)>,
    reattach_local: Vec<String>,
    allow_local_appear: Vec<String>,
    release_cleaned_up: Vec<String>,
    close_failed_spawn: Vec<String>,
}

#[derive(Default, Debug, PartialEq, Eq)]
struct FleetLivenessActions {
    probe_alive: bool,
    release_cleaned_up: Vec<String>,
}

#[derive(Default, Debug, PartialEq, Eq)]
struct FleetPumpResult {
    mutated: bool,
    probe_alive: bool,
}

struct FleetPumpInput<'a> {
    snap: Option<&'a AgentsSnapshot>,
    stale: bool,
    bus_connected: bool,
    departed_reads: &'a DepartedReads,
    agent_changes: Vec<BusAgentChange>,
    alive_events: &'a [BusHostAlive],
}

fn canonical_agent_target(name: &str, host: &str) -> String {
    format!("{name}@{}", host.to_ascii_lowercase())
}

fn panel_id_eq_case_folded(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (
        wall_core::conn::parse_remote_terminal_id(a),
        wall_core::conn::parse_remote_terminal_id(b),
    ) {
        (Some((ha, nsa, ta)), Some((hb, nsb, tb))) => {
            ha.eq_ignore_ascii_case(hb) && nsa == nsb && ta == tb
        }
        _ => false,
    }
}

/// Resolves a candidate canonical remote panel id against any already-mounted, stored, or pending
/// remote panel whose host differs only in ASCII casing (e.g., saved `"Peer-Mix/agents/agent-..."`
/// vs `rmuxai` event host `"peer-mix"`, M2), preventing duplicate panels and missed cleanups.
fn resolve_existing_remote_panel_id(
    candidate: &str,
    wall: &Wall,
    known_store: &BTreeSet<String>,
    pending_remote_attaches: &HashMap<String, PendingRemoteFallback>,
) -> String {
    if wall.model().terminal(candidate).is_some()
        || known_store.contains(candidate)
        || pending_remote_attaches.contains_key(candidate)
    {
        return candidate.to_owned();
    }
    if wall_core::conn::is_remote_terminal_id(candidate) {
        for existing in wall
            .model()
            .order()
            .iter()
            .map(String::as_str)
            .chain(known_store.iter().map(String::as_str))
            .chain(pending_remote_attaches.keys().map(String::as_str))
        {
            if panel_id_eq_case_folded(existing, candidate) {
                return existing.to_owned();
            }
        }
    }
    candidate.to_owned()
}

/// Resolves remote agent `(host, agent)` to its validated canonical `<host>/<ns>/<session>` panel
/// ID (A1), using `AgentRecord.{namespace, session}` when present in `snap` and falling back to
/// `<host>/agents/agent-<agent>`. Uses `wall_core::conn::remote_terminal_id` /
/// `remote_agent_terminal_id` so this builder matches `Wall::attach_agent` identically and never
/// produces an unvalidated panel id that `attach_remote_restored` would reject as `BadRequest`.
fn canonical_remote_agent_panel_id(
    host: &str,
    agent: &str,
    snap: Option<&AgentsSnapshot>,
) -> Option<String> {
    if let Some(rec) = snap.and_then(|s| {
        s.agents.iter().find(|a| {
            a.name == agent
                && a.host
                    .as_deref()
                    .is_some_and(|h| h.eq_ignore_ascii_case(host))
        })
    }) {
        let canonical_host = rec.host.as_deref().unwrap_or(host);
        let ns = rec
            .namespace
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("agents");
        if !rec.session.is_empty() {
            return wall_core::conn::remote_terminal_id(canonical_host, ns, &rec.session);
        }
        return wall_core::conn::remote_agent_terminal_id(canonical_host, &rec.name);
    }
    wall_core::conn::remote_agent_terminal_id(host, agent)
}

/// Plans idempotent A3 in-place conversions of legacy local SSH agent panels (local primary `tN`
/// panels whose `WallStore.attached(id)` is `<agent>@<remote_host>` for a host whose bus stream
/// link is currently up) into validated canonical `<remote_host>/<ns>/<session>` stream panels.
///
/// Safety gates:
/// - Never converts while `local_host` is unknown, `!stream_ready`, or `snap` is `None` (protects
///   working SSH panels before `Terminals::Live` connects or while `stream.sock` is unavailable).
/// - Never converts hosts whose bus stream link is not confirmed up (`host_link_up(host)` checks
///   `Sessions::bus_host_link_up(host) == Some(true)`), keeping SSH for unlinked, unreachable, or
///   pre-stream peers.
/// - Skips already-canonical remote panels, local `agents` extra-ns panels, and any record whose
///   fields fail canonical remote id validation (100% idempotent).
fn plan_legacy_ssh_conversions(
    wall: &Wall,
    local_host: &str,
    snap: Option<&AgentsSnapshot>,
    stream_ready: bool,
    host_link_up: impl Fn(&str) -> bool,
) -> Vec<(String, String)> {
    if local_host.is_empty() || !stream_ready {
        return Vec::new();
    }
    let Some(snap) = snap else {
        return Vec::new();
    };

    let mut candidates: BTreeSet<String> = wall.model().order().iter().cloned().collect();
    candidates.extend(wall.store().known_terminal_ids());

    let mut out = Vec::new();
    for old_id in candidates {
        if wall_core::conn::is_remote_terminal_id(&old_id) || is_local_agent_panel_id(&old_id) {
            continue;
        }
        let Some(target) = wall.store().attached(&old_id) else {
            continue;
        };
        let Some((agent, host)) = target.split_once('@') else {
            continue;
        };
        let (agent, host) = (agent.trim(), host.trim());
        if agent.is_empty()
            || host.is_empty()
            || host.eq_ignore_ascii_case(local_host)
            || !host_link_up(host)
        {
            continue;
        }
        let Some(canonical) = canonical_remote_agent_panel_id(host, agent, Some(snap)) else {
            log::warn!(
                "skipping legacy SSH conversion for {old_id} ({target}): invalid canonical remote id"
            );
            continue;
        };
        if canonical != old_id {
            out.push((old_id, canonical));
        }
    }
    out
}

/// Executes A3 in-place legacy SSH panel conversions against a live [`Sessions`] handle.
///
/// Safe execution order per candidate `(old_id, canonical_id)`:
/// 1. Validate and start/confirm the canonical remote attach FIRST (if not already mounted).
///    On synchronous `Err`, leave the legacy SSH shell and `WallStore` untouched.
/// 2. Synchronously kill the legacy local primary SSH shell (`Sessions::kill_primary_sync`).
///    If the local primary hub is down/reconnecting, roll back any newly started remote handle
///    and leave `WallStore` untouched so the next pump retries once local `termd` recovers.
/// 3. Atomically rekey `WallStore` + `Groups` and unmount `old_id`, preserving focus, and mount
///    the canonical panel immediately if `attach_remote_restored` completed synchronously.
fn run_legacy_ssh_conversions(
    wall: &mut Wall,
    sessions: &mut Sessions,
    local_host: &str,
    snap: Option<&AgentsSnapshot>,
    mut on_unmounted: impl FnMut(&str),
) -> bool {
    if !sessions.is_bus_stream_serving() {
        return false;
    }
    let conversions = plan_legacy_ssh_conversions(wall, local_host, snap, true, |host| {
        sessions.bus_host_link_up(host) == Some(true)
    });
    let mut mutated = false;
    for (old_id, canonical_id) in conversions {
        let canonical_already_mounted = wall.model().terminal(&canonical_id).is_some();
        let canonical_had_session = sessions.has_remote_pending_or_live(&canonical_id);

        // Step 1: start/confirm canonical attach BEFORE killing the legacy SSH shell or mutating
        // `WallStore`, so any synchronous failure keeps the working SSH panel intact.
        let attached_outcome = if !canonical_already_mounted {
            match sessions.attach_remote_restored(&canonical_id) {
                Ok(outcome) => Some(outcome),
                Err(err) => {
                    log::warn!(
                        "legacy SSH conversion {old_id} -> {canonical_id} attach failed (keeping legacy SSH panel): {err}"
                    );
                    continue;
                }
            }
        } else {
            None
        };

        // Step 2: synchronously kill the legacy local SSH shell BEFORE rekeying `WallStore` so an
        // unreachable/reconnecting local hub can never leave an orphaned live shell next boot.
        if let Err(err) = sessions.kill_primary_sync(&old_id) {
            log::warn!(
                "legacy SSH conversion {old_id} -> {canonical_id} kill failed (will retry when local termd is writable): {err}"
            );
            if !canonical_already_mounted && !canonical_had_session {
                sessions.dismiss(&canonical_id);
            }
            continue;
        }

        // Step 3: atomically rekey `WallStore` + `Groups` and unmount `old_id`.
        if !wall.rekey_legacy_ssh_panel(&old_id, &canonical_id) {
            continue;
        }
        on_unmounted(&old_id);
        mutated = true;

        if let Some(term_session::RemoteAttachOutcome::Attached {
            cols,
            rows,
            conn_state,
            role,
        }) = attached_outcome
        {
            let mut appeared =
                TerminalAppeared::adopted(canonical_id.clone(), u32::from(cols), u32::from(rows))
                    .with_conn_state(super::conn_state_to_wall(&conn_state))
                    .with_role(role)
                    .with_owner(sessions.owner(&canonical_id).cloned())
                    .with_last_writer(sessions.last_writer(&canonical_id).cloned());
            if let Some(title) = sessions.default_title_for(&canonical_id) {
                appeared = appeared.with_title(title);
            }
            wall.terminal_appeared(appeared);
        }
    }
    mutated
}

fn agent_identity_of_panel(panel_id: &str, local_host: &str) -> Option<(String, String)> {
    let agent = wall_core::names::agent_of_terminal_id(panel_id)?;
    match agent.split_once('@') {
        Some((name, host)) => Some((name.to_owned(), host.to_owned())),
        None => (!local_host.is_empty()).then(|| (agent, local_host.to_owned())),
    }
}

fn has_non_empty_err(err: Option<&str>) -> bool {
    err.is_some_and(|s| !s.trim().is_empty())
}

fn push_unique(list: &mut Vec<String>, id: String) {
    if !list.contains(&id) {
        list.push(id);
    }
}

fn push_unique_replace(list: &mut Vec<(String, bool)>, id: String, restored: bool) {
    if let Some(existing) = list.iter_mut().find(|(k, _)| k == &id) {
        existing.1 |= restored;
    } else {
        list.push((id, restored));
    }
}

/// Maps explicit `BusEvent::Agent` lifecycle events onto panel actions with zero heuristics:
/// - Events arriving before `local_host` is known are buffered in `sync.deferred_changes` and
///   flushed in order as soon as `local_host` arrives (never dropped).
/// - `change == "spawned"`: remote agents auto-open (or swap in place when already in `WallModel`,
///   `WallStore`, or `pending_remote_attaches`); local agents reattach/swap in place (or clear any
///   stale detach mark via `allow_local_appear` so `status_follow` opens/swaps them when termd
///   publishes `agent-<name>`).
/// - `change == "removed"` + `reason == "cleanup"`: release the panel, pending attach, and
///   store/group entry on every host (local and remote, including kept `[exited]` cards).
/// - `change == "removed"` + `reason == "failed_spawn"`: cancel/close the pending or mounted
///   panel on every host.
/// - `change == "removed"` + `reason == "replaced"`: swap in place (keep panel, store, and group
///   untouched for the incoming `spawned` run, even across separate pumps).
fn plan_agent_change_events(
    wall: &Wall,
    local_host: &str,
    sync: &mut FleetHostSync,
    pending_remote_attaches: &HashMap<String, PendingRemoteFallback>,
    changes: Vec<BusAgentChange>,
) -> AgentChangeActions {
    let mut actions = AgentChangeActions::default();
    if local_host.is_empty() {
        sync.deferred_changes.extend(changes);
        return actions;
    }
    let known_store = wall.store().known_terminal_ids();
    let snap = wall.bus_snapshot();
    let ordered = std::mem::take(&mut sync.deferred_changes)
        .into_iter()
        .chain(changes);
    for ev in ordered {
        if ev.host.is_empty() || ev.agent.is_empty() {
            continue;
        }
        let is_local = ev.host.eq_ignore_ascii_case(local_host);
        let panel_id = if is_local {
            local_agent_panel_id(&ev.agent)
        } else {
            let Some(pid) = canonical_remote_agent_panel_id(&ev.host, &ev.agent, snap) else {
                continue;
            };
            resolve_existing_remote_panel_id(&pid, wall, &known_store, pending_remote_attaches)
        };
        let in_model = wall.model().terminal(&panel_id).is_some();
        let in_store = known_store.contains(&panel_id);
        match ev.change.as_str() {
            "spawned" => {
                sync.spawned_awaiting_live.insert(panel_id.clone());
                actions.release_cleaned_up.retain(|x| x != &panel_id);
                actions.close_failed_spawn.retain(|x| x != &panel_id);
                if is_local {
                    if in_model || in_store {
                        push_unique(&mut actions.reattach_local, panel_id);
                    } else {
                        push_unique(&mut actions.allow_local_appear, panel_id);
                    }
                } else if in_model {
                    actions.auto_attach_remote.retain(|x| x != &panel_id);
                    push_unique_replace(&mut actions.replace_remote, panel_id, false);
                } else if in_store {
                    actions.auto_attach_remote.retain(|x| x != &panel_id);
                    push_unique_replace(&mut actions.replace_remote, panel_id, true);
                } else if pending_remote_attaches.contains_key(&panel_id) {
                    actions.auto_attach_remote.retain(|x| x != &panel_id);
                    push_unique_replace(&mut actions.replace_remote, panel_id, false);
                } else {
                    push_unique(&mut actions.auto_attach_remote, panel_id);
                }
            }
            "removed" => match ev.reason.as_str() {
                "cleanup" => {
                    sync.spawned_awaiting_live.remove(&panel_id);
                    actions.auto_attach_remote.retain(|x| x != &panel_id);
                    actions.replace_remote.retain(|(x, _)| x != &panel_id);
                    actions.reattach_local.retain(|x| x != &panel_id);
                    actions.allow_local_appear.retain(|x| x != &panel_id);
                    push_unique(&mut actions.release_cleaned_up, panel_id);
                }
                "failed_spawn" => {
                    sync.spawned_awaiting_live.remove(&panel_id);
                    actions.auto_attach_remote.retain(|x| x != &panel_id);
                    actions.replace_remote.retain(|(x, _)| x != &panel_id);
                    actions.reattach_local.retain(|x| x != &panel_id);
                    actions.allow_local_appear.retain(|x| x != &panel_id);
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

/// Reconciles explicit `BusLine::Connected`, `BusEvent::Alive` host transitions, and seed
/// snapshots:
/// - Fires a single deduplicated `probe_alive` when a down host returns online or the bus
///   reconnects after an outage.
/// - Seeds departed agents ONLY on initial host connect, `BusLine::Connected` reconnect, or
///   host-back recovery, and ONLY from explicit departed rows (`!a.live && !a.ended_at.is_empty()`)
///   returned by a `--departed` read on a healthy, error-free host.
/// - NEVER acts on routine snapshots, absence, or `agent-manager-core`'s in-place `live = false`
///   flip (which leaves `ended_at` empty on `removed(replaced)`).
fn reconcile_fleet_liveness(
    wall: &Wall,
    sync: &mut FleetHostSync,
    snap: Option<&AgentsSnapshot>,
    stale: bool,
    bus_connected: bool,
    departed_reads: &DepartedReads,
    alive_events: &[BusHostAlive],
) -> FleetLivenessActions {
    let mut actions = FleetLivenessActions::default();

    if bus_connected {
        if sync.has_connected_once {
            actions.probe_alive = true;
            sync.probed_reconnect = true;
            sync.pending_full_seed = true;
        } else {
            sync.has_connected_once = true;
        }
    }

    for ev in alive_events {
        if ev.host.is_empty() {
            continue;
        }
        let host_key = ev.host.to_ascii_lowercase();
        if ev.up {
            if sync.down_hosts.remove(&host_key) {
                actions.probe_alive = true;
                sync.pending_host_seed.insert(host_key);
            }
        } else {
            sync.down_hosts.insert(host_key.clone());
            sync.pending_host_seed.remove(&host_key);
        }
    }

    if stale {
        sync.was_stale = true;
        return actions;
    }
    if sync.was_stale {
        sync.was_stale = false;
        if !std::mem::take(&mut sync.probed_reconnect) {
            actions.probe_alive = true;
        }
    } else {
        sync.probed_reconnect = false;
    }

    let Some(snap) = snap else {
        return actions;
    };
    let local_host = snap.host.as_deref().unwrap_or("");
    let mut known_hosts: BTreeSet<String> = BTreeSet::new();
    let mut errored_hosts: BTreeSet<String> = BTreeSet::new();
    let mut unreachable_in_snap: BTreeSet<String> = BTreeSet::new();

    if !local_host.is_empty() {
        known_hosts.insert(local_host.to_ascii_lowercase());
    }
    for u in &snap.unreachable_hosts {
        if !u.host.is_empty() {
            let h = u.host.to_ascii_lowercase();
            known_hosts.insert(h.clone());
            errored_hosts.insert(h.clone());
            unreachable_in_snap.insert(h);
        }
    }
    for h in &snap.hosts {
        if h.host.is_empty() {
            continue;
        }
        let host_key = h.host.to_ascii_lowercase();
        known_hosts.insert(host_key.clone());
        if !h.reachable {
            errored_hosts.insert(host_key.clone());
            unreachable_in_snap.insert(host_key);
        } else if has_non_empty_err(h.error.as_deref()) {
            errored_hosts.insert(host_key);
        }
    }
    for a in &snap.agents {
        let host = a.host.as_deref().unwrap_or(local_host);
        if host.is_empty() {
            continue;
        }
        let host_key = host.to_ascii_lowercase();
        known_hosts.insert(host_key.clone());
        if a.live && !a.name.is_empty() {
            if host.eq_ignore_ascii_case(local_host) {
                sync.spawned_awaiting_live
                    .remove(&local_agent_panel_id(&a.name));
            } else if let Some(pid) = canonical_remote_agent_panel_id(host, &a.name, Some(snap)) {
                sync.spawned_awaiting_live
                    .retain(|x| !panel_id_eq_case_folded(x, &pid));
            }
        }
        if !a.host_reachable {
            errored_hosts.insert(host_key.clone());
            unreachable_in_snap.insert(host_key);
        } else if has_non_empty_err(a.host_error.as_deref()) {
            errored_hosts.insert(host_key);
        }
    }

    // Do not re-mark a host down from a stale pre-read snapshot while `BusHostAlive { up: true }`
    // already brought it back and armed its host-back seed (avoids probing twice).
    for host in &unreachable_in_snap {
        if !sync.pending_host_seed.contains(host) {
            sync.down_hosts.insert(host.clone());
        }
    }

    let healthy_reachable: BTreeSet<String> = known_hosts
        .iter()
        .filter(|h| !errored_hosts.contains(h.as_str()))
        .cloned()
        .collect();

    let mut seed_hosts: BTreeSet<String> = BTreeSet::new();

    // Gate reconnect, host-back, and initial seeds strictly on matching scoped `--departed` reads
    // (never on `snap.gen`, and never letting a per-host departed read for host X complete host
    // Y's host-back seed or a fleet-wide reconnect seed).
    if sync.pending_full_seed && departed_reads.full {
        seed_hosts.extend(healthy_reachable.iter().cloned());
        sync.pending_full_seed = false;
    }

    for host in &healthy_reachable {
        let host_departed = departed_reads.covers_host(host);
        if sync.down_hosts.remove(host) {
            actions.probe_alive = true;
            if host_departed {
                seed_hosts.insert(host.clone());
            } else {
                sync.pending_host_seed.insert(host.clone());
            }
        }
        if host_departed && sync.seeded_hosts.insert(host.clone()) {
            seed_hosts.insert(host.clone());
        }
        if host_departed && sync.pending_host_seed.remove(host) {
            seed_hosts.insert(host.clone());
        }
    }

    if seed_hosts.is_empty() {
        return actions;
    }

    // Explicit departed seed (connect / BusConnected reconnect / host-back ONLY):
    // requires BOTH `!a.live` AND non-empty `a.ended_at` from a real `--departed` read so
    // `agent-manager-core`'s in-place `live = false` flip on `removed(replaced)` can never release
    // a panel.
    let mut live_on_seed: BTreeSet<String> = BTreeSet::new();
    let mut departed_with_ended_at: BTreeSet<String> = BTreeSet::new();
    for a in &snap.agents {
        let host = a.host.as_deref().unwrap_or(local_host);
        if host.is_empty() || !seed_hosts.contains(&host.to_ascii_lowercase()) {
            continue;
        }
        let target = canonical_agent_target(&a.name, host);
        if a.live {
            live_on_seed.insert(target);
        } else if !a.ended_at.trim().is_empty() {
            departed_with_ended_at.insert(target);
        }
    }

    let mut candidate_panels: BTreeSet<String> = wall.model().order().iter().cloned().collect();
    candidate_panels.extend(wall.store().known_terminal_ids());
    for panel_id in &candidate_panels {
        if sync
            .spawned_awaiting_live
            .iter()
            .any(|x| panel_id_eq_case_folded(x, panel_id))
        {
            continue;
        }
        let Some((name, host)) = agent_identity_of_panel(panel_id, local_host) else {
            continue;
        };
        if !seed_hosts.contains(&host.to_ascii_lowercase()) {
            continue;
        }
        let target = canonical_agent_target(&name, &host);
        if departed_with_ended_at.contains(&target) && !live_on_seed.contains(&target) {
            push_unique(&mut actions.release_cleaned_up, panel_id.clone());
        }
    }

    actions
}

/// Applies one completed remote attach item onto `wall` inline during `apply_session_news`
/// (swapping in place if already mounted, else mounting as `adopted` or `new`) and clears any
/// remembered unlinked fallback entry, preserving FIFO ordering ahead of any subsequent
/// `News::State` in the same `pump()` batch (R5).
fn apply_remote_attached_item(
    wall: &mut Wall,
    sessions: &Sessions,
    pending_remote_attaches: &mut HashMap<String, PendingRemoteFallback>,
    item: RemoteAttachedItem,
) {
    pending_remote_attaches.remove(&item.id);
    if wall.model().terminal(&item.id).is_some() {
        wall.terminal_role(&item.id, item.role);
        wall.terminal_owner(&item.id, sessions.owner(&item.id).cloned());
        wall.terminal_writer(&item.id, sessions.last_writer(&item.id).cloned());
        wall.terminal_conn_state(&item.id, item.conn_state);
        wall.terminal_resized(&item.id, u32::from(item.cols), u32::from(item.rows));
    } else {
        let mut appeared = if item.restored {
            TerminalAppeared::adopted(item.id.clone(), u32::from(item.cols), u32::from(item.rows))
        } else {
            TerminalAppeared::new(item.id.clone(), u32::from(item.cols), u32::from(item.rows))
        }
        .with_conn_state(item.conn_state)
        .with_role(item.role)
        .with_owner(sessions.owner(&item.id).cloned())
        .with_last_writer(sessions.last_writer(&item.id).cloned());
        if let Some(title) = sessions.default_title_for(&item.id) {
            appeared = appeared.with_title(title);
        }
        wall.terminal_appeared(appeared);
    }
}

/// Drains externally appeared terminals from `sessions` (including resumed local `[exited]` cards
/// discovered via `agents` termd `status_follow`) and adopts/swaps them onto `wall`.
fn apply_external_appeared(wall: &mut Wall, sessions: &mut Sessions) -> bool {
    let mut any = false;
    for id in sessions.take_external_appeared() {
        match sessions.adopt(&id) {
            Ok((cols, rows)) => {
                if wall.model().terminal(&id).is_some() {
                    // Swap in place (e.g. local `gx-*` `[exited]` card resumed/revived)
                    // without disturbing its canvas position or group cell.
                    if let Some(role) = sessions.role(&id) {
                        wall.terminal_role(&id, role);
                    }
                    wall.terminal_owner(&id, sessions.owner(&id).cloned());
                    wall.terminal_writer(&id, sessions.last_writer(&id).cloned());
                    if let Some(state) = sessions.conn_state(&id) {
                        wall.terminal_conn_state(&id, super::conn_state_to_wall(state));
                    }
                    wall.terminal_resized(&id, u32::from(cols), u32::from(rows));
                } else {
                    let mut appeared =
                        TerminalAppeared::adopted(id.clone(), u32::from(cols), u32::from(rows));
                    if let Some(title) = sessions.default_title_for(&id) {
                        appeared = appeared.with_title(title);
                    }
                    if let Some(state) = sessions.conn_state(&id) {
                        appeared = appeared.with_conn_state(super::conn_state_to_wall(state));
                    }
                    if let Some(role) = sessions.role(&id) {
                        appeared = appeared.with_role(role);
                    }
                    appeared = appeared
                        .with_owner(sessions.owner(&id).cloned())
                        .with_last_writer(sessions.last_writer(&id).cloned());
                    wall.terminal_appeared(appeared);
                }
                any = true;
            }
            Err(e) => log::error!("{e}"),
        }
    }
    any
}

/// Executes one fleet lifecycle pump step against `wall` and `sessions` (shared directly between
/// [`App::pump`] and multi-pump integration tests).
fn apply_fleet_lifecycle_pump(
    wall: &mut Wall,
    mut sessions: Option<&mut Sessions>,
    fleet_sync: &mut FleetHostSync,
    pending_remote_attaches: &mut HashMap<String, PendingRemoteFallback>,
    input: FleetPumpInput<'_>,
    mut on_unmounted: impl FnMut(&str),
) -> FleetPumpResult {
    let mut out = FleetPumpResult::default();
    let local_host = input.snap.and_then(|s| s.host.as_deref()).unwrap_or("");

    // Pre-outage `spawned_awaiting_live` guards must not outlive a bus disconnect/reconnect or a
    // host outage (otherwise an agent spawned right before an outage and cleaned up during it
    // would skip the post-outage departed seed). Clearing before `plan_agent_change_events` keeps
    // any `spawned` arriving in this pump on the live connection protected.
    if input.stale || (input.bus_connected && fleet_sync.has_connected_once) {
        fleet_sync.spawned_awaiting_live.clear();
    } else {
        for ev in input.alive_events {
            if !ev.up && !ev.host.is_empty() {
                fleet_sync.spawned_awaiting_live.retain(|panel_id| {
                    agent_identity_of_panel(panel_id, local_host)
                        .is_none_or(|(_, host)| host != ev.host)
                });
            }
        }
    }

    let change_actions = plan_agent_change_events(
        wall,
        local_host,
        fleet_sync,
        pending_remote_attaches,
        input.agent_changes,
    );
    let liveness_actions = reconcile_fleet_liveness(
        wall,
        fleet_sync,
        input.snap,
        input.stale,
        input.bus_connected,
        input.departed_reads,
        input.alive_events,
    );

    if liveness_actions.probe_alive {
        out.probe_alive = true;
        if let Some(sessions) = sessions.as_deref() {
            sessions.probe_with_reason(Some("alive"));
        }
    }

    let spawned_now: BTreeSet<String> = change_actions
        .auto_attach_remote
        .iter()
        .chain(change_actions.replace_remote.iter().map(|(id, _)| id))
        .chain(change_actions.reattach_local.iter())
        .chain(change_actions.allow_local_appear.iter())
        .cloned()
        .collect();

    // Unconditionally cancel pending attaches, named spawn metadata, and in-flight mux subscribes
    // for BOTH `cleanup` and `failed_spawn` — even when `release_terminal` returns `false` because
    // the remote panel had not mounted yet (preventing a late `RemoteAttached` ghost panel).
    for id in change_actions
        .release_cleaned_up
        .into_iter()
        .chain(
            liveness_actions
                .release_cleaned_up
                .into_iter()
                .filter(|id| !spawned_now.contains(id)),
        )
        .chain(change_actions.close_failed_spawn)
    {
        pending_remote_attaches.remove(&id);
        wall.cancel_pending_spawn_for(&id);
        if let Some(sessions) = sessions.as_deref_mut() {
            sessions.dismiss(&id);
        }
        if wall.release_terminal(&id) {
            on_unmounted(&id);
            out.mutated = true;
        }
    }

    for (remote_id, restored) in change_actions.replace_remote {
        if let Some(sessions) = sessions.as_deref_mut() {
            match sessions.replace_remote(&remote_id, restored) {
                Ok(term_session::RemoteAttachOutcome::Attached {
                    cols,
                    rows,
                    conn_state,
                    role,
                }) => {
                    if wall.model().terminal(&remote_id).is_some() {
                        wall.terminal_role(&remote_id, role);
                        wall.terminal_owner(&remote_id, sessions.owner(&remote_id).cloned());
                        wall.terminal_writer(&remote_id, sessions.last_writer(&remote_id).cloned());
                        wall.terminal_conn_state(
                            &remote_id,
                            super::conn_state_to_wall(&conn_state),
                        );
                        wall.terminal_resized(&remote_id, u32::from(cols), u32::from(rows));
                    } else {
                        let mut appeared = if restored {
                            TerminalAppeared::adopted(
                                remote_id.clone(),
                                u32::from(cols),
                                u32::from(rows),
                            )
                        } else {
                            TerminalAppeared::new(
                                remote_id.clone(),
                                u32::from(cols),
                                u32::from(rows),
                            )
                        }
                        .with_conn_state(super::conn_state_to_wall(&conn_state))
                        .with_role(role)
                        .with_owner(sessions.owner(&remote_id).cloned())
                        .with_last_writer(sessions.last_writer(&remote_id).cloned());
                        if let Some(title) = sessions.default_title_for(&remote_id) {
                            appeared = appeared.with_title(title);
                        }
                        wall.terminal_appeared(appeared);
                    }
                    out.mutated = true;
                }
                Ok(term_session::RemoteAttachOutcome::Pending) => {}
                Err(err) => {
                    log::warn!("could not replace remote agent {remote_id}: {err}");
                }
            }
        }
    }

    for local_id in change_actions.reattach_local {
        if let Some(sessions) = sessions.as_deref_mut() {
            match sessions.reattach(&local_id) {
                Ok((cols, rows)) => {
                    if wall.model().terminal(&local_id).is_some() {
                        if let Some(role) = sessions.role(&local_id) {
                            wall.terminal_role(&local_id, role);
                        }
                        wall.terminal_owner(&local_id, sessions.owner(&local_id).cloned());
                        wall.terminal_writer(&local_id, sessions.last_writer(&local_id).cloned());
                        if let Some(state) = sessions.conn_state(&local_id) {
                            wall.terminal_conn_state(&local_id, super::conn_state_to_wall(state));
                        }
                        wall.terminal_resized(&local_id, u32::from(cols), u32::from(rows));
                    } else {
                        let mut appeared = TerminalAppeared::adopted(
                            local_id.clone(),
                            u32::from(cols),
                            u32::from(rows),
                        );
                        if let Some(title) = sessions.default_title_for(&local_id) {
                            appeared = appeared.with_title(title);
                        }
                        if let Some(state) = sessions.conn_state(&local_id) {
                            appeared = appeared.with_conn_state(super::conn_state_to_wall(state));
                        }
                        if let Some(role) = sessions.role(&local_id) {
                            appeared = appeared.with_role(role);
                        }
                        appeared = appeared
                            .with_owner(sessions.owner(&local_id).cloned())
                            .with_last_writer(sessions.last_writer(&local_id).cloned());
                        wall.terminal_appeared(appeared);
                    }
                    out.mutated = true;
                }
                Err(_) => {
                    // Bus `spawned` beat `agents` termd creating `agent-<name>`: ensure the raw id
                    // is not blocked in `detached_raw_ids` so `status_follow` adopts/swaps it in
                    // place as soon as the PTY appears.
                    sessions.allow_extra_appear(&local_id);
                }
            }
        }
    }

    for local_id in change_actions.allow_local_appear {
        if let Some(sessions) = sessions.as_deref_mut() {
            sessions.allow_extra_appear(&local_id);
        }
    }

    for remote_id in change_actions.auto_attach_remote {
        let _ = wall.auto_attach_terminal(&remote_id);
        out.mutated = true;
    }

    // A3: Idempotent in-place conversion of legacy local SSH agent panels (`tN` with
    // `WallStore.attached = "<agent>@<linked_host>"`) into canonical `<host>/<ns>/<session>`
    // remote stream panels — strictly gated on a live `Sessions` handle (`None` during
    // `Terminals::Connecting` never mutates the store) with `stream.sock` serving and the target
    // host's bus stream link confirmed up (B6, R2, R3, R4).
    if let Some(sessions) = sessions {
        if run_legacy_ssh_conversions(wall, sessions, local_host, input.snap, on_unmounted) {
            out.mutated = true;
        }
    }

    out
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
    remote_attach_failed: Vec<RemoteAttachFailedItem>,
}

fn fallback_title_for_id(id: &str) -> Option<String> {
    if let Some(name) = id.strip_prefix("gx-").filter(|s| !s.is_empty()) {
        return Some(name.to_owned());
    }
    if let Some(name) = id.strip_prefix("agents/agent-").filter(|s| !s.is_empty()) {
        return Some(name.to_owned());
    }
    let (host, ns, terminal) = wall_core::conn::parse_remote_terminal_id(id)?;
    if ns == "agents" {
        if let Some(agent_name) = terminal.strip_prefix("agent-").filter(|s| !s.is_empty()) {
            return Some(format!("{agent_name}@{host}"));
        }
    }
    Some(format!("{terminal}@{host}"))
}

fn apply_session_news<'a>(
    wall: &mut Wall,
    news: Vec<News>,
    now_ms: u64,
    screen_for: impl Fn(&str) -> Option<&'a Screen>,
    mut on_scrolled: impl FnMut(&str, u32, bool, bool, bool),
    mut on_unmounted: impl FnMut(&str),
    mut on_remote_attached: impl FnMut(&mut Wall, RemoteAttachedItem),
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
                vt_errors: _,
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
            News::State { id, state } => {
                let fallback_title = state.title.is_empty().then(|| fallback_title_for_id(&id));
                let title = if state.title.is_empty() {
                    Some(
                        fallback_title
                            .as_ref()
                            .and_then(|o| o.as_deref())
                            .unwrap_or(""),
                    )
                } else {
                    Some(state.title.as_str())
                };
                let base_modes = screen_for(&id)
                    .map(|s| s.modes)
                    .or_else(|| wall.model().terminal(&id).map(|t| t.modes))
                    .unwrap_or_default();
                let modes = term_session::merge_wire_modes(base_modes, state.modes);
                let changed = wall.terminal_state_updated(
                    &id,
                    TerminalStateUpdate {
                        role: state.you.role,
                        owner: state.owner,
                        last_writer: state.last_writer,
                        cols: u32::from(state.cols),
                        rows: u32::from(state.rows),
                        title,
                        modes: Some(modes),
                    },
                );
                if changed {
                    out.heard = true;
                    out.ui_heard = true;
                }
            }
            News::ConnState { id, state } => {
                if wall.terminal_conn_state(&id, super::conn_state_to_wall(&state)) {
                    out.heard = true;
                    out.ui_heard = true;
                }
            }
            News::TakeRefused {
                id,
                code,
                message,
                owner,
            } => {
                let reason = if code == term_session::code::OWNED {
                    wall_core::conn::ResizeRejectReason::Owned(owner.clone())
                } else if code == "not_owner" {
                    wall_core::conn::ResizeRejectReason::NotOwner
                } else if code == "too_large" {
                    wall_core::conn::ResizeRejectReason::TooLarge
                } else {
                    wall_core::conn::ResizeRejectReason::ReadOnly
                };
                // A refusal of what the wall asked on its own (fullscreen's hold, the
                // layout's take) letterboxes quietly; one a person asked for is said.
                let walls_own = wall.model().asks_on_its_own(&id);
                let _ = wall.terminal_resize_rejected(&id, reason);
                let label = wall.model().name_of(&id);
                let text = if code == term_session::code::OWNED {
                    match owner.as_ref().filter(|o| !o.client.is_empty()) {
                        Some(o) => format!("{label}: owned by {}", o.client),
                        None => format!("{label}: owned by another viewer"),
                    }
                } else {
                    format!("{label}: {message}")
                };
                if !walls_own {
                    wall.notify(&text);
                }
                out.heard = true;
                out.ui_heard = true;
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
                on_remote_attached(
                    wall,
                    RemoteAttachedItem {
                        id,
                        cols,
                        rows,
                        conn_state: super::conn_state_to_wall(&conn_state),
                        role,
                        restored,
                    },
                );
                out.heard = true;
                out.ui_heard = true;
                out.ended_any = true;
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

/// Collapses a drained batch of OS wake/network events into at most one probe reason, preferring
/// [`OsEventReason::Wake`] when wake and network notifications arrive together.
fn collapse_os_events(
    reasons: &[crate::os_events::OsEventReason],
) -> Option<crate::os_events::OsEventReason> {
    if reasons.is_empty() {
        return None;
    }
    if reasons.contains(&crate::os_events::OsEventReason::Wake) {
        Some(crate::os_events::OsEventReason::Wake)
    } else {
        Some(crate::os_events::OsEventReason::Network)
    }
}

impl App {
    /// Drains any OS wake (`PrepareForSleep` / IOKit) or network-change (`AF_NETLINK` /
    /// `NWPathMonitor`) events queued by [`crate::os_events::OsEventListeners`], aborting any
    /// blocked dials, sending one immediate stream-0 `probe` (preferring `"wake"` over
    /// `"network"`), and nudging an active fleet feed.
    fn drain_os_events(&mut self) {
        let reasons: Vec<crate::os_events::OsEventReason> = {
            let Ok(mut guard) = self.os_event_queue.lock() else {
                return;
            };
            if guard.is_empty() {
                return;
            }
            guard.drain(..).collect()
        };
        let Some(reason) = collapse_os_events(&reasons) else {
            return;
        };
        let tag = reason.as_probe_str();
        log::info!("OS {tag} event: probing terminal links and fleet");
        if let Some(Terminals::Live(sessions)) = &self.terms {
            sessions.probe_with_reason(Some(tag));
        }
        if let Some(agents) = &mut self.agents {
            agents.probe_refresh();
        }
    }

    /// Drains any pending live config-file reload signaled by [`crate::config_watch::ConfigWatcher`],
    /// re-reading the layered config files and applying live-applicable changes immediately while
    /// keeping previous state intact on parse/validation errors (`t120`).
    fn drain_config_reload(&mut self) {
        if !self
            .config_reload_pending
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        let Some(reloader) = self.config_reloader.as_ref() else {
            return;
        };
        let next = match reloader() {
            Ok(cfg) => cfg,
            Err(err) => {
                log::warn!("wall config reload ignored ({err})");
                if let Some(wall) = &mut self.wall {
                    wall.notify(&format!("config reload error: {err}"));
                }
                self.ui_epoch += 1;
                self.redraw();
                return;
            }
        };
        self.apply_live_config(next);
    }

    /// Diff `next` against [`Self::runtime_config`] and live-apply knobs, style, extra namespaces,
    /// and `agent_hosts` while reporting any restart-required setting changes.
    fn apply_live_config(&mut self, mut next: wall_core::live_config::WallRuntimeConfig) -> bool {
        if self.cli_overrides.show_glyphs_px {
            next.style.show_glyphs_px = self.runtime_config.style.show_glyphs_px;
        }
        let delta = wall_core::live_config::diff_live_config(
            &self.runtime_config,
            &next,
            &self.cli_overrides,
        );
        if delta.is_empty() {
            self.runtime_config = next;
            return false;
        }

        // 1. Live `WallConfig` knobs (`agentTeams`, paper colours, etc.).
        if !delta.knobs_set.is_empty() || !delta.knobs_removed.is_empty() {
            if let Some(wall) = &mut self.wall {
                let _ = wall.apply_live_config_delta(&delta);
            }
        }

        // 2. Live renderer visual style (borders, cursor, clear colour, LOD thresholds).
        if delta.style_changed {
            if let Some(g) = &mut self.gfx {
                self.win
                    .apply_style_config(&next.style, g.renderer.style_mut());
            }
        }

        // 3. Live extra `g3d-termd` namespaces (attach new, detach removed without killing PTYs).
        if !delta.extra_namespaces_detach.is_empty() || !delta.extra_namespaces_attach.is_empty() {
            if let Some(Terminals::Live(sessions)) = &mut self.terms {
                for ns in &delta.extra_namespaces_detach {
                    let detached_ids = sessions.detach_extra_namespace(ns);
                    for id in detached_ids {
                        if let Some(wall) = &mut self.wall {
                            wall.terminal_ended(&id);
                        }
                        self.render_ids
                            .remove_from(&id, self.gfx.as_mut().map(|g| &mut g.renderer));
                    }
                }
                for ns in &delta.extra_namespaces_attach {
                    let role_name = ns
                        .split_once('=')
                        .map_or(ns.as_str(), |(role, _)| role.trim());
                    let saved = if role_name == "agents" {
                        self.wall.as_ref().map(|w| w.store().known_terminal_ids())
                    } else {
                        None
                    };
                    sessions.attach_extra_namespace(ns, saved);
                }
                if let Some(wall) = &mut self.wall {
                    wall.set_agents_extra_connected(sessions.is_extra_connected("agents"));
                }
                self.refresh_termd_status();
            }
        }

        // 4. Live `agent_hosts` fleet host filter.
        if let Some(new_hosts) = &delta.agent_hosts_changed {
            if let Some(agents) = &mut self.agents {
                agents.set_host_filter(wall_agents::HostFilter::parse(new_hosts.as_deref()));
            }
        }

        let summary = delta.summary();
        if !summary.is_empty() {
            log::info!("{summary}");
            if let Some(wall) = &mut self.wall {
                wall.notify(&summary);
            }
        }

        self.runtime_config = next;
        self.apply_effects();
        self.ui_epoch += 1;
        self.redraw();
        true
    }

    /// Take in what the terminals' reader thread queued.
    pub(super) fn pump(&mut self, request_redraw: bool) {
        let _perf = self.perf.pump_scope();
        self.drain_os_events();
        self.drain_config_reload();
        let mut changed = false;
        let mut heard = false;
        let mut ui_heard = false;
        let mut ended_any = false;
        if let (Some(wall), Some(Terminals::Live(sessions))) = (&mut self.wall, &mut self.terms) {
            // The bus says where its `stream.sock` is (`control.sock` `hello`); remote terminals
            // dial it.
            if let Some(path) = self.agents.as_ref().and_then(|a| a.stream_socket()) {
                if self.applied_stream_socket.as_ref() != Some(&path) {
                    sessions.set_remote_stream_socket(path.clone());
                    self.applied_stream_socket = Some(path);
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
            if sessions.is_bus_stream_serving() {
                self.bus_stream_unavailable_notified = false;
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
                |wall, item| {
                    apply_remote_attached_item(
                        wall,
                        sessions,
                        &mut self.pending_remote_attaches,
                        item,
                    );
                },
            );
            heard |= news_out.heard;
            ui_heard |= news_out.ui_heard;
            ended_any |= news_out.ended_any;
            for item in news_out.remote_attach_failed {
                let pending = self.pending_remote_attaches.remove(&item.id);
                if item.restored {
                    let fail_state = restored_remote_failure_state(&item.id, &item.error, now_ms);
                    if matches!(
                        item.error,
                        term_session::RemoteAttachError::BusStreamUnavailable(_)
                    ) && !self.bus_stream_unavailable_notified
                    {
                        self.bus_stream_unavailable_notified = true;
                        wall.notify(&format!(
                            "remote stream unavailable ({}): check 'agent bus status'",
                            item.error
                        ));
                    }
                    if wall.model().terminal(&item.id).is_some() {
                        wall.terminal_conn_state(&item.id, fail_state);
                    } else {
                        let mut appeared = TerminalAppeared::adopted(item.id.clone(), 80, 24)
                            .with_role(wall_core::conn::Role::Attach)
                            .with_conn_state(fail_state);
                        if let Some(title) = sessions.default_title_for(&item.id) {
                            appeared = appeared.with_title(title);
                        }
                        wall.terminal_appeared(appeared);
                    }
                } else if matches!(
                    item.error,
                    term_session::RemoteAttachError::HostOffline(_)
                        | term_session::RemoteAttachError::BusDown(_)
                ) {
                    // Direct `terminal.attach <host>/<ns>/<terminal>` while peer host or bus is
                    // down: mount in `Reconnecting` and park in `BusLinkWatcher`'s pending queue
                    // without issuing a redundant second dial.
                    let is_bus_down =
                        matches!(item.error, term_session::RemoteAttachError::BusDown(_));
                    let host = wall_core::conn::remote_terminal_host(&item.id).map(str::to_owned);
                    let recon = wall_core::conn::PanelConnState::Reconnecting {
                        reason: if is_bus_down {
                            wall_core::conn::ReconnectReason::BusDropped
                        } else {
                            wall_core::conn::ReconnectReason::HostOffline
                        },
                        host,
                    };
                    if wall.model().terminal(&item.id).is_some() {
                        wall.terminal_conn_state(&item.id, recon);
                    } else {
                        let mut appeared = TerminalAppeared::new(item.id.clone(), 80, 24)
                            .with_role(wall_core::conn::Role::Attach)
                            .with_conn_state(recon);
                        if let Some(title) = sessions.default_title_for(&item.id) {
                            appeared = appeared.with_title(title);
                        }
                        wall.terminal_appeared(appeared);
                    }
                    let _ = sessions.park_remote_for_reconnect(&item.id);
                } else if item.error.allows_unlinked_fallback() {
                    if let Some(fb) = pending
                        .and_then(|p| p.unlinked_fallback_argv.map(|argv| (argv, p.cols, p.rows)))
                    {
                        let (fallback_argv, cols, rows) = fb;
                        log::info!(
                            "remote stream attach of {} unavailable ({}); falling back to unlinked attach shell",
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
            if apply_external_appeared(wall, sessions) {
                heard = true;
                ui_heard = true;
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
            agents.set_visible(visible);
            agents_changed = agents.pump(wall, now_ms);
            if let Some(msg) = agents.take_notice() {
                wall.notify(&msg);
            }
            let agent_changes = agents.drain_agent_changes();
            let alive_events = agents.drain_host_alive();
            let bus_connected = agents.take_bus_connected();
            let departed_reads = agents.take_departed_reads();
            if agents_changed
                || bus_connected
                || !departed_reads.is_empty()
                || !agent_changes.is_empty()
                || !alive_events.is_empty()
                || !self.fleet_sync.deferred_changes.is_empty()
            {
                let snap = wall.bus_snapshot().cloned();
                let stale = wall.bus_stale().is_some();
                let live_sessions = match &mut self.terms {
                    Some(Terminals::Live(sessions)) => Some(sessions.as_mut()),
                    _ => None,
                };
                let fleet_out = apply_fleet_lifecycle_pump(
                    wall,
                    live_sessions,
                    &mut self.fleet_sync,
                    &mut self.pending_remote_attaches,
                    FleetPumpInput {
                        snap: snap.as_ref(),
                        stale,
                        bus_connected,
                        departed_reads: &departed_reads,
                        agent_changes,
                        alive_events: &alive_events,
                    },
                    |id| {
                        self.render_ids
                            .remove_from(id, self.gfx.as_mut().map(|g| &mut g.renderer));
                    },
                );
                if fleet_out.mutated {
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
        // Catch A3 legacy SSH conversions whose fleet snapshot arrived earlier (e.g. while
        // `Terminals::Connecting`, before `HostLink(up)`, or while local `termd` was reconnecting)
        // as soon as `stream.sock`, local `termd`, and the target host link are live.
        // M3a: inspect `attached_entries` against the borrowed snapshot BEFORE cloning so local,
        // unlinked, offline, or already-skipped invalid entries never clone or warn per pump.
        if let (Some(wall), Some(Terminals::Live(sessions))) = (&mut self.wall, &mut self.terms) {
            if sessions.is_bus_stream_serving() && !sessions.primary_gone() {
                let mut invalid_legacy: Vec<(String, String)> = Vec::new();
                let mut has_ready_legacy_remote = false;
                if let Some(snap) = wall.bus_snapshot() {
                    let local_host = snap.host.as_deref().unwrap_or("");
                    if !local_host.is_empty() {
                        for (id, target) in wall.store().attached_entries() {
                            if wall_core::conn::is_remote_terminal_id(&id)
                                || is_local_agent_panel_id(&id)
                                || self
                                    .skipped_legacy_ssh_targets
                                    .get(&id)
                                    .is_some_and(|prev| prev == &target)
                            {
                                continue;
                            }
                            let Some((agent, host)) = target.split_once('@') else {
                                continue;
                            };
                            let (agent, host) = (agent.trim(), host.trim());
                            if agent.is_empty()
                                || host.is_empty()
                                || host.eq_ignore_ascii_case(local_host)
                                || sessions.bus_host_link_up(host) != Some(true)
                            {
                                continue;
                            }
                            if canonical_remote_agent_panel_id(host, agent, Some(snap)).is_none() {
                                log::warn!(
                                    "skipping legacy SSH conversion for {id} ({target}): invalid canonical remote id"
                                );
                                invalid_legacy.push((id, target));
                            } else {
                                has_ready_legacy_remote = true;
                            }
                        }
                    }
                }
                for (id, target) in invalid_legacy {
                    self.skipped_legacy_ssh_targets.insert(id, target);
                }
                if has_ready_legacy_remote {
                    let snap = wall.bus_snapshot().cloned();
                    let local_host = snap.as_ref().and_then(|s| s.host.as_deref()).unwrap_or("");
                    if run_legacy_ssh_conversions(wall, sessions, local_host, snap.as_ref(), |id| {
                        self.render_ids
                            .remove_from(id, self.gfx.as_mut().map(|g| &mut g.renderer));
                    }) {
                        agents_changed = true;
                        ui_heard = true;
                        self.refresh_termd_status();
                    }
                }
            }
        }
        if let (Some(wall), Some(agents), Some(ns)) =
            (&mut self.wall, &mut self.agents, &self.focus_ns)
        {
            let fp_changed = agents.publish_focus(wall, ns);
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
        self.sync_panel_visibility();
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

    /// Whether the window is shown at all: not minimised (nor zero-sized), whether or not
    /// other windows cover it.
    fn is_window_shown(&self) -> bool {
        !self.win.is_minimized_or_zero()
            && !self
                .gfx
                .as_ref()
                .is_some_and(|g| g.window.is_minimized() == Some(true))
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

    /// Synchronizes window-wide `Op::Suspend { all: true }` and per-panel `wall.hide`/`wall.show`
    /// visibility state (1 frame per active hub on window minimize/occlude; zero allocations when
    /// steady).
    pub(super) fn sync_panel_visibility(&mut self) {
        // Fullscreen's holds follow whether the window is shown at all: minimised or hidden
        // lets them go, a window merely covered by others does not (no release and take
        // again each time windows overlap). What that changes goes out now: this runs after
        // the effects were applied, and an idle minimised wall may wait on nothing else.
        let shown = self.is_window_shown();
        if self
            .wall
            .as_mut()
            .is_some_and(|wall| wall.set_window_visible(shown))
        {
            self.apply_effects();
            if shown {
                self.redraw();
            }
        }
        let window_visible = self.agents_see_window();
        let (Some(wall), Some(Terminals::Live(sessions))) = (&self.wall, &mut self.terms) else {
            return;
        };
        sessions.set_window_suspended(!window_visible);
        let changes: Vec<(String, bool)> = sessions
            .ids()
            .filter_map(|id| {
                let shown = !wall.model().store().hidden(id);
                (sessions.is_panel_visible(id) != Some(shown)).then(|| (id.to_owned(), shown))
            })
            .collect();
        for (id, shown) in changes {
            sessions.set_panel_visible(&id, shown);
        }
    }

    /// Push window visibility transitions to [`WallAgents`] and live terminal sessions
    /// (`panel_shown` / `panel_hidden`) immediately (without waiting for a redraw) so minimising
    /// or occluding an idle wall pauses hidden VT/stream work at once and restoring visibility
    /// triggers a fresh `REPAINT` and agent read right away.
    pub(super) fn sync_agents_visibility(&mut self) {
        self.sync_panel_visibility();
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
        use wall_core::conn::{LostReason, PanelConnState, ReconnectReason};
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
                    state: term_session::PanelConnState::Reconnecting {
                        reason: term_session::ReconnectReason::TermdRestart,
                        host: None,
                    },
                },
            ],
            2_000,
            no_screen,
            |_, _, _, _, _| {},
            |id| unmounted.push(id.to_owned()),
            |_, _| {},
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
                    state: term_session::PanelConnState::Live {
                        instance: "inst-1".into(),
                        generation: 2,
                    },
                },
            ],
            3_000,
            no_screen,
            |_, _, _, _, _| {},
            |id| unmounted.push(id.to_owned()),
            |_, _| {},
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
                    state: term_session::PanelConnState::Lost {
                        reason: term_session::LostReason::BrainFailed,
                        host: None,
                        detail: "brain crashed 5 times".into(),
                    },
                },
            ],
            4_000,
            no_screen,
            |_, _, _, _, _| {},
            |id| unmounted.push(id.to_owned()),
            |_, _| {},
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
                    state: term_session::PanelConnState::Ended {
                        exit: Some(term_session::PanelExitInfo {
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
            |_, _| {},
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
            |_, _| {},
        );
        assert_eq!(wall.termd().state(), TermdState::Unreachable);

        // 6. `News::State` updates `wall-core` panel role, and `restored_remote_failure_state`
        //    preserves boot-restored panels as `Lost` / dismissible `Ended` cards.
        apply_session_news(
            &mut wall,
            vec![News::State {
                id: "t1".into(),
                state: Box::new(term_session::StateEvent {
                    ver: 1,
                    generation: 1,
                    created_at: 1,
                    cols: 80,
                    rows: 24,
                    modes: term_session::WireModes::default(),
                    title: String::new(),
                    pwd: String::new(),
                    owner: None,
                    last_writer: None,
                    you: term_session::StateYou {
                        conn: 1,
                        role: term_session::Role::Attach,
                        transient: false,
                        lease: None,
                        viewport: None,
                        suspended: false,
                    },
                    reason: None,
                }),
            }],
            7_000,
            no_screen,
            |_, _, _, _, _| {},
            |id| unmounted.push(id.to_owned()),
            |_, _| {},
        );
        assert_eq!(
            wall.model().terminal("t1").unwrap().role,
            wall_core::conn::Role::Attach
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
                &term_session::RemoteAttachError::NoTerminal {
                    message: "gone".into(),
                    ended: None,
                },
                7_000,
            ),
            PanelConnState::Ended {
                ended_at_ms: Some(7_000),
                ended_at_approx: true,
                dismissible: true,
                ..
            }
        ));
        assert!(matches!(
            restored_remote_failure_state(
                "peer-a/rs-wall/t1",
                &term_session::RemoteAttachError::NoTerminal {
                    message: "gone".into(),
                    ended: Some(term_session::EndedInfo {
                        at_ms: 6_500,
                        exit: Some(termd_client::msg::ExitStatus {
                            code: Some(0),
                            signal: None,
                        }),
                    }),
                },
                7_000,
            ),
            PanelConnState::Ended {
                ended_at_ms: Some(6_500),
                ended_at_approx: false,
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
            |_, _| {},
        );
        assert!(
            wall.snapshot()
                .notice
                .as_deref()
                .is_some_and(|s| s.contains("owned by another viewer")),
            "News::Notice must surface in wall notice: {:?}",
            wall.snapshot().notice
        );

        // 8. A2 fail loud (`BusStreamUnavailable` -> `Lost(BusStreamUnavailable)`),
        //    transient `HostOffline` -> `Reconnecting(HostOffline)`, `Timeout` -> `Lost(Timeout)`.
        assert!(matches!(
            restored_remote_failure_state(
                "peer-a/rs-wall/t1",
                &term_session::RemoteAttachError::BusStreamUnavailable("stream.sock absent".into()),
                8_000,
            ),
            PanelConnState::Lost {
                reason: LostReason::BusStreamUnavailable,
                host: Some(h),
                ..
            } if h == "peer-a"
        ));
        assert!(matches!(
            restored_remote_failure_state(
                "peer-a/rs-wall/t1",
                &term_session::RemoteAttachError::HostOffline("peer offline".into()),
                8_000,
            ),
            PanelConnState::Reconnecting {
                reason: ReconnectReason::HostOffline,
                host: Some(h),
            } if h == "peer-a"
        ));
        assert!(matches!(
            restored_remote_failure_state(
                "peer-a/rs-wall/t1",
                &term_session::RemoteAttachError::Timeout("dial timed out".into()),
                8_000,
            ),
            PanelConnState::Lost {
                reason: LostReason::Timeout,
                host: Some(h),
                ..
            } if h == "peer-a"
        ));

        // 9. Protocol 1.10 `News::State` + `News::TakeRefused { code: "owned" }` update
        //    wall-core owner/writer metadata atomically, surface the owning client name in notice,
        //    and open the 2-step resize-confirm card when a vacant-looking Attach resize races
        //    with another device's take.
        wall.terminal_conn_state(
            "t1",
            PanelConnState::Live {
                instance: "inst-1".into(),
                generation: 1,
            },
        );
        wall.terminal_role("t1", wall_core::conn::Role::Attach);
        wall.terminal_owner("t1", None);
        let _ = wall.run("terminal.resize t1 90 30");
        let _ = wall.drain_effects();
        apply_session_news(
            &mut wall,
            vec![
                News::State {
                    id: "t1".into(),
                    state: Box::new(term_session::StateEvent {
                        ver: 2,
                        generation: 1,
                        created_at: 1,
                        cols: 80,
                        rows: 24,
                        modes: term_session::WireModes::default(),
                        title: String::new(),
                        pwd: String::new(),
                        owner: Some(term_session::OwnerInfo {
                            conn: 5,
                            client: "mobile".into(),
                            transient: true,
                        }),
                        last_writer: Some(term_session::WriterInfo {
                            conn: 5,
                            client: "mobile".into(),
                        }),
                        you: term_session::StateYou {
                            conn: 1,
                            role: term_session::Role::Attach,
                            transient: false,
                            lease: None,
                            viewport: None,
                            suspended: false,
                        },
                        reason: None,
                    }),
                },
                News::TakeRefused {
                    id: "t1".into(),
                    code: term_session::code::OWNED.into(),
                    message: "owned by mobile".into(),
                    owner: Some(term_session::OwnerInfo {
                        conn: 5,
                        client: "mobile".into(),
                        transient: true,
                    }),
                },
            ],
            9_000,
            no_screen,
            |_, _, _, _, _| {},
            |id| unmounted.push(id.to_owned()),
            |_, _| {},
        );
        assert_eq!(
            wall.model()
                .terminal("t1")
                .and_then(|t| t.owner.as_ref())
                .map(|o| o.client.as_str()),
            Some("mobile")
        );
        assert_eq!(
            wall.model()
                .terminal("t1")
                .and_then(|t| t.last_writer.as_ref())
                .map(|w| w.client.as_str()),
            Some("mobile")
        );
        assert_eq!(
            wall.frame()
                .resize_confirm
                .as_ref()
                .map(|c| c.prompt.as_str()),
            Some("Owned by mobile · Take & resize?")
        );
        assert!(
            wall.snapshot()
                .notice
                .as_deref()
                .is_some_and(|s| s.contains("owned by mobile")),
            "News::TakeRefused(owned) must name the owning client: {:?}",
            wall.snapshot().notice
        );
    }

    /// A refusal of what the wall asked on its own (fullscreen's hold) letterboxes quietly;
    /// one of a person's own resize is still said.
    #[test]
    fn a_refused_hold_is_quiet_and_a_refused_resize_is_said() {
        use wall_core::conn::Role;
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
        let refused = |id: &str| News::TakeRefused {
            id: id.into(),
            code: term_session::code::BUSY.into(),
            message: "busy".into(),
            owner: None,
        };
        let mut wall = Wall::new(
            WallStore::with_storage(Box::new(NullStorage), "quiet"),
            WallOptions::default(),
        );
        wall.terminal_appeared(TerminalAppeared::new("ag", 80, 24).with_role(Role::Attach));
        let _ = wall.run("wall.fullscreen on ag");
        let _ = wall.drain_effects();
        let no_screen = |_: &str| None;
        apply_session_news(
            &mut wall,
            vec![refused("ag")],
            9_000,
            no_screen,
            |_, _, _, _, _| {},
            |_| {},
            |_, _| {},
        );
        assert_eq!(wall.snapshot().notice, None, "the wall's own hold: quiet");

        let _ = wall.run("wall.fullscreen off");
        let _ = wall.run("terminal.resize ag 90 30");
        let _ = wall.drain_effects();
        apply_session_news(
            &mut wall,
            vec![refused("ag")],
            9_100,
            no_screen,
            |_, _, _, _, _| {},
            |_| {},
            |_, _| {},
        );
        assert!(
            wall.snapshot()
                .notice
                .as_deref()
                .is_some_and(|s| s.contains("busy")),
            "a person's resize: said ({:?})",
            wall.snapshot().notice
        );
    }

    #[test]
    fn multi_pump_replaced_across_pumps_bus_reconnect_early_events_and_deduped_probe() {
        use wall_core::bus::{AgentRecord, BusHostStatus, HostUnreachable};
        use wall_core::conn::{PanelConnState, PanelExitInfo, Role};
        use wall_core::model::WallEffect;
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
            WallStore::with_storage(Box::new(NullStorage), "multi-pump"),
            WallOptions::default(),
        );
        // Free canvas: a released terminal would close up its row and move gx-coder.
        assert!(wall.run("wall.config strips false").text.starts_with("OK"));
        wall.terminal_appeared(
            TerminalAppeared::adopted("peer-b/agents/agent-saved-gone", 80, 24)
                .with_role(Role::Attach),
        );
        wall.terminal_appeared(
            TerminalAppeared::adopted("gx-saved-gone", 80, 24).with_role(Role::Attach),
        );
        wall.terminal_appeared(
            TerminalAppeared::adopted("gx-coder", 80, 24).with_role(Role::Attach),
        );
        wall.terminal_appeared(
            TerminalAppeared::adopted("peer-b/agents/agent-worker", 80, 24).with_role(Role::Attach),
        );
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
        assert!(wall.run("wall.group gx-coder t1").text.starts_with("OK"));
        let coder_group = wall
            .groups()
            .group_of("gx-coder")
            .expect("gx-coder grouped")
            .to_owned();
        let coder_pos = wall.model().terminal("gx-coder").unwrap().position;
        wall.drain_effects();

        let mut fleet_sync = FleetHostSync::default();
        let mut pending_attaches: HashMap<String, PendingRemoteFallback> = HashMap::new();
        let mut unmounted: Vec<String> = Vec::new();

        let no_dep = DepartedReads::default();
        let full_dep = DepartedReads {
            full: true,
            hosts: BTreeSet::new(),
        };
        let host_dep = |host: &str| DepartedReads {
            full: false,
            hosts: [host.to_owned()].into_iter().collect(),
        };

        // Pump 0: events arriving BEFORE `local_host` is known must be buffered, never dropped!
        let p0 = apply_fleet_lifecycle_pump(
            &mut wall,
            None,
            &mut fleet_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: None,
                stale: false,
                bus_connected: true,
                departed_reads: &no_dep,
                agent_changes: vec![agent_ev("peer-empty", "early", "spawned", "")],
                alive_events: &[],
            },
            |id| unmounted.push(id.to_owned()),
        );
        assert!(!p0.mutated && !p0.probe_alive);
        assert_eq!(fleet_sync.deferred_changes.len(), 1);

        // Pump 1 (initial connect seed): supplies `local_host = "host-a"`, flushes the buffered
        // `early` spawn, and seeds explicit departed rows (`!live && !ended_at.is_empty()`),
        // releasing `gx-saved-gone` and `peer-b/agents/agent-saved-gone` while keeping `gx-coder`
        // and `peer-b/agents/agent-worker` untouched.
        let snap1 = AgentsSnapshot {
            gen: 1,
            host: Some("host-a".into()),
            hosts: vec![
                BusHostStatus {
                    host: "host-a".into(),
                    reachable: true,
                    error: None,
                },
                BusHostStatus {
                    host: "peer-b".into(),
                    reachable: true,
                    error: None,
                },
                BusHostStatus {
                    host: "peer-empty".into(),
                    reachable: true,
                    error: None,
                },
            ],
            agents: vec![
                AgentRecord {
                    name: "saved-gone".into(),
                    host: Some("host-a".into()),
                    live: false,
                    ended_at: "2026-12-07T09:00:00Z".into(),
                    status: Some("ended".into()),
                    ..AgentRecord::default()
                },
                AgentRecord {
                    name: "saved-gone".into(),
                    host: Some("peer-b".into()),
                    live: false,
                    ended_at: "2026-12-07T09:01:00Z".into(),
                    status: Some("ended".into()),
                    ..AgentRecord::default()
                },
                AgentRecord {
                    name: "coder".into(),
                    host: Some("host-a".into()),
                    live: true,
                    status: Some("idle".into()),
                    ..AgentRecord::default()
                },
                AgentRecord {
                    name: "worker".into(),
                    host: Some("peer-b".into()),
                    live: true,
                    status: Some("idle".into()),
                    ..AgentRecord::default()
                },
            ],
            ..AgentsSnapshot::default()
        };
        let p1 = apply_fleet_lifecycle_pump(
            &mut wall,
            None,
            &mut fleet_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap1),
                stale: false,
                bus_connected: false,
                departed_reads: &full_dep,
                agent_changes: Vec::new(),
                alive_events: &[],
            },
            |id| unmounted.push(id.to_owned()),
        );
        assert!(p1.mutated);
        assert!(
            !p1.probe_alive,
            "initial seed must not fire a spurious reconnect probe"
        );
        assert!(fleet_sync.deferred_changes.is_empty());
        assert!(wall.model().terminal("gx-saved-gone").is_none());
        assert!(wall
            .model()
            .terminal("peer-b/agents/agent-saved-gone")
            .is_none());
        let p1_effs = wall.drain_effects();
        assert!(
            p1_effs.iter().any(|e| matches!(
                e,
                WallEffect::AttachTerminal { id, .. } if id == "peer-empty/agents/agent-early"
            )),
            "buffered pre-local_host spawn must auto-attach once local_host arrives: {p1_effs:?}"
        );

        // Pump 2 (BLOCKING-1 regression): `removed(replaced)` arrives in Pump 2 TOGETHER WITH
        // `agent-manager-core`'s in-place `live = false` flip (empty `ended_at`!), while the
        // matching `spawned` does NOT arrive until Pump 3. Neither local `gx-coder` nor remote
        // `peer-b/agents/agent-worker` may be released or lose its group/position!
        let snap2_replaced_flip = AgentsSnapshot {
            gen: 2,
            host: Some("host-a".into()),
            hosts: snap1.hosts.clone(),
            agents: vec![
                AgentRecord {
                    name: "coder".into(),
                    host: Some("host-a".into()),
                    live: false,
                    ended_at: String::new(),
                    status: Some("ended".into()),
                    end_reason: Some("replaced".into()),
                    ..AgentRecord::default()
                },
                AgentRecord {
                    name: "worker".into(),
                    host: Some("peer-b".into()),
                    live: false,
                    ended_at: String::new(),
                    status: Some("ended".into()),
                    end_reason: Some("replaced".into()),
                    ..AgentRecord::default()
                },
            ],
            ..AgentsSnapshot::default()
        };
        let p2 = apply_fleet_lifecycle_pump(
            &mut wall,
            None,
            &mut fleet_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap2_replaced_flip),
                stale: false,
                bus_connected: false,
                departed_reads: &no_dep,
                agent_changes: vec![
                    agent_ev("host-a", "coder", "removed", "replaced"),
                    agent_ev("peer-b", "worker", "removed", "replaced"),
                ],
                alive_events: &[],
            },
            |id| unmounted.push(id.to_owned()),
        );
        assert!(!p2.mutated);
        assert!(
            wall.model().terminal("gx-coder").is_some(),
            "in-place live=false flip on removed(replaced) must NEVER release local gx-coder"
        );
        assert_eq!(
            wall.groups().group_of("gx-coder").as_deref(),
            Some(coder_group.as_str())
        );
        assert_eq!(
            wall.model().terminal("gx-coder").unwrap().position,
            coder_pos
        );
        assert!(
            wall.model()
                .terminal("peer-b/agents/agent-worker")
                .is_some(),
            "in-place live=false flip on removed(replaced) must NEVER release remote worker"
        );

        // Pump 3: `spawned` arrives in a separate pump -> plans in-place replace/reattach (NOT
        // auto_attach_remote!).
        let a3 = plan_agent_change_events(
            &wall,
            "host-a",
            &mut fleet_sync,
            &pending_attaches,
            vec![
                agent_ev("host-a", "coder", "spawned", ""),
                agent_ev("peer-b", "worker", "spawned", ""),
            ],
        );
        assert_eq!(a3.reattach_local, vec!["gx-coder"]);
        assert_eq!(
            a3.replace_remote,
            vec![("peer-b/agents/agent-worker".to_owned(), false)]
        );
        assert!(a3.auto_attach_remote.is_empty());

        // Nit 3: `spawned` for a panel present in `wall.store()` (pending boot restore, NOT yet
        // mounted in `wall.model()`) routes through `replace_remote(..., restored = true)` instead
        // of `auto_attach_remote`.
        wall.terminal_appeared(
            TerminalAppeared::adopted("peer-b/agents/agent-pending-boot", 80, 24)
                .with_role(Role::Attach),
        );
        wall.terminal_ended("peer-b/agents/agent-pending-boot"); // unmounts from model, keeps store
        assert!(wall
            .model()
            .terminal("peer-b/agents/agent-pending-boot")
            .is_none());
        assert!(wall
            .store()
            .known_terminal_ids()
            .contains("peer-b/agents/agent-pending-boot"));
        let a_pending = plan_agent_change_events(
            &wall,
            "host-a",
            &mut fleet_sync,
            &pending_attaches,
            vec![agent_ev("peer-b", "pending-boot", "spawned", "")],
        );
        assert_eq!(
            a_pending.replace_remote,
            vec![("peer-b/agents/agent-pending-boot".to_owned(), true)]
        );
        assert!(a_pending.auto_attach_remote.is_empty());

        // Pump 4 & 5 (Nit 2 + host-back seed): `peer-b` goes down (`Alive { up: false }` +
        // unreachable snapshot), then returns via `Alive { up: true }` BEFORE its fresh host read
        // lands, then the fresh host read lands with `worker` departed (`ended_at` non-empty).
        // `probe_alive` must fire EXACTLY ONCE (not on both Alive and snapshot!), and `worker`
        // must be released ONLY once the fresh healthy snapshot lands!
        let snap_down = AgentsSnapshot {
            gen: 3,
            host: Some("host-a".into()),
            hosts: vec![
                BusHostStatus {
                    host: "host-a".into(),
                    reachable: true,
                    error: None,
                },
                BusHostStatus {
                    host: "peer-b".into(),
                    reachable: false,
                    error: Some("offline".into()),
                },
            ],
            unreachable_hosts: vec![HostUnreachable {
                host: "peer-b".into(),
                error: Some("offline".into()),
            }],
            agents: vec![AgentRecord {
                name: "worker".into(),
                host: Some("peer-b".into()),
                live: true,
                host_reachable: false,
                ..AgentRecord::default()
            }],
            ..AgentsSnapshot::default()
        };
        let p_down = apply_fleet_lifecycle_pump(
            &mut wall,
            None,
            &mut fleet_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap_down),
                stale: false,
                bus_connected: false,
                departed_reads: &no_dep,
                agent_changes: Vec::new(),
                alive_events: &[BusHostAlive {
                    host: "peer-b".into(),
                    up: false,
                }],
            },
            |_| {},
        );
        assert!(!p_down.probe_alive);

        // `Alive { up: true }` arrives while snapshot is STILL the stale `snap_down` (gen 3):
        let p_up_event = apply_fleet_lifecycle_pump(
            &mut wall,
            None,
            &mut fleet_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap_down),
                stale: false,
                bus_connected: false,
                departed_reads: &no_dep,
                agent_changes: Vec::new(),
                alive_events: &[BusHostAlive {
                    host: "peer-b".into(),
                    up: true,
                }],
            },
            |_| {},
        );
        assert!(
            p_up_event.probe_alive,
            "host returning Alive must probe once"
        );
        assert!(wall
            .model()
            .terminal("peer-b/agents/agent-worker")
            .is_some());

        // Now the fresh host-back snapshot (gen 4) arrives with `worker` cleaned up while down:
        let snap_back_departed = AgentsSnapshot {
            gen: 4,
            host: Some("host-a".into()),
            hosts: vec![
                BusHostStatus {
                    host: "host-a".into(),
                    reachable: true,
                    error: None,
                },
                BusHostStatus {
                    host: "peer-b".into(),
                    reachable: true,
                    error: None,
                },
            ],
            agents: vec![AgentRecord {
                name: "worker".into(),
                host: Some("peer-b".into()),
                live: false,
                ended_at: "2026-12-07T10:15:00Z".into(),
                status: Some("ended".into()),
                ..AgentRecord::default()
            }],
            ..AgentsSnapshot::default()
        };
        // Per-host departed-read isolation: an unrelated per-host departed read for `peer-other`
        // MUST NOT satisfy `peer-b`'s pending host-back seed on pre-outage rows!
        let peer_other_dep = host_dep("peer-other");
        let p_wrong_host_dep = apply_fleet_lifecycle_pump(
            &mut wall,
            None,
            &mut fleet_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap_back_departed),
                stale: false,
                bus_connected: false,
                departed_reads: &peer_other_dep,
                agent_changes: Vec::new(),
                alive_events: &[],
            },
            |_| {},
        );
        assert!(!p_wrong_host_dep.probe_alive);
        assert!(
            fleet_sync.pending_host_seed.contains("peer-b"),
            "departed read for another host must NOT consume peer-b's pending host-back seed"
        );
        assert!(
            wall.model()
                .terminal("peer-b/agents/agent-worker")
                .is_some(),
            "peer-b panel must wait for a departed read that actually covers peer-b"
        );

        // Now a per-host departed read for `peer-b` itself completes `peer-b`'s host-back seed:
        let peer_b_dep = host_dep("peer-b");
        let p_up_snap = apply_fleet_lifecycle_pump(
            &mut wall,
            None,
            &mut fleet_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap_back_departed),
                stale: false,
                bus_connected: false,
                departed_reads: &peer_b_dep,
                agent_changes: Vec::new(),
                alive_events: &[],
            },
            |_| {},
        );
        assert!(
            !p_up_snap.probe_alive,
            "fresh snapshot after Alive(up:true) must NOT fire a duplicate probe_alive"
        );
        assert!(
            wall.model()
                .terminal("peer-b/agents/agent-worker")
                .is_none(),
            "host-back departed seed with ended_at must release agent cleaned up while offline"
        );

        // Pump 6 & 7 (Should-Fix 5: BusLine::Connected after bus outage):
        // Mount `gx-coder` as `[exited]`, simulate bus outage (`stale: true`), then `bus_connected`
        // (fires `probe_alive` ONCE), then fresh departed read releasing `gx-coder` cleanly!
        wall.terminal_conn_state(
            "gx-coder",
            PanelConnState::Ended {
                exit: Some(PanelExitInfo {
                    code: Some(0),
                    signal: None,
                }),
                ended_at_ms: Some(1_796_662_800_000),
                ended_at_approx: false,
                dismissible: true,
            },
        );
        let p_stale = apply_fleet_lifecycle_pump(
            &mut wall,
            None,
            &mut fleet_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap_back_departed),
                stale: true,
                bus_connected: false,
                departed_reads: &no_dep,
                agent_changes: Vec::new(),
                alive_events: &[],
            },
            |_| {},
        );
        assert!(!p_stale.probe_alive);
        let p_reconn = apply_fleet_lifecycle_pump(
            &mut wall,
            None,
            &mut fleet_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap_back_departed),
                stale: true,
                bus_connected: true,
                departed_reads: &no_dep,
                agent_changes: Vec::new(),
                alive_events: &[],
            },
            |_| {},
        );
        assert!(
            p_reconn.probe_alive,
            "BusLine::Connected after prior session must fire probe_alive once"
        );
        assert!(wall.model().terminal("gx-coder").is_some());

        // Fix (A): an ordinary status-only snapshot advancing `snap.gen` BEFORE the fresh
        // `--departed` read lands (`fresh_departed_read: false`) MUST NOT consume the reconnect
        // seed on pre-outage rows!
        let snap_status_tick_before_refresh = AgentsSnapshot {
            gen: 5,
            host: Some("host-a".into()),
            hosts: snap_back_departed.hosts.clone(),
            agents: vec![AgentRecord {
                name: "coder".into(),
                host: Some("host-a".into()),
                live: true,
                status: Some("processing".into()),
                ..AgentRecord::default()
            }],
            ..AgentsSnapshot::default()
        };
        let p_mid_tick = apply_fleet_lifecycle_pump(
            &mut wall,
            None,
            &mut fleet_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap_status_tick_before_refresh),
                stale: false,
                bus_connected: false,
                departed_reads: &no_dep,
                agent_changes: Vec::new(),
                alive_events: &[],
            },
            |_| {},
        );
        assert!(
            !p_mid_tick.probe_alive,
            "clearing stale after BusLine::Connected must NOT fire a second probe_alive"
        );
        assert!(
            fleet_sync.pending_full_seed,
            "status tick without departed read must NOT consume pending_full_seed"
        );
        assert!(wall.model().terminal("gx-coder").is_some());

        // Per-host departed read (`peer-b` only) must NOT consume the fleet-wide reconnect
        // `pending_full_seed` (which requires `departed_reads.full == true`)!
        let p_host_only_during_full = apply_fleet_lifecycle_pump(
            &mut wall,
            None,
            &mut fleet_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap_status_tick_before_refresh),
                stale: false,
                bus_connected: false,
                departed_reads: &peer_b_dep,
                agent_changes: Vec::new(),
                alive_events: &[],
            },
            |_| {},
        );
        assert!(!p_host_only_during_full.probe_alive);
        assert!(
            fleet_sync.pending_full_seed,
            "per-host departed read must NOT consume fleet-wide pending_full_seed"
        );
        assert!(wall.model().terminal("gx-coder").is_some());

        // Nit 2: a newly spawned agent reusing a previously cleaned-up name right before an older
        // departed seed arrives must NOT be released by the old departed row.
        wall.terminal_appeared(
            TerminalAppeared::new("peer-b/agents/agent-reused", 80, 24).with_role(Role::Attach),
        );
        let _ = apply_fleet_lifecycle_pump(
            &mut wall,
            None,
            &mut fleet_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap_status_tick_before_refresh),
                stale: false,
                bus_connected: false,
                departed_reads: &no_dep,
                agent_changes: vec![agent_ev("peer-b", "reused", "spawned", "")],
                alive_events: &[],
            },
            |_| {},
        );

        let snap_after_outage = AgentsSnapshot {
            gen: 6,
            host: Some("host-a".into()),
            hosts: snap_back_departed.hosts.clone(),
            agents: vec![
                AgentRecord {
                    name: "coder".into(),
                    host: Some("host-a".into()),
                    live: false,
                    ended_at: "2026-12-07T10:20:00Z".into(),
                    status: Some("ended".into()),
                    ..AgentRecord::default()
                },
                AgentRecord {
                    name: "reused".into(),
                    host: Some("peer-b".into()),
                    live: false,
                    ended_at: "2026-12-07T10:19:00Z".into(),
                    status: Some("ended".into()),
                    ..AgentRecord::default()
                },
            ],
            ..AgentsSnapshot::default()
        };
        let p_reconn_snap = apply_fleet_lifecycle_pump(
            &mut wall,
            None,
            &mut fleet_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap_after_outage),
                stale: false,
                bus_connected: false,
                departed_reads: &full_dep,
                agent_changes: Vec::new(),
                alive_events: &[],
            },
            |_| {},
        );
        assert!(
            !p_reconn_snap.probe_alive,
            "fresh departed read after BusLine::Connected must NOT fire a duplicate probe_alive"
        );
        assert!(
            wall.model().terminal("gx-coder").is_none(),
            "BusConnected departed seed with ended_at must release card cleaned up during bus outage"
        );
        assert!(
            wall.model().terminal("peer-b/agents/agent-reused").is_some(),
            "newly spawned panel awaiting its live row must NOT be released by an older departed seed"
        );

        // Nit 1 (snapshot before first BusLine::Connected): initial snapshot arriving before the
        // first BusLine::Connected must NOT arm a spurious reconnect probe or re-seed.
        let mut fresh_sync = FleetHostSync::default();
        let snap_first = apply_fleet_lifecycle_pump(
            &mut wall,
            None,
            &mut fresh_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap1),
                stale: false,
                bus_connected: false,
                departed_reads: &full_dep,
                agent_changes: Vec::new(),
                alive_events: &[],
            },
            |_| {},
        );
        assert!(!snap_first.probe_alive);
        let first_bus_conn = apply_fleet_lifecycle_pump(
            &mut wall,
            None,
            &mut fresh_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap1),
                stale: false,
                bus_connected: true,
                departed_reads: &no_dep,
                agent_changes: Vec::new(),
                alive_events: &[],
            },
            |_| {},
        );
        assert!(
            !first_bus_conn.probe_alive && !fresh_sync.pending_full_seed,
            "first BusLine::Connected after an initial snapshot must not spuriously probe or re-seed"
        );

        // Nit 1: unclean and >61-char local agent names agree identically with `wall_id_for_extra`.
        let long_name = "a".repeat(70);
        let long_id = local_agent_panel_id(&long_name);
        assert_eq!(
            long_id,
            term_session::wall_id_for_extra("agents", &format!("agent-{long_name}"))
        );
        assert_eq!(
            agent_identity_of_panel(&long_id, "host-a"),
            Some((long_name.clone(), "host-a".to_owned()))
        );
        let unclean_id = local_agent_panel_id("bad name/1");
        assert_eq!(unclean_id, "agents/agent-bad name/1");
        assert_eq!(
            agent_identity_of_panel(&unclean_id, "host-a"),
            Some(("bad name/1".to_owned(), "host-a".to_owned()))
        );
    }

    /// End-to-end multi-pump integration test through real Unix-socket mock `primary` + `agents`
    /// extra-ns `Sessions` + `Wall`:
    /// 1. Local `gx-coder` exits -> stays mounted in its group as a cleared dismissible `[exited]`
    ///    card.
    /// 2. Pump 1: bus `spawned` arrives BEFORE `agents` termd has created `agent-coder` (`reattach`
    ///    fails with `no_terminal`); `apply_fleet_lifecycle_pump` clears `detached_raw_ids` via
    ///    `allow_extra_appear` and keeps the card & group intact.
    /// 3. Pump 2: `agents` termd creates `agent-coder` and pushes `status_follow` -> real
    ///    `Sessions::pump` + `apply_external_appeared` adopts `gx-coder` via
    ///    `take_external_appeared` and swaps the `[exited]` card back to `Live` IN PLACE at its
    ///    exact saved position and group!
    #[test]
    fn multi_pump_local_spawned_beats_termd_then_status_follow_resumes_exited_card_in_place() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{mpsc, Arc, Condvar, Mutex};
        use std::time::{Duration, Instant};
        use term_session::{Sessions, Target};
        use termd_client::frame::{self, ty, Frame, FrameDecoder};
        use wall_core::bus::{AgentRecord, BusHostStatus};
        use wall_core::conn::PanelConnState;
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

        #[derive(Default)]
        struct WakeSig {
            pair: (Mutex<u64>, Condvar),
        }
        impl WakeSig {
            fn waker(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
                let s = Arc::clone(self);
                Arc::new(move || {
                    let (m, cv) = &s.pair;
                    *m.lock().unwrap() += 1;
                    cv.notify_all();
                })
            }
            fn wait_until(&self, timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
                let deadline = Instant::now() + timeout;
                let (m, cv) = &self.pair;
                loop {
                    let seen = *m.lock().unwrap();
                    if pred() {
                        return true;
                    }
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return pred();
                    }
                    let g = m.lock().unwrap();
                    if *g != seen {
                        continue;
                    }
                    let _ = cv.wait_timeout(g, rem.min(Duration::from_millis(50)));
                }
            }
        }

        fn read_frame(
            s: &mut std::os::unix::net::UnixStream,
            dec: &mut FrameDecoder,
        ) -> Option<Frame> {
            let mut buf = [0u8; 4096];
            loop {
                if let Some(f) = dec.next_frame().ok().flatten() {
                    return Some(f);
                }
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => return None,
                    Ok(n) => dec.feed(&buf[..n]),
                }
            }
        }

        fn send_json(
            s: &mut std::os::unix::net::UnixStream,
            fty: u8,
            h: u32,
            v: serde_json::Value,
        ) {
            let _ = s.write_all(&frame::encode(fty, h, &serde_json::to_vec(&v).unwrap()));
        }

        fn send_repaint(s: &mut std::os::unix::net::UnixStream, h: u32, text: &[u8]) {
            let _ = s.write_all(&frame::encode_repaint(
                h,
                frame::RepaintHead {
                    seq: 1,
                    cols: 80,
                    rows: 24,
                    flags: 0,
                },
                text,
            ));
        }

        fn send_welcome(
            s: &mut std::os::unix::net::UnixStream,
            instance: &str,
            generation: u64,
            mux: bool,
        ) {
            let mut features = vec![
                "raw".to_string(),
                "status_follow".to_string(),
                "role".to_string(),
            ];
            if mux {
                features.push("mux".to_string());
                features.push("link_state".to_string());
            }
            let welcome = termd_client::Welcome {
                proto: [1, 10],
                daemon: "g3d-termd/mock".into(),
                engine: "mock-vt".into(),
                ns: Some("mock".into()),
                pid: Some(std::process::id()),
                features,
                max_frame: 16 << 20,
                instance: Some(instance.into()),
                generation: Some(generation),
                holder: None,
                conn: Some(1),
            };
            let _ = s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome));
        }

        let dir = std::env::temp_dir().join(format!(
            "g3d-mp-loc-{}-{}",
            std::process::id(),
            epoch_now_ms() % 100_000
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let prim_target = Target::namespace_in(&dir, "prim");
        let extra_target = Target::namespace_in(&dir, "agents");
        let prim_sock = prim_target.resolve_socket().unwrap();
        let extra_sock = extra_target.resolve_socket().unwrap();

        let prim_listener = UnixListener::bind(&prim_sock).unwrap();
        let prim_stop = Arc::new(AtomicBool::new(false));
        let prim_stop_bg = Arc::clone(&prim_stop);
        let prim_server = std::thread::spawn(move || {
            prim_listener.set_nonblocking(true).ok();
            let mut stream = loop {
                if prim_stop_bg.load(Ordering::Acquire) {
                    return;
                }
                match prim_listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::yield_now();
                    }
                    Err(_) => return,
                }
            };
            stream.set_nonblocking(false).ok();
            let mut dec = FrameDecoder::default();
            let _ = read_frame(&mut stream, &mut dec);
            send_welcome(&mut stream, "prim-1", 1, false);
            while let Some(f) = read_frame(&mut stream, &mut dec) {
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap_or_default();
                let req = v["req"].as_u64().unwrap_or(0);
                match v["op"].as_str() {
                    Some("list") => send_json(
                        &mut stream,
                        ty::REPLY,
                        0,
                        serde_json::json!({"req": req, "ok": true, "terminals": []}),
                    ),
                    Some("status_follow") => send_json(
                        &mut stream,
                        ty::REPLY,
                        0,
                        serde_json::json!({"req": req, "ok": true, "interval_ms": 500}),
                    ),
                    _ => send_json(
                        &mut stream,
                        ty::REPLY,
                        0,
                        serde_json::json!({"req": req, "ok": true}),
                    ),
                }
            }
        });

        let extra_listener = UnixListener::bind(&extra_sock).unwrap();
        let (phase_tx, phase_rx) = mpsc::channel::<&'static str>();
        let extra_server = std::thread::spawn(move || {
            let (mut s, _) = extra_listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_frame(&mut s, &mut dec);
            send_welcome(&mut s, "ag-1", 1, false);
            let mut sub_calls = 0usize;
            while let Some(f) = read_frame(&mut s, &mut dec) {
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap_or_default();
                let req = v["req"].as_u64().unwrap_or(0);
                match v["op"].as_str() {
                    Some("status_follow") => send_json(
                        &mut s,
                        ty::REPLY,
                        0,
                        serde_json::json!({"req": req, "ok": true, "interval_ms": 500}),
                    ),
                    Some("list") => send_json(
                        &mut s,
                        ty::REPLY,
                        0,
                        serde_json::json!({"req": req, "ok": true, "terminals": [{"id": "agent-coder", "cols": 80, "rows": 24}]}),
                    ),
                    Some("subscribe") => {
                        sub_calls += 1;
                        if sub_calls == 1 {
                            send_json(
                                &mut s,
                                ty::REPLY,
                                0,
                                serde_json::json!({"req": req, "ok": true, "handle": 11, "role": "attach", "seq": 1, "cols": 80, "rows": 24}),
                            );
                            send_repaint(&mut s, 11, b"RUN-1-LIVE");
                            assert_eq!(phase_rx.recv_timeout(Duration::from_secs(5)), Ok("exit"));
                            send_json(
                                &mut s,
                                ty::EVENT,
                                11,
                                serde_json::json!({"ev": "exit", "code": 0, "seq": 2}),
                            );
                            send_json(&mut s, ty::EVENT, 11, serde_json::json!({"ev": "closed"}));
                        } else if sub_calls == 2 {
                            // Bus `spawned` beat `agents` termd creating `agent-coder`: return NO_TERMINAL!
                            send_json(
                                &mut s,
                                ty::REPLY,
                                0,
                                serde_json::json!({"req": req, "ok": false, "error": {"code": "no_terminal", "message": "not created yet"}}),
                            );
                            assert_eq!(
                                phase_rx.recv_timeout(Duration::from_secs(5)),
                                Ok("publish_status")
                            );
                            send_json(
                                &mut s,
                                ty::EVENT,
                                0,
                                serde_json::json!({"ev": "status", "terminals": [{"id": "agent-coder"}]}),
                            );
                        } else {
                            // `status_follow` triggered re-adopt via `take_external_appeared`!
                            send_json(
                                &mut s,
                                ty::REPLY,
                                0,
                                serde_json::json!({"req": req, "ok": true, "handle": 12, "role": "attach", "seq": 1, "cols": 80, "rows": 24}),
                            );
                            send_repaint(&mut s, 12, b"RUN-2-RESUMED-IN-PLACE");
                        }
                    }
                    _ => send_json(
                        &mut s,
                        ty::REPLY,
                        0,
                        serde_json::json!({"req": req, "ok": true}),
                    ),
                }
            }
        });

        let wake = Arc::new(WakeSig::default());
        let mut sessions = Sessions::open_targets(
            &prim_target,
            &[("agents".to_owned(), extra_target)],
            wake.waker(),
        )
        .unwrap();
        let mut wall = Wall::new(
            WallStore::with_storage(Box::new(NullStorage), "mp-local"),
            WallOptions::default(),
        );
        let (cols, rows) = sessions.adopt("gx-coder").unwrap();
        wall.terminal_appeared(
            TerminalAppeared::adopted("gx-coder", u32::from(cols), u32::from(rows))
                .with_role(sessions.role("gx-coder").unwrap()),
        );
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
        assert!(wall.run("wall.group gx-coder t1").text.starts_with("OK"));
        let saved_gid = wall.groups().group_of("gx-coder").unwrap().to_owned();
        let saved_pos = wall.model().terminal("gx-coder").unwrap().position;
        wall.drain_effects();

        let screen_contains = |s: &Screen, needle: &str| {
            let text: String = s
                .cells
                .iter()
                .map(|c| {
                    if c.width == 0 || c.content == 0 {
                        std::borrow::Cow::Borrowed(" ")
                    } else {
                        s.content_str(c)
                    }
                })
                .collect();
            text.contains(needle)
        };

        // Wait for Run 1 repaint.
        assert!(wake.wait_until(Duration::from_secs(5), || {
            let (_, news) = sessions.pump();
            apply_session_news(
                &mut wall,
                news,
                1_000,
                |id| sessions.screen(id),
                |_, _, _, _, _| {},
                |_| {},
                |_, _| {},
            );
            sessions
                .screen("gx-coder")
                .is_some_and(|s| screen_contains(s, "RUN-1-LIVE"))
        }));

        // Exit Run 1 -> wall holds dismissible `[exited]` card in its group.
        phase_tx.send("exit").unwrap();
        assert!(wake.wait_until(Duration::from_secs(5), || {
            let (_, news) = sessions.pump();
            apply_session_news(
                &mut wall,
                news,
                2_000,
                |id| sessions.screen(id),
                |_, _, _, _, _| {},
                |_| {},
                |_, _| {},
            );
            wall.model()
                .terminal("gx-coder")
                .is_some_and(|t| t.conn_state.is_dismissible_ended())
        }));

        // Pump 1: Bus `spawned` arrives BEFORE termd creates `agent-coder` (`reattach` gets
        // `no_terminal`); card stays `[exited]` in its group and `detached_raw_ids` stays clear.
        let mut fleet_sync = FleetHostSync::default();
        let mut pending_attaches = HashMap::new();
        let snap = AgentsSnapshot {
            gen: 1,
            host: Some("host-a".into()),
            hosts: vec![BusHostStatus {
                host: "host-a".into(),
                reachable: true,
                error: None,
            }],
            agents: vec![AgentRecord {
                name: "coder".into(),
                host: Some("host-a".into()),
                live: true,
                ..AgentRecord::default()
            }],
            ..AgentsSnapshot::default()
        };
        apply_fleet_lifecycle_pump(
            &mut wall,
            Some(&mut sessions),
            &mut fleet_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap),
                stale: false,
                bus_connected: false,
                departed_reads: &DepartedReads::default(),
                agent_changes: vec![BusAgentChange {
                    host: "host-a".into(),
                    agent: "coder".into(),
                    change: "spawned".into(),
                    reason: String::new(),
                }],
                alive_events: &[],
            },
            |_| {},
        );
        assert!(wall
            .model()
            .terminal("gx-coder")
            .is_some_and(|t| t.conn_state.is_dismissible_ended()));

        // Pump 2: `agents` termd now publishes `status_follow` with live `agent-coder` ->
        // real `apply_external_appeared` adopts it and swaps `gx-coder` back to `Live` IN PLACE!
        phase_tx.send("publish_status").unwrap();
        assert!(wake.wait_until(Duration::from_secs(5), || {
            let (_, news) = sessions.pump();
            apply_session_news(
                &mut wall,
                news,
                3_000,
                |id| sessions.screen(id),
                |_, _, _, _, _| {},
                |_| {},
                |_, _| {},
            );
            apply_external_appeared(&mut wall, &mut sessions);
            wall.model()
                .terminal("gx-coder")
                .is_some_and(|t| t.conn_state.is_live())
                && sessions
                    .screen("gx-coder")
                    .is_some_and(|s| screen_contains(s, "RUN-2-RESUMED-IN-PLACE"))
        }));
        assert_eq!(
            wall.groups().group_of("gx-coder").as_deref(),
            Some(saved_gid.as_str()),
            "resumed local gx-coder must stay in its exact saved group"
        );
        assert_eq!(
            wall.model().terminal("gx-coder").unwrap().position,
            saved_pos,
            "resumed local gx-coder must stay at its exact saved position"
        );
        assert_eq!(
            wall.model()
                .order()
                .iter()
                .filter(|id| *id == "gx-coder")
                .count(),
            1,
            "resume must swap in place with no duplicate panel"
        );
        assert!(matches!(
            wall.model().terminal("gx-coder").unwrap().conn_state,
            PanelConnState::Live { .. }
        ));

        drop(sessions);
        let _ = extra_server.join();
        prim_stop.store(true, Ordering::Release);
        let _ = prim_server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// End-to-end multi-pump integration test (Should-Fix 3):
    /// `spawned` starts an async remote mux attach whose subscribe reply is still in flight;
    /// `removed(cleanup)` arrives BEFORE `RemoteAttached` mounts on `wall`.
    /// Unconditional cleanup cancels `pending_remote_attaches`, `pending_named_spawns`, and
    /// `sessions.dismiss` so when the mock mux finally replies, ZERO ghost panel mounts on `wall`!
    #[test]
    fn multi_pump_cleanup_before_remote_attach_mounts_cancels_in_flight_mux_subscribe() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{mpsc, Arc, Condvar, Mutex};
        use std::time::{Duration, Instant};
        use term_session::{Sessions, Target};
        use termd_client::frame::{self, ty, Frame, FrameDecoder};
        use wall_core::bus::BusHostStatus;
        use wall_core::model::WallEffect;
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

        #[derive(Default)]
        struct WakeSig {
            pair: (Mutex<u64>, Condvar),
        }
        impl WakeSig {
            fn waker(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
                let s = Arc::clone(self);
                Arc::new(move || {
                    let (m, cv) = &s.pair;
                    *m.lock().unwrap() += 1;
                    cv.notify_all();
                })
            }
            fn wait_until(&self, timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
                let deadline = Instant::now() + timeout;
                let (m, cv) = &self.pair;
                loop {
                    let seen = *m.lock().unwrap();
                    if pred() {
                        return true;
                    }
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return pred();
                    }
                    let g = m.lock().unwrap();
                    if *g != seen {
                        continue;
                    }
                    let _ = cv.wait_timeout(g, rem.min(Duration::from_millis(50)));
                }
            }
        }

        fn read_frame(
            s: &mut std::os::unix::net::UnixStream,
            dec: &mut FrameDecoder,
        ) -> Option<Frame> {
            let mut buf = [0u8; 4096];
            loop {
                if let Some(f) = dec.next_frame().ok().flatten() {
                    return Some(f);
                }
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => return None,
                    Ok(n) => dec.feed(&buf[..n]),
                }
            }
        }

        fn send_json(
            s: &mut std::os::unix::net::UnixStream,
            fty: u8,
            h: u32,
            v: serde_json::Value,
        ) {
            let _ = s.write_all(&frame::encode(fty, h, &serde_json::to_vec(&v).unwrap()));
        }

        fn send_repaint(s: &mut std::os::unix::net::UnixStream, h: u32, text: &[u8]) {
            let _ = s.write_all(&frame::encode_repaint(
                h,
                frame::RepaintHead {
                    seq: 1,
                    cols: 80,
                    rows: 24,
                    flags: 0,
                },
                text,
            ));
        }

        fn send_welcome(
            s: &mut std::os::unix::net::UnixStream,
            instance: &str,
            generation: u64,
            mux: bool,
        ) {
            let mut features = vec![
                "raw".to_string(),
                "status_follow".to_string(),
                "role".to_string(),
            ];
            if mux {
                features.push("mux".to_string());
                features.push("link_state".to_string());
            }
            let welcome = termd_client::Welcome {
                proto: [1, 10],
                daemon: "g3d-termd/mock".into(),
                engine: "mock-vt".into(),
                ns: Some("mock".into()),
                pid: Some(std::process::id()),
                features,
                max_frame: 16 << 20,
                instance: Some(instance.into()),
                generation: Some(generation),
                holder: None,
                conn: Some(1),
            };
            let _ = s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome));
        }

        let dir = std::env::temp_dir().join(format!(
            "g3d-mp-rem-{}-{}",
            std::process::id(),
            epoch_now_ms() % 100_000
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let prim_target = Target::namespace_in(&dir, "prim");
        let prim_sock = prim_target.resolve_socket().unwrap();
        let stream_sock = dir.join("stream.sock");

        let prim_listener = UnixListener::bind(&prim_sock).unwrap();
        let prim_stop = Arc::new(AtomicBool::new(false));
        let prim_stop_bg = Arc::clone(&prim_stop);
        let prim_server = std::thread::spawn(move || {
            prim_listener.set_nonblocking(true).ok();
            let mut stream = loop {
                if prim_stop_bg.load(Ordering::Acquire) {
                    return;
                }
                match prim_listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::yield_now();
                    }
                    Err(_) => return,
                }
            };
            stream.set_nonblocking(false).ok();
            let mut dec = FrameDecoder::default();
            let _ = read_frame(&mut stream, &mut dec);
            send_welcome(&mut stream, "prim-2", 1, false);
            while let Some(f) = read_frame(&mut stream, &mut dec) {
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap_or_default();
                let req = v["req"].as_u64().unwrap_or(0);
                send_json(
                    &mut stream,
                    ty::REPLY,
                    0,
                    serde_json::json!({"req": req, "ok": true, "terminals": [], "interval_ms": 500}),
                );
            }
        });

        let stream_listener = UnixListener::bind(&stream_sock).unwrap();
        let stream_stop = Arc::new(AtomicBool::new(false));
        let stream_stop_bg = Arc::clone(&stream_stop);
        let (sub_seen_tx, sub_seen_rx) = mpsc::channel::<()>();
        let (release_reply_tx, release_reply_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(Some(release_reply_rx)));
        let stream_server = std::thread::spawn(move || {
            stream_listener.set_nonblocking(true).ok();
            let mut handlers = Vec::new();
            while !stream_stop_bg.load(Ordering::Acquire) {
                match stream_listener.accept() {
                    Ok((mut s, _)) => {
                        s.set_nonblocking(false).ok();
                        let sub_seen_tx = sub_seen_tx.clone();
                        let release_rx = Arc::clone(&release_rx);
                        handlers.push(std::thread::spawn(move || {
                            let mut line = Vec::new();
                            let mut byte = [0u8; 1];
                            while let Ok(1) = s.read(&mut byte) {
                                line.push(byte[0]);
                                if byte[0] == b'\n' {
                                    break;
                                }
                            }
                            let req_json: serde_json::Value =
                                serde_json::from_slice(&line).unwrap_or_default();
                            match req_json["op"].as_str() {
                                Some("watch_links") => {
                                    let _ = s.write_all(
                                        b"{\"ev\":\"bus\",\"up\":true}\n{\"ev\":\"link\",\"host\":\"peer-b\",\"up\":true,\"ver\":1}\n",
                                    );
                                    let mut sink = [0u8; 64];
                                    while matches!(s.read(&mut sink), Ok(n) if n > 0) {}
                                }
                                Some("dial") => {
                                    let _ = s.write_all(b"{\"ok\":true}\n");
                                    let mut dec = FrameDecoder::default();
                                    let _ = read_frame(&mut s, &mut dec);
                                    send_welcome(&mut s, "peer-b-agents-1", 1, false);
                                    let mut next_h = 20u32;
                                    while let Some(f) = read_frame(&mut s, &mut dec) {
                                        if f.ty != ty::REQUEST {
                                            continue;
                                        }
                                        let v: serde_json::Value =
                                            serde_json::from_slice(&f.payload).unwrap_or_default();
                                        let req = v["req"].as_u64().unwrap_or(0);
                                        if v["op"].as_str() == Some("subscribe") {
                                            let tid = v["id"].as_str().unwrap_or("");
                                            if tid == "agent-ephemeral" {
                                                let _ = sub_seen_tx.send(());
                                                if let Some(rx) = release_rx.lock().unwrap().take()
                                                {
                                                    let _ =
                                                        rx.recv_timeout(Duration::from_secs(5));
                                                }
                                            }
                                            let h = next_h;
                                            next_h += 1;
                                            send_json(
                                                &mut s,
                                                ty::REPLY,
                                                0,
                                                serde_json::json!({
                                                    "req": req,
                                                    "ok": true,
                                                    "handle": h,
                                                    "role": "attach",
                                                    "seq": 1,
                                                    "cols": 80,
                                                    "rows": 24,
                                                    "instance": "peer-b-agents-1",
                                                    "generation": 1,
                                                    "created_at": 1
                                                }),
                                            );
                                            send_repaint(&mut s, h, tid.as_bytes());
                                        } else {
                                            send_json(
                                                &mut s,
                                                ty::REPLY,
                                                0,
                                                serde_json::json!({"req": req, "ok": true}),
                                            );
                                        }
                                    }
                                }
                                _ => {
                                    let _ = s.write_all(b"{\"ok\":true}\n");
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::yield_now();
                    }
                    Err(_) => break,
                }
            }
            for h in handlers {
                let _ = h.join();
            }
        });

        let wake = Arc::new(WakeSig::default());
        let mut sessions = Sessions::open_targets(&prim_target, &[], wake.waker()).unwrap();
        sessions.set_remote_stream_socket(stream_sock);
        let mut wall = Wall::new(
            WallStore::with_storage(Box::new(NullStorage), "mp-remote-cleanup"),
            WallOptions::default(),
        );
        let mut fleet_sync = FleetHostSync::default();
        let mut pending_attaches: HashMap<String, PendingRemoteFallback> = HashMap::new();
        let snap = AgentsSnapshot {
            gen: 1,
            host: Some("host-a".into()),
            hosts: vec![
                BusHostStatus {
                    host: "host-a".into(),
                    reachable: true,
                    error: None,
                },
                BusHostStatus {
                    host: "peer-b".into(),
                    reachable: true,
                    error: None,
                },
            ],
            ..AgentsSnapshot::default()
        };

        // Pump 1: `spawned` queues `AttachTerminal`, dispatched to real `sessions.attach_remote`
        // (subscribe stalls on mock mux before `RemoteAttached` ever arrives).
        apply_fleet_lifecycle_pump(
            &mut wall,
            Some(&mut sessions),
            &mut fleet_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap),
                stale: false,
                bus_connected: false,
                departed_reads: &DepartedReads::default(),
                agent_changes: vec![BusAgentChange {
                    host: "peer-b".into(),
                    agent: "ephemeral".into(),
                    change: "spawned".into(),
                    reason: String::new(),
                }],
                alive_events: &[],
            },
            |_| {},
        );
        for eff in wall.drain_effects() {
            if let WallEffect::AttachTerminal {
                id,
                unlinked_fallback_argv,
                cols,
                rows,
            } = eff
            {
                let res = sessions.attach_remote(&id).unwrap();
                assert!(matches!(res, term_session::RemoteAttachOutcome::Pending));
                pending_attaches.insert(
                    id,
                    PendingRemoteFallback {
                        unlinked_fallback_argv,
                        cols,
                        rows,
                    },
                );
            }
        }
        // Pump until mux connects and mock mux receives the stalled subscribe request.
        assert!(wake.wait_until(Duration::from_secs(5), || {
            sessions.pump();
            sub_seen_rx.try_recv().is_ok()
        }));
        assert!(wall
            .model()
            .terminal("peer-b/agents/agent-ephemeral")
            .is_none());
        assert!(pending_attaches.contains_key("peer-b/agents/agent-ephemeral"));

        // Pump 2: `removed(cleanup)` arrives BEFORE the panel mounted (`wall.release_terminal`
        // returns false): MUST STILL remove `pending_remote_attaches`, cancel pending spawn, and
        // call `sessions.dismiss`!
        apply_fleet_lifecycle_pump(
            &mut wall,
            Some(&mut sessions),
            &mut fleet_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap),
                stale: false,
                bus_connected: false,
                departed_reads: &DepartedReads::default(),
                agent_changes: vec![BusAgentChange {
                    host: "peer-b".into(),
                    agent: "ephemeral".into(),
                    change: "removed".into(),
                    reason: "cleanup".into(),
                }],
                alive_events: &[],
            },
            |_| {},
        );
        assert!(
            !pending_attaches.contains_key("peer-b/agents/agent-ephemeral"),
            "cleanup before mount must clear pending_remote_attaches unconditionally"
        );

        // Pump 3: Release the stalled subscribe reply AND attach a second FIFO sentinel remote
        // panel `peer-b/agents/agent-sentinel`. Once sentinel mounts, the late outcome for
        // `ephemeral` has already been processed and MUST NOT have mounted any ghost panel!
        release_reply_tx.send(()).unwrap();
        let _ = sessions.attach_remote("peer-b/agents/agent-sentinel");
        assert!(wake.wait_until(Duration::from_secs(5), || {
            let (_, news) = sessions.pump();
            let _ = apply_session_news(
                &mut wall,
                news,
                4_000,
                |id| sessions.screen(id),
                |_, _, _, _, _| {},
                |_| {},
                |wall, item| {
                    apply_remote_attached_item(wall, &sessions, &mut pending_attaches, item);
                },
            );
            wall.model()
                .terminal("peer-b/agents/agent-sentinel")
                .is_some()
        }));
        assert!(
            wall.model()
                .terminal("peer-b/agents/agent-ephemeral")
                .is_none(),
            "late RemoteAttached after pre-mount cleanup must never mount a ghost panel"
        );
        assert!(
            sessions.screen("peer-b/agents/agent-ephemeral").is_none(),
            "dismissed in-flight remote session must not remain in Sessions"
        );

        drop(sessions);
        stream_stop.store(true, Ordering::Release);
        let _ = stream_server.join();
        prim_stop.store(true, Ordering::Release);
        let _ = prim_server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Should-Fix 6: Boot, primary reconnect (`adopt_returned_termd`), and `wall.import` must
    /// never prune saved local `gx-*` / `agents/agent-*` or remote ids from `WallStore` when
    /// calling `Wall::set_live_terminals`.
    #[test]
    fn preserved_live_ids_never_prunes_saved_local_agents_or_remote_panels() {
        use std::sync::{Arc, Mutex};
        use wall_core::conn::Role;
        use wall_core::store::{Storage, WallStore};
        use wall_core::wall::{Wall, WallOptions};

        #[derive(Clone, Default)]
        struct MemStorage(Arc<Mutex<Option<Vec<u8>>>>);
        impl Storage for MemStorage {
            fn load(&self, _scope: &str) -> std::io::Result<Option<Vec<u8>>> {
                Ok(self.0.lock().unwrap().clone())
            }
            fn save(&self, _scope: &str, bytes: &[u8]) -> std::io::Result<()> {
                *self.0.lock().unwrap() = Some(bytes.to_vec());
                Ok(())
            }
        }

        let mem = MemStorage::default();
        let long_local_id = local_agent_panel_id(&"x".repeat(70));
        {
            let mut wall = Wall::new(
                WallStore::with_storage(Box::new(mem.clone()), "boot-preserve"),
                WallOptions::default(),
            );
            wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
            wall.terminal_appeared(TerminalAppeared::new("t_dead", 80, 24));
            wall.terminal_appeared(
                TerminalAppeared::new("gx-saved", 80, 24).with_role(Role::Attach),
            );
            wall.terminal_appeared(
                TerminalAppeared::new(&long_local_id, 80, 24).with_role(Role::Attach),
            );
            wall.terminal_appeared(
                TerminalAppeared::new("peer-b/agents/agent-rem", 80, 24).with_role(Role::Attach),
            );
            assert!(wall.run("wall.group gx-saved t1").text.starts_with("OK"));
            wall.drain_effects();
        }

        // Also verify B7: a legacy pre-Stage-2 `WallStore` containing a shorthand `<name>@<host>`
        // key (and an in-memory unmigrated shorthand key passed to `preserved_live_ids`) is never
        // pruned at boot and migrates cleanly onto `<host>/agents/agent-<name>`.
        let shorthand_mem = MemStorage::default();
        let legacy_doc = serde_json::json!({
            "positions": { "coder@peer-b": { "x": 11.0, "y": 22.0 }, "t1": { "x": 0.0, "y": 0.0 } },
            "names": { "coder@peer-b": "Coder" },
            "hidden": ["coder@peer-b"],
            "groups": {
                "g1": {
                    "name": "Dev",
                    "layout": "tile",
                    "columns": 2,
                    "gap": 1.0,
                    "origin": null,
                    "members": ["coder@peer-b", "t1"]
                }
            }
        });
        *shorthand_mem.0.lock().unwrap() = Some(serde_json::to_vec(&legacy_doc).unwrap());
        let mut shorthand_wall = Wall::new(
            WallStore::with_storage(Box::new(shorthand_mem), "boot-shorthand"),
            WallOptions::default(),
        );
        let shorthand_preserve =
            super::super::preserved_live_ids(&shorthand_wall, &["t1".to_owned()]);
        let shorthand_pruned = shorthand_wall.set_live_terminals(&shorthand_preserve);
        assert!(shorthand_pruned.is_empty(), "{shorthand_pruned:?}");
        assert!(shorthand_wall
            .store()
            .known_terminal_ids()
            .contains("peer-b/agents/agent-coder"));
        assert_eq!(
            shorthand_wall.store().name("peer-b/agents/agent-coder"),
            Some("Coder")
        );
        assert!(shorthand_wall.store().hidden("peer-b/agents/agent-coder"));
        assert_eq!(
            shorthand_wall.store().group_of("peer-b/agents/agent-coder"),
            Some("g1")
        );

        // Reboot with ONLY primary `t1` live (`t_dead` gone; `gx-saved`, `long_local_id`, and
        // `peer-b/agents/agent-rem` not currently running in termd).
        let mut store2 = WallStore::with_storage(Box::new(mem), "boot-preserve");
        // Even an unmigrated in-memory shorthand key is protected by `preserved_live_ids`.
        store2.set_name("inmem@peer-b", "InMem");
        let mut wall2 = Wall::new(store2, WallOptions::default());
        let preserve = super::super::preserved_live_ids(&wall2, &["t1".to_owned()]);
        let pruned = wall2.set_live_terminals(&preserve);
        assert!(
            !pruned.iter().any(|id| id == "inmem@peer-b"),
            "in-memory shorthand id must be preserved by preserved_live_ids: {pruned:?}"
        );
        assert!(
            pruned.iter().any(|id| id == "t_dead"),
            "dead primary shell t_dead should still prune: {pruned:?}"
        );
        assert!(
            !pruned.iter().any(|id| id == "gx-saved"),
            "saved local gx-saved must never be pruned by absence: {pruned:?}"
        );
        assert!(
            !pruned.iter().any(|id| id == &long_local_id),
            "saved long local agent id must never be pruned by absence: {pruned:?}"
        );
        assert!(
            !pruned.iter().any(|id| id == "peer-b/agents/agent-rem"),
            "saved remote panel must never be pruned by absence: {pruned:?}"
        );
        assert!(wall2.store().known_terminal_ids().contains("gx-saved"));
        assert!(wall2.store().known_terminal_ids().contains(&long_local_id));
        assert!(wall2
            .store()
            .known_terminal_ids()
            .contains("peer-b/agents/agent-rem"));
        assert!(
            wall2.store().group_of("gx-saved").is_some(),
            "saved group containing gx-saved must remain intact across boot prune"
        );
    }

    #[test]
    fn collapse_os_events_emits_one_probe_preferring_wake() {
        use crate::os_events::OsEventReason;

        assert_eq!(collapse_os_events(&[]), None);
        assert_eq!(
            collapse_os_events(&[OsEventReason::Network, OsEventReason::Network]),
            Some(OsEventReason::Network)
        );
        assert_eq!(
            collapse_os_events(&[OsEventReason::Network, OsEventReason::Wake]),
            Some(OsEventReason::Wake)
        );
        assert_eq!(
            collapse_os_events(&[OsEventReason::Wake, OsEventReason::Network]),
            Some(OsEventReason::Wake)
        );
    }

    /// Stage 2 A1 + A3 (B6, R2, R3, R4, N12): end-to-end against real mock local `g3d-termd` and
    /// bus `stream.sock` sockets:
    /// - `B6`: `sessions = None` (`Terminals::Connecting`) NEVER mutates `WallStore` or converts.
    /// - `R2`: hosts listed in `snap.hosts` whose `watch_links` link is NOT up (`peer-down`) keep
    ///   their working SSH shell untouched.
    /// - `R3`: invalid `AgentRecord.session` (`"bad/sess"`) fails validation and skips conversion
    ///   without killing or losing the panel.
    /// - `R4`: failed primary `kill_primary_sync` rolls back without rekeying `WallStore` or
    ///   unmounting `t3`; once primary `kill` succeeds, `t3`/`t5`/`t6` are synchronously killed on
    ///   local `g3d-termd`, canonical panels attach through `stream.sock`, layout/groups/names/hidden
    ///   are preserved, and `N12` transfers focus from focused `t3` onto `peer-b/agents/agent-lead`.
    #[test]
    fn stage2_a1_canonical_ids_and_a3_legacy_ssh_conversion_in_place_and_idempotent() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Condvar, Mutex,
        };
        use std::time::Duration;
        use term_session::{Sessions, Target};
        use termd_client::frame::{self, ty, FrameDecoder};
        use wall_core::bus::{AgentRecord, BusHostStatus};
        use wall_core::geom::Point;
        use wall_core::store::{Storage, WallStore};
        use wall_core::wall::{Wall, WallOptions};

        #[derive(Clone, Default)]
        struct MemStorage(Arc<Mutex<HashMap<String, Vec<u8>>>>);
        impl Storage for MemStorage {
            fn load(&self, scope: &str) -> std::io::Result<Option<Vec<u8>>> {
                Ok(self.0.lock().unwrap().get(scope).cloned())
            }
            fn save(&self, scope: &str, bytes: &[u8]) -> std::io::Result<()> {
                self.0
                    .lock()
                    .unwrap()
                    .insert(scope.to_owned(), bytes.to_vec());
                Ok(())
            }
        }

        struct WakeGate {
            state: Mutex<u64>,
            cv: Condvar,
        }
        impl WakeGate {
            fn new() -> Arc<Self> {
                Arc::new(Self {
                    state: Mutex::new(0),
                    cv: Condvar::new(),
                })
            }
            fn signal(&self) {
                let mut g = self.state.lock().unwrap();
                *g += 1;
                self.cv.notify_all();
            }
            fn wait_until(&self, timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
                let deadline = std::time::Instant::now() + timeout;
                loop {
                    let seen = *self.state.lock().unwrap();
                    if pred() {
                        return true;
                    }
                    let Some(rem) = deadline.checked_duration_since(std::time::Instant::now())
                    else {
                        return pred();
                    };
                    let g = self.state.lock().unwrap();
                    if *g != seen {
                        continue;
                    }
                    let _ = self.cv.wait_timeout(g, rem).unwrap();
                }
            }
        }

        fn read_frame(
            s: &mut std::os::unix::net::UnixStream,
            dec: &mut FrameDecoder,
        ) -> Option<frame::Frame> {
            let mut buf = [0u8; 4096];
            loop {
                if let Ok(Some(f)) = dec.next_frame() {
                    return Some(f);
                }
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => return None,
                    Ok(n) => dec.feed(&buf[..n]),
                }
            }
        }

        fn send_json(
            s: &mut std::os::unix::net::UnixStream,
            kind: u8,
            handle: u32,
            v: serde_json::Value,
        ) {
            let _ = s.write_all(&frame::encode_json(kind, handle, &v));
        }

        fn send_welcome(s: &mut std::os::unix::net::UnixStream, instance: &str) {
            let welcome = termd_client::Welcome {
                proto: [1, 10],
                daemon: "g3d-termd/mock".into(),
                engine: "mock-vt".into(),
                ns: Some("mock".into()),
                pid: Some(std::process::id()),
                features: vec![
                    "raw".into(),
                    "status_follow".into(),
                    "role".into(),
                    "state_events".into(),
                    "suspend".into(),
                ],
                max_frame: 16 << 20,
                instance: Some(instance.into()),
                generation: Some(1),
                holder: None,
                conn: Some(1),
            };
            let _ = s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome));
        }

        let dir = std::env::temp_dir().join(format!(
            "g3d-mp-a3-{}-{}",
            std::process::id(),
            epoch_now_ms() % 100_000
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let prim_target = Target::namespace_in(&dir, "prim");
        let prim_sock = prim_target.resolve_socket().unwrap();
        let stream_sock = dir.join("stream.sock");

        let prim_listener = UnixListener::bind(&prim_sock).unwrap();
        let prim_stop = Arc::new(AtomicBool::new(false));
        let prim_stop_bg = Arc::clone(&prim_stop);
        let fail_kills = Arc::new(AtomicBool::new(true));
        let fail_kills_bg = Arc::clone(&fail_kills);
        let killed_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let killed_ids_bg = Arc::clone(&killed_ids);
        let prim_server = std::thread::spawn(move || {
            prim_listener.set_nonblocking(true).ok();
            let mut stream = loop {
                if prim_stop_bg.load(Ordering::Acquire) {
                    return;
                }
                match prim_listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::yield_now();
                    }
                    Err(_) => return,
                }
            };
            stream.set_nonblocking(false).ok();
            let mut dec = FrameDecoder::default();
            let _ = read_frame(&mut stream, &mut dec);
            send_welcome(&mut stream, "prim-a3");
            while let Some(f) = read_frame(&mut stream, &mut dec) {
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap_or_default();
                let req = v["req"].as_u64().unwrap_or(0);
                if v["op"].as_str() == Some("kill") {
                    let id = v["id"].as_str().unwrap_or("").to_owned();
                    if fail_kills_bg.load(Ordering::Acquire) {
                        send_json(
                            &mut stream,
                            ty::REPLY,
                            0,
                            serde_json::json!({
                                "req": req,
                                "ok": false,
                                "code": "restart",
                                "message": "primary restarting"
                            }),
                        );
                    } else {
                        killed_ids_bg.lock().unwrap().push(id);
                        send_json(
                            &mut stream,
                            ty::REPLY,
                            0,
                            serde_json::json!({"req": req, "ok": true}),
                        );
                    }
                } else {
                    send_json(
                        &mut stream,
                        ty::REPLY,
                        0,
                        serde_json::json!({"req": req, "ok": true, "terminals": [], "interval_ms": 500}),
                    );
                }
            }
        });

        let stream_listener = UnixListener::bind(&stream_sock).unwrap();
        let stream_stop = Arc::new(AtomicBool::new(false));
        let stream_stop_bg = Arc::clone(&stream_stop);
        let stream_server = std::thread::spawn(move || {
            stream_listener.set_nonblocking(true).ok();
            let mut handlers = Vec::new();
            while !stream_stop_bg.load(Ordering::Acquire) {
                match stream_listener.accept() {
                    Ok((mut s, _)) => {
                        s.set_nonblocking(false).ok();
                        handlers.push(std::thread::spawn(move || {
                            let mut line = Vec::new();
                            let mut byte = [0u8; 1];
                            while let Ok(1) = s.read(&mut byte) {
                                line.push(byte[0]);
                                if byte[0] == b'\n' {
                                    break;
                                }
                            }
                            let req_json: serde_json::Value =
                                serde_json::from_slice(&line).unwrap_or_default();
                            match req_json["op"].as_str() {
                                Some("watch_links") => {
                                    // `peer-b` stream link is UP; `peer-down` is explicitly DOWN.
                                    let _ = s.write_all(
                                        b"{\"ev\":\"bus\",\"up\":true}\n{\"ev\":\"link\",\"host\":\"peer-b\",\"up\":true,\"ver\":1}\n{\"ev\":\"link\",\"host\":\"peer-down\",\"up\":false,\"ver\":1}\n",
                                    );
                                    let mut sink = [0u8; 64];
                                    while matches!(s.read(&mut sink), Ok(n) if n > 0) {}
                                }
                                Some("dial") => {
                                    let _ = s.write_all(b"{\"ok\":true}\n");
                                    let mut dec = FrameDecoder::default();
                                    let _ = read_frame(&mut s, &mut dec);
                                    send_welcome(&mut s, "peer-b-1");
                                    let mut next_h = 30u32;
                                    while let Some(f) = read_frame(&mut s, &mut dec) {
                                        if f.ty != ty::REQUEST {
                                            continue;
                                        }
                                        let v: serde_json::Value =
                                            serde_json::from_slice(&f.payload).unwrap_or_default();
                                        let req = v["req"].as_u64().unwrap_or(0);
                                        if v["op"].as_str() == Some("subscribe") {
                                            let h = next_h;
                                            next_h += 1;
                                            send_json(
                                                &mut s,
                                                ty::REPLY,
                                                0,
                                                serde_json::json!({
                                                    "req": req,
                                                    "ok": true,
                                                    "handle": h,
                                                    "role": "attach",
                                                    "seq": 1,
                                                    "cols": 80,
                                                    "rows": 24,
                                                    "instance": "peer-b-1",
                                                    "generation": 1,
                                                    "created_at": 1
                                                }),
                                            );
                                            send_json(
                                                &mut s,
                                                ty::EVENT,
                                                h,
                                                serde_json::json!({
                                                    "ev": "state",
                                                    "ver": 1,
                                                    "generation": 1,
                                                    "created_at": 1,
                                                    "cols": 80,
                                                    "rows": 24,
                                                    "modes": {},
                                                    "title": "",
                                                    "pwd": "",
                                                    "owner": null,
                                                    "last_writer": null,
                                                    "you": {"conn": 1, "role": "attach", "transient": false, "suspended": false}
                                                }),
                                            );
                                            send_json(
                                                &mut s,
                                                ty::REPAINT,
                                                h,
                                                serde_json::json!({
                                                    "seq": 1,
                                                    "cols": 80,
                                                    "rows": 24,
                                                    "raw": "a3-live",
                                                    "view": false,
                                                    "offset": 0,
                                                    "scrollback_rows": 0
                                                }),
                                            );
                                        } else {
                                            send_json(
                                                &mut s,
                                                ty::REPLY,
                                                0,
                                                serde_json::json!({"req": req, "ok": true}),
                                            );
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::yield_now();
                    }
                    Err(_) => break,
                }
            }
            for h in handlers {
                let _ = h.join();
            }
        });

        let wake = WakeGate::new();
        let wake_cb = Arc::clone(&wake);
        let mut sessions =
            Sessions::open_targets(&prim_target, &[], Arc::new(move || wake_cb.signal()))
                .expect("connect mock sessions");
        sessions.set_remote_stream_socket(stream_sock);
        assert!(
            wake.wait_until(Duration::from_secs(5), || {
                let _ = sessions.pump();
                sessions.is_bus_stream_serving()
                    && sessions.bus_host_link_up("peer-b") == Some(true)
            }),
            "watch_links must report stream serving and peer-b up"
        );

        let mem = MemStorage::default();
        {
            let mut seed = WallStore::with_storage(Box::new(mem.clone()), "a3-migrate");
            seed.set_attached("t3", Some("lead@peer-b"));
            seed.set_name("t3", "Lead");
            seed.set_attached("t5", Some("custom@peer-b"));
            seed.set_position("t5", Point::new(42.0, -18.0));
            seed.set_attached("t6", Some("dup@peer-b"));
            seed.set_attached("t7", Some("far@unlinked-host"));
            seed.set_attached("t8", Some("bot@peer-down"));
            seed.set_attached("t9", Some("bad@peer-b"));
        }
        let mut wall = Wall::new(
            WallStore::with_storage(Box::new(mem.clone()), "a3-migrate"),
            WallOptions::default(),
        );
        // Free canvas: the remembered spots asserted below are not row slots.
        assert!(wall.run("wall.config strips false").text.starts_with("OK"));

        // Set up legacy local SSH panels:
        // - `t3`: attached to `lead@peer-b` (in Tile group with `t4`, renamed, hidden, FOCUSED)
        // - `t5`: attached to `custom@peer-b` (custom ns `work` & session `sess-9`)
        // - `t6`: attached to `dup@peer-b` (canonical already mounted)
        // - `t7`: attached to `far@unlinked-host` (unlinked -> must NOT convert)
        // - `t8`: attached to `bot@peer-down` (listed in snap.hosts, link DOWN -> must NOT convert, R2)
        // - `t9`: attached to `bad@peer-b` (invalid session `"bad/sess"` -> must NOT convert, R3)
        // - `t4`: plain local shell (no `attached` -> must NOT convert)
        for tid in [
            "t3",
            "t4",
            "t5",
            "t6",
            "t7",
            "t8",
            "t9",
            "peer-b/agents/agent-dup",
        ] {
            wall.terminal_appeared(TerminalAppeared::adopted(tid, 80, 24));
        }
        wall.run("wall.group t3 t4");
        let g1 = wall.groups().group_of("t3").expect("t3 grouped with t4");
        wall.run("wall.focus t3");
        assert_eq!(wall.model().focused_id(), Some("t3"));
        wall.drain_effects();

        let snap = AgentsSnapshot {
            gen: 1,
            host: Some("host-a".into()),
            hosts: vec![
                BusHostStatus {
                    host: "host-a".into(),
                    reachable: true,
                    error: None,
                },
                BusHostStatus {
                    host: "peer-b".into(),
                    reachable: true,
                    error: None,
                },
                BusHostStatus {
                    host: "peer-down".into(),
                    reachable: false,
                    error: Some("offline".into()),
                },
            ],
            agents: vec![
                AgentRecord {
                    name: "lead".into(),
                    host: Some("peer-b".into()),
                    namespace: Some("agents".into()),
                    session: "agent-lead".into(),
                    live: true,
                    ..AgentRecord::default()
                },
                AgentRecord {
                    name: "custom".into(),
                    host: Some("peer-b".into()),
                    namespace: Some("work".into()),
                    session: "sess-9".into(),
                    live: true,
                    ..AgentRecord::default()
                },
                AgentRecord {
                    name: "dup".into(),
                    host: Some("peer-b".into()),
                    namespace: Some("agents".into()),
                    session: "agent-dup".into(),
                    live: true,
                    ..AgentRecord::default()
                },
                AgentRecord {
                    name: "bad".into(),
                    host: Some("peer-b".into()),
                    namespace: Some("agents".into()),
                    session: "bad/sess".into(),
                    live: true,
                    ..AgentRecord::default()
                },
            ],
            ..AgentsSnapshot::default()
        };

        // A1 + R3 check: validated canonical resolution matches `wall::attach_agent` and rejects invalid ids.
        assert_eq!(
            canonical_remote_agent_panel_id("peer-b", "lead", Some(&snap)).as_deref(),
            Some("peer-b/agents/agent-lead")
        );
        assert_eq!(
            canonical_remote_agent_panel_id("peer-b", "custom", Some(&snap)).as_deref(),
            Some("peer-b/work/sess-9")
        );
        assert_eq!(
            canonical_remote_agent_panel_id("peer-b", "unknown", Some(&snap)).as_deref(),
            Some("peer-b/agents/agent-unknown")
        );
        assert_eq!(
            canonical_remote_agent_panel_id("peer-b", "bad", Some(&snap)),
            None,
            "invalid session containing '/' must be rejected before attach or store rekey (R3)"
        );

        // B6 check: `sessions = None` (`Terminals::Connecting`) MUST NOT convert or mutate store!
        let mut fleet_sync = FleetHostSync::default();
        let mut pending_attaches = HashMap::new();
        let mut unmounted = Vec::new();
        let res_connecting = apply_fleet_lifecycle_pump(
            &mut wall,
            None,
            &mut fleet_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap),
                stale: false,
                bus_connected: false,
                departed_reads: &DepartedReads::default(),
                agent_changes: vec![],
                alive_events: &[],
            },
            |id| unmounted.push(id.to_owned()),
        );
        assert!(
            !res_connecting.mutated && unmounted.is_empty(),
            "B6: A3 must never convert while Terminals::Connecting (sessions=None)"
        );
        assert!(wall.model().terminal("t3").is_some());

        // R4 check: while local primary `kill_primary_sync` fails, A3 MUST NOT rekey store or
        // unmount `t3`, leaving `t3` intact to retry once primary recovers!
        let res_kill_err = apply_fleet_lifecycle_pump(
            &mut wall,
            Some(&mut sessions),
            &mut fleet_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap),
                stale: false,
                bus_connected: false,
                departed_reads: &DepartedReads::default(),
                agent_changes: vec![],
                alive_events: &[],
            },
            |id| unmounted.push(id.to_owned()),
        );
        assert!(
            !res_kill_err.mutated && unmounted.is_empty(),
            "R4: failed kill_primary_sync must defer conversion without rekeying WallStore"
        );
        assert!(wall.model().terminal("t3").is_some());
        assert_eq!(wall.store().attached("t3"), Some("lead@peer-b"));

        // Now primary `kill` succeeds: A3 converts t3, t5, t6; leaves t4 (local), t7 (unlinked),
        // t8 (peer-down link down, R2), and t9 (invalid session, R3).
        fail_kills.store(false, Ordering::Release);
        let res1 = apply_fleet_lifecycle_pump(
            &mut wall,
            Some(&mut sessions),
            &mut fleet_sync,
            &mut pending_attaches,
            FleetPumpInput {
                snap: Some(&snap),
                stale: false,
                bus_connected: false,
                departed_reads: &DepartedReads::default(),
                agent_changes: vec![],
                alive_events: &[],
            },
            |id| unmounted.push(id.to_owned()),
        );
        assert!(res1.mutated);
        assert!(unmounted.contains(&"t3".to_owned()));
        assert!(unmounted.contains(&"t5".to_owned()));
        assert!(unmounted.contains(&"t6".to_owned()));
        assert!(!unmounted.contains(&"t4".to_owned()));
        assert!(!unmounted.contains(&"t7".to_owned()));
        assert!(!unmounted.contains(&"t8".to_owned()));
        assert!(!unmounted.contains(&"t9".to_owned()));

        // Verify mock primary `g3d-termd` received synchronous `kill` for t3, t5, t6 ONLY!
        let killed = killed_ids.lock().unwrap().clone();
        assert!(killed.contains(&"t3".to_owned()), "killed={killed:?}");
        assert!(killed.contains(&"t5".to_owned()), "killed={killed:?}");
        assert!(killed.contains(&"t6".to_owned()), "killed={killed:?}");
        assert!(!killed.contains(&"t4".to_owned()), "killed={killed:?}");
        assert!(!killed.contains(&"t7".to_owned()), "killed={killed:?}");
        assert!(!killed.contains(&"t8".to_owned()), "killed={killed:?}");
        assert!(!killed.contains(&"t9".to_owned()), "killed={killed:?}");

        // Wait for real async `stream.sock` attach of `peer-b/agents/agent-lead` & `peer-b/work/sess-9`
        // to complete and mount via `apply_session_news` inline!
        assert!(
            wake.wait_until(Duration::from_secs(5), || {
                let (_, news) = sessions.pump();
                let _ = apply_session_news(
                    &mut wall,
                    news,
                    5_000,
                    |id| sessions.screen(id),
                    |_, _, _, _, _| {},
                    |_| {},
                    |wall, item| {
                        apply_remote_attached_item(wall, &sessions, &mut pending_attaches, item);
                    },
                );
                wall.model().terminal("peer-b/agents/agent-lead").is_some()
                    && wall.model().terminal("peer-b/work/sess-9").is_some()
            }),
            "canonical converted panels must attach and mount through stream.sock"
        );

        // Verify N12 focus preservation (focused `t3` transferred focus to `peer-b/agents/agent-lead`),
        // group membership, custom name, position, and untouched panels!
        assert_eq!(
            wall.model().focused_id(),
            Some("peer-b/agents/agent-lead"),
            "N12: converting a focused panel must preserve focus onto its canonical replacement"
        );
        assert_eq!(
            wall.groups()
                .group_of("peer-b/agents/agent-lead")
                .as_deref(),
            Some(g1.as_str())
        );
        assert_eq!(wall.model().name_of("peer-b/agents/agent-lead"), "Lead");
        assert_eq!(
            wall.store().position("peer-b/work/sess-9"),
            Some(Point::new(42.0, -18.0))
        );
        assert!(wall.model().terminal("t4").is_some());
        assert!(wall.model().terminal("t7").is_some());
        assert!(wall.model().terminal("t8").is_some());
        assert!(wall.model().terminal("t9").is_some());

        // Idempotency on Pump 2 AND on a second boot reloading persisted `WallStore`!
        assert!(
            plan_legacy_ssh_conversions(&wall, "host-a", Some(&snap), true, |h| {
                sessions.bus_host_link_up(h) == Some(true)
            })
            .is_empty(),
            "second pump must find zero legacy SSH panels left to convert"
        );
        let wall2 = Wall::new(
            WallStore::with_storage(Box::new(mem), "a3-migrate"),
            WallOptions::default(),
        );
        assert!(
            plan_legacy_ssh_conversions(&wall2, "host-a", Some(&snap), true, |h| {
                sessions.bus_host_link_up(h) == Some(true)
            })
            .is_empty(),
            "second boot must be 100% idempotent with zero conversions"
        );
        assert_eq!(wall2.store().attached("t7"), Some("far@unlinked-host"));
        assert_eq!(wall2.store().attached("t8"), Some("bot@peer-down"));
        assert_eq!(wall2.store().attached("t9"), Some("bad@peer-b"));

        drop(sessions);
        stream_stop.store(true, Ordering::Release);
        let _ = stream_server.join();
        prim_stop.store(true, Ordering::Release);
        let _ = prim_server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Stage 2 R5: `News::RemoteAttached` MUST apply inline inside `apply_session_news` in FIFO
    /// order so a newer `News::State` in the same `pump()` batch neither gets dropped (unmounted
    /// panel) nor gets overwritten by stale `RemoteAttached` metadata (already-mounted panel).
    #[test]
    fn remote_attached_applies_inline_ahead_of_newer_state_in_same_batch() {
        use wall_core::conn::Role;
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
            WallStore::with_storage(Box::new(NullStorage), "r5-inline"),
            WallOptions::default(),
        );
        let id_mounted = "peer-b/agents/agent-reconnected";
        let id_fresh = "peer-b/agents/agent-fresh";

        // Panel A is already mounted (e.g. re-dial after HostLink up).
        wall.terminal_appeared(
            TerminalAppeared::adopted(id_mounted, 80, 24).with_role(Role::Attach),
        );

        let make_own_state = |cols: u16, rows: u16, title: &str| {
            Box::new(term_session::StateEvent {
                ver: 5,
                generation: 2,
                created_at: 1,
                cols,
                rows,
                modes: term_session::WireModes::default(),
                title: title.into(),
                pwd: String::new(),
                owner: Some(term_session::OwnerInfo {
                    conn: 1,
                    client: "wall".into(),
                    transient: false,
                }),
                last_writer: None,
                you: term_session::StateYou {
                    conn: 1,
                    role: Role::Own,
                    transient: false,
                    lease: None,
                    viewport: None,
                    suspended: false,
                },
                reason: None,
            })
        };

        let live_state = term_session::PanelConnState::Live {
            instance: "inst-2".into(),
            generation: 2,
        };
        let news = vec![
            // Mounted panel: RemoteAttached (Attach, 80x24) followed in same batch by State (Own, 110x34).
            News::RemoteAttached {
                id: id_mounted.into(),
                cols: 80,
                rows: 24,
                conn_state: live_state.clone(),
                role: Role::Attach,
                restored: true,
            },
            News::State {
                id: id_mounted.into(),
                state: make_own_state(110, 34, "reconnected-own"),
            },
            // Unmounted panel: RemoteAttached (Attach, 80x24) followed in same batch by State (Own, 96x28).
            News::RemoteAttached {
                id: id_fresh.into(),
                cols: 80,
                rows: 24,
                conn_state: live_state,
                role: Role::Attach,
                restored: true,
            },
            News::State {
                id: id_fresh.into(),
                state: make_own_state(96, 28, "fresh-own"),
            },
        ];

        let out = apply_session_news(
            &mut wall,
            news,
            1_000,
            |_| None,
            |_, _, _, _, _| {},
            |_| {},
            |wall, item| {
                if wall.model().terminal(&item.id).is_some() {
                    wall.terminal_role(&item.id, item.role);
                    wall.terminal_conn_state(&item.id, item.conn_state);
                    wall.terminal_resized(&item.id, u32::from(item.cols), u32::from(item.rows));
                } else {
                    wall.terminal_appeared(
                        TerminalAppeared::adopted(
                            item.id,
                            u32::from(item.cols),
                            u32::from(item.rows),
                        )
                        .with_conn_state(item.conn_state)
                        .with_role(item.role),
                    );
                }
            },
        );
        assert!(out.heard && out.ui_heard && out.ended_any);

        let mounted = wall.model().terminal(id_mounted).expect("mounted panel");
        assert_eq!(
            mounted.role,
            Role::Own,
            "newer News::State role must not be overwritten by RemoteAttached"
        );
        assert_eq!((mounted.cols, mounted.rows), (110, 34));
        assert_eq!(mounted.shell_title, "reconnected-own");

        let fresh = wall
            .model()
            .terminal(id_fresh)
            .expect("fresh panel mounted");
        assert_eq!(
            fresh.role,
            Role::Own,
            "in-batch News::State after RemoteAttached must apply onto newly mounted panel"
        );
        assert_eq!((fresh.cols, fresh.rows), (96, 28));
        assert_eq!(fresh.shell_title, "fresh-own");
    }

    #[test]
    fn m2_case_folded_remote_host_dedupes_spawned_and_cleans_up_mixed_case_saved_panel() {
        // M2 regression: saved store has mixed-case `"Peer-Mix/agents/agent-worker"`, while
        // `rmuxai` emits lowercase `"peer-mix"` in `BusAgentChange`, `BusHostAlive`, and
        // `AgentsSnapshot` departed reads. Spawn must replace in-place (zero duplicate panel!)
        // and cleanup / departed seed must release the exact saved panel id.
        use wall_core::bus::{AgentRecord, BusHostStatus};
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
            WallStore::with_storage(Box::new(NullStorage), "m2-case"),
            WallOptions::default(),
        );
        let saved_id = "Peer-Mix/agents/agent-worker";
        wall.terminal_appeared(TerminalAppeared::adopted(saved_id, 80, 24));
        let mut sync = FleetHostSync::default();
        let pending: HashMap<String, PendingRemoteFallback> = HashMap::new();

        let actions_spawn = plan_agent_change_events(
            &wall,
            "local-host",
            &mut sync,
            &pending,
            vec![BusAgentChange {
                host: "peer-mix".into(),
                agent: "worker".into(),
                change: "spawned".into(),
                reason: String::new(),
            }],
        );
        assert!(
            actions_spawn.auto_attach_remote.is_empty(),
            "M2: lowercase spawned event must NOT auto-attach a duplicate panel: {actions_spawn:?}"
        );
        assert_eq!(
            actions_spawn.replace_remote,
            vec![(saved_id.to_owned(), false)]
        );

        let actions_cleanup = plan_agent_change_events(
            &wall,
            "local-host",
            &mut sync,
            &pending,
            vec![BusAgentChange {
                host: "peer-mix".into(),
                agent: "worker".into(),
                change: "removed".into(),
                reason: "cleanup".into(),
            }],
        );
        assert_eq!(
            actions_cleanup.release_cleaned_up,
            vec![saved_id.to_owned()]
        );

        // Also test `reconcile_fleet_liveness` with mixed-case alive + departed snapshot.
        let mut live_sync = FleetHostSync::default();
        let _ = reconcile_fleet_liveness(
            &wall,
            &mut live_sync,
            None,
            false,
            true,
            &DepartedReads::default(),
            &[BusHostAlive {
                host: "Peer-Mix".into(),
                up: false,
            }],
        );
        let snap = AgentsSnapshot {
            host: Some("local-host".into()),
            hosts: vec![BusHostStatus {
                host: "peer-mix".into(),
                reachable: true,
                error: None,
            }],
            agents: vec![AgentRecord {
                name: "worker".into(),
                host: Some("peer-mix".into()),
                host_reachable: true,
                live: false,
                ended_at: "2026-12-08T00:00:00Z".into(),
                ..AgentRecord::default()
            }],
            ..AgentsSnapshot::default()
        };
        let mut departed = DepartedReads::default();
        departed.hosts.insert("Peer-Mix".into());
        let liveness = reconcile_fleet_liveness(
            &wall,
            &mut live_sync,
            Some(&snap),
            false,
            false,
            &departed,
            &[BusHostAlive {
                host: "peer-mix".into(),
                up: true,
            }],
        );
        assert_eq!(liveness.release_cleaned_up, vec![saved_id.to_owned()]);
    }

    #[test]
    fn m3d_batch_rekey_preserves_original_focused_panel_pending_focus() {
        // M3d regression: converting two legacy panels (`t4` focused, `t5` sibling) in one batch
        // must keep `pending_rekey_focus` on `t4`'s canonical replacement rather than letting `t5`
        // (which only received temporary fallback focus from `restore_focus_after`) steal it.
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

        let mut seed = WallStore::with_storage(Box::new(NullStorage), "m3d-focus");
        seed.set_attached("t4", Some("alpha@peer-a"));
        seed.set_attached("t5", Some("beta@peer-a"));
        let mut wall = Wall::new(seed, WallOptions::default());
        wall.terminal_appeared(TerminalAppeared::new("t4", 80, 24));
        wall.terminal_appeared(TerminalAppeared::new("t5", 80, 24));
        wall.run("wall.focus t4");
        assert_eq!(wall.model().focused_id(), Some("t4"));

        let canon_a = "peer-a/agents/agent-alpha";
        let canon_b = "peer-a/agents/agent-beta";
        assert!(wall.rekey_legacy_ssh_panel("t4", canon_a));
        assert!(wall.rekey_legacy_ssh_panel("t5", canon_b));

        // Mount `canon_b` first, then `canon_a`: focus MUST end on `canon_a`!
        wall.terminal_appeared(TerminalAppeared::adopted(canon_b, 80, 24));
        wall.terminal_appeared(TerminalAppeared::adopted(canon_a, 80, 24));
        assert_eq!(
            wall.model().focused_id(),
            Some(canon_a),
            "M3d: focus must return to the originally focused panel's replacement"
        );
    }
}
