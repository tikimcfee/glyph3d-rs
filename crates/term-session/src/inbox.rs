//! Byte-bounded FIFO inbox between the hub router thread and a terminal's session thread.
//!
//! Bounding queued payload bytes (`max_bytes`) ensures a terminal flooded with `yes` cannot
//! accumulate unbounded memory on the client side even if CPU scheduling momentarily starves its
//! worker thread; backpressure propagates naturally to `termd-client`'s socket reader and
//! `g3d-termd`'s per-subscription queue.

use crate::session::CachedLease;
use glyph_vt::Theme;
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};
use termd_client::Event;

struct QueueState {
    items: VecDeque<Event>,
    queued_bytes: usize,
    pending_theme: Option<Theme>,
    pending_visible: Option<bool>,
    pending_repaint_refused: bool,
    pending_recall: Option<Option<CachedLease>>,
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
                pending_visible: None,
                pending_repaint_refused: false,
                pending_recall: None,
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
        // Always admit the first item when empty so a single large REPAINT (> max_bytes) never deadlocks.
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

    /// Pushes `event` without waiting for room, past `max_bytes` if need be. Returns `false` if
    /// the session was closed. For the hub's replay of frames stashed before the inbox was
    /// installed: that runs under the routing lock and before the session thread reads, so a
    /// blocking push there waits for a reader that cannot start and holds up every terminal's
    /// routing (a flooding terminal's stash once hung the hub this way). The stash only grows
    /// between a subscribe's reply and its registration, so admitting it whole is bounded.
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
            || guard.pending_visible.is_some()
            || guard.pending_repaint_refused
            || guard.pending_recall.is_some()
    }

    /// Queues a live [`Theme`] update for the session worker thread (replacing any older pending
    /// update) and wakes it immediately without blocking the caller.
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

    /// Queues a panel visibility transition (`panel_shown` / `panel_hidden`) for the session
    /// worker thread and wakes it immediately without blocking the caller.
    pub(crate) fn set_visible(&self, visible: bool) {
        let mut guard = self.state.lock().expect("inbox mutex poisoned");
        if guard.closed {
            return;
        }
        guard.pending_visible = Some(visible);
        self.not_empty.notify_one();
    }

    /// Takes the latest pending panel visibility update queued by the host, if any.
    pub(crate) fn take_visible(&self) -> Option<bool> {
        let mut guard = self.state.lock().expect("inbox mutex poisoned");
        guard.pending_visible.take()
    }

    /// Signals the worker thread that an async `repaint` request was refused by the peer (with a
    /// non-disconnect error), so once queued wire events drain it decides against its authoritative
    /// `conn_state` and `skipped_while_hidden` whether to request a resubscribe.
    pub(crate) fn note_repaint_refused(&self) {
        let mut guard = self.state.lock().expect("inbox mutex poisoned");
        if guard.closed {
            return;
        }
        guard.pending_repaint_refused = true;
        self.not_empty.notify_one();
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

    /// Consumes a pending refused-repaint signal once `items` is empty, ensuring any wire events
    /// queued before the error reply (such as `EVENT link reconnecting` or a fresh `REPAINT`) are
    /// applied to `conn_state` / `skipped_while_hidden` first.
    pub(crate) fn take_repaint_refused_if_drained(&self) -> bool {
        let mut guard = self.state.lock().expect("inbox mutex poisoned");
        if guard.items.is_empty() {
            std::mem::take(&mut guard.pending_repaint_refused)
        } else {
            false
        }
    }

    /// Arms (`Some(lease)`) or cancels (`None`) a same-generation transient lease recall to be
    /// evaluated atomically by the session worker thread against its authoritative `visible`,
    /// `conn_state`, and `pending_live` state.
    pub(crate) fn set_pending_recall(&self, lease: Option<CachedLease>) {
        let mut guard = self.state.lock().expect("inbox mutex poisoned");
        if guard.closed {
            return;
        }
        guard.pending_recall = Some(lease);
        self.not_empty.notify_one();
    }

    /// Takes the latest pending lease recall directive queued for the worker thread, if any.
    pub(crate) fn take_pending_recall(&self) -> Option<Option<CachedLease>> {
        let mut guard = self.state.lock().expect("inbox mutex poisoned");
        guard.pending_recall.take()
    }

    /// Waits for at least one event, theme update, visibility change, recall directive, or
    /// repaint-failure signal to arrive, `deadline` (when `Some`) to pass, or closure. Returns
    /// `false` when closed and empty.
    pub(crate) fn wait_for_activity(&self, deadline: Option<Instant>) -> bool {
        let mut guard = self.state.lock().expect("inbox mutex poisoned");
        while guard.items.is_empty()
            && guard.pending_theme.is_none()
            && guard.pending_visible.is_none()
            && !guard.pending_repaint_refused
            && guard.pending_recall.is_none()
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
                            || guard.pending_visible.is_some()
                            || guard.pending_repaint_refused
                            || guard.pending_recall.is_some();
                    }
                }
            }
        }
        !guard.closed
            || !guard.items.is_empty()
            || guard.pending_theme.is_some()
            || guard.pending_visible.is_some()
            || guard.pending_repaint_refused
            || guard.pending_recall.is_some()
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
        Event::Title { title, .. } => 64 + title.len(),
        Event::Pwd { pwd, .. } => 64 + pwd.len(),
        _ => 64,
    }
}
