//! Hub-side outbound async IO queues (`AsyncCmdQueue`, `AckQueue`), paste serialization
//! (`PasteCoordinator`), and background dispatch workers.

use super::types::{SessionShared, TakeRefusal};
use crate::inbox::{SessionInbox, WorkerControl};
use local_sock::sync::Locked;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use termd_client::{
    code, Error, Key, Mouse, Role, Suspend, TakeOptions, TermdHandle, View, WelcomeExt,
};

/// Non-blocking fire-and-forget commands dispatched from UI callbacks onto the hub's IO worker.
pub(crate) enum AsyncCmd {
    Key {
        handle: u32,
        id: String,
        key: Key,
    },
    Mouse {
        handle: u32,
        id: String,
        mouse: Mouse,
    },
    Resize {
        handle: u32,
        id: String,
        cols: u16,
        rows: u16,
        take_first: bool,
        take_opts: TakeOptions,
        shared: Arc<SessionShared>,
        wake: Arc<dyn Fn() + Send + Sync>,
    },
    Input {
        handle: u32,
        id: String,
        bytes: Vec<u8>,
    },
    Paste {
        handle: u32,
        id: String,
        text: String,
    },
    PasteDone {
        handle: u32,
        gen: u64,
    },
    View {
        handle: u32,
        id: String,
        view: View,
        inbox: Arc<SessionInbox>,
    },
    Repaint {
        handle: u32,
        id: String,
        shared: Arc<SessionShared>,
        inbox: Option<Arc<SessionInbox>>,
    },
    Take {
        handle: u32,
        id: String,
        opts: TakeOptions,
        silent_refusal: bool,
        reclaim_durable: bool,
        shared: Arc<SessionShared>,
        inbox: Arc<SessionInbox>,
        wake: Arc<dyn Fn() + Send + Sync>,
    },
    Release {
        handle: u32,
        id: String,
        restore: Option<(u16, u16)>,
        inbox: Arc<SessionInbox>,
    },
    Viewport {
        handle: u32,
        id: String,
        cols: u16,
        rows: u16,
    },
    Suspend {
        req: Suspend,
    },
    SetPace {
        handle: u32,
        id: String,
        hz: u16,
    },
    Kill {
        id: String,
    },
    Unsubscribe {
        handle: u32,
    },
    /// Answered once every command queued before it has been sent and replied to.
    Barrier {
        done: std::sync::mpsc::SyncSender<()>,
    },
}

struct AsyncQueueState {
    cmds: VecDeque<AsyncCmd>,
    closed: bool,
}

/// IO sliding-window acks (`FRAME_ACK`, protocol 1.15) waiting to be written: accumulated per
/// handle (saturating on add, never deduplicated to 1) and flushed in one socket write by a
/// dedicated thread ([`run_ack_worker`], `"term-session-ack"`).
///
/// Separate from [`AsyncCmdQueue`]: the command thread blocks on request replies (e.g. a heavy
/// resize or stalled daemon RPC), which must never hold back IO window replenishment.
pub(crate) struct AckQueue {
    state: Mutex<AckState>,
    cv: Condvar,
}

struct AckState {
    order: Vec<u32>,
    counts: HashMap<u32, u32>,
    closed: bool,
}

impl AckQueue {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(AckState {
                order: Vec::new(),
                counts: HashMap::new(),
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }

    /// Accumulates `count` IO-window acks for `handle` (`count == 0` is ignored).
    pub(crate) fn push(&self, handle: u32, count: u32) {
        if count == 0 {
            return;
        }
        let mut guard = self.state.locked();
        if guard.closed {
            return;
        }
        let was_empty = guard.order.is_empty();
        match guard.counts.entry(handle) {
            std::collections::hash_map::Entry::Occupied(mut e) => {
                *e.get_mut() = e.get().saturating_add(count);
            }
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(count);
                guard.order.push(handle);
            }
        }
        if was_empty {
            self.cv.notify_one();
        }
    }

    /// Waits for pending acks and takes them all as `(handle, count)` pairs. `None` once closed.
    pub(crate) fn take(&self) -> Option<Vec<(u32, u32)>> {
        let mut guard = self.state.locked();
        while guard.order.is_empty() && !guard.closed {
            guard = self.cv.wait(guard).unwrap_or_else(PoisonError::into_inner);
        }
        if guard.closed {
            return None;
        }
        let order = std::mem::take(&mut guard.order);
        let mut counts = std::mem::take(&mut guard.counts);
        let out = order
            .into_iter()
            .filter_map(|h| counts.remove(&h).filter(|&c| c > 0).map(|c| (h, c)))
            .collect();
        Some(out)
    }

    pub(crate) fn close(&self) {
        let mut guard = self.state.locked();
        guard.closed = true;
        self.cv.notify_all();
    }
}

/// Writes the hub's accumulated IO-window acks as they arrive, all pending handles in one write.
/// An ack that could not be written is not kept: the connection is going down, and re-subscribed
/// handles start with a fresh daemon window.
pub(crate) fn run_ack_worker(termd: TermdHandle, queue: Arc<AckQueue>) {
    while let Some(acks) = queue.take() {
        if let Err(e) = termd.frame_ack(&acks) {
            log::debug!("{} CELLS window ack(s) were not sent: {e}", acks.len());
        }
    }
}

/// Outbound async command queue preserving FIFO ordering while coalescing queued `Resize` and
/// `Viewport` and deduplicating queued `Repaint` per handle.
pub(crate) struct AsyncCmdQueue {
    state: Mutex<AsyncQueueState>,
    cv: Condvar,
}

impl AsyncCmdQueue {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(AsyncQueueState {
                cmds: VecDeque::with_capacity(32),
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }

    pub(crate) fn push(&self, cmd: AsyncCmd) {
        let mut guard = self.state.locked();
        if guard.closed {
            return;
        }
        match &cmd {
            AsyncCmd::Resize {
                handle,
                cols,
                rows,
                take_first,
                take_opts,
                ..
            } => {
                for existing in &mut guard.cmds {
                    if let AsyncCmd::Resize {
                        handle: h,
                        cols: existing_cols,
                        rows: existing_rows,
                        take_first: existing_take,
                        take_opts: existing_opts,
                        ..
                    } = existing
                    {
                        if h == handle {
                            *existing_cols = *cols;
                            *existing_rows = *rows;
                            if *take_first {
                                *existing_take = true;
                                *existing_opts = take_opts.clone();
                            }
                            if existing_opts.size.is_some() {
                                existing_opts.size = Some((*cols, *rows));
                            }
                            return;
                        }
                    }
                }
            }
            AsyncCmd::Repaint { handle, inbox, .. } => {
                for existing in &mut guard.cmds {
                    if let AsyncCmd::Repaint {
                        handle: h,
                        inbox: existing_inbox,
                        ..
                    } = existing
                    {
                        if h == handle {
                            // One request serves both askers, and whichever of them wants to
                            // hear of a failure still does.
                            if existing_inbox.is_none() {
                                existing_inbox.clone_from(inbox);
                            }
                            return;
                        }
                    }
                }
            }
            AsyncCmd::Viewport {
                handle, cols, rows, ..
            } => {
                for existing in &mut guard.cmds {
                    if let AsyncCmd::Viewport {
                        handle: h,
                        cols: existing_cols,
                        rows: existing_rows,
                        ..
                    } = existing
                    {
                        if h == handle {
                            *existing_cols = *cols;
                            *existing_rows = *rows;
                            return;
                        }
                    }
                }
            }
            AsyncCmd::SetPace { handle, hz, .. } => {
                for existing in &mut guard.cmds {
                    if let AsyncCmd::SetPace {
                        handle: h,
                        hz: existing_hz,
                        ..
                    } = existing
                    {
                        if h == handle {
                            *existing_hz = *hz;
                            return;
                        }
                    }
                }
            }
            _ => {}
        }
        guard.cmds.push_back(cmd);
        self.cv.notify_one();
    }

    pub(crate) fn pop(&self) -> Option<AsyncCmd> {
        let mut guard = self.state.locked();
        while guard.cmds.is_empty() && !guard.closed {
            guard = self.cv.wait(guard).unwrap_or_else(PoisonError::into_inner);
        }
        guard.cmds.pop_front()
    }

    pub(crate) fn close(&self) {
        let mut guard = self.state.locked();
        guard.closed = true;
        self.cv.notify_all();
    }
}

struct ActivePaste {
    gen: u64,
    held: VecDeque<AsyncCmd>,
}

/// Per-handle paste isolator for [`run_async_cmd_worker`]: runs each handle's paste on a
/// dedicated thread while holding subsequent input for that handle in FIFO order without
/// blocking other terminals on the hub.
struct PasteCoordinator {
    active: HashMap<u32, ActivePaste>,
    next_gen: u64,
}

impl PasteCoordinator {
    fn new() -> Self {
        Self {
            active: HashMap::new(),
            next_gen: 1,
        }
    }

    fn dispatch_input(&mut self, termd: &TermdHandle, handle: u32, cmd: AsyncCmd) {
        if let Some(ap) = self.active.get_mut(&handle) {
            ap.held.push_back(cmd);
        } else {
            send_immediate_input(termd, cmd);
        }
    }

    fn dispatch_paste(
        &mut self,
        termd: &TermdHandle,
        queue: &Arc<AsyncCmdQueue>,
        handle: u32,
        id: String,
        text: String,
    ) {
        if let Some(ap) = self.active.get_mut(&handle) {
            ap.held.push_back(AsyncCmd::Paste { handle, id, text });
        } else {
            self.start_paste(termd, queue, handle, id, text, VecDeque::new());
        }
    }

    fn on_paste_done(
        &mut self,
        termd: &TermdHandle,
        queue: &Arc<AsyncCmdQueue>,
        handle: u32,
        gen: u64,
    ) {
        if self.active.get(&handle).is_some_and(|ap| ap.gen == gen) {
            let mut ap = self.active.remove(&handle).expect("checked above");
            while let Some(next) = ap.held.pop_front() {
                match next {
                    AsyncCmd::Paste { handle, id, text } => {
                        self.start_paste(termd, queue, handle, id, text, ap.held);
                        break;
                    }
                    other => send_immediate_input(termd, other),
                }
            }
        }
    }

    fn remove_handle(&mut self, handle: u32) {
        self.active.remove(&handle);
    }

    fn start_paste(
        &mut self,
        termd: &TermdHandle,
        queue: &Arc<AsyncCmdQueue>,
        handle: u32,
        id: String,
        text: String,
        held: VecDeque<AsyncCmd>,
    ) {
        let gen = self.next_gen;
        self.next_gen = self.next_gen.wrapping_add(1);
        let termd_bg = termd.clone();
        let queue_bg = Arc::clone(queue);
        let id_for_log = id.clone();
        match thread::Builder::new()
            .name("term-paste".into())
            .spawn(move || {
                if let Err(e) = termd_bg.paste(handle, &text) {
                    log::warn!("terminal {id}: paste was not sent: {e}");
                }
                queue_bg.push(AsyncCmd::PasteDone { handle, gen });
            }) {
            Ok(_) => {
                self.active.insert(handle, ActivePaste { gen, held });
            }
            Err(e) => {
                log::warn!("terminal {id_for_log}: could not spawn paste worker: {e}");
                for pending in held {
                    match pending {
                        AsyncCmd::Paste {
                            id: dropped_id,
                            text: dropped_text,
                            ..
                        } => {
                            log::warn!(
                                "terminal {dropped_id}: dropping queued paste ({} bytes) after paste worker spawn failure",
                                dropped_text.len()
                            );
                        }
                        other => send_immediate_input(termd, other),
                    }
                }
            }
        }
    }
}

/// Writes one input event and goes on without the daemon's answer to it: this thread serves every
/// terminal of the hub, and waiting made each key cost a round trip to the daemon before the next
/// key of any terminal could be written (the trip is a network's when the daemon is on another
/// host). The daemon takes a connection's requests in order, so the events still arrive as typed.
fn send_immediate_input(termd: &TermdHandle, cmd: AsyncCmd) {
    match cmd {
        AsyncCmd::Key { handle, id, key } => {
            let refused = {
                let (id, code) = (id.clone(), key.code.clone());
                move |e| log::warn!("terminal {id}: key {code:?} was not sent: {e}")
            };
            if let Err(e) = termd.send_key(handle, &key, refused) {
                log::warn!("terminal {id}: key {:?} was not sent: {e}", key.code);
            }
        }
        AsyncCmd::Mouse { handle, id, mouse } => {
            let refused = {
                let id = id.clone();
                move |e| log::warn!("terminal {id}: mouse event was not sent: {e}")
            };
            if let Err(e) = termd.send_mouse(handle, &mouse, refused) {
                log::warn!("terminal {id}: mouse event was not sent: {e}");
            }
        }
        AsyncCmd::Input { handle, id, bytes } => {
            if let Err(e) = termd.input(handle, &bytes) {
                log::warn!("terminal {id}: input was not sent: {e}");
            }
        }
        _ => {}
    }
}

/// Runs outbound async RPCs without ever mutating `PublishedMeta` (single-writer invariant:
/// replies only push onto `pending_notices`/`pending_take_refusals` or post `WorkerControl`
/// reset signals to `SessionWorker`).
pub(crate) fn run_async_cmd_worker(termd: TermdHandle, queue: Arc<AsyncCmdQueue>) {
    let mut pastes = PasteCoordinator::new();

    while let Some(cmd) = queue.pop() {
        match cmd {
            AsyncCmd::Key { handle, .. }
            | AsyncCmd::Mouse { handle, .. }
            | AsyncCmd::Input { handle, .. } => {
                pastes.dispatch_input(&termd, handle, cmd);
            }
            AsyncCmd::Paste { handle, id, text } => {
                pastes.dispatch_paste(&termd, &queue, handle, id, text);
            }
            AsyncCmd::PasteDone { handle, gen } => {
                pastes.on_paste_done(&termd, &queue, handle, gen);
            }
            AsyncCmd::Resize {
                handle,
                id,
                cols,
                rows,
                take_first,
                take_opts,
                shared,
                wake,
            } => AsyncResizeReq {
                handle,
                id: &id,
                cols,
                rows,
                take_first,
                take_opts: &take_opts,
                shared: &shared,
                wake: &*wake,
            }
            .execute(&termd),
            AsyncCmd::View {
                handle,
                id,
                view,
                inbox,
            } => match termd.view(handle, view) {
                Ok(reply) => {
                    inbox.push_control(WorkerControl::ViewReply {
                        offset: reply.offset,
                        max: reply.max,
                    });
                }
                Err(e) => log::debug!("terminal {id}: view did not move: {e}"),
            },
            AsyncCmd::Repaint {
                handle,
                id,
                shared,
                inbox,
            } => {
                shared
                    .counters
                    .repaints_sent
                    .fetch_add(1, Ordering::Relaxed);
                if let Err(e) = termd.repaint(handle) {
                    if let Some(inbox) = inbox {
                        inbox.push_control(WorkerControl::RepaintFailed);
                    }
                    if !matches!(e, Error::Disconnected { .. }) && !id.is_empty() {
                        log::debug!("terminal {id}: repaint was refused: {e}");
                    }
                }
            }
            AsyncCmd::Take {
                handle,
                id,
                opts,
                silent_refusal,
                reclaim_durable,
                shared,
                inbox,
                wake,
            } => AsyncTakeReq {
                handle,
                id: &id,
                opts: &opts,
                silent_refusal,
                reclaim_durable,
                shared: &shared,
                inbox: &inbox,
                wake: &*wake,
            }
            .execute(&termd),
            AsyncCmd::Release {
                handle,
                id,
                restore,
                inbox,
            } => {
                if let Err(e) = termd.release(handle, restore) {
                    log::debug!("terminal {id}: release was refused: {e}");
                }
                // Reset point (3): explicit release reply (ok or wire error) clears ownership flags.
                inbox.push_control(WorkerControl::ClearOwnershipOnRelease);
            }
            AsyncCmd::Viewport {
                handle,
                id,
                cols,
                rows,
            } => {
                if let Err(e) = termd.viewport(handle, cols, rows) {
                    if e.is_code(code::UNSUPPORTED) || e.is_code(code::UNKNOWN_OP) {
                        log::debug!("terminal {id}: viewport unsupported on peer: {e}");
                    } else {
                        log::warn!("terminal {id}: viewport {cols}x{rows} was refused: {e}");
                    }
                }
            }
            AsyncCmd::Suspend { req } => {
                if let Err(e) = termd.suspend(&req) {
                    if !matches!(e, Error::Disconnected { .. }) {
                        log::debug!("termd suspend {req:?} was refused: {e}");
                    }
                }
            }
            AsyncCmd::SetPace { handle, id, hz } => {
                if let Err(e) = termd.set_pace(handle, hz) {
                    if !matches!(e, Error::Disconnected { .. }) {
                        log::debug!("terminal {id}: set_pace({hz}) was refused: {e}");
                    }
                }
            }
            AsyncCmd::Kill { id } => {
                if let Err(e) = termd.kill(&id) {
                    log::warn!("terminal {id}: kill was refused: {e}");
                }
            }
            AsyncCmd::Unsubscribe { handle } => {
                pastes.remove_handle(handle);
                let _ = termd.unsubscribe(handle);
            }
            AsyncCmd::Barrier { done } => {
                let _ = done.try_send(());
            }
        }
    }
}

struct AsyncResizeReq<'a> {
    handle: u32,
    id: &'a str,
    cols: u16,
    rows: u16,
    take_first: bool,
    take_opts: &'a TakeOptions,
    shared: &'a SessionShared,
    wake: &'a (dyn Fn() + Send + Sync),
}

impl AsyncResizeReq<'_> {
    fn execute(self, termd: &TermdHandle) {
        let Self {
            handle,
            id,
            cols,
            rows,
            take_first,
            take_opts,
            shared,
            wake,
        } = self;
        if take_first {
            let welcome = termd.welcome();
            if (take_opts.if_vacant && !welcome.has_feature("take_if_vacant"))
                || (take_opts.transient && !welcome.has_feature("transient_take"))
            {
                log::debug!("terminal {id}: daemon lacks required take feature; skipping resize");
                return;
            }
            match termd.take_with(handle, take_opts) {
                Ok(reply) if reply.role != Role::Own => {
                    log::debug!(
                        "terminal {id}: take returned {:?}; skipping resize",
                        reply.role
                    );
                    let mut guard = shared.published.locked();
                    guard
                        .pending_notices
                        .push("owned by another viewer".to_owned());
                    let owner = guard.meta.owner.clone();
                    guard.pending_take_refusals.push(TakeRefusal {
                        code: code::OWNED.to_owned(),
                        message: "owned by another viewer".to_owned(),
                        owner,
                    });
                    drop(guard);
                    shared.has_news.store(true, Ordering::Release);
                    wake();
                    return;
                }
                Ok(_) => {
                    if take_opts.size == Some((cols, rows)) {
                        // Atomic take+resize already applied the requested dimensions.
                        shared.counters.resizes_sent.fetch_add(1, Ordering::Relaxed);
                        return;
                    }
                }
                Err(e) => {
                    log::debug!("terminal {id}: take before resize was refused: {e}");
                    let notice = format_take_refused(&e);
                    let mut guard = shared.published.locked();
                    guard.pending_notices.push(notice);
                    guard.pending_take_refusals.push(TakeRefusal {
                        code: e.code().unwrap_or("error").to_owned(),
                        message: e.to_string(),
                        owner: e.owner().cloned(),
                    });
                    drop(guard);
                    shared.has_news.store(true, Ordering::Release);
                    wake();
                    return;
                }
            }
        }
        shared.counters.resizes_sent.fetch_add(1, Ordering::Relaxed);
        if let Err(e) = termd.resize(handle, cols, rows) {
            log::warn!("terminal {id}: resize to {cols}x{rows} was refused: {e}");
            if matches!(
                e.code(),
                Some(code::NOT_OWNER | code::TOO_LARGE | code::READ_ONLY | code::OWNED)
            ) {
                let mut guard = shared.published.locked();
                guard.pending_take_refusals.push(TakeRefusal {
                    code: e.code().unwrap_or("error").to_owned(),
                    message: e.to_string(),
                    owner: e.owner().cloned(),
                });
                drop(guard);
                shared.has_news.store(true, Ordering::Release);
                wake();
            }
        }
    }
}

struct AsyncTakeReq<'a> {
    handle: u32,
    id: &'a str,
    opts: &'a TakeOptions,
    silent_refusal: bool,
    reclaim_durable: bool,
    shared: &'a SessionShared,
    inbox: &'a SessionInbox,
    wake: &'a (dyn Fn() + Send + Sync),
}

impl AsyncTakeReq<'_> {
    fn execute(self, termd: &TermdHandle) {
        let Self {
            handle,
            id,
            opts,
            silent_refusal,
            reclaim_durable,
            shared,
            inbox,
            wake,
        } = self;
        if let Err(e) = termd.take_with(handle, opts) {
            log::debug!("terminal {id}: take was refused: {e}");
            // A refused hold leaves no lease of the caller's to keep.
            if opts.transient && !opts.recall {
                shared.flags.caller_lease.store(false, Ordering::Release);
            }
            if opts.recall
                && matches!(
                    e.code(),
                    Some(
                        code::NO_LEASE
                            | code::OWNED
                            | code::READ_ONLY
                            | code::BAD_REQUEST
                            | code::UNSUPPORTED
                    )
                )
            {
                inbox.push_control(WorkerControl::RecallRefused);
            } else if reclaim_durable && matches!(e, Error::Wire(_)) {
                inbox.push_control(WorkerControl::DurableReclaimRefused);
            }
            if !silent_refusal {
                let mut guard = shared.published.locked();
                guard.pending_take_refusals.push(TakeRefusal {
                    code: e.code().unwrap_or("error").to_owned(),
                    message: e.to_string(),
                    owner: e.owner().cloned(),
                });
                drop(guard);
                shared.has_news.store(true, Ordering::Release);
                wake();
            }
        }
    }
}

fn format_take_refused(err: &termd_client::Error) -> String {
    match err.code() {
        Some(termd_client::code::OWNED) => match err.owner() {
            Some(owner) if !owner.client.is_empty() => format!("owned by {}", owner.client),
            _ => "owned by another viewer".to_owned(),
        },
        Some(termd_client::code::NOT_OWNER | termd_client::code::REFUSED) => {
            "owned by another viewer".to_owned()
        }
        Some(termd_client::code::READ_ONLY) => "read-only session".to_owned(),
        _ => format!("resize refused: {err}"),
    }
}
