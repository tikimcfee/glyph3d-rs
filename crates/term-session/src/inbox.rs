//! Byte-bounded FIFO inbox between the hub router thread and a terminal's session thread.
//!
//! Bounding queued payload bytes (`max_bytes`) ensures a terminal flooded with `yes` cannot
//! accumulate unbounded memory on the client side even if CPU scheduling momentarily starves its
//! worker thread; backpressure propagates naturally to `termd-client`'s socket reader and
//! `g3d-termd`'s per-subscription queue.

use glyph_vt::Theme;
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};
use termd_client::Event;

/// Out-of-band control directives processed exclusively by `session_worker_loop` so the worker
/// stays the single writer of `TerminalView` and ownership recovery state.
#[derive(Clone, Debug)]
pub(crate) enum WorkerControl {
    /// Visibility change from per-panel `wall.hide`/`wall.show` or connection-wide window
    /// occlude/unocclude. When `awaiting_unsuspend` is true, pre-hide state is stale and must not
    /// trigger recall, durable reclaim, or resize until a post-unsuspend `EVENT state` with
    /// `you.suspended == false` arrives.
    Visibility {
        panel_visible: bool,
        window_suspended: bool,
        awaiting_unsuspend: bool,
    },
    /// Explicit `release` initiated or answered (ok or wire error — reset point 3).
    ClearOwnershipOnRelease,
    /// `take(recall)` refused (`no_lease`, `owned`, `read_only`, `bad_request`, `unsupported` —
    /// reset point 5).
    RecallRefused,
    /// `take(if_vacant)` durable wake reclaim refused.
    DurableReclaimRefused,
    /// User resize queued while `awaiting_unsuspend_state == true`; dispatched once the
    /// post-unsuspend `EVENT state` settles role/owner (or rejected with `NOT_OWNER` if demoted
    /// while hidden, so `wall-core` snaps the preview box back).
    DeferredResize {
        cols: u16,
        rows: u16,
        take_first: bool,
    },
    /// Scrollback view reply (`AsyncCmd::View` / `TerminalSession::view`) routed to the worker so
    /// `session_worker_loop` remains the sole writer of `PublishedMeta.scrollback`.
    ViewReply { offset: u64, max: u64 },
    /// Scrollback max rows reported by `status_follow`, routed to the worker so
    /// `session_worker_loop` remains the sole writer of `PublishedMeta.scrollback`.
    StatusScrollback { max: u64 },
    /// An async `Op::Repaint` request failed (timeout or refusal), routed back to the worker so
    /// `CellsState` clears `awaiting_resync` and can retry instead of latching frozen.
    RepaintFailed,
}

struct QueueState {
    items: VecDeque<Event>,
    queued_bytes: usize,
    pending_theme: Option<Theme>,
    controls: VecDeque<WorkerControl>,
    closed: bool,
}

pub(crate) struct SessionInbox {
    state: Mutex<QueueState>,
    not_empty: Condvar,
    not_full: Condvar,
    max_bytes: usize,
}

impl SessionInbox {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            state: Mutex::new(QueueState {
                items: VecDeque::with_capacity(64),
                queued_bytes: 0,
                pending_theme: None,
                controls: VecDeque::new(),
                closed: false,
            }),
            not_empty: Condvar::new(),
            not_full: Condvar::new(),
            max_bytes: max_bytes.max(4096),
        }
    }

    /// Pushes `event` into the session's FIFO queue, blocking only if unread data frames already
    /// exceed `max_bytes`. Returns `false` if the session was closed.
    pub(crate) fn push(&self, event: Event) -> bool {
        let weight = event_byte_weight(&event);
        let mut guard = self.state.lock().expect("inbox mutex poisoned");
        while !guard.closed
            && !guard.items.is_empty()
            && guard.queued_bytes + weight > self.max_bytes
        {
            guard = self.not_full.wait(guard).expect("inbox mutex poisoned");
        }
        if guard.closed {
            return false;
        }
        guard.queued_bytes += weight;
        guard.items.push_back(event);
        self.not_empty.notify_one();
        true
    }

    /// Pushes `event` without waiting for room, past `max_bytes` if need be (for stashed early
    /// frames replayed under the routing lock before the worker thread starts).
    pub(crate) fn push_unbounded(&self, event: Event) -> bool {
        let weight = event_byte_weight(&event);
        let mut guard = self.state.lock().expect("inbox mutex poisoned");
        if guard.closed {
            return false;
        }
        guard.queued_bytes += weight;
        guard.items.push_back(event);
        self.not_empty.notify_one();
        true
    }

    /// Pops up to `budget_bytes` of events without waiting, so the worker can feed `Vt` in
    /// bounded quanta and re-check the coalescing clock between batches.
    pub(crate) fn drain_batch(&self, out: &mut Vec<Event>, budget_bytes: usize) -> bool {
        let mut guard = self.state.lock().expect("inbox mutex poisoned");
        let mut taken_bytes = 0usize;
        let was_full = guard.queued_bytes >= self.max_bytes / 2;
        while let Some(front) = guard.items.front() {
            let weight = event_byte_weight(front);
            if !out.is_empty() && taken_bytes + weight > budget_bytes {
                break;
            }
            let ev = guard.items.pop_front().expect("checked front");
            guard.queued_bytes = guard.queued_bytes.saturating_sub(weight);
            taken_bytes += weight;
            out.push(ev);
            if taken_bytes >= budget_bytes {
                break;
            }
        }
        if was_full || guard.items.is_empty() {
            self.not_full.notify_all();
        }
        !guard.closed
            || !guard.items.is_empty()
            || guard.pending_theme.is_some()
            || !guard.controls.is_empty()
    }

    /// Queues a live [`Theme`] update for the session worker thread.
    pub(crate) fn set_theme(&self, theme: Theme) {
        let mut guard = self.state.lock().expect("inbox mutex poisoned");
        if guard.closed {
            return;
        }
        guard.pending_theme = Some(theme);
        self.not_empty.notify_one();
    }

    /// Takes the latest pending [`Theme`] update queued by the host, if any.
    pub(crate) fn take_theme(&self) -> Option<Theme> {
        let mut guard = self.state.lock().expect("inbox mutex poisoned");
        guard.pending_theme.take()
    }

    /// Queues a [`WorkerControl`] directive for `session_worker_loop` and wakes it immediately.
    pub(crate) fn push_control(&self, ctrl: WorkerControl) {
        let mut guard = self.state.lock().expect("inbox mutex poisoned");
        if guard.closed {
            return;
        }
        guard.controls.push_back(ctrl);
        self.not_empty.notify_one();
    }

    /// Drains all queued [`WorkerControl`] directives in FIFO order.
    pub(crate) fn drain_controls(&self, out: &mut Vec<WorkerControl>) {
        let mut guard = self.state.lock().expect("inbox mutex poisoned");
        out.extend(guard.controls.drain(..));
    }

    /// Returns `true` while unread wire events remain queued in `items`.
    pub(crate) fn has_queued_items(&self) -> bool {
        !self
            .state
            .lock()
            .expect("inbox mutex poisoned")
            .items
            .is_empty()
    }

    /// Waits for at least one event, theme update, or control directive to arrive, `deadline`
    /// (when `Some`) to pass, or closure. Returns `false` when closed and empty.
    pub(crate) fn wait_for_activity(&self, deadline: Option<Instant>) -> bool {
        let mut guard = self.state.lock().expect("inbox mutex poisoned");
        while guard.items.is_empty()
            && guard.pending_theme.is_none()
            && guard.controls.is_empty()
            && !guard.closed
        {
            match deadline {
                None => {
                    guard = self.not_empty.wait(guard).expect("inbox mutex poisoned");
                }
                Some(until) => {
                    let Some(remaining) = until.checked_duration_since(Instant::now()) else {
                        return true;
                    };
                    if remaining == Duration::ZERO {
                        return true;
                    }
                    let (next_guard, timed_out) = self
                        .not_empty
                        .wait_timeout(guard, remaining)
                        .expect("inbox mutex poisoned");
                    guard = next_guard;
                    if timed_out.timed_out() {
                        return !guard.closed
                            || !guard.items.is_empty()
                            || guard.pending_theme.is_some()
                            || !guard.controls.is_empty();
                    }
                }
            }
        }
        !guard.closed
            || !guard.items.is_empty()
            || guard.pending_theme.is_some()
            || !guard.controls.is_empty()
    }

    /// Marks the inbox closed and wakes both producer and consumer threads immediately.
    pub(crate) fn close(&self) {
        let mut guard = self.state.lock().expect("inbox mutex poisoned");
        guard.closed = true;
        self.not_empty.notify_all();
        self.not_full.notify_all();
    }
}

fn event_byte_weight(event: &Event) -> usize {
    match event {
        Event::Output { bytes, .. } | Event::Repaint { bytes, .. } => bytes.len().max(64),
        Event::Cells { payload, .. } => payload.len().max(64),
        Event::Title { title, .. } => 64 + title.len(),
        Event::Pwd { pwd, .. } => 64 + pwd.len(),
        Event::State { .. } => 256,
        _ => 64,
    }
}
