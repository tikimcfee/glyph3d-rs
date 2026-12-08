//! Window-facing [`Sessions`] collection and [`News`] events matching `crates/wall-app/src/app/`'s
//! seam (`out/wall-port/briefs/S-term-session.md`).
//!
//! Each adopted or spawned terminal runs its [`glyph_vt::Vt`] emulator on its own background OS
//! thread ([`TerminalSession`]). On the window thread:
//! - [`Sessions::pump`] swaps finished, frame-coalesced [`Screen`] rows into each session's
//!   window-owned `front_screen` and emits [`News`] transitions (`Resized`, `Title`, `Modes`,
//!   `Ended`, `Disconnected`).
//! - [`Sessions::screen`] returns a plain `&Screen` borrow into that window-owned `front_screen`
//!   with zero locking, valid until the next [`Sessions::pump`].
//! - Input and control calls (`key`, `paste`, `mouse`, `scroll`, `resize`, `kill`, `repaint`)
//!   dispatch onto the hub's background IO worker so socket round-trips and `kill_grace` waits
//!   never stall the window's event loop.
//! - When `g3d-termd` stops (`DaemonEvent::Gone`), [`Sessions`] passively watches for a daemon
//!   returning on the same [`Target`] (`SessionHub::connect_with`, never restarting a stopped
//!   daemon behind the user's back) and surfaces the restored hub via [`Sessions::take_reconnected`].
//!   A person asking for a new terminal is not "behind the user's back": the host then calls
//!   [`Sessions::revive`], which starts a fresh daemon and hands it over the same way.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use term_cells::{Modes, Screen};
use termd_client::{
    code, Flow, Key, KeyAction, Mouse, MouseAction, MouseButton, OptionAsAlt, OwnerInfo,
    ReleaseReply, RemoteTermInfo, Role, Subscribe, SyncReply, TakeOptions, TakeReply, Target, View,
    WriterInfo,
};
use wall_core::conn::{
    is_remote_id, parse_remote_id, LostReason, PanelConnState, ReconnectReason, RemoteId,
};
use wall_core::keymap::{self, TerminalKey, TerminalKeyAction};
use wall_core::mouse::MouseAction as WallMouseAction;
use wall_core::pointer::{ProgramMouseButton, TerminalMouseEvent};

use crate::fs_watch::{SocketWatcher, WatchEvent, WatchWake};
use crate::hub::{DaemonEvent, HubOptions, SessionHub, SpawnOptions};
use crate::remote::{connect_mux_socket, RemoteAttachError};
use crate::session::{CachedLease, ExitInfo, ScrollbackState, TerminalSession};

/// The namespace the native wall keeps its terminals in (`rs-wall`, separate from the browser
/// wall's `wall` namespace so two owners do not fight over terminal sizes).
pub const NAMESPACE: &str = "rs-wall";

/// What happened to a terminal or the daemon since the last [`Sessions::pump`], for the wall's
/// state machine (`wall_core::wall::Wall`) to hear.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum News {
    /// Its screen was refilled by its emulator thread since the last [`Sessions::pump`].
    /// `rewritten_cols` holds per-row `(lo, hi)` in-place rewritten spans aligned to the
    /// published screen's row indices and trimmed of trailing `(0, 0)` rows (empty when no
    /// cells were rewritten in place). `vt_errors` counts malformed UTF-8 and malformed/aborted
    /// VT escape sequences parsed across the fills accumulated into this event.
    Filled {
        id: String,
        resized: bool,
        scrolled_top: u32,
        within_margins: bool,
        rewritten_cols: Vec<(u16, u16)>,
        vt_errors: u64,
    },
    /// The terminal is now this size (its owner resized it).
    Resized { id: String, cols: u16, rows: u16 },
    /// The program updated its `OSC 0`/`2` window title.
    Title { id: String, title: String },
    /// The modes a host routes input by (`alt_screen`, `mouse`, `bracketed_paste`, …) changed.
    Modes { id: String, modes: Modes },
    /// Per-panel connection state transitioned (`Live`, `Reconnecting`, `Lost`, or `Ended`).
    ConnState { id: String, state: PanelConnState },
    /// The subscription's role (and optional owner label / wire reason such as `"upgrade"`)
    /// changed.
    Role {
        id: String,
        role: Role,
        owner: Option<String>,
        reason: Option<String>,
    },
    /// (1.9, feature `owner_meta`) Current terminal owner changed (`None` when vacant).
    Owner {
        id: String,
        owner: Option<OwnerInfo>,
    },
    /// (1.9, feature `writer_meta`) Edge-triggered most recent interactive writer (`None` when cleared).
    Writer {
        id: String,
        writer: Option<WriterInfo>,
    },
    /// Structured refusal from an asynchronous `take` (e.g. `code: "owned"` with `owner`).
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
    /// A queued non-blocking remote terminal attach succeeded once the wall-owned mux bridge came
    /// online.
    RemoteAttached {
        id: String,
        cols: u16,
        rows: u16,
        conn_state: PanelConnState,
        role: Role,
        restored: bool,
    },
    /// A queued non-blocking remote terminal attach failed (either the mux bridge could not start
    /// or the remote host refused the subscribe).
    RemoteAttachFailed {
        id: String,
        error: RemoteAttachError,
        restored: bool,
    },
    /// User-visible asynchronous notice for terminal `id` (for example, a refused `take` before
    /// resize because another viewer owns the PTY).
    Notice { id: String, message: String },
}

/// Immediate outcome of [`Sessions::attach_remote`] / [`Sessions::attach_remote_restored`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteAttachOutcome {
    /// Subscribed immediately on the already-running mux bridge (or already tracked).
    Attached {
        cols: u16,
        rows: u16,
        conn_state: PanelConnState,
        role: Role,
    },
    /// The bus `mux.sock` connection or off-thread subscribe RPC is in flight; completion arrives
    /// via [`News::RemoteAttached`] or [`News::RemoteAttachFailed`].
    Pending,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SessionOrigin {
    Primary,
    Extra { idx: usize, raw_id: String },
    Remote { host: String, requested_role: Role },
}

struct TrackedSession {
    session: TerminalSession,
    origin: SessionOrigin,
    reported_size: (u16, u16),
    reported_osc_title: String,
    reported_modes: Modes,
    reported_role: Role,
    reported_role_seq: u64,
    reported_owner: Option<OwnerInfo>,
    reported_writer: Option<WriterInfo>,
    reported_conn_state: PanelConnState,
    logged_exit: bool,
    logged_error: Option<(String, String)>,
}

impl TrackedSession {
    fn new(session: TerminalSession, origin: SessionOrigin) -> Self {
        let reported_size = (session.screen().cols, session.screen().rows);
        let reported_modes = session.modes();
        let reported_role = session.role();
        let reported_role_seq = session.role_seq();
        let reported_owner = session.owner().cloned();
        let reported_writer = session.last_writer().cloned();
        let reported_conn_state = session.conn_state().clone();
        Self {
            session,
            origin,
            reported_size,
            reported_osc_title: String::new(),
            reported_modes,
            reported_role,
            reported_role_seq,
            reported_owner,
            reported_writer,
            reported_conn_state,
            logged_exit: false,
            logged_error: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MuxSubKind {
    Attach { restored: bool },
    Resubscribe,
}

struct MuxSubRequest {
    id: String,
    host: String,
    role: Role,
    kind: MuxSubKind,
}

struct MuxSubOutcome {
    req: MuxSubRequest,
    result: Result<TerminalSession, termd_client::Error>,
}

#[derive(Clone, Debug)]
struct PendingRemoteAttach {
    id: String,
    host: String,
    role: Role,
    restored: bool,
    notified_bus_down: bool,
}

#[derive(Default)]
struct RemoteState {
    /// Configured path of `agent bus run`'s mux Unix socket (`<rmuxai data dir>/bus/mux.sock`).
    socket_path: Arc<Mutex<Option<PathBuf>>>,
    hub: Option<SessionHub>,
    hub_gen: u64,
    mux_tx: Option<mpsc::Sender<MuxSubRequest>>,
    sub_outcomes: Arc<Mutex<VecDeque<(u64, MuxSubOutcome)>>>,
    /// Passive `SocketWatcher` (inotify/kqueue) handoff when `mux.sock` appears or returns.
    reconnected_hub: Arc<Mutex<Option<SessionHub>>>,
    watching_reconnect: Arc<AtomicBool>,
    watch_wake: Arc<Mutex<Option<WatchWake>>>,
    /// Incremented whenever a dial attempt in `term-mux-watch` fails (socket absent/refused),
    /// paired with `last_dial_error` so `pump()` surfaces bus-down without blocking or polling.
    dial_fail_gen: Arc<AtomicU64>,
    seen_dial_fail_gen: u64,
    last_dial_error: Arc<Mutex<Option<RemoteAttachError>>>,
    pending_attaches: Vec<PendingRemoteAttach>,
    in_flight_attaches: BTreeMap<String, PendingRemoteAttach>,
    in_flight_resubs: BTreeSet<String>,
}

struct ExtraNamespace {
    name: String,
    target: Target,
    hub: Option<SessionHub>,
    reconnected_hub: Arc<Mutex<Option<SessionHub>>>,
    watching_reconnect: Arc<AtomicBool>,
    watch_wake: Arc<Mutex<Option<WatchWake>>>,
    /// Monotonic withdrawal epoch: bumped on live detach (`detach_extra_namespace`) so any
    /// background reconnect watcher exits immediately without publishing a stale hub.
    epoch: Arc<AtomicU64>,
    detached_raw_ids: BTreeSet<String>,
    /// Saved wall ids recorded by [`Sessions::list_for_boot`] when this extra namespace was
    /// unreachable at boot (e.g. `agents` termd mid-upgrade or stopped). Applied once on the
    /// first successful connect so pre-existing unsaved agents are parked in `detached_raw_ids`
    /// instead of flooding the canvas.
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

/// All live terminals attached in one primary `g3d-termd` namespace (plus optional extra
/// namespaces such as `agents`), keyed by canvas terminal `id`, with one background emulator
/// thread per terminal.
pub struct Sessions {
    target: Target,
    options: Box<HubOptions>,
    wake: Arc<dyn Fn() + Send + Sync>,
    /// Declared before `hub`/`extras`/`remote` so every `TerminalSession` drops and unsubscribes
    /// cleanly before its underlying hub or bridge child tears down.
    live: BTreeMap<String, TrackedSession>,
    hub: SessionHub,
    extras: Vec<ExtraNamespace>,
    remote: RemoteState,
    primary_detached_ids: BTreeSet<String>,
    external_appeared: BTreeSet<String>,
    detached_ended: Vec<String>,
    pending_news: Vec<News>,
    reconnected_hub: Arc<Mutex<Option<SessionHub>>>,
    watching_reconnect: Arc<AtomicBool>,
    watch_wake: Arc<Mutex<Option<WatchWake>>>,
    reconnect_socket_absent: Arc<AtomicBool>,
    /// Which passive watch of the primary target is current. A watcher thread publishes a
    /// hub only while this still holds the value it started with, so [`Self::revive`] can
    /// withdraw one that is mid-wait.
    reconnect_epoch: Arc<AtomicU64>,
    /// The primary daemon went away and none has been handed over since
    /// ([`Self::take_reconnected`]): `hub` is a dead connection.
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
        if let Ok(mut guard) = self.remote.watch_wake.lock() {
            if let Some(w) = guard.take() {
                w.trigger();
            }
        }
        self.live.clear();
        self.remote.mux_tx = None;
        if let Some(ref rhub) = self.remote.hub {
            rhub.shutdown();
        }
    }
}

impl Sessions {
    /// Connects to `namespace`, starting its `g3d-termd` daemon if none runs. `wake` is called
    /// whenever a terminal publishes a coalesced screen update or a daemon lifecycle event arrives.
    pub fn open(namespace: &str, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        Self::open_with_extra(namespace, &[], wake)
    }

    /// Connects to primary `namespace` (starting `g3d-termd` if absent) and passively attaches to
    /// each extra namespace in `extra_namespaces` (never starting extra daemons; watching for them
    /// in the background if not yet running).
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

    /// Connects to an explicit [`Target`] (such as `Target::namespace_in` in scratch tests),
    /// starting `g3d-termd` if needed.
    pub fn open_target(target: &Target, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        Self::open_with(target, default_wall_hub_options(), wake)
            .map_err(|e| format!("termd target: {e}"))
    }

    /// Connects to an explicit primary [`Target`] plus named extra [`Target`]s (used by isolated
    /// multi-namespace scratch tests).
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
            remote: RemoteState::default(),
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

    /// Controls whether every pushed primary `status_follow` tick wakes the window (e.g. while the
    /// Status panel is open showing live `out_bps` / RSS) or only structural status changes.
    pub fn set_live_status_updates(&self, live: bool) {
        self.hub.set_status_wake_all(live);
    }

    /// Whether the passive reconnect watcher is active and the namespace socket is absent
    /// or refusing connections (`ENOENT` / `ECONNREFUSED`).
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

    /// Canonical extra namespace specs (`"name"` or `"role=namespace"`) currently configured, in
    /// attachment order.
    pub fn extra_namespaces(&self) -> Vec<String> {
        self.extras
            .iter()
            .map(|e| extra_namespace_spec(&e.name, &e.target))
            .collect()
    }

    /// Passively attach an extra namespace (`name` or `role=namespace`) at runtime without
    /// blocking the caller or starting any daemon (`t120`).
    ///
    /// Dials off-thread via the event-driven `SocketWatcher` (connecting immediately if the
    /// daemon is already up, or watching for its socket if not). Pass `saved_wall_ids = Some(...)`
    /// for `"agents"` so pre-existing unsaved agents are parked detached instead of flooding the
    /// canvas; pass `None` to adopt every live terminal in the namespace. Returns `false` if the
    /// spec is invalid, matches the primary namespace, or is already attached.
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

    /// Detach an extra namespace (`name` or `role=namespace`) at runtime (`t120`),
    /// cancelling its background socket watcher and closing its client hub **without killing any
    /// PTY or daemon**. Returns the canvas wall IDs of every session unmounted from that namespace.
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

        // 1. Cancel any background reconnect watcher before removing the slot.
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

        // 2. Drop queued appearance notifications belonging to this extra namespace.
        let removed_extra_ref = &self.extras;
        self.external_appeared.retain(|wid| {
            !matches!(
                resolve_extra_id_in(removed_extra_ref, wid),
                Some((idx, _)) if idx == pos
            )
        });

        // 3. Unmount every tracked live session from this namespace (unsubscribe only, never kill).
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

        // 4. Shut down the client hub and remove the extra slot, keeping remaining indices aligned.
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

    /// Underlying [`TerminalSession`] for `id`, if currently adopted.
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

    /// Current terminal owner reported by `EVENT owner` (protocol 1.9), if tracked and owned.
    pub fn owner(&self, id: &str) -> Option<&OwnerInfo> {
        self.live.get(id).and_then(|t| t.session.owner())
    }

    /// Most recent interactive writer reported by `EVENT writer` (protocol 1.9), if tracked.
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

    /// Whether panel `id` is currently marked visible (`panel_shown` vs `panel_hidden`).
    pub fn is_panel_visible(&self, id: &str) -> Option<bool> {
        self.live.get(id).map(|t| t.session.is_visible())
    }

    /// Queues an asynchronous 1.9 `take` on `id` (`News::Role` / `News::Owner` / `News::TakeRefused`
    /// arrive on [`Self::pump`]).
    pub fn take(&mut self, id: &str, opts: TakeOptions) {
        if let Some(tracked) = self.live.get(id) {
            tracked.session.send_take(opts);
        }
    }

    /// Synchronous 1.9 `take` on `id`, returning [`TakeReply`] or a wire refusal (`code::OWNED`
    /// carrying `error.owner()`).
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

    /// Queues an asynchronous 1.9 `release` on `id`, demoting in place to `attach` (`lossy`) and
    /// clearing any cached transient lease token.
    pub fn release(&mut self, id: &str, restore: Option<(u16, u16)>) {
        if let Some(tracked) = self.live.get(id) {
            tracked.session.send_release(restore);
        }
    }

    /// Synchronous 1.9 `release` on `id`.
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

    /// Queues a coalesced advisory 1.9 `viewport` update `(cols, rows)` on `id` (never resizes
    /// the PTY; `unsupported` on 1.8 peers is ignored silently).
    pub fn viewport(&mut self, id: &str, cols: u16, rows: u16) {
        if let Some(tracked) = self.live.get(id) {
            tracked.session.send_viewport(cols, rows);
        }
    }

    /// Synchronous advisory 1.9 `viewport` update on `id`.
    pub fn viewport_sync(&self, id: &str, cols: u16, rows: u16) -> Result<(), termd_client::Error> {
        let Some(tracked) = self.live.get(id) else {
            return Err(termd_client::Error::Wire(termd_client::WireError::new(
                code::NOT_SUBSCRIBED,
                format!("terminal '{id}' is not tracked"),
            )));
        };
        tracked.session.viewport(cols, rows)
    }

    /// Synchronous 1.9 `sync` barrier ordered behind all prior input on `id`.
    pub fn sync_input(&self, id: &str) -> Result<SyncReply, termd_client::Error> {
        let Some(tracked) = self.live.get(id) else {
            return Err(termd_client::Error::Wire(termd_client::WireError::new(
                code::NOT_SUBSCRIBED,
                format!("terminal '{id}' is not tracked"),
            )));
        };
        tracked.session.sync()
    }

    /// Marks panel `id` hidden (`panel_hidden`): durable `Role::Own` is untouched, VT parsing and
    /// screen publishes pause (zero wakeups on hidden floods), and transient leases release
    /// immediately.
    pub fn panel_hidden(&mut self, id: &str) {
        self.set_panel_visible(id, false);
    }

    /// Marks panel `id` visible (`panel_shown`): resumes VT parsing and requests an authoritative
    /// `REPAINT` so zero stale frames render.
    pub fn panel_shown(&mut self, id: &str) {
        self.set_panel_visible(id, true);
    }

    /// Sets panel `id`'s visibility (`true` = `panel_shown`, `false` = `panel_hidden`).
    pub fn set_panel_visible(&mut self, id: &str, visible: bool) {
        if let Some(tracked) = self.live.get(id) {
            tracked.session.set_visible(visible);
        }
    }

    /// Updates visibility for every tracked panel (e.g. window occluded/minimized vs shown).
    pub fn set_all_panels_visible(&mut self, visible: bool) {
        for tracked in self.live.values() {
            tracked.session.set_visible(visible);
        }
    }

    /// Configures the path of `agent bus run`'s mux Unix socket (`<rmuxai data dir>/bus/mux.sock`)
    /// that the wall dials directly on demand without spawning or supervising any child process.
    pub fn set_remote_mux_socket(&mut self, socket_path: PathBuf) {
        let changed = {
            let mut guard = self
                .remote
                .socket_path
                .lock()
                .expect("remote socket_path mutex poisoned");
            let changed = guard.as_ref() != Some(&socket_path);
            *guard = Some(socket_path);
            changed
        };
        if changed && self.remote.hub.is_none() {
            if let Ok(guard) = self.remote.watch_wake.lock() {
                if let Some(w) = guard.as_ref() {
                    w.trigger();
                }
            }
        }
    }

    fn install_remote_hub(&mut self, hub: SessionHub) {
        self.remote.mux_tx = None;
        if let Some(prev) = self.remote.hub.take() {
            prev.shutdown();
        }
        self.remote.in_flight_resubs.clear();
        for (_, req) in std::mem::take(&mut self.remote.in_flight_attaches) {
            if !self.remote.pending_attaches.iter().any(|p| p.id == req.id) {
                self.remote.pending_attaches.push(req);
            }
        }
        hub.set_theme(self.options.theme.clone());
        self.remote.hub_gen = self.remote.hub_gen.wrapping_add(1);
        if let Ok(mut guard) = self.remote.sub_outcomes.lock() {
            guard.clear();
        }

        let (tx, rx) = mpsc::channel::<MuxSubRequest>();
        let worker_hub = hub.clone_handle();
        let outcomes = Arc::clone(&self.remote.sub_outcomes);
        let wake = Arc::clone(&self.wake);
        let hub_gen = self.remote.hub_gen;
        match thread::Builder::new()
            .name("term-mux-sub".into())
            .spawn(move || {
                while let Ok(req) = rx.recv() {
                    let result = worker_hub.attach_with_options(&Subscribe {
                        history_rows: Some(0),
                        flow: Some(Flow::Lossy),
                        ..Subscribe::raw(&req.id, req.role)
                    });
                    if let Ok(mut guard) = outcomes.lock() {
                        guard.push_back((hub_gen, MuxSubOutcome { req, result }));
                    }
                    wake();
                }
            }) {
            Ok(_) => {
                self.remote.mux_tx = Some(tx);
            }
            Err(err) => {
                log::warn!("failed to spawn term-mux-sub worker: {err}");
                self.remote.mux_tx = None;
            }
        }
        self.remote.hub = Some(hub);
    }

    fn enqueue_mux_attach(&mut self, req: PendingRemoteAttach) -> Result<(), RemoteAttachError> {
        if let Some(existing) = self.remote.in_flight_attaches.get_mut(&req.id) {
            existing.role = req.role;
            existing.restored = existing.restored && req.restored;
            return Ok(());
        }
        let Some(ref tx) = self.remote.mux_tx else {
            return Err(RemoteAttachError::BridgeUnavailable(
                "remote mux subscribe worker is unavailable".into(),
            ));
        };
        let sub_req = MuxSubRequest {
            id: req.id.clone(),
            host: req.host.clone(),
            role: req.role,
            kind: MuxSubKind::Attach {
                restored: req.restored,
            },
        };
        tx.send(sub_req).map_err(|_| {
            RemoteAttachError::BridgeUnavailable("remote mux subscribe worker closed".into())
        })?;
        self.remote.in_flight_attaches.insert(req.id.clone(), req);
        Ok(())
    }

    fn enqueue_mux_resub(&mut self, id: String, host: String, role: Role) {
        if !self.remote.in_flight_resubs.insert(id.clone()) {
            return;
        }
        let Some(ref tx) = self.remote.mux_tx else {
            self.remote.in_flight_resubs.remove(&id);
            return;
        };
        if tx
            .send(MuxSubRequest {
                id: id.clone(),
                host,
                role,
                kind: MuxSubKind::Resubscribe,
            })
            .is_err()
        {
            self.remote.in_flight_resubs.remove(&id);
        }
    }

    /// Resubscribes a session whose explicit `repaint` was refused so it receives a fresh
    /// authoritative `REPAINT` without stealing or escalating ownership.
    fn resubscribe_after_repaint_refusal(&mut self, id: &str, news: &mut Vec<News>) -> bool {
        let Some(origin) = self.live.get(id).map(|t| t.origin.clone()) else {
            return false;
        };
        if let SessionOrigin::Remote {
            host,
            requested_role,
        } = origin
        {
            self.enqueue_mux_resub(id.to_owned(), host, requested_role);
            return false;
        }

        let Some(mut prev) = self.live.remove(id) else {
            return false;
        };
        let prev_role = prev.session.role();
        let prev_transient = prev.session.is_transient_owner();
        let prev_lease = prev.session.cached_lease().cloned();
        let prev_visible = prev.session.is_visible();
        let prev_repaint_unsupported = prev.session.is_repaint_unsupported();
        let prev_conn_state = prev.reported_conn_state.clone();
        let prev_reported_role = prev.reported_role;
        let prev_owner = prev.reported_owner.clone();
        let prev_writer = prev.reported_writer.clone();
        let prev_size = prev.reported_size;

        // Unsubscribe synchronously BEFORE re-subscribing: `g3d-termd` allows at most one
        // subscription per terminal per connection and rejects an overlapping subscribe with
        // `already_subscribed`.
        prev.session.unsubscribe_sync();
        drop(prev);

        // Never escalate a transient lease into durable `Role::Own` across resubscribe.
        let resub_role = if prev_transient {
            Role::Attach
        } else {
            prev_role
        };

        let (res, next_origin, is_agents_extra) = match origin {
            SessionOrigin::Primary => {
                let res = if resub_role == Role::Own {
                    self.hub.attach_owner(id, None)
                } else {
                    self.hub
                        .attach_with_options(&Subscribe::raw(id, resub_role))
                };
                (res, SessionOrigin::Primary, false)
            }
            SessionOrigin::Extra { idx, raw_id } => {
                let Some(extra) = self.extras.get(idx) else {
                    news.push(News::Ended { id: id.to_owned() });
                    return false;
                };
                let ns_name = extra.name.clone();
                let Some(ref ehub) = extra.hub else {
                    news.push(News::Ended { id: id.to_owned() });
                    return false;
                };
                let res = ehub.attach_with_options(&Subscribe {
                    flow: Some(Flow::Lossy),
                    ..Subscribe::raw(&raw_id, resub_role)
                });
                (
                    res,
                    SessionOrigin::Extra { idx, raw_id },
                    ns_name == "agents",
                )
            }
            SessionOrigin::Remote { .. } => unreachable!("handled above"),
        };

        match res {
            Ok(mut session) => {
                if is_agents_extra {
                    session.set_dismissible_on_close(true);
                }
                if prev_repaint_unsupported {
                    session.mark_repaint_unsupported();
                }
                if !prev_visible {
                    session.set_visible(false);
                } else if prev_transient {
                    if let Some(lease) = prev_lease {
                        session.arm_lease_recall(lease);
                    }
                }
                let pumped = session.pump();
                let mut next = TrackedSession::new(session, next_origin);
                let next_size = (next.session.screen().cols, next.session.screen().rows);
                if next_size != prev_size && next.session.conn_state().is_live() {
                    next.reported_size = next_size;
                    news.push(News::Resized {
                        id: id.to_owned(),
                        cols: next_size.0,
                        rows: next_size.1,
                    });
                } else {
                    next.reported_size = prev_size;
                }
                if next.session.conn_state() != &prev_conn_state {
                    let next_state = next.session.conn_state().clone();
                    next.reported_conn_state = next_state.clone();
                    news.push(News::ConnState {
                        id: id.to_owned(),
                        state: next_state,
                    });
                } else {
                    next.reported_conn_state = prev_conn_state;
                }
                let next_role = next.session.role();
                let next_role_seq = next.session.role_seq();
                let next_role_reason = next.session.role_reason().map(str::to_owned);
                if next_role != prev_reported_role || next_role_reason.is_some() {
                    next.reported_role = next_role;
                    next.reported_role_seq = next_role_seq;
                    news.push(News::Role {
                        id: id.to_owned(),
                        role: next_role,
                        owner: next.session.owner().map(|o| o.client.clone()),
                        reason: next_role_reason,
                    });
                } else {
                    next.reported_role = prev_reported_role;
                    next.reported_role_seq = next_role_seq;
                }
                if let Some(delta) = next.session.take_fill_delta() {
                    news.push(News::Filled {
                        id: id.to_owned(),
                        resized: delta.resized,
                        scrolled_top: delta.scrolled_top,
                        within_margins: delta.within_margins,
                        rewritten_cols: delta.rewritten_cols,
                        vt_errors: delta.vt_errors,
                    });
                }
                if next.session.owner() != prev_owner.as_ref() {
                    let next_owner = next.session.owner().cloned();
                    next.reported_owner = next_owner.clone();
                    news.push(News::Owner {
                        id: id.to_owned(),
                        owner: next_owner,
                    });
                } else {
                    next.reported_owner = prev_owner;
                }
                if next.session.last_writer() != prev_writer.as_ref() {
                    let next_writer = next.session.last_writer().cloned();
                    next.reported_writer = next_writer.clone();
                    news.push(News::Writer {
                        id: id.to_owned(),
                        writer: next_writer,
                    });
                } else {
                    next.reported_writer = prev_writer;
                }
                self.live.insert(id.to_owned(), next);
                pumped
            }
            Err(err) => {
                log::warn!("resubscribe {id} after refused repaint failed: {err}");
                news.push(News::Ended { id: id.to_owned() });
                false
            }
        }
    }

    /// Connects eagerly to an existing `agent bus run` mux Unix socket and remembers its path for
    /// passive reconnect watching on EOF (used by tests and proxy harnesses).
    pub fn connect_remote_socket(&mut self, socket_path: PathBuf) -> Result<(), RemoteAttachError> {
        let hub = connect_mux_socket(
            &Target::socket(&socket_path),
            (*self.options).clone(),
            Arc::clone(&self.wake),
        )?;
        *self
            .remote
            .socket_path
            .lock()
            .expect("remote socket_path mutex poisoned") = Some(socket_path);
        self.install_remote_hub(hub);
        let pending = std::mem::take(&mut self.remote.pending_attaches);
        for req in pending {
            if !self.live.contains_key(&req.id) {
                if let Err(err) = self.enqueue_mux_attach(req.clone()) {
                    self.pending_news.push(News::RemoteAttachFailed {
                        id: req.id,
                        error: err,
                        restored: req.restored,
                    });
                }
            }
        }
        Ok(())
    }

    fn remote_socket_path(&self) -> Option<PathBuf> {
        self.remote.socket_path.lock().ok().and_then(|g| g.clone())
    }

    /// Starts (or wakes) the passive kernel `SocketWatcher` (inotify/kqueue) thread dialing
    /// `agent bus run`'s `<data dir>/bus/mux.sock`. Zero timers, zero child processes: sleeps in
    /// the kernel until `mux.sock` appears/changes or an OS wake, network, `Alive`, or user retry
    /// triggers `watch_wake`.
    fn start_remote_mux_watcher(&self) {
        if self.dropped.load(Ordering::Acquire) {
            return;
        }
        let Some(initial_socket_path) = self.remote_socket_path() else {
            return;
        };
        if self
            .remote
            .watching_reconnect
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            // Watcher is already active: nudge it immediately so a fresh attach/retry/probe dials
            // right away without waiting for another fs event.
            if let Ok(guard) = self.remote.watch_wake.lock() {
                if let Some(w) = guard.as_ref() {
                    w.trigger();
                }
            }
            return;
        }
        let socket_path_slot = Arc::clone(&self.remote.socket_path);
        let options = (*self.options).clone();
        let wake = Arc::clone(&self.wake);
        let slot = Arc::clone(&self.remote.reconnected_hub);
        let watching = Arc::clone(&self.remote.watching_reconnect);
        let watch_wake_slot = Arc::clone(&self.remote.watch_wake);
        let dial_fail_gen = Arc::clone(&self.remote.dial_fail_gen);
        let last_dial_error = Arc::clone(&self.remote.last_dial_error);
        let dropped = Arc::clone(&self.dropped);

        let watching_err = Arc::clone(&watching);
        if let Err(err) = thread::Builder::new()
            .name("term-mux-watch".into())
            .spawn(move || {
                let mut current_path = initial_socket_path;
                let mut watcher = match SocketWatcher::new(current_path.clone(), None) {
                    Ok((watcher, watch_wake)) => {
                        if let Ok(mut guard) = watch_wake_slot.lock() {
                            if dropped.load(Ordering::Acquire) {
                                watching.store(false, Ordering::Release);
                                return;
                            }
                            *guard = Some(watch_wake);
                        }
                        watcher
                    }
                    Err(err) => {
                        log::warn!("term-mux-watch: could not open fs watcher: {err}");
                        if let Ok(mut guard) = last_dial_error.lock() {
                            *guard = Some(RemoteAttachError::BridgeUnavailable(format!(
                                "mux socket watcher: {err}"
                            )));
                        }
                        dial_fail_gen.fetch_add(1, Ordering::AcqRel);
                        watching.store(false, Ordering::Release);
                        wake();
                        return;
                    }
                };

                loop {
                    if dropped.load(Ordering::Acquire) {
                        break;
                    }
                    // Pick up an updated discovered path if `agent bus status --json` finished
                    // with a non-default data directory while we were watching.
                    if let Ok(guard) = socket_path_slot.lock() {
                        if let Some(ref latest) = *guard {
                            if *latest != current_path {
                                if let Ok((next_w, next_wake)) =
                                    SocketWatcher::new(latest.clone(), None)
                                {
                                    if let Ok(mut wg) = watch_wake_slot.lock() {
                                        *wg = Some(next_wake);
                                    }
                                    watcher = next_w;
                                    current_path = latest.clone();
                                }
                            }
                        }
                    }
                    // Arm directory watch BEFORE dialing so a concurrent bind stays queued.
                    watcher.arm();
                    let sock_sig = path_signature(&current_path);
                    match connect_mux_socket(
                        &Target::socket(&current_path),
                        options.clone(),
                        Arc::clone(&wake),
                    ) {
                        Ok(new_hub) => {
                            if !dropped.load(Ordering::Acquire) {
                                if let Ok(mut guard) = slot.lock() {
                                    *guard = Some(new_hub);
                                }
                                if let Ok(mut guard) = last_dial_error.lock() {
                                    *guard = None;
                                }
                            }
                            if let Ok(mut guard) = watch_wake_slot.lock() {
                                *guard = None;
                            }
                            watching.store(false, Ordering::Release);
                            wake();
                            return;
                        }
                        Err(err) => {
                            if let Ok(mut guard) = last_dial_error.lock() {
                                *guard = Some(err);
                            }
                            dial_fail_gen.fetch_add(1, Ordering::AcqRel);
                            wake();
                        }
                    }

                    // Sleep in the kernel until `mux.sock` appears/changes or an explicit event
                    // (`wake`, `network`, `alive`, `retry`, new attach) nudges us. On platforms
                    // whose directory watch has no child filename (macOS kqueue), ignore sibling
                    // bus-dir churn while `mux.sock` itself is still absent.
                    loop {
                        match watcher.wait() {
                            WatchEvent::Closed => {
                                if let Ok(mut guard) = watch_wake_slot.lock() {
                                    *guard = None;
                                }
                                watching.store(false, Ordering::Release);
                                return;
                            }
                            WatchEvent::Woken => break,
                            WatchEvent::Changed => {
                                if sock_sig.is_none() && path_signature(&current_path).is_none() {
                                    watcher.arm();
                                    continue;
                                }
                                break;
                            }
                        }
                    }
                }
                if let Ok(mut guard) = watch_wake_slot.lock() {
                    *guard = None;
                }
                watching.store(false, Ordering::Release);
            })
        {
            log::warn!("failed to spawn term-mux-watch thread: {err}");
            watching_err.store(false, Ordering::Release);
        }
    }

    /// Attaches a remote terminal (`<host>/<ns>/<terminal>` or `<name>@<host>`) over
    /// `agent bus run`'s mux socket with [`Role::Attach`] and [`Flow::Lossy`].
    ///
    /// Never blocks the window thread dialing `mux.sock` or waiting on a remote bus subscribe RPC:
    /// returns [`RemoteAttachOutcome::Attached`] immediately only if `remote_id` is already tracked
    /// locally, else queues the subscribe onto the background mux worker (starting the passive
    /// `SocketWatcher` dialer if not yet connected) and returns [`RemoteAttachOutcome::Pending`],
    /// delivering [`News::RemoteAttached`] or [`News::RemoteAttachFailed`] on [`Self::pump`].
    pub fn attach_remote(
        &mut self,
        remote_id: &str,
    ) -> Result<RemoteAttachOutcome, RemoteAttachError> {
        self.attach_remote_inner(remote_id, Role::Attach, false)
    }

    /// Attaches a remote terminal over `agent bus run`'s mux socket with an explicit subscription
    /// `role` ([`Role::Attach`] or [`Role::Watch`]) and [`Flow::Lossy`].
    ///
    /// `mux.sock` rejects [`Role::Own`] on `subscribe` (callers promote via `take` after
    /// attaching), so [`Role::Own`] returns [`RemoteAttachError::BadRequest`].
    pub fn attach_remote_with_role(
        &mut self,
        remote_id: &str,
        role: Role,
    ) -> Result<RemoteAttachOutcome, RemoteAttachError> {
        self.attach_remote_inner(remote_id, role, false)
    }

    /// Attaches a remote terminal in read-only [`Role::Watch`] mode over `agent bus run`'s mux
    /// socket with [`Flow::Lossy`].
    pub fn attach_remote_watch(
        &mut self,
        remote_id: &str,
    ) -> Result<RemoteAttachOutcome, RemoteAttachError> {
        self.attach_remote_inner(remote_id, Role::Watch, false)
    }

    /// Same as [`Self::attach_remote`], tagged as a boot-restore attach so a missing `mux.sock`
    /// keeps the panel mounted in `Reconnecting(BusDropped)` and auto-attaches once the bus returns.
    pub fn attach_remote_restored(
        &mut self,
        remote_id: &str,
    ) -> Result<RemoteAttachOutcome, RemoteAttachError> {
        self.attach_remote_inner(remote_id, Role::Attach, true)
    }

    /// Same as [`Self::attach_remote_with_role`], tagged as a boot-restore attach so a missing
    /// `mux.sock` keeps the panel mounted in `Reconnecting(BusDropped)` and auto-attaches once the
    /// bus returns.
    pub fn attach_remote_restored_with_role(
        &mut self,
        remote_id: &str,
        role: Role,
    ) -> Result<RemoteAttachOutcome, RemoteAttachError> {
        self.attach_remote_inner(remote_id, role, true)
    }

    /// Replaces any existing tracked remote session for `remote_id` in place (used when an agent
    /// is resumed/revived via `removed(replaced)` + `spawned` while its panel or `[exited]` card
    /// is still mounted or pending boot restore), queuing a fresh off-thread mux subscribe without
    /// disturbing canvas layout.
    pub fn replace_remote(
        &mut self,
        remote_id: &str,
        restored: bool,
    ) -> Result<RemoteAttachOutcome, RemoteAttachError> {
        self.replace_remote_with_role(remote_id, Role::Attach, restored)
    }

    /// Same as [`Self::replace_remote`], subscribing with an explicit [`Role`] ([`Role::Attach`]
    /// or [`Role::Watch`]). Validates `remote_id`, `role`, and mux availability before touching
    /// any existing live or pending session so a rejected call is side-effect-free.
    pub fn replace_remote_with_role(
        &mut self,
        remote_id: &str,
        role: Role,
        restored: bool,
    ) -> Result<RemoteAttachOutcome, RemoteAttachError> {
        validate_remote_attach_target(remote_id, role)?;
        if self.remote.hub.is_some() {
            if self.remote.mux_tx.is_none() {
                return Err(RemoteAttachError::BridgeUnavailable(
                    "remote mux subscribe worker is unavailable".into(),
                ));
            }
        } else if self.remote_socket_path().is_none() {
            return Err(RemoteAttachError::BridgeUnavailable(
                "remote mux socket is not configured".into(),
            ));
        }
        self.live.remove(remote_id);
        self.remote.pending_attaches.retain(|p| p.id != remote_id);
        self.remote.in_flight_attaches.remove(remote_id);
        self.remote.in_flight_resubs.remove(remote_id);
        self.attach_remote_inner(remote_id, role, restored)
    }

    /// Clears any stale detach marker for extra-namespace terminal `id` (used when an explicit
    /// bus `spawned` event beats `agents` termd publishing `agent-<name>` so `status_follow`
    /// adopts or resumes it in place as soon as the PTY appears). If this extra namespace is still
    /// awaiting its first post-boot connect filter, also allowlists `id` so the newly spawned
    /// agent is never parked detached when the daemon comes up.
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
    ) -> Result<RemoteAttachOutcome, RemoteAttachError> {
        let parsed = validate_remote_attach_target(remote_id, role)?;
        let host = parsed.host();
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
            // Existing entry is a stale `[exited]` card: replace it with a fresh subscribe.
            self.live.remove(remote_id);
        }
        let req = PendingRemoteAttach {
            id: remote_id.to_owned(),
            host: host.to_owned(),
            role,
            restored,
            notified_bus_down: false,
        };
        if self.remote.hub.is_some() {
            self.enqueue_mux_attach(req)?;
            return Ok(RemoteAttachOutcome::Pending);
        }

        if self.remote_socket_path().is_none() {
            return Err(RemoteAttachError::BridgeUnavailable(
                "remote mux socket is not configured".into(),
            ));
        }

        if let Some(existing) = self
            .remote
            .pending_attaches
            .iter_mut()
            .find(|p| p.id == remote_id)
        {
            existing.role = role;
            existing.restored = existing.restored && restored;
            existing.notified_bus_down = false;
        } else {
            self.remote.pending_attaches.push(req);
        }
        self.start_remote_mux_watcher();
        Ok(RemoteAttachOutcome::Pending)
    }

    /// Lists terminals in remote `(host, ns)` (including `"*"` for all served namespaces) through
    /// `agent bus run`'s mux socket. If not yet connected, starts the passive dialer and returns
    /// `BridgeUnavailable` without blocking.
    pub fn list_remote(
        &mut self,
        host: &str,
        ns: &str,
    ) -> Result<Vec<RemoteTermInfo>, RemoteAttachError> {
        let Some(ref hub) = self.remote.hub else {
            self.start_remote_mux_watcher();
            return Err(RemoteAttachError::BridgeUnavailable(
                "agent bus mux socket is not connected".into(),
            ));
        };
        hub.list_remote(host, ns)
            .map_err(RemoteAttachError::from_termd_error)
    }

    /// Wakes every active reconnect watcher, aborts any blocked `dial_for_reconnect` immediately,
    /// and sends a non-blocking stream-0 `probe` to the remote mux socket if connected.
    pub fn probe(&self) {
        self.probe_with_reason(None);
    }

    /// Same as [`Self::probe`], forwarding an optional event reason (`"wake"`, `"network"`,
    /// `"alive"`, or `"retry"`) to the mux socket's stream-0 `probe` op or waking its passive
    /// `SocketWatcher` when the bus is down.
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
        if let Some(ref rhub) = self.remote.hub {
            let _ = rhub.redial();
            rhub.send_probe(reason);
        } else if self.remote_socket_path().is_some()
            && (self.live.values().any(|t| {
                matches!(t.origin, SessionOrigin::Remote { .. })
                    && !t.session.conn_state().is_ended()
            }) || !self.remote.pending_attaches.is_empty())
        {
            self.start_remote_mux_watcher();
        }
    }

    /// Triggers an immediate event-driven retry for terminal `id` (zero timers): if the session
    /// is armed in `pending_live` (waiting on a missed `REPAINT`), requests a fresh `REPAINT`
    /// right away; for remote panels, wakes the passive `mux.sock` dialer when disconnected,
    /// re-subscribes a `Lost` handle (or a boot-restored panel not yet in `live`) off-thread, or
    /// queues a stream-0 `probe`; for local/extra panels, aborts any blocked holder dial via
    /// [`SessionHub::redial`] and wakes the fs reconnect watcher.
    pub fn retry_terminal(&mut self, id: &str) {
        if let Some(tracked) = self.live.get(id) {
            if tracked.session.is_pending_live() {
                tracked.session.send_repaint();
            }
        }
        let origin = self.live.get(id).map(|t| t.origin.clone());
        if let Some(SessionOrigin::Remote {
            host,
            requested_role,
        }) = origin
        {
            let is_lost = self
                .live
                .get(id)
                .is_some_and(|t| t.session.conn_state().is_lost());
            if self.remote.hub.is_none() {
                if let Some(tracked) = self.live.get_mut(id) {
                    if tracked.session.conn_state().is_lost() {
                        let recon = PanelConnState::Reconnecting {
                            reason: ReconnectReason::BusDropped,
                            host: Some(host),
                        };
                        tracked.session.set_conn_state_and_clear(recon);
                    }
                }
                self.start_remote_mux_watcher();
                (self.wake)();
                return;
            }
            if is_lost {
                if let Some(tracked) = self.live.get_mut(id) {
                    let recon = PanelConnState::Reconnecting {
                        reason: ReconnectReason::BusDropped,
                        host: Some(host.clone()),
                    };
                    tracked.session.set_conn_state_and_clear(recon);
                }
                self.enqueue_mux_resub(id.to_owned(), host, requested_role);
                (self.wake)();
                return;
            }
            if let Some(ref rhub) = self.remote.hub {
                let _ = rhub.redial();
                rhub.send_probe(Some("retry"));
            }
            return;
        }
        if origin.is_none() && is_remote_id(id) {
            let role = self
                .remote
                .pending_attaches
                .iter()
                .find(|p| p.id == id)
                .map(|p| p.role)
                .unwrap_or(Role::Attach);
            match self.attach_remote_restored_with_role(id, role) {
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
                if ehub.welcome().has_feature("mux") || ehub.welcome().has_feature("link_state") {
                    ehub.send_probe(Some("retry"));
                }
            }
            if let Ok(guard) = self.extras[idx].watch_wake.lock() {
                if let Some(w) = guard.as_ref() {
                    w.trigger();
                }
            }
            return;
        }
        let _ = self.hub.redial();
        if self.hub.welcome().has_feature("mux") || self.hub.welcome().has_feature("link_state") {
            self.hub.send_probe(Some("retry"));
        }
        if let Ok(guard) = self.watch_wake.lock() {
            if let Some(w) = guard.as_ref() {
                w.trigger();
            }
        }
    }

    /// Drops the local session handle for `id` without sending `kill` to any daemon (used when
    /// dismissing a remote `[exited]` card or `Lost` panel; dropping `TerminalSession` sends
    /// `unsubscribe` on mux/extra handles so the bridge frees its handle, and records primary/extra
    /// detached ids so subsequent `status_follow` ticks never silently re-add the dismissed panel).
    pub fn dismiss(&mut self, id: &str) {
        self.remote.pending_attaches.retain(|p| p.id != id);
        self.remote.in_flight_attaches.remove(id);
        self.remote.in_flight_resubs.remove(id);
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
                } else if !is_remote_id(id) {
                    self.primary_detached_ids.insert(id.to_owned());
                }
                self.external_appeared.remove(id);
            }
        }
    }

    /// Initial display title for `id` when adopted onto the wall: its program's `OSC 0`/`2` title
    /// if non-empty, else `<name>` for a local `rmuxai` `gx-<name>` session from `"agents"`,
    /// `<name>@<host>` for a remote agent `<host>/agents/agent-<name>`, `<terminal>@<host>` for a
    /// remote plain shell `<host>/<ns>/<terminal>`, else `None` (so `Wall` falls back to `id`).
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

    /// If a stopped primary daemon has returned and our passive watcher connected to it, swaps in
    /// the new [`SessionHub`] and returns the sorted list of live terminal ids so the host can
    /// re-adopt them at their saved spots and clear its offline state.
    pub fn take_reconnected(&mut self) -> Option<Vec<String>> {
        let next_hub = self
            .reconnected_hub
            .lock()
            .expect("reconnected_hub mutex poisoned")
            .take()?;
        self.hub = next_hub;
        self.primary_gone = false;
        self.hub.set_theme(self.options.theme.clone());
        let ids = self.list().unwrap_or_default();
        // Any primary session that stayed mounted during `brain_failed` whose terminal did not
        // survive recovery is removed cleanly so the host unmounts it on the next pump.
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

    /// Whether the primary daemon is gone (it left on purpose, or was lost) and none has
    /// been handed over since: a [`Self::spawn`] now could only fail on the dead connection.
    pub fn primary_gone(&self) -> bool {
        self.primary_gone
    }

    /// Starts a fresh `g3d-termd` on the primary target, for a host whose user asked for a
    /// new terminal while the namespace is gone. Returns `Ok(true)` when a daemon is ready
    /// for [`Self::take_reconnected`] (the fresh one, or one the passive watcher had already
    /// found), `Ok(false)` when the primary was never gone.
    ///
    /// Until 2026-11-27 nothing did this: the wall's outage notice said "a new terminal
    /// starts a fresh termd", and a new terminal failed on the dead connection instead.
    ///
    /// Blocks for the daemon's start (tens of milliseconds; the connect options' startup
    /// timeout at most).
    pub fn revive(&mut self) -> Result<bool, String> {
        if !self.primary_gone {
            return Ok(false);
        }
        // Withdraw the passive watcher first: from here on it publishes nothing, so the hub
        // handed over is the one decided below and no second one replaces it later.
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
                    // Keep watching: a daemon someone starts later is still picked up.
                    self.start_passive_reconnect_watcher(false);
                    return Err(format!("could not start a fresh termd: {e}"));
                }
            }
        }
        self.reconnect_socket_absent.store(false, Ordering::Release);
        Ok(true)
    }

    /// Drains terminal ids that appeared externally in the primary or any extra namespace
    /// (discovered via `status_follow` or extra-daemon connect) and are either not yet in
    /// `self.live` or currently holding a dismissible `[exited]` card waiting to be resumed in
    /// place.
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
        // This watch, of however many this target has had: a later epoch means it was
        // withdrawn (`Sessions::revive`), and whatever it finds is not to be published.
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
                        // Withdrawn: `watching` and `wake_slot` now belong to whoever withdrew it.
                        return;
                    }
                    // Arm watches BEFORE dialing so any socket creation or log update racing
                    // with `connect_with` stays queued in the kernel fd and wakes `wait()`.
                    watcher.arm();
                    if let Some(lp) = log_path.as_deref() {
                        log_offset = file_len(lp);
                    }
                    let sock_sig = path_signature(&socket_path);

                    let mut attempt = 0u8;
                    let connect_res = loop {
                        let res =
                            SessionHub::connect_with(&target, opts.clone(), Arc::clone(&wake));
                        match &res {
                            Err(termd_client::Error::Io(io_err))
                                if io_err.kind() == std::io::ErrorKind::ConnectionRefused
                                    && socket_path.exists()
                                    && attempt < 3 =>
                            {
                                // Bridge the microsecond `bind()` -> `listen()` window right after
                                // `IN_CREATE`/`NOTE_WRITE` fires on a freshly bound socket.
                                attempt += 1;
                                thread::yield_now();
                                continue;
                            }
                            _ => break res,
                        }
                    };

                    match connect_res {
                        Ok(new_hub) => {
                            let _ = new_hub.status_follow(Some(500));
                            {
                                // Decided under the slot's lock, which the withdrawer takes
                                // after moving the epoch: either this hub lands before it
                                // looks, or it is dropped here.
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

                    // Wait for a genuine recovery event. When watching the daemon log for
                    // `brain_failed` recovery, ignore unrelated log writes (such as our own
                    // failed connection being logged) so we never spin on daemon log output.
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
                                    // Unrelated log write (or dir noise) while socket stayed the
                                    // same: re-arm and keep sleeping instead of spinning.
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

    /// The ids of the terminals held by the primary daemon and any connected extra namespaces
    /// (excluding terminals the user explicitly dismissed/detached on this wall), sorted.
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

    /// Boot-time terminal list: returns all live primary-namespace terminals plus ONLY those
    /// extra-namespace (`agents`, etc.) terminals whose wall id appears in `saved_ids` (restoring
    /// what was open from saved state instead of adopting every running agent at boot). Any other
    /// extra-namespace terminals already running at boot are seeded into `detached_raw_ids` so
    /// `status_follow` does not flood the canvas, while newly spawned agents after boot appear
    /// automatically via [`Self::take_external_appeared`].
    pub fn list_for_boot(&mut self, saved_ids: &BTreeSet<String>) -> Result<Vec<String>, String> {
        let mut ids: Vec<String> = self
            .primary_list()?
            .into_iter()
            .filter(|id| !self.primary_detached_ids.contains(id))
            .collect();
        for extra in &mut self.extras {
            let Some(ref ehub) = extra.hub else {
                // Extra daemon wasn't reachable at boot (e.g. mid-upgrade or stopped): defer the
                // saved-only boot filter until its first successful connect so pre-existing
                // unsaved agents never flood the canvas when it comes up.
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

    /// The ids of the terminals this `Sessions` instance is currently drawing.
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.live.keys().map(String::as_str)
    }

    /// Adopts terminal `id`: primary terminals join as size owner (`Role::Own`), while
    /// extra-namespace terminals (`agents`, etc.) join as [`Role::Attach`] + [`Flow::Lossy`] so
    /// the wall never steals an agent's PTY size or blocks its output. Returns its `(cols, rows)`.
    pub fn adopt(&mut self, id: &str) -> Result<(u16, u16), String> {
        self.external_appeared.remove(id);
        self.primary_detached_ids.remove(id);
        if let Some((idx, raw_id)) = self.resolve_extra_id(id) {
            self.extras[idx].detached_raw_ids.remove(&raw_id);
            let ns_name = self.extras[idx].name.clone();
            let Some(ref ehub) = self.extras[idx].hub else {
                return Err(format!("extra termd namespace `{ns_name}` is not running"));
            };
            let session = ehub
                .attach_with_options(&Subscribe {
                    flow: Some(Flow::Lossy),
                    ..Subscribe::raw(&raw_id, Role::Attach)
                })
                .map_err(|e| format!("termd ({ns_name}) subscribe {raw_id}: {e}"))?;
            if ns_name == "agents" {
                session.set_dismissible_on_close(true);
            }
            let dims = (session.screen().cols, session.screen().rows);
            let mut next = TrackedSession::new(session, SessionOrigin::Extra { idx, raw_id });
            if let Some(prev) = self.live.get(id) {
                next.reported_conn_state = prev.reported_conn_state.clone();
                next.reported_role = prev.reported_role;
                next.reported_owner = prev.reported_owner.clone();
                next.reported_writer = prev.reported_writer.clone();
            }
            self.live.insert(id.to_owned(), next);
            return Ok(dims);
        }

        let session = self
            .hub
            .attach_owner(id, None)
            .map_err(|e| format!("termd subscribe {id}: {e}"))?;
        let dims = (session.screen().cols, session.screen().rows);
        let mut next = TrackedSession::new(session, SessionOrigin::Primary);
        if let Some(prev) = self.live.get(id) {
            // Preserve previously reported connection state/role when re-adopting a panel that
            // stayed mounted (e.g. across `brain_failed` recovery) so the next `pump()` emits
            // `News::ConnState` returning to `Live`.
            next.reported_conn_state = prev.reported_conn_state.clone();
            next.reported_role = prev.reported_role;
            next.reported_owner = prev.reported_owner.clone();
            next.reported_writer = prev.reported_writer.clone();
        }
        self.live.insert(id.to_owned(), next);
        Ok(dims)
    }

    /// Re-attaches an extra-namespace terminal `id` (such as `gx-<name>` when a user picks a
    /// closed agent from the sidebar or palette), clearing its raw id from `detached_raw_ids` and
    /// adopting it with [`Role::Attach`] and [`Flow::Lossy`]. Returns its `(cols, rows)`.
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

    /// Starts a terminal (the account's login shell when `argv` is `None`) in the primary
    /// namespace under the first free `tN` id, pipelining `create` and `subscribe` in one socket
    /// write, and adopts it as size owner. Returns `(id, cols, rows)`.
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

    /// Latest swapped-in [`Screen`] of terminal `id`, held directly on the window thread with zero
    /// locking until the next [`Self::pump`].
    pub fn screen(&self, id: &str) -> Option<&Screen> {
        self.live.get(id).map(|t| t.session.screen())
    }

    /// Stream selection text of a cell range of terminal `id` (`col` in `0..=cols`, end-exclusive).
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

    /// `OSC 8` hyperlink URI at `(col, row)` (`0`-based) on terminal `id`, if the cell carries one.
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

    /// Drains unread bell counts across every live terminal, returning `(id, count)` for each
    /// terminal that rang at least once since the last drain.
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

    /// Swaps in any coalesced screens published by session worker threads since the last call and
    /// collects [`News`] for the wall. Never parses VT bytes on the window thread.
    ///
    /// The returned `bool` is `true` iff at least one terminal's [`Screen`] changed.
    pub fn pump(&mut self) -> (bool, Vec<News>) {
        let mut news = std::mem::take(&mut self.pending_news);
        for id in self.detached_ended.drain(..) {
            news.push(News::Ended { id });
        }
        let mut daemon_gone: Option<(Option<String>, String)> = None;
        let mut latest_status: Option<serde_json::Value> = None;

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
        // After the status document, as on the wire: a namespace that leaves says so in its
        // last document (`daemon.exiting`) and then closes, and the host reads the close by
        // what that document said. Until 2026-11-27 the close was handed over first.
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

        let mut extra_gone: Vec<(usize, Option<String>, String)> = Vec::new();
        for idx in 0..self.extras.len() {
            let arrived_hub = self.extras[idx]
                .reconnected_hub
                .lock()
                .expect("reconnected_hub mutex poisoned")
                .take();
            if let Some(new_hub) = arrived_hub {
                log::info!("extra termd ({}) connected", self.extras[idx].name);
                let alive_terms = new_hub.list().ok();
                self.extras[idx].hub = Some(new_hub);
                if let Some(terms) = alive_terms {
                    let boot_saved = self.extras[idx].boot_saved_wall_ids.take();
                    let alive_raw: BTreeSet<String> = terms.iter().map(|t| t.id.clone()).collect();
                    self.extras[idx]
                        .detached_raw_ids
                        .retain(|r| alive_raw.contains(r));
                    let ns_name = self.extras[idx].name.clone();
                    // Re-subscribe any preserved extra panels (e.g. across `brain_failed`) that
                    // survived recovery; drop any that disappeared while the brain was down.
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
                                                // screen cleared on transition to Ended card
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
                            // Local agent exited while `agents` termd was down: keep it mounted
                            // as a dismissible `[exited]` card until cleanup or explicit Dismiss.
                            let ended = PanelConnState::Ended {
                                exit: None,
                                ended_at_ms: Some(epoch_now_ms()),
                                ended_at_approx: true,
                                dismissible: true,
                            };
                            if let Some(tracked) = self.live.get_mut(&wid) {
                                if !tracked.session.conn_state().is_ended() {
                                    let _ = tracked.session.set_conn_state_and_clear(ended.clone());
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
                                            // Agent resumed/revived with the same `agent-<name>`
                                            // id while its `[exited]` card was mounted: clear any
                                            // stale detach mark and swap back to Live in place.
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

        let mut any_screen_changed = false;
        let mut closed_ids = Vec::new();
        let mut resub_for_repaint: Vec<String> = Vec::new();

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

            let role = tracked.session.role();
            let role_seq = tracked.session.role_seq();
            let role_reason = tracked.session.role_reason().map(str::to_owned);
            if role != tracked.reported_role
                || (role_reason.is_some() && role_seq != tracked.reported_role_seq)
            {
                tracked.reported_role = role;
                tracked.reported_role_seq = role_seq;
                news.push(News::Role {
                    id: id.clone(),
                    role,
                    owner: tracked.session.owner().map(|o| o.client.clone()),
                    reason: role_reason,
                });
            } else {
                tracked.reported_role_seq = role_seq;
            }

            if tracked.session.owner() != tracked.reported_owner.as_ref() {
                tracked.reported_owner = tracked.session.owner().cloned();
                news.push(News::Owner {
                    id: id.clone(),
                    owner: tracked.reported_owner.clone(),
                });
            }

            if tracked.session.last_writer() != tracked.reported_writer.as_ref() {
                tracked.reported_writer = tracked.session.last_writer().cloned();
                news.push(News::Writer {
                    id: id.clone(),
                    writer: tracked.reported_writer.clone(),
                });
            }

            if tracked.session.take_needs_resubscribe()
                && !tracked.session.is_closed()
                && !tracked.session.conn_state().is_ended()
            {
                resub_for_repaint.push(id.clone());
            }

            if !pumped {
                continue;
            }

            let dims = (tracked.session.screen().cols, tracked.session.screen().rows);
            if dims != tracked.reported_size {
                tracked.reported_size = dims;
                news.push(News::Resized {
                    id: id.clone(),
                    cols: dims.0,
                    rows: dims.1,
                });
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

            if tracked.session.osc_title() != tracked.reported_osc_title {
                tracked
                    .reported_osc_title
                    .clone_from(&tracked.session.osc_title().to_owned());
                news.push(News::Title {
                    id: id.clone(),
                    title: tracked.reported_osc_title.clone(),
                });
            }

            let modes = tracked.session.modes();
            if modes != tracked.reported_modes {
                tracked.reported_modes = modes;
                news.push(News::Modes {
                    id: id.clone(),
                    modes,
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

        for id in resub_for_repaint {
            if self.resubscribe_after_repaint_refusal(&id, &mut news) {
                any_screen_changed = true;
            }
        }

        // Drain completed off-thread mux subscribe / re-subscribe outcomes from the active mux hub.
        let sub_outcomes: Vec<(u64, MuxSubOutcome)> = self
            .remote
            .sub_outcomes
            .lock()
            .expect("sub_outcomes mutex poisoned")
            .drain(..)
            .collect();
        for (gen, outcome) in sub_outcomes {
            if gen != self.remote.hub_gen {
                continue;
            }
            let req = outcome.req;
            match req.kind {
                MuxSubKind::Attach { restored } => {
                    let Some(in_flight) = self.remote.in_flight_attaches.remove(&req.id) else {
                        // Dismissed/cancelled while subscribe was in flight: drop `session` cleanly.
                        continue;
                    };
                    let restored = in_flight.restored && restored;
                    match outcome.result {
                        Ok(mut session) => {
                            if session.pump() {
                                any_screen_changed = true;
                            }
                            let cols = session.screen().cols;
                            let rows = session.screen().rows;
                            let conn_state = session.conn_state().clone();
                            let role = session.role();
                            let mut tracked = TrackedSession::new(
                                session,
                                SessionOrigin::Remote {
                                    host: req.host,
                                    requested_role: req.role,
                                },
                            );
                            let early_title = (!tracked.session.osc_title().is_empty())
                                .then(|| tracked.session.osc_title().to_owned());
                            if let Some(ref title) = early_title {
                                tracked.reported_osc_title = title.clone();
                            }
                            let initial_fill = tracked.session.take_fill_delta();
                            self.live.insert(req.id.clone(), tracked);
                            news.push(News::RemoteAttached {
                                id: req.id.clone(),
                                cols,
                                rows,
                                conn_state,
                                role,
                                restored,
                            });
                            if let Some(delta) = initial_fill {
                                news.push(News::Filled {
                                    id: req.id.clone(),
                                    resized: delta.resized,
                                    scrolled_top: delta.scrolled_top,
                                    within_margins: delta.within_margins,
                                    rewritten_cols: delta.rewritten_cols,
                                    vt_errors: delta.vt_errors,
                                });
                            }
                            if let Some(title) = early_title {
                                news.push(News::Title { id: req.id, title });
                            }
                        }
                        Err(err) => {
                            news.push(News::RemoteAttachFailed {
                                id: req.id,
                                error: RemoteAttachError::from_termd_error(err),
                                restored,
                            });
                        }
                    }
                }
                MuxSubKind::Resubscribe => {
                    self.remote.in_flight_resubs.remove(&req.id);
                    if !self.live.contains_key(&req.id) {
                        // Dismissed while re-subscribe was in flight: drop cleanly.
                        continue;
                    }
                    match outcome.result {
                        Ok(mut new_session) => {
                            if new_session.pump() {
                                any_screen_changed = true;
                            }
                            let prev = self.live.remove(&req.id).map(|t| {
                                (
                                    t.reported_conn_state.clone(),
                                    t.reported_role,
                                    t.reported_owner.clone(),
                                    t.reported_writer.clone(),
                                    t.reported_size,
                                    t.reported_osc_title.clone(),
                                    t.session.cached_lease().cloned(),
                                    t.session.is_visible(),
                                    t.session.is_repaint_unsupported(),
                                )
                            });
                            let mut next = TrackedSession::new(
                                new_session,
                                SessionOrigin::Remote {
                                    host: req.host,
                                    requested_role: req.role,
                                },
                            );
                            if let Some((
                                prev_state,
                                prev_role,
                                prev_owner,
                                prev_writer,
                                prev_size,
                                prev_title,
                                prev_lease,
                                prev_visible,
                                prev_repaint_unsupported,
                            )) = prev
                            {
                                let next_size =
                                    (next.session.screen().cols, next.session.screen().rows);
                                if next_size != prev_size && next.session.conn_state().is_live() {
                                    next.reported_size = next_size;
                                    news.push(News::Resized {
                                        id: req.id.clone(),
                                        cols: next_size.0,
                                        rows: next_size.1,
                                    });
                                } else {
                                    next.reported_size = prev_size;
                                }
                                if prev_repaint_unsupported {
                                    next.session.mark_repaint_unsupported();
                                }
                                if !prev_visible {
                                    next.session.set_visible(false);
                                } else if let Some(lease) = prev_lease {
                                    // Hand recall to the worker thread via `SessionInbox` so it is
                                    // evaluated atomically against `visible`, `conn_state`, and
                                    // `pending_live` (never missing `EVENT link live`).
                                    next.session.arm_lease_recall(lease);
                                }
                                if next.session.conn_state() != &prev_state {
                                    let next_state = next.session.conn_state().clone();
                                    next.reported_conn_state = next_state.clone();
                                    news.push(News::ConnState {
                                        id: req.id.clone(),
                                        state: next_state,
                                    });
                                } else {
                                    next.reported_conn_state = prev_state;
                                }
                                let next_role = next.session.role();
                                let next_role_seq = next.session.role_seq();
                                let next_role_reason =
                                    next.session.role_reason().map(str::to_owned);
                                if next_role != prev_role || next_role_reason.is_some() {
                                    next.reported_role = next_role;
                                    next.reported_role_seq = next_role_seq;
                                    news.push(News::Role {
                                        id: req.id.clone(),
                                        role: next_role,
                                        owner: next.session.owner().map(|o| o.client.clone()),
                                        reason: next_role_reason,
                                    });
                                } else {
                                    next.reported_role = prev_role;
                                    next.reported_role_seq = next_role_seq;
                                }
                                if let Some(delta) = next.session.take_fill_delta() {
                                    news.push(News::Filled {
                                        id: req.id.clone(),
                                        resized: delta.resized,
                                        scrolled_top: delta.scrolled_top,
                                        within_margins: delta.within_margins,
                                        rewritten_cols: delta.rewritten_cols,
                                        vt_errors: delta.vt_errors,
                                    });
                                }
                                if next.session.owner() != prev_owner.as_ref() {
                                    let next_owner = next.session.owner().cloned();
                                    next.reported_owner = next_owner.clone();
                                    news.push(News::Owner {
                                        id: req.id.clone(),
                                        owner: next_owner,
                                    });
                                } else {
                                    next.reported_owner = prev_owner;
                                }
                                if next.session.last_writer() != prev_writer.as_ref() {
                                    let next_writer = next.session.last_writer().cloned();
                                    next.reported_writer = next_writer.clone();
                                    news.push(News::Writer {
                                        id: req.id.clone(),
                                        writer: next_writer,
                                    });
                                } else {
                                    next.reported_writer = prev_writer;
                                }
                                let next_title = next.session.osc_title().to_owned();
                                if !next_title.is_empty() && next_title != prev_title {
                                    next.reported_osc_title = next_title.clone();
                                    news.push(News::Title {
                                        id: req.id.clone(),
                                        title: next_title,
                                    });
                                } else {
                                    next.reported_osc_title = prev_title;
                                }
                            }
                            self.live.insert(req.id, next);
                        }
                        Err(err) if err.is_code(code::NO_TERMINAL) => {
                            let ended = PanelConnState::Ended {
                                exit: None,
                                ended_at_ms: Some(epoch_now_ms()),
                                ended_at_approx: true,
                                dismissible: true,
                            };
                            if let Some(tracked) = self.live.get_mut(&req.id) {
                                if tracked.session.set_conn_state_and_clear(ended.clone()) {
                                    any_screen_changed = true;
                                }
                                if tracked.reported_conn_state != ended {
                                    tracked.reported_conn_state = ended.clone();
                                    news.push(News::ConnState {
                                        id: req.id,
                                        state: ended,
                                    });
                                }
                            }
                        }
                        Err(err) => {
                            let reason = match err.code() {
                                Some(code::REFUSED) => LostReason::Refused,
                                Some(code::BRAIN_FAILED) => LostReason::BrainFailed,
                                Some(code::NAMESPACE_RESET) => LostReason::NamespaceReset,
                                _ => LostReason::BridgeFailed,
                            };
                            let lost = PanelConnState::Lost {
                                reason,
                                host: Some(req.host),
                                detail: err.to_string(),
                            };
                            if let Some(tracked) = self.live.get_mut(&req.id) {
                                if tracked.session.set_conn_state_and_clear(lost.clone()) {
                                    any_screen_changed = true;
                                }
                                if tracked.reported_conn_state != lost {
                                    tracked.reported_conn_state = lost.clone();
                                    news.push(News::ConnState {
                                        id: req.id,
                                        state: lost,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }

        // Complete any passive `term-mux-watch` connect/reconnect to `agent bus run`'s `mux.sock`:
        // install the hub + off-thread subscribe worker, enqueue re-subscribes for non-ended remote
        // panels (keeping `[exited]` cards untouched), and enqueue any queued attaches.
        let arrived_mux = self
            .remote
            .reconnected_hub
            .lock()
            .expect("reconnected_hub mutex poisoned")
            .take();
        if let Some(new_hub) = arrived_mux {
            self.remote.seen_dial_fail_gen = self.remote.dial_fail_gen.load(Ordering::Acquire);
            self.install_remote_hub(new_hub);
            let to_resub: Vec<(String, String, Role)> = self
                .live
                .iter()
                .filter_map(|(id, t)| match &t.origin {
                    SessionOrigin::Remote {
                        host,
                        requested_role,
                    } if !t.session.conn_state().is_ended() => {
                        Some((id.clone(), host.clone(), *requested_role))
                    }
                    _ => None,
                })
                .collect();
            for (id, host, requested_role) in to_resub {
                self.enqueue_mux_resub(id, host, requested_role);
            }

            let pending = std::mem::take(&mut self.remote.pending_attaches);
            for req in pending {
                if let Some(tracked) = self.live.get(&req.id) {
                    let s = tracked.session.screen();
                    news.push(News::RemoteAttached {
                        id: req.id,
                        cols: s.cols,
                        rows: s.rows,
                        conn_state: tracked.session.conn_state().clone(),
                        role: tracked.session.role(),
                        restored: req.restored,
                    });
                    continue;
                }
                let req_id = req.id.clone();
                let restored = req.restored;
                if let Err(error) = self.enqueue_mux_attach(req) {
                    news.push(News::RemoteAttachFailed {
                        id: req_id,
                        error,
                        restored,
                    });
                }
            }
        } else if self.remote.hub.is_none() {
            // If `mux.sock` dial just saw the bus absent/down, notify newly queued attaches:
            // restored panels stay queued in `pending_attaches` so they auto-attach once
            // `SocketWatcher` sees `mux.sock` appear, while fresh non-restored attaches report
            // `BridgeUnavailable` so the host can run an unlinked fallback or show Reconnecting.
            let fail_gen = self.remote.dial_fail_gen.load(Ordering::Acquire);
            if fail_gen != self.remote.seen_dial_fail_gen {
                self.remote.seen_dial_fail_gen = fail_gen;
                let err = self
                    .remote
                    .last_dial_error
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .unwrap_or_else(|| {
                        RemoteAttachError::BridgeUnavailable("agent bus is not running".into())
                    });
                let mut keep = Vec::new();
                for mut req in std::mem::take(&mut self.remote.pending_attaches) {
                    if req.restored {
                        if !req.notified_bus_down {
                            req.notified_bus_down = true;
                            news.push(News::RemoteAttachFailed {
                                id: req.id.clone(),
                                error: err.clone(),
                                restored: true,
                            });
                        }
                        keep.push(req);
                    } else {
                        news.push(News::RemoteAttachFailed {
                            id: req.id,
                            error: err.clone(),
                            restored: false,
                        });
                    }
                }
                self.remote.pending_attaches = keep;
            }
        }

        // Poll mux connection lifecycle: EOF on `mux.sock` (bus restart/install or write timeout)
        // clears every non-ended remote panel into `Reconnecting(BusDropped)` (preserving `[exited]`
        // cards) and passively watches `mux.sock`'s dir via `SocketWatcher` until it reappears.
        let mut remote_mux_gone: Option<String> = None;
        if let Some(ref rhub) = self.remote.hub {
            for ev in rhub.poll_daemon_events() {
                if let DaemonEvent::Gone { message, .. } = ev {
                    remote_mux_gone = Some(message);
                }
            }
        }
        if let Some(msg) = remote_mux_gone {
            log::info!("remote mux socket dropped ({msg}); watching for bus reconnect");
            self.remote.hub_gen = self.remote.hub_gen.wrapping_add(1);
            self.remote.mux_tx = None;
            if let Some(prev) = self.remote.hub.take() {
                prev.shutdown();
            }
            self.remote.in_flight_resubs.clear();
            let in_flight: Vec<PendingRemoteAttach> =
                std::mem::take(&mut self.remote.in_flight_attaches)
                    .into_values()
                    .collect();
            for mut req in in_flight {
                req.notified_bus_down = false;
                if !self.remote.pending_attaches.iter().any(|p| p.id == req.id) {
                    self.remote.pending_attaches.push(req);
                }
            }
            let mut has_live_remote = false;
            for (id, tracked) in &mut self.live {
                let SessionOrigin::Remote { ref host, .. } = tracked.origin else {
                    continue;
                };
                if tracked.session.conn_state().is_ended() {
                    continue;
                }
                has_live_remote = true;
                let recon = PanelConnState::Reconnecting {
                    reason: ReconnectReason::BusDropped,
                    host: Some(host.clone()),
                };
                if tracked.session.set_conn_state_and_clear(recon.clone()) {
                    any_screen_changed = true;
                }
                if tracked.reported_conn_state != recon {
                    tracked.reported_conn_state = recon.clone();
                    news.push(News::ConnState {
                        id: id.clone(),
                        state: recon,
                    });
                }
            }
            if has_live_remote || !self.remote.pending_attaches.is_empty() {
                self.start_remote_mux_watcher();
            }
        }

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
                // Non-`brain_failed` stop of `agents` extra-ns termd: keep mounted agent panels
                // as cleared dismissible `[exited]` cards until explicit cleanup, user Dismiss,
                // or `agents` termd returning with those sessions alive.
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

        if let Some((gone_code, gone_msg)) = daemon_gone {
            if gone_code.as_deref() == Some(code::BRAIN_FAILED) {
                // `brain_failed`: the holder is still alive with every shell frozen in its kernel
                // PTY. Keep primary panels mounted with cleared cell grids in `Lost(BrainFailed)`
                // and watch for rescue/recovery without unmounting them.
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
                // Any remaining primary-namespace sessions whose socket dropped at EOF before
                // `EVENT closed` arrived belong to the dead primary daemon: unmount them cleanly
                // (preserving their saved spots in `WallStore`, while leaving extra-namespace and
                // remote sessions intact) and watch the socket directory for a daemon returning on
                // `target`.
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
                // Wire order: a namespace ends its terminals, then says it is leaving, then
                // closes. A terminal's own end reaches this pump through its session's worker
                // thread, the document and the close through the hub, so when all three land
                // in one pump the end could be handed over last (seen 2026-11-27 against a
                // daemon whose stop tells its connections at once; the one before it took
                // 200 ms, which hid this). Every end goes first.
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

    /// Ends a primary-namespace terminal `id` (and its process tree) in `g3d-termd`, or — when
    /// `id` belongs to an extra namespace (`agents`, etc.) or a remote host over the mux bridge —
    /// detaches/unsubscribes the wall's viewer handle without killing the running process.
    pub fn kill(&mut self, id: &str) {
        self.remote.pending_attaches.retain(|p| p.id != id);
        self.remote.in_flight_attaches.remove(id);
        self.remote.in_flight_resubs.remove(id);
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
        } else if is_remote_id(id) {
            self.external_appeared.remove(id);
            return;
        }
        self.hub.send_kill(id);
    }

    /// Requests terminal `id` to resize to `cols` by `rows` on behalf of passive/owner layout
    /// (`take = false`); non-owner (`Attach`/`Watch`) panels are ignored so passive layout never
    /// steals PTY ownership.
    pub fn resize(&mut self, id: &str, cols: u16, rows: u16) {
        self.resize_with_take(id, cols, rows, false);
    }

    /// Requests terminal `id` to resize to `cols` by `rows`; the new size arrives as
    /// [`News::Resized`].
    ///
    /// - Local/extra `Role::Own`: sends `resize` directly.
    /// - Local/extra `Role::Attach`: sends `take` followed by `resize` ONLY when `take == true`
    ///   (an explicit user resize); passive resizes (`take == false`) are dropped even if
    ///   `wall-core` and `term-session` roles momentarily disagree.
    /// - Remote mux handles (Phase 1 `take`/`resize` unsupported): ignored on passive resizes;
    ///   surfaces one deduplicated user notice on explicit user resize (`take == true`).
    /// - `Role::Watch`: always ignored.
    pub fn resize_with_take(&mut self, id: &str, cols: u16, rows: u16, take: bool) {
        let Some(tracked) = self.live.get(id) else {
            return;
        };
        if matches!(tracked.origin, SessionOrigin::Remote { .. }) {
            let remote_supports_take = self
                .remote
                .hub
                .as_ref()
                .is_some_and(|h| h.welcome().has_feature("release"));
            if !remote_supports_take {
                if take {
                    let already_queued = self
                        .pending_news
                        .iter()
                        .any(|n| matches!(n, News::Notice { id: nid, .. } if nid == id));
                    if !already_queued {
                        self.pending_news.push(News::Notice {
                            id: id.to_owned(),
                            message: "remote resize is not supported yet".to_owned(),
                        });
                        (self.wake)();
                    }
                }
                return;
            }
        }
        match tracked.session.role() {
            Role::Own => tracked.session.send_resize(cols, rows),
            Role::Attach if take => tracked.session.send_take_and_resize(cols, rows),
            Role::Attach | Role::Watch => {}
        }
    }

    /// Sends a W3C-mapped [`TerminalKey`] to `id` (encoded by `g3d-termd` for the program's active
    /// key modes).
    pub fn key(&mut self, id: &str, k: &TerminalKey) {
        let Some(tracked) = self.live.get(id) else {
            return;
        };
        let key = Key {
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

    /// Pastes `text` into terminal `id` (bracketed if the program requested DECSET 2004, streamed
    /// in chunks on a background worker so large pastes never stall the window thread).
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
    /// On the primary screen this moves this subscriber's scrollback `view` in `g3d-termd` (and a
    /// zero delta jumps back to live output, bridging `wall.agent.jump <id> live`); on the
    /// alternate screen there is no scrollback, so wheel notches at `(col, row)` are sent to the
    /// program instead.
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
            for _ in 0..lines.unsigned_abs().min(64) {
                tracked.session.send_mouse(Mouse {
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

    /// Returns terminal `id`'s scrollback view immediately to live (`View::Live`, offset 0,
    /// `at_bottom = true`). No-op while the terminal is ended or showing the alternate screen.
    pub fn scroll_live(&mut self, id: &str) {
        let Some(tracked) = self.live.get(id) else {
            return;
        };
        if tracked.session.is_ended() || tracked.session.modes().alt_screen {
            return;
        }
        tracked.session.send_view(View::Live);
    }

    /// Alias for [`Self::scroll_live`] (`offset = 0`, `at_bottom = true`).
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

    /// Updates `bold_is_bright` on the active [`glyph_vt::Theme`] for every live terminal,
    /// future spawns/adoptions, and future reconnects, triggering an immediate re-fill and repaint.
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
        if let Some(hub) = &self.remote.hub {
            hub.set_theme(theme.clone());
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

fn validate_remote_attach_target(
    remote_id: &str,
    role: Role,
) -> Result<RemoteId<'_>, RemoteAttachError> {
    if role == Role::Own {
        return Err(RemoteAttachError::BadRequest(
            "remote mux subscribe only accepts Attach or Watch (call take after attaching to own)"
                .into(),
        ));
    }
    parse_remote_id(remote_id).ok_or_else(|| {
        RemoteAttachError::BadRequest(format!(
            "invalid remote terminal id '{remote_id}' (expected <host>/<ns>/<terminal> or <name>@<host>)"
        ))
    })
}

fn default_title_for_remote_id(id: &str) -> Option<String> {
    match parse_remote_id(id)? {
        RemoteId::Agent { name, host } => Some(format!("{name}@{host}")),
        RemoteId::Terminal { host, ns, terminal } => {
            if ns == "agents" {
                if let Some(agent_name) = terminal.strip_prefix("agent-").filter(|s| !s.is_empty())
                {
                    return Some(format!("{agent_name}@{host}"));
                }
            }
            Some(format!("{terminal}@{host}"))
        }
    }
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
fn path_signature(path: &std::path::Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let m = std::fs::metadata(path).ok()?;
    Some((m.dev(), m.ino()))
}

#[cfg(not(unix))]
fn path_signature(path: &std::path::Path) -> Option<(u64, u64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), 0))
}

/// Inspects bytes appended to `log_path` since `prev_offset`, returning `(saw_recovery, new_offset)`.
/// Only a line indicating a brain restart/rescue wakes the `brain_failed` reconnect watcher,
/// avoiding self-triggered hot loops when the daemon logs a rejected dial.
fn log_grew_with_brain_recovery(path: &std::path::Path, prev_offset: u64) -> (bool, u64) {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let Ok(mut file) = std::fs::File::open(path) else {
        return (false, 0);
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len == prev_offset {
        return (false, len);
    }
    // Truncated/rotated log: scan from 0 (bounded to 64 KiB).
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

/// Matches the holder's positive brain-ready / restart log lines from `g3d-hold` (`brain started:`,
/// `holder serving`, `the candidate is ready`), deliberately rejecting failure lines such as
/// `rescue FAILED`, `upgrade FAILED`, or `brain CRASHED`.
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
