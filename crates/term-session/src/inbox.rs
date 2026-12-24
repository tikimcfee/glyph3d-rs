//! Byte-bounded FIFO inbox between the hub router thread and a terminal's session thread.
//!
//! The router serves every terminal of its hub, so it never waits on one of them. What a
//! terminal has not read is a [`Backlog`], held to a bound by dropping, never by waiting:
//!
//! - The bound is on how far the reader may be behind the newest whole screen it holds (a
//!   `REPAINT`, a `CELLS` `FULL`; all of the stream when it holds none). A piece of the stream
//!   that would take it past `max_bytes` is dropped with every piece queued before it, and the
//!   backlog has a **gap**: the session thread, told by the drain that hands it whatever was
//!   queued after ([`Drained::gap`]), asks the daemon for a whole screen and applies nothing of
//!   the stream until one arrives.
//! - A whole screen is never dropped for its own size or for what follows it closely: it is
//!   what a terminal that fell behind is waiting for. Past the bound it takes the place of
//!   everything unread before it, which it restates.
//! - Events that are not screen content (state, bell, clipboard, the terminal's end, connection
//!   events) are never dropped with it. Past the bound they are thinned to the newest of each
//!   kind (`Backlog::thin_others` has the two exceptions), so a stream of them cannot grow the
//!   backlog either.
//!
//! One terminal that falls behind, or whose thread has stopped, costs the others nothing, and
//! what it can hold is a small multiple of `max_bytes` plus one frame. The frames a hub keeps
//! for a handle before its session exists are a `Backlog` too, under the same rule.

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

/// How an event bears on the screen's content.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Content {
    /// A whole screen: it restates everything before it.
    Whole,
    /// A piece of the stream, which only follows what came before it.
    Part,
    /// Not screen content: nothing a whole screen restates.
    None,
}

fn content_of(event: &Event) -> Content {
    match event {
        Event::Repaint { .. } => Content::Whole,
        Event::Cells { payload, .. } if termd_client::cells_payload_is_full(payload) => {
            Content::Whole
        }
        Event::Output { .. } | Event::Cells { .. } => Content::Part,
        _ => Content::None,
    }
}

fn is_live_cells(event: &Event) -> bool {
    matches!(event, Event::Cells { payload, .. } if !termd_client::cells_payload_is_view(payload))
}

/// One terminal's unread events, in order, under the bound the module docs describe.
#[derive(Default)]
pub(crate) struct Backlog {
    items: VecDeque<Event>,
    /// Weight of the screen content queued.
    content_bytes: usize,
    /// Weight of the stream queued behind the newest whole screen (all of the content, with no
    /// whole screen queued): what the bound is held against.
    tail_bytes: usize,
    /// Whole screens queued.
    wholes: usize,
    /// Weight of the events queued that are not screen content.
    other_bytes: usize,
    /// That weight as the last thinning left it. They are thinned again only once another
    /// `max_bytes` is added to it: thinning what it could not thin further, at every push,
    /// would cost the router a pass over the queue each time.
    thinned_to: usize,
    /// Screen content was dropped ahead of whatever content is queued now or comes next.
    gap: bool,
    /// Number of non-`VIEW` `Event::Cells` frames dropped before reaching `SessionWorker`,
    /// drained alongside events so the worker replenishes the daemon's IO sliding window without
    /// leaking window slots across inbox overflow.
    dropped_live_cells: u32,
    /// How often the others were thinned, for a test of how often they are.
    #[cfg(test)]
    thinnings: usize,
}

impl Backlog {
    /// Queues `event` under the bound; see the module docs for what gives way.
    pub(crate) fn push(&mut self, event: Event, max_bytes: usize) {
        let weight = event_byte_weight(&event);
        let content = content_of(&event);
        match content {
            Content::Whole => {
                if self.content_bytes > 0 && self.content_bytes + weight > max_bytes {
                    // It restates what goes, so the stream has no gap for it.
                    self.drop_content();
                }
            }
            Content::Part => {
                if self.tail_bytes > 0 && self.tail_bytes + weight > max_bytes {
                    // The reader is a whole bound behind: nothing queued is worth its catching
                    // up on, and this piece follows what is dropped.
                    self.drop_content();
                    if is_live_cells(&event) {
                        self.dropped_live_cells = self.dropped_live_cells.saturating_add(1);
                    }
                    self.gap = true;
                    return;
                }
            }
            Content::None => {
                if self.other_bytes > 0 && self.other_bytes + weight > max_bytes + self.thinned_to {
                    self.thin_others();
                }
            }
        }
        self.append(event, weight, content);
    }

    /// Queues `event` whatever the backlog holds (a connection event: there are as many as the
    /// daemon link has changes, and none may be missed).
    pub(crate) fn push_unbounded(&mut self, event: Event) {
        let (weight, content) = (event_byte_weight(&event), content_of(&event));
        self.append(event, weight, content);
    }

    fn append(&mut self, event: Event, weight: usize, content: Content) {
        match content {
            Content::Whole => {
                self.content_bytes += weight;
                self.wholes += 1;
                self.tail_bytes = 0;
            }
            Content::Part => {
                self.content_bytes += weight;
                self.tail_bytes += weight;
            }
            Content::None => self.other_bytes += weight,
        }
        self.items.push_back(event);
    }

    fn pop_front(&mut self) -> Option<Event> {
        let event = self.items.pop_front()?;
        let weight = event_byte_weight(&event);
        match content_of(&event) {
            Content::Whole => {
                self.content_bytes = self.content_bytes.saturating_sub(weight);
                self.wholes = self.wholes.saturating_sub(1);
            }
            Content::Part => {
                self.content_bytes = self.content_bytes.saturating_sub(weight);
                // A piece ahead of a whole screen still queued is not in its tail.
                if self.wholes == 0 {
                    self.tail_bytes = self.tail_bytes.saturating_sub(weight);
                }
            }
            Content::None => {
                self.other_bytes = self.other_bytes.saturating_sub(weight);
                self.thinned_to = self.thinned_to.min(self.other_bytes);
            }
        }
        Some(event)
    }

    fn drop_content(&mut self) {
        let dropped_cells = self
            .items
            .iter()
            .filter(|event| is_live_cells(event))
            .count();
        self.dropped_live_cells = self
            .dropped_live_cells
            .saturating_add(u32::try_from(dropped_cells).unwrap_or(u32::MAX));
        self.items
            .retain(|event| content_of(event) == Content::None);
        self.content_bytes = 0;
        self.tail_bytes = 0;
        self.wholes = 0;
    }

    /// Thins the events that are not screen content to the newest of each kind, in their order:
    /// each says the whole of something, or is said once.
    ///
    /// - A terminal's size comes in such an event (`EVENT state`, an older daemon's size event)
    ///   and the stream that follows was drawn for it, so one of those is thinned only against
    ///   the ones that follow it with no screen content between.
    /// - Clipboard writes are kept as the session thread itself keeps them: the newest of each
    ///   selection, of the newest few selections.
    /// - Connection events all stay; they are told apart by their order.
    fn thin_others(&mut self) {
        let mut seen: Vec<std::mem::Discriminant<Event>> = Vec::new();
        let mut selections: Vec<String> = Vec::new();
        let (mut state_kept, mut size_kept) = (false, false);
        let mut kept: VecDeque<Event> = VecDeque::with_capacity(self.items.len());
        while let Some(event) = self.items.pop_back() {
            let keep = match &event {
                _ if content_of(&event) != Content::None => {
                    (state_kept, size_kept) = (false, false);
                    true
                }
                Event::Reconnecting { .. }
                | Event::Reconnected { .. }
                | Event::Disconnected { .. } => true,
                Event::State { .. } => !std::mem::replace(&mut state_kept, true),
                Event::Size { .. } => !std::mem::replace(&mut size_kept, true),
                Event::Clipboard { selection, .. } => {
                    let new = selections.len() < crate::session::MAX_PENDING_CLIPBOARD_WRITES
                        && !selections.iter().any(|s| s == selection);
                    if new {
                        selections.push(selection.clone());
                    }
                    new
                }
                other => {
                    let kind = std::mem::discriminant(other);
                    let new = !seen.contains(&kind);
                    if new {
                        seen.push(kind);
                    }
                    new
                }
            };
            if keep {
                kept.push_front(event);
            }
        }
        self.other_bytes = kept
            .iter()
            .filter(|event| content_of(event) == Content::None)
            .map(event_byte_weight)
            .sum();
        self.thinned_to = self.other_bytes;
        self.items = kept;
        #[cfg(test)]
        {
            self.thinnings += 1;
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Weight of everything queued.
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        self.content_bytes + self.other_bytes
    }

    /// Puts `earlier` ahead of what this backlog holds (what a hub kept for the terminal before
    /// this inbox existed), with its gap and dropped-cells count.
    fn adopt(&mut self, mut earlier: Backlog) {
        let later_gap = self.gap;
        let later_dropped = self.dropped_live_cells;
        while let Some(event) = self.pop_front() {
            earlier.push_unbounded(event);
        }
        earlier.gap |= later_gap;
        earlier.dropped_live_cells = earlier.dropped_live_cells.saturating_add(later_dropped);
        *self = earlier;
    }
}

struct QueueState {
    backlog: Backlog,
    pending_theme: Option<Theme>,
    controls: VecDeque<WorkerControl>,
    closed: bool,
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
    /// Count of non-`VIEW` `Event::Cells` frames dropped by the inbox since the last drain,
    /// so the worker can replenish the daemon's IO sliding window without leaking window slots.
    pub(crate) dropped_live_cells: u32,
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
                backlog: Backlog::default(),
                pending_theme: None,
                controls: VecDeque::new(),
                closed: false,
            }),
            not_empty: Condvar::new(),
            max_bytes: max_bytes.max(4096),
        }
    }

    /// Queues `event` for the session thread and never waits ([`Backlog::push`] says what gives
    /// way past the bound). Returns `false` if the session was closed.
    pub(crate) fn push(&self, event: Event) -> bool {
        let mut guard = self.state.locked();
        if guard.closed {
            return false;
        }
        guard.backlog.push(event, self.max_bytes);
        self.not_empty.notify_one();
        true
    }

    /// Queues a connection event whatever the inbox holds. Returns `false` if the session was
    /// closed.
    pub(crate) fn push_unbounded(&self, event: Event) -> bool {
        let mut guard = self.state.locked();
        if guard.closed {
            return false;
        }
        guard.backlog.push_unbounded(event);
        self.not_empty.notify_one();
        true
    }

    /// Takes over what a hub kept for this terminal before the inbox existed, ahead of
    /// anything queued since.
    pub(crate) fn adopt(&self, earlier: Backlog) {
        let mut guard = self.state.locked();
        if guard.closed {
            return;
        }
        guard.backlog.adopt(earlier);
        self.not_empty.notify_one();
    }

    /// Marks a gap without dropping anything, for a test of what the session thread does
    /// about one.
    #[cfg(test)]
    pub(crate) fn mark_gap(&self) {
        let mut guard = self.state.locked();
        guard.backlog.gap = true;
        self.not_empty.notify_one();
    }

    /// Bytes of unread events (their queue weight).
    #[cfg(test)]
    pub(crate) fn queued_bytes(&self) -> usize {
        self.state.locked().backlog.bytes()
    }

    /// Pops up to `budget_bytes` of events without waiting, so the worker can feed `Vt` in
    /// bounded quanta and re-check the coalescing clock between batches.
    pub(crate) fn drain_batch(&self, out: &mut Vec<Event>, budget_bytes: usize) -> Drained {
        let mut guard = self.state.locked();
        let gap = std::mem::take(&mut guard.backlog.gap);
        let dropped_live_cells = std::mem::take(&mut guard.backlog.dropped_live_cells);
        let mut taken_bytes = 0usize;
        while let Some(front) = guard.backlog.items.front() {
            let weight = event_byte_weight(front);
            if !out.is_empty() && taken_bytes + weight > budget_bytes {
                break;
            }
            let ev = guard.backlog.pop_front().expect("checked front");
            taken_bytes += weight;
            out.push(ev);
            if taken_bytes >= budget_bytes {
                break;
            }
        }
        let alive = !guard.closed
            || !guard.backlog.is_empty()
            || guard.pending_theme.is_some()
            || !guard.controls.is_empty();
        Drained {
            alive,
            gap,
            dropped_live_cells,
        }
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

    /// Returns `true` while unread wire events remain queued.
    pub(crate) fn has_queued_items(&self) -> bool {
        !self.state.locked().backlog.is_empty()
    }

    /// Waits for at least one event, theme update, control directive or gap to arrive,
    /// `deadline` (when `Some`) to pass, or closure. Returns `false` when closed and empty.
    pub(crate) fn wait_for_activity(&self, deadline: Option<Instant>) -> bool {
        let mut guard = self.state.locked();
        while guard.backlog.is_empty()
            && guard.pending_theme.is_none()
            && guard.controls.is_empty()
            && !guard.backlog.gap
            && guard.backlog.dropped_live_cells == 0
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
                            || !guard.backlog.is_empty()
                            || guard.pending_theme.is_some()
                            || !guard.controls.is_empty();
                    }
                }
            }
        }
        !guard.closed
            || !guard.backlog.is_empty()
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
    use termd_client::cells::{
        cells_flags, encode_cells_payload, CellsFrame, CellsHeader, WireStyle, CELLS_FORMAT_VER,
    };
    use termd_client::{Modes, Role, StateEvent, StateYou};

    fn output(seq: u64, len: usize) -> Event {
        Event::Output {
            handle: 1,
            seq,
            bytes: vec![b'y'; len],
        }
    }

    fn repaint(seq: u64, len: usize) -> Event {
        Event::Repaint {
            handle: 1,
            seq,
            cols: 80,
            rows: 24,
            view: false,
            bytes: vec![b'r'; len],
        }
    }

    /// A `CELLS` frame with no rows, through the real encoder: a whole screen or a delta.
    fn cells(full: bool, frame_id: u64) -> Event {
        let frame = CellsFrame {
            header: CellsHeader {
                seq: frame_id,
                frame_id,
                cols: 80,
                rows: 24,
                flags: if full { cells_flags::FULL } else { 0 },
                cursor_col: 0,
                cursor_row: 0,
                cursor_flags: 0,
                format_ver: CELLS_FORMAT_VER,
                dirty_row_count: 0,
            },
            scroll: None,
            colors: None,
            styles: vec![WireStyle::DEFAULT],
            rows: Vec::new(),
            clusters: Vec::new(),
            hyperlinks: None,
        };
        Event::Cells {
            handle: 1,
            payload: encode_cells_payload(&frame).expect("valid test frame"),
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

    fn clipboard(selection: &str, text: &str) -> Event {
        Event::Clipboard {
            handle: 1,
            selection: selection.into(),
            text: text.into(),
        }
    }

    fn title(title: &str) -> Event {
        Event::Title {
            handle: 1,
            title: title.into(),
        }
    }

    fn drained(inbox: &SessionInbox) -> (Vec<Event>, bool) {
        let mut out = Vec::new();
        let gap = inbox.drain_batch(&mut out, usize::MAX).gap;
        (out, gap)
    }

    /// The seqs of the raw events in `events`, `R` before a repaint's.
    fn raw(events: &[Event]) -> String {
        events
            .iter()
            .filter_map(|e| match e {
                Event::Output { seq, .. } => Some(format!("o{seq}")),
                Event::Repaint { seq, .. } => Some(format!("R{seq}")),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn a_stream_past_the_bound_goes_whole_and_what_is_not_screen_content_stays() {
        let inbox = SessionInbox::new(4096);
        assert!(inbox.push(state(1)));
        assert!(inbox.push(output(0, 2048)));
        assert!(inbox.push(state(2)));
        assert!(inbox.push(Event::Bell { handle: 1 }));
        assert!(inbox.push(clipboard("c", "copied")));
        assert!(inbox.push(Event::Exit {
            handle: 1,
            code: Some(0),
            signal: None,
            seq: 7,
        }));

        // 4 KiB more of the stream does not fit behind what is unread of it.
        assert!(inbox.push(output(1, 4096)));
        let (left, gap) = drained(&inbox);
        assert!(gap, "the drain that follows a drop says so");
        assert!(
            matches!(
                left.as_slice(),
                [
                    Event::State { state: first, .. },
                    Event::State { state: second, .. },
                    Event::Bell { .. },
                    Event::Clipboard { text, .. },
                    Event::Exit { .. },
                ] if first.ver == 1 && second.ver == 2 && text == "copied"
            ),
            "everything that is not screen content is still there, in order: {left:?}"
        );

        // With room again, the stream is queued as before, and no gap is told twice.
        assert!(inbox.push(output(2, 1024)));
        let (next, gap) = drained(&inbox);
        assert_eq!(raw(&next), "o2");
        assert!(!gap);
    }

    #[test]
    fn the_gap_is_told_by_the_drain_that_hands_over_what_followed_it() {
        let inbox = SessionInbox::new(4096);
        assert!(inbox.push(output(0, 1024)));
        let (before, gap) = drained(&inbox);
        assert!(raw(&before) == "o0" && !gap);

        // Unread content, an overflow that drops it, then more of the stream: one drain hands
        // over only what followed the drop, with the word that a drop came first.
        assert!(inbox.push(output(1, 3000)));
        assert!(inbox.push(output(2, 3000)));
        assert!(inbox.push(output(3, 512)));
        let (after, gap) = drained(&inbox);
        assert!(gap);
        assert_eq!(
            raw(&after),
            "o3",
            "content from before the drop was handed over"
        );
    }

    /// The screen a terminal asked for after a gap arrives behind unread output and is heavier
    /// than the room left (or than the bound itself). It takes the place of what is unread.
    #[test]
    fn a_whole_screen_is_never_dropped_for_its_size_and_takes_the_place_of_what_it_restates() {
        let inbox = SessionInbox::new(4096);
        assert!(inbox.push(state(1)));
        assert!(inbox.push(output(0, 100)));
        assert!(inbox.push(repaint(1, 16 * 1024)));
        let (got, gap) = drained(&inbox);
        assert_eq!(
            raw(&got),
            "R1",
            "the screen was dropped, or what it restates kept"
        );
        assert!(matches!(got.first(), Some(Event::State { .. })));
        assert!(!gap, "a whole screen leaves no gap to ask about");

        // The same for a `CELLS` whole screen, which is told from a delta by its header (the
        // padding stands for its rows: the inbox reads nothing past the header).
        let heavy = |event: Event| match event {
            Event::Cells {
                handle,
                mut payload,
            } => {
                payload.resize(8192, 0);
                Event::Cells { handle, payload }
            }
            other => other,
        };
        let inbox = SessionInbox::new(4096);
        for id in 2..40 {
            assert!(inbox.push(cells(false, id)));
        }
        assert!(inbox.queued_bytes() > 2048, "{}", inbox.queued_bytes());
        assert!(inbox.push(heavy(cells(true, 1))));
        let (got, gap) = drained(&inbox);
        assert!(
            matches!(got.as_slice(), [Event::Cells { payload, .. }]
                if payload.len() == 8192 && termd_client::cells_payload_is_full(payload)),
            "{} event(s) left of the deltas and the whole screen behind them",
            got.len()
        );
        assert!(!gap);

        // A delta that heavy is a piece of the stream: it goes with the rest, and leaves a gap.
        for id in 2..40 {
            assert!(inbox.push(cells(false, id)));
        }
        assert!(inbox.push(heavy(cells(false, 40))));
        let (got, gap) = drained(&inbox);
        assert!(got.is_empty() && gap, "{} event(s) left", got.len());
    }

    #[test]
    fn dropped_live_cells_counts_non_view_frames_dropped_on_overflow_and_full_replace() {
        let heavy_live = |full: bool, id: u64| match cells(full, id) {
            Event::Cells {
                handle,
                mut payload,
            } => {
                payload.resize(3000, 0);
                Event::Cells { handle, payload }
            }
            other => other,
        };
        let heavy_view = || {
            let frame = CellsFrame {
                header: CellsHeader {
                    seq: 1,
                    frame_id: 1,
                    cols: 80,
                    rows: 24,
                    flags: cells_flags::FULL | cells_flags::VIEW,
                    cursor_col: 0,
                    cursor_row: 0,
                    cursor_flags: 0,
                    format_ver: CELLS_FORMAT_VER,
                    dirty_row_count: 0,
                },
                scroll: None,
                colors: None,
                styles: vec![WireStyle::DEFAULT],
                rows: Vec::new(),
                clusters: Vec::new(),
                hyperlinks: None,
            };
            let mut payload = encode_cells_payload(&frame).expect("valid view frame");
            payload.resize(3000, 0);
            Event::Cells { handle: 1, payload }
        };

        let inbox = SessionInbox::new(4096);
        assert!(inbox.push(heavy_view()));
        assert!(inbox.push(heavy_live(false, 2)));
        // Incoming live FULL overflows 4096 -> drops queued VIEW (not counted) and live delta (counted: 1).
        assert!(inbox.push(heavy_live(true, 1)));
        let mut out = Vec::new();
        let d1 = inbox.drain_batch(&mut out, usize::MAX);
        assert!(!d1.gap);
        assert_eq!(d1.dropped_live_cells, 1);
        assert_eq!(out.len(), 1);

        // Two overflowing live deltas: both the queued one and the incoming one are counted (2).
        assert!(inbox.push(heavy_live(false, 3)));
        assert!(inbox.push(heavy_live(false, 4)));
        out.clear();
        let d2 = inbox.drain_batch(&mut out, usize::MAX);
        assert!(d2.gap);
        assert_eq!(d2.dropped_live_cells, 2);
        assert!(out.is_empty());
    }

    /// Output that follows a whole screen closely does not cost the terminal that screen; only
    /// a reader a whole bound behind it loses it, with everything else unread.
    #[test]
    fn what_follows_a_whole_screen_is_held_to_the_bound_behind_it() {
        let inbox = SessionInbox::new(4096);
        assert!(inbox.push(repaint(0, 16 * 1024)));
        assert!(inbox.push(output(1, 2000)));
        assert!(inbox.push(output(2, 2000)));
        let (got, gap) = drained(&inbox);
        assert_eq!(
            raw(&got),
            "R0 o1 o2",
            "a follower cost the terminal its screen"
        );
        assert!(!gap);

        assert!(inbox.push(repaint(3, 16 * 1024)));
        assert!(inbox.push(output(4, 2000)));
        assert!(inbox.push(output(5, 2000)));
        assert!(inbox.push(output(6, 2000)));
        assert!(inbox.queued_bytes() < 1024, "{}", inbox.queued_bytes());
        assert!(inbox.push(output(7, 100)));
        let (got, gap) = drained(&inbox);
        assert!(gap);
        assert_eq!(raw(&got), "o7");
    }

    /// The bound behind a whole screen is counted from the newest one, and what was queued
    /// ahead of a screen that has been read is the stream's tail again.
    #[test]
    fn the_tail_is_counted_from_the_newest_whole_screen_through_drains() {
        let inbox = SessionInbox::new(4096);
        assert!(inbox.push(output(0, 1000)));
        assert!(inbox.push(repaint(1, 1000)));
        assert!(inbox.push(output(2, 1000)));
        assert!(inbox.push(repaint(3, 1000)));
        assert!(inbox.push(output(4, 3000)));
        // Read up to and with the first screen: one screen and its 3000-byte tail are left.
        let mut out = Vec::new();
        assert!(!inbox.drain_batch(&mut out, 2000).gap);
        assert_eq!(raw(&out), "o0 R1");
        assert!(inbox.push(output(5, 1000)));
        let (got, gap) = drained(&inbox);
        assert_eq!(raw(&got), "o2 R3 o4 o5");
        assert!(!gap);

        // The same again, and this time the tail (3000 behind the newest screen, whatever was
        // read ahead of it) is taken past the bound.
        assert!(inbox.push(output(0, 1000)));
        assert!(inbox.push(repaint(1, 1000)));
        assert!(inbox.push(output(2, 1000)));
        assert!(inbox.push(repaint(3, 1000)));
        assert!(inbox.push(output(4, 3000)));
        let mut out = Vec::new();
        assert!(!inbox.drain_batch(&mut out, 2000).gap);
        assert_eq!(raw(&out), "o0 R1");
        assert!(inbox.push(output(5, 1500)));
        let (got, gap) = drained(&inbox);
        assert!(gap, "a tail of 4500 passed for one within the bound");
        assert_eq!(raw(&got), "");

        // Nothing whole queued: the tail is all of it, as it was before any screen.
        assert!(inbox.push(output(6, 3000)));
        assert!(inbox.push(output(7, 1000)));
        assert!(inbox.push(output(8, 1000)));
        let (got, gap) = drained(&inbox);
        assert!(gap);
        assert_eq!(raw(&got), "");
    }

    #[test]
    fn events_that_are_not_screen_content_are_thinned_to_the_newest_of_each_kind() {
        let inbox = SessionInbox::new(4096);
        assert!(inbox.push(output(0, 512)));
        assert!(inbox.push(clipboard("c", "first")));
        assert!(inbox.push(clipboard("p", "primary")));
        assert!(inbox.push(Event::Reconnecting {
            planned: false,
            code: None,
            reason: "one".into(),
        }));
        assert!(inbox.push(Event::Reconnecting {
            planned: false,
            code: None,
            reason: "two".into(),
        }));
        // A daemon before protocol 1.10 sends a title event at every change, and a program can
        // change its title as often as it likes.
        for n in 0..2000 {
            assert!(inbox.push(title(&format!("title {n}"))));
            assert!(inbox.push(Event::Bell { handle: 1 }));
            assert!(inbox.push(clipboard("c", &format!("copy {n}"))));
            assert!(inbox.queued_bytes() <= 3 * 4096, "{}", inbox.queued_bytes());
        }
        let (left, gap) = drained(&inbox);
        assert!(!gap, "no screen content was dropped");
        assert_eq!(raw(&left), "o0", "the stream is not what gives way");
        let of = |pred: &dyn Fn(&Event) -> bool| left.iter().filter(|e| pred(e)).count();
        assert_eq!(
            of(&|e| matches!(e, Event::Reconnecting { .. })),
            2,
            "connection events all stay"
        );
        assert!(
            left.iter().any(
                |e| matches!(e, Event::Clipboard { selection, text, .. } if selection == "p" && text == "primary")
            ),
            "the other selection's write went with the clipboard's older ones"
        );
        assert!(matches!(left.last(), Some(Event::Clipboard { text, .. }) if text == "copy 1999"));
        assert!(
            left.iter()
                .any(|e| matches!(e, Event::Title { title, .. } if title == "title 1999")),
            "the newest title is gone"
        );
        assert!(left.len() < 200, "{} events left", left.len());
    }

    /// The stream that follows a state was drawn for the size it gave. Thinned to the newest
    /// state alone, that size would be applied after the output drawn for it.
    #[test]
    fn a_state_is_thinned_only_against_those_that_follow_it_with_no_stream_between() {
        let inbox = SessionInbox::new(4096);
        assert!(inbox.push(state(1)));
        assert!(inbox.push(state(2)));
        assert!(inbox.push(output(0, 100)));
        for ver in 3..40 {
            assert!(inbox.push(state(ver)));
        }
        assert!(inbox.push(output(1, 100)));
        assert!(inbox.push(state(40)));
        let (left, gap) = drained(&inbox);
        assert!(!gap);
        let order: Vec<String> = left
            .iter()
            .map(|e| match e {
                Event::State { state, .. } => format!("s{}", state.ver),
                Event::Output { seq, .. } => format!("o{seq}"),
                _ => "?".into(),
            })
            .collect();
        // The first run is thinned to its newest, and so is the run between the two outputs,
        // as far as the last thinning reached.
        assert_eq!(
            order[0], "s2",
            "the state the first output was drawn for: {order:?}"
        );
        assert_eq!(order[1], "o0");
        assert!(order.len() < 30, "nothing was thinned: {order:?}");
        assert_eq!(
            order[order.len() - 3..],
            ["s39", "o1", "s40"].map(String::from)
        );
    }

    #[test]
    fn clipboard_writes_are_thinned_to_the_newest_of_the_newest_few_selections() {
        let inbox = SessionInbox::new(4096);
        // A program can name as many selections as it likes, each with as much text as fits.
        for n in 0..40 {
            assert!(inbox.push(clipboard(&format!("sel{n}"), &"x".repeat(500))));
            assert!(inbox.queued_bytes() <= 4 * 4096, "{}", inbox.queued_bytes());
        }
        // The last thinning was some pushes ago: thin what came since as well.
        inbox.state.locked().backlog.thin_others();
        let (left, _) = drained(&inbox);
        let kept: Vec<&str> = left
            .iter()
            .filter_map(|e| match e {
                Event::Clipboard { selection, .. } => Some(selection.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            kept,
            ["sel32", "sel33", "sel34", "sel35", "sel36", "sel37", "sel38", "sel39"]
        );
    }

    /// Events thinning cannot thin (a link that keeps dropping, with nobody reading) are not
    /// thinned again at every push that follows.
    #[test]
    fn what_cannot_be_thinned_further_is_not_thinned_at_every_push() {
        let inbox = SessionInbox::new(4096);
        for _ in 0..400 {
            assert!(inbox.push_unbounded(Event::Reconnecting {
                planned: false,
                code: None,
                reason: String::new(),
            }));
        }
        for _ in 0..2000 {
            assert!(inbox.push(Event::Bell { handle: 1 }));
        }
        {
            let state = inbox.state.locked();
            let thinnings = state.backlog.thinnings;
            assert!(
                (10..100).contains(&thinnings),
                "{thinnings} passes over the queue for 2000 bells"
            );
            assert!(state.backlog.other_bytes < 400 * 64 + 2 * 4096);
        }

        // Once those are read, the bound is the plain one again.
        drained(&inbox);
        for _ in 0..500 {
            assert!(inbox.push(Event::Bell { handle: 1 }));
            assert!(
                inbox.queued_bytes() <= 4096 + 128,
                "{}",
                inbox.queued_bytes()
            );
        }
    }

    /// Random pushes and budgeted drains against a naive recomputation of the counters, with a
    /// reader that checks it is never handed a piece of the stream that does not follow what it
    /// applied without being told of a gap, and that the last whole screen pushed reaches it or
    /// is followed by a gap. (From the second review of this module, 2026-12-20.)
    #[test]
    fn random_pushes_and_drains_keep_the_counters_and_tell_every_gap() {
        const MAX: usize = 4096;
        let mut rng: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let (mut gaps, mut wholes_read, mut pieces_read) = (0u64, 0u64, 0u64);
        for case in 0..3000 {
            let inbox = SessionInbox::new(MAX);
            let mut id = 0u64; // content ids, in push order
            let mut last_whole: Option<u64> = None;
            let mut gap_after_last_whole = false;
            let mut whole_received: Option<u64> = None;
            let (mut synced, mut last) = (true, 0u64);
            let mut conn_events = 0usize;
            let mut log: Vec<String> = Vec::new();
            let ops = 20 + (next() % 200) as usize;
            for step in 0..=ops {
                let r = next() % 100;
                let last_step = step == ops;
                if last_step || r < 25 {
                    loop {
                        let budget = if last_step {
                            usize::MAX
                        } else {
                            64 + (next() % 6000) as usize
                        };
                        let mut out = Vec::new();
                        let d = inbox.drain_batch(&mut out, budget);
                        log.push(format!("drain({budget}) gap={} n={}", d.gap, out.len()));
                        if d.gap {
                            gaps += 1;
                            synced = false;
                            gap_after_last_whole |= last_whole.is_some();
                        }
                        let drained_all = out.is_empty();
                        for ev in out {
                            match ev {
                                Event::Repaint { seq, .. } => {
                                    assert!(
                                        seq > last,
                                        "case {case}: R{seq} after {last}: {log:?}"
                                    );
                                    synced = true;
                                    last = seq;
                                    whole_received = Some(seq);
                                    wholes_read += 1;
                                }
                                Event::Output { seq, .. } if synced => {
                                    assert_eq!(
                                        seq,
                                        last + 1,
                                        "case {case}: piece {seq} handed over after {last} with \
                                         no gap: {log:?}"
                                    );
                                    last = seq;
                                    pieces_read += 1;
                                }
                                _ => {}
                            }
                        }
                        if !last_step || drained_all {
                            break;
                        }
                    }
                } else if r < 60 {
                    id += 1;
                    let len = match next() % 10 {
                        0 => 5000,
                        1 => 2500,
                        _ => (next() % 1200) as usize,
                    };
                    log.push(format!("o{id}({len})"));
                    inbox.push(output(id, len));
                } else if r < 70 {
                    id += 1;
                    let len = match next() % 4 {
                        0 => 9000,
                        1 => 3000,
                        _ => (next() % 1500) as usize,
                    };
                    log.push(format!("R{id}({len})"));
                    inbox.push(repaint(id, len));
                    last_whole = Some(id);
                    gap_after_last_whole = false;
                } else if r < 80 {
                    log.push("state".into());
                    inbox.push(state(next() % 1000));
                } else if r < 87 {
                    let sel = ["c", "p", "s", "0"][(next() % 4) as usize];
                    log.push(format!("clip({sel})"));
                    inbox.push(clipboard(sel, &"x".repeat((next() % 300) as usize)));
                } else if r < 93 {
                    log.push("title".into());
                    inbox.push(title(&"t".repeat((next() % 500) as usize)));
                } else if r < 96 {
                    log.push("bell".into());
                    inbox.push(Event::Bell { handle: 1 });
                } else {
                    conn_events += 1;
                    log.push("reconnecting".into());
                    inbox.push_unbounded(Event::Reconnecting {
                        planned: false,
                        code: None,
                        reason: String::new(),
                    });
                }
                // The counters against a recomputation over the queue.
                let guard = inbox.state.locked();
                let b = &guard.backlog;
                let (mut content, mut others, mut wholes, mut tail) = (0, 0, 0, 0);
                let mut pieces = 0usize;
                for ev in &b.items {
                    let w = event_byte_weight(ev);
                    match content_of(ev) {
                        Content::Whole => {
                            content += w;
                            wholes += 1;
                            tail = 0;
                        }
                        Content::Part => {
                            content += w;
                            tail += w;
                            pieces += 1;
                        }
                        Content::None => others += w,
                    }
                }
                assert_eq!(
                    (b.content_bytes, b.other_bytes, b.wholes, b.tail_bytes),
                    (content, others, wholes, tail),
                    "case {case} step {step}: the counters (content, others, wholes, tail) \
                     drifted: {log:?}"
                );
                assert!(
                    content <= 2 * MAX + 9000,
                    "case {case}: {content} B of content: {log:?}"
                );
                // A bound's worth since the last thinning, on top of what thinning keeps: one
                // state for each stretch of the stream, a few of each other kind, and every
                // connection event.
                let thinned = 256 * (pieces + wholes + 1) + 64 * conn_events + 8 * 600;
                assert!(
                    others <= MAX + 600 + thinned,
                    "case {case}: {others} B of other events: {log:?}"
                );
            }
            if let Some(w) = last_whole {
                assert!(
                    whole_received.is_some_and(|r| r >= w) || gap_after_last_whole,
                    "case {case}: the last whole screen R{w} was lost without a gap: {log:?}"
                );
            }
        }
        // Not vacuous: every kind of outcome was reached many times.
        assert!(
            gaps > 1000 && wholes_read > 1000 && pieces_read > 10_000,
            "{gaps} gaps, {wholes_read} whole screens and {pieces_read} pieces read"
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
        assert!(drained(&inbox).1);
    }

    #[test]
    fn a_gap_wakes_a_thread_that_waits_with_nothing_queued() {
        let inbox = SessionInbox::new(4096);
        assert!(inbox.push(output(0, 3000)));
        assert!(inbox.push(output(1, 3000)));
        assert!(!inbox.has_queued_items());
        // Returns at once: the gap alone is activity.
        assert!(inbox.wait_for_activity(None));
        assert!(drained(&inbox).1);
    }

    #[test]
    fn what_a_hub_kept_before_the_inbox_existed_comes_first_with_its_gap() {
        let mut early = Backlog::default();
        early.push(title("early"), 4096);
        early.push(output(0, 3000), 4096);
        early.push(output(1, 3000), 4096);
        early.push(output(2, 100), 4096);
        let inbox = SessionInbox::new(4096);
        assert!(inbox.push(output(3, 100)));
        inbox.adopt(early);
        let (got, gap) = drained(&inbox);
        assert!(gap);
        assert!(matches!(got.first(), Some(Event::Title { .. })));
        assert_eq!(raw(&got), "o2 o3");
        // The weights still add up: the next overflow is found where it should be.
        assert_eq!(inbox.queued_bytes(), 0);
        assert!(inbox.push(output(4, 3000)));
        assert!(inbox.push(output(5, 3000)));
        assert!(drained(&inbox).1);
    }

    #[test]
    fn a_closed_inbox_takes_nothing() {
        let inbox = SessionInbox::new(4096);
        inbox.close();
        assert!(!inbox.push(output(0, 16)));
        assert_eq!(inbox.queued_bytes(), 0);
    }
}
