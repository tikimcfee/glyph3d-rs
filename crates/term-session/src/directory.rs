//! The terminal directory: the one owner of an app's `g3d-termd` connections.
//!
//! g3d-termd owns terminals. A [`TerminalDirectory`] holds one [`SessionHub`] per namespace
//! ([`Target`]: local, test directory, or remote through the bus's `stream.sock`) and publishes
//! what each namespace holds as an immutable [`Snapshot`]:
//!
//! - Each namespace's list comes from one `terminals_follow` subscription: its snapshot replaces
//!   the list and later events edit it in order. Every published change raises `version` by one.
//! - One controller thread per namespace connects, follows and reconnects; nothing else redials.
//!   It sleeps on a [`SocketWatcher`] over the socket it dials, and a remote namespace is also
//!   nudged when the bus reports its host (or the bus itself) up, or its host serves it again.
//!   One whose reconnect finds a different daemon instance dials that one at once.
//! - Connecting, following, attaching and spawning run on directory threads. Results come back
//!   through the snapshot or [`TerminalDirectory::take_done`], after the app's `wake`.
//! - [`TerminalDirectory::refresh`] asks each live namespace for a fresh follow snapshot (termd's
//!   feed carries no title changes); it replaces the list through the same ordered path.
//! - Dropping the directory closes its connections and wakes its threads; it waits on nothing
//!   remote. A dial already under way ends on its own handshake bound and drops what it got.

use local_sock::sync::Locked;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::PoisonError;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread;

use termd_client::{
    namespace_left, Capture, CaptureReply, Error, Role, Target, TermInfo, Termd, TerminalsFollow,
    TerminalsFollowEvent, WelcomeExt,
};

use crate::bus_links::{path_signature, BusLinkEvent, BusLinkWatcher};
use crate::fs_watch::{SocketWatcher, WatchEvent, WatchWake};
use crate::hub::{DaemonState, HubOptions, SessionHub, SpawnOptions};
use crate::session::TerminalSession;

/// What one namespace holds, as far as the directory knows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NsState {
    /// Watched, and the first connection attempt has not finished.
    Connecting,
    /// Connected and following: the namespace's terminals, sorted by id (possibly none).
    Live(Vec<TermInfo>),
    /// Not connected, and why. Holds no terminals: a down namespace's are unknown.
    Down(String),
}

/// An immutable view of every watched namespace.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// Rises by one with every published change.
    pub version: u64,
    pub namespaces: BTreeMap<Target, NsState>,
}

/// Names one [`TerminalDirectory::spawn`], [`TerminalDirectory::attach`] or
/// [`TerminalDirectory::capture`] request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ticket(pub u64);

/// A finished spawn or attach.
pub struct Done {
    pub ticket: Ticket,
    pub target: Target,
    pub result: Result<TerminalSession, String>,
}

/// A finished kill or stop: `Ok` once termd accepted it (the list changes when termd reports
/// the terminals closed), `Err` with why it refused.
pub struct Acked {
    pub ticket: Ticket,
    pub target: Target,
    pub result: Result<(), String>,
}

/// A finished capture.
pub struct Captured {
    pub ticket: Ticket,
    pub target: Target,
    pub result: Result<CaptureReply, String>,
}

/// The one owner of an app's termd connections (see the module docs).
pub struct TerminalDirectory {
    shared: Arc<Shared>,
}

struct Shared {
    options: HubOptions,
    wake: Arc<dyn Fn() + Send + Sync>,
    state: Mutex<State>,
    changed: Condvar,
    snapshot_version: AtomicU64,
    has_done: AtomicBool,
    has_acked: AtomicBool,
    has_captured: AtomicBool,
}

#[derive(Default)]
struct State {
    closed: bool,
    suspended: bool,
    snapshot: Arc<Snapshot>,
    places: BTreeMap<Target, Place>,
    links: BTreeMap<PathBuf, BusLinkWatcher>,
    done: Vec<Done>,
    captured: Vec<Captured>,
    acked: Vec<Acked>,
    next_ticket: u64,
    /// The last [`Place::generation`] handed out.
    next_generation: u64,
    /// Ends the local group discovery thread when dropped.
    groups_watch: Option<WatchWake>,
}

/// The directory's side of one namespace. `hub` is `Some` exactly while the namespace is `Live`.
#[derive(Default)]
struct Place {
    /// Which `watch` made this place; its controller passes it back, so a controller of an
    /// earlier place under the same key (a group that ended and came back) changes nothing.
    generation: u64,
    hub: Option<SessionHub>,
    /// Counts connections, so a refresh finishing late cannot touch a newer one.
    conn: u64,
    /// Pure sans-IO namespace list and label state mirrored into [`Snapshot::namespaces`].
    list: NamespaceList,
    refresh: Refresh,
    /// A refresh's new follow and its pre-RPC sequence watermark, for the controller to take
    /// over when the old feed ends.
    handoff: Option<(TerminalsFollow, u64)>,
    /// Wakes the namespace's controller (`None`: it has none, its target cannot be watched).
    nudge: Option<WatchWake>,
    start_wanted: bool,
    /// Connection attempts are numbered as they begin; `attempt_done` is the number of the
    /// last one that finished (went live or down). A start still waiting for its daemon to bind
    /// has not finished.
    attempts_begun: u64,
    attempt_done: u64,
    /// Asked for by name ([`TerminalDirectory::watch`]), so it stays when its daemon ends,
    /// until [`TerminalDirectory::release`]. A group only found by discovery leaves with it.
    pinned: bool,
    /// Discovery lists it now (its socket is in the local scan, or its host serves it).
    found: bool,
}

/// A `Relabel` (or accepted local `set_label`) received before the terminal was present in
/// `NsState::Live(terms)` (either because the namespace was still `Connecting` or because the
/// terminal's `Created` / `Snapshot` had not arrived yet).
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingRelabel {
    handle: Option<u32>,
    label: String,
    seq: u64,
}

/// A local `TerminalDirectory::set_label` RPC currently in flight on this connection.
#[derive(Clone, Debug, PartialEq, Eq)]
struct InFlightLabel {
    id: String,
    label: String,
    observed_on_feed: bool,
}

/// Pure sans-IO state machine for one watched namespace's terminal list and labels.
///
/// Mirrors the namespace's [`NsState`] (`Connecting` / `Live` / `Down`) and reconciles
/// follow-feed edits (`Replace`, `Upsert`, `Relabel`, `Remove`) with locally queued `set_label`
/// replies and connection/generation transitions without performing any I/O.
#[derive(Clone, Debug)]
struct NamespaceList {
    state: NsState,
    /// Active live connection number (`0` while initially `Connecting`).
    conn: u64,
    /// Monotonic sequence bumped on every label update (`Relabel` or accepted `set_label`).
    seq: u64,
    /// For terminals currently in `NsState::Live(terms)`, the `seq` at which their label was
    /// last updated by a `Relabel` or accepted `set_label`.
    label_seq: BTreeMap<String, u64>,
    /// Labels received while `Connecting` or before the terminal appeared in `terms`.
    pending_relabels: BTreeMap<String, PendingRelabel>,
    /// Local `set_label` calls currently in flight on `conn`.
    in_flight_labels: BTreeMap<Ticket, InFlightLabel>,
    /// Highest `set_label` ticket already applied per terminal on `conn` (prevents an older
    /// job thread waking late from overwriting a newer ticket's completion).
    last_acked_ticket: BTreeMap<String, Ticket>,
}

impl Default for NamespaceList {
    fn default() -> Self {
        Self::new(NsState::Connecting)
    }
}

impl NamespaceList {
    fn new(state: NsState) -> Self {
        Self {
            state,
            conn: 0,
            seq: 0,
            label_seq: BTreeMap::new(),
            pending_relabels: BTreeMap::new(),
            in_flight_labels: BTreeMap::new(),
            last_acked_ticket: BTreeMap::new(),
        }
    }

    fn state(&self) -> &NsState {
        &self.state
    }

    fn seq(&self) -> u64 {
        self.seq
    }

    fn clear_conn_state(&mut self) {
        self.seq = 0;
        self.label_seq.clear();
        self.pending_relabels.clear();
        self.in_flight_labels.clear();
        self.last_acked_ticket.clear();
    }

    fn mark_observed_on_feed(&mut self, id: &str, label: &str) {
        for entry in self.in_flight_labels.values_mut() {
            if entry.id == id && entry.label == label {
                entry.observed_on_feed = true;
            }
        }
    }

    fn take_pending_for(&mut self, id: &str, handle: u32) -> Option<PendingRelabel> {
        if let Some(p) = self.pending_relabels.remove(id) {
            return Some(p);
        }
        if handle != 0 {
            let key = self
                .pending_relabels
                .iter()
                .find(|(_, p)| p.handle == Some(handle))
                .map(|(k, _)| k.clone());
            if let Some(k) = key {
                return self.pending_relabels.remove(&k);
            }
        }
        None
    }

    fn go_live(&mut self, conn: u64, terms: Vec<TermInfo>, as_of: u64) -> bool {
        if self.conn != 0 && self.conn != conn {
            self.clear_conn_state();
        }
        self.conn = conn;
        let mut next_terms = sorted(terms);
        let mut next_label_seq = BTreeMap::new();
        for t in &mut next_terms {
            self.mark_observed_on_feed(&t.id, &t.label);
            if let Some(p) = self.take_pending_for(&t.id, t.handle) {
                if p.seq > as_of {
                    t.label = p.label;
                    next_label_seq.insert(t.id.clone(), p.seq);
                }
            }
        }
        self.pending_relabels.retain(|_, p| p.seq > as_of);
        self.label_seq = next_label_seq;
        let next = NsState::Live(next_terms);
        if self.state == next {
            return false;
        }
        self.state = next;
        true
    }

    fn go_down(&mut self, reason: String, is_not_running: bool) -> bool {
        self.clear_conn_state();
        if is_not_running && matches!(self.state, NsState::Down(_)) {
            return false;
        }
        let next = NsState::Down(reason);
        if self.state == next {
            return false;
        }
        self.state = next;
        true
    }

    fn apply_relabel(&mut self, id: String, handle: u32, label: String, from_feed: bool) -> bool {
        if matches!(self.state, NsState::Down(_)) {
            return false;
        }
        if from_feed {
            self.mark_observed_on_feed(&id, &label);
        }
        self.seq += 1;
        let seq = self.seq;
        match &mut self.state {
            NsState::Live(terms) => {
                let idx = if !id.is_empty() {
                    terms.iter().position(|t| t.id == id)
                } else {
                    None
                }
                .or_else(|| {
                    (handle != 0)
                        .then(|| terms.iter().position(|t| t.handle == handle))
                        .flatten()
                });
                if let Some(t) = idx.map(|i| &mut terms[i]) {
                    let tid = t.id.clone();
                    let changed = t.label != label;
                    t.label = label;
                    self.label_seq.insert(tid.clone(), seq);
                    self.pending_relabels.remove(&tid);
                    changed
                } else {
                    self.pending_relabels.insert(
                        id,
                        PendingRelabel {
                            handle: (handle != 0).then_some(handle),
                            label,
                            seq,
                        },
                    );
                    false
                }
            }
            NsState::Connecting => {
                self.pending_relabels.insert(
                    id,
                    PendingRelabel {
                        handle: (handle != 0).then_some(handle),
                        label,
                        seq,
                    },
                );
                false
            }
            NsState::Down(_) => false,
        }
    }

    fn apply_edit(&mut self, edit: Edit) -> bool {
        match edit {
            Edit::Relabel { id, handle, label } => self.apply_relabel(id, handle, label, true),
            Edit::Remove(id) => {
                self.pending_relabels.remove(&id);
                self.label_seq.remove(&id);
                self.last_acked_ticket.remove(&id);
                self.in_flight_labels.retain(|_, f| f.id != id);
                let NsState::Live(terms) = &mut self.state else {
                    return false;
                };
                let before = terms.len();
                terms.retain(|t| t.id != id);
                terms.len() != before
            }
            Edit::Upsert(mut info) => {
                if !matches!(self.state, NsState::Live(_)) {
                    return false;
                }
                self.mark_observed_on_feed(&info.id, &info.label);
                let pending = self.take_pending_for(&info.id, info.handle);
                let NsState::Live(terms) = &self.state else {
                    return false;
                };
                if let Some(p) = pending {
                    info.label = p.label;
                    self.label_seq.insert(info.id.clone(), p.seq);
                } else if let Some(existing) = terms.iter().find(|t| t.id == info.id) {
                    if info.label.is_empty() && !existing.label.is_empty() {
                        info.label = existing.label.clone();
                    } else if !info.label.is_empty() && info.label != existing.label {
                        self.seq += 1;
                        self.label_seq.insert(info.id.clone(), self.seq);
                    }
                }
                let mut next_terms = terms.clone();
                next_terms.retain(|t| t.id != info.id);
                next_terms.push(info);
                let next = NsState::Live(sorted(next_terms));
                if self.state == next {
                    return false;
                }
                self.state = next;
                true
            }
            Edit::Replace { list, as_of } => {
                if !matches!(self.state, NsState::Live(_)) {
                    return false;
                }
                let effective_as_of = as_of.unwrap_or(self.seq);
                let mut next_terms = sorted(list);
                let mut next_label_seq = BTreeMap::new();
                for t in &mut next_terms {
                    self.mark_observed_on_feed(&t.id, &t.label);
                    if let Some(p) = self.take_pending_for(&t.id, t.handle) {
                        if p.seq > effective_as_of {
                            t.label = p.label;
                            next_label_seq.insert(t.id.clone(), p.seq);
                        }
                    } else if let Some(&prev_seq) = self.label_seq.get(&t.id) {
                        // `effective_as_of` is a client-local pre-RPC sequence watermark captured
                        // before `terminals_follow` runs (`refresh()`, `Lagged`, `ended()`).
                        // Narrow multi-writer bound: without a daemon-side monotonic label
                        // generation, a pre-RPC `as_of` cannot distinguish a snapshot taken
                        // before vs after our own `set_label` ack if a second client also
                        // relabels the same terminal during that refresh window (our newer local
                        // `prev_seq` wins until a subsequent event or refresh).
                        if prev_seq > effective_as_of {
                            if let NsState::Live(old_terms) = &self.state {
                                if let Some(old) = old_terms.iter().find(|o| o.id == t.id) {
                                    t.label = old.label.clone();
                                    next_label_seq.insert(t.id.clone(), prev_seq);
                                }
                            }
                        }
                    }
                }
                self.pending_relabels.retain(|_, p| p.seq > effective_as_of);
                self.label_seq = next_label_seq;
                self.last_acked_ticket.retain(|id, _| {
                    next_terms.iter().any(|t| &t.id == id) || self.pending_relabels.contains_key(id)
                });
                let next = NsState::Live(next_terms);
                if self.state == next {
                    return false;
                }
                self.state = next;
                true
            }
        }
    }

    fn queue_local_label(&mut self, ticket: Ticket, id: &str, label: &str) {
        let NsState::Live(terms) = &self.state else {
            return;
        };
        let has_other_in_flight = self.in_flight_labels.values().any(|f| f.id == id);
        let observed_on_feed =
            !has_other_in_flight && terms.iter().any(|t| t.id == id && t.label == label);
        self.in_flight_labels.insert(
            ticket,
            InFlightLabel {
                id: id.to_owned(),
                label: label.to_owned(),
                observed_on_feed,
            },
        );
    }

    fn complete_local_label(
        &mut self,
        ticket: Ticket,
        result: Result<(String, String), ()>,
    ) -> bool {
        let entry = self.in_flight_labels.remove(&ticket);
        let Ok((id, label)) = result else {
            return false;
        };
        if matches!(self.state, NsState::Down(_)) {
            return false;
        }
        if let Some(entry) = entry {
            if entry.observed_on_feed {
                return false;
            }
        }
        if self
            .last_acked_ticket
            .get(&id)
            .is_some_and(|&prev| ticket < prev)
        {
            return false;
        }
        self.last_acked_ticket.insert(id.clone(), ticket);
        self.apply_relabel(id, 0, label, false)
    }

    #[cfg(test)]
    fn pending_relabels_len(&self) -> usize {
        self.pending_relabels.len()
    }

    #[cfg(test)]
    fn label_seq_len(&self) -> usize {
        self.label_seq.len()
    }

    #[cfg(test)]
    fn in_flight_labels_len(&self) -> usize {
        self.in_flight_labels.len()
    }
}

/// Refreshes in flight for one namespace: calls during one cause at most one more.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Refresh {
    #[default]
    Idle,
    Running,
    Again,
}

/// How a connection attempt failed.
enum Failure {
    Error(Error),
    /// `g3d-termd --daemon` exited 0 but its socket is not there yet (a systemd user service can
    /// return before binding). The socket's appearance is the next attempt's cue, and that
    /// attempt keeps the start request. A non-zero exit (another starter holding the namespace
    /// lock included: it exits 1) is an [`Failure::Error`] at once.
    StartPending,
}

enum Job {
    Session(SessionJob),
    Capture(Box<Capture>),
    Kill(String),
    SetLabel {
        id: String,
        label: String,
        generation: u64,
        conn: u64,
        ticket: Ticket,
    },
    Stop,
}

/// A job that ends in a [`TerminalSession`].
enum SessionJob {
    Spawn(Box<SpawnOptions>),
    Attach { id: String, pace_hz: Option<u16> },
}

/// What a job produced, for [`TerminalDirectory::take_done`] or
/// [`TerminalDirectory::take_captured`].
#[expect(
    clippy::large_enum_variant,
    reason = "one per finished job, moved straight into its list"
)]
enum Outcome {
    Session(Result<TerminalSession, String>),
    Capture(Result<CaptureReply, String>),
    Ack(Result<(), String>),
}

enum Edit {
    Replace {
        list: Vec<TermInfo>,
        as_of: Option<u64>,
    },
    Upsert(TermInfo),
    Relabel {
        id: String,
        handle: u32,
        label: String,
    },
    Remove(String),
}

impl TerminalDirectory {
    /// A directory whose hubs use `options`; `wake` is called after every snapshot change and
    /// every finished request (and, through the hubs, on terminal output).
    pub fn new(options: HubOptions, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            shared: Arc::new(Shared {
                options,
                wake,
                state: Mutex::new(State::default()),
                changed: Condvar::new(),
                snapshot_version: AtomicU64::new(0),
                has_done: AtomicBool::new(false),
                has_acked: AtomicBool::new(false),
                has_captured: AtomicBool::new(false),
            }),
        }
    }

    /// Starts following `target` (idempotent). Never starts a daemon.
    pub fn watch(&self, target: &Target) {
        watch(&self.shared, target, true, false);
    }

    /// Starts following `target` (idempotent) and asks its controller to start a local daemon
    /// once if it is not running yet. Remote (`BusStream`) targets are only watched.
    pub fn watch_and_start(&self, target: &Target) {
        let start = target.bus_stream_target().is_none();
        watch(&self.shared, target, true, start);
    }

    /// Lists every local group (idempotent): scans the termd socket directory now, then follows
    /// it, watching each group as its daemon's socket appears. A group found this way whose
    /// socket goes leaves the snapshot; one asked for by [`Self::watch`], [`Self::spawn`] or
    /// [`Self::attach`] stays, `Down`. Works
    /// when the socket directory does not exist yet. `dir` names the socket directory, as in
    /// `scan_local_namespaces` (`None`: the standard one).
    pub fn watch_local_groups(&self, dir: Option<&Path>) {
        let in_dir = dir.map(Path::to_path_buf);
        let dir = in_dir
            .clone()
            .unwrap_or_else(termd_client::paths::socket_dir);
        let (mut watcher, wake) = match SocketWatcher::any_in(&dir) {
            Ok(pair) => pair,
            Err(err) => {
                log::warn!("term-session: cannot watch {}: {err}", dir.display());
                return;
            }
        };
        {
            let mut st = self.shared.lock();
            if st.closed || st.groups_watch.is_some() {
                return;
            }
            st.groups_watch = Some(wake);
        }
        let weak = Arc::downgrade(&self.shared);
        let spawned = thread::Builder::new()
            .name("term-dir:groups".into())
            .spawn(move || loop {
                watcher.arm();
                let found: BTreeSet<Target> =
                    termd_client::paths::scan_local_namespaces(Some(&dir))
                        .into_iter()
                        .map(|ns| match &in_dir {
                            Some(d) => Target::namespace_in(d, ns),
                            None => Target::namespace(ns),
                        })
                        .collect();
                let Some(shared) = weak.upgrade() else {
                    return;
                };
                for target in &found {
                    watch(&shared, target, false, false);
                }
                shared.discovered(&found, |k| {
                    matches!(k, Target::Namespace(_) | Target::NamespaceIn { .. })
                });
                drop(shared);
                if watcher.wait() == WatchEvent::Closed {
                    return;
                }
            });
        if let Err(err) = spawned {
            log::warn!("term-session: cannot start local group discovery: {err}");
            self.shared.lock().groups_watch = None;
        }
    }

    /// Sets the groups `host` serves through the bus at `socket` (its `termd_namespaces`;
    /// empty when its link is down): each is watched, an unpinned one it no longer serves
    /// leaves the snapshot, and a down one it serves again gets a fresh attempt.
    pub fn set_remote_groups(&self, socket: &Path, host: &str, groups: &[String]) {
        let found: BTreeSet<Target> = groups
            .iter()
            .map(|ns| Target::bus_stream(socket, host, ns))
            .collect();
        for target in &found {
            watch(&self.shared, target, false, false);
        }
        let host = host.to_ascii_lowercase();
        self.shared.discovered(&found, |k| {
            matches!(k, Target::BusStream { socket_path, host: h, .. }
                if socket_path == socket && *h == host)
        });
    }

    /// Undoes the pin of [`Self::watch`], [`Self::spawn`] and [`Self::attach`] on `target`, for
    /// when nothing holds a terminal there any more: it stays while discovery lists it, and
    /// leaves (now, or when discovery stops listing it) like a group only discovered.
    pub fn release(&self, target: &Target) {
        let mut st = self.shared.lock();
        if st.closed {
            return;
        }
        if let Some(place) = st.places.get_mut(target) {
            place.pinned = false;
        }
        self.shared.prune(st, |k| k == target);
    }

    /// Stops the whole group `target` through termd's own `stop`: every terminal in it ends,
    /// then the daemon. Off the caller's thread; termd's answer comes through
    /// [`Self::take_acked`] and the snapshot changes as the daemon goes. `Err` when the group
    /// is not live.
    pub fn stop(&self, target: &Target) -> Result<Ticket, String> {
        self.shared.live_hub(target)?;
        Ok(self.request(target, Job::Stop))
    }

    /// The latest snapshot's monotonic version (lock-free fast path for per-tick polling).
    #[must_use]
    pub fn snapshot_version(&self) -> u64 {
        self.shared.snapshot_version.load(Ordering::Acquire)
    }

    /// Whether any finished `done`, `acked`, or `captured` outcome is queued (lock-free fast path).
    #[must_use]
    pub fn has_pending(&self) -> bool {
        self.shared.has_done.load(Ordering::Acquire)
            || self.shared.has_acked.load(Ordering::Acquire)
            || self.shared.has_captured.load(Ordering::Acquire)
    }

    /// The current view; readers never change it.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.shared.lock().snapshot)
    }

    /// Creates a terminal in `target` (watching it first). When a local namespace is down, its
    /// daemon is started first.
    pub fn spawn(&self, target: &Target, opts: SpawnOptions) -> Ticket {
        self.request(target, Job::Session(SessionJob::Spawn(Box::new(opts))))
    }

    /// Subscribes to terminal `id` in `target` as `attach`, or `watch` when another client owns
    /// it or it is read-only.
    pub fn attach(&self, target: &Target, id: &str) -> Ticket {
        self.attach_with_pace(target, id, None)
    }

    /// Subscribes to terminal `id` in `target` with an optional initial `pace_hz` override for
    /// `Mode::Cells` (`None` uses [`HubOptions::pace_hz`]).
    pub fn attach_with_pace(&self, target: &Target, id: &str, pace_hz: Option<u16>) -> Ticket {
        self.request(
            target,
            Job::Session(SessionJob::Attach {
                id: id.to_owned(),
                pace_hz,
            }),
        )
    }

    /// Captures a terminal's screen (and history) as text, off the caller's thread; the reply
    /// comes through [`Self::take_captured`]. Fails at once when `target` is not live: a capture
    /// never asks for a connection attempt.
    pub fn capture(&self, target: &Target, req: Capture) -> Ticket {
        self.request(target, Job::Capture(Box::new(req)))
    }

    /// Kills terminal `id`, off the caller's thread; termd's answer comes through
    /// [`Self::take_acked`], and the list changes when termd reports the terminal closed.
    /// `Err` when the group is not live.
    pub fn kill(&self, target: &Target, id: &str) -> Result<Ticket, String> {
        self.shared
            .live_hub(target)
            .map_err(|err| format!("{err}; cannot kill {id:?}"))?;
        Ok(self.request(target, Job::Kill(id.to_owned())))
    }

    /// (1.13) Sets or clears (`""`) terminal `id`'s shared label off the caller's thread;
    /// termd's answer comes through [`Self::take_acked`], and the snapshot updates live from the
    /// `labeled` follow event. `Err` when the group is not live.
    pub fn set_label(&self, target: &Target, id: &str, label_text: &str) -> Result<Ticket, String> {
        let key = target.clone();
        let clean = termd_client::sanitize_label(label_text);
        let (ticket, generation, conn) = {
            let mut st = self.shared.lock();
            if st.closed {
                return Err(format!(
                    "{} is not live; cannot label {id:?}",
                    label(target)
                ));
            }
            let Some(place) = st.places.get(target).filter(|p| p.hub.is_some()) else {
                return Err(format!(
                    "{} is not live; cannot label {id:?}",
                    label(target)
                ));
            };
            let generation = place.generation;
            let conn = place.conn;
            st.next_ticket += 1;
            let ticket = Ticket(st.next_ticket);
            if let Some(place) = st.places.get_mut(target) {
                place.list.queue_local_label(ticket, id, &clean);
            }
            (ticket, generation, conn)
        };
        let job = Job::SetLabel {
            id: id.to_owned(),
            label: label_text.to_owned(),
            generation,
            conn,
            ticket,
        };
        self.spawn_job(ticket, key, job);
        Ok(ticket)
    }

    /// Suspends (or resumes) output on every connection, now and on those made later.
    pub fn suspend_all(&self, suspended: bool) {
        let mut st = self.shared.lock();
        st.suspended = suspended;
        for hub in st.places.values().filter_map(|p| p.hub.as_ref()) {
            hub.send_suspend_all(suspended);
        }
    }

    /// Asks every live namespace for a fresh list, off the caller's thread, and every down one
    /// for one fresh connection attempt. The fresh list replaces the current one in order with
    /// the namespace's other events; a refresh that fails leaves the list as it is.
    pub fn refresh(&self) {
        let runs: Vec<(Target, SessionHub, u64, u64, u64)> = {
            let mut st = self.shared.lock();
            st.places
                .iter_mut()
                .filter_map(|(key, place)| {
                    let Some(hub) = place.hub.as_ref() else {
                        // Down: one fresh attempt instead.
                        if let Some(nudge) = &place.nudge {
                            nudge.trigger();
                        }
                        return None;
                    };
                    match place.refresh {
                        Refresh::Idle => {
                            place.refresh = Refresh::Running;
                            Some((
                                key.clone(),
                                hub.clone(),
                                place.generation,
                                place.conn,
                                place.list.seq(),
                            ))
                        }
                        Refresh::Running | Refresh::Again => {
                            place.refresh = Refresh::Again;
                            None
                        }
                    }
                })
                .collect()
        };
        for (key, hub, generation, conn, as_of) in runs {
            let shared = Arc::clone(&self.shared);
            let job_key = key.clone();
            let spawned = thread::Builder::new()
                .name("term-dir-refresh".into())
                .spawn(move || run_refresh(&shared, &job_key, &hub, generation, conn, as_of));
            if spawned.is_err() {
                if let Some(place) = self.shared.lock().place(&key, generation) {
                    place.refresh = Refresh::Idle;
                }
                self.shared.changed.notify_all();
            }
        }
    }

    /// Drains finished spawns and attaches.
    pub fn take_done(&self) -> Vec<Done> {
        if !self.shared.has_done.load(Ordering::Acquire) {
            return Vec::new();
        }
        let mut st = self.shared.lock();
        let out = std::mem::take(&mut st.done);
        self.shared.has_done.store(false, Ordering::Release);
        out
    }

    /// Drains finished kills and stops.
    pub fn take_acked(&self) -> Vec<Acked> {
        if !self.shared.has_acked.load(Ordering::Acquire) {
            return Vec::new();
        }
        let mut st = self.shared.lock();
        let out = std::mem::take(&mut st.acked);
        self.shared.has_acked.store(false, Ordering::Release);
        out
    }

    /// Drains finished captures.
    pub fn take_captured(&self) -> Vec<Captured> {
        if !self.shared.has_captured.load(Ordering::Acquire) {
            return Vec::new();
        }
        let mut st = self.shared.lock();
        let out = std::mem::take(&mut st.captured);
        self.shared.has_captured.store(false, Ordering::Release);
        out
    }

    fn request(&self, target: &Target, job: Job) -> Ticket {
        let key = target.clone();
        // Whoever holds a terminal there is told when its group goes, and gets it back. A
        // capture, kill or stop only uses a live connection: it watches nothing.
        if matches!(job, Job::Session(_)) {
            self.watch(&key);
        }
        let ticket = {
            let mut st = self.shared.lock();
            st.next_ticket += 1;
            Ticket(st.next_ticket)
        };
        self.spawn_job(ticket, key, job);
        ticket
    }

    fn spawn_job(&self, ticket: Ticket, key: Target, job: Job) {
        let set_label_meta = match &job {
            Job::SetLabel {
                generation, conn, ..
            } => Some((*generation, *conn)),
            _ => None,
        };
        let failed: fn(String) -> Outcome = match job {
            Job::Capture(_) => |e| Outcome::Capture(Err(e)),
            Job::Session(_) => |e| Outcome::Session(Err(e)),
            Job::Kill(_) | Job::SetLabel { .. } | Job::Stop => |e| Outcome::Ack(Err(e)),
        };
        let shared = Arc::clone(&self.shared);
        let job_key = key.clone();
        let spawned = thread::Builder::new()
            .name("term-dir-job".into())
            .spawn(move || {
                let outcome = run_job(&shared, &job_key, job);
                shared.finish(ticket, job_key, outcome);
            });
        if let Err(err) = spawned {
            if let Some((generation, conn)) = set_label_meta {
                self.shared
                    .complete_set_label(&key, generation, conn, ticket, Err(()));
            }
            let outcome = failed(format!("cannot start a job thread: {err}"));
            self.shared.finish(ticket, key, outcome);
        }
    }
}

impl Drop for TerminalDirectory {
    fn drop(&mut self) {
        let (hubs, nudges, links) = {
            let mut st = self.shared.lock();
            st.closed = true;
            let mut hubs = Vec::new();
            let mut nudges = Vec::new();
            for place in st.places.values_mut() {
                hubs.extend(place.hub.take());
                nudges.extend(place.nudge.take());
            }
            nudges.extend(st.groups_watch.take());
            (hubs, nudges, std::mem::take(&mut st.links))
        };
        self.shared.changed.notify_all();
        for hub in &hubs {
            hub.shutdown();
        }
        // Without a wake handle each controller's watcher reports `Closed`.
        drop(nudges);
        drop(links);
    }
}

fn label(target: &Target) -> String {
    match target {
        Target::Namespace(ns) | Target::NamespaceIn { ns, .. } => ns.clone(),
        Target::Socket(path) => path.display().to_string(),
        Target::BusStream { host, ns, .. } => format!("{host}/{ns}"),
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.locked()
    }

    /// Records `next` for `key` under the lock; returns whether the snapshot changed.
    fn publish(&self, st: &mut State, key: &Target, next: NsState) -> bool {
        if st.snapshot.namespaces.get(key) == Some(&next) {
            return false;
        }
        let snap = Arc::make_mut(&mut st.snapshot);
        snap.version += 1;
        snap.namespaces.insert(key.clone(), next);
        self.snapshot_version.store(snap.version, Ordering::Release);
        true
    }

    /// Discovery lists `found` among the groups `scope` covers. Each unpinned group it no
    /// longer lists leaves the snapshot and its controller ends. A down group it lists again
    /// gets one fresh attempt: a remote group's socket is the bus's, which does not change when
    /// the group comes back.
    fn discovered(&self, found: &BTreeSet<Target>, scope: impl Fn(&Target) -> bool) {
        let mut st = self.lock();
        if st.closed {
            return;
        }
        let State {
            places, snapshot, ..
        } = &mut *st;
        for (k, place) in places.iter_mut().filter(|(k, _)| scope(k)) {
            let listed = found.contains(k);
            let down = matches!(snapshot.namespaces.get(k), Some(NsState::Down(_)));
            if listed && !place.found && down {
                if let Some(nudge) = &place.nudge {
                    nudge.trigger();
                }
            }
            place.found = listed;
        }
        self.prune(st, scope);
    }

    /// Drops each group `scope` covers that is neither pinned nor listed by discovery: its
    /// controller ends and it leaves the snapshot.
    fn prune(&self, mut st: MutexGuard<'_, State>, scope: impl Fn(&Target) -> bool) {
        let gone: Vec<Target> = st
            .places
            .iter()
            .filter(|(k, p)| scope(k) && !p.pinned && !p.found)
            .map(|(k, _)| k.clone())
            .collect();
        let mut hubs = Vec::new();
        for k in &gone {
            if let Some(mut place) = st.places.remove(k) {
                hubs.extend(place.hub.take());
            }
            let snap = Arc::make_mut(&mut st.snapshot);
            snap.namespaces.remove(k);
            snap.version += 1;
            self.snapshot_version.store(snap.version, Ordering::Release);
        }
        drop(st);
        for hub in &hubs {
            hub.shutdown();
        }
        self.after_change(!gone.is_empty());
    }

    fn after_change(&self, changed: bool) {
        self.changed.notify_all();
        if changed {
            (self.wake)();
        }
    }

    /// Numbers the attempt about to begin and takes the start request for it; `None` once
    /// closed.
    fn begin_attempt(&self, key: &Target, generation: u64) -> Option<(u64, bool, u64)> {
        let mut st = self.lock();
        let place = st.place(key, generation)?;
        place.attempts_begun += 1;
        Some((
            place.attempts_begun,
            std::mem::take(&mut place.start_wanted),
            place.list.seq(),
        ))
    }

    /// The namespace is live on `hub`; `None` once closed or replaced (the caller drops `hub`).
    fn go_live(
        &self,
        key: &Target,
        generation: u64,
        hub: &SessionHub,
        terms: Vec<TermInfo>,
        attempt: u64,
        as_of: u64,
    ) -> Option<u64> {
        let (conn, changed) = {
            let mut st = self.lock();
            let suspended = st.suspended;
            let place = st.place(key, generation)?;
            if suspended {
                hub.send_suspend_all(true);
            }
            place.hub = Some(hub.clone());
            place.conn += 1;
            let conn = place.conn;
            place.attempt_done = attempt;
            place.list.go_live(conn, terms, as_of);
            let next = place.list.state().clone();
            (conn, self.publish(&mut st, key, next))
        };
        self.after_change(changed);
        Some(conn)
    }

    /// The namespace is down. A "not running" failure keeps an earlier `Down` reason, which says
    /// more. `false` once closed or replaced.
    fn go_down(&self, key: &Target, generation: u64, err: &Error, attempt: Option<u64>) -> bool {
        let changed = {
            let mut st = self.lock();
            let Some(place) = st.place(key, generation) else {
                return false;
            };
            place.hub = None;
            if let Some(attempt) = attempt {
                place.attempt_done = attempt;
            }
            if place.list.go_down(err.to_string(), err.is_not_running()) {
                let next = place.list.state().clone();
                self.publish(&mut st, key, next)
            } else {
                false
            }
        };
        self.after_change(changed);
        true
    }

    /// Applies one follow event to a namespace; `false` once closed or replaced.
    fn edit(&self, key: &Target, generation: u64, edit: Edit) -> bool {
        let changed = {
            let mut st = self.lock();
            let Some(place) = st.place(key, generation) else {
                return false;
            };
            if place.list.apply_edit(edit) {
                let next = place.list.state().clone();
                self.publish(&mut st, key, next)
            } else {
                false
            }
        };
        self.after_change(changed);
        true
    }

    /// Records the completion of a local `set_label` RPC against connection `conn`.
    fn complete_set_label(
        &self,
        key: &Target,
        generation: u64,
        conn: u64,
        ticket: Ticket,
        result: Result<(String, String), ()>,
    ) {
        let changed = {
            let mut st = self.lock();
            let Some(place) = st.place(key, generation).filter(|p| p.conn == conn) else {
                return;
            };
            if place.list.complete_local_label(ticket, result) {
                let next = place.list.state().clone();
                self.publish(&mut st, key, next)
            } else {
                false
            }
        };
        self.after_change(changed);
    }

    fn list_seq(&self, key: &Target, generation: u64, conn: u64) -> Option<u64> {
        let mut st = self.lock();
        st.place(key, generation)
            .filter(|p| p.conn == conn)
            .map(|p| p.list.seq())
    }

    /// A started daemon has not bound yet: keep the start request for the next attempt.
    fn start_pending(&self, key: &Target, generation: u64) -> bool {
        let mut st = self.lock();
        let Some(place) = st.place(key, generation) else {
            return false;
        };
        place.start_wanted = true;
        true
    }

    /// When a feed ends, a refresh may be replacing it: waits for that refresh and returns its
    /// follow and pre-RPC sequence watermark (`Ok(None)`: no refresh, the feed really ended;
    /// `Err`: the directory closed or the place was replaced).
    fn take_handoff(
        &self,
        key: &Target,
        generation: u64,
    ) -> Result<Option<(TerminalsFollow, u64)>, ()> {
        let mut st = self.lock();
        loop {
            let Some(place) = st.place(key, generation) else {
                return Err(());
            };
            if let Some(handoff) = place.handoff.take() {
                return Ok(Some(handoff));
            }
            if place.refresh == Refresh::Idle {
                return Ok(None);
            }
            st = self
                .changed
                .wait(st)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Waits until `key` is live and returns its hub. A request on a down namespace asks its
    /// controller for one fresh attempt (a spawn into a local one also starts its daemon) and
    /// waits for it; concurrent requests share an attempt.
    fn wait_for_hub(&self, key: &Target, start: bool) -> Result<SessionHub, String> {
        let mut st = self.lock();
        let mut asked: Option<u64> = None;
        loop {
            if st.closed {
                return Err("the terminal directory closed".into());
            }
            let down = match st.snapshot.namespaces.get(key) {
                Some(NsState::Down(reason)) => Some(reason.clone()),
                _ => None,
            };
            let Some(place) = st.places.get_mut(key) else {
                return Err(format!("{} is not watched", label(key)));
            };
            if let Some(hub) = &place.hub {
                return Ok(hub.clone());
            }
            if let Some(reason) = down {
                match (asked, &place.nudge) {
                    (None, Some(nudge)) => {
                        // Every attempt numbered after this one begins after this request.
                        asked = Some(place.attempts_begun);
                        place.start_wanted |= start;
                        nudge.trigger();
                    }
                    (Some(begun), _) if place.attempt_done > begun => return Err(reason),
                    (None, None) => return Err(reason),
                    (Some(_), _) => {}
                }
            }
            st = self
                .changed
                .wait(st)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// The live hub of `key`, without waiting or asking for a connection.
    fn live_hub(&self, key: &Target) -> Result<SessionHub, String> {
        let st = self.lock();
        let hub = st.places.get(key).and_then(|p| p.hub.clone());
        hub.ok_or_else(|| format!("{} is not live", label(key)))
    }

    /// The live hub of `key` together with its `(generation, conn)`.
    fn live_hub_with_meta(&self, key: &Target) -> Result<(SessionHub, u64, u64), String> {
        let st = self.lock();
        st.places
            .get(key)
            .and_then(|p| p.hub.clone().map(|h| (h, p.generation, p.conn)))
            .ok_or_else(|| format!("{} is not live", label(key)))
    }

    /// Hands a job's outcome to the app; once closed it is dropped here, after the lock.
    fn finish(&self, ticket: Ticket, target: Target, outcome: Outcome) {
        let refused = {
            let mut st = self.lock();
            if st.closed {
                Some(outcome)
            } else {
                match outcome {
                    Outcome::Session(result) => {
                        st.done.push(Done {
                            ticket,
                            target,
                            result,
                        });
                        self.has_done.store(true, Ordering::Release);
                    }
                    Outcome::Capture(result) => {
                        st.captured.push(Captured {
                            ticket,
                            target,
                            result,
                        });
                        self.has_captured.store(true, Ordering::Release);
                    }
                    Outcome::Ack(result) => {
                        st.acked.push(Acked {
                            ticket,
                            target,
                            result,
                        });
                        self.has_acked.store(true, Ordering::Release);
                    }
                }
                None
            }
        };
        if refused.is_none() {
            (self.wake)();
        }
    }

    /// Hands a refresh's follow to the place `generation` made, if it is still on connection
    /// `conn`; returns the next pre-RPC sequence watermark when another pass (`Again`) should run.
    /// A place replaced since is not touched.
    fn refreshed(
        &self,
        key: &Target,
        generation: u64,
        conn: u64,
        fresh: Result<TerminalsFollow, Error>,
        as_of: u64,
    ) -> Option<u64> {
        let mut stale = None;
        let next_as_of = {
            let mut st = self.lock();
            let place = st.place(key, generation)?;
            let current = place.conn == conn && place.hub.is_some();
            match fresh {
                Ok(follow) if current => place.handoff = Some((follow, as_of)),
                Ok(follow) => stale = Some(follow),
                Err(err) => log::info!("term-session: refreshing {} failed: {err}", label(key)),
            }
            let again = current && place.refresh == Refresh::Again;
            place.refresh = if again {
                Refresh::Running
            } else {
                Refresh::Idle
            };
            again.then(|| place.list.seq())
        };
        self.changed.notify_all();
        drop(stale);
        next_as_of
    }

    /// Nudges the down remote namespaces behind `socket` whose host (or every host, for `None`)
    /// just came up.
    fn link_up(&self, socket: &Path, host: Option<&str>) {
        let st = self.lock();
        for (target, place) in &st.places {
            let Target::BusStream {
                socket_path,
                host: h,
                ..
            } = target
            else {
                continue;
            };
            let host_matches = host.is_none_or(|up| up.eq_ignore_ascii_case(h));
            if socket_path == socket && host_matches && place.hub.is_none() {
                if let Some(nudge) = &place.nudge {
                    nudge.trigger();
                }
            }
        }
    }
}

impl State {
    /// The place `generation` made under `key`, unless closed or replaced since.
    fn place(&mut self, key: &Target, generation: u64) -> Option<&mut Place> {
        if self.closed {
            return None;
        }
        self.places
            .get_mut(key)
            .filter(|p| p.generation == generation)
    }
}

fn sorted(mut terms: Vec<TermInfo>) -> Vec<TermInfo> {
    terms.sort_by(|a, b| a.id.cmp(&b.id));
    terms
}

/// Watches `key` unless it already is; `pin` marks it asked for by name ([`Place::pinned`]),
/// and `start` asks its controller to start a local daemon if it is not running yet, all
/// under the same lock so discovery cannot drop it in between.
fn watch(shared: &Arc<Shared>, key: &Target, pin: bool, start: bool) {
    let changed = {
        let mut st = shared.lock();
        if st.closed {
            return;
        }
        if let Some(place) = st.places.get_mut(key) {
            place.pinned |= pin;
            if start && place.hub.is_none() && !place.start_wanted {
                place.start_wanted = true;
                if let Some(nudge) = &place.nudge {
                    nudge.trigger();
                }
            }
            return;
        }
        st.next_generation += 1;
        let generation = st.next_generation;
        let mut place = Place {
            generation,
            pinned: pin,
            start_wanted: start,
            ..Place::default()
        };
        let state = match key.resolve_socket() {
            Err(err) => NsState::Down(err),
            Ok(socket) => match SocketWatcher::new(socket.clone(), None) {
                Err(err) => NsState::Down(format!("cannot watch {}: {err}", socket.display())),
                Ok((watcher, nudge)) => {
                    let ctl_shared = Arc::clone(shared);
                    let ctl_key = key.clone();
                    let ctl_socket = socket.clone();
                    let spawned = thread::Builder::new()
                        .name(format!("term-dir:{}", label(key)))
                        .spawn(move || {
                            run_controller(&ctl_shared, &ctl_key, generation, &ctl_socket, watcher);
                        });
                    match spawned {
                        Ok(_) => {
                            place.nudge = Some(nudge);
                            NsState::Connecting
                        }
                        Err(err) => NsState::Down(format!("cannot start a controller: {err}")),
                    }
                }
            },
        };
        place.list = NamespaceList::new(state.clone());
        st.places.insert(key.clone(), place);
        if let Target::BusStream { socket_path, .. } = key {
            if !st.links.contains_key(socket_path) {
                let weak = Arc::downgrade(shared);
                let socket = socket_path.clone();
                match BusLinkWatcher::start(socket_path.clone(), link_handler(weak, socket)) {
                    Ok(links) => {
                        st.links.insert(socket_path.clone(), links);
                    }
                    Err(err) => log::warn!(
                        "term-session: cannot watch bus links on {}: {err}",
                        socket_path.display()
                    ),
                }
            }
        }
        shared.publish(&mut st, key, state)
    };
    shared.after_change(changed);
}

fn link_handler(weak: Weak<Shared>, socket: PathBuf) -> Arc<dyn Fn(BusLinkEvent) + Send + Sync> {
    Arc::new(move |ev| {
        let Some(shared) = weak.upgrade() else {
            return;
        };
        match ev {
            BusLinkEvent::HostLink { host, up: true, .. } => shared.link_up(&socket, Some(&host)),
            BusLinkEvent::Bus { up: true } => shared.link_up(&socket, None),
            BusLinkEvent::HostLink { .. } | BusLinkEvent::Bus { .. } => {}
        }
    })
}

/// One namespace's controller: connect (starting the daemon when asked), follow until the
/// connection ends, then sleep until the socket changes or a nudge arrives.
fn run_controller(
    shared: &Arc<Shared>,
    key: &Target,
    generation: u64,
    socket: &Path,
    mut watcher: SocketWatcher,
) {
    loop {
        // Armed before connecting, so a daemon binding during the attempt stays queued.
        watcher.arm();
        let sig = path_signature(socket);
        let Some((attempt, start, as_of)) = shared.begin_attempt(key, generation) else {
            return;
        };
        match connect(shared, key, start) {
            Ok((hub, mut follow)) => {
                let Some(conn) =
                    shared.go_live(key, generation, &hub, follow.take_initial(), attempt, as_of)
                else {
                    hub.shutdown();
                    return;
                };
                let Some(err) = follow_until_down(shared, key, generation, conn, &hub, follow)
                else {
                    return;
                };
                // Another instance answered the reconnect: it is up now, and a remote group's
                // socket (the bus's) will not change to say so.
                let reset = replaced(&hub, &err);
                if !shared.go_down(key, generation, &err, None) {
                    return;
                }
                if reset {
                    continue;
                }
            }
            Err(Failure::Error(err)) => {
                if !shared.go_down(key, generation, &err, Some(attempt)) {
                    return;
                }
            }
            Err(Failure::StartPending) => {
                if !shared.start_pending(key, generation) {
                    return;
                }
            }
        }
        // `sig` is from before the attempt, so a socket replaced while we were live or
        // connecting wakes us at once; a stale or refusing socket waits for its next change.
        loop {
            match watcher.wait() {
                WatchEvent::Closed => return,
                WatchEvent::Woken => break,
                WatchEvent::Changed if path_signature(socket) != sig => break,
                WatchEvent::Changed => watcher.arm(),
            }
        }
    }
}

/// Whether the connection ended because a different daemon instance answered its reconnect.
/// The feed can end on that before the hub's state says so, with the reason in `err`.
fn replaced(hub: &SessionHub, err: &Error) -> bool {
    let reset = Some(termd_client::code::NAMESPACE_RESET);
    matches!(err, Error::Disconnected { code, .. } if code.as_deref() == reset)
        || matches!(hub.daemon_state(), DaemonState::Gone { code, .. } if code.as_deref() == reset)
}

fn connect(
    shared: &Shared,
    key: &Target,
    start: bool,
) -> Result<(SessionHub, TerminalsFollow), Failure> {
    let dial = || SessionHub::connect_with(key, shared.options.clone(), Arc::clone(&shared.wake));
    let hub = match dial() {
        Err(err) if start && err.is_not_running() => {
            let (bin, out) =
                Termd::start_daemon(key, &shared.options.connect).map_err(Failure::Error)?;
            match dial() {
                Ok(hub) => hub,
                Err(err) if out.status.success() && err.is_not_running() => {
                    return Err(Failure::StartPending)
                }
                Err(err) => {
                    return Err(Failure::Error(Error::Start(format!(
                        "{} --daemon exited {}{}; then: {err}",
                        bin.display(),
                        out.status,
                        String::from_utf8_lossy(&out.stderr)
                            .lines()
                            .find(|l| !l.trim().is_empty())
                            .map(|l| format!(" ({})", l.trim()))
                            .unwrap_or_default(),
                    ))))
                }
            }
        }
        other => other.map_err(Failure::Error)?,
    };
    let welcome = hub.welcome();
    if !welcome.has_feature("terminals_follow") {
        hub.shutdown();
        return Err(Failure::Error(Error::Start(format!(
            "g3d-termd {}.{} at {} does not offer terminals_follow",
            welcome.proto[0],
            welcome.proto[1],
            label(key)
        ))));
    }
    match hub.client().terminals_follow() {
        Ok(follow) => Ok((hub, follow)),
        Err(err) => {
            hub.shutdown();
            Err(Failure::Error(err))
        }
    }
}

/// Mirrors the follow feed into the snapshot until the connection ends; returns why, or `None`
/// once the directory closed.
fn follow_until_down(
    shared: &Shared,
    key: &Target,
    generation: u64,
    conn: u64,
    hub: &SessionHub,
    mut follow: TerminalsFollow,
) -> Option<Error> {
    let mut leaving: Option<String> = None;
    loop {
        let edit = match follow.recv() {
            Ok(TerminalsFollowEvent::Snapshot(list)) => Edit::Replace { list, as_of: None },
            Ok(TerminalsFollowEvent::Created(info)) => Edit::Upsert(*info),
            Ok(TerminalsFollowEvent::Labeled { id, handle, label }) => {
                Edit::Relabel { id, handle, label }
            }
            Ok(TerminalsFollowEvent::Closed { id, .. }) => Edit::Remove(id),
            Ok(TerminalsFollowEvent::Exited { .. }) => continue,
            Ok(TerminalsFollowEvent::NamespaceExiting { exit_reason }) => {
                leaving = Some(namespace_left(exit_reason.as_deref()));
                continue;
            }
            Ok(TerminalsFollowEvent::Lagged) => {
                let as_of = shared.list_seq(key, generation, conn);
                match refollow(hub, &mut follow, as_of) {
                    Ok(edit) => edit,
                    Err(err) => return Some(err),
                }
            }
            Err(_) => {
                // A refresh's reply replaced this feed: everything before it has been applied,
                // its list comes next, and its feed carries what follows.
                match shared.take_handoff(key, generation) {
                    Err(()) => return None,
                    Ok(Some((next, as_of))) => {
                        follow = next;
                        Edit::Replace {
                            list: follow.take_initial(),
                            as_of: Some(as_of),
                        }
                    }
                    Ok(None) => {
                        let as_of = shared.list_seq(key, generation, conn);
                        match ended(hub, leaving.take(), &mut follow, as_of) {
                            Ok(edit) => edit,
                            Err(err) => return Some(err),
                        }
                    }
                }
            }
        };
        if !shared.edit(key, generation, edit) {
            return None;
        }
    }
}

/// The feed ended with no refresh behind it: the namespace left, the connection is gone, or the
/// connection lives on without its feed (a reconnect that could not resume following), in which
/// case it follows again.
fn ended(
    hub: &SessionHub,
    leaving: Option<String>,
    follow: &mut TerminalsFollow,
    as_of: Option<u64>,
) -> Result<Edit, Error> {
    if let Some(why) = leaving {
        return Err(Error::Start(why));
    }
    match hub.daemon_state() {
        DaemonState::Gone { message, .. } => Err(Error::Start(message)),
        DaemonState::Connected { .. } | DaemonState::Reconnecting { .. } => {
            refollow(hub, follow, as_of)
        }
    }
}

/// One refresh run for `key` on connection `conn` of place `generation`, repeated once per
/// `Again`.
fn run_refresh(
    shared: &Shared,
    key: &Target,
    hub: &SessionHub,
    generation: u64,
    conn: u64,
    mut as_of: u64,
) {
    while let Some(next_as_of) = shared.refreshed(
        key,
        generation,
        conn,
        hub.client().terminals_follow(),
        as_of,
    ) {
        as_of = next_as_of;
    }
}

fn refollow(
    hub: &SessionHub,
    follow: &mut TerminalsFollow,
    as_of: Option<u64>,
) -> Result<Edit, Error> {
    *follow = hub.client().terminals_follow()?;
    Ok(Edit::Replace {
        list: follow.take_initial(),
        as_of,
    })
}

fn run_job(shared: &Shared, key: &Target, job: Job) -> Outcome {
    match job {
        Job::Capture(req) => Outcome::Capture(shared.live_hub(key).and_then(|hub| {
            hub.client()
                .capture(&req)
                .map_err(|err| format!("capture {:?} in {}: {err}", req.id, label(key)))
        })),
        Job::Kill(id) => Outcome::Ack(shared.live_hub(key).and_then(|hub| {
            hub.client()
                .kill(&id)
                .map_err(|err| format!("kill {id:?} in {}: {err}", label(key)))
        })),
        Job::SetLabel {
            id,
            label: text,
            generation,
            conn,
            ticket,
        } => {
            let res = shared
                .live_hub_with_meta(key)
                .and_then(|(hub, cur_gen, cur_conn)| {
                    hub.client()
                        .set_label(&id, &text)
                        .map(|reply| (reply, cur_gen, cur_conn))
                        .map_err(|err| format!("label {id:?} in {}: {err}", label(key)))
                });
            match res {
                Ok((reply, cur_gen, cur_conn)) => {
                    shared.complete_set_label(
                        key,
                        cur_gen,
                        cur_conn,
                        ticket,
                        Ok((reply.id, reply.label)),
                    );
                    Outcome::Ack(Ok(()))
                }
                Err(err) => {
                    shared.complete_set_label(key, generation, conn, ticket, Err(()));
                    Outcome::Ack(Err(err))
                }
            }
        }
        Job::Stop => Outcome::Ack(shared.live_hub(key).and_then(|hub| {
            hub.stop()
                .map_err(|err| format!("stop {}: {err}", label(key)))
        })),
        Job::Session(job) => {
            let start = matches!(job, SessionJob::Spawn(_)) && key.bus_stream_target().is_none();
            Outcome::Session(
                shared
                    .wait_for_hub(key, start)
                    .and_then(|hub| run_session_job(&hub, key, job)),
            )
        }
    }
}

fn run_session_job(
    hub: &SessionHub,
    key: &Target,
    job: SessionJob,
) -> Result<TerminalSession, String> {
    match job {
        SessionJob::Spawn(opts) => hub
            .spawn(&opts)
            .map_err(|err| format!("spawn {:?} in {}: {err}", opts.id, label(key))),
        SessionJob::Attach { id, pace_hz } => {
            match hub.attach_with_role_and_pace(&id, Role::Attach, None, 0, pace_hz) {
                Err(Error::Wire(we)) if matches!(we.code.as_str(), "owned" | "read_only") => {
                    hub.attach_with_role_and_pace(&id, Role::Watch, None, 0, pace_hz)
                }
                other => other,
            }
            .map_err(|err| format!("attach {id:?} in {}: {err}", label(key)))
        }
    }
}

#[cfg(test)]
mod request_tests {
    use std::sync::mpsc;

    use super::*;

    /// A capture of a group nobody watches fails at once and leaves nothing watched.
    #[test]
    fn a_capture_never_watches() {
        let (tx, wakes) = mpsc::channel();
        let tx = Mutex::new(tx);
        let dir = TerminalDirectory::new(
            HubOptions::default(),
            Arc::new(move || {
                let _ = tx.lock().unwrap().send(());
            }),
        );
        let t = Target::Socket("/nonexistent/g3d-capture.sock".into());
        let ticket = dir.capture(
            &t,
            Capture {
                id: "c1".into(),
                format: None,
                history_rows: None,
                unwrap: None,
            },
        );
        let result = loop {
            if let Some(c) = dir.take_captured().into_iter().find(|c| c.ticket == ticket) {
                break c.result;
            }
            wakes.recv().expect("directory gone waiting for a capture");
        };
        assert!(result.is_err());
        assert!(dir.snapshot().namespaces.is_empty());
        assert!(dir.shared.lock().places.is_empty());
    }
}

#[cfg(test)]
mod release_tests {
    use super::*;

    fn directory() -> TerminalDirectory {
        TerminalDirectory::new(HubOptions::default(), Arc::new(|| {}))
    }

    /// A released group leaves at once when discovery does not list it, and only once
    /// discovery stops listing it when it does.
    #[test]
    fn a_released_group_leaves_with_discovery() {
        let dir = directory();
        let sock = Path::new("/nonexistent/g3d-release/stream.sock");
        let held = Target::bus_stream(sock, "box", "held");
        let served = Target::bus_stream(sock, "box", "served");
        let listed =
            |dir: &TerminalDirectory, t: &Target| dir.snapshot().namespaces.contains_key(t);

        dir.watch(&held);
        dir.release(&held);
        assert!(!listed(&dir, &held), "unlisted: leaves at once");

        dir.set_remote_groups(sock, "box", &["served".into()]);
        dir.watch(&served);
        dir.set_remote_groups(sock, "box", &[]);
        assert!(
            listed(&dir, &served),
            "pinned: stays when its host stops serving it"
        );
        dir.set_remote_groups(sock, "box", &["served".into()]);
        dir.release(&served);
        assert!(listed(&dir, &served), "released but served: stays");
        dir.set_remote_groups(sock, "box", &[]);
        assert!(!listed(&dir, &served), "released: leaves with its host");
        assert!(dir.shared.lock().places.is_empty());
    }
}

#[cfg(test)]
mod generation_tests {
    use super::*;

    fn shared() -> Shared {
        Shared {
            options: HubOptions::default(),
            wake: Arc::new(|| {}),
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
            snapshot_version: AtomicU64::new(0),
            has_done: AtomicBool::new(false),
            has_acked: AtomicBool::new(false),
            has_captured: AtomicBool::new(false),
        }
    }

    /// Makes a place under `key` as `watch` does; returns its generation.
    fn place_at(sh: &Shared, key: &Target) -> u64 {
        let mut st = sh.lock();
        st.next_generation += 1;
        let generation = st.next_generation;
        st.places.insert(
            key.clone(),
            Place {
                generation,
                ..Place::default()
            },
        );
        sh.publish(&mut st, key, NsState::Connecting);
        generation
    }

    fn state(sh: &Shared, key: &Target) -> Option<NsState> {
        sh.lock().snapshot.namespaces.get(key).cloned()
    }

    /// A group that ends and comes back fast gets a new place; its old controller (or refresh),
    /// finishing late, changes nothing there and is told to stop.
    #[test]
    fn a_replaced_places_old_controller_changes_nothing() {
        let sh = shared();
        let key = Target::Socket("/nonexistent/g3d-gen.sock".into());
        let old = place_at(&sh, &key);
        assert!(sh.begin_attempt(&key, old).is_some());
        sh.lock().places.remove(&key);
        let new = place_at(&sh, &key);
        let err = Error::Start("the old connection ended".into());
        assert!(!sh.go_down(&key, old, &err, Some(1)));
        assert!(!sh.edit(&key, old, Edit::Remove("t1".into())));
        assert!(!sh.start_pending(&key, old));
        assert!(sh.begin_attempt(&key, old).is_none());
        assert!(sh.take_handoff(&key, old).is_err());
        // Both places are on their first connection: only the generation tells them apart.
        sh.lock().places.get_mut(&key).unwrap().refresh = Refresh::Running;
        let failed = Err(Error::Start("the old refresh failed".into()));
        assert!(!sh.refreshed(&key, old, 0, failed, 0).is_some());
        assert!(sh.lock().places[&key].refresh == Refresh::Running);
        assert_eq!(state(&sh, &key), Some(NsState::Connecting));
        assert!(sh.go_down(&key, new, &err, None));
        assert!(matches!(state(&sh, &key), Some(NsState::Down(_))));
    }

    #[test]
    fn watch_and_start_requests_start_for_local_and_updates_existing_place() {
        let sh = Arc::new(shared());
        let local = Target::Socket("/nonexistent/g3d-watch-start.sock".into());
        let gen = place_at(&sh, &local);
        assert!(!sh.lock().places[&local].start_wanted);
        watch(&sh, &local, true, true);
        assert!(sh.lock().places[&local].pinned);
        assert!(sh.lock().places[&local].start_wanted);
        assert_eq!(sh.begin_attempt(&local, gen), Some((1, true, 0)));
        // Consumed by begin_attempt.
        assert!(!sh.lock().places[&local].start_wanted);

        // Remote BusStream targets never ask to start a local daemon.
        // Seed the place directly (no controller thread) so begin_attempt cannot race the assert.
        let remote = Target::bus_stream("/nonexistent/stream.sock", "peer", "agents");
        let dir = TerminalDirectory::new(HubOptions::default(), Arc::new(|| {}));
        place_at(&dir.shared, &remote);
        dir.watch_and_start(&remote);
        assert!(!dir.shared.lock().places[&remote].start_wanted);
    }
}

#[cfg(test)]
mod verify_directory;
