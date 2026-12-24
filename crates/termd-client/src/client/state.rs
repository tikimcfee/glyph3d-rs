//! Internal shared connection state, subscription table, dial control, and request tracking.

use super::types::{Error, TerminalsFollowEvent};
use crate::frame::{self, ty};
use crate::msg::{Mode, Op, Request, Role, Size, StateEvent, Subscribe, Welcome};
use crate::Subscription;
use local_sock::sync::Locked;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

/// The most input requests sent without waiting ([`TermdHandle::send_key`](super::TermdHandle::send_key),
/// [`TermdHandle::send_mouse`](super::TermdHandle::send_mouse)) that may be unanswered at once.
/// The next one waits for its own answer, and answers come in order, so that wait is for all of
/// them: a daemon or a link that falls behind holds the sender back instead of growing the table
/// of pending requests.
pub(super) const MAX_UNANSWERED_INPUT: usize = 64;

#[derive(Clone, Debug)]
pub(super) struct TrackedSub {
    pub(super) id: String,
    pub(super) handle: u32,
    pub(super) mode: Mode,
    /// Role requested at subscribe time. For `state_events == true` handles, reconnect always
    /// re-subscribes as `Role::Watch` (if `Watch`) or `Role::Attach` so `term-session`'s single
    /// ownership-recovery controller decides transient recall or durable-owner reclaim.
    pub(super) role: Role,
    pub(super) history_rows: u32,
    pub(super) flow: Option<crate::Flow>,
    pub(super) viewport: Option<Size>,
    pub(super) state_events: bool,
    /// Per-handle suspend flag ONLY (`wall.hide` / `Op::Suspend { handle }`). Orthogonal to
    /// `SubTable.conn_suspended` (`Op::Suspend { all: true }`), matching `g3d-termd`
    /// (`is_suspended = handle_suspended || conn_suspended`).
    pub(super) handle_suspended: bool,
    pub(super) last_created_at: Option<u64>,
    /// Leading-edge `pace_hz` requested for `Mode::Cells` (replayed across reconnects).
    pub(super) pace_hz: Option<u16>,
}

/// Snapshot of subscriptions and follows captured before issuing a pipelined reconnect burst.
pub(super) struct RestorePlan {
    pub(super) subs: Vec<TrackedSub>,
    pub(super) status_follow: Option<Option<u64>>,
    pub(super) terminals_follow: bool,
    pub(super) conn_suspended: bool,
}

pub(super) struct SubTable {
    pub(super) by_handle: BTreeMap<u32, TrackedSub>,
    pub(super) status_follow: Option<Option<u64>>,
    pub(super) terminals_follow: bool,
    /// Connection-wide suspend flag (`Op::Suspend { all: Some(true), suspended }`), orthogonal to
    /// per-handle [`TrackedSub::handle_suspended`].
    pub(super) conn_suspended: bool,
}

impl SubTable {
    pub(super) fn new() -> Self {
        Self {
            by_handle: BTreeMap::new(),
            status_follow: None,
            terminals_follow: false,
            conn_suspended: false,
        }
    }

    pub(super) fn insert_subscription(&mut self, tracked: TrackedSub) {
        self.by_handle.insert(tracked.handle, tracked);
    }

    pub(super) fn remove_handle(&mut self, handle: u32) {
        self.by_handle.remove(&handle);
    }

    pub(super) fn set_viewport(&mut self, handle: u32, viewport: Size) {
        if let Some(tracked) = self.by_handle.get_mut(&handle) {
            tracked.viewport = Some(viewport);
        }
    }

    pub(super) fn set_suspend(&mut self, handle: Option<u32>, all: bool, suspended: bool) {
        if all {
            self.conn_suspended = suspended;
        } else if let Some(h) = handle {
            if let Some(tracked) = self.by_handle.get_mut(&h) {
                tracked.handle_suspended = suspended;
            }
        }
    }

    pub(super) fn set_pace(&mut self, handle: Option<u32>, all: bool, hz: u16) {
        if all {
            for tracked in self.by_handle.values_mut() {
                tracked.pace_hz = Some(hz);
            }
        } else if let Some(h) = handle {
            if let Some(tracked) = self.by_handle.get_mut(&h) {
                tracked.pace_hz = Some(hz);
            }
        }
    }

    pub(super) fn update_from_state_event(&mut self, handle: u32, state: &StateEvent) {
        if let Some(tracked) = self.by_handle.get_mut(&handle) {
            tracked.last_created_at = Some(state.created_at);
            // Do NOT copy `state.you.suspended` into `handle_suspended`: `you.suspended`
            // is the effective `handle_suspended || conn_suspended` OR.
            tracked.viewport = state.you.viewport;
        }
    }

    pub(super) fn update_legacy_role(&mut self, handle: u32, role: Role) {
        if let Some(tracked) = self.by_handle.get_mut(&handle) {
            if !tracked.state_events {
                tracked.role = role;
            }
        }
    }

    pub(super) fn is_cells_handle(&self, handle: u32) -> bool {
        self.by_handle
            .get(&handle)
            .is_some_and(|t| t.mode == Mode::Cells)
    }

    pub(super) fn has_restore_targets(&self) -> bool {
        !self.by_handle.is_empty() || self.status_follow.is_some() || self.terminals_follow
    }

    pub(super) fn snapshot_for_restore(&self) -> RestorePlan {
        RestorePlan {
            subs: self.by_handle.values().cloned().collect(),
            status_follow: self.status_follow,
            terminals_follow: self.terminals_follow,
            conn_suspended: self.conn_suspended,
        }
    }
}

/// Synchronizes the reader control socket with client close and in-flight reconnect redials.
///
/// `closed_by_client`, `dialing`, and `redial_requested` are always mutated under `reader_ctl`'s
/// lock so a dial in progress either observes a close/redial or has its socket shut down by the
/// caller requesting it.
pub(super) struct DialControl {
    reader_ctl: Mutex<Option<UnixStream>>,
    closed_by_client: AtomicBool,
    dialing: AtomicBool,
    redial_requested: AtomicBool,
}

impl DialControl {
    pub(super) fn new(ctl_sock: UnixStream) -> Self {
        Self {
            reader_ctl: Mutex::new(Some(ctl_sock)),
            closed_by_client: AtomicBool::new(false),
            dialing: AtomicBool::new(false),
            redial_requested: AtomicBool::new(false),
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        self.closed_by_client.load(Ordering::Acquire)
    }

    pub(super) fn clear(&self) {
        let mut guard = self.reader_ctl.locked();
        *guard = None;
    }

    /// Registers `ctl` for an in-flight reconnect dial; returns `false` if the client closed first.
    pub(super) fn begin_dial(&self, ctl: UnixStream) -> bool {
        let mut guard = self.reader_ctl.locked();
        if self.closed_by_client.load(Ordering::SeqCst) {
            return false;
        }
        self.redial_requested.store(false, Ordering::SeqCst);
        self.dialing.store(true, Ordering::SeqCst);
        *guard = Some(ctl);
        true
    }

    /// Finishes an in-flight reconnect dial, returning `(closed_by_client, redial_requested)`.
    pub(super) fn finish_dial(&self) -> (bool, bool) {
        let mut guard = self.reader_ctl.locked();
        self.dialing.store(false, Ordering::SeqCst);
        let redial = self.redial_requested.swap(false, Ordering::SeqCst);
        let closed = self.closed_by_client.load(Ordering::SeqCst);
        if closed || redial {
            *guard = None;
        }
        (closed, redial)
    }

    /// Installs `ctl` as the live reader control socket; returns `false` if the client closed first.
    pub(super) fn install_live(&self, ctl: UnixStream) -> bool {
        let mut guard = self.reader_ctl.locked();
        if self.closed_by_client.load(Ordering::SeqCst) {
            return false;
        }
        *guard = Some(ctl);
        true
    }

    /// Aborts an in-flight reconnect dial by shutting down its control socket.
    pub(super) fn request_redial(&self) -> bool {
        let mut guard = self.reader_ctl.locked();
        if !self.dialing.load(Ordering::SeqCst) || self.closed_by_client.load(Ordering::SeqCst) {
            return false;
        }
        self.redial_requested.store(true, Ordering::SeqCst);
        if let Some(stream) = guard.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        true
    }

    /// Marks the connection closed by the client and shuts down the active reader control socket.
    pub(super) fn close(&self) {
        let mut ctl = self.reader_ctl.locked();
        self.closed_by_client.store(true, Ordering::SeqCst);
        if let Some(stream) = ctl.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

/// Records an announced intentional namespace exit with Release/Acquire pairing between the
/// optional reason string and the atomic flag.
pub(super) struct NamespaceExit {
    exiting: AtomicBool,
    reason: Mutex<Option<String>>,
}

impl NamespaceExit {
    pub(super) fn new() -> Self {
        Self {
            exiting: AtomicBool::new(false),
            reason: Mutex::new(None),
        }
    }

    pub(super) fn record(&self, exit_reason: Option<String>) {
        {
            let mut why = self.reason.locked();
            *why = exit_reason;
        }
        self.exiting.store(true, Ordering::Release);
    }

    pub(super) fn reason_if_exiting(&self) -> Option<Option<String>> {
        if !self.exiting.load(Ordering::Acquire) {
            return None;
        }
        Some(self.reason.locked().clone())
    }
}

#[derive(Clone, Debug)]
pub(super) struct DisconnectFatal {
    pub(super) restart: bool,
    pub(super) code: Option<String>,
    pub(super) message: String,
}

impl DisconnectFatal {
    /// An unplanned end: nobody announced a restart.
    pub(super) fn new(code: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            restart: false,
            code: code.map(str::to_owned),
            message: message.into(),
        }
    }

    pub(super) fn to_error(&self) -> Error {
        Error::Disconnected {
            restart: self.restart,
            code: self.code.clone(),
            message: self.message.clone(),
        }
    }
}

/// Subscription parameters stashed on a pending `Op::Subscribe` until its `REPLY` arrives.
pub(super) struct SubscribeTrack {
    pub(super) id: String,
    pub(super) mode: Mode,
    pub(super) role: Role,
    pub(super) history_rows: u32,
    pub(super) flow: Option<crate::Flow>,
    pub(super) viewport: Option<Size>,
    pub(super) state_events: bool,
    pub(super) suspended: bool,
    pub(super) last_created_at: Option<u64>,
    pub(super) pace_hz: Option<u16>,
}

impl SubscribeTrack {
    pub(super) fn from_subscribe(opts: &Subscribe) -> Self {
        Self {
            id: opts.id.clone(),
            mode: opts.mode,
            role: opts.role,
            history_rows: opts.history_rows.unwrap_or(0),
            flow: opts.flow,
            viewport: opts.viewport,
            state_events: opts.state_events.unwrap_or(false),
            suspended: opts.suspended.unwrap_or(false),
            last_created_at: opts.last_created_at,
            pace_hz: opts.pace_hz,
        }
    }

    pub(super) fn into_tracked(self, sub: &Subscription) -> TrackedSub {
        TrackedSub {
            id: self.id,
            handle: sub.handle,
            mode: self.mode,
            role: if self.state_events {
                self.role
            } else {
                sub.role
            },
            history_rows: self.history_rows,
            flow: self.flow,
            viewport: self.viewport,
            state_events: self.state_events,
            handle_suspended: self.suspended,
            last_created_at: sub.created_at.or(self.last_created_at),
            pace_hz: self.pace_hz,
        }
    }
}

/// Pure transport-level subscription table effects applied in wire order on `REPLY`.
/// Never guesses or mutates role, owner, lease, or PTY size.
pub(super) enum PendingEffect {
    None,
    Subscribe(Box<SubscribeTrack>),
    Unsubscribe {
        handle: u32,
    },
    Viewport {
        handle: u32,
        viewport: Size,
    },
    Suspend {
        handle: Option<u32>,
        all: bool,
        suspended: bool,
    },
    SetPace {
        handle: Option<u32>,
        all: bool,
        hz: u16,
    },
    StatusFollow {
        interval_ms: Option<u64>,
    },
    StatusUnfollow,
    TerminalsFollow {
        tx: mpsc::Sender<TerminalsFollowEvent>,
    },
    TerminalsUnfollow,
}

pub(super) struct PendingReq {
    pub(super) reply: ReplyTo,
    pub(super) effect: PendingEffect,
}

/// Where a request's answer goes.
pub(super) enum ReplyTo {
    /// A caller is blocked in [`TermdHandle::wait`](super::TermdHandle::wait) for it.
    Waiter(mpsc::SyncSender<Result<Vec<u8>, Error>>),
    /// Nobody waits ([`TermdHandle::send_key`](super::TermdHandle::send_key)): a refusal, or the
    /// connection dropping first, is handed to this on the reader thread.
    Detached(Box<dyn FnOnce(Error) + Send>),
}

impl ReplyTo {
    pub(super) fn is_detached(&self) -> bool {
        matches!(self, ReplyTo::Detached(_))
    }

    /// Hands over the answer. Never call it holding one of [`Shared`]'s locks: a detached
    /// request's callback is the caller's code.
    pub(super) fn deliver(self, outcome: Result<Vec<u8>, Error>) {
        match self {
            ReplyTo::Waiter(tx) => {
                let _ = tx.send(outcome);
            }
            ReplyTo::Detached(on_failed) => {
                if let Err(err) = outcome {
                    on_failed(err);
                }
            }
        }
    }
}

/// Requests that go out in one write, so nothing can land between them.
#[derive(Default)]
pub(super) struct Burst {
    pub(super) bytes: Vec<u8>,
    pub(super) pending: Vec<(u64, PendingReq)>,
}

/// The caller's end of one sent request.
pub(super) struct AwaitedReply {
    pub(super) req: u64,
    pub(super) name: &'static str,
    pub(super) rx: mpsc::Receiver<Result<Vec<u8>, Error>>,
}

pub(super) struct ConnState {
    pub(super) pending: HashMap<u64, PendingReq>,
    /// How many of `pending` are [`ReplyTo::Detached`].
    pub(super) detached: usize,
    /// Subscribes whose caller stopped waiting (the request timeout) before the daemon
    /// answered. The daemon may still grant one; its late answer is then the only word of a
    /// subscription nobody holds, and is answered with an unsubscribe.
    pub(super) abandoned_subscribes: HashSet<u64>,
    pub(super) reconnecting: bool,
    pub(super) fatal: Option<DisconnectFatal>,
}

impl ConnState {
    pub(super) fn new() -> Self {
        Self {
            pending: HashMap::new(),
            detached: 0,
            abandoned_subscribes: HashSet::new(),
            reconnecting: false,
            fatal: None,
        }
    }

    pub(super) fn take_pending(&mut self, req: u64) -> Option<PendingReq> {
        let pending = self.pending.remove(&req)?;
        if pending.reply.is_detached() {
            self.detached -= 1;
        }
        Some(pending)
    }

    pub(super) fn take_all_pending(&mut self) -> Vec<PendingReq> {
        self.detached = 0;
        // The connection they were asked on is gone, and their subscriptions with it.
        self.abandoned_subscribes.clear();
        self.pending.drain().map(|(_, pending)| pending).collect()
    }
}

pub(super) struct Shared {
    pub(super) writer: Mutex<Option<UnixStream>>,
    pub(super) dial_ctl: DialControl,
    pub(super) welcome: Mutex<Welcome>,
    pub(super) max_frame: AtomicU64,
    pub(super) next_req: AtomicU64,
    pub(super) conn: Mutex<ConnState>,
    pub(super) conn_cv: Condvar,
    pub(super) subs: Mutex<SubTable>,
    pub(super) terminals_follow_tx: Mutex<Option<mpsc::Sender<TerminalsFollowEvent>>>,
    /// A stop is out: the daemon's EOF that follows is no loss. Apart from `closed_by_client`,
    /// which would end a reconnect the stop waits for.
    pub(super) stopping: AtomicBool,
    pub(super) namespace_exit: NamespaceExit,
    pub(super) request_timeout_ms: AtomicU64,
}

impl Shared {
    pub(super) fn new(
        writer_sock: UnixStream,
        ctl_sock: UnixStream,
        welcome: Welcome,
        request_timeout: Duration,
    ) -> Self {
        let max_frame = welcome.max_frame;
        let req_ms = u64::try_from(request_timeout.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        Self {
            writer: Mutex::new(Some(writer_sock)),
            dial_ctl: DialControl::new(ctl_sock),
            welcome: Mutex::new(welcome),
            max_frame: AtomicU64::new(max_frame),
            next_req: AtomicU64::new(1),
            conn: Mutex::new(ConnState::new()),
            conn_cv: Condvar::new(),
            subs: Mutex::new(SubTable::new()),
            terminals_follow_tx: Mutex::new(None),
            stopping: AtomicBool::new(false),
            namespace_exit: NamespaceExit::new(),
            request_timeout_ms: AtomicU64::new(req_ms),
        }
    }

    /// Marks the connection closed by this client and shuts its sockets, which ends the reader and
    /// wakes callers waiting out a reconnect. The flag is set under the `reader_ctl` lock, so a
    /// dial in progress either sees it or has its socket shut here.
    pub(super) fn shut_down(&self) {
        self.dial_ctl.close();
        self.conn_cv.notify_all();
        let mut guard = self.writer.locked();
        if let Some(stream) = guard.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    pub(super) fn request_timeout(&self) -> Duration {
        Duration::from_millis(self.request_timeout_ms.load(Ordering::Relaxed).max(1))
    }

    pub(super) fn max_frame_bytes(&self) -> usize {
        let val = self.max_frame.load(Ordering::Relaxed) as usize;
        if val > 0 {
            val
        } else {
            frame::DEFAULT_MAX_FRAME
        }
    }

    pub(super) fn next_req_id(&self) -> u64 {
        self.next_req.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn update_welcome(&self, welcome: Welcome) {
        let max_frame = welcome.max_frame;
        *self.welcome.locked() = welcome;
        if max_frame > 0 {
            self.max_frame.store(max_frame, Ordering::Relaxed);
        }
    }
}

pub(super) fn encode_request(req: u64, op: Op) -> Vec<u8> {
    frame::encode_json(ty::REQUEST, 0, &Request { req, op })
}

/// Writes `op` without waiting for its reply (the reader drops replies nobody waits on).
pub(super) fn send_fire_and_forget(shared: &Arc<Shared>, op: Op) {
    let req = shared.next_req_id();
    let wire_bytes = encode_request(req, op);
    if let Ok(mut guard) = shared.writer.try_lock() {
        if let Some(stream) = guard.as_mut() {
            let _ = stream.write_all(&wire_bytes);
        }
        return;
    }
    let shared_clone = Arc::clone(shared);
    let _ = thread::Builder::new()
        .name("termd-fire-and-forget".into())
        .spawn(move || {
            let mut guard = shared_clone.writer.locked();
            if let Some(stream) = guard.as_mut() {
                let _ = stream.write_all(&wire_bytes);
            }
        });
}

pub(super) fn begin_reconnecting(
    shared: &Shared,
    restart: bool,
    code: Option<&str>,
    message: &str,
) {
    let dropped = {
        let mut state = shared.conn.locked();
        state.reconnecting = true;
        state.take_all_pending()
    };
    for pending in dropped {
        pending.reply.deliver(Err(Error::Disconnected {
            restart,
            code: code.map(str::to_owned),
            message: message.to_owned(),
        }));
    }
}

pub(super) fn fail_all_pending(
    shared: &Shared,
    restart: bool,
    code: Option<&str>,
    message: &str,
    permanent: bool,
) {
    let mut state = shared.conn.locked();
    state.reconnecting = false;
    let code_owned = code.map(str::to_owned);
    if permanent {
        state.fatal = Some(DisconnectFatal {
            restart,
            code: code_owned.clone(),
            message: message.to_owned(),
        });
    }
    let dropped = state.take_all_pending();
    shared.conn_cv.notify_all();
    drop(state);
    for pending in dropped {
        pending.reply.deliver(Err(Error::Disconnected {
            restart,
            code: code_owned.clone(),
            message: message.to_owned(),
        }));
    }
    if permanent {
        let mut tx_slot = shared.terminals_follow_tx.locked();
        *tx_slot = None;
    }
}
