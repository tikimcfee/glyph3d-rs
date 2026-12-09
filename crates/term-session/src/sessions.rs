//! Window-facing [`Sessions`] collection and [`News`] events matching `crates/wall-app/src/app/`'s
//! seam.
//!
//! Each adopted or spawned terminal runs its [`glyph_vt::Vt`] emulator on its own background OS
//! thread ([`TerminalSession`]). On the window thread:
//! - [`Sessions::pump`] swaps finished, frame-coalesced [`Screen`] rows into each session's
//!   window-owned `front_screen` and emits [`News`] transitions (`Filled`, `State`, `ConnState`,
//!   `TakeRefused`, `Notice`, `Ended`, `Status`, `Reconnecting`, `Reconnected`, `Disconnected`,
//!   `RemoteAttached`, `RemoteAttachFailed`).
//! - [`Sessions::screen`] returns a plain `&Screen` borrow into that window-owned `front_screen`
//!   with zero locking, valid until the next [`Sessions::pump`].
//! - Input and control calls (`key`, `paste`, `mouse`, `scroll`, `resize`, `kill`, `repaint`,
//!   `set_window_suspended`) dispatch onto each hub's background IO worker so socket round-trips
//!   never stall the window's event loop.
//! - Remote terminals connect through a uniform per-`(host, ns)` [`SessionHub`] pool dialing
//!   `rmuxai`'s generic byte-stream socket (`<bus_dir>/stream.sock`, [`Target::BusStream`]), driven
//!   by `BusLinkWatcher` (`watch_links` + passive `SocketWatcher`, zero timers) with 1-RTT
//!   pipelined [`SessionHub::attach_batch`] on connect and reconnect.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use term_cells::{Modes, Screen};
use termd_client::{
    code, subscribe_raw, EndedInfo, Flow, Key, KeyAction, Mouse, MouseAction, MouseButton,
    OptionAsAlt, OwnerInfo, ReleaseReply, Role, StateEvent, Subscribe, SyncReply, TakeOptions,
    TakeReply, Target, View, WriterInfo,
};
use wall_core::conn::{
    is_remote_terminal_id, parse_remote_terminal_id, LostReason, PanelConnState, PanelExitInfo,
    ReconnectReason,
};
use wall_core::keymap::{self, TerminalKey, TerminalKeyAction};
use wall_core::mouse::MouseAction as WallMouseAction;
use wall_core::pointer::{ProgramMouseButton, TerminalMouseEvent};

use crate::bus_links::{probe_bus_stream, BusLinkEvent, BusLinkWatcher, RemoteAttachError};
use crate::fs_watch::{SocketWatcher, WatchEvent, WatchWake};
use crate::hub::{DaemonEvent, HubOptions, SessionHub, SessionSeed, SpawnOptions};
use crate::session::{CachedLease, ExitInfo, ScrollbackState, StateCursor, TerminalSession};

/// The namespace the native wall keeps its terminals in (`rs-wall`, separate from the browser
/// wall's `wall` namespace so two owners do not fight over terminal sizes).
pub const NAMESPACE: &str = "rs-wall";

/// What happened to a terminal or daemon since the last [`Sessions::pump`], for `wall-core`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum News {
    /// Its screen was refilled by its emulator thread since the last [`Sessions::pump`].
    /// `rewritten_cols` holds per-row `(lo, hi)` in-place rewritten spans aligned to the
    /// published screen's row indices and trimmed of trailing `(0, 0)` rows. `vt_errors` counts
    /// malformed UTF-8 and malformed/aborted VT escape sequences parsed across the fills
    /// accumulated into this event.
    Filled {
        id: String,
        resized: bool,
        scrolled_top: u32,
        within_margins: bool,
        rewritten_cols: Vec<(u16, u16)>,
        vt_errors: u64,
    },
    /// Atomic authoritative terminal state snapshot from `g3d-termd` 1.10 `EVENT state`
    /// (size, title, pwd, modes, role, owner, last_writer, suspended).
    State { id: String, state: Box<StateEvent> },
    /// Per-panel connection state transitioned (`Live`, `Reconnecting`, `Lost`, or `Ended`).
    ConnState { id: String, state: PanelConnState },
    /// Structured refusal from an asynchronous `take` or `resize` (separate Reply -> Refusal
    /// channel; never mutates `TerminalView`).
    TakeRefused {
        id: String,
        code: String,
        message: String,
        owner: Option<OwnerInfo>,
    },
    /// Its program exited and the terminal closed: nothing more arrives.
    Ended { id: String },
    /// Updated daemon status snapshot pushed by the primary `g3d-termd` (`status_follow`).
    Status(serde_json::Value),
    /// The primary daemon connection dropped recoverably and is dialing the holder directly.
    Reconnecting { planned: bool, reason: String },
    /// The primary daemon connection recovered after a restart or transient drop.
    Reconnected {
        instance: String,
        features: Vec<String>,
    },
    /// The daemon connection ended (`code` preserves `brain_failed`, `exiting`, `unavailable`,
    /// `namespace_reset`, `holder_lost`).
    Disconnected {
        code: Option<String>,
        message: String,
    },
    /// A queued non-blocking remote terminal attach succeeded over bus `stream.sock`.
    RemoteAttached {
        id: String,
        cols: u16,
        rows: u16,
        conn_state: PanelConnState,
        role: Role,
        restored: bool,
    },
    /// A queued non-blocking remote terminal attach failed.
    RemoteAttachFailed {
        id: String,
        error: RemoteAttachError,
        restored: bool,
    },
    /// User-visible asynchronous notice for terminal `id`.
    Notice { id: String, message: String },
}

/// Immediate outcome of [`Sessions::attach_remote`] / [`Sessions::attach_remote_restored`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteAttachOutcome {
    /// Already tracked locally as a non-ended session.
    Attached {
        cols: u16,
        rows: u16,
        conn_state: PanelConnState,
        role: Role,
    },
    /// Bus `stream.sock` dial or pipelined `attach_batch` RPC is in flight; completion arrives
    /// via [`News::RemoteAttached`] or [`News::RemoteAttachFailed`].
    Pending,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SessionOrigin {
    Primary,
    Extra {
        idx: usize,
        raw_id: String,
    },
    Remote {
        host: String,
        ns: String,
        terminal: String,
        requested_role: Role,
    },
}

struct TrackedSession {
    session: TerminalSession,
    origin: SessionOrigin,
    reported_state_cursor: Option<StateCursor>,
    reported_conn_state: PanelConnState,
    logged_exit: bool,
    logged_error: Option<(String, String)>,
}

impl TrackedSession {
    fn new(session: TerminalSession, origin: SessionOrigin) -> Self {
        let reported_conn_state = session.conn_state().clone();
        Self {
            session,
            origin,
            reported_state_cursor: None,
            reported_conn_state,
            logged_exit: false,
            logged_error: None,
        }
    }
}

#[derive(Clone, Debug)]
struct PendingRemoteSub {
    wall_id: String,
    host: String,
    ns: String,
    terminal: String,
    role: Role,
    restored: bool,
    resubscribe: bool,
    last_created_at: Option<u64>,
    seed: SessionSeed,
    notified_unavailable: bool,
}

struct RemoteNsHub {
    /// Original host casing from the first panel queued for this hub (preserved when dialing
    /// `stream.sock` and reporting `PanelConnState.host`, while `RemotePool.hubs` keys by
    /// ASCII-lowercased host, M2).
    host: String,
    hub: Option<SessionHub>,
    gen: u64,
    dialing: bool,
    subscribing: bool,
    /// Whether this connection has already had the current `window_suspended` flag applied via
    /// `Op::Suspend { all: true }` (either prepended to the first `attach_batch` or sent directly).
    conn_suspended_synced: bool,
    /// Monotonic `RemotePool::link_seq` captured when the current dial started (B4: detects
    /// `HostLink(up)` / `Bus(up)` arriving while a dial is in flight).
    dial_link_seq: u64,
    /// Monotonic `RemotePool::link_seq` captured when the currently connected hub finished dialing
    /// (S7: detects a fresh link-up already processed before `DaemonEvent::Gone`).
    connected_link_seq: u64,
    /// Bounded 1-shot retry budget for transient `BatchTransportFailed` (`restart` / writer race)
    /// while the bus & peer link remain up (B5). Starts at 1 and is restored only when a batch
    /// attaches at least one session or a fresh link/bus-up or manual retry arrives (H2).
    transient_retry_budget: u8,
    pending: BTreeMap<String, PendingRemoteSub>,
    in_flight: BTreeMap<String, PendingRemoteSub>,
}

impl Default for RemoteNsHub {
    fn default() -> Self {
        Self {
            host: String::new(),
            hub: None,
            gen: 0,
            dialing: false,
            subscribing: false,
            conn_suspended_synced: false,
            dial_link_seq: 0,
            connected_link_seq: 0,
            transient_retry_budget: 1,
            pending: BTreeMap::new(),
            in_flight: BTreeMap::new(),
        }
    }
}

impl RemoteNsHub {
    fn display_host<'a>(&'a self, fallback: &'a str) -> &'a str {
        if self.host.is_empty() {
            fallback
        } else {
            &self.host
        }
    }
}

enum RemoteNsOutcome {
    Dialed {
        host: String,
        ns: String,
        gen: u64,
        hub: SessionHub,
    },
    DialFailed {
        host: String,
        ns: String,
        gen: u64,
        error: RemoteAttachError,
    },
    BatchAttached {
        host: String,
        ns: String,
        gen: u64,
        batch_conn_suspended: bool,
        items: Vec<(
            PendingRemoteSub,
            Result<TerminalSession, termd_client::Error>,
        )>,
    },
    BatchTransportFailed {
        host: String,
        ns: String,
        gen: u64,
        error: RemoteAttachError,
    },
}

#[derive(Clone, Debug, Default)]
struct HostLinkStatus {
    up: bool,
    reason: Option<String>,
}

#[derive(Default)]
struct RemotePool {
    socket_path: Option<PathBuf>,
    watcher: Option<BusLinkWatcher>,
    bus_up: bool,
    ever_served: bool,
    stream_unavailable: Option<String>,
    /// Monotonic local event counter bumped on every `Bus { up: true }` and `HostLink` event
    /// (never resets when a restarted `agent bus run` resets wire `ver` back to 1).
    link_seq: u64,
    /// Keyed by ASCII-lowercased host name (R9: matches `rmuxai` case-folded canonical names).
    host_links: BTreeMap<String, HostLinkStatus>,
    /// Keyed by `(host.to_ascii_lowercase(), ns)` (M2: mixed-case saved ids share one hub).
    hubs: BTreeMap<(String, String), RemoteNsHub>,
    outcomes: Arc<Mutex<VecDeque<RemoteNsOutcome>>>,
}

impl RemotePool {
    fn hub_key(host: &str, ns: &str) -> (String, String) {
        (host.to_ascii_lowercase(), ns.to_owned())
    }

    fn hub(&self, host: &str, ns: &str) -> Option<&RemoteNsHub> {
        self.hubs.get(&Self::hub_key(host, ns))
    }

    fn hub_mut(&mut self, host: &str, ns: &str) -> Option<&mut RemoteNsHub> {
        self.hubs.get_mut(&Self::hub_key(host, ns))
    }

    fn hub_or_insert(&mut self, host: &str, ns: &str) -> &mut RemoteNsHub {
        let entry = self.hubs.entry(Self::hub_key(host, ns)).or_default();
        if entry.host.is_empty() {
            entry.host = host.to_owned();
        }
        entry
    }

    fn all_hub_targets(&self) -> Vec<(String, String)> {
        self.hubs
            .iter()
            .map(|((k_host, ns), hub)| (hub.display_host(k_host).to_owned(), ns.clone()))
            .collect()
    }

    fn host_hub_targets(&self, host: &str) -> Vec<(String, String)> {
        let low = host.to_ascii_lowercase();
        self.hubs
            .iter()
            .filter(|((k_host, _), _)| *k_host == low)
            .map(|((k_host, ns), hub)| (hub.display_host(k_host).to_owned(), ns.clone()))
            .collect()
    }

    fn host_link(&self, host: &str) -> Option<&HostLinkStatus> {
        self.host_links.get(&host.to_ascii_lowercase())
    }

    fn host_link_up_or_unknown(&self, host: &str) -> bool {
        self.host_link(host).is_none_or(|st| st.up)
    }
}

struct ExtraNamespace {
    name: String,
    target: Target,
    hub: Option<SessionHub>,
    reconnected_hub: Arc<Mutex<Option<SessionHub>>>,
    watching_reconnect: Arc<AtomicBool>,
    watch_wake: Arc<Mutex<Option<WatchWake>>>,
    epoch: Arc<AtomicU64>,
    detached_raw_ids: BTreeSet<String>,
    boot_saved_wall_ids: Option<BTreeSet<String>>,
}

fn extra_namespace_spec(role_name: &str, target: &Target) -> String {
    match target {
        Target::Namespace(ns) | Target::NamespaceIn { ns, .. } if ns != role_name => {
            format!("{role_name}={ns}")
        }
        _ => role_name.to_owned(),
    }
}

/// Maps an extra namespace name and its raw `g3d-termd` terminal id onto a collision-free canvas
/// terminal id (`gx-<name>` for `rmuxai` `agent-<name>` sessions in namespace `"agents"`, else
/// `<ns>/<id>`).
pub fn wall_id_for_extra(ns: &str, raw_id: &str) -> String {
    if ns == "agents" {
        if let Some(agent_name) = raw_id.strip_prefix("agent-").filter(|s| !s.is_empty()) {
            let clean = agent_name.len() <= 61
                && agent_name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
            if clean {
                return format!("gx-{agent_name}");
            }
        }
    }
    format!("{ns}/{raw_id}")
}

/// All live terminals attached across the primary `g3d-termd` namespace, optional local extra
/// namespaces (`agents`, …), and remote `(host, ns)` namespaces dialed over `rmuxai` `stream.sock`.
pub struct Sessions {
    target: Target,
    options: Box<HubOptions>,
    wake: Arc<dyn Fn() + Send + Sync>,
    /// Declared before `hub`/`extras`/`remote` so every `TerminalSession` drops and unsubscribes
    /// cleanly before its underlying hub tears down.
    live: BTreeMap<String, TrackedSession>,
    hub: SessionHub,
    extras: Vec<ExtraNamespace>,
    remote: RemotePool,
    window_suspended: bool,
    primary_detached_ids: BTreeSet<String>,
    external_appeared: BTreeSet<String>,
    detached_ended: Vec<String>,
    pending_news: Vec<News>,
    reconnected_hub: Arc<Mutex<Option<SessionHub>>>,
    watching_reconnect: Arc<AtomicBool>,
    watch_wake: Arc<Mutex<Option<WatchWake>>>,
    reconnect_socket_absent: Arc<AtomicBool>,
    reconnect_epoch: Arc<AtomicU64>,
    primary_gone: bool,
    dropped: Arc<AtomicBool>,
}

impl Drop for Sessions {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Release);
        if let Ok(mut guard) = self.watch_wake.lock() {
            if let Some(w) = guard.take() {
                w.trigger();
            }
        }
        for extra in &self.extras {
            if let Ok(mut guard) = extra.watch_wake.lock() {
                if let Some(w) = guard.take() {
                    w.trigger();
                }
            }
        }
        self.remote.watcher = None;
        self.live.clear();
        for ns_hub in self.remote.hubs.values() {
            if let Some(ref h) = ns_hub.hub {
                h.shutdown();
            }
        }
    }
}

impl Sessions {
    /// Connects to `namespace`, starting its `g3d-termd` daemon if none runs.
    pub fn open(namespace: &str, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        Self::open_with_extra(namespace, &[], wake)
    }

    /// Connects to primary `namespace` and passively attaches to each extra namespace.
    pub fn open_with_extra(
        namespace: &str,
        extra_namespaces: &[String],
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        let target = Target::namespace(namespace);
        let mut seen = BTreeSet::new();
        let mut extra_targets = Vec::new();
        for raw in extra_namespaces {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (role_name, target_ns) = match trimmed.split_once('=') {
                Some((role, ns)) if !role.trim().is_empty() && !ns.trim().is_empty() => {
                    (role.trim(), ns.trim())
                }
                _ => (trimmed, trimmed),
            };
            if target_ns == namespace || !seen.insert(format!("{role_name}={target_ns}")) {
                continue;
            }
            extra_targets.push((role_name.to_owned(), Target::namespace(target_ns)));
        }
        Self::open_targets_with(&target, &extra_targets, default_wall_hub_options(), wake)
            .map_err(|e| format!("termd namespace `{namespace}`: {e}"))
    }

    /// Connects to an explicit [`Target`], starting `g3d-termd` if needed.
    pub fn open_target(target: &Target, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        Self::open_with(target, default_wall_hub_options(), wake)
            .map_err(|e| format!("termd target: {e}"))
    }

    /// Connects to an explicit primary [`Target`] plus named extra [`Target`]s.
    pub fn open_targets(
        target: &Target,
        extra_targets: &[(String, Target)],
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        Self::open_targets_with(target, extra_targets, default_wall_hub_options(), wake)
            .map_err(|e| format!("termd target: {e}"))
    }

    /// Connects to `target` with custom [`HubOptions`].
    pub fn open_with(
        target: &Target,
        options: HubOptions,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, termd_client::Error> {
        Self::open_targets_with(target, &[], options, wake)
    }

    /// Connects to `target` with custom [`HubOptions`] and optional passive extra targets.
    pub fn open_targets_with(
        target: &Target,
        extra_targets: &[(String, Target)],
        options: HubOptions,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, termd_client::Error> {
        let hub = SessionHub::open_with(target, options.clone(), Arc::clone(&wake))?;
        let _ = hub.status_follow(Some(500));

        let mut extras = Vec::with_capacity(extra_targets.len());
        for (name, extra_target) in extra_targets {
            let connected =
                SessionHub::connect_with(extra_target, options.clone(), Arc::clone(&wake)).ok();
            if let Some(ref ehub) = connected {
                let _ = ehub.status_follow(Some(500));
            }
            extras.push(ExtraNamespace {
                name: name.clone(),
                target: extra_target.clone(),
                hub: connected,
                reconnected_hub: Arc::new(Mutex::new(None)),
                watching_reconnect: Arc::new(AtomicBool::new(false)),
                watch_wake: Arc::new(Mutex::new(None)),
                epoch: Arc::new(AtomicU64::new(0)),
                detached_raw_ids: BTreeSet::new(),
                boot_saved_wall_ids: None,
            });
        }

        let sessions = Self {
            target: target.clone(),
            options: Box::new(options),
            wake,
            live: BTreeMap::new(),
            hub,
            extras,
            remote: RemotePool::default(),
            window_suspended: false,
            primary_detached_ids: BTreeSet::new(),
            external_appeared: BTreeSet::new(),
            detached_ended: Vec::new(),
            pending_news: Vec::new(),
            reconnected_hub: Arc::new(Mutex::new(None)),
            watching_reconnect: Arc::new(AtomicBool::new(false)),
            watch_wake: Arc::new(Mutex::new(None)),
            reconnect_socket_absent: Arc::new(AtomicBool::new(false)),
            reconnect_epoch: Arc::new(AtomicU64::new(0)),
            primary_gone: false,
            dropped: Arc::new(AtomicBool::new(false)),
        };
        for idx in 0..sessions.extras.len() {
            if sessions.extras[idx].hub.is_none() {
                sessions.start_extra_reconnect_watcher(idx, false);
            }
        }
        Ok(sessions)
    }

    /// Underlying primary [`SessionHub`].
    pub fn hub(&self) -> &SessionHub {
        &self.hub
    }

    /// Controls whether every pushed primary `status_follow` tick wakes the window or only
    /// structural status changes.
    pub fn set_live_status_updates(&self, live: bool) {
        self.hub.set_status_wake_all(live);
    }

    /// Whether the passive reconnect watcher is active and the primary socket is absent/refusing.
    pub fn is_reconnect_socket_absent(&self) -> bool {
        self.watching_reconnect.load(Ordering::Acquire)
            && (self.reconnect_socket_absent.load(Ordering::Acquire)
                || self.target.resolve_socket().is_ok_and(|p| !p.exists()))
    }

    /// Whether an extra namespace named `name` (such as `"agents"`) is currently connected.
    pub fn is_extra_connected(&self, name: &str) -> bool {
        self.extras
            .iter()
            .any(|e| e.name == name && e.hub.is_some())
    }

    /// Canonical extra namespace specs (`"name"` or `"role=namespace"`), in attachment order.
    pub fn extra_namespaces(&self) -> Vec<String> {
        self.extras
            .iter()
            .map(|e| extra_namespace_spec(&e.name, &e.target))
            .collect()
    }

    /// Whether `watch_links` on local `stream.sock` currently reports the bus serving.
    pub fn is_bus_stream_serving(&self) -> bool {
        self.remote.bus_up
    }

    /// Last link liveness reported by `watch_links` for `host`, if known (case-insensitive, R9).
    pub fn bus_host_link_up(&self, host: &str) -> Option<bool> {
        self.remote.host_link(host).map(|st| st.up)
    }

    /// Passively attach an extra namespace (`name` or `role=namespace`) at runtime.
    pub fn attach_extra_namespace(
        &mut self,
        spec: &str,
        saved_wall_ids: Option<BTreeSet<String>>,
    ) -> bool {
        let trimmed = spec.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
            return false;
        }
        let (role_name, target_ns) = match trimmed.split_once('=') {
            Some((role, ns)) if !role.trim().is_empty() && !ns.trim().is_empty() => {
                (role.trim(), ns.trim())
            }
            _ => (trimmed, trimmed),
        };
        let target = match &self.target {
            Target::NamespaceIn { dir, .. } => Target::namespace_in(dir.clone(), target_ns),
            _ => Target::namespace(target_ns),
        };
        self.attach_extra_target(role_name.to_owned(), target, saved_wall_ids)
    }

    /// Like [`Self::attach_extra_namespace`], accepting an explicit [`Target`].
    pub fn attach_extra_target(
        &mut self,
        name: String,
        target: Target,
        saved_wall_ids: Option<BTreeSet<String>>,
    ) -> bool {
        let name = name.trim().to_owned();
        if name.is_empty() {
            return false;
        }
        if let (Ok(primary_sock), Ok(extra_sock)) =
            (self.target.resolve_socket(), target.resolve_socket())
        {
            if primary_sock == extra_sock {
                return false;
            }
        }
        if self.extras.iter().any(|e| e.name == name) {
            return false;
        }
        let idx = self.extras.len();
        self.extras.push(ExtraNamespace {
            name,
            target,
            hub: None,
            reconnected_hub: Arc::new(Mutex::new(None)),
            watching_reconnect: Arc::new(AtomicBool::new(false)),
            watch_wake: Arc::new(Mutex::new(None)),
            epoch: Arc::new(AtomicU64::new(0)),
            detached_raw_ids: BTreeSet::new(),
            boot_saved_wall_ids: saved_wall_ids,
        });
        self.start_extra_reconnect_watcher(idx, false);
        true
    }

    /// Detach an extra namespace (`name` or `role=namespace`) at runtime without killing any PTY.
    pub fn detach_extra_namespace(&mut self, spec: &str) -> Vec<String> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let role_name = match trimmed.split_once('=') {
            Some((role, _)) if !role.trim().is_empty() => role.trim(),
            _ => trimmed,
        };
        let Some(pos) = self.extras.iter().position(|e| e.name == role_name) else {
            return Vec::new();
        };

        self.extras[pos].epoch.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut guard) = self.extras[pos].watch_wake.lock() {
            if let Some(w) = guard.take() {
                w.trigger();
            }
        }
        if let Ok(mut guard) = self.extras[pos].reconnected_hub.lock() {
            if let Some(stale) = guard.take() {
                stale.shutdown();
            }
        }

        let removed_extra_ref = &self.extras;
        self.external_appeared.retain(|wid| {
            !matches!(
                resolve_extra_id_in(removed_extra_ref, wid),
                Some((idx, _)) if idx == pos
            )
        });

        let detached_ids: Vec<String> = self
            .live
            .iter()
            .filter_map(|(wid, t)| match &t.origin {
                SessionOrigin::Extra { idx, .. } if *idx == pos => Some(wid.clone()),
                _ => None,
            })
            .collect();
        for wid in &detached_ids {
            self.live.remove(wid);
        }

        let removed = self.extras.remove(pos);
        if let Some(hub) = removed.hub {
            hub.shutdown();
        }
        for tracked in self.live.values_mut() {
            if let SessionOrigin::Extra { idx, .. } = &mut tracked.origin {
                if *idx > pos {
                    *idx -= 1;
                }
            }
        }
        detached_ids
    }

    /// Underlying [`TerminalSession`] for `id`, if currently tracked.
    pub fn session(&self, id: &str) -> Option<&TerminalSession> {
        self.live.get(id).map(|t| &t.session)
    }

    /// Current [`PanelConnState`] for `id`, if currently tracked.
    pub fn conn_state(&self, id: &str) -> Option<&PanelConnState> {
        self.live.get(id).map(|t| t.session.conn_state())
    }

    /// Current subscription [`Role`] for `id`, if currently tracked.
    pub fn role(&self, id: &str) -> Option<Role> {
        self.live.get(id).map(|t| t.session.role())
    }

    /// Current terminal owner reported by `EVENT state`, if tracked and owned.
    pub fn owner(&self, id: &str) -> Option<&OwnerInfo> {
        self.live.get(id).and_then(|t| t.session.owner())
    }

    /// Most recent interactive writer reported by `EVENT state`, if tracked.
    pub fn last_writer(&self, id: &str) -> Option<&WriterInfo> {
        self.live.get(id).and_then(|t| t.session.last_writer())
    }

    /// Cached same-generation transient lease token for `id`, if held or retained for recall.
    pub fn cached_lease(&self, id: &str) -> Option<&CachedLease> {
        self.live.get(id).and_then(|t| t.session.cached_lease())
    }

    /// Whether `id` currently holds a transient lease (`Role::Own` with `transient: true`).
    pub fn is_transient_owner(&self, id: &str) -> bool {
        self.live
            .get(id)
            .is_some_and(|t| t.session.is_transient_owner())
    }

    /// Whether panel `id` itself is shown (`wall.show` vs `wall.hide`).
    pub fn is_panel_visible(&self, id: &str) -> Option<bool> {
        self.live.get(id).map(|t| t.session.is_panel_visible())
    }

    /// Whether the entire window is currently suspended (`Op::Suspend { all: true }`).
    pub fn is_window_suspended(&self) -> bool {
        self.window_suspended
    }

    /// Queues an asynchronous `take` on `id` (`News::State` / `News::TakeRefused` arrive on pump).
    pub fn take(&mut self, id: &str, opts: TakeOptions) {
        if let Some(tracked) = self.live.get(id) {
            tracked.session.send_take(opts);
        }
    }

    /// Synchronous `take` on `id`.
    pub fn take_sync(
        &mut self,
        id: &str,
        opts: &TakeOptions,
    ) -> Result<TakeReply, termd_client::Error> {
        let Some(tracked) = self.live.get_mut(id) else {
            return Err(termd_client::Error::Wire(termd_client::WireError::new(
                code::NOT_SUBSCRIBED,
                format!("terminal '{id}' is not tracked"),
            )));
        };
        tracked.session.take(opts)
    }

    /// Queues an asynchronous `release` on `id`.
    pub fn release(&mut self, id: &str, restore: Option<(u16, u16)>) {
        if let Some(tracked) = self.live.get(id) {
            tracked.session.send_release(restore);
        }
    }

    /// Synchronous `release` on `id`.
    pub fn release_sync(
        &mut self,
        id: &str,
        restore: Option<(u16, u16)>,
    ) -> Result<ReleaseReply, termd_client::Error> {
        let Some(tracked) = self.live.get_mut(id) else {
            return Err(termd_client::Error::Wire(termd_client::WireError::new(
                code::NOT_SUBSCRIBED,
                format!("terminal '{id}' is not tracked"),
            )));
        };
        tracked.session.release(restore)
    }

    /// Queues a coalesced advisory `viewport` update `(cols, rows)` on `id`.
    pub fn viewport(&mut self, id: &str, cols: u16, rows: u16) {
        if let Some(tracked) = self.live.get(id) {
            tracked.session.send_viewport(cols, rows);
        }
    }

    /// Synchronous advisory `viewport` update on `id`.
    pub fn viewport_sync(&self, id: &str, cols: u16, rows: u16) -> Result<(), termd_client::Error> {
        let Some(tracked) = self.live.get(id) else {
            return Err(termd_client::Error::Wire(termd_client::WireError::new(
                code::NOT_SUBSCRIBED,
                format!("terminal '{id}' is not tracked"),
            )));
        };
        tracked.session.viewport(cols, rows)
    }

    /// Synchronous `sync` barrier ordered behind all prior input on `id`.
    pub fn sync_input(&self, id: &str) -> Result<SyncReply, termd_client::Error> {
        let Some(tracked) = self.live.get(id) else {
            return Err(termd_client::Error::Wire(termd_client::WireError::new(
                code::NOT_SUBSCRIBED,
                format!("terminal '{id}' is not tracked"),
            )));
        };
        tracked.session.sync()
    }

    /// Marks individual panel `id` hidden (`wall.hide`).
    pub fn panel_hidden(&mut self, id: &str) {
        self.set_panel_visible(id, false);
    }

    /// Marks individual panel `id` shown (`wall.show`).
    pub fn panel_shown(&mut self, id: &str) {
        self.set_panel_visible(id, true);
    }

    /// Sets individual panel `id`'s visibility (`true` = `wall.show`, `false` = `wall.hide`),
    /// always maintaining the orthogonal per-handle `Op::Suspend` flag on `g3d-termd`.
    pub fn set_panel_visible(&mut self, id: &str, visible: bool) {
        if let Some(tracked) = self.live.get(id) {
            tracked.session.set_visible(visible);
        }
        // Keep any queued or in-flight remote subscribe seed aligned with panel visibility.
        for ns_hub in self.remote.hubs.values_mut() {
            if let Some(req) = ns_hub.pending.get_mut(id) {
                req.seed.panel_visible = visible;
            }
            if let Some(req) = ns_hub.in_flight.get_mut(id) {
                req.seed.panel_visible = visible;
            }
        }
    }

    /// Sets window-wide suspension (minimize / occlude vs restore).
    ///
    /// Connection-wide suspend (`conn_suspended`) is orthogonal to per-handle suspend
    /// (`handle_suspended`, `is_suspended = handle_suspended || conn_suspended` in `g3d-termd`),
    /// so this ALWAYS sends ONE `Op::Suspend { all: Some(true), suspended }` frame per connected
    /// hub — even if a hub currently has 0 handles or has individually hidden panels.
    pub fn set_window_suspended(&mut self, suspended: bool) {
        if self.window_suspended == suspended {
            return;
        }
        self.window_suspended = suspended;
        for tracked in self.live.values() {
            tracked.session.note_window_suspended(suspended);
        }
        for ns_hub in self.remote.hubs.values_mut() {
            for req in ns_hub.pending.values_mut() {
                req.seed.window_suspended = suspended;
            }
            for req in ns_hub.in_flight.values_mut() {
                req.seed.window_suspended = suspended;
            }
        }

        self.hub.send_suspend_all(suspended);
        for extra in &self.extras {
            if let Some(ref ehub) = extra.hub {
                ehub.send_suspend_all(suspended);
            }
        }
        for ns_hub in self.remote.hubs.values_mut() {
            if let Some(ref rhub) = ns_hub.hub {
                rhub.send_suspend_all(suspended);
                ns_hub.conn_suspended_synced = true;
            }
        }
    }

    /// Alias for [`Self::set_window_suspended`] (`visible == !suspended`).
    pub fn set_all_panels_visible(&mut self, visible: bool) {
        self.set_window_suspended(!visible);
    }

    /// Configures `rmuxai`'s generic byte-stream socket (`<bus_dir>/stream.sock`) and starts (or
    /// updates) the passive zero-timer `BusLinkWatcher`.
    pub fn set_remote_stream_socket(&mut self, socket_path: PathBuf) {
        let changed = self.remote.socket_path.as_ref() != Some(&socket_path);
        self.remote.socket_path = Some(socket_path.clone());
        if let Some(ref watcher) = self.remote.watcher {
            if changed {
                watcher.update_socket_path(socket_path);
            }
        } else {
            self.remote.watcher = Some(BusLinkWatcher::start(socket_path, Arc::clone(&self.wake)));
        }
    }

    /// Attaches a remote terminal (`<host>/<ns>/<terminal>`) over bus `stream.sock` with
    /// [`Role::Attach`] and [`Flow::Lossy`].
    pub fn attach_remote(
        &mut self,
        remote_id: &str,
    ) -> Result<RemoteAttachOutcome, RemoteAttachError> {
        self.attach_remote_inner(remote_id, Role::Attach, false, false)
    }

    /// Attaches a remote terminal over bus `stream.sock` with an explicit [`Role`] (`Attach` or
    /// `Watch`; `Role::Own` is rejected with `BadRequest`).
    pub fn attach_remote_with_role(
        &mut self,
        remote_id: &str,
        role: Role,
    ) -> Result<RemoteAttachOutcome, RemoteAttachError> {
        self.attach_remote_inner(remote_id, role, false, false)
    }

    /// Attaches a remote terminal in read-only [`Role::Watch`] mode over bus `stream.sock`.
    pub fn attach_remote_watch(
        &mut self,
        remote_id: &str,
    ) -> Result<RemoteAttachOutcome, RemoteAttachError> {
        self.attach_remote_inner(remote_id, Role::Watch, false, false)
    }

    /// Boot-restore remote attach over bus `stream.sock`.
    pub fn attach_remote_restored(
        &mut self,
        remote_id: &str,
    ) -> Result<RemoteAttachOutcome, RemoteAttachError> {
        self.attach_remote_inner(remote_id, Role::Attach, true, false)
    }

    /// Parks a mounted `Reconnecting` remote panel in the pending queue so the next `HostLink(up)`
    /// or `Bus(up)` edge dials it, without starting an immediate redundant dial or emitting a
    /// duplicate `News::RemoteAttachFailed`.
    pub fn park_remote_for_reconnect(&mut self, remote_id: &str) -> Result<(), RemoteAttachError> {
        let (host, ns, terminal) = validate_remote_attach_target(remote_id, Role::Attach)?;
        let (host, ns, terminal) = (host.to_owned(), ns.to_owned(), terminal.to_owned());
        if self.live.contains_key(remote_id) {
            return Ok(());
        }
        let Some(sock) = self.remote.socket_path.clone() else {
            return Err(RemoteAttachError::BusStreamUnavailable(
                "remote bus stream.sock is not configured".into(),
            ));
        };
        if self.remote.watcher.is_none() {
            self.remote.watcher = Some(BusLinkWatcher::start(sock, Arc::clone(&self.wake)));
        }
        let ns_hub = self.remote.hub_or_insert(&host, &ns);
        if ns_hub.in_flight.contains_key(remote_id) {
            return Ok(());
        }
        ns_hub
            .pending
            .entry(remote_id.to_owned())
            .or_insert_with(|| PendingRemoteSub {
                wall_id: remote_id.to_owned(),
                host,
                ns,
                terminal,
                role: Role::Attach,
                restored: true,
                resubscribe: false,
                last_created_at: None,
                seed: SessionSeed {
                    panel_visible: true,
                    window_suspended: self.window_suspended,
                    saved_lease: None,
                    was_durable_owner: false,
                    dismissible_on_close: true,
                },
                notified_unavailable: true,
            });
        Ok(())
    }

    /// Boot-restore remote attach with an explicit [`Role`].
    pub fn attach_remote_restored_with_role(
        &mut self,
        remote_id: &str,
        role: Role,
    ) -> Result<RemoteAttachOutcome, RemoteAttachError> {
        self.attach_remote_inner(remote_id, role, true, false)
    }

    /// Whether `id` is currently tracked as a live session OR queued in a remote namespace hub's
    /// `pending` / `in_flight` maps (M3b: prevents rollback from cancelling a pre-existing attach).
    pub fn has_remote_pending_or_live(&self, id: &str) -> bool {
        if self.live.contains_key(id) {
            return true;
        }
        let Some((host, ns, _)) = parse_remote_terminal_id(id) else {
            return false;
        };
        self.remote
            .hub(host, ns)
            .is_some_and(|h| h.pending.contains_key(id) || h.in_flight.contains_key(id))
    }

    /// Replaces any existing tracked remote session for `remote_id` in place.
    pub fn replace_remote(
        &mut self,
        remote_id: &str,
        restored: bool,
    ) -> Result<RemoteAttachOutcome, RemoteAttachError> {
        self.replace_remote_with_role(remote_id, Role::Attach, restored)
    }

    /// Replaces any existing tracked remote session for `remote_id` with an explicit [`Role`].
    pub fn replace_remote_with_role(
        &mut self,
        remote_id: &str,
        role: Role,
        restored: bool,
    ) -> Result<RemoteAttachOutcome, RemoteAttachError> {
        let (host, ns, _) = validate_remote_attach_target(remote_id, role)?;
        let (host, ns) = (host.to_owned(), ns.to_owned());
        if self.remote.socket_path.is_none() {
            return Err(RemoteAttachError::BusStreamUnavailable(
                "remote bus stream.sock is not configured".into(),
            ));
        }
        self.live.remove(remote_id);
        if let Some(ns_hub) = self.remote.hub_mut(&host, &ns) {
            ns_hub.pending.remove(remote_id);
            ns_hub.in_flight.remove(remote_id);
        }
        self.attach_remote_inner(remote_id, role, restored, false)
    }

    /// Clears any stale detach marker for extra-namespace terminal `id`.
    pub fn allow_extra_appear(&mut self, id: &str) {
        if let Some((idx, raw_id)) = self.resolve_extra_id(id) {
            self.extras[idx].detached_raw_ids.remove(&raw_id);
            if let Some(ref mut saved) = self.extras[idx].boot_saved_wall_ids {
                saved.insert(id.to_owned());
            }
        }
    }

    fn attach_remote_inner(
        &mut self,
        remote_id: &str,
        role: Role,
        restored: bool,
        force_dial: bool,
    ) -> Result<RemoteAttachOutcome, RemoteAttachError> {
        let (host, ns, terminal) = validate_remote_attach_target(remote_id, role)?;
        let (host, ns, terminal) = (host.to_owned(), ns.to_owned(), terminal.to_owned());
        if let Some(tracked) = self.live.get(remote_id) {
            if !tracked.session.conn_state().is_ended() {
                let s = tracked.session.screen();
                return Ok(RemoteAttachOutcome::Attached {
                    cols: s.cols,
                    rows: s.rows,
                    conn_state: tracked.session.conn_state().clone(),
                    role: tracked.session.role(),
                });
            }
            self.live.remove(remote_id);
        }
        let Some(sock) = self.remote.socket_path.clone() else {
            return Err(RemoteAttachError::BusStreamUnavailable(
                "remote bus stream.sock is not configured".into(),
            ));
        };
        if self.remote.watcher.is_none() {
            self.remote.watcher = Some(BusLinkWatcher::start(sock, Arc::clone(&self.wake)));
        }

        // If `stream.sock` already failed at boot before ever serving (A2 fail loud), report
        // immediately rather than pretending we are reconnecting.
        if !force_dial && !self.remote.ever_served {
            if let Some(detail) = self.remote.stream_unavailable.clone() {
                let err = RemoteAttachError::BusStreamUnavailable(detail);
                if !restored {
                    return Err(err);
                }
                let ns_hub = self.remote.hub_or_insert(&host, &ns);
                ns_hub.pending.insert(
                    remote_id.to_owned(),
                    PendingRemoteSub {
                        wall_id: remote_id.to_owned(),
                        host,
                        ns,
                        terminal,
                        role,
                        restored: true,
                        resubscribe: false,
                        last_created_at: None,
                        seed: SessionSeed {
                            panel_visible: true,
                            window_suspended: self.window_suspended,
                            saved_lease: None,
                            was_durable_owner: false,
                            dismissible_on_close: true,
                        },
                        notified_unavailable: true,
                    },
                );
                self.pending_news.push(News::RemoteAttachFailed {
                    id: remote_id.to_owned(),
                    error: err,
                    restored: true,
                });
                (self.wake)();
                return Ok(RemoteAttachOutcome::Pending);
            }
        }

        // If `watch_links` already told us the local bus is down after serving, queue restored
        // panels without launching a futile dial (a fresh `Bus(up)` edge will dial them).
        if !force_dial && self.remote.ever_served && !self.remote.bus_up {
            let err = RemoteAttachError::BusDown("local bus is down".into());
            if restored {
                let ns_hub = self.remote.hub_or_insert(&host, &ns);
                ns_hub.pending.insert(
                    remote_id.to_owned(),
                    PendingRemoteSub {
                        wall_id: remote_id.to_owned(),
                        host,
                        ns,
                        terminal,
                        role,
                        restored: true,
                        resubscribe: false,
                        last_created_at: None,
                        seed: SessionSeed {
                            panel_visible: true,
                            window_suspended: self.window_suspended,
                            saved_lease: None,
                            was_durable_owner: false,
                            dismissible_on_close: true,
                        },
                        notified_unavailable: true,
                    },
                );
            }
            self.pending_news.push(News::RemoteAttachFailed {
                id: remote_id.to_owned(),
                error: err,
                restored,
            });
            (self.wake)();
            return Ok(RemoteAttachOutcome::Pending);
        }

        // If `watch_links` already told us this host is offline, skip a futile dial.
        if !force_dial {
            if let Some(link) = self.remote.host_link(&host).filter(|st| !st.up) {
                let detail = link
                    .reason
                    .clone()
                    .unwrap_or_else(|| format!("host '{host}' is offline"));
                let err = RemoteAttachError::HostOffline(detail);
                if restored {
                    let ns_hub = self
                        .remote
                        .hubs
                        .entry((host.clone(), ns.clone()))
                        .or_default();
                    ns_hub.pending.insert(
                        remote_id.to_owned(),
                        PendingRemoteSub {
                            wall_id: remote_id.to_owned(),
                            host,
                            ns,
                            terminal,
                            role,
                            restored: true,
                            resubscribe: false,
                            last_created_at: None,
                            seed: SessionSeed {
                                panel_visible: true,
                                window_suspended: self.window_suspended,
                                saved_lease: None,
                                was_durable_owner: false,
                                dismissible_on_close: true,
                            },
                            notified_unavailable: true,
                        },
                    );
                }
                self.pending_news.push(News::RemoteAttachFailed {
                    id: remote_id.to_owned(),
                    error: err,
                    restored,
                });
                (self.wake)();
                return Ok(RemoteAttachOutcome::Pending);
            }
        }

        let ns_hub = self.remote.hub_or_insert(&host, &ns);
        if force_dial {
            ns_hub.transient_retry_budget = 1;
        }
        if let Some(existing) = ns_hub.in_flight.get_mut(remote_id) {
            existing.role = role;
            existing.restored = existing.restored && restored;
            return Ok(RemoteAttachOutcome::Pending);
        }
        match ns_hub.pending.get_mut(remote_id) {
            Some(existing) => {
                existing.role = role;
                existing.restored = existing.restored && restored;
                existing.notified_unavailable = false;
            }
            None => {
                ns_hub.pending.insert(
                    remote_id.to_owned(),
                    PendingRemoteSub {
                        wall_id: remote_id.to_owned(),
                        host: host.clone(),
                        ns: ns.clone(),
                        terminal,
                        role,
                        restored,
                        resubscribe: false,
                        last_created_at: None,
                        seed: SessionSeed {
                            panel_visible: true,
                            window_suspended: self.window_suspended,
                            saved_lease: None,
                            was_durable_owner: false,
                            dismissible_on_close: true,
                        },
                        notified_unavailable: false,
                    },
                );
            }
        }

        if ns_hub.hub.is_some() {
            self.flush_remote_pending(&host, &ns);
        } else {
            self.start_remote_dial(&host, &ns, force_dial);
        }
        Ok(RemoteAttachOutcome::Pending)
    }

    fn start_remote_dial(&mut self, host: &str, ns: &str, force: bool) {
        if self.dropped.load(Ordering::Acquire) {
            return;
        }
        let Some(sock) = self.remote.socket_path.clone() else {
            return;
        };
        if !force {
            if self.remote.ever_served && !self.remote.bus_up {
                return;
            }
            if self.remote.host_link(host).is_some_and(|st| !st.up) {
                return;
            }
            if self.remote.stream_unavailable.is_some() && !self.remote.ever_served {
                return;
            }
        }
        let dial_link_seq = self.remote.link_seq;
        let outcomes = Arc::clone(&self.remote.outcomes);
        let Some(ns_hub) = self.remote.hub_mut(host, ns) else {
            return;
        };
        if ns_hub.hub.is_some() || ns_hub.dialing || ns_hub.pending.is_empty() {
            return;
        }
        ns_hub.dialing = true;
        ns_hub.dial_link_seq = dial_link_seq;
        let gen = ns_hub.gen;
        let host_owned = ns_hub.display_host(host).to_owned();
        let opts = (*self.options).clone();
        let wake = Arc::clone(&self.wake);
        let ns_owned = ns.to_owned();
        let thread_name = format!("term-bus-dial:{host_owned}/{ns}");

        if let Err(err) = thread::Builder::new().name(thread_name).spawn(move || {
            let target = Target::bus_stream(sock, host_owned.clone(), ns_owned.clone());
            let outcome = match SessionHub::connect_with(&target, opts, Arc::clone(&wake)) {
                Ok(hub) => RemoteNsOutcome::Dialed {
                    host: host_owned,
                    ns: ns_owned,
                    gen,
                    hub,
                },
                Err(err) => RemoteNsOutcome::DialFailed {
                    host: host_owned,
                    ns: ns_owned,
                    gen,
                    error: RemoteAttachError::from_termd_error(err),
                },
            };
            if let Ok(mut guard) = outcomes.lock() {
                guard.push_back(outcome);
            }
            wake();
        }) {
            ns_hub.dialing = false;
            log::warn!("failed to spawn term-bus-dial thread for {host}/{ns}: {err}");
        }
    }

    fn flush_remote_pending(&mut self, host: &str, ns: &str) {
        if self.dropped.load(Ordering::Acquire) {
            return;
        }
        let outcomes = Arc::clone(&self.remote.outcomes);
        let Some(ns_hub) = self.remote.hub_mut(host, ns) else {
            return;
        };
        if ns_hub.subscribing || ns_hub.pending.is_empty() {
            return;
        }
        let Some(ref hub) = ns_hub.hub else {
            return;
        };

        let batch: Vec<PendingRemoteSub> =
            std::mem::take(&mut ns_hub.pending).into_values().collect();
        for req in &batch {
            ns_hub.in_flight.insert(req.wall_id.clone(), req.clone());
        }
        ns_hub.subscribing = true;
        let batch_conn_suspended = self.window_suspended;
        let prepend_conn_suspend = batch_conn_suspended && !ns_hub.conn_suspended_synced;
        if prepend_conn_suspend {
            ns_hub.conn_suspended_synced = true;
        }
        let gen = ns_hub.gen;
        let host_owned = ns_hub.display_host(host).to_owned();
        let worker_hub = hub.clone_handle();
        let wake = Arc::clone(&self.wake);
        let ns_owned = ns.to_owned();
        let thread_name = format!("term-bus-sub:{host_owned}/{ns}");

        if let Err(err) = thread::Builder::new().name(thread_name).spawn(move || {
            let sub_items: Vec<(String, Subscribe, SessionSeed)> = batch
                .iter()
                .map(|req| {
                    let mut sub = subscribe_raw(&req.terminal, req.role);
                    sub.history_rows = Some(0);
                    sub.flow = Some(Flow::Lossy);
                    sub.last_created_at = req.last_created_at;
                    (req.wall_id.clone(), sub, req.seed.clone())
                })
                .collect();
            let outcome =
                match worker_hub.attach_batch_with_conn_suspend(&sub_items, prepend_conn_suspend) {
                    Ok(results) => {
                        let items = batch.into_iter().zip(results).collect();
                        RemoteNsOutcome::BatchAttached {
                            host: host_owned,
                            ns: ns_owned,
                            gen,
                            batch_conn_suspended,
                            items,
                        }
                    }
                    Err(err) => RemoteNsOutcome::BatchTransportFailed {
                        host: host_owned,
                        ns: ns_owned,
                        gen,
                        error: RemoteAttachError::from_termd_error(err),
                    },
                };
            if let Ok(mut guard) = outcomes.lock() {
                guard.push_back(outcome);
            }
            wake();
        }) {
            ns_hub.subscribing = false;
            log::warn!("failed to spawn term-bus-sub thread for {host}/{ns}: {err}");
        }
    }

    fn teardown_remote_ns_hub(
        &mut self,
        host: &str,
        ns: &str,
        recon_state: Option<PanelConnState>,
        requeue_live: bool,
        news: &mut Vec<News>,
        any_screen_changed: &mut bool,
    ) {
        if let Some(ns_hub) = self.remote.hub_mut(host, ns) {
            ns_hub.gen = ns_hub.gen.wrapping_add(1);
            ns_hub.dialing = false;
            ns_hub.subscribing = false;
            if let Some(prev) = ns_hub.hub.take() {
                prev.shutdown();
            }
            for (wid, mut req) in std::mem::take(&mut ns_hub.in_flight) {
                req.notified_unavailable = false;
                ns_hub.pending.entry(wid).or_insert(req);
            }
        }

        let affected: Vec<String> = self
            .live
            .iter()
            .filter_map(|(wid, t)| match &t.origin {
                SessionOrigin::Remote { host: h, ns: n, .. }
                    if h.eq_ignore_ascii_case(host)
                        && n == ns
                        && !t.session.conn_state().is_ended() =>
                {
                    Some(wid.clone())
                }
                _ => None,
            })
            .collect();

        for wid in affected {
            let Some(tracked) = self.live.get_mut(&wid) else {
                continue;
            };
            let (terminal, requested_role) = match &tracked.origin {
                SessionOrigin::Remote {
                    terminal,
                    requested_role,
                    ..
                } => (terminal.clone(), *requested_role),
                _ => continue,
            };
            if requeue_live {
                let seed = SessionSeed {
                    panel_visible: tracked.session.is_panel_visible(),
                    window_suspended: self.window_suspended,
                    saved_lease: tracked.session.cached_lease().cloned(),
                    was_durable_owner: tracked.session.was_durable_owner(),
                    dismissible_on_close: true,
                };
                let last_created_at = tracked.session.created_at();
                let panel_host = match &tracked.origin {
                    SessionOrigin::Remote { host: h, .. } => h.clone(),
                    _ => host.to_owned(),
                };
                let ns_hub = self.remote.hub_or_insert(&panel_host, ns);
                ns_hub.pending.insert(
                    wid.clone(),
                    PendingRemoteSub {
                        wall_id: wid.clone(),
                        host: panel_host,
                        ns: ns.to_owned(),
                        terminal,
                        role: requested_role,
                        restored: true,
                        resubscribe: true,
                        last_created_at,
                        seed,
                        notified_unavailable: false,
                    },
                );
            }
            if let Some(ref next_state) = recon_state {
                if tracked.session.set_conn_state_and_clear(next_state.clone()) {
                    *any_screen_changed = true;
                }
                if tracked.reported_conn_state != *next_state {
                    tracked.reported_conn_state = next_state.clone();
                    news.push(News::ConnState {
                        id: wid,
                        state: next_state.clone(),
                    });
                }
            }
        }
    }

    fn enqueue_non_live_remote_panels_for_host(&mut self, host: &str) {
        let to_rearm: Vec<PendingRemoteSub> = self
            .live
            .iter()
            .filter_map(|(wid, t)| match &t.origin {
                SessionOrigin::Remote {
                    host: h,
                    ns,
                    terminal,
                    requested_role,
                } if h.eq_ignore_ascii_case(host)
                    && !t.session.conn_state().is_live()
                    && !t.session.conn_state().is_ended() =>
                {
                    Some(PendingRemoteSub {
                        wall_id: wid.clone(),
                        host: h.clone(),
                        ns: ns.clone(),
                        terminal: terminal.clone(),
                        role: *requested_role,
                        restored: true,
                        resubscribe: true,
                        last_created_at: t.session.created_at(),
                        seed: SessionSeed {
                            panel_visible: t.session.is_panel_visible(),
                            window_suspended: self.window_suspended,
                            saved_lease: t.session.cached_lease().cloned(),
                            was_durable_owner: t.session.was_durable_owner(),
                            dismissible_on_close: true,
                        },
                        notified_unavailable: false,
                    })
                }
                _ => None,
            })
            .collect();

        for sub in to_rearm {
            let ns_hub = self.remote.hub_or_insert(&sub.host, &sub.ns);
            ns_hub.pending.entry(sub.wall_id.clone()).or_insert(sub);
        }
    }

    fn apply_remote_dial_error(
        &mut self,
        host: &str,
        ns: &str,
        error: RemoteAttachError,
        news: &mut Vec<News>,
        any_screen_changed: &mut bool,
    ) {
        let recoverable_wait = match &error {
            RemoteAttachError::HostOffline(_) | RemoteAttachError::BusDown(_) => true,
            RemoteAttachError::BusStreamUnavailable(_) => self.remote.ever_served,
            // Timeout, NoHost, Refused, TooMany, BadRequest, Other, and exhausted
            // TransientTransport NEVER park in dead-end Reconnecting: they land in explicit
            // Lost(...) with manual Retry (or HostLink(up) for Timeout).
            RemoteAttachError::Timeout(_)
            | RemoteAttachError::NoHost(_)
            | RemoteAttachError::Refused(_)
            | RemoteAttachError::NoTerminal { .. }
            | RemoteAttachError::TooMany(_)
            | RemoteAttachError::BadRequest(_)
            | RemoteAttachError::TransientTransport(_)
            | RemoteAttachError::Other(_) => false,
        };
        let keep_boot_unavailable =
            matches!(error, RemoteAttachError::BusStreamUnavailable(_)) && !self.remote.ever_served;

        let Some(ns_hub) = self.remote.hub_mut(host, ns) else {
            return;
        };
        let drained: Vec<PendingRemoteSub> =
            std::mem::take(&mut ns_hub.pending).into_values().collect();
        let mut keep = BTreeMap::new();

        for mut req in drained {
            if req.resubscribe {
                let next_state = match &error {
                    RemoteAttachError::HostOffline(_) => PanelConnState::Reconnecting {
                        reason: ReconnectReason::HostOffline,
                        host: Some(host.to_owned()),
                    },
                    RemoteAttachError::BusDown(_) => PanelConnState::Reconnecting {
                        reason: ReconnectReason::BusDropped,
                        host: Some(host.to_owned()),
                    },
                    RemoteAttachError::BusStreamUnavailable(_) if self.remote.ever_served => {
                        PanelConnState::Reconnecting {
                            reason: ReconnectReason::BusDropped,
                            host: Some(host.to_owned()),
                        }
                    }
                    RemoteAttachError::BusStreamUnavailable(detail) => PanelConnState::Lost {
                        reason: LostReason::BusStreamUnavailable,
                        host: Some(host.to_owned()),
                        detail: detail.clone(),
                    },
                    RemoteAttachError::Timeout(detail) => PanelConnState::Lost {
                        reason: LostReason::Timeout,
                        host: Some(host.to_owned()),
                        detail: detail.clone(),
                    },
                    RemoteAttachError::NoHost(detail) => PanelConnState::Lost {
                        reason: LostReason::HostUnreachable,
                        host: Some(host.to_owned()),
                        detail: detail.clone(),
                    },
                    RemoteAttachError::Refused(detail) | RemoteAttachError::TooMany(detail) => {
                        PanelConnState::Lost {
                            reason: LostReason::Refused,
                            host: Some(host.to_owned()),
                            detail: detail.clone(),
                        }
                    }
                    other => PanelConnState::Lost {
                        reason: LostReason::BridgeFailed,
                        host: Some(host.to_owned()),
                        detail: other.to_string(),
                    },
                };
                if let Some(tracked) = self.live.get_mut(&req.wall_id) {
                    if tracked.session.set_conn_state_and_clear(next_state.clone()) {
                        *any_screen_changed = true;
                    }
                    if tracked.reported_conn_state != next_state {
                        tracked.reported_conn_state = next_state.clone();
                        news.push(News::ConnState {
                            id: req.wall_id.clone(),
                            state: next_state,
                        });
                    }
                }
                if recoverable_wait || keep_boot_unavailable {
                    req.notified_unavailable = true;
                    keep.insert(req.wall_id.clone(), req);
                }
            } else if (recoverable_wait || keep_boot_unavailable) && req.restored {
                if !req.notified_unavailable {
                    req.notified_unavailable = true;
                    news.push(News::RemoteAttachFailed {
                        id: req.wall_id.clone(),
                        error: error.clone(),
                        restored: true,
                    });
                }
                keep.insert(req.wall_id.clone(), req);
            } else {
                news.push(News::RemoteAttachFailed {
                    id: req.wall_id,
                    error: error.clone(),
                    restored: req.restored,
                });
            }
        }
        if let Some(ns_hub) = self.remote.hub_mut(host, ns) {
            ns_hub.pending = keep;
        }
    }

    /// Wakes every active reconnect watcher, aborts any blocked `dial_for_reconnect`, nudges
    /// `BusLinkWatcher`, and sends a non-blocking `probe` to `stream.sock` if configured.
    pub fn probe(&self) {
        self.probe_with_reason(None);
    }

    /// Same as [`Self::probe`], forwarding an optional reason (`"wake"`, `"network"`, `"manual"`,
    /// `"retry"`, `"alive"`). Never blocks the window thread.
    pub fn probe_with_reason(&self, reason: Option<&str>) {
        let _ = self.hub.redial();
        if let Ok(guard) = self.watch_wake.lock() {
            if let Some(w) = guard.as_ref() {
                w.trigger();
            }
        }
        for extra in &self.extras {
            if let Some(ref ehub) = extra.hub {
                let _ = ehub.redial();
            }
            if let Ok(guard) = extra.watch_wake.lock() {
                if let Some(w) = guard.as_ref() {
                    w.trigger();
                }
            }
        }
        for ns_hub in self.remote.hubs.values() {
            if let Some(ref rhub) = ns_hub.hub {
                let _ = rhub.redial();
            }
        }
        if let Some(ref watcher) = self.remote.watcher {
            watcher.nudge();
        }
        if let Some(sock) = self.remote.socket_path.clone() {
            let reason_owned = reason.unwrap_or("manual").to_owned();
            let _ = thread::Builder::new()
                .name("term-bus-probe".into())
                .spawn(move || {
                    let _ = probe_bus_stream(&sock, &reason_owned);
                });
        }
    }

    /// Triggers an immediate event-driven retry for terminal `id` (zero timers).
    pub fn retry_terminal(&mut self, id: &str) {
        if let Some(tracked) = self.live.get(id) {
            if tracked.session.is_pending_live() {
                tracked.session.send_repaint();
            }
        }
        let origin = self.live.get(id).map(|t| t.origin.clone());
        if let Some(SessionOrigin::Remote {
            host,
            ns,
            terminal,
            requested_role,
        }) = origin
        {
            if let Some(ref watcher) = self.remote.watcher {
                watcher.nudge();
            }
            if let Some(sock) = self.remote.socket_path.clone() {
                let _ = thread::Builder::new()
                    .name("term-bus-probe".into())
                    .spawn(move || {
                        let _ = probe_bus_stream(&sock, "manual");
                    });
            }
            let needs_resub = self
                .live
                .get(id)
                .is_some_and(|t| !t.session.is_live() && !t.session.conn_state().is_ended());
            if needs_resub {
                let (seed, last_created_at) = {
                    let tracked = self.live.get_mut(id).expect("checked above");
                    let seed = SessionSeed {
                        panel_visible: tracked.session.is_panel_visible(),
                        window_suspended: self.window_suspended,
                        saved_lease: tracked.session.cached_lease().cloned(),
                        was_durable_owner: tracked.session.was_durable_owner(),
                        dismissible_on_close: true,
                    };
                    let created_at = tracked.session.created_at();
                    let recon = PanelConnState::Reconnecting {
                        reason: ReconnectReason::BusDropped,
                        host: Some(host.clone()),
                    };
                    tracked.session.set_conn_state_and_clear(recon.clone());
                    if tracked.reported_conn_state != recon {
                        tracked.reported_conn_state = recon.clone();
                        self.pending_news.push(News::ConnState {
                            id: id.to_owned(),
                            state: recon,
                        });
                    }
                    (seed, created_at)
                };
                let ns_hub = self.remote.hub_or_insert(&host, &ns);
                ns_hub.transient_retry_budget = 1;
                ns_hub.pending.insert(
                    id.to_owned(),
                    PendingRemoteSub {
                        wall_id: id.to_owned(),
                        host: host.clone(),
                        ns: ns.clone(),
                        terminal,
                        role: requested_role,
                        restored: true,
                        resubscribe: true,
                        last_created_at,
                        seed,
                        notified_unavailable: false,
                    },
                );
                if ns_hub.hub.is_some() {
                    self.flush_remote_pending(&host, &ns);
                } else {
                    self.start_remote_dial(&host, &ns, true);
                }
                (self.wake)();
            }
            return;
        }
        if origin.is_none() && is_remote_terminal_id(id) {
            let role = parse_remote_terminal_id(id)
                .and_then(|(h, n, _)| self.remote.hub(h, n))
                .and_then(|hub| hub.pending.get(id))
                .map(|p| p.role)
                .unwrap_or(Role::Attach);
            match self.attach_remote_inner(id, role, true, true) {
                Ok(RemoteAttachOutcome::Pending) => {}
                Ok(RemoteAttachOutcome::Attached {
                    cols,
                    rows,
                    conn_state,
                    role,
                }) => {
                    self.pending_news.push(News::RemoteAttached {
                        id: id.to_owned(),
                        cols,
                        rows,
                        conn_state,
                        role,
                        restored: true,
                    });
                }
                Err(error) => {
                    self.pending_news.push(News::RemoteAttachFailed {
                        id: id.to_owned(),
                        error,
                        restored: true,
                    });
                }
            }
            (self.wake)();
            return;
        }
        if let Some((idx, _)) = match origin {
            Some(SessionOrigin::Extra { idx, raw_id }) => Some((idx, raw_id)),
            _ => self.resolve_extra_id(id),
        } {
            if let Some(ref ehub) = self.extras[idx].hub {
                let _ = ehub.redial();
            }
            if let Ok(guard) = self.extras[idx].watch_wake.lock() {
                if let Some(w) = guard.as_ref() {
                    w.trigger();
                }
            }
            return;
        }
        let _ = self.hub.redial();
        if let Ok(guard) = self.watch_wake.lock() {
            if let Some(w) = guard.as_ref() {
                w.trigger();
            }
        }
    }

    /// Drops the local session handle for `id` without sending `kill` to any daemon.
    pub fn dismiss(&mut self, id: &str) {
        if let Some((host, ns, _)) = parse_remote_terminal_id(id) {
            if let Some(ns_hub) = self.remote.hub_mut(host, ns) {
                ns_hub.pending.remove(id);
                ns_hub.in_flight.remove(id);
            }
        }
        let origin = self.live.get(id).map(|t| t.origin.clone());
        match origin {
            Some(SessionOrigin::Remote { .. }) => {
                self.external_appeared.remove(id);
                self.live.remove(id);
            }
            Some(SessionOrigin::Extra { idx, raw_id }) => {
                self.extras[idx].detached_raw_ids.insert(raw_id);
                self.external_appeared.remove(id);
                self.live.remove(id);
            }
            Some(SessionOrigin::Primary) => {
                self.primary_detached_ids.insert(id.to_owned());
                self.external_appeared.remove(id);
                self.live.remove(id);
            }
            None => {
                if let Some((idx, raw_id)) = self.resolve_extra_id(id) {
                    self.extras[idx].detached_raw_ids.insert(raw_id);
                } else if !is_remote_terminal_id(id) {
                    self.primary_detached_ids.insert(id.to_owned());
                }
                self.external_appeared.remove(id);
            }
        }
    }

    /// Initial display title for `id`: its `OSC 0`/`2` title if non-empty, else `<name>` for a
    /// local `agents` session, `<name>@<host>` / `<terminal>@<host>` for remote terminals, else
    /// `None`.
    pub fn default_title_for(&self, id: &str) -> Option<String> {
        if let Some(tracked) = self.live.get(id) {
            let osc = tracked.session.osc_title();
            if !osc.is_empty() {
                return Some(osc.to_owned());
            }
            match &tracked.origin {
                SessionOrigin::Extra { idx, raw_id } => {
                    if self.extras[*idx].name == "agents" {
                        if let Some(agent_name) =
                            raw_id.strip_prefix("agent-").filter(|s| !s.is_empty())
                        {
                            return Some(agent_name.to_owned());
                        }
                    }
                }
                SessionOrigin::Remote { .. } => {
                    if let Some(title) = default_title_for_remote_id(id) {
                        return Some(title);
                    }
                }
                SessionOrigin::Primary => {}
            }
        }
        if let Some(name) = id.strip_prefix("gx-").filter(|s| !s.is_empty()) {
            return Some(name.to_owned());
        }
        if let Some(name) = id.strip_prefix("agents/agent-").filter(|s| !s.is_empty()) {
            return Some(name.to_owned());
        }
        default_title_for_remote_id(id)
    }

    fn resolve_extra_id(&self, wall_id: &str) -> Option<(usize, String)> {
        resolve_extra_id_in(&self.extras, wall_id)
    }

    /// Swaps in a reconnected primary [`SessionHub`] and returns its sorted live terminal ids.
    pub fn take_reconnected(&mut self) -> Option<Vec<String>> {
        let next_hub = self
            .reconnected_hub
            .lock()
            .expect("reconnected_hub mutex poisoned")
            .take()?;
        self.hub = next_hub;
        self.primary_gone = false;
        self.hub.set_theme(self.options.theme.clone());
        if self.window_suspended {
            let _ = self.hub.suspend_all_sync(true);
        }
        let ids = self.list().unwrap_or_default();
        let missing_primary: Vec<String> = self
            .live
            .iter()
            .filter(|(id, t)| {
                matches!(t.origin, SessionOrigin::Primary) && !ids.iter().any(|live| live == *id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in missing_primary {
            self.live.remove(&id);
            self.detached_ended.push(id);
        }
        Some(ids)
    }

    /// Whether the primary daemon is gone and none has been handed over since.
    pub fn primary_gone(&self) -> bool {
        self.primary_gone
    }

    /// Starts a fresh `g3d-termd` on the primary target when the primary namespace is gone.
    pub fn revive(&mut self) -> Result<bool, String> {
        if !self.primary_gone {
            return Ok(false);
        }
        self.reconnect_epoch.fetch_add(1, Ordering::AcqRel);
        self.watching_reconnect.store(false, Ordering::Release);
        if let Ok(mut guard) = self.watch_wake.lock() {
            if let Some(w) = guard.take() {
                w.trigger();
            }
        }
        let found = self
            .reconnected_hub
            .lock()
            .expect("reconnected_hub mutex poisoned")
            .is_some();
        if !found {
            let opened = SessionHub::open_with(
                &self.target,
                (*self.options).clone(),
                Arc::clone(&self.wake),
            );
            match opened {
                Ok(hub) => {
                    let _ = hub.status_follow(Some(500));
                    *self
                        .reconnected_hub
                        .lock()
                        .expect("reconnected_hub mutex poisoned") = Some(hub);
                }
                Err(e) => {
                    self.start_passive_reconnect_watcher(false);
                    return Err(format!("could not start a fresh termd: {e}"));
                }
            }
        }
        self.reconnect_socket_absent.store(false, Ordering::Release);
        Ok(true)
    }

    /// Drains externally appeared terminal ids in primary or extra namespaces.
    pub fn take_external_appeared(&mut self) -> Vec<String> {
        let ids: Vec<String> = self
            .external_appeared
            .iter()
            .filter(|id| {
                self.live
                    .get(*id)
                    .is_none_or(|t| t.session.conn_state().is_ended())
            })
            .cloned()
            .collect();
        self.external_appeared.clear();
        ids
    }

    fn start_passive_reconnect_watcher(&self, watch_log: bool) {
        self.reconnect_socket_absent.store(false, Ordering::Release);
        Self::spawn_reconnect_thread(
            "term-reconnect",
            self.target.clone(),
            (*self.options).clone(),
            Arc::clone(&self.wake),
            Arc::clone(&self.reconnected_hub),
            Arc::clone(&self.watching_reconnect),
            Arc::clone(&self.watch_wake),
            Some(Arc::clone(&self.reconnect_socket_absent)),
            Arc::clone(&self.reconnect_epoch),
            Arc::clone(&self.dropped),
            watch_log,
        );
    }

    fn start_extra_reconnect_watcher(&self, idx: usize, watch_log: bool) {
        let extra = &self.extras[idx];
        Self::spawn_reconnect_thread(
            &format!("term-extra-{}", extra.name),
            extra.target.clone(),
            (*self.options).clone(),
            Arc::clone(&self.wake),
            Arc::clone(&extra.reconnected_hub),
            Arc::clone(&extra.watching_reconnect),
            Arc::clone(&extra.watch_wake),
            None,
            Arc::clone(&extra.epoch),
            Arc::clone(&self.dropped),
            watch_log,
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal event-driven socket-directory reconnect watcher helper"
    )]
    fn spawn_reconnect_thread(
        thread_name: &str,
        target: Target,
        opts: HubOptions,
        wake: Arc<dyn Fn() + Send + Sync>,
        slot: Arc<Mutex<Option<SessionHub>>>,
        watching: Arc<AtomicBool>,
        wake_slot: Arc<Mutex<Option<WatchWake>>>,
        socket_absent: Option<Arc<AtomicBool>>,
        epoch: Arc<AtomicU64>,
        dropped: Arc<AtomicBool>,
        watch_log: bool,
    ) {
        if dropped.load(Ordering::Acquire) {
            return;
        }
        if watching
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let Ok(socket_path) = target.resolve_socket() else {
            watching.store(false, Ordering::Release);
            return;
        };
        let log_path = watch_log.then(|| target.log_path());
        let mine = epoch.load(Ordering::Acquire);
        let thread_label = thread_name.to_owned();

        let watching_err = Arc::clone(&watching);
        let epoch_err = Arc::clone(&epoch);
        if let Err(err) = thread::Builder::new()
            .name(thread_label.clone())
            .spawn(move || {
                let mut watcher = match SocketWatcher::new(socket_path.clone(), log_path.clone()) {
                    Ok((watcher, watch_wake)) => {
                        if let Ok(mut guard) = wake_slot.lock() {
                            if dropped.load(Ordering::Acquire)
                                || epoch.load(Ordering::Acquire) != mine
                            {
                                return;
                            }
                            *guard = Some(watch_wake);
                        }
                        watcher
                    }
                    Err(err) => {
                        log::warn!("{thread_label}: could not open fs watcher: {err}");
                        if epoch.load(Ordering::Acquire) == mine {
                            watching.store(false, Ordering::Release);
                        }
                        return;
                    }
                };

                let mut log_offset = log_path.as_deref().map(file_len).unwrap_or(0);

                loop {
                    if dropped.load(Ordering::Acquire) {
                        break;
                    }
                    if epoch.load(Ordering::Acquire) != mine {
                        return;
                    }
                    watcher.arm();
                    if let Some(lp) = log_path.as_deref() {
                        log_offset = file_len(lp);
                    }
                    let sock_sig = path_signature(&socket_path);

                    // Bridge a narrow scheduler preemption between a returning daemon's `bind(2)`
                    // (which creates the socket inode and emits the sole directory watch event)
                    // and `listen(2)` (which emits no filesystem event): while `connect` returns
                    // `ConnectionRefused` on an existing socket, retry over a short bounded,
                    // interruptible backoff (~315 ms total) before falling back to infinite
                    // blocking `watcher.wait()`.
                    const BIND_TO_LISTEN_WAITS_MS: [u64; 6] = [5, 10, 20, 40, 80, 160];
                    let mut attempt = 0usize;
                    let mut interrupted_by: Option<WatchEvent> = None;
                    let connect_res = loop {
                        let res =
                            SessionHub::connect_with(&target, opts.clone(), Arc::clone(&wake));
                        match &res {
                            Err(termd_client::Error::Io(io_err))
                                if io_err.kind() == std::io::ErrorKind::ConnectionRefused
                                    && socket_path.exists()
                                    && attempt < BIND_TO_LISTEN_WAITS_MS.len() =>
                            {
                                let wait_dur = std::time::Duration::from_millis(
                                    BIND_TO_LISTEN_WAITS_MS[attempt],
                                );
                                attempt += 1;
                                if let Some(ev) = watcher.wait_timeout(wait_dur) {
                                    match ev {
                                        WatchEvent::Closed | WatchEvent::Woken => {
                                            interrupted_by = Some(ev);
                                            break res;
                                        }
                                        WatchEvent::Changed => {
                                            if path_signature(&socket_path) != sock_sig {
                                                interrupted_by = Some(ev);
                                                break res;
                                            }
                                            // Unrelated sibling directory churn on kqueue; do not
                                            // reset the bounded bind-to-listen budget.
                                        }
                                    }
                                }
                                if dropped.load(Ordering::Acquire)
                                    || epoch.load(Ordering::Acquire) != mine
                                {
                                    break res;
                                }
                                continue;
                            }
                            _ => break res,
                        }
                    };

                    if let Some(ev) = interrupted_by {
                        match ev {
                            WatchEvent::Closed => {
                                if epoch.load(Ordering::Acquire) == mine {
                                    if let Ok(mut guard) = wake_slot.lock() {
                                        *guard = None;
                                    }
                                    watching.store(false, Ordering::Release);
                                }
                                return;
                            }
                            WatchEvent::Woken | WatchEvent::Changed => continue,
                        }
                    }

                    match connect_res {
                        Ok(new_hub) => {
                            let _ = new_hub.status_follow(Some(500));
                            {
                                let mut held = slot.lock().expect("reconnected_hub mutex poisoned");
                                if epoch.load(Ordering::Acquire) != mine {
                                    return;
                                }
                                *held = Some(new_hub);
                            }
                            if let Some(flag) = &socket_absent {
                                flag.store(false, Ordering::Release);
                            }
                            if let Ok(mut guard) = wake_slot.lock() {
                                if epoch.load(Ordering::Acquire) == mine {
                                    *guard = None;
                                }
                            }
                            if epoch.load(Ordering::Acquire) == mine {
                                watching.store(false, Ordering::Release);
                            }
                            wake();
                            return;
                        }
                        Err(termd_client::Error::Io(ref err))
                            if matches!(
                                err.kind(),
                                std::io::ErrorKind::NotFound
                                    | std::io::ErrorKind::ConnectionRefused
                            ) =>
                        {
                            if let Some(flag) = &socket_absent {
                                if !flag.swap(true, Ordering::AcqRel) {
                                    wake();
                                }
                            }
                        }
                        Err(_) => {
                            if let Some(flag) = &socket_absent {
                                flag.store(false, Ordering::Release);
                            }
                        }
                    }

                    loop {
                        match watcher.wait() {
                            WatchEvent::Closed => {
                                if epoch.load(Ordering::Acquire) == mine {
                                    if let Ok(mut guard) = wake_slot.lock() {
                                        *guard = None;
                                    }
                                    watching.store(false, Ordering::Release);
                                }
                                return;
                            }
                            WatchEvent::Woken => break,
                            WatchEvent::Changed => {
                                if path_signature(&socket_path) != sock_sig {
                                    break;
                                }
                                if let Some(lp) = log_path.as_deref() {
                                    let (saw_recovery, next_off) =
                                        log_grew_with_brain_recovery(lp, log_offset);
                                    log_offset = next_off;
                                    if saw_recovery {
                                        break;
                                    }
                                    watcher.arm();
                                    continue;
                                }
                                break;
                            }
                        }
                    }
                }
                if epoch.load(Ordering::Acquire) == mine {
                    if let Ok(mut guard) = wake_slot.lock() {
                        *guard = None;
                    }
                    watching.store(false, Ordering::Release);
                }
            })
        {
            log::warn!("{thread_name}: failed to spawn reconnect watcher thread: {err}");
            if epoch_err.load(Ordering::Acquire) == mine {
                watching_err.store(false, Ordering::Release);
            }
        }
    }

    fn primary_list(&self) -> Result<Vec<String>, String> {
        let mut ids: Vec<String> = self
            .hub
            .list()
            .map_err(|e| format!("termd list: {e}"))?
            .into_iter()
            .map(|t| t.id)
            .collect();
        ids.sort();
        Ok(ids)
    }

    /// The ids of live terminals held by primary and connected extra namespaces, sorted.
    pub fn list(&self) -> Result<Vec<String>, String> {
        let mut ids: Vec<String> = self
            .primary_list()?
            .into_iter()
            .filter(|id| !self.primary_detached_ids.contains(id))
            .collect();
        for extra in &self.extras {
            let Some(ref ehub) = extra.hub else {
                continue;
            };
            if let Ok(terms) = ehub.list() {
                for t in terms {
                    if extra.detached_raw_ids.contains(&t.id) {
                        continue;
                    }
                    ids.push(wall_id_for_extra(&extra.name, &t.id));
                }
            }
        }
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    /// Boot-time terminal list: all primary terminals plus ONLY saved extra-namespace terminals.
    pub fn list_for_boot(&mut self, saved_ids: &BTreeSet<String>) -> Result<Vec<String>, String> {
        let mut ids: Vec<String> = self
            .primary_list()?
            .into_iter()
            .filter(|id| !self.primary_detached_ids.contains(id))
            .collect();
        for extra in &mut self.extras {
            let Some(ref ehub) = extra.hub else {
                extra.boot_saved_wall_ids = Some(saved_ids.clone());
                continue;
            };
            match ehub.list() {
                Ok(terms) => {
                    extra.boot_saved_wall_ids = None;
                    for t in terms {
                        let wall_id = wall_id_for_extra(&extra.name, &t.id);
                        if saved_ids.contains(&wall_id) && !extra.detached_raw_ids.contains(&t.id) {
                            ids.push(wall_id);
                        } else {
                            extra.detached_raw_ids.insert(t.id);
                        }
                    }
                }
                Err(_) => {
                    extra.boot_saved_wall_ids = Some(saved_ids.clone());
                }
            }
        }
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    /// The ids of the terminals this `Sessions` instance is currently tracking.
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.live.keys().map(String::as_str)
    }

    /// Adopts terminal `id` (primary as `Role::Own`, extra namespaces as `Role::Attach` + `Lossy`).
    pub fn adopt(&mut self, id: &str) -> Result<(u16, u16), String> {
        self.external_appeared.remove(id);
        self.primary_detached_ids.remove(id);
        if let Some((idx, raw_id)) = self.resolve_extra_id(id) {
            self.extras[idx].detached_raw_ids.remove(&raw_id);
            let ns_name = self.extras[idx].name.clone();
            let Some(ref ehub) = self.extras[idx].hub else {
                return Err(format!("extra termd namespace `{ns_name}` is not running"));
            };
            let seed = SessionSeed {
                panel_visible: true,
                window_suspended: self.window_suspended,
                saved_lease: None,
                was_durable_owner: false,
                dismissible_on_close: ns_name == "agents",
            };
            let session = ehub
                .attach_with_seed(
                    &Subscribe {
                        flow: Some(Flow::Lossy),
                        ..subscribe_raw(&raw_id, Role::Attach)
                    },
                    seed,
                )
                .map_err(|e| format!("termd ({ns_name}) subscribe {raw_id}: {e}"))?;
            let dims = (session.screen().cols, session.screen().rows);
            let mut next = TrackedSession::new(session, SessionOrigin::Extra { idx, raw_id });
            if let Some(prev) = self.live.get(id) {
                next.reported_conn_state = prev.reported_conn_state.clone();
            }
            self.live.insert(id.to_owned(), next);
            return Ok(dims);
        }

        let seed = SessionSeed {
            panel_visible: true,
            window_suspended: self.window_suspended,
            saved_lease: None,
            was_durable_owner: false,
            dismissible_on_close: false,
        };
        let session = self
            .hub
            .attach_with_seed(&subscribe_raw(id, Role::Own), seed)
            .map_err(|e| format!("termd subscribe {id}: {e}"))?;
        let dims = (session.screen().cols, session.screen().rows);
        let mut next = TrackedSession::new(session, SessionOrigin::Primary);
        if let Some(prev) = self.live.get(id) {
            next.reported_conn_state = prev.reported_conn_state.clone();
        }
        self.live.insert(id.to_owned(), next);
        Ok(dims)
    }

    /// Re-attaches an extra-namespace terminal `id`.
    pub fn reattach(&mut self, id: &str) -> Result<(u16, u16), String> {
        if let Some(tracked) = self.live.get(id) {
            if !tracked.session.conn_state().is_ended() {
                let s = tracked.session.screen();
                return Ok((s.cols, s.rows));
            }
        }
        let (idx, raw_id) = self
            .resolve_extra_id(id)
            .ok_or_else(|| format!("'{id}' does not belong to an attached extra namespace"))?;
        let was_detached = self.extras[idx].detached_raw_ids.remove(&raw_id);
        match self.adopt(id) {
            Ok(dims) => Ok(dims),
            Err(e) => {
                if was_detached {
                    self.extras[idx].detached_raw_ids.insert(raw_id);
                }
                Err(e)
            }
        }
    }

    /// Starts a terminal in the primary namespace under the first free `tN` id.
    pub fn spawn(
        &mut self,
        argv: Option<Vec<String>>,
        cols: u16,
        rows: u16,
    ) -> Result<(String, u16, u16), String> {
        let taken = self.primary_list()?;
        let id = (1u64..)
            .map(|n| format!("t{n}"))
            .find(|cand| !taken.contains(cand) && !self.live.contains_key(cand))
            .expect("some tN is free");
        self.spawn_with(&SpawnOptions {
            argv,
            ..SpawnOptions::shell(id, cols, rows)
        })
    }

    /// Starts a terminal in the primary namespace with full [`SpawnOptions`] and adopts it.
    pub fn spawn_with(&mut self, opts: &SpawnOptions) -> Result<(String, u16, u16), String> {
        let session = self
            .hub
            .spawn(opts)
            .map_err(|e| format!("termd spawn {}: {e}", opts.id))?;
        let id = session.id().to_owned();
        let dims = (session.screen().cols, session.screen().rows);
        self.external_appeared.remove(&id);
        self.primary_detached_ids.remove(&id);
        self.live.insert(
            id.clone(),
            TrackedSession::new(session, SessionOrigin::Primary),
        );
        Ok((id, dims.0, dims.1))
    }

    /// Latest swapped-in [`Screen`] of terminal `id`.
    pub fn screen(&self, id: &str) -> Option<&Screen> {
        self.live.get(id).map(|t| t.session.screen())
    }

    /// Stream selection text of a cell range of terminal `id`.
    pub fn text(&self, id: &str, col0: u16, row0: u16, col1: u16, row1: u16) -> Option<String> {
        self.live
            .get(id)
            .map(|t| t.session.text(col0, row0, col1, row1))
    }

    /// Rectangular block-selection text of a cell range of terminal `id`.
    pub fn block_text(
        &self,
        id: &str,
        col0: u16,
        row0: u16,
        col1: u16,
        row1: u16,
    ) -> Option<String> {
        self.live
            .get(id)
            .map(|t| t.session.block_text(col0, row0, col1, row1))
    }

    /// Single trimmed visual row text of terminal `id`.
    pub fn row_text(&self, id: &str, row: u16) -> Option<String> {
        self.live.get(id).map(|t| t.session.row_text(row))
    }

    /// `OSC 8` hyperlink URI at `(col, row)` (`0`-based) on terminal `id`.
    pub fn link_at(&self, id: &str, col: u16, row: u16) -> Option<String> {
        self.live.get(id).and_then(|t| t.session.link_at(col, row))
    }

    /// Working directory last reported via `OSC 7` for terminal `id`.
    pub fn pwd(&self, id: &str) -> Option<&str> {
        self.live.get(id).and_then(|t| t.session.pwd())
    }

    /// Current terminal modes of `id`.
    pub fn modes(&self, id: &str) -> Option<Modes> {
        self.live.get(id).map(|t| t.session.modes())
    }

    /// Current scrollback view state (`offset`, `max`, `at_bottom`, `viewing`) of `id`.
    pub fn scrollback(&self, id: &str) -> Option<ScrollbackState> {
        self.live.get(id).map(|t| t.session.scrollback())
    }

    /// Cumulative bell count observed on terminal `id`.
    pub fn bell_count(&self, id: &str) -> u64 {
        self.live.get(id).map_or(0, |t| t.session.bell_count())
    }

    /// Unread bell count waiting to be drained on terminal `id`.
    pub fn unread_bells(&self, id: &str) -> u64 {
        self.live.get(id).map_or(0, |t| t.session.unread_bells())
    }

    /// Drains any unread bells rung on `id` since the previous call.
    pub fn take_bell(&mut self, id: &str) -> u64 {
        self.live.get_mut(id).map_or(0, |t| t.session.take_bell())
    }

    /// Drains unread bell counts across every live terminal.
    pub fn take_bells(&mut self) -> Vec<(String, u64)> {
        let mut out = Vec::new();
        for (id, tracked) in &mut self.live {
            let n = tracked.session.take_bell();
            if n > 0 {
                out.push((id.clone(), n));
            }
        }
        out
    }

    /// Exit status of `id`, if its process has exited.
    pub fn exit_status(&self, id: &str) -> Option<&ExitInfo> {
        self.live.get(id).and_then(|t| t.session.exit_status())
    }

    /// Swaps in any coalesced screens and authoritative `EVENT state` snapshots published by
    /// session worker threads, polls daemon/bus link events, and collects [`News`] for the wall.
    /// Never parses VT bytes or dials sockets on the window thread.
    pub fn pump(&mut self) -> (bool, Vec<News>) {
        let mut news = std::mem::take(&mut self.pending_news);
        for id in self.detached_ended.drain(..) {
            news.push(News::Ended { id });
        }
        let mut any_screen_changed = false;
        let mut daemon_gone: Option<(Option<String>, String)> = None;
        let mut latest_status: Option<serde_json::Value> = None;

        // 1. Primary hub daemon events.
        for ev in self.hub.poll_daemon_events() {
            match ev {
                DaemonEvent::Reconnecting {
                    planned, reason, ..
                } => {
                    log::info!("termd reconnecting (planned: {planned}): {reason}");
                    news.push(News::Reconnecting { planned, reason });
                }
                DaemonEvent::Reconnected {
                    restart, instance, ..
                } => {
                    log::info!("termd came back (restart: {restart}); its terminals repaint");
                    let welcome = self.hub.welcome();
                    news.push(News::Reconnected {
                        instance: instance.or(welcome.instance).unwrap_or_default(),
                        features: welcome.features,
                    });
                }
                DaemonEvent::Gone { code, message, .. } => {
                    daemon_gone = Some((code, message));
                }
                DaemonEvent::UpgradeFailed { message } => {
                    log::warn!("termd upgrade failed: {message}");
                }
                DaemonEvent::Status(doc) => {
                    if let Some(terms) = doc.get("terminals").and_then(|v| v.as_array()) {
                        let mut alive_primary = BTreeSet::new();
                        for item in terms {
                            let exited = item.get("exit").is_some_and(|e| !e.is_null());
                            if exited {
                                continue;
                            }
                            if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                                alive_primary.insert(id.to_owned());
                                if let Some(tracked) = self.live.get_mut(id) {
                                    if let Some(sb_rows) =
                                        item.get("scrollback_rows").and_then(|v| v.as_u64())
                                    {
                                        tracked.session.note_status_scrollback(sb_rows);
                                    }
                                } else if !self.primary_detached_ids.contains(id) {
                                    self.external_appeared.insert(id.to_owned());
                                }
                            }
                        }
                        self.primary_detached_ids
                            .retain(|id| alive_primary.contains(id));
                    }
                    latest_status = Some(doc);
                }
            }
        }
        if let Some(doc) = latest_status {
            news.push(News::Status(doc));
        }
        let daemon_gone = match daemon_gone {
            Some((code, message)) => {
                news.push(News::Disconnected {
                    code: code.clone(),
                    message: message.clone(),
                });
                Some((code, message))
            }
            None => None,
        };

        // 2. Extra local namespace hubs (`agents`, ...).
        let mut extra_gone: Vec<(usize, Option<String>, String)> = Vec::new();
        for idx in 0..self.extras.len() {
            let arrived_hub = self.extras[idx]
                .reconnected_hub
                .lock()
                .expect("reconnected_hub mutex poisoned")
                .take();
            if let Some(new_hub) = arrived_hub {
                log::info!("extra termd ({}) connected", self.extras[idx].name);
                if self.window_suspended {
                    let _ = new_hub.suspend_all_sync(true);
                }
                let alive_terms = new_hub.list().ok();
                self.extras[idx].hub = Some(new_hub);
                if let Some(terms) = alive_terms {
                    let boot_saved = self.extras[idx].boot_saved_wall_ids.take();
                    let alive_raw: BTreeSet<String> = terms.iter().map(|t| t.id.clone()).collect();
                    self.extras[idx]
                        .detached_raw_ids
                        .retain(|r| alive_raw.contains(r));
                    let ns_name = self.extras[idx].name.clone();
                    let preserved: Vec<(String, String)> = self
                        .live
                        .iter()
                        .filter_map(|(wid, t)| match &t.origin {
                            SessionOrigin::Extra { idx: i, raw_id } if *i == idx => {
                                Some((wid.clone(), raw_id.clone()))
                            }
                            _ => None,
                        })
                        .collect();
                    for (wid, raw) in preserved {
                        if alive_raw.contains(&raw) {
                            if let Err(err) = self.adopt(&wid) {
                                log::warn!("extra termd ({ns_name}) re-adopt {wid} failed: {err}");
                                if ns_name == "agents" {
                                    let ended = PanelConnState::Ended {
                                        exit: None,
                                        ended_at_ms: Some(epoch_now_ms()),
                                        ended_at_approx: true,
                                        dismissible: true,
                                    };
                                    if let Some(tracked) = self.live.get_mut(&wid) {
                                        if !tracked.session.conn_state().is_ended() {
                                            if tracked
                                                .session
                                                .set_conn_state_and_clear(ended.clone())
                                            {
                                                any_screen_changed = true;
                                            }
                                            tracked.reported_conn_state = ended.clone();
                                            news.push(News::ConnState {
                                                id: wid,
                                                state: ended,
                                            });
                                        }
                                    }
                                } else {
                                    self.live.remove(&wid);
                                    news.push(News::Ended { id: wid });
                                }
                            }
                        } else if ns_name == "agents" {
                            let ended = PanelConnState::Ended {
                                exit: None,
                                ended_at_ms: Some(epoch_now_ms()),
                                ended_at_approx: true,
                                dismissible: true,
                            };
                            if let Some(tracked) = self.live.get_mut(&wid) {
                                if !tracked.session.conn_state().is_ended() {
                                    if tracked.session.set_conn_state_and_clear(ended.clone()) {
                                        any_screen_changed = true;
                                    }
                                    tracked.reported_conn_state = ended.clone();
                                    news.push(News::ConnState {
                                        id: wid,
                                        state: ended,
                                    });
                                }
                            }
                        } else {
                            self.live.remove(&wid);
                            news.push(News::Ended { id: wid });
                        }
                    }
                    for t in terms {
                        if self.extras[idx].detached_raw_ids.contains(&t.id) {
                            continue;
                        }
                        let wall_id = wall_id_for_extra(&ns_name, &t.id);
                        if let Some(ref saved) = boot_saved {
                            if !saved.contains(&wall_id) && !self.live.contains_key(&wall_id) {
                                self.extras[idx].detached_raw_ids.insert(t.id);
                                continue;
                            }
                        }
                        if self
                            .live
                            .get(&wall_id)
                            .is_none_or(|tr| tr.session.conn_state().is_ended())
                        {
                            self.external_appeared.insert(wall_id);
                        }
                    }
                }
            }

            let events = match &self.extras[idx].hub {
                Some(ehub) => ehub.poll_daemon_events(),
                None => Vec::new(),
            };
            let ns_name = self.extras[idx].name.clone();
            let mut this_extra_gone: Option<(Option<String>, String)> = None;
            for ev in events {
                match ev {
                    DaemonEvent::Reconnecting {
                        planned, reason, ..
                    } => {
                        log::info!(
                            "extra termd ({ns_name}) reconnecting (planned: {planned}): {reason}"
                        );
                    }
                    DaemonEvent::Reconnected { restart, .. } => {
                        log::info!("extra termd ({ns_name}) came back (restart: {restart})");
                    }
                    DaemonEvent::Gone { code, message, .. } => {
                        log::info!("extra termd ({ns_name}) stopped: {message}");
                        this_extra_gone = Some((code, message));
                    }
                    DaemonEvent::UpgradeFailed { message } => {
                        log::warn!("extra termd ({ns_name}) upgrade failed: {message}");
                    }
                    DaemonEvent::Status(doc) => {
                        if let Some(terms) = doc.get("terminals").and_then(|v| v.as_array()) {
                            let boot_saved = self.extras[idx].boot_saved_wall_ids.take();
                            let mut alive_raw = BTreeSet::new();
                            for item in terms {
                                let exited = item.get("exit").is_some_and(|e| !e.is_null());
                                if exited {
                                    continue;
                                }
                                if let Some(raw_id) = item.get("id").and_then(|v| v.as_str()) {
                                    alive_raw.insert(raw_id.to_owned());
                                    let wall_id = wall_id_for_extra(&ns_name, raw_id);
                                    if let Some(tracked) = self.live.get_mut(&wall_id) {
                                        if tracked.session.conn_state().is_ended() {
                                            self.extras[idx].detached_raw_ids.remove(raw_id);
                                            self.external_appeared.insert(wall_id);
                                        } else if let Some(sb_rows) =
                                            item.get("scrollback_rows").and_then(|v| v.as_u64())
                                        {
                                            tracked.session.note_status_scrollback(sb_rows);
                                        }
                                    } else if let Some(ref saved) = boot_saved {
                                        if saved.contains(&wall_id)
                                            && !self.extras[idx].detached_raw_ids.contains(raw_id)
                                        {
                                            self.external_appeared.insert(wall_id);
                                        } else {
                                            self.extras[idx]
                                                .detached_raw_ids
                                                .insert(raw_id.to_owned());
                                        }
                                    } else if !self.extras[idx].detached_raw_ids.contains(raw_id) {
                                        self.external_appeared.insert(wall_id);
                                    }
                                }
                            }
                            self.extras[idx]
                                .detached_raw_ids
                                .retain(|r| alive_raw.contains(r));
                        }
                    }
                }
            }
            if let Some((code, message)) = this_extra_gone {
                self.extras[idx].hub = None;
                extra_gone.push((idx, code, message));
            }
        }

        // 3. Pump every tracked session (`front_screen`, atomic `News::State`, `ConnState`, notices,
        //    refusals).
        let mut closed_ids = Vec::new();
        for (id, tracked) in &mut self.live {
            let prev_gen = tracked.session.screen().generation;
            let pumped = tracked.session.pump();
            if pumped && tracked.session.screen().generation != prev_gen {
                any_screen_changed = true;
            }

            if tracked.session.conn_state() != &tracked.reported_conn_state {
                tracked.reported_conn_state = tracked.session.conn_state().clone();
                news.push(News::ConnState {
                    id: id.clone(),
                    state: tracked.reported_conn_state.clone(),
                });
            }

            if tracked.session.state_cursor() != tracked.reported_state_cursor.as_ref() {
                if let Some(ev) = tracked.session.state_event() {
                    tracked.reported_state_cursor = tracked.session.state_cursor().cloned();
                    news.push(News::State {
                        id: id.clone(),
                        state: Box::new(ev.clone()),
                    });
                }
            }

            if !pumped {
                continue;
            }

            if let Some(delta) = tracked.session.take_fill_delta() {
                news.push(News::Filled {
                    id: id.clone(),
                    resized: delta.resized,
                    scrolled_top: delta.scrolled_top,
                    within_margins: delta.within_margins,
                    rewritten_cols: delta.rewritten_cols,
                    vt_errors: delta.vt_errors,
                });
            }

            if !tracked.logged_exit {
                if let Some(exit) = tracked.session.exit_status() {
                    tracked.logged_exit = true;
                    log::info!(
                        "terminal {id} ended (code {:?}, signal {:?})",
                        exit.code,
                        exit.signal
                    );
                }
            }

            if let Some((code, message)) = tracked.session.last_error() {
                let needs_log = tracked
                    .logged_error
                    .as_ref()
                    .is_none_or(|(c, m)| c != code || m != message);
                if needs_log {
                    tracked.logged_error = Some((code.to_owned(), message.to_owned()));
                    log::warn!("terminal {id}: {code}: {message}");
                }
            }

            for message in tracked.session.take_notices() {
                news.push(News::Notice {
                    id: id.clone(),
                    message,
                });
            }

            for refusal in tracked.session.take_refusals() {
                news.push(News::TakeRefused {
                    id: id.clone(),
                    code: refusal.code,
                    message: refusal.message,
                    owner: refusal.owner,
                });
            }

            if tracked.session.is_closed() && !tracked.session.conn_state().is_dismissible_ended() {
                closed_ids.push(id.clone());
                news.push(News::Ended { id: id.clone() });
            }
        }
        for id in closed_ids {
            self.live.remove(&id);
        }

        // 4. Remote bus `watch_links` events (`stream.sock` liveness + peer host link state).
        let bus_events = self
            .remote
            .watcher
            .as_ref()
            .map(BusLinkWatcher::poll_events)
            .unwrap_or_default();
        for ev in bus_events {
            match ev {
                BusLinkEvent::StreamUnavailable { detail } => {
                    self.remote.bus_up = false;
                    self.remote.stream_unavailable = Some(detail.clone());
                    let keys = self.remote.all_hub_targets();
                    if self.remote.ever_served {
                        for (host, ns) in keys {
                            let recon = PanelConnState::Reconnecting {
                                reason: ReconnectReason::BusDropped,
                                host: Some(host.clone()),
                            };
                            self.teardown_remote_ns_hub(
                                &host,
                                &ns,
                                Some(recon),
                                true,
                                &mut news,
                                &mut any_screen_changed,
                            );
                        }
                    } else {
                        // A2 fail loud: `stream.sock` absent/refusing before ever serving.
                        for (host, ns) in keys {
                            self.apply_remote_dial_error(
                                &host,
                                &ns,
                                RemoteAttachError::BusStreamUnavailable(detail.clone()),
                                &mut news,
                                &mut any_screen_changed,
                            );
                        }
                    }
                }
                BusLinkEvent::Bus { up: true, .. } => {
                    self.remote.bus_up = true;
                    self.remote.ever_served = true;
                    self.remote.stream_unavailable = None;
                    self.remote.link_seq = self.remote.link_seq.wrapping_add(1);
                    let hosts: BTreeSet<String> = self
                        .live
                        .values()
                        .filter_map(|t| match &t.origin {
                            SessionOrigin::Remote { host, .. }
                                if !t.session.conn_state().is_ended() =>
                            {
                                Some(host.clone())
                            }
                            _ => None,
                        })
                        .collect();
                    for host in hosts {
                        if self.remote.host_link_up_or_unknown(&host) {
                            self.enqueue_non_live_remote_panels_for_host(&host);
                        }
                    }
                    let keys = self.remote.all_hub_targets();
                    for (host, ns) in keys {
                        if let Some(ns_hub) = self.remote.hub_mut(&host, &ns) {
                            ns_hub.transient_retry_budget = 1;
                            for req in ns_hub.pending.values_mut() {
                                req.notified_unavailable = false;
                            }
                        }
                        if self.remote.host_link_up_or_unknown(&host) {
                            self.start_remote_dial(&host, &ns, false);
                        }
                    }
                }
                BusLinkEvent::Bus {
                    up: false,
                    was_serving,
                } => {
                    self.remote.bus_up = false;
                    // Clear stale peer link statuses from the old bus instance so a bus restart
                    // waits cleanly or re-arms on fresh `HostLink(up)` edges (B4).
                    self.remote.host_links.clear();
                    if was_serving || self.remote.ever_served {
                        self.remote.ever_served = true;
                        let keys = self.remote.all_hub_targets();
                        for (host, ns) in keys {
                            let recon = PanelConnState::Reconnecting {
                                reason: ReconnectReason::BusDropped,
                                host: Some(host.clone()),
                            };
                            self.teardown_remote_ns_hub(
                                &host,
                                &ns,
                                Some(recon),
                                true,
                                &mut news,
                                &mut any_screen_changed,
                            );
                        }
                    } else {
                        // `stream.sock` accepted `watch_links`, just waiting for local bus ready.
                        self.remote.ever_served = true;
                    }
                }
                BusLinkEvent::HostLink {
                    host,
                    up,
                    reason,
                    ver: _,
                } => {
                    self.remote.link_seq = self.remote.link_seq.wrapping_add(1);
                    self.remote.host_links.insert(
                        host.to_ascii_lowercase(),
                        HostLinkStatus {
                            up,
                            reason: reason.clone(),
                        },
                    );
                    if !up {
                        let keys = self.remote.host_hub_targets(&host);
                        let detail = reason
                            .clone()
                            .unwrap_or_else(|| format!("host '{host}' is offline"));
                        for (h, ns) in keys {
                            let recon = PanelConnState::Reconnecting {
                                reason: ReconnectReason::HostOffline,
                                host: Some(h.clone()),
                            };
                            self.teardown_remote_ns_hub(
                                &h,
                                &ns,
                                Some(recon),
                                true,
                                &mut news,
                                &mut any_screen_changed,
                            );
                            self.apply_remote_dial_error(
                                &h,
                                &ns,
                                RemoteAttachError::HostOffline(detail.clone()),
                                &mut news,
                                &mut any_screen_changed,
                            );
                        }
                    } else {
                        self.enqueue_non_live_remote_panels_for_host(&host);
                        let keys = self.remote.host_hub_targets(&host);
                        for (h, ns) in keys {
                            let has_hub = self.remote.hub_mut(&h, &ns).is_some_and(|ns_hub| {
                                ns_hub.transient_retry_budget = 1;
                                for req in ns_hub.pending.values_mut() {
                                    req.notified_unavailable = false;
                                }
                                ns_hub.hub.is_some()
                            });
                            if has_hub {
                                self.flush_remote_pending(&h, &ns);
                            } else {
                                self.start_remote_dial(&h, &ns, false);
                            }
                        }
                    }
                }
            }
        }

        // 5. Drain completed off-thread remote dials and pipelined `attach_batch` runs.
        let outcomes: Vec<RemoteNsOutcome> = self
            .remote
            .outcomes
            .lock()
            .expect("remote outcomes mutex poisoned")
            .drain(..)
            .collect();
        for outcome in outcomes {
            match outcome {
                RemoteNsOutcome::Dialed { host, ns, gen, hub } => {
                    let cur_link_seq = self.remote.link_seq;
                    let accepted = match self.remote.hub_mut(&host, &ns) {
                        Some(ns_hub) if ns_hub.gen == gen => {
                            ns_hub.dialing = false;
                            ns_hub.conn_suspended_synced = false;
                            ns_hub.connected_link_seq = cur_link_seq;
                            hub.set_theme(self.options.theme.clone());
                            if self.window_suspended && ns_hub.pending.is_empty() {
                                hub.send_suspend_all(true);
                                ns_hub.conn_suspended_synced = true;
                            }
                            ns_hub.hub = Some(hub);
                            true
                        }
                        _ => {
                            hub.shutdown();
                            false
                        }
                    };
                    if accepted {
                        self.remote.ever_served = true;
                        self.remote.stream_unavailable = None;
                        self.flush_remote_pending(&host, &ns);
                    }
                }
                RemoteNsOutcome::DialFailed {
                    host,
                    ns,
                    gen,
                    error,
                } => {
                    let dial_seq = match self.remote.hub_mut(&host, &ns) {
                        Some(ns_hub) if ns_hub.gen == gen => {
                            ns_hub.dialing = false;
                            Some(ns_hub.dial_link_seq)
                        }
                        _ => None,
                    };
                    if let Some(dial_seq) = dial_seq {
                        let recoverable_race = matches!(
                            error,
                            RemoteAttachError::HostOffline(_)
                                | RemoteAttachError::BusDown(_)
                                | RemoteAttachError::BusStreamUnavailable(_)
                                | RemoteAttachError::TransientTransport(_)
                        );
                        // B4: if a fresher `HostLink(up)` or `Bus(up)` landed while this dial was
                        // in flight, immediately redial instead of parking in `Reconnecting`!
                        let fresher_link_up = recoverable_race
                            && self.remote.bus_up
                            && self.remote.host_link_up_or_unknown(&host)
                            && self.remote.link_seq > dial_seq;
                        if fresher_link_up {
                            self.start_remote_dial(&host, &ns, false);
                        } else {
                            if matches!(error, RemoteAttachError::BusStreamUnavailable(_))
                                && !self.remote.ever_served
                            {
                                self.remote.stream_unavailable = Some(error.to_string());
                            }
                            self.apply_remote_dial_error(
                                &host,
                                &ns,
                                error,
                                &mut news,
                                &mut any_screen_changed,
                            );
                        }
                    }
                }
                RemoteNsOutcome::BatchTransportFailed {
                    host,
                    ns,
                    gen,
                    error,
                } => {
                    let link_ok = self.remote.bus_up && self.remote.host_link_up_or_unknown(&host);
                    let cur_link_seq = self.remote.link_seq;
                    let decision = match self.remote.hub_mut(&host, &ns) {
                        Some(ns_hub) if ns_hub.gen == gen => {
                            let dial_seq = ns_hub.dial_link_seq;
                            let fresher_link = link_ok
                                && cur_link_seq > dial_seq
                                && matches!(
                                    error,
                                    RemoteAttachError::HostOffline(_)
                                        | RemoteAttachError::BusDown(_)
                                        | RemoteAttachError::BusStreamUnavailable(_)
                                        | RemoteAttachError::TransientTransport(_)
                                );
                            let can_retry_transient =
                                matches!(error, RemoteAttachError::TransientTransport(_))
                                    && link_ok
                                    && ns_hub.transient_retry_budget > 0;
                            if can_retry_transient && !fresher_link {
                                ns_hub.transient_retry_budget -= 1;
                            }
                            Some(can_retry_transient || fresher_link)
                        }
                        _ => None,
                    };
                    if let Some(will_retry) = decision {
                        // H3: tear down and transition/re-queue ALL live sibling panels on
                        // `(host, ns)` alongside the failed batch so none remain stuck `Live`
                        // on a dead hub with frozen ghost cells.
                        let (live_state, requeue_live) = if will_retry {
                            let reason = if matches!(error, RemoteAttachError::HostOffline(_)) {
                                ReconnectReason::HostOffline
                            } else {
                                ReconnectReason::BusDropped
                            };
                            (
                                PanelConnState::Reconnecting {
                                    reason,
                                    host: Some(host.clone()),
                                },
                                true,
                            )
                        } else {
                            match &error {
                                RemoteAttachError::HostOffline(_) => (
                                    PanelConnState::Reconnecting {
                                        reason: ReconnectReason::HostOffline,
                                        host: Some(host.clone()),
                                    },
                                    true,
                                ),
                                RemoteAttachError::BusDown(_) => (
                                    PanelConnState::Reconnecting {
                                        reason: ReconnectReason::BusDropped,
                                        host: Some(host.clone()),
                                    },
                                    true,
                                ),
                                RemoteAttachError::BusStreamUnavailable(_)
                                    if self.remote.ever_served =>
                                {
                                    (
                                        PanelConnState::Reconnecting {
                                            reason: ReconnectReason::BusDropped,
                                            host: Some(host.clone()),
                                        },
                                        true,
                                    )
                                }
                                RemoteAttachError::BusStreamUnavailable(detail) => (
                                    PanelConnState::Lost {
                                        reason: LostReason::BusStreamUnavailable,
                                        host: Some(host.clone()),
                                        detail: detail.clone(),
                                    },
                                    true,
                                ),
                                RemoteAttachError::Timeout(detail) => (
                                    PanelConnState::Lost {
                                        reason: LostReason::Timeout,
                                        host: Some(host.clone()),
                                        detail: detail.clone(),
                                    },
                                    false,
                                ),
                                RemoteAttachError::NoHost(detail) => (
                                    PanelConnState::Lost {
                                        reason: LostReason::HostUnreachable,
                                        host: Some(host.clone()),
                                        detail: detail.clone(),
                                    },
                                    false,
                                ),
                                RemoteAttachError::Refused(detail)
                                | RemoteAttachError::TooMany(detail) => (
                                    PanelConnState::Lost {
                                        reason: LostReason::Refused,
                                        host: Some(host.clone()),
                                        detail: detail.clone(),
                                    },
                                    false,
                                ),
                                other => (
                                    PanelConnState::Lost {
                                        reason: LostReason::BridgeFailed,
                                        host: Some(host.clone()),
                                        detail: other.to_string(),
                                    },
                                    false,
                                ),
                            }
                        };
                        self.teardown_remote_ns_hub(
                            &host,
                            &ns,
                            Some(live_state),
                            requeue_live,
                            &mut news,
                            &mut any_screen_changed,
                        );
                        if will_retry {
                            self.start_remote_dial(&host, &ns, false);
                        } else {
                            self.apply_remote_dial_error(
                                &host,
                                &ns,
                                error,
                                &mut news,
                                &mut any_screen_changed,
                            );
                        }
                    }
                }
                RemoteNsOutcome::BatchAttached {
                    host,
                    ns,
                    gen,
                    batch_conn_suspended,
                    items,
                } => {
                    let valid = match self.remote.hub_mut(&host, &ns) {
                        Some(ns_hub) if ns_hub.gen == gen => {
                            ns_hub.subscribing = false;
                            true
                        }
                        _ => false,
                    };
                    if !valid {
                        continue;
                    }
                    let mut mounted_ids: Vec<String> = Vec::new();
                    for (req, result) in items {
                        let in_flight = self
                            .remote
                            .hub_mut(&host, &ns)
                            .and_then(|ns_hub| ns_hub.in_flight.remove(&req.wall_id));
                        let Some(in_flight) = in_flight else {
                            // Dismissed/cancelled while subscribe was in flight: drop cleanly.
                            continue;
                        };
                        let restored = in_flight.restored && req.restored;
                        let latest_panel_visible = in_flight.seed.panel_visible;
                        let panel_vis_changed = latest_panel_visible != req.seed.panel_visible;
                        if !req.resubscribe {
                            match result {
                                Ok(mut session) => {
                                    if panel_vis_changed {
                                        session.set_visible(latest_panel_visible);
                                    }
                                    if session.pump() {
                                        any_screen_changed = true;
                                    }
                                    let cols = session.screen().cols;
                                    let rows = session.screen().rows;
                                    let conn_state = session.conn_state().clone();
                                    let role = session.role();
                                    let initial_fill = session.take_fill_delta();
                                    let early_state = session.state_event().cloned();
                                    let early_cursor = early_state
                                        .as_ref()
                                        .and_then(|_| session.state_cursor().cloned());
                                    let mut tracked = TrackedSession::new(
                                        session,
                                        SessionOrigin::Remote {
                                            host: req.host,
                                            ns: req.ns,
                                            terminal: req.terminal,
                                            requested_role: req.role,
                                        },
                                    );
                                    tracked.reported_state_cursor = early_cursor;
                                    mounted_ids.push(req.wall_id.clone());
                                    self.live.insert(req.wall_id.clone(), tracked);
                                    news.push(News::RemoteAttached {
                                        id: req.wall_id.clone(),
                                        cols,
                                        rows,
                                        conn_state,
                                        role,
                                        restored,
                                    });
                                    if let Some(delta) = initial_fill {
                                        news.push(News::Filled {
                                            id: req.wall_id.clone(),
                                            resized: delta.resized,
                                            scrolled_top: delta.scrolled_top,
                                            within_margins: delta.within_margins,
                                            rewritten_cols: delta.rewritten_cols,
                                            vt_errors: delta.vt_errors,
                                        });
                                    }
                                    if let Some(state) = early_state {
                                        news.push(News::State {
                                            id: req.wall_id,
                                            state: Box::new(state),
                                        });
                                    }
                                }
                                Err(err) => {
                                    let attach_err = RemoteAttachError::from_termd_error(err);
                                    if restored
                                        && matches!(
                                            attach_err,
                                            RemoteAttachError::HostOffline(_)
                                                | RemoteAttachError::BusDown(_)
                                        )
                                    {
                                        let mut requeued = in_flight;
                                        requeued.notified_unavailable = true;
                                        if let Some(ns_hub) = self.remote.hub_mut(&host, &ns) {
                                            ns_hub
                                                .pending
                                                .entry(req.wall_id.clone())
                                                .or_insert(requeued);
                                        }
                                    }
                                    news.push(News::RemoteAttachFailed {
                                        id: req.wall_id,
                                        error: attach_err,
                                        restored,
                                    });
                                }
                            }
                        } else {
                            if !self.live.contains_key(&req.wall_id) {
                                continue;
                            }
                            match result {
                                Ok(mut new_session) => {
                                    if panel_vis_changed {
                                        new_session.set_visible(latest_panel_visible);
                                    }
                                    if new_session.pump() {
                                        any_screen_changed = true;
                                    }
                                    let prev_conn_state = self
                                        .live
                                        .remove(&req.wall_id)
                                        .map(|t| t.reported_conn_state);
                                    let initial_fill = new_session.take_fill_delta();
                                    let early_state = new_session.state_event().cloned();
                                    let early_cursor = early_state
                                        .as_ref()
                                        .and_then(|_| new_session.state_cursor().cloned());
                                    let mut next = TrackedSession::new(
                                        new_session,
                                        SessionOrigin::Remote {
                                            host: req.host,
                                            ns: req.ns,
                                            terminal: req.terminal,
                                            requested_role: req.role,
                                        },
                                    );
                                    next.reported_state_cursor = early_cursor;
                                    if prev_conn_state.as_ref() != Some(next.session.conn_state()) {
                                        let next_state = next.session.conn_state().clone();
                                        next.reported_conn_state = next_state.clone();
                                        news.push(News::ConnState {
                                            id: req.wall_id.clone(),
                                            state: next_state,
                                        });
                                    } else if let Some(prev) = prev_conn_state {
                                        next.reported_conn_state = prev;
                                    }
                                    if let Some(delta) = initial_fill {
                                        news.push(News::Filled {
                                            id: req.wall_id.clone(),
                                            resized: delta.resized,
                                            scrolled_top: delta.scrolled_top,
                                            within_margins: delta.within_margins,
                                            rewritten_cols: delta.rewritten_cols,
                                            vt_errors: delta.vt_errors,
                                        });
                                    }
                                    if let Some(state) = early_state {
                                        news.push(News::State {
                                            id: req.wall_id.clone(),
                                            state: Box::new(state),
                                        });
                                    }
                                    mounted_ids.push(req.wall_id.clone());
                                    self.live.insert(req.wall_id, next);
                                }
                                Err(err) if err.is_code(code::NO_TERMINAL) => {
                                    let ended = ended_state_from_info(err.ended());
                                    if let Some(tracked) = self.live.get_mut(&req.wall_id) {
                                        if tracked.session.set_conn_state_and_clear(ended.clone()) {
                                            any_screen_changed = true;
                                        }
                                        if tracked.reported_conn_state != ended {
                                            tracked.reported_conn_state = ended.clone();
                                            news.push(News::ConnState {
                                                id: req.wall_id,
                                                state: ended,
                                            });
                                        }
                                    }
                                }
                                Err(err) => {
                                    let requeue = matches!(
                                        err.code(),
                                        Some(code::HOST_OFFLINE | code::NOT_READY | code::BUS_DOWN)
                                    );
                                    let next_state = match err.code() {
                                        Some(code::TIMEOUT) => PanelConnState::Lost {
                                            reason: LostReason::Timeout,
                                            host: Some(req.host),
                                            detail: err.to_string(),
                                        },
                                        Some(code::NO_HOST) => PanelConnState::Lost {
                                            reason: LostReason::HostUnreachable,
                                            host: Some(req.host),
                                            detail: err.to_string(),
                                        },
                                        Some(code::REFUSED | code::NOT_FOUND | code::TOO_MANY) => {
                                            PanelConnState::Lost {
                                                reason: LostReason::Refused,
                                                host: Some(req.host),
                                                detail: err.to_string(),
                                            }
                                        }
                                        Some(code::BRAIN_FAILED) => PanelConnState::Lost {
                                            reason: LostReason::BrainFailed,
                                            host: Some(req.host),
                                            detail: err.to_string(),
                                        },
                                        Some(code::NAMESPACE_RESET) => PanelConnState::Lost {
                                            reason: LostReason::NamespaceReset,
                                            host: Some(req.host),
                                            detail: err.to_string(),
                                        },
                                        Some(code::HOST_OFFLINE | code::NOT_READY) => {
                                            PanelConnState::Reconnecting {
                                                reason: ReconnectReason::HostOffline,
                                                host: Some(req.host),
                                            }
                                        }
                                        Some(code::BUS_DOWN) => PanelConnState::Reconnecting {
                                            reason: ReconnectReason::BusDropped,
                                            host: Some(req.host),
                                        },
                                        _ => PanelConnState::Lost {
                                            reason: LostReason::BridgeFailed,
                                            host: Some(req.host),
                                            detail: err.to_string(),
                                        },
                                    };
                                    if requeue {
                                        let mut requeued = in_flight;
                                        requeued.notified_unavailable = true;
                                        if let Some(ns_hub) = self.remote.hub_mut(&host, &ns) {
                                            ns_hub
                                                .pending
                                                .entry(req.wall_id.clone())
                                                .or_insert(requeued);
                                        }
                                    }
                                    if let Some(tracked) = self.live.get_mut(&req.wall_id) {
                                        if tracked
                                            .session
                                            .set_conn_state_and_clear(next_state.clone())
                                        {
                                            any_screen_changed = true;
                                        }
                                        if tracked.reported_conn_state != next_state {
                                            tracked.reported_conn_state = next_state.clone();
                                            news.push(News::ConnState {
                                                id: req.wall_id,
                                                state: next_state,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if !mounted_ids.is_empty() {
                        if let Some(ns_hub) = self.remote.hub_mut(&host, &ns) {
                            ns_hub.transient_retry_budget = 1;
                        }
                    }
                    if self.window_suspended != batch_conn_suspended {
                        // H5: update each mounted session's visibility state BEFORE sending
                        // `Op::Suspend { all: true }` so any post-unsuspend `EVENT state` lands
                        // after `WorkerControl::Visibility` (and if `set_window_suspended`
                        // already unsuspended `g3d-termd` while this batch was in flight, the
                        // worker releases `awaiting_unsuspend_state` from its recorded state).
                        for id in &mounted_ids {
                            if let Some(tracked) = self.live.get(id) {
                                tracked.session.note_window_suspended(self.window_suspended);
                            }
                        }
                        if let Some(ns_hub) = self.remote.hub_mut(&host, &ns) {
                            if let Some(ref rhub) = ns_hub.hub {
                                rhub.send_suspend_all(self.window_suspended);
                                ns_hub.conn_suspended_synced = true;
                            }
                        }
                    }
                    self.flush_remote_pending(&host, &ns);
                }
            }
        }

        // 6. Poll connection-level `DaemonEvent::Gone` on every connected remote `(host, ns)` hub.
        // While an `attach_batch` is in flight (`ns_hub.subscribing == true`), defer `Gone` so
        // `RemoteNsOutcome::BatchTransportFailed` remains the single controller for B5 retry,
        // H3 live-sibling teardown, and pending error delivery (preventing Step 6 from racing
        // ahead, bumping `gen`, and stranding `in_flight` panels).
        // R1: match EVERY error code consistently with initial dial so no non-link failure ever
        // parks in dead-end `Reconnecting(HostOffline)`.
        let mut remote_gone: Vec<(String, String, Option<String>, String, u64)> = Vec::new();
        for ((k_host, ns), ns_hub) in &self.remote.hubs {
            if ns_hub.subscribing {
                continue;
            }
            if let Some(ref rhub) = ns_hub.hub {
                for ev in rhub.poll_daemon_events() {
                    if let DaemonEvent::Gone { code, message, .. } = ev {
                        remote_gone.push((
                            ns_hub.display_host(k_host).to_owned(),
                            ns.clone(),
                            code,
                            message,
                            ns_hub.connected_link_seq,
                        ));
                    }
                }
            }
        }
        for (host, ns, gone_code, gone_msg, connected_link_seq) in remote_gone {
            log::info!("remote stream {host}/{ns} closed (code={gone_code:?}): {gone_msg}");
            let (next_state, requeue_live, pending_err) = match gone_code.as_deref() {
                Some(code::HOST_OFFLINE | code::NOT_READY) => (
                    PanelConnState::Reconnecting {
                        reason: ReconnectReason::HostOffline,
                        host: Some(host.clone()),
                    },
                    true,
                    RemoteAttachError::HostOffline(gone_msg.clone()),
                ),
                Some(code::BUS_DOWN) => (
                    PanelConnState::Reconnecting {
                        reason: ReconnectReason::BusDropped,
                        host: Some(host.clone()),
                    },
                    true,
                    RemoteAttachError::BusDown(gone_msg.clone()),
                ),
                Some(code::TIMEOUT) => (
                    PanelConnState::Lost {
                        reason: LostReason::Timeout,
                        host: Some(host.clone()),
                        detail: gone_msg.clone(),
                    },
                    false,
                    RemoteAttachError::Timeout(gone_msg),
                ),
                Some(code::NO_HOST) => (
                    PanelConnState::Lost {
                        reason: LostReason::HostUnreachable,
                        host: Some(host.clone()),
                        detail: gone_msg.clone(),
                    },
                    false,
                    RemoteAttachError::NoHost(gone_msg),
                ),
                Some(code::REFUSED | code::NOT_FOUND) => (
                    PanelConnState::Lost {
                        reason: LostReason::Refused,
                        host: Some(host.clone()),
                        detail: gone_msg.clone(),
                    },
                    false,
                    RemoteAttachError::Refused(gone_msg),
                ),
                Some(code::TOO_MANY) => (
                    PanelConnState::Lost {
                        reason: LostReason::Refused,
                        host: Some(host.clone()),
                        detail: gone_msg.clone(),
                    },
                    false,
                    RemoteAttachError::TooMany(gone_msg),
                ),
                Some(code::BRAIN_FAILED) => (
                    PanelConnState::Lost {
                        reason: LostReason::BrainFailed,
                        host: Some(host.clone()),
                        detail: gone_msg.clone(),
                    },
                    false,
                    RemoteAttachError::Other(gone_msg),
                ),
                Some(code::NAMESPACE_RESET) => (
                    PanelConnState::Lost {
                        reason: LostReason::NamespaceReset,
                        host: Some(host.clone()),
                        detail: gone_msg.clone(),
                    },
                    false,
                    RemoteAttachError::Other(gone_msg),
                ),
                Some(code::HOLDER_LOST) => (
                    PanelConnState::Lost {
                        reason: LostReason::HolderLost,
                        host: Some(host.clone()),
                        detail: gone_msg.clone(),
                    },
                    false,
                    RemoteAttachError::Other(gone_msg),
                ),
                Some(code::EXITING) => (
                    PanelConnState::Ended {
                        exit: None,
                        ended_at_ms: Some(epoch_now_ms()),
                        ended_at_approx: true,
                        dismissible: true,
                    },
                    false,
                    RemoteAttachError::Other(gone_msg),
                ),
                Some(code::RESTART) | None => (
                    PanelConnState::Lost {
                        reason: LostReason::BridgeFailed,
                        host: Some(host.clone()),
                        detail: gone_msg.clone(),
                    },
                    false,
                    RemoteAttachError::TransientTransport(gone_msg),
                ),
                _ => (
                    PanelConnState::Lost {
                        reason: LostReason::BridgeFailed,
                        host: Some(host.clone()),
                        detail: gone_msg.clone(),
                    },
                    false,
                    RemoteAttachError::Other(gone_msg),
                ),
            };
            self.teardown_remote_ns_hub(
                &host,
                &ns,
                Some(next_state),
                requeue_live,
                &mut news,
                &mut any_screen_changed,
            );
            // S7: if a `Bus(up)` or `HostLink(up)` edge was already processed in step 4 while the
            // dead hub was still `Some`, immediately dial now instead of waiting for a second edge
            // that will never come!
            let mut redialed = false;
            if requeue_live && self.remote.bus_up && self.remote.host_link_up_or_unknown(&host) {
                let link_already_up = self.remote.link_seq > connected_link_seq
                    || (gone_code.as_deref() == Some(code::BUS_DOWN) && self.remote.bus_up)
                    || (matches!(
                        gone_code.as_deref(),
                        Some(code::HOST_OFFLINE | code::NOT_READY)
                    ) && self.bus_host_link_up(&host) == Some(true));
                if link_already_up {
                    self.start_remote_dial(&host, &ns, false);
                    redialed = true;
                }
            }
            if !redialed {
                self.apply_remote_dial_error(
                    &host,
                    &ns,
                    pending_err,
                    &mut news,
                    &mut any_screen_changed,
                );
            }
        }

        // 7. Extra namespace gone handling.
        for (idx, gone_code, gone_msg) in extra_gone {
            if gone_code.as_deref() == Some(code::BRAIN_FAILED) {
                let lost_state = PanelConnState::Lost {
                    reason: LostReason::BrainFailed,
                    host: None,
                    detail: gone_msg,
                };
                for (id, tracked) in &mut self.live {
                    if !matches!(tracked.origin, SessionOrigin::Extra { idx: i, .. } if i == idx) {
                        continue;
                    }
                    if tracked.session.set_conn_state_and_clear(lost_state.clone()) {
                        any_screen_changed = true;
                    }
                    if tracked.reported_conn_state != lost_state {
                        tracked.reported_conn_state = lost_state.clone();
                        news.push(News::ConnState {
                            id: id.clone(),
                            state: lost_state.clone(),
                        });
                    }
                }
                self.start_extra_reconnect_watcher(idx, true);
            } else if self.extras[idx].name == "agents" {
                let ended = PanelConnState::Ended {
                    exit: None,
                    ended_at_ms: Some(epoch_now_ms()),
                    ended_at_approx: true,
                    dismissible: true,
                };
                for (id, tracked) in &mut self.live {
                    if !matches!(tracked.origin, SessionOrigin::Extra { idx: i, .. } if i == idx) {
                        continue;
                    }
                    if !tracked.session.conn_state().is_ended() {
                        if tracked.session.set_conn_state_and_clear(ended.clone()) {
                            any_screen_changed = true;
                        }
                        if tracked.reported_conn_state != ended {
                            tracked.reported_conn_state = ended.clone();
                            news.push(News::ConnState {
                                id: id.clone(),
                                state: ended.clone(),
                            });
                        }
                    }
                }
                self.start_extra_reconnect_watcher(idx, false);
            } else {
                let lingering: Vec<String> = self
                    .live
                    .iter()
                    .filter(|(_, t)| {
                        matches!(t.origin, SessionOrigin::Extra { idx: i, .. } if i == idx)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in lingering {
                    self.live.remove(&id);
                    news.push(News::Ended { id });
                }
                self.start_extra_reconnect_watcher(idx, false);
            }
        }

        // 8. Primary daemon gone handling.
        if let Some((gone_code, gone_msg)) = daemon_gone {
            if gone_code.as_deref() == Some(code::BRAIN_FAILED) {
                let lost_state = PanelConnState::Lost {
                    reason: LostReason::BrainFailed,
                    host: None,
                    detail: gone_msg,
                };
                for (id, tracked) in &mut self.live {
                    if !matches!(tracked.origin, SessionOrigin::Primary) {
                        continue;
                    }
                    if tracked.session.set_conn_state_and_clear(lost_state.clone()) {
                        any_screen_changed = true;
                    }
                    if tracked.reported_conn_state != lost_state {
                        tracked.reported_conn_state = lost_state.clone();
                        news.push(News::ConnState {
                            id: id.clone(),
                            state: lost_state.clone(),
                        });
                    }
                }
                self.primary_gone = true;
                self.start_passive_reconnect_watcher(true);
            } else {
                let lingering: Vec<String> = self
                    .live
                    .iter()
                    .filter(|(_, t)| matches!(t.origin, SessionOrigin::Primary))
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in &lingering {
                    self.live.remove(id);
                }
                self.external_appeared
                    .retain(|id| resolve_extra_id_in(&self.extras, id).is_some());
                self.primary_gone = true;
                for id in lingering {
                    news.insert(0, News::Ended { id });
                }
                let (ended, rest): (Vec<News>, Vec<News>) = std::mem::take(&mut news)
                    .into_iter()
                    .partition(|n| matches!(n, News::Ended { .. }));
                news = ended;
                news.extend(rest);
                self.start_passive_reconnect_watcher(false);
            }
        }

        (any_screen_changed, news)
    }

    /// Synchronously kills a primary-namespace terminal `id` on the local daemon.
    ///
    /// Returns `Ok(())` when the local daemon confirms the kill or reports `no_terminal` (already
    /// gone), and `Err(_)` immediately if the local primary hub is down or reconnecting so callers
    /// (such as A3 legacy SSH conversion) never rekey persisted state while an SSH shell is still
    /// alive in local `g3d-termd`.
    pub fn kill_primary_sync(&mut self, id: &str) -> Result<(), termd_client::Error> {
        if is_remote_terminal_id(id) || self.resolve_extra_id(id).is_some() {
            return Err(termd_client::Error::Protocol(format!(
                "kill_primary_sync called for non-primary terminal {id}"
            )));
        }
        if self.primary_gone || !self.hub.is_writable() {
            return Err(termd_client::Error::Disconnected {
                restart: !self.primary_gone,
                code: Some(code::RESTART.into()),
                message: "primary termd hub is not currently writable".into(),
            });
        }
        match self.hub.kill(id) {
            Ok(()) => {
                self.external_appeared.remove(id);
                self.live.remove(id);
                Ok(())
            }
            Err(err) if err.is_code(code::NO_TERMINAL) => {
                self.external_appeared.remove(id);
                self.live.remove(id);
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    /// Ends a primary-namespace terminal `id`, or detaches an extra-namespace / remote handle
    /// without killing the running process.
    pub fn kill(&mut self, id: &str) {
        if let Some((host, ns, _)) = parse_remote_terminal_id(id) {
            if let Some(ns_hub) = self.remote.hub_mut(host, ns) {
                ns_hub.pending.remove(id);
                ns_hub.in_flight.remove(id);
            }
        }
        if let Some(tracked) = self.live.get(id) {
            match &tracked.origin {
                SessionOrigin::Remote { .. } => {
                    self.external_appeared.remove(id);
                    if self.live.remove(id).is_some() {
                        self.detached_ended.push(id.to_owned());
                        (self.wake)();
                    }
                    return;
                }
                SessionOrigin::Extra { idx, raw_id } => {
                    let (idx, raw_id) = (*idx, raw_id.clone());
                    self.extras[idx].detached_raw_ids.insert(raw_id);
                    self.external_appeared.remove(id);
                    if self.live.remove(id).is_some() {
                        self.detached_ended.push(id.to_owned());
                        (self.wake)();
                    }
                    return;
                }
                SessionOrigin::Primary => {}
            }
        } else if let Some((idx, raw_id)) = self.resolve_extra_id(id) {
            self.extras[idx].detached_raw_ids.insert(raw_id);
            self.external_appeared.remove(id);
            return;
        } else if is_remote_terminal_id(id) {
            self.external_appeared.remove(id);
            return;
        }
        self.hub.send_kill(id);
    }

    /// Requests terminal `id` to resize to `cols` by `rows` (`take = false`; non-owner ignored).
    pub fn resize(&mut self, id: &str, cols: u16, rows: u16) {
        self.resize_with_take(id, cols, rows, false);
    }

    /// Requests terminal `id` to resize to `cols` by `rows` across local, extra, and remote
    /// `g3d-termd` 1.10 namespaces uniformly (`Role::Own` -> `resize`; `Role::Attach` with
    /// `take == true` -> `take` then `resize`; `Role::Watch` -> ignored).
    pub fn resize_with_take(&mut self, id: &str, cols: u16, rows: u16, take: bool) {
        let Some(tracked) = self.live.get(id) else {
            return;
        };
        match tracked.session.role() {
            Role::Own => tracked.session.send_resize(cols, rows),
            Role::Attach if take => tracked.session.send_take_and_resize(cols, rows),
            Role::Attach | Role::Watch => {}
        }
    }

    /// Sends a W3C-mapped [`TerminalKey`] to `id`.
    pub fn key(&mut self, id: &str, k: &TerminalKey) {
        let Some(tracked) = self.live.get(id) else {
            return;
        };
        let key = Key {
            handle: tracked.session.handle(),
            code: k.code.clone(),
            key: k.key.clone(),
            mods: k.mods.iter().map(|m| (*m).to_string()).collect(),
            text: k.text.clone(),
            action: Some(match k.action {
                TerminalKeyAction::Press => KeyAction::Press,
                TerminalKeyAction::Repeat => KeyAction::Repeat,
                TerminalKeyAction::Release => KeyAction::Release,
            }),
            option_as_alt: match k.option_as_alt {
                keymap::OptionAsAlt::Auto => OptionAsAlt::Auto,
                keymap::OptionAsAlt::True => OptionAsAlt::True,
                keymap::OptionAsAlt::False => OptionAsAlt::False,
            },
        };
        tracked.session.send_key(key);
    }

    /// Pastes `text` into terminal `id`.
    pub fn paste(&mut self, id: &str, text: &str) {
        let Some(tracked) = self.live.get(id) else {
            return;
        };
        tracked.session.send_paste(text.to_owned());
    }

    /// Sends a pointer event to a program listening for terminal mouse reporting on `id`.
    pub fn mouse(&mut self, id: &str, ev: &TerminalMouseEvent) {
        let Some(tracked) = self.live.get(id) else {
            return;
        };
        let m = Mouse {
            handle: tracked.session.handle(),
            action: match ev.action {
                WallMouseAction::Press => MouseAction::Press,
                WallMouseAction::Release => MouseAction::Release,
                WallMouseAction::Move => MouseAction::Move,
            },
            button: match ev.button {
                ProgramMouseButton::Left => MouseButton::Left,
                ProgramMouseButton::Middle => MouseButton::Middle,
                ProgramMouseButton::Right => MouseButton::Right,
                ProgramMouseButton::Back => MouseButton::Extra(8),
                ProgramMouseButton::Forward => MouseButton::Extra(9),
                ProgramMouseButton::None => MouseButton::None,
            },
            col: ev.col,
            row: ev.row,
            mods: ev.mod_names().iter().map(|m| (*m).to_string()).collect(),
        };
        tracked.session.send_mouse(m);
    }

    /// Scrolls terminal `id` by `lines` at cell `(col, row)` (`lines < 0` scrolls up into history).
    pub fn scroll(&mut self, id: &str, lines: i32, col: f64, row: f64) {
        if lines == 0 {
            self.scroll_to_live(id);
            return;
        }
        let Some(tracked) = self.live.get(id) else {
            return;
        };
        if tracked.session.is_ended() {
            return;
        }
        if tracked.session.modes().alt_screen {
            let button = if lines < 0 {
                MouseButton::WheelUp
            } else {
                MouseButton::WheelDown
            };
            let handle = tracked.session.handle();
            for _ in 0..lines.unsigned_abs().min(64) {
                tracked.session.send_mouse(Mouse {
                    handle,
                    action: MouseAction::Press,
                    button,
                    col,
                    row,
                    mods: Vec::new(),
                });
            }
        } else {
            tracked.session.send_view(View::Delta(-i64::from(lines)));
        }
    }

    /// Returns terminal `id`'s scrollback view immediately to live (`View::Live`).
    pub fn scroll_live(&mut self, id: &str) {
        let Some(tracked) = self.live.get(id) else {
            return;
        };
        if tracked.session.is_ended() || tracked.session.modes().alt_screen {
            return;
        }
        tracked.session.send_view(View::Live);
    }

    /// Alias for [`Self::scroll_live`].
    pub fn scroll_to_live(&mut self, id: &str) {
        self.scroll_live(id);
    }

    /// Requests `g3d-termd` to send a fresh `REPAINT` for terminal `id`.
    pub fn repaint(&mut self, id: &str) {
        let Some(tracked) = self.live.get(id) else {
            return;
        };
        tracked.session.send_repaint();
    }

    /// Updates `bold_is_bright` on the active [`glyph_vt::Theme`] for every live terminal and hub.
    pub fn set_bold_is_bright(&mut self, bold_is_bright: bool) {
        if self.options.theme.bold_is_bright == bold_is_bright {
            return;
        }
        self.options.theme.bold_is_bright = bold_is_bright;
        let theme = self.options.theme.clone();
        self.hub.set_theme(theme.clone());
        for extra in &self.extras {
            if let Some(hub) = &extra.hub {
                hub.set_theme(theme.clone());
            }
        }
        for ns_hub in self.remote.hubs.values() {
            if let Some(hub) = &ns_hub.hub {
                hub.set_theme(theme.clone());
            }
        }
        for tracked in self.live.values() {
            tracked.session.set_theme(theme.clone());
        }
    }

    /// Current `bold_is_bright` setting applied to terminal emulators.
    pub fn bold_is_bright(&self) -> bool {
        self.options.theme.bold_is_bright
    }
}

fn ended_state_from_info(info: Option<&EndedInfo>) -> PanelConnState {
    match info {
        Some(ended) => PanelConnState::Ended {
            exit: ended.exit.as_ref().map(|e| PanelExitInfo {
                code: e.code,
                signal: e.signal.clone(),
            }),
            ended_at_ms: Some(ended.at_ms),
            ended_at_approx: false,
            dismissible: true,
        },
        None => PanelConnState::Ended {
            exit: None,
            ended_at_ms: Some(epoch_now_ms()),
            ended_at_approx: true,
            dismissible: true,
        },
    }
}

fn validate_remote_attach_target(
    remote_id: &str,
    role: Role,
) -> Result<(&str, &str, &str), RemoteAttachError> {
    if role == Role::Own {
        return Err(RemoteAttachError::BadRequest(
            "remote subscribe only accepts Attach or Watch (call take after attaching to own)"
                .into(),
        ));
    }
    parse_remote_terminal_id(remote_id).ok_or_else(|| {
        RemoteAttachError::BadRequest(format!(
            "invalid remote terminal id '{remote_id}' (expected <host>/<ns>/<terminal>)"
        ))
    })
}

fn default_title_for_remote_id(id: &str) -> Option<String> {
    let (host, ns, terminal) = parse_remote_terminal_id(id)?;
    if ns == "agents" {
        if let Some(agent_name) = terminal.strip_prefix("agent-").filter(|s| !s.is_empty()) {
            return Some(format!("{agent_name}@{host}"));
        }
    }
    Some(format!("{terminal}@{host}"))
}

fn resolve_extra_id_in(extras: &[ExtraNamespace], wall_id: &str) -> Option<(usize, String)> {
    if let Some((ns, raw)) = wall_id.split_once('/') {
        if !raw.is_empty() {
            if let Some(idx) = extras.iter().position(|e| e.name == ns) {
                return Some((idx, raw.to_owned()));
            }
        }
    }
    if let Some(agent_name) = wall_id.strip_prefix("gx-").filter(|s| !s.is_empty()) {
        if let Some(idx) = extras.iter().position(|e| e.name == "agents") {
            return Some((idx, format!("agent-{agent_name}")));
        }
    }
    None
}

fn default_wall_hub_options() -> HubOptions {
    HubOptions::default()
}

fn epoch_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn file_len(path: &std::path::Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

#[cfg(unix)]
fn path_signature(path: &std::path::Path) -> Option<(u64, u64, i64, i64)> {
    use std::os::unix::fs::MetadataExt as _;
    let m = std::fs::metadata(path).ok()?;
    Some((m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
}

#[cfg(not(unix))]
fn path_signature(path: &std::path::Path) -> Option<(u64, u64, i64, i64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), 0, 0, 0))
}

fn log_grew_with_brain_recovery(path: &std::path::Path, prev_offset: u64) -> (bool, u64) {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let Ok(mut file) = std::fs::File::open(path) else {
        return (false, 0);
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len == prev_offset {
        return (false, len);
    }
    let start = if len < prev_offset { 0 } else { prev_offset };
    let to_read = (len - start).min(64 * 1024) as usize;
    if file.seek(SeekFrom::Start(start)).is_err() {
        return (false, len);
    }
    let mut buf = vec![0u8; to_read];
    let n = file.read(&mut buf).unwrap_or(0);
    let text = String::from_utf8_lossy(&buf[..n]);
    let recovered = text.lines().any(is_brain_recovery_log_line);
    (recovered, start + n as u64)
}

fn is_brain_recovery_log_line(line: &str) -> bool {
    line.contains("brain started")
        || line.contains("holder serving")
        || line.contains("the candidate is ready")
}

#[cfg(test)]
mod tests {
    use super::is_brain_recovery_log_line;

    #[test]
    fn brain_recovery_log_matcher_accepts_start_lines_and_rejects_failures() {
        assert!(is_brain_recovery_log_line(
            "2026-12-07T18:00:00Z brain started: pid 4242 (generation 3)"
        ));
        assert!(is_brain_recovery_log_line(
            "0.9.0 holder serving /tmp/g3d/termd-rs-wall.sock"
        ));
        assert!(is_brain_recovery_log_line(
            "upgrade: the candidate is ready; the running brain hands over"
        ));

        for non_recovery in [
            "rescue FAILED: binary missing",
            "rescue aborted by operator",
            "upgrade FAILED: trial timed out; the running brain carries on",
            "brain CRASHED: signal 11; the shells keep running",
            "rejected dial: no_descriptors",
        ] {
            assert!(
                !is_brain_recovery_log_line(non_recovery),
                "must not treat failure/noise line as recovery: {non_recovery:?}"
            );
        }
    }
}
