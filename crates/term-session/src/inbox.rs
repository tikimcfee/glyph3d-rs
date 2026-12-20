//! Byte-bounded FIFO inbox between the hub router thread and a terminal's session thread.
//!
//! The router serves every terminal of its hub, so it never waits on one of them: a push that
//! would take the unread queue past `max_bytes` drops the screen content in it instead (the
//! terminal's thread is behind, and what it missed is a screen it will ask for whole) and marks
//! the inbox as having a gap. The session thread is told of the gap by the same drain that
//! hands it what was queued after it ([`Drained::gap`]), asks the daemon for a repaint and
//! applies nothing of the old stream until one arrives. One terminal that falls behind, or
//! whose thread has stopped, costs the others nothing, and the memory an unread terminal can
//! hold is `max_bytes` plus the few events [`shed_events`] keeps.

use glyph_vt::Theme;
use local_sock::sync::Locked;
use std::collections::VecDeque;
use std::sync::PoisonError;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};
use termd_client::Event;

/// Out-of-band control directives processed exclusively by `SessionWorker::run` so the worker
/// stays the single writer of `TerminalView` and ownership recovery state.
#[derive(Clone, Debug)]
pub(crate) enum WorkerControl {
    /// The panel was shown or hidden (`TerminalSession::set_visible`). When `awaiting_unsuspend` is
    /// true, pre-hide state is stale and must not trigger recall, durable reclaim, or resize until
    /// a post-unsuspend `EVENT state` with `you.suspended == false` arrives.
    Visibility {
        panel_visible: bool,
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
    /// while hidden, so the host snaps the preview box back).
    DeferredResize {
        cols: u16,
        rows: u16,
        take_first: bool,
    },
    /// Scrollback view reply (`AsyncCmd::View` / `TerminalSession::view`) routed to the worker so
    /// `SessionWorker::run` remains the sole writer of `PublishedMeta.scrollback`.
    ViewReply { offset: u64, max: u64 },
    /// An async `Op::Repaint` request failed (timeout or refusal), routed back to the worker so
    /// `CellsState` clears `awaiting_resync` and can retry instead of latching frozen.
    RepaintFailed,
    /// The session thread panics with this message.
    #[cfg(test)]
    FailForTest(String),
    /// The session thread waits for this lock, which a test holds for as long as the thread
    /// should fall behind its stream.
    #[cfg(test)]
    StallForTest(std::sync::Arc<Mutex<()>>),
}

struct QueueState {
    items: VecDeque<Event>,
    queued_bytes: usize,
    pending_theme: Option<Theme>,
    controls: VecDeque<WorkerControl>,
    closed: bool,
    /// Screen content was dropped since the last drain ([`Drained::gap`]).
    overflowed: bool,
}

/// Drops what `items` holds of the screen's content and returns the weight of what is left.
///
/// Kept: everything a repaint does not restate. Of the events that each say the whole of
/// something (an `EVENT state`, a clipboard write, a bell) only the newest stays, so a stream of
/// them cannot grow the queue either; the terminal's end, a lag, an error, a connection event
/// and the one-field events of an older daemon all stay, in their order.
pub(crate) fn shed_events(items: &mut VecDeque<Event>) -> usize {
    let (mut state_kept, mut clipboard_kept, mut bell_kept) = (false, false, false);
    let mut kept: VecDeque<Event> = VecDeque::with_capacity(items.len().min(64));
    while let Some(event) = items.pop_back() {
        let keep = match &event {
            Event::Output { .. } | Event::Repaint { .. } | Event::Cells { .. } => false,
            Event::State { .. } => !std::mem::replace(&mut state_kept, true),
            Event::Clipboard { .. } => !std::mem::replace(&mut clipboard_kept, true),
            Event::Bell { .. } => !std::mem::replace(&mut bell_kept, true),
            _ => true,
        };
        if keep {
            kept.push_front(event);
        }
    }
    *items = kept;
    items.iter().map(event_byte_weight).sum()
}

/// Whether `event` carries the screen's content: what a repaint restates in full.
fn is_screen_content(event: &Event) -> bool {
    matches!(
        event,
        Event::Output { .. } | Event::Repaint { .. } | Event::Cells { .. }
    )
}

/// What one [`SessionInbox::drain_batch`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Drained {
    /// False once the inbox is closed and holds nothing more for the session thread.
    pub(crate) alive: bool,
    /// Screen content was dropped since the last drain, ahead of whatever screen content this
    /// one handed over. Read in the same critical section as the events, so none of them can
    /// be taken for a continuation of what the thread applied before.
    pub(crate) gap: bool,
}

pub(crate) struct SessionInbox {
    state: Mutex<QueueState>,
    not_empty: Condvar,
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
                overflowed: false,
            }),
            not_empty: Condvar::new(),
            max_bytes: max_bytes.max(4096),
        }
    }

    /// Queues `event` for the session thread and never waits. When it would take the unread
    /// queue past `max_bytes`, the queue's screen content is dropped ([`shed_events`]) and the
    /// gap marked; `event` is then dropped too if it is screen content. Returns `false` if the
    /// session was closed.
    pub(crate) fn push(&self, event: Event) -> bool {
        let weight = event_byte_weight(&event);
        let mut guard = self.state.locked();
        if guard.closed {
            return false;
        }
        if !guard.items.is_empty() && guard.queued_bytes + weight > self.max_bytes {
            guard.queued_bytes = shed_events(&mut guard.items);
            guard.overflowed = true;
            if is_screen_content(&event) {
                self.not_empty.notify_one();
                return true;
            }
        }
        guard.queued_bytes += weight;
        guard.items.push_back(event);
        self.not_empty.notify_one();
        true
    }

    /// Whether a gap is marked, clearing the mark, for a test that reads it without draining.
    #[cfg(test)]
    pub(crate) fn take_overflowed(&self) -> bool {
        std::mem::take(&mut self.state.locked().overflowed)
    }

    /// Marks a gap without dropping anything: the frames a hub stashed for this terminal before
    /// its session existed were cut short.
    pub(crate) fn mark_overflowed(&self) {
        let mut guard = self.state.locked();
        if !guard.closed {
            guard.overflowed = true;
            self.not_empty.notify_one();
        }
    }

    /// Bytes of unread events (their queue weight).
    #[cfg(test)]
    pub(crate) fn queued_bytes(&self) -> usize {
        self.state.locked().queued_bytes
    }

    /// Pushes `event` without waiting for room, past `max_bytes` if need be (for stashed early
    /// frames replayed under the routing lock before the worker thread starts).
    pub(crate) fn push_unbounded(&self, event: Event) -> bool {
        let weight = event_byte_weight(&event);
        let mut guard = self.state.locked();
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
    pub(crate) fn drain_batch(&self, out: &mut Vec<Event>, budget_bytes: usize) -> Drained {
        let mut guard = self.state.locked();
        let gap = std::mem::take(&mut guard.overflowed);
        let mut taken_bytes = 0usize;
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
        let alive = !guard.closed
            || !guard.items.is_empty()
            || guard.pending_theme.is_some()
            || !guard.controls.is_empty();
        Drained { alive, gap }
    }

    /// Queues a live [`Theme`] update for the session worker thread.
    pub(crate) fn set_theme(&self, theme: Theme) {
        let mut guard = self.state.locked();
        if guard.closed {
            return;
        }
        guard.pending_theme = Some(theme);
        self.not_empty.notify_one();
    }

    /// Takes the latest pending [`Theme`] update queued by the host, if any.
    pub(crate) fn take_theme(&self) -> Option<Theme> {
        let mut guard = self.state.locked();
        guard.pending_theme.take()
    }

    /// Queues a [`WorkerControl`] directive for `SessionWorker::run` and wakes it immediately.
    pub(crate) fn push_control(&self, ctrl: WorkerControl) {
        let mut guard = self.state.locked();
        if guard.closed {
            return;
        }
        guard.controls.push_back(ctrl);
        self.not_empty.notify_one();
    }

    /// Drains all queued [`WorkerControl`] directives in FIFO order.
    pub(crate) fn drain_controls(&self, out: &mut Vec<WorkerControl>) {
        let mut guard = self.state.locked();
        out.extend(guard.controls.drain(..));
    }

    /// Returns `true` while unread wire events remain queued in `items`.
    pub(crate) fn has_queued_items(&self) -> bool {
        !self.state.locked().items.is_empty()
    }

    /// Waits for at least one event, theme update, or control directive to arrive, `deadline`
    /// (when `Some`) to pass, or closure. Returns `false` when closed and empty.
    pub(crate) fn wait_for_activity(&self, deadline: Option<Instant>) -> bool {
        let mut guard = self.state.locked();
        while guard.items.is_empty()
            && guard.pending_theme.is_none()
            && guard.controls.is_empty()
            && !guard.overflowed
            && !guard.closed
        {
            match deadline {
                None => {
                    guard = self
                        .not_empty
                        .wait(guard)
                        .unwrap_or_else(PoisonError::into_inner);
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
                        .unwrap_or_else(PoisonError::into_inner);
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
        let mut guard = self.state.locked();
        guard.closed = true;
        self.not_empty.notify_all();
    }
}

pub(crate) fn event_byte_weight(event: &Event) -> usize {
    match event {
        Event::Output { bytes, .. } | Event::Repaint { bytes, .. } => bytes.len().max(64),
        Event::Cells { payload, .. } => payload.len().max(64),
        Event::Clipboard {
            selection, text, ..
        } => 64 + selection.len() + text.len(),
        Event::Title { title, .. } => 64 + title.len(),
        Event::Pwd { pwd, .. } => 64 + pwd.len(),
        Event::State { .. } => 256,
        _ => 64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termd_client::{Modes, Role, StateEvent, StateYou};

    fn output(seq: u64, len: usize) -> Event {
        Event::Output {
            handle: 1,
            seq,
            bytes: vec![b'y'; len],
        }
    }

    fn state(ver: u64) -> Event {
        Event::State {
            handle: 1,
            state: Box::new(StateEvent {
                ver,
                generation: 1,
                created_at: 0,
                cols: 80,
                rows: 24,
                modes: Modes::default(),
                title: String::new(),
                pwd: String::new(),
                owner: None,
                last_writer: None,
                you: StateYou {
                    conn: 0,
                    role: Role::Attach,
                    transient: false,
                    lease: None,
                    viewport: None,
                    suspended: false,
                },
                reason: None,
            }),
        }
    }

    fn clipboard(text: &str) -> Event {
        Event::Clipboard {
            handle: 1,
            selection: "c".into(),
            text: text.into(),
        }
    }

    fn drained(inbox: &SessionInbox) -> (Vec<Event>, bool) {
        let mut out = Vec::new();
        let gap = inbox.drain_batch(&mut out, usize::MAX).gap;
        (out, gap)
    }

    #[test]
    fn a_push_past_the_bound_drops_the_unread_screen_content_and_keeps_what_a_repaint_cannot_restate(
    ) {
        let inbox = SessionInbox::new(4096);
        assert!(inbox.push(state(1)));
        assert!(inbox.push(output(0, 2048)));
        assert!(inbox.push(state(2)));
        assert!(inbox.push(Event::Bell { handle: 1 }));
        assert!(inbox.push(clipboard("old")));
        assert!(inbox.push(Event::Bell { handle: 1 }));
        assert!(inbox.push(clipboard("new")));
        assert!(inbox.push(Event::Exit {
            handle: 1,
            code: Some(0),
            signal: None,
            seq: 7,
        }));

        // 4 KiB more does not fit behind what is unread.
        assert!(inbox.push(output(1, 4096)));
        let (left, gap) = drained(&inbox);
        assert!(gap, "the drain that follows a drop says so");
        assert!(
            matches!(
                left.as_slice(),
                [
                    Event::State { state, .. },
                    Event::Bell { .. },
                    Event::Clipboard { text, .. },
                    Event::Exit { .. },
                ] if state.ver == 2 && text == "new"
            ),
            "kept the newest state, one bell, the newest clipboard write and the end, in \
             order: {left:?}"
        );

        // With room again, the stream is queued as before, and no gap is told twice.
        assert!(inbox.push(output(2, 1024)));
        let (next, gap) = drained(&inbox);
        assert!(matches!(next.as_slice(), [Event::Output { seq: 2, .. }]));
        assert!(!gap);
    }

    #[test]
    fn the_gap_is_told_by_the_drain_that_hands_over_what_followed_it() {
        let inbox = SessionInbox::new(4096);
        assert!(inbox.push(output(0, 1024)));
        let (before, gap) = drained(&inbox);
        assert!(matches!(before.as_slice(), [Event::Output { seq: 0, .. }]) && !gap);

        // Unread content, an overflow that drops it, then more of the stream: one drain hands
        // over only what followed the drop, with the word that a drop came first.
        assert!(inbox.push(output(1, 3000)));
        assert!(inbox.push(output(2, 3000)));
        assert!(inbox.push(output(3, 512)));
        let (after, gap) = drained(&inbox);
        assert!(gap);
        assert!(
            matches!(after.as_slice(), [Event::Output { seq: 3, .. }]),
            "content from before the drop was handed over: {after:?}"
        );
    }

    #[test]
    fn nobody_reading_costs_the_pusher_no_wait_and_the_inbox_no_more_than_its_bound() {
        let inbox = SessionInbox::new(64 * 1024);
        // 64 MiB with no reader: a push that waited for room would never return.
        for seq in 0..4096 {
            assert!(inbox.push(output(seq, 16 * 1024)));
            assert!(inbox.queued_bytes() <= 64 * 1024);
        }
        assert!(inbox.take_overflowed());
    }

    #[test]
    fn an_overflow_wakes_a_thread_that_waits_with_nothing_queued() {
        let inbox = std::sync::Arc::new(SessionInbox::new(4096));
        inbox.mark_overflowed();
        // Returns at once: the mark alone is activity.
        assert!(inbox.wait_for_activity(None));
        assert!(inbox.take_overflowed());
    }

    #[test]
    fn a_closed_inbox_takes_nothing() {
        let inbox = SessionInbox::new(4096);
        inbox.close();
        assert!(!inbox.push(output(0, 16)));
        assert_eq!(inbox.queued_bytes(), 0);
    }
}
