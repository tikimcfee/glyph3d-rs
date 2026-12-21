//! Per-terminal session: single-writer `TerminalView` driven by `g3d-termd` 1.10 `EVENT state`,
//! dedicated worker thread, double-buffered `Screen` swap, `Op::Suspend` visibility gating,
//! separate `Reply -> Notice/TakeRefusal` channel, and sole ownership-recovery controller.
//!
//! The worker fills `working_screen` one of two ways: a `raw` subscription feeds `OUTPUT` /
//! `REPAINT` bytes through a local `glyph_vt::Vt`; a protocol 1.11 `cells` subscription applies
//! `CELLS` frames through the semantic mirror in `crate::cells` (no local VT parse), taking modes
//! and title from `EVENT state` and DECSET 2026 from `SYNC_ACTIVE`. Selection text and links are
//! read from the published `Screen` in both cases (`crate::screen_text`).

use crate::coalesce::CoalescePolicy;
use crate::conn::PanelConnState;
use crate::hub::HubInner;
use crate::inbox::{SessionInbox, WorkerControl};
use crate::screen_text;
use glyph_vt::{Theme, Vt};
use local_sock::sync::Locked;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::PoisonError;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};
use term_cells::{Cell, Modes, MouseFormat, MouseTracking, Screen};
use termd_client::{
    code, Error, Key, Modes as WireModes, Mouse, OwnerInfo, ReleaseReply, Role, StateEvent,
    Suspend, SyncReply, TakeOptions, TakeReply, TermdHandle, View, ViewReply, WelcomeExt,
    WriterInfo,
};

#[cfg(test)]
mod fuzz_sync;
mod worker;
use worker::{SessionWorker, WorkerStart};

fn epoch_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Blanks every cell, hides the cursor, clears clusters and hyperlinks, and stamps every row
/// dirty so downstream renderers drop all stale pixels on disconnect.
pub(crate) fn clear_screen_cells(screen: &mut Screen) {
    screen.generation = screen.generation.saturating_add(1);
    screen.cells.fill(Cell::BLANK);
    screen.row_gen.fill(screen.generation);
    screen.wrapped.fill(false);
    screen.cursor.visible = false;
    screen.clusters.clear();
    screen.hyperlinks.clear();
    screen.link_spans.clear();
}

/// Monotonic ordering cursor `(instance, generation, ver)` for `g3d-termd` 1.10 `EVENT state`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateCursor {
    pub instance: String,
    pub generation: u64,
    pub ver: u64,
}

impl StateCursor {
    /// Returns `true` when an incoming `(instance, generation, ver)` strictly advances past `self`
    /// (or belongs to a new `instance`). Strictly monotonic, non-dense (`ver` gaps allowed).
    pub fn accepts(&self, instance: &str, generation: u64, ver: u64) -> bool {
        self.instance != instance || (generation, ver) > (self.generation, self.ver)
    }
}

/// Scrollback view position and history depth of a subscription (`offset = 0` is live).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollbackState {
    pub offset: u64,
    pub max: u64,
    pub at_bottom: bool,
    pub viewing: bool,
}

impl Default for ScrollbackState {
    fn default() -> Self {
        Self {
            offset: 0,
            max: 0,
            at_bottom: true,
            viewing: false,
        }
    }
}

/// How a terminal's process exited (`Event::Exit`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExitInfo {
    pub code: Option<i32>,
    pub signal: Option<String>,
    pub seq: u64,
}

/// Cached same-generation transient lease token returned by `g3d-termd` (`transient_take`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedLease {
    pub generation: u64,
    pub lease: String,
    pub size: Option<(u16, u16)>,
}

/// Structured refusal from an asynchronous `take` or `resize` request (flows strictly on the
/// separate `Reply -> Notice/Refusal` channel; never mutates `TerminalView`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TakeRefusal {
    pub code: String,
    pub message: String,
    pub owner: Option<OwnerInfo>,
}

/// Live throughput and coalescing counters for a [`TerminalSession`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionStats {
    pub bytes_parsed: u64,
    /// Total raw `OUTPUT` + `REPAINT` VT payload bytes (for `cells` sessions: the first frame's
    /// size, then the PTY `seq` advance of each live frame) already reflected in the latest
    /// published [`Screen`] snapshot (lags [`Self::bytes_parsed`] while the coalescer holds).
    pub published_bytes: u64,
    pub publishes: u64,
    pub resizes_sent: u64,
    pub repaints_sent: u64,
    pub vt_errors: u64,
    /// Protocol 1.11 `CELLS` frames received (cells subscriptions only).
    pub cells_frames: u64,
    /// Total `CELLS` payload bytes received.
    pub cells_wire_bytes: u64,
    /// Times the session thread fell so far behind its stream that the hub dropped the unread
    /// screen content and the screen was asked for whole again.
    pub inbox_overflows: u64,
    /// Times the session thread parked with a screen it could not hand over yet, the consumer
    /// not having used the last one (`TerminalSession::frame_presented`). It parks again each
    /// time something else wakes it while that screen still waits, so this counts parkings,
    /// not screens. It stands still for a terminal whose output its display keeps up with.
    pub room_waits: u64,
    /// Screen frames granted to the daemon (`CREDIT`, cells subscriptions only).
    pub grants: u64,
}

/// Accumulated per-fill delta across all [`Vt::fill`] runs between two window
/// [`TerminalSession::pump`] drains.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScreenFillDelta {
    pub resized: bool,
    pub scrolled_top: u32,
    pub within_margins: bool,
    pub rewritten_cols: Vec<(u16, u16)>,
    pub vt_errors: u64,
    /// True when this fill included a whole-screen scrollback viewport repaint (entering, moving
    /// within, or returning from scrollback) rather than live in-place cell writes.
    pub scrollback_repaint: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PendingFillDelta {
    has_fill: bool,
    delta: ScreenFillDelta,
}

impl PendingFillDelta {
    fn capture_from_vt(&mut self, d: &glyph_vt::FillDelta, vt_errors: u64) {
        self.has_fill = true;
        self.delta.resized = d.resized;
        self.delta.scrolled_top = d.scrolled_top;
        self.delta.within_margins = d.within_margins();
        self.delta.vt_errors = vt_errors;
        self.delta.scrollback_repaint = false;
        self.delta.rewritten_cols.clear();
        if !d.resized {
            let rw = d.rewritten_cols();
            let rw_len = rw
                .iter()
                .rposition(|&(lo, hi)| lo < hi)
                .map_or(0, |i| i + 1);
            if rw_len > 0 {
                self.delta.rewritten_cols.extend_from_slice(&rw[..rw_len]);
            }
        }
    }

    fn merge(&mut self, next: &ScreenFillDelta, cols: u16, rows: u16) {
        if !self.has_fill {
            self.has_fill = true;
            self.delta.resized = next.resized;
            self.delta.scrolled_top = next.scrolled_top;
            self.delta.within_margins = next.within_margins;
            self.delta.vt_errors = next.vt_errors;
            self.delta.scrollback_repaint = next.scrollback_repaint;
            self.delta.rewritten_cols.clear();
            if !next.resized && !next.rewritten_cols.is_empty() {
                self.delta
                    .rewritten_cols
                    .extend_from_slice(&next.rewritten_cols);
            }
            return;
        }
        self.delta.vt_errors = self.delta.vt_errors.saturating_add(next.vt_errors);
        if self.delta.resized || next.resized {
            self.delta.resized = true;
            self.delta.scrolled_top = 0;
            self.delta.within_margins = false;
            self.delta.scrollback_repaint = false;
            self.delta.rewritten_cols.clear();
            return;
        }
        self.delta.scrollback_repaint |= next.scrollback_repaint;

        let prev_whole_scroll = !self.delta.within_margins && self.delta.scrolled_top > 0;
        let next_whole_scroll = !next.within_margins && next.scrolled_top > 0;

        if (prev_whole_scroll && next.within_margins)
            || (self.delta.within_margins && next_whole_scroll)
        {
            self.delta.within_margins = true;
            self.delta.scrolled_top = self.delta.scrolled_top.saturating_add(next.scrolled_top);
            self.delta.rewritten_cols.clear();
            if cols > 0 && rows > 0 {
                self.delta
                    .rewritten_cols
                    .resize(usize::from(rows), (0, cols));
            }
            return;
        }

        if next_whole_scroll {
            let shift = next.scrolled_top as usize;
            if shift >= self.delta.rewritten_cols.len() {
                self.delta.rewritten_cols.clear();
            } else if shift > 0 {
                self.delta.rewritten_cols.drain(..shift);
            }
        }
        if next.within_margins {
            self.delta.within_margins = true;
        }
        self.delta.scrolled_top = self.delta.scrolled_top.saturating_add(next.scrolled_top);
        union_rewritten_cols(&mut self.delta.rewritten_cols, &next.rewritten_cols);
    }

    fn take(&mut self) -> Option<ScreenFillDelta> {
        if !self.has_fill {
            return None;
        }
        self.has_fill = false;
        Some(std::mem::take(&mut self.delta))
    }
}

fn union_rewritten_cols(dst: &mut Vec<(u16, u16)>, src: &[(u16, u16)]) {
    let src_len = src
        .iter()
        .rposition(|&(lo, hi)| lo < hi)
        .map_or(0, |i| i + 1);
    if src_len == 0 {
        return;
    }
    if dst.len() < src_len {
        dst.resize(src_len, (0, 0));
    }
    for (y, &(slo, shi)) in src[..src_len].iter().enumerate() {
        if slo >= shi {
            continue;
        }
        let (dlo, dhi) = dst[y];
        dst[y] = if dlo < dhi {
            (dlo.min(slo), dhi.max(shi))
        } else {
            (slo, shi)
        };
    }
}

#[derive(Clone)]
struct PublishedMeta {
    state_cursor: Option<StateCursor>,
    state_event: Option<StateEvent>,
    created_at: Option<u64>,
    osc_title: String,
    pwd: Option<String>,
    modes: Modes,
    mouse_sgr: bool,
    cursor_color: u32,
    scrollback: ScrollbackState,
    bell_total: u64,
    role: Role,
    owner: Option<OwnerInfo>,
    last_writer: Option<WriterInfo>,
    transient_own: bool,
    cached_lease: Option<CachedLease>,
    was_durable_owner: bool,
    suspended: bool,
    conn_state: PanelConnState,
    exit: Option<ExitInfo>,
    closed: bool,
    last_error: Option<(String, String)>,
    meta_gen: u64,
}

/// Upper bound on a single `OSC 52` clipboard write accepted from a terminal (1 MiB UTF-8).
pub const MAX_CLIPBOARD_WRITE_BYTES: usize = termd_client::MAX_CLIPBOARD_BYTES;
/// Maximum byte length accepted for an OSC 52 selection target string (e.g. `"c"`, `"p"`, `"cp"`).
const MAX_CLIPBOARD_SELECTION_BYTES: usize = 16;
/// Maximum queued unread `OSC 52` clipboard writes retained per session (oldest dropped first).
pub(crate) const MAX_PENDING_CLIPBOARD_WRITES: usize = 8;

/// One `OSC 52` clipboard write emitted by a terminal (`Raw` `VtEvent::ClipboardWrite` or
/// `Cells` `Event::Clipboard`).
///
/// `selection` names the OSC 52 target (`"c"` clipboard, `"p"` primary, etc.). An empty `text`
/// represents an explicit `OSC 52 ; <sel> ; ST` clear.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardWrite {
    pub selection: String,
    pub text: String,
}

/// Push a bounded `OSC 52` clipboard write onto `queue`, dropping invalid selections or oversized
/// payloads (`> MAX_CLIPBOARD_WRITE_BYTES`) and evicting the oldest entry if the queue is full.
pub(crate) fn push_clipboard_write(
    queue: &mut VecDeque<ClipboardWrite>,
    selection: String,
    text: String,
) -> bool {
    if text.len() > MAX_CLIPBOARD_WRITE_BYTES || selection.len() > MAX_CLIPBOARD_SELECTION_BYTES {
        return false;
    }
    if !selection.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return false;
    }
    let selection = if selection.is_empty() {
        "c".to_owned()
    } else {
        selection
    };
    while queue.len() >= MAX_PENDING_CLIPBOARD_WRITES {
        queue.pop_front();
    }
    queue.push_back(ClipboardWrite { selection, text });
    true
}

struct PublishedSlot {
    screen: Screen,
    meta: PublishedMeta,
    pending_delta: PendingFillDelta,
    pending_notices: Vec<String>,
    pending_take_refusals: Vec<TakeRefusal>,
    pending_clipboard_writes: VecDeque<ClipboardWrite>,
}

/// The states of a session's room for a screen ([`Room`]).
///
/// The worker hands over a changed screen only from `FREE`, and marks it `SPENT` before the
/// consumer can see that screen. Before it parks with something that waits for the consumer
/// (another screen to hand over, or a grant it owes the daemon), it moves `SPENT` to `WAITING`.
/// The consumer's side ([`TerminalSession::frame_presented`]) moves it back to `FREE` and wakes
/// the worker if it was `WAITING`.
pub(crate) mod room {
    pub(crate) const FREE: u8 = 0;
    pub(crate) const SPENT: u8 = 1;
    pub(crate) const WAITING: u8 = 2;
}

/// Whether a session's consumer has room for a screen, and which screen took it: one word,
/// so that "room back for the screen I took" is a single compare-and-swap.
///
/// The low two bits are the state ([`room`]); the rest is the number of the last screen that
/// took room. Only the worker changes the number, as it hands that screen over with the slot
/// held. The consumer only moves the state, and only while the number is the one it took: a
/// frame that showed an older screen returns nothing, whatever the two threads' timing.
pub(crate) struct Room(AtomicU64);

impl Room {
    const STATE: u64 = 0b11;

    pub(crate) fn new() -> Self {
        Self(AtomicU64::new(u64::from(room::FREE)))
    }

    pub(crate) fn state(&self) -> u8 {
        (self.0.load(Ordering::Acquire) & Self::STATE) as u8
    }

    /// The number of the last screen that took room.
    pub(crate) fn seq(&self) -> u64 {
        self.0.load(Ordering::Acquire) >> 2
    }

    /// The worker, with the slot held: a changed screen is handed over. It takes the room and
    /// the next number.
    pub(crate) fn take(&self) {
        // Only this thread changes the number, so a plain store cannot lose one; a consumer
        // returning room for the screen before this one at the same moment either lands
        // first and is overwritten, or finds the number changed.
        let seq = self.seq();
        self.0.store(
            (seq.wrapping_add(1) << 2) | u64::from(room::SPENT),
            Ordering::Release,
        );
    }

    /// The worker, about to wait for the consumer to use the screen that is out. `false` when
    /// there is room: nothing to wait for.
    pub(crate) fn park(&self) -> bool {
        let mut cur = self.0.load(Ordering::Acquire);
        loop {
            match (cur & Self::STATE) as u8 {
                room::FREE => return false,
                room::WAITING => return true,
                _ => {
                    let parked = (cur & !Self::STATE) | u64::from(room::WAITING);
                    match self.0.compare_exchange_weak(
                        cur,
                        parked,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return true,
                        Err(now) => cur = now,
                    }
                }
            }
        }
    }

    /// The consumer: the screen numbered `taken` was used. Returns whether the worker was
    /// parked and is to be woken. Does nothing when a newer screen has been handed over since
    /// (its room is not this caller's to return), or when the room is free already.
    pub(crate) fn give_back(&self, taken: u64) -> bool {
        let mut cur = self.0.load(Ordering::Acquire);
        loop {
            let state = (cur & Self::STATE) as u8;
            if cur >> 2 != taken || state == room::FREE {
                return false;
            }
            let free = (cur & !Self::STATE) | u64::from(room::FREE);
            match self
                .0
                .compare_exchange_weak(cur, free, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return state == room::WAITING,
                Err(now) => cur = now,
            }
        }
    }

    /// Puts the room in `state`, the number as it is: for tests that stand in for the consumer
    /// or the worker.
    #[cfg(test)]
    pub(crate) fn set_state(&self, state: u8) {
        let cur = self.0.load(Ordering::Acquire);
        self.0
            .store((cur & !Self::STATE) | u64::from(state), Ordering::Release);
    }
}

pub(crate) struct SessionShared {
    published: Mutex<PublishedSlot>,
    has_news: AtomicBool,
    pub(crate) room: Room,
    bytes_parsed: AtomicU64,
    published_bytes: AtomicU64,
    publishes: AtomicU64,
    resizes_sent: AtomicU64,
    repaints_sent: AtomicU64,
    vt_errors: AtomicU64,
    cells_frames: AtomicU64,
    cells_wire_bytes: AtomicU64,
    pub(crate) inbox_overflows: AtomicU64,
    room_waits: AtomicU64,
    grants: AtomicU64,
    resize_asked: AtomicBool,
    pending_live: AtomicBool,
    panel_visible: AtomicBool,
    awaiting_unsuspend_state: AtomicBool,
    /// The caller asked for this session's transient lease itself (`take` with `transient`,
    /// not a recall) and alone lets it go (`release`). Until it
    /// does, the session leaves that lease alone: no release when the panel or window is
    /// hidden, and no recall after a reconnect (the caller asks again if it still wants it).
    caller_lease: AtomicBool,
}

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

/// Grants of screen frames (`CREDIT`) waiting to be written: one per handle, all written
/// together by a thread of their own ([`run_grant_worker`]).
///
/// Not the hub's command queue: its thread waits for the daemon's answer to each request, and
/// a request the daemon is slow to answer (a resize of a terminal with a long history, a
/// daemon that has stopped answering) would hold back every terminal's next screen with it.
/// The grant thread waits for no answer.
pub(crate) struct GrantQueue {
    state: Mutex<GrantState>,
    cv: Condvar,
}

struct GrantState {
    handles: Vec<u32>,
    closed: bool,
}

impl GrantQueue {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(GrantState {
                handles: Vec::new(),
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }

    /// A grant for `handle` is to be sent. One per handle is kept: a second before the first
    /// has gone says nothing more (the daemon holds one grant at most).
    pub(crate) fn push(&self, handle: u32) {
        let mut guard = self.state.locked();
        if guard.closed {
            return;
        }
        if !guard.handles.contains(&handle) {
            guard.handles.push(handle);
            self.cv.notify_one();
        }
    }

    /// Waits for grants and takes them all. `None` once the queue is closed.
    pub(crate) fn take(&self) -> Option<Vec<u32>> {
        let mut guard = self.state.locked();
        while guard.handles.is_empty() && !guard.closed {
            guard = self.cv.wait(guard).unwrap_or_else(PoisonError::into_inner);
        }
        (!guard.closed).then(|| std::mem::take(&mut guard.handles))
    }

    pub(crate) fn close(&self) {
        let mut guard = self.state.locked();
        guard.closed = true;
        self.cv.notify_all();
    }
}

/// Writes the hub's grants as they come, the pending ones in one write. A grant that could
/// not be written is not kept: the connection is going down, and the subscriptions it puts
/// back start with a grant each.
pub(crate) fn run_grant_worker(termd: TermdHandle, queue: Arc<GrantQueue>) {
    while let Some(handles) = queue.take() {
        let grants: Vec<(u32, u32)> = handles.iter().map(|&h| (h, 1)).collect();
        if let Err(e) = termd.credit(&grants) {
            log::debug!("{} screen grant(s) were not sent: {e}", handles.len());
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

/// Window-side handle to one live terminal running its emulator on its own background thread.
pub struct TerminalSession {
    hub: Arc<HubInner>,
    id: String,
    handle: u32,
    inbox: Arc<SessionInbox>,
    shared: Arc<SessionShared>,
    /// Ping-ponged `Arc<Screen>` front/back buffers (sharing the same `screen_id`) so callers
    /// can hold `Arc::clone(session.screen_arc())` while `pump()` updates only dirty rows into
    /// the unshared back buffer with zero full-grid clones.
    front_screen: Arc<Screen>,
    back_screen: Arc<Screen>,
    last_fill_delta: Option<ScreenFillDelta>,
    last_notices: Vec<String>,
    last_take_refusals: Vec<TakeRefusal>,
    last_clipboard_writes: VecDeque<ClipboardWrite>,
    meta: PublishedMeta,
    display_title: String,
    seen_bells: u64,
    seen_meta_gen: u64,
    /// The number of the screen this side last took from the slot ([`Room::seq`]).
    taken_seq: AtomicU64,
    worker: Option<JoinHandle<()>>,
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        self.inbox.close();
        self.hub.unregister_session(self.handle);
        if let Some(join) = self.worker.take() {
            let _ = join.join();
        }
        if !self.meta.closed && !self.hub.is_closing() {
            self.hub.send_async(AsyncCmd::Unsubscribe {
                handle: self.handle,
            });
        }
    }
}

impl TerminalSession {
    #[expect(
        clippy::too_many_arguments,
        reason = "internal constructor wiring hub, initial subscription seed, policy, inbox, and wake"
    )]
    pub(crate) fn spawn_worker(
        hub: Arc<HubInner>,
        id: String,
        handle: u32,
        role: Role,
        initial_transient: bool,
        initial_lease: Option<CachedLease>,
        initial_durable: bool,
        initial_created_at: Option<u64>,
        cols: u16,
        rows: u16,
        initial_conn_state: PanelConnState,
        panel_visible: bool,
        state_events: bool,
        cells_mode: bool,
        theme: Theme,
        policy: CoalescePolicy,
        inbox: Arc<SessionInbox>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, Error> {
        let mut initial_vt = Vt::new(cols, rows, &theme);
        let mut initial_screen = Screen::new(cols, rows);
        if initial_conn_state.is_live() {
            initial_vt.fill(&mut initial_screen);
        } else {
            clear_screen_cells(&mut initial_screen);
        }
        let initial_cursor_color = initial_vt.cursor_color();
        let initial_modes = initial_screen.modes;
        let front_screen = Arc::new(initial_screen.clone());
        let back_screen = Arc::new(initial_screen.clone());
        let initial_suspended =
            !panel_visible && hub.termd_handle().welcome().has_feature("suspend");

        let initial_meta = PublishedMeta {
            state_cursor: None,
            state_event: None,
            created_at: initial_created_at,
            osc_title: String::new(),
            pwd: None,
            modes: initial_modes,
            mouse_sgr: false,
            cursor_color: initial_cursor_color,
            scrollback: ScrollbackState::default(),
            bell_total: 0,
            role,
            owner: None,
            last_writer: None,
            transient_own: initial_transient,
            cached_lease: initial_lease.clone(),
            was_durable_owner: initial_durable,
            suspended: initial_suspended,
            conn_state: initial_conn_state.clone(),
            exit: None,
            closed: false,
            last_error: None,
            meta_gen: 0,
        };

        let shared = Arc::new(SessionShared {
            published: Mutex::new(PublishedSlot {
                screen: initial_screen,
                meta: initial_meta.clone(),
                pending_delta: PendingFillDelta::default(),
                pending_notices: Vec::new(),
                pending_take_refusals: Vec::new(),
                pending_clipboard_writes: VecDeque::new(),
            }),
            has_news: AtomicBool::new(false),
            room: Room::new(),
            bytes_parsed: AtomicU64::new(0),
            published_bytes: AtomicU64::new(0),
            publishes: AtomicU64::new(0),
            resizes_sent: AtomicU64::new(0),
            repaints_sent: AtomicU64::new(0),
            vt_errors: AtomicU64::new(0),
            cells_frames: AtomicU64::new(0),
            cells_wire_bytes: AtomicU64::new(0),
            inbox_overflows: AtomicU64::new(0),
            room_waits: AtomicU64::new(0),
            grants: AtomicU64::new(0),
            resize_asked: AtomicBool::new(false),
            pending_live: AtomicBool::new(false),
            panel_visible: AtomicBool::new(panel_visible),
            awaiting_unsuspend_state: AtomicBool::new(false),
            caller_lease: AtomicBool::new(false),
        });

        let worker_inbox = Arc::clone(&inbox);
        let worker_shared = Arc::clone(&shared);
        let worker_hub = Arc::downgrade(&hub);
        let worker_id = id.clone();
        let thread_name = format!("term-vt:{id}");

        let guard_inbox = Arc::clone(&inbox);
        let guard_shared = Arc::clone(&shared);
        let guard_wake = Arc::clone(&wake);
        let guard_id = id.clone();
        let worker = thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                run_session_thread(
                    &guard_id,
                    &guard_inbox,
                    &guard_shared,
                    &*guard_wake,
                    move || {
                        SessionWorker::new(WorkerStart {
                            handle,
                            session_id: worker_id,
                            cols,
                            rows,
                            role,
                            transient_own: initial_transient,
                            lease: initial_lease,
                            was_durable_owner: initial_durable,
                            created_at: initial_created_at,
                            conn_state: initial_conn_state,
                            panel_visible,
                            state_events_active: state_events,
                            cells_mode,
                            theme,
                            policy,
                            vt: initial_vt,
                            inbox: worker_inbox,
                            shared: worker_shared,
                            hub_weak: worker_hub,
                            wake,
                        })
                        .run();
                    },
                );
            })
            .map_err(Error::Io)?;

        Ok(Self {
            hub,
            display_title: id.clone(),
            id,
            handle,
            inbox,
            shared,
            front_screen,
            back_screen,
            last_fill_delta: None,
            last_notices: Vec::new(),
            last_take_refusals: Vec::new(),
            last_clipboard_writes: VecDeque::new(),
            meta: initial_meta,
            seen_bells: 0,
            seen_meta_gen: 0,
            taken_seq: AtomicU64::new(0),
            worker: Some(worker),
        })
    }

    /// The inbox the session thread reads, for a test to send it a `WorkerControl`.
    #[cfg(test)]
    pub(crate) fn inbox_for_test(&self) -> &Arc<SessionInbox> {
        &self.inbox
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn handle(&self) -> u32 {
        self.handle
    }

    pub fn screen(&self) -> &Screen {
        &self.front_screen
    }

    /// Cheap zero-copy handle to the latest pumped [`Screen`] (`Arc::clone` instead of copying
    /// the full cell grid on every tick).
    #[must_use]
    pub fn screen_arc(&self) -> &Arc<Screen> {
        &self.front_screen
    }

    pub fn set_theme(&self, theme: Theme) {
        self.inbox.set_theme(theme);
    }

    pub fn cursor_color(&self) -> u32 {
        self.meta.cursor_color
    }

    pub fn title(&self) -> &str {
        &self.display_title
    }

    pub fn osc_title(&self) -> &str {
        &self.meta.osc_title
    }

    pub fn pwd(&self) -> Option<&str> {
        self.meta.pwd.as_deref()
    }

    pub fn modes(&self) -> Modes {
        self.meta.modes
    }

    pub fn mouse_sgr(&self) -> bool {
        self.meta.mouse_sgr
    }

    pub fn scrollback(&self) -> ScrollbackState {
        self.meta.scrollback
    }

    pub fn take_bell(&mut self) -> u64 {
        let delta = self.meta.bell_total.saturating_sub(self.seen_bells);
        self.seen_bells = self.meta.bell_total;
        delta
    }

    pub fn role(&self) -> Role {
        self.meta.role
    }

    /// Whether this session currently holds a protocol 1.9 timerless transient ownership lease
    /// (`Role::Own` with `transient == true`).
    #[must_use]
    pub fn is_transient_owner(&self) -> bool {
        let slot = self.shared.published.locked();
        slot.meta.role == Role::Own && slot.meta.transient_own
    }

    /// Release an active transient ownership lease (if held and not caller-managed), restoring
    /// `pre_lease_size` and reinstating `prior_owner` in 0 ms. Leaves durable `Role::Own`
    /// untouched. Returns `true` when a `release` command was queued.
    pub fn release_transient_lease(&self) -> bool {
        if self.is_transient_owner() && !self.shared.caller_lease.load(Ordering::Acquire) {
            self.send_release(None);
            true
        } else {
            false
        }
    }

    pub fn owner(&self) -> Option<&OwnerInfo> {
        self.meta.owner.as_ref()
    }

    pub fn last_writer(&self) -> Option<&WriterInfo> {
        self.meta.last_writer.as_ref()
    }

    pub fn created_at(&self) -> Option<u64> {
        self.meta.created_at
    }

    pub fn is_awaiting_unsuspend_state(&self) -> bool {
        self.shared.awaiting_unsuspend_state.load(Ordering::Acquire)
    }

    pub fn is_visible(&self) -> bool {
        self.shared.panel_visible.load(Ordering::Acquire)
    }

    /// The host drew this terminal's screen in a frame it presented, or took its news and
    /// will present nothing for it though the terminal is shown: the session may hand over its
    /// next screen. For hosts whose hub paces by [`crate::PublishPace::Frames`]; under
    /// [`crate::PublishPace::Taken`], [`Self::pump`] calls it.
    ///
    /// Room comes back for the screen this side last took ([`Self::pump`]). If the session
    /// has handed over a newer one since (at a boundary it does so without room: a whole
    /// screen from the daemon, the end of the program), the frame that was presented did not
    /// draw it, and this returns nothing: the host was woken for that screen, takes it, and
    /// says so again once it has shown it.
    ///
    /// One compare-and-swap, and a wake of the session's thread only if it was parked:
    /// harmless to call for a session that waits for nothing, and calling it twice is calling
    /// it once.
    pub fn frame_presented(&self) {
        if self
            .shared
            .room
            .give_back(self.taken_seq.load(Ordering::Relaxed))
        {
            self.inbox.push_control(WorkerControl::Room);
        }
    }

    /// Whether the session's thread is parked until [`Self::frame_presented`] is called: it
    /// has a screen it may not hand over yet, or the daemon is waiting to be told that the
    /// last one was shown before it sends another.
    #[must_use]
    pub fn waiting_for_frame(&self) -> bool {
        self.shared.room.state() == room::WAITING
    }

    /// Marks this panel visible or hidden, and sends termd the matching per-handle suspend.
    ///
    /// - Hiding releases any transient lease first (in FIFO order), then sends the suspend.
    /// - Showing marks `awaiting_unsuspend_state = true` so pre-hide `role`/`owner`/`size` never
    ///   drive decisions before the post-unsuspend `EVENT state` lands.
    pub fn set_visible(&self, visible: bool) {
        let prev_panel = self.shared.panel_visible.swap(visible, Ordering::AcqRel);
        if prev_panel == visible {
            return;
        }
        let supports_suspend = self.hub.termd_handle().welcome().has_feature("suspend");
        let can_send_suspend =
            supports_suspend && !self.meta.closed && !self.meta.conn_state.is_ended();
        let awaiting = visible && can_send_suspend;
        self.shared
            .awaiting_unsuspend_state
            .store(awaiting, Ordering::Release);
        if !visible {
            let is_transient = {
                let slot = self.shared.published.locked();
                slot.meta.role == Role::Own && slot.meta.transient_own
            };
            if is_transient && !self.shared.caller_lease.load(Ordering::Acquire) {
                self.send_release(None);
            }
        }
        self.inbox.push_control(WorkerControl::Visibility {
            panel_visible: visible,
            awaiting_unsuspend: awaiting,
        });

        if can_send_suspend {
            self.hub.send_async(AsyncCmd::Suspend {
                req: Suspend {
                    handle: Some(self.handle),
                    all: None,
                    suspended: !visible,
                },
            });
        }
    }

    pub fn conn_state(&self) -> &PanelConnState {
        &self.meta.conn_state
    }

    pub fn is_live(&self) -> bool {
        self.meta.conn_state.is_live() && !self.is_ended()
    }

    pub fn is_pending_live(&self) -> bool {
        self.shared.pending_live.load(Ordering::Acquire)
    }

    pub fn exit_status(&self) -> Option<&ExitInfo> {
        self.meta.exit.as_ref()
    }

    pub fn is_ended(&self) -> bool {
        self.meta.exit.is_some() || self.meta.closed || self.meta.conn_state.is_ended()
    }

    pub fn is_closed(&self) -> bool {
        self.meta.closed
    }

    pub fn last_error(&self) -> Option<(&str, &str)> {
        self.meta
            .last_error
            .as_ref()
            .map(|(c, m)| (c.as_str(), m.as_str()))
    }

    pub fn stats(&self) -> SessionStats {
        SessionStats {
            bytes_parsed: self.shared.bytes_parsed.load(Ordering::Relaxed),
            published_bytes: self.shared.published_bytes.load(Ordering::Acquire),
            publishes: self.shared.publishes.load(Ordering::Relaxed),
            resizes_sent: self.shared.resizes_sent.load(Ordering::Relaxed),
            repaints_sent: self.shared.repaints_sent.load(Ordering::Relaxed),
            vt_errors: self.shared.vt_errors.load(Ordering::Relaxed),
            cells_frames: self.shared.cells_frames.load(Ordering::Relaxed),
            cells_wire_bytes: self.shared.cells_wire_bytes.load(Ordering::Relaxed),
            inbox_overflows: self.shared.inbox_overflows.load(Ordering::Relaxed),
            room_waits: self.shared.room_waits.load(Ordering::Relaxed),
            grants: self.shared.grants.load(Ordering::Relaxed),
        }
    }

    /// Swaps in any finished screen/metadata published by `SessionWorker` since the last call.
    /// Returns `true` iff the visible screen, metadata, notices, refusals, fill delta, or queued
    /// `OSC 52` clipboard writes changed.
    pub fn pump(&mut self) -> bool {
        if !self.shared.has_news.swap(false, Ordering::Acquire) {
            return false;
        }
        let mut guard = self.shared.published.locked();
        // Which screen this is: the one room will be returned for.
        self.taken_seq
            .store(self.shared.room.seq(), Ordering::Relaxed);
        let meta_changed = guard.meta.meta_gen != self.seen_meta_gen;
        let screen_changed = ping_pong_sync_screen(
            &guard.screen,
            guard.meta.modes,
            &guard.meta.osc_title,
            &mut self.front_screen,
            &mut self.back_screen,
        );
        let fill_delta = guard.pending_delta.take();
        let notices = std::mem::take(&mut guard.pending_notices);
        let refusals = std::mem::take(&mut guard.pending_take_refusals);
        let has_clipboard = !guard.pending_clipboard_writes.is_empty();
        if has_clipboard {
            self.last_clipboard_writes
                .extend(guard.pending_clipboard_writes.drain(..));
        }
        if meta_changed {
            self.meta = guard.meta.clone();
            self.seen_meta_gen = guard.meta.meta_gen;
            if self.meta.osc_title.is_empty() {
                if self.display_title != self.id {
                    self.display_title.clone_from(&self.id);
                }
            } else if self.display_title != self.meta.osc_title {
                self.display_title.clone_from(&self.meta.osc_title);
            }
        }
        drop(guard);
        let has_notices = !notices.is_empty();
        if has_notices {
            self.last_notices.extend(notices);
        }
        let has_refusals = !refusals.is_empty();
        if has_refusals {
            self.last_take_refusals.extend(refusals);
        }
        // A consumer with no frame loop has used a screen by taking it: the one it just took.
        if self.hub.pace() == crate::PublishPace::Taken {
            self.frame_presented();
        }
        let has_fill_delta = fill_delta.is_some();
        if let Some(next) = fill_delta {
            match &mut self.last_fill_delta {
                Some(existing) => {
                    let mut acc = PendingFillDelta {
                        has_fill: true,
                        delta: std::mem::take(existing),
                    };
                    acc.merge(&next, self.front_screen.cols, self.front_screen.rows);
                    *existing = acc.delta;
                }
                None => self.last_fill_delta = Some(next),
            }
        }
        screen_changed
            || meta_changed
            || has_notices
            || has_refusals
            || has_fill_delta
            || has_clipboard
    }

    pub fn take_fill_delta(&mut self) -> Option<ScreenFillDelta> {
        self.last_fill_delta.take()
    }

    pub fn take_notices(&mut self) -> Vec<String> {
        std::mem::take(&mut self.last_notices)
    }

    pub fn take_refusals(&mut self) -> Vec<TakeRefusal> {
        std::mem::take(&mut self.last_take_refusals)
    }

    /// Pop the next queued `OSC 52` clipboard write emitted by this terminal (`Raw` VT
    /// `VtEvent::ClipboardWrite` or `Cells` `Event::Clipboard`), if any. Lock-free on the UI
    /// thread because [`Self::pump`] drains pending writes under the same lock acquisition.
    #[must_use]
    pub fn take_clipboard_write(&mut self) -> Option<ClipboardWrite> {
        self.last_clipboard_writes.pop_front()
    }

    /// Stream text of the displayed screen between two cell boundaries (`Vt::text` rules;
    /// read from the last [`Self::pump`]ed screen, for `raw` and `cells` sessions alike).
    pub fn text(&self, col0: u16, row0: u16, col1: u16, row1: u16) -> String {
        screen_text::text(&self.front_screen, col0, row0, col1, row1)
    }

    /// Rectangular selection text of the displayed screen (`Vt::block_text` rules).
    pub fn block_text(&self, col0: u16, row0: u16, col1: u16, row1: u16) -> String {
        screen_text::block_text(&self.front_screen, col0, row0, col1, row1)
    }

    /// One displayed row, trailing whitespace trimmed (`Vt::row_text` rules).
    pub fn row_text(&self, row: u16) -> String {
        screen_text::row_text(&self.front_screen, row)
    }

    /// The `OSC 8` hyperlink URI under a displayed cell (a wide tail resolves its head).
    pub fn link_at(&self, col: u16, row: u16) -> Option<String> {
        self.front_screen.hyperlink_at(col, row).map(str::to_owned)
    }

    // ── Synchronous RPCs (replies NEVER mutate `TerminalView`) ───────────────

    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), Error> {
        self.shared.resizes_sent.fetch_add(1, Ordering::Relaxed);
        self.shared.resize_asked.store(true, Ordering::Release);
        self.hub.termd_handle().resize(self.handle, cols, rows)
    }

    /// Sends `take` synchronously; the reply reports success/refusal only and NEVER mutates
    /// `TerminalView` (the authoritative `EVENT state` updates `TerminalView` on the worker).
    pub fn take(&mut self, opts: &TakeOptions) -> Result<TakeReply, Error> {
        if opts.size.is_some() {
            self.shared.resize_asked.store(true, Ordering::Release);
        }
        if opts.transient && !opts.recall {
            self.shared.caller_lease.store(true, Ordering::Release);
        }
        let reply = self.hub.termd_handle().take_with(self.handle, opts);
        if reply.is_err() && opts.transient && !opts.recall {
            self.shared.caller_lease.store(false, Ordering::Release);
        }
        reply
    }

    /// Sends `release` synchronously; clears armed recall/durable ownership via `WorkerControl`
    /// (reset point 3) without mutating `TerminalView` from the reply.
    pub fn release(&mut self, restore: Option<(u16, u16)>) -> Result<ReleaseReply, Error> {
        self.shared.caller_lease.store(false, Ordering::Release);
        self.inbox
            .push_control(WorkerControl::ClearOwnershipOnRelease);
        let res = self.hub.termd_handle().release(self.handle, restore);
        self.inbox
            .push_control(WorkerControl::ClearOwnershipOnRelease);
        res
    }

    pub fn viewport(&self, cols: u16, rows: u16) -> Result<(), Error> {
        self.hub.termd_handle().viewport(self.handle, cols, rows)
    }

    pub fn sync(&self) -> Result<SyncReply, Error> {
        self.hub.termd_handle().sync(self.handle)
    }

    pub fn key(&self, key: &Key) -> Result<(), Error> {
        self.hub.termd_handle().key(self.handle, key)
    }

    pub fn paste(&self, text: &str) -> Result<(), Error> {
        self.hub.termd_handle().paste(self.handle, text)
    }

    pub fn mouse(&self, mouse: &Mouse) -> Result<(), Error> {
        self.hub.termd_handle().mouse(self.handle, mouse)
    }

    pub fn input(&self, bytes: &[u8]) -> Result<(), Error> {
        self.hub.termd_handle().input(self.handle, bytes)
    }

    /// Asks the daemon for a scrollback view and waits for its answer. The offsets are known
    /// at once; whether the screen is a scrollback page (`scrollback().viewing`) changes when
    /// the whole screen the daemon sends next arrives, as it does for [`Self::send_view`].
    pub fn view(&mut self, view: View) -> Result<ViewReply, Error> {
        let reply = self.hub.termd_handle().view(self.handle, view)?;
        self.meta.scrollback.offset = reply.offset;
        self.meta.scrollback.max = reply.max.max(reply.offset);
        self.meta.scrollback.at_bottom =
            self.meta.scrollback.offset == 0 && !self.meta.scrollback.viewing;
        self.inbox.push_control(WorkerControl::ViewReply {
            offset: reply.offset,
            max: reply.max,
        });
        Ok(reply)
    }

    pub fn repaint(&self) -> Result<(), Error> {
        self.shared.repaints_sent.fetch_add(1, Ordering::Relaxed);
        self.hub.termd_handle().repaint(self.handle)
    }

    pub fn kill(&self) -> Result<(), Error> {
        self.hub.termd_handle().kill(&self.id)
    }

    // ── Non-blocking UI dispatchers ──────────────────────────────────────────

    fn accepts_input(&self) -> bool {
        self.is_live() && self.meta.role != Role::Watch
    }

    pub fn send_key(&self, key: Key) {
        if !self.accepts_input() {
            return;
        }
        self.hub.send_async(AsyncCmd::Key {
            handle: self.handle,
            id: self.id.clone(),
            key,
        });
    }

    pub fn send_paste(&self, text: String) {
        if !self.accepts_input() || text.is_empty() {
            return;
        }
        self.hub.send_async(AsyncCmd::Paste {
            handle: self.handle,
            id: self.id.clone(),
            text,
        });
    }

    pub fn send_mouse(&self, mouse: Mouse) {
        if !self.accepts_input() {
            return;
        }
        self.hub.send_async(AsyncCmd::Mouse {
            handle: self.handle,
            id: self.id.clone(),
            mouse,
        });
    }

    pub fn send_resize(&self, cols: u16, rows: u16) {
        self.send_resize_inner(cols, rows, false, TakeOptions::default());
    }

    pub fn send_take_and_resize(&self, cols: u16, rows: u16) {
        self.send_take_and_resize_with(cols, rows, TakeOptions::default());
    }

    /// Queue a non-blocking `take` with explicit protocol 1.9/1.10 [`TakeOptions`] (e.g.
    /// `if_vacant: true, transient: true, size: Some((cols, rows))`) followed by a resize when
    /// `opts.size` is `None`. Never resizes if `take` is refused or returns a non-`Own` role.
    pub fn send_take_and_resize_with(&self, cols: u16, rows: u16, opts: TakeOptions) {
        self.send_resize_inner(cols, rows, true, opts);
    }

    fn send_resize_inner(&self, cols: u16, rows: u16, take_first: bool, take_opts: TakeOptions) {
        if self.is_awaiting_unsuspend_state()
            && (self.is_live() || self.is_pending_live())
            && self.role() != Role::Watch
        {
            if take_first {
                // Never blindly steal ownership before post-unsuspend `EVENT state` reveals the
                // current owner; emit a refusal so the host snaps any preview box back.
                {
                    let mut guard = self.shared.published.locked();
                    guard.pending_take_refusals.push(TakeRefusal {
                        code: code::BUSY.to_owned(),
                        message: "panel is refreshing after show; retry".to_owned(),
                        owner: None,
                    });
                }
                self.shared.has_news.store(true, Ordering::Release);
                (self.hub.wake_fn())();
            } else {
                self.inbox.push_control(WorkerControl::DeferredResize {
                    cols,
                    rows,
                    take_first: false,
                });
            }
            return;
        }
        if !self.accepts_input() {
            return;
        }
        self.shared.resize_asked.store(true, Ordering::Release);
        self.hub.send_async(AsyncCmd::Resize {
            handle: self.handle,
            id: self.id.clone(),
            cols,
            rows,
            take_first,
            take_opts,
            shared: Arc::clone(&self.shared),
            wake: self.hub.wake_fn(),
        });
    }

    pub fn send_view(&self, view: View) {
        if !self.is_live() {
            return;
        }
        self.hub.send_async(AsyncCmd::View {
            handle: self.handle,
            id: self.id.clone(),
            view,
            inbox: Arc::clone(&self.inbox),
        });
    }

    pub fn send_release(&self, restore: Option<(u16, u16)>) {
        if self.meta.closed || self.meta.conn_state.is_ended() {
            return;
        }
        self.shared.caller_lease.store(false, Ordering::Release);
        self.inbox
            .push_control(WorkerControl::ClearOwnershipOnRelease);
        self.hub.send_async(AsyncCmd::Release {
            handle: self.handle,
            id: self.id.clone(),
            restore,
            inbox: Arc::clone(&self.inbox),
        });
    }

    pub fn send_viewport(&self, cols: u16, rows: u16) {
        if !self.is_live() {
            return;
        }
        self.hub.send_async(AsyncCmd::Viewport {
            handle: self.handle,
            id: self.id.clone(),
            cols,
            rows,
        });
    }

    pub fn send_input(&self, bytes: Vec<u8>) {
        if !self.accepts_input() || bytes.is_empty() {
            return;
        }
        self.hub.send_async(AsyncCmd::Input {
            handle: self.handle,
            id: self.id.clone(),
            bytes,
        });
    }
}

// ── Background session worker (SOLE WRITER of TerminalView & ownership recovery) ──

pub(crate) fn daemon_repaints_after_grow(proto: [u32; 2]) -> bool {
    proto[0] > 1 || (proto[0] == 1 && proto[1] >= 6)
}

pub(crate) fn daemon_speaks_1_11(proto: [u32; 2]) -> bool {
    proto[0] > 1 || (proto[0] == 1 && proto[1] >= 11)
}

/// Merges authoritative `g3d-termd` `EVENT state` `WireModes` onto a `term_cells::Modes`
/// baseline, taking the daemon's protocol version into account.
///
/// On protocol 1.11 (`proto_1_11 == true`), `EVENT state` `WireModes` is authoritative for every
/// mode field including `kitty_keyboard` (`None` means `0`) and exact mouse tracking/format, while
/// preserving only `base.synchronized_output` (which travels on `CELLS.flags.SYNC_ACTIVE` or VT).
/// On protocol 1.10 (`proto_1_11 == false`), delegates to [`merge_wire_modes`], keeping locally
/// parsed `kitty_keyboard` and fine mouse specifics when absent on the wire.
pub fn merge_wire_modes_for_proto(base: Modes, wire: WireModes, proto_1_11: bool) -> Modes {
    if proto_1_11 {
        let mut m = wire_modes_to_cell_modes(wire);
        m.synchronized_output = base.synchronized_output;
        m
    } else {
        merge_wire_modes(base, wire)
    }
}

/// Merges authoritative `g3d-termd` `EVENT state` `WireModes` onto a `term_cells::Modes`
/// baseline.
///
/// A 1.11 daemon names the exact pointer-tracking level, coordinate format and Kitty keyboard
/// flags (`mouse_tracking`, `mouse_format`, `kitty_keyboard`), and those win. Against a 1.10
/// daemon (fields absent) the baseline's locally parsed `kitty_keyboard` and specific
/// `MouseTracking` / `MouseFormat` variants are kept while mouse reporting is active.
pub fn merge_wire_modes(base: Modes, wire: WireModes) -> Modes {
    let mut merged = merge_state_modes(base, wire_modes_to_cell_modes(wire));
    if wire.mouse {
        if let Some(tracking) = wire.mouse_tracking {
            merged.mouse = mouse_tracking_from_wire(tracking);
            merged.mouse_format = wire.mouse_format.map_or(
                if wire.mouse_sgr {
                    MouseFormat::Sgr
                } else {
                    MouseFormat::X10
                },
                mouse_format_from_wire,
            );
        } else if let Some(format) = wire.mouse_format {
            merged.mouse_format = mouse_format_from_wire(format);
        }
    }
    if let Some(kitty) = wire.kitty_keyboard {
        merged.kitty_keyboard = kitty;
    }
    merged
}

fn mouse_tracking_from_wire(t: termd_client::MouseTracking) -> MouseTracking {
    match t {
        termd_client::MouseTracking::X10 => MouseTracking::X10,
        termd_client::MouseTracking::Button => MouseTracking::Button,
        termd_client::MouseTracking::Any => MouseTracking::Any,
        termd_client::MouseTracking::Normal | termd_client::MouseTracking::Unknown => {
            MouseTracking::Normal
        }
    }
}

fn mouse_format_from_wire(f: termd_client::MouseFormat) -> MouseFormat {
    match f {
        termd_client::MouseFormat::Utf8 => MouseFormat::Utf8,
        termd_client::MouseFormat::Sgr => MouseFormat::Sgr,
        termd_client::MouseFormat::Urxvt => MouseFormat::Urxvt,
        termd_client::MouseFormat::SgrPixels => MouseFormat::SgrPixels,
        termd_client::MouseFormat::Unknown => MouseFormat::X10,
    }
}

/// The modes `EVENT state` alone describes (1.11 exact fields when present, 1.10 coarse flags
/// otherwise). `synchronized_output` is never on the wire state; it comes from `SYNC_ACTIVE`.
fn wire_modes_to_cell_modes(m: WireModes) -> Modes {
    let mouse = if !m.mouse {
        MouseTracking::Off
    } else {
        m.mouse_tracking
            .map_or(MouseTracking::Normal, mouse_tracking_from_wire)
    };
    let mouse_format = match m.mouse_format {
        Some(f) if m.mouse => mouse_format_from_wire(f),
        _ if m.mouse_sgr => MouseFormat::Sgr,
        _ => MouseFormat::X10,
    };
    Modes {
        alt_screen: m.alt,
        mouse,
        mouse_format,
        bracketed_paste: m.bracketed_paste,
        app_cursor: m.app_cursor,
        focus_events: m.focus,
        kitty_keyboard: m.kitty_keyboard.unwrap_or(0),
        synchronized_output: false,
    }
}

fn merge_state_modes(base: Modes, wire: Modes) -> Modes {
    Modes {
        alt_screen: wire.alt_screen,
        mouse: if wire.mouse != MouseTracking::Off {
            if base.mouse != MouseTracking::Off {
                base.mouse
            } else {
                wire.mouse
            }
        } else {
            MouseTracking::Off
        },
        mouse_format: if wire.mouse_format == MouseFormat::Sgr {
            MouseFormat::Sgr
        } else if wire.mouse != MouseTracking::Off {
            base.mouse_format
        } else {
            MouseFormat::X10
        },
        bracketed_paste: wire.bracketed_paste,
        app_cursor: wire.app_cursor,
        focus_events: wire.focus_events,
        kitty_keyboard: base.kitty_keyboard,
        synchronized_output: base.synchronized_output,
    }
}

fn cell_modes_to_wire_modes(m: Modes, mouse_sgr: bool) -> WireModes {
    let mouse_on = m.mouse != MouseTracking::Off;
    WireModes {
        alt: m.alt_screen,
        mouse: mouse_on,
        mouse_sgr: mouse_sgr || m.mouse_format == MouseFormat::Sgr,
        bracketed_paste: m.bracketed_paste,
        app_cursor: m.app_cursor,
        focus: m.focus_events,
        mouse_tracking: match m.mouse {
            MouseTracking::Off => None,
            MouseTracking::X10 => Some(termd_client::MouseTracking::X10),
            MouseTracking::Normal => Some(termd_client::MouseTracking::Normal),
            MouseTracking::Button => Some(termd_client::MouseTracking::Button),
            MouseTracking::Any => Some(termd_client::MouseTracking::Any),
        },
        mouse_format: match m.mouse_format {
            _ if !mouse_on => None,
            MouseFormat::X10 => None,
            MouseFormat::Utf8 => Some(termd_client::MouseFormat::Utf8),
            MouseFormat::Sgr => Some(termd_client::MouseFormat::Sgr),
            MouseFormat::Urxvt => Some(termd_client::MouseFormat::Urxvt),
            MouseFormat::SgrPixels => Some(termd_client::MouseFormat::SgrPixels),
        },
        kitty_keyboard: (m.kitty_keyboard != 0).then_some(m.kitty_keyboard),
    }
}

/// A cells session's `Screen::modes`: everything from `EVENT state`, DECSET 2026 from the last
/// `CELLS` frame's `SYNC_ACTIVE`.
fn cells_screen_modes(state_modes: Option<WireModes>, sync_active: bool) -> Modes {
    Modes {
        synchronized_output: sync_active,
        ..state_modes
            .map(wire_modes_to_cell_modes)
            .unwrap_or_default()
    }
}

/// Non-whitespace text on the session's current grid: the local `Vt` for `raw` sessions (it runs
/// ahead of `working_screen` until the next publish), `working_screen` for `cells` sessions.
fn current_text_weight(cells_active: bool, working_screen: &Screen, vt: &Vt) -> usize {
    if cells_active {
        screen_text::text_weight(working_screen)
    } else {
        vt_text_weight(vt)
    }
}

fn release_clear_hold_on_safety_timeout(
    sync_active: bool,
    uses_sync_frames: &mut bool,
    clear_awaits_frame: &mut bool,
) {
    if *clear_awaits_frame {
        *clear_awaits_frame = false;
        if !sync_active {
            *uses_sync_frames = false;
        }
    }
}

/// Updates DECSET 2026 Option A clear-hold state for one applied `CELLS` frame.
///
/// - Any frame with `SYNC_ACTIVE = 1` latches `uses_sync_frames` and releases a pending clear hold.
/// - Any closing edge (`prev_sync && !next_sync`) releases a pending clear hold.
/// - On a non-lifecycle frame outside `SYNC_ACTIVE`:
///   - if a clear hold is active and the screen now has visible text (e.g. a single-burst
///     `?2026h<redraw>?2026l` whose `SYNC_ACTIVE` already returned to 0), release immediately;
///   - otherwise, if a sync-capable TUI just cleared a non-empty screen to empty, hold presentation
///     until the redraw arrives (or the safety timeout fires).
fn step_cells_clear_hold(
    prev_sync: bool,
    next_sync: bool,
    lifecycle: bool,
    prev_has_text: bool,
    next_has_text: bool,
    uses_sync_frames: &mut bool,
    clear_awaits_frame: &mut bool,
) {
    if next_sync {
        *uses_sync_frames = true;
        *clear_awaits_frame = false;
    } else if prev_sync {
        *clear_awaits_frame = false;
    } else if !lifecycle {
        if *clear_awaits_frame {
            if next_has_text {
                *clear_awaits_frame = false;
            }
        } else if *uses_sync_frames && prev_has_text && !next_has_text {
            *clear_awaits_frame = true;
        }
    }
}

/// Scans raw VT output bytes for DEC mode 2026 (`?2026h`/`?2026l`) and screen clears (`\x1b[2J`),
/// updating `uses_sync` and `awaiting`, and returns `true` when `bytes` cleanly closes a DEC 2026
/// synchronized update right at the end of the chunk (with no subsequent open frame or clear hold).
fn clear_opens_frame(
    bytes: &[u8],
    mut in_frame: bool,
    uses_sync: &mut bool,
    awaiting: &mut bool,
) -> bool {
    const BEGIN: &[u8] = b"\x1b[?2026h";
    const END: &[u8] = b"\x1b[?2026l";
    const CLEAR: &[u8] = b"\x1b[2J";
    if in_frame {
        *uses_sync = true;
    }
    let mut last_closed_end: Option<usize> = None;
    let mut i = 0;
    while i < bytes.len() {
        let Some(rel) = bytes[i..].iter().position(|&b| b == 0x1b) else {
            break;
        };
        let pos = i + rel;
        let tail = &bytes[pos..];
        if tail.starts_with(BEGIN) {
            *uses_sync = true;
            in_frame = true;
            last_closed_end = None;
            i = pos + BEGIN.len();
        } else if tail.starts_with(END) {
            if in_frame {
                last_closed_end = Some(pos + END.len());
            }
            in_frame = false;
            *awaiting = false;
            i = pos + END.len();
        } else if tail.starts_with(CLEAR) {
            if *uses_sync && !in_frame {
                *awaiting = true;
                last_closed_end = None;
            }
            i = pos + CLEAR.len();
        } else {
            i = pos + 1;
        }
    }
    last_closed_end == Some(bytes.len()) && !in_frame && !*awaiting
}

fn vt_text_weight(vt: &Vt) -> usize {
    let (cols, rows) = (vt.cols(), vt.rows());
    if cols == 0 || rows == 0 {
        return 0;
    }
    vt.text(0, 0, cols - 1, rows - 1)
        .chars()
        .filter(|c| !c.is_whitespace())
        .count()
}

#[inline]
fn feed_vt_slice(
    vt: &mut Vt,
    slice: &[u8],
    vt_errors_since_publish: &mut u64,
    shared: &SessionShared,
) {
    vt.feed(slice);
    let errs = vt.take_parse_errors();
    if errs > 0 {
        *vt_errors_since_publish = vt_errors_since_publish.saturating_add(errs);
        shared.vt_errors.fetch_add(errs, Ordering::Relaxed);
    }
}

/// Whether `dst` would show something else than `src`: what a frame draws, so not the modes
/// and not the title (hosts read both from the session, which takes them from the published
/// metadata). The reader's test of whether its screen changed, and the worker's test of
/// whether a screen takes room.
fn screen_needs_sync(src: &Screen, dst: &Screen) -> bool {
    dst.cols != src.cols
        || dst.rows != src.rows
        || dst.hyperlinks != src.hyperlinks
        || dst.link_spans != src.link_spans
        || dst.cursor_color != src.cursor_color
        || dst.row_gen != src.row_gen
        || dst.wrapped != src.wrapped
        || dst.cursor != src.cursor
        || dst.default_fg != src.default_fg
        || dst.default_bg != src.default_bg
        || dst.clusters.len() != src.clusters.len()
}

/// Sync `published` into the recycled `back` buffer and swap it into `front` while keeping
/// `front.generation` strictly monotonic on every `screen_changed` (never regressing or colliding
/// with `prev_front_gen`). Returns whether what the screen shows changed.
///
/// The reader's modes and title are `modes` and `title`, the published metadata's, whatever
/// the published screen carries: a publication without a screen leaves the published screen as
/// it is and puts both in the metadata only. A change of either alone is not a change of the
/// screen (no frame draws them from here), so it moves no generation.
fn ping_pong_sync_screen(
    published: &Screen,
    modes: Modes,
    title: &str,
    front: &mut Arc<Screen>,
    back: &mut Arc<Screen>,
) -> bool {
    let screen_changed = screen_needs_sync(published, front);
    if !screen_changed && front.modes == modes && front.title == title {
        return false;
    }
    let prev_front_gen = front.generation;
    let dst = Arc::make_mut(back);
    let _ = sync_screen_into(published, title, dst);
    dst.modes = modes;
    if screen_changed {
        dst.generation = dst.generation.max(prev_front_gen.saturating_add(1));
    } else {
        dst.generation = prev_front_gen;
    }
    std::mem::swap(front, back);
    screen_changed
}

fn sync_screen_into(src: &Screen, effective_title: &str, dst: &mut Screen) -> bool {
    let dims_changed = dst.cols != src.cols || dst.rows != src.rows;
    let title_changed = dst.title != effective_title;
    let links_changed = dst.hyperlinks != src.hyperlinks || dst.link_spans != src.link_spans;
    let cursor_color_changed = dst.cursor_color != src.cursor_color;
    let grid_changed = dims_changed
        || dst.row_gen != src.row_gen
        || dst.wrapped != src.wrapped
        || dst.cursor != src.cursor
        || dst.modes != src.modes
        || dst.default_fg != src.default_fg
        || dst.default_bg != src.default_bg
        || cursor_color_changed
        || links_changed
        || dst.clusters.len() != src.clusters.len();
    if !grid_changed && !title_changed {
        return false;
    }

    if dims_changed {
        dst.cols = src.cols;
        dst.rows = src.rows;
        dst.cells.clear();
        dst.cells.extend_from_slice(&src.cells);
        dst.row_gen.clear();
        dst.row_gen.extend_from_slice(&src.row_gen);
        dst.wrapped.clear();
        dst.wrapped.extend_from_slice(&src.wrapped);
    } else {
        for r in 0..src.rows {
            let idx = usize::from(r);
            if dst.row_gen[idx] != src.row_gen[idx] || dst.wrapped[idx] != src.wrapped[idx] {
                dst.row_mut(r).copy_from_slice(src.row(r));
                dst.row_gen[idx] = src.row_gen[idx];
                dst.wrapped[idx] = src.wrapped[idx];
            }
        }
    }

    if dst.clusters.len() > src.clusters.len() || !src.clusters.starts_with(&dst.clusters) {
        dst.clusters.clone_from(&src.clusters);
    } else if dst.clusters.len() < src.clusters.len() {
        dst.clusters
            .extend(src.clusters[dst.clusters.len()..].iter().cloned());
    }
    if links_changed {
        dst.hyperlinks.clone_from(&src.hyperlinks);
        dst.link_spans.clone_from(&src.link_spans);
    }

    dst.generation = if src.generation > dst.generation && src.title == effective_title {
        src.generation
    } else {
        dst.generation.saturating_add(1).max(src.generation)
    };
    dst.cursor = src.cursor;
    dst.modes = src.modes;
    dst.default_fg = src.default_fg;
    dst.default_bg = src.default_bg;
    dst.cursor_color = src.cursor_color;
    if title_changed {
        dst.title.clear();
        dst.title.push_str(effective_title);
    }
    true
}

struct ActivePaste {
    gen: u64,
    held: VecDeque<AsyncCmd>,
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

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper spawning per-terminal paste worker and tracking held per-handle input"
)]
fn start_paste(
    termd: &TermdHandle,
    queue: &Arc<AsyncCmdQueue>,
    active_pastes: &mut HashMap<u32, ActivePaste>,
    next_paste_gen: &mut u64,
    handle: u32,
    id: String,
    text: String,
    held: VecDeque<AsyncCmd>,
) {
    let gen = *next_paste_gen;
    *next_paste_gen = next_paste_gen.wrapping_add(1);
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
            active_pastes.insert(handle, ActivePaste { gen, held });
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

/// Runs a session thread's `body` so that however it ends, the terminal's inbox is closed (the
/// hub's router then drops what arrives for it instead of queuing it for a reader that is gone),
/// and a panic is said where a person will see it: the terminal goes `Lost` with the panic's
/// message, which its window shows. A `Lost` session does not come back by itself; the host
/// attaches the window again by its ordinary rule for a terminal that is still listed (Stage:
/// when the group's list next changes, so a thread that fails on every attach is not retried
/// in a loop), and that starts a new thread.
pub(crate) fn run_session_thread(
    id: &str,
    inbox: &SessionInbox,
    shared: &SessionShared,
    wake: &(dyn Fn() + Send + Sync),
    body: impl FnOnce(),
) {
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
    inbox.close();
    let Err(panic) = ran else {
        return;
    };
    let why = panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "no message".to_owned());
    log::error!("terminal {id}: its session thread failed ({why}); the terminal shows as lost");
    {
        let mut slot = shared.published.locked();
        // What the thread was writing when it failed is not read again.
        slot.screen = Screen::default();
        slot.meta.conn_state = PanelConnState::Lost {
            detail: format!("this terminal's view stopped ({why})"),
        };
        slot.meta.meta_gen += 1;
    }
    shared.pending_live.store(false, Ordering::Release);
    shared
        .awaiting_unsuspend_state
        .store(false, Ordering::Release);
    shared.has_news.store(true, Ordering::Release);
    wake();
}

/// Runs outbound async RPCs without ever mutating `PublishedMeta` (single-writer invariant:
/// replies only push onto `pending_notices`/`pending_take_refusals` or post `WorkerControl`
/// reset signals to `SessionWorker`).
pub(crate) fn run_async_cmd_worker(termd: TermdHandle, queue: Arc<AsyncCmdQueue>) {
    let mut active_pastes: HashMap<u32, ActivePaste> = HashMap::new();
    let mut next_paste_gen: u64 = 1;

    while let Some(cmd) = queue.pop() {
        match cmd {
            AsyncCmd::Key { handle, .. }
            | AsyncCmd::Mouse { handle, .. }
            | AsyncCmd::Input { handle, .. } => {
                if let Some(ap) = active_pastes.get_mut(&handle) {
                    ap.held.push_back(cmd);
                } else {
                    send_immediate_input(&termd, cmd);
                }
            }
            AsyncCmd::Paste { handle, id, text } => {
                if let Some(ap) = active_pastes.get_mut(&handle) {
                    ap.held.push_back(AsyncCmd::Paste { handle, id, text });
                } else {
                    start_paste(
                        &termd,
                        &queue,
                        &mut active_pastes,
                        &mut next_paste_gen,
                        handle,
                        id,
                        text,
                        VecDeque::new(),
                    );
                }
            }
            AsyncCmd::PasteDone { handle, gen } => {
                if active_pastes.get(&handle).is_some_and(|ap| ap.gen == gen) {
                    let mut ap = active_pastes.remove(&handle).expect("checked above");
                    while let Some(next) = ap.held.pop_front() {
                        match next {
                            AsyncCmd::Paste { handle, id, text } => {
                                start_paste(
                                    &termd,
                                    &queue,
                                    &mut active_pastes,
                                    &mut next_paste_gen,
                                    handle,
                                    id,
                                    text,
                                    ap.held,
                                );
                                break;
                            }
                            other => send_immediate_input(&termd, other),
                        }
                    }
                }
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
            } => {
                if take_first {
                    let welcome = termd.welcome();
                    if (take_opts.if_vacant && !welcome.has_feature("take_if_vacant"))
                        || (take_opts.transient && !welcome.has_feature("transient_take"))
                    {
                        log::debug!(
                            "terminal {id}: daemon lacks required take feature; skipping resize"
                        );
                        continue;
                    }
                    match termd.take_with(handle, &take_opts) {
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
                            continue;
                        }
                        Ok(_) => {
                            if take_opts.size == Some((cols, rows)) {
                                // Atomic take+resize already applied the requested dimensions.
                                shared.resizes_sent.fetch_add(1, Ordering::Relaxed);
                                continue;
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
                            continue;
                        }
                    }
                }
                shared.resizes_sent.fetch_add(1, Ordering::Relaxed);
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
                shared.repaints_sent.fetch_add(1, Ordering::Relaxed);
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
            } => {
                if let Err(e) = termd.take_with(handle, &opts) {
                    log::debug!("terminal {id}: take was refused: {e}");
                    // A refused hold leaves no lease of the caller's to keep.
                    if opts.transient && !opts.recall {
                        shared.caller_lease.store(false, Ordering::Release);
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
            AsyncCmd::Kill { id } => {
                if let Err(e) = termd.kill(&id) {
                    log::warn!("terminal {id}: kill was refused: {e}");
                }
            }
            AsyncCmd::Unsubscribe { handle } => {
                active_pastes.remove(&handle);
                let _ = termd.unsubscribe(handle);
            }
            AsyncCmd::Barrier { done } => {
                let _ = done.try_send(());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_thread_that_panics_closes_its_inbox_and_says_the_terminal_is_lost() {
        let shared = dummy_shared();
        let inbox = SessionInbox::new(4096);
        let woken = std::sync::atomic::AtomicUsize::new(0);
        let wake = || {
            woken.fetch_add(1, Ordering::SeqCst);
        };
        let seen_meta_gen = shared.published.lock().unwrap().meta.meta_gen;
        // The worst place to fail: holding the slot the event loop reads.
        run_session_thread("t", &inbox, &shared, &wake, || {
            let _slot = shared.published.lock().unwrap();
            panic!("made to fail");
        });

        assert!(
            !inbox.push(termd_client::Event::Bell { handle: 1 }),
            "the router still queues for a thread that is gone"
        );
        assert!(shared.published.is_poisoned());
        let slot = shared.published.locked();
        assert!(
            matches!(&slot.meta.conn_state, PanelConnState::Lost { detail } if detail.contains("made to fail")),
            "got {:?}",
            slot.meta.conn_state
        );
        assert!(slot.meta.meta_gen > seen_meta_gen);
        assert_eq!((slot.screen.cols, slot.screen.rows), (0, 0));
        assert!(shared.has_news.load(Ordering::Acquire));
        assert_eq!(woken.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_session_thread_that_returns_closes_its_inbox_and_says_nothing() {
        let shared = dummy_shared();
        let inbox = SessionInbox::new(4096);
        let seen_meta_gen = shared.published.lock().unwrap().meta.meta_gen;
        run_session_thread("t", &inbox, &shared, &|| panic!("woken"), || {});
        assert!(!inbox.push(termd_client::Event::Bell { handle: 1 }));
        assert_eq!(shared.published.locked().meta.meta_gen, seen_meta_gen);
        assert!(!shared.has_news.load(Ordering::Acquire));
    }

    #[test]
    fn state_cursor_accepts_non_dense_monotonic_ver_and_new_instance_and_rejects_stale() {
        let cur = StateCursor {
            instance: "inst-a".into(),
            generation: 2,
            ver: 5,
        };
        assert!(!cur.accepts("inst-a", 2, 4));
        assert!(!cur.accepts("inst-a", 2, 5));
        assert!(!cur.accepts("inst-a", 1, 999));
        // Non-dense gap accepted cleanly.
        assert!(cur.accepts("inst-a", 2, 9));
        // Higher generation resets ver ordering cleanly.
        assert!(cur.accepts("inst-a", 3, 1));
        // New instance resets both generation and ver.
        assert!(cur.accepts("inst-b", 1, 1));
    }

    #[test]
    fn a_clear_outside_a_sync_frame_holds_until_the_next_frame_ends() {
        let (mut uses, mut awaiting) = (false, false);
        clear_opens_frame(b"\x1b[?2026hhi\x1b[?2026l", false, &mut uses, &mut awaiting);
        assert!(uses && !awaiting);
        clear_opens_frame(b"\x1b[2J\x1b[3J", false, &mut uses, &mut awaiting);
        assert!(awaiting);
        clear_opens_frame(b"\x1b[?2026h\x1b[Jrow one", false, &mut uses, &mut awaiting);
        assert!(awaiting);
        clear_opens_frame(b"row two\x1b[?2026l", true, &mut uses, &mut awaiting);
        assert!(!awaiting);
        clear_opens_frame(b"\x1b[2Jrepaint", true, &mut uses, &mut awaiting);
        assert!(!awaiting);
        clear_opens_frame(
            b"\x1b[2J\x1b[?2026hall\x1b[?2026l",
            false,
            &mut uses,
            &mut awaiting,
        );
        assert!(!awaiting);
        let (mut plain_uses, mut plain_awaiting) = (false, false);
        clear_opens_frame(b"\x1b[2J", false, &mut plain_uses, &mut plain_awaiting);
        assert!(!plain_uses && !plain_awaiting);
    }

    #[test]
    fn safety_timeout_drops_uses_sync_only_when_no_frame_is_open() {
        let (mut uses, mut awaiting) = (true, true);
        release_clear_hold_on_safety_timeout(false, &mut uses, &mut awaiting);
        assert!(!awaiting);
        assert!(!uses);

        let (mut uses, mut awaiting) = (true, true);
        release_clear_hold_on_safety_timeout(true, &mut uses, &mut awaiting);
        assert!(!awaiting);
        assert!(uses);
    }

    pub(super) fn dummy_shared() -> Arc<SessionShared> {
        Arc::new(SessionShared {
            published: Mutex::new(PublishedSlot {
                screen: Screen::new(80, 24),
                meta: PublishedMeta {
                    state_cursor: None,
                    state_event: None,
                    created_at: None,
                    osc_title: String::new(),
                    pwd: None,
                    modes: Modes::default(),
                    mouse_sgr: false,
                    cursor_color: 0,
                    scrollback: ScrollbackState::default(),
                    bell_total: 0,
                    role: Role::Own,
                    owner: None,
                    last_writer: None,
                    transient_own: false,
                    cached_lease: None,
                    was_durable_owner: false,
                    suspended: false,
                    conn_state: PanelConnState::default(),
                    exit: None,
                    closed: false,
                    last_error: None,
                    meta_gen: 0,
                },
                pending_delta: PendingFillDelta::default(),
                pending_notices: Vec::new(),
                pending_take_refusals: Vec::new(),
                pending_clipboard_writes: VecDeque::new(),
            }),
            has_news: AtomicBool::new(false),
            room: Room::new(),
            bytes_parsed: AtomicU64::new(0),
            published_bytes: AtomicU64::new(0),
            publishes: AtomicU64::new(0),
            resizes_sent: AtomicU64::new(0),
            repaints_sent: AtomicU64::new(0),
            vt_errors: AtomicU64::new(0),
            cells_frames: AtomicU64::new(0),
            cells_wire_bytes: AtomicU64::new(0),
            inbox_overflows: AtomicU64::new(0),
            room_waits: AtomicU64::new(0),
            grants: AtomicU64::new(0),
            resize_asked: AtomicBool::new(false),
            pending_live: AtomicBool::new(false),
            panel_visible: AtomicBool::new(true),
            awaiting_unsuspend_state: AtomicBool::new(false),
            caller_lease: AtomicBool::new(false),
        })
    }

    fn wire(mouse: bool, sgr: bool) -> WireModes {
        WireModes {
            alt: true,
            mouse,
            mouse_sgr: sgr,
            bracketed_paste: true,
            app_cursor: false,
            focus: true,
            mouse_tracking: None,
            mouse_format: None,
            kitty_keyboard: None,
        }
    }

    #[test]
    fn protocol_1_11_modes_name_the_exact_mouse_level_format_and_kitty_flags() {
        let base = Modes {
            mouse: MouseTracking::Normal,
            mouse_format: MouseFormat::Urxvt,
            kitty_keyboard: 3,
            ..Modes::default()
        };
        let exact = WireModes {
            mouse_tracking: Some(termd_client::MouseTracking::Any),
            mouse_format: Some(termd_client::MouseFormat::SgrPixels),
            kitty_keyboard: Some(9),
            ..wire(true, false)
        };
        let m = merge_wire_modes(base, exact);
        assert_eq!(m.mouse, MouseTracking::Any);
        assert_eq!(m.mouse_format, MouseFormat::SgrPixels);
        assert_eq!(m.kitty_keyboard, 9);
        assert!(m.alt_screen && m.bracketed_paste && m.focus_events && !m.app_cursor);
        // 1.11 with tracking but no format: the classic encoding (or SGR by the coarse flag).
        let x10 = WireModes {
            mouse_tracking: Some(termd_client::MouseTracking::Button),
            ..wire(true, false)
        };
        assert_eq!(merge_wire_modes(base, x10).mouse_format, MouseFormat::X10);
        assert_eq!(merge_wire_modes(base, x10).mouse, MouseTracking::Button);
        let sgr = WireModes {
            mouse_tracking: Some(termd_client::MouseTracking::Button),
            ..wire(true, true)
        };
        assert_eq!(merge_wire_modes(base, sgr).mouse_format, MouseFormat::Sgr);
        assert_eq!(wire_modes_to_cell_modes(exact).mouse, MouseTracking::Any);
        assert_eq!(wire_modes_to_cell_modes(exact).kitty_keyboard, 9);
        assert_eq!(
            wire_modes_to_cell_modes(exact).mouse_format,
            MouseFormat::SgrPixels
        );
    }

    #[test]
    fn protocol_1_10_modes_keep_the_locally_parsed_specifics() {
        let base = Modes {
            mouse: MouseTracking::Button,
            mouse_format: MouseFormat::Urxvt,
            kitty_keyboard: 3,
            synchronized_output: true,
            ..Modes::default()
        };
        let m = merge_wire_modes(base, wire(true, false));
        assert_eq!(m.mouse, MouseTracking::Button);
        assert_eq!(m.mouse_format, MouseFormat::Urxvt);
        assert_eq!(m.kitty_keyboard, 3);
        assert!(m.synchronized_output);
        let off = merge_wire_modes(base, wire(false, false));
        assert_eq!(off.mouse, MouseTracking::Off);
        assert_eq!(off.mouse_format, MouseFormat::X10);
        assert_eq!(
            wire_modes_to_cell_modes(wire(true, false)).mouse,
            MouseTracking::Normal
        );
        assert_eq!(
            wire_modes_to_cell_modes(wire(true, false)).kitty_keyboard,
            0
        );
        // 1.11 authoritative merge clears kitty_keyboard when None, while 1.10 keeps local 3.
        let cleared_1_11 = merge_wire_modes_for_proto(base, wire(false, false), true);
        assert_eq!(cleared_1_11.kitty_keyboard, 0);
        assert!(cleared_1_11.synchronized_output);
        let kept_1_10 = merge_wire_modes_for_proto(base, wire(false, false), false);
        assert_eq!(kept_1_10.kitty_keyboard, 3);
    }

    #[test]
    fn cells_clear_hold_releases_immediately_on_single_burst_redraw() {
        let mut uses_sync = false;
        let mut clear_hold = false;
        // 1. TUI previously used SYNC_ACTIVE, latching `uses_sync`.
        step_cells_clear_hold(
            false,
            true,
            false,
            true,
            true,
            &mut uses_sync,
            &mut clear_hold,
        );
        assert!(uses_sync && !clear_hold);
        step_cells_clear_hold(
            true,
            false,
            false,
            true,
            true,
            &mut uses_sync,
            &mut clear_hold,
        );
        assert!(uses_sync && !clear_hold);
        // 2. Burst 1: `\x1b[2J` empties the screen outside SYNC_ACTIVE -> hold opens.
        step_cells_clear_hold(
            false,
            false,
            false,
            true,
            false,
            &mut uses_sync,
            &mut clear_hold,
        );
        assert!(clear_hold);
        // 3. Burst 2: single-burst `\x1b[?2026h<redraw>\x1b[?2026l` arrives with SYNC_ACTIVE = 0
        //    and visible text -> hold MUST release immediately (not stall for 1s safety timeout).
        step_cells_clear_hold(
            false,
            false,
            false,
            false,
            true,
            &mut uses_sync,
            &mut clear_hold,
        );
        assert!(!clear_hold);
        assert!(uses_sync, "sync capability must remain latched");
    }

    #[test]
    fn cell_modes_round_trip_through_1_11_wire_modes_and_cells_screen_modes() {
        for mouse in [
            MouseTracking::Off,
            MouseTracking::X10,
            MouseTracking::Normal,
            MouseTracking::Button,
            MouseTracking::Any,
        ] {
            for mouse_format in [
                MouseFormat::X10,
                MouseFormat::Utf8,
                MouseFormat::Sgr,
                MouseFormat::Urxvt,
                MouseFormat::SgrPixels,
            ] {
                let m = Modes {
                    alt_screen: true,
                    mouse,
                    mouse_format: if mouse == MouseTracking::Off {
                        MouseFormat::X10
                    } else {
                        mouse_format
                    },
                    bracketed_paste: true,
                    app_cursor: true,
                    focus_events: false,
                    kitty_keyboard: 5,
                    synchronized_output: false,
                };
                let w = cell_modes_to_wire_modes(m, false);
                assert_eq!(wire_modes_to_cell_modes(w), m, "{m:?} via {w:?}");
                let synced = cells_screen_modes(Some(w), true);
                assert_eq!(
                    synced,
                    Modes {
                        synchronized_output: true,
                        ..m
                    }
                );
            }
        }
        // 1.10-shaped JSON (no 1.11 fields) still decodes, and default 1.11 modes stay 1.10 JSON.
        let json = serde_json::to_value(cell_modes_to_wire_modes(Modes::default(), false)).unwrap();
        assert!(json.get("mouse_tracking").is_none() && json.get("kitty_keyboard").is_none());
        assert_eq!(cells_screen_modes(None, false), Modes::default());
    }

    #[test]
    fn a_daemon_repaints_after_a_grow_from_protocol_1_6_on() {
        for (proto, repaints) in [
            ([1, 0], false),
            ([1, 5], false),
            ([1, 6], true),
            ([1, 10], true),
            ([2, 0], true),
        ] {
            assert_eq!(daemon_repaints_after_grow(proto), repaints);
        }
    }

    #[test]
    fn async_cmd_queue_coalesces_resize_in_place_and_dedups_repaint_per_handle() {
        let q = AsyncCmdQueue::new();
        let s1 = dummy_shared();
        let s2 = dummy_shared();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        for step in 1..=14u16 {
            q.push(AsyncCmd::Resize {
                handle: 1,
                id: "t1".into(),
                cols: 80 + step,
                rows: 24 + step,
                take_first: step == 1,
                take_opts: if step == 1 {
                    TakeOptions {
                        size: Some((80 + step, 24 + step)),
                        if_vacant: true,
                        transient: true,
                        ..TakeOptions::default()
                    }
                } else {
                    TakeOptions::default()
                },
                shared: Arc::clone(&s1),
                wake: Arc::clone(&wake),
            });
            q.push(AsyncCmd::Repaint {
                handle: 1,
                id: "t1".into(),
                shared: Arc::clone(&s1),
                inbox: None,
            });
        }
        q.push(AsyncCmd::Resize {
            handle: 2,
            id: "t2".into(),
            cols: 100,
            rows: 30,
            take_first: false,
            take_opts: TakeOptions::default(),
            shared: Arc::clone(&s2),
            wake: Arc::clone(&wake),
        });
        q.close();

        let mut popped = Vec::new();
        while let Some(cmd) = q.pop() {
            popped.push(cmd);
        }
        assert_eq!(popped.len(), 3);
        match &popped[0] {
            AsyncCmd::Resize {
                handle: 1,
                cols: 94,
                rows: 38,
                take_first: true,
                take_opts,
                ..
            } => {
                assert!(take_opts.if_vacant);
                assert!(take_opts.transient);
                assert_eq!(
                    take_opts.size,
                    Some((94, 38)),
                    "coalesced resize must keep atomic take_opts.size in sync"
                );
            }
            other => panic!(
                "unexpected popped[0]: {}",
                matches!(other, AsyncCmd::Resize { .. })
            ),
        }
        assert!(matches!(popped[1], AsyncCmd::Repaint { handle: 1, .. }));
        assert!(matches!(
            popped[2],
            AsyncCmd::Resize {
                handle: 2,
                cols: 100,
                rows: 30,
                ..
            }
        ));
    }

    /// Grants are taken all together, each handle once, and none once the queue is closed.
    #[test]
    fn grants_are_taken_together_each_handle_once() {
        let q = GrantQueue::new();
        q.push(4);
        q.push(9);
        q.push(4);
        assert_eq!(q.take(), Some(vec![4, 9]));
        // Granted again after the first went out: that is a new grant.
        q.push(4);
        assert_eq!(q.take(), Some(vec![4]));

        q.push(7);
        q.close();
        q.push(8);
        assert_eq!(q.take(), None, "a closed queue hands out no grant");
    }

    /// A request the daemon does not answer holds the hub's command thread, and no grant:
    /// the grant thread writes while the other waits.
    #[test]
    fn a_grant_does_not_wait_behind_an_unanswered_request() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use termd_client::frame::{self, ty, FrameDecoder};

        // A short path under /tmp (a socket path has about 100 bytes, and a temporary
        // directory can be longer than that), for this user only (the client refuses a
        // socket directory others can write to), removed when the test ends either way.
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let scratch = Scratch(std::path::PathBuf::from(format!(
            "/tmp/g3d-grant-{}",
            std::process::id()
        )));
        let dir = &scratch.0;
        let _ = std::fs::remove_dir_all(dir);
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
        }
        let sock = dir.join("termd.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let (seen_tx, seen_rx) = std::sync::mpsc::channel::<(u8, u32)>();
        let (answer_tx, answer_rx) = std::sync::mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let mut buf = [0u8; 4096];
            let mut next = |s: &mut std::os::unix::net::UnixStream| loop {
                if let Some(f) = dec.next_frame().unwrap() {
                    return Some(f);
                }
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => return None,
                    Ok(n) => dec.feed(&buf[..n]),
                }
            };
            let _hello = next(&mut s).unwrap();
            let welcome = serde_json::json!({
                "proto": [1, 14], "daemon": "g3d-termd/mock", "engine": "mock",
                "features": ["raw", "cells"], "max_frame": 16 << 20, "conn": 7
            });
            s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome))
                .unwrap();
            // The request is read and left unanswered until the test says so.
            let mut pending = None;
            while let Some(f) = next(&mut s) {
                let _ = seen_tx.send((f.ty, f.stream));
                if f.ty == ty::REQUEST {
                    pending =
                        Some(serde_json::from_slice::<serde_json::Value>(&f.payload).unwrap());
                }
                if f.ty == ty::CREDIT {
                    answer_rx.recv().unwrap();
                    let v = pending.take().unwrap();
                    let body = serde_json::json!({"req": v["req"], "ok": true});
                    s.write_all(&frame::encode_json(ty::REPLY, 0, &body))
                        .unwrap();
                }
            }
        });

        let termd = termd_client::Termd::connect(
            &termd_client::Target::socket(sock),
            "grant-ut",
            Box::new(|| {}),
        )
        .unwrap();
        let cmds = Arc::new(AsyncCmdQueue::new());
        let grants = Arc::new(GrantQueue::new());
        let cmd_thread = {
            let (termd, cmds) = (termd.handle(), Arc::clone(&cmds));
            thread::spawn(move || run_async_cmd_worker(termd, cmds))
        };
        let grant_thread = {
            let (termd, grants) = (termd.handle(), Arc::clone(&grants));
            thread::spawn(move || run_grant_worker(termd, grants))
        };

        // The command thread sends a request and waits for its answer.
        cmds.push(AsyncCmd::Kill { id: "slow".into() });
        let wait = std::time::Duration::from_secs(10);
        assert_eq!(seen_rx.recv_timeout(wait).unwrap().0, ty::REQUEST);
        // A grant is written all the same.
        grants.push(3);
        assert_eq!(seen_rx.recv_timeout(wait).unwrap(), (ty::CREDIT, 3));

        answer_tx.send(()).unwrap();
        cmds.close();
        grants.close();
        cmd_thread.join().unwrap();
        grant_thread.join().unwrap();
        drop(termd);
        server.join().unwrap();
    }

    /// Room is one word with the number of the screen that took it: the consumer returns it
    /// only for the screen it took, the worker parks only while it is taken.
    #[test]
    fn room_comes_back_only_for_the_screen_that_took_it() {
        let r = Room::new();
        assert_eq!((r.state(), r.seq()), (room::FREE, 0));
        assert!(!r.park(), "with room there is nothing to wait for");
        assert!(
            !r.give_back(0),
            "free already: nothing to return, nobody to wake"
        );

        r.take();
        assert_eq!((r.state(), r.seq()), (room::SPENT, 1));
        assert!(!r.give_back(0), "an older screen's frame returns nothing");
        assert_eq!(r.state(), room::SPENT);
        assert!(!r.give_back(1), "returned; the worker was not parked");
        assert_eq!((r.state(), r.seq()), (room::FREE, 1));

        r.take();
        assert!(r.park());
        assert!(r.park(), "parked already");
        assert_eq!((r.state(), r.seq()), (room::WAITING, 2));
        // A second screen at a boundary, handed over while the first was still out.
        r.take();
        assert_eq!((r.state(), r.seq()), (room::SPENT, 3));
        assert!(r.park());
        assert!(
            !r.give_back(2),
            "the frame that showed screen 2 does not return 3's room"
        );
        assert_eq!(r.state(), room::WAITING);
        assert!(r.give_back(3), "the worker was parked: wake it");
        assert_eq!((r.state(), r.seq()), (room::FREE, 3));
        assert!(!r.give_back(3), "twice is once");
    }

    /// A grow repaint (which nobody waits on) and a gap's repaint (whose asker must hear of a
    /// failure) queued together are one request, and the failure is still reported.
    #[test]
    fn a_repaint_merged_into_a_queued_one_keeps_whoever_wants_to_hear_of_a_failure() {
        let shared = dummy_shared();
        let inbox = Arc::new(SessionInbox::new(4096));
        let repaint = |inbox: Option<&Arc<SessionInbox>>| AsyncCmd::Repaint {
            handle: 1,
            id: "t1".into(),
            shared: Arc::clone(&shared),
            inbox: inbox.cloned(),
        };
        for order in [[false, true], [true, false], [true, true]] {
            let q = AsyncCmdQueue::new();
            for wants in order {
                q.push(repaint(wants.then_some(&inbox)));
            }
            q.close();
            let mut popped = Vec::new();
            while let Some(cmd) = q.pop() {
                popped.push(cmd);
            }
            assert!(
                matches!(
                    popped.as_slice(),
                    [AsyncCmd::Repaint { inbox: Some(_), .. }]
                ),
                "{order:?}: {} request(s), or the asker to tell was lost",
                popped.len()
            );
        }
        let q = AsyncCmdQueue::new();
        q.push(repaint(None));
        q.push(repaint(None));
        q.close();
        assert!(matches!(
            q.pop(),
            Some(AsyncCmd::Repaint { inbox: None, .. })
        ));
        assert!(q.pop().is_none());
    }

    fn delta(
        resized: bool,
        scrolled_top: u32,
        within_margins: bool,
        rewritten_cols: Vec<(u16, u16)>,
    ) -> ScreenFillDelta {
        ScreenFillDelta {
            resized,
            scrolled_top,
            within_margins,
            rewritten_cols,
            vt_errors: 0,
            scrollback_repaint: false,
        }
    }

    #[test]
    fn fill_delta_accumulates_scrolls_shifts_prior_rewrites_and_unions_spans() {
        let mut acc = PendingFillDelta::default();
        assert_eq!(acc.take(), None);
        acc.merge(
            &delta(
                false,
                0,
                false,
                vec![(0, 0), (0, 0), (0, 0), (0, 0), (2, 6)],
            ),
            20,
            6,
        );
        acc.merge(
            &delta(
                false,
                2,
                false,
                vec![(0, 0), (0, 0), (8, 12), (0, 0), (0, 0), (0, 4)],
            ),
            20,
            6,
        );
        acc.merge(&delta(false, 1, false, Vec::new()), 20, 6);
        let merged = acc.take().expect("accumulated delta");
        assert!(!merged.resized);
        assert_eq!(merged.scrolled_top, 3);
        assert!(!merged.within_margins);
        assert_eq!(
            merged.rewritten_cols,
            vec![(0, 0), (2, 12), (0, 0), (0, 0), (0, 4)]
        );
    }

    #[test]
    fn fill_delta_preserves_margin_scroll_and_ors_resize_and_avoids_empty_alloc() {
        let mut pure = PendingFillDelta::default();
        pure.merge(&delta(false, 2, false, Vec::new()), 20, 6);
        pure.merge(&delta(false, 3, false, Vec::new()), 20, 6);
        let d = pure.take().expect("pure scroll");
        assert_eq!(d.scrolled_top, 5);
        assert_eq!(d.rewritten_cols.capacity(), 0);

        let mut resized = PendingFillDelta::default();
        let mut d1 = delta(false, 1, false, vec![(1, 5)]);
        d1.vt_errors = 2;
        let mut d2 = delta(true, 0, false, Vec::new());
        d2.vt_errors = 3;
        resized.merge(&d1, 20, 4);
        resized.merge(&d2, 30, 8);
        let d = resized.take().expect("resized");
        assert!(d.resized);
        assert_eq!(d.vt_errors, 5);
    }

    #[test]
    fn sync_screen_into_copies_osc8_links_and_cursor_color_and_bumps_generation() {
        let mut src = Screen::new(20, 4);
        let mut dst = Screen::new(20, 4);
        let _ = sync_screen_into(&src, "", &mut dst);
        let g0 = dst.generation;
        assert!(!sync_screen_into(&src, "", &mut dst));

        src.hyperlinks.push("https://example.org/osc8".to_owned());
        src.link_spans.push(term_cells::LinkSpan {
            row: 0,
            start_col: 2,
            end_col: 10,
            link_id: 0,
        });
        assert!(sync_screen_into(&src, "", &mut dst));
        assert!(dst.generation > g0);
        assert_eq!(dst.hyperlink_at(5, 0), Some("https://example.org/osc8"));
    }

    #[test]
    fn sync_screen_into_keeps_generation_in_lockstep_across_title_and_mode_updates() {
        let mut working = Screen::new(20, 4);
        let mut dst = Screen::new(20, 4);
        let dst_id = dst.screen_id;
        assert_ne!(working.screen_id, dst_id);

        // Seed rows 0..4 with distinct contents and sync once.
        for r in 0..4u16 {
            working.row_mut(r)[0].content = u32::from(b'A' + r as u8);
            working.touch_row(r);
        }
        assert!(sync_screen_into(&working, "", &mut dst));
        assert_eq!(
            dst.screen_id, dst_id,
            "sync_screen_into must preserve dst.screen_id"
        );
        assert_eq!(dst.generation, working.generation);
        let row_gens_before = dst.row_gen.clone();

        // Repeated title-spinner and mode-only updates bump working.generation in lockstep;
        // sync_screen_into must NOT advance dst.generation past working.generation or copy rows.
        for i in 0..5u32 {
            working.title = format!("spinner-{i}");
            working.modes.alt_screen = i % 2 == 1;
            working.generation += 1;
            assert!(sync_screen_into(&working, &working.title, &mut dst));
            assert_eq!(dst.screen_id, dst_id);
            assert_eq!(dst.generation, working.generation);
            assert_eq!(dst.title, working.title);
            assert_eq!(dst.modes, working.modes);
            assert_eq!(dst.row_gen, row_gens_before);
        }

        // Now touch only row 2: dst.row_gen[2] == dst.generation > prev_dst_gen, and rows
        // 0, 1, 3 are untouched (not spuriously recopied).
        let prev_dst_gen = dst.generation;
        // Put a sentinel directly into dst row 0 to prove untouched rows are not recopied.
        dst.row_mut(0)[1].content = '!' as u32;
        working.row_mut(2)[0].content = 'Z' as u32;
        working.touch_row(2);
        assert!(sync_screen_into(&working, &working.title, &mut dst));
        assert_eq!(dst.screen_id, dst_id);
        assert!(dst.generation > prev_dst_gen);
        assert_eq!(dst.generation, working.generation);
        assert_eq!(dst.row_gen[2], dst.generation);
        assert_eq!(dst.row(2)[0].content, 'Z' as u32);
        assert_eq!(
            dst.row_gen[0], row_gens_before[0],
            "untouched row 0 must keep its prior row_gen"
        );
        assert_eq!(
            dst.row(0)[1].content,
            '!' as u32,
            "untouched row 0 must not be recopied"
        );
        assert_eq!(dst.row_gen[1], row_gens_before[1]);
        assert_eq!(dst.row_gen[3], row_gens_before[3]);
    }

    #[test]
    fn ping_pong_sync_screen_keeps_generation_monotonic_across_mode_flip_and_touch_row() {
        let initial = Screen::new(20, 4);
        let screen_id = initial.screen_id;
        let mut front = Arc::new(initial.clone());
        let mut back = Arc::new(initial);
        let mut published = Screen::new(20, 4);
        let g0 = published.generation;
        let mut modes = published.modes;

        // Initial row write -> gen g0 + 1.
        published.row_mut(0)[0].content = 'A' as u32;
        published.touch_row(0);
        assert!(ping_pong_sync_screen(
            &published,
            modes,
            &published.title,
            &mut front,
            &mut back
        ));
        assert_eq!(front.screen_id, screen_id);
        assert_eq!(front.generation, g0 + 1);

        // Second row write -> gen g0 + 2 (front=g0+2, back=g0+1).
        published.row_mut(1)[0].content = 'B' as u32;
        published.touch_row(1);
        assert!(ping_pong_sync_screen(
            &published,
            modes,
            &published.title,
            &mut front,
            &mut back
        ));
        assert_eq!(front.screen_id, screen_id);
        assert_eq!(front.generation, g0 + 2);
        assert_eq!(back.generation, g0 + 1);

        // A mode flips in the metadata, and the published screen is as it was (a publication
        // without a screen): the reader has the mode, and its screen did not change.
        modes.bracketed_paste = !modes.bracketed_paste;
        assert_ne!(published.modes, modes);
        assert!(!ping_pong_sync_screen(
            &published,
            modes,
            &published.title,
            &mut front,
            &mut back
        ));
        assert_eq!(front.screen_id, screen_id);
        assert_eq!(front.modes, modes);
        assert_eq!(front.generation, g0 + 2, "no mode is drawn");
        assert_eq!(front.row(1)[0].content, 'B' as u32);

        // The same for a title: in the metadata only, and the reader's screen carries it.
        assert_ne!(published.title, "a new title");
        assert!(!ping_pong_sync_screen(
            &published,
            modes,
            "a new title",
            &mut front,
            &mut back
        ));
        assert_eq!(front.title, "a new title");
        assert_eq!(front.modes, modes);
        assert_eq!(front.generation, g0 + 2, "nor a title");
        assert!(!ping_pong_sync_screen(
            &published,
            modes,
            "a new title",
            &mut front,
            &mut back
        ));
        let title = "a new title";

        // Taken again with nothing new (news that is neither screen nor metadata, say a
        // notice): the mode stays. The published screen still carries the old one, and the
        // reader does not go back to it.
        assert!(!ping_pong_sync_screen(
            &published, modes, title, &mut front, &mut back
        ));
        assert_eq!(front.modes, modes);
        assert_eq!(front.generation, g0 + 2);

        // The next row write moves the generation strictly on, so `TerminalProvider::poll`
        // never drops it.
        published.row_mut(2)[0].content = 'C' as u32;
        published.touch_row(2);
        assert!(ping_pong_sync_screen(
            &published, modes, title, &mut front, &mut back
        ));
        assert_eq!(front.screen_id, screen_id);
        assert!(front.generation > g0 + 2);
        assert_eq!(front.row(2)[0].content, 'C' as u32);
        assert_eq!(front.modes, modes);

        // And once more for the buffer that was the back one through all of this.
        let gen_before = front.generation;
        published.row_mut(3)[0].content = 'D' as u32;
        published.touch_row(3);
        assert!(ping_pong_sync_screen(
            &published, modes, title, &mut front, &mut back
        ));
        assert!(front.generation > gen_before);
        assert_eq!(
            (0..4).map(|r| front.row(r)[0].content).collect::<Vec<_>>(),
            "ABCD".chars().map(u32::from).collect::<Vec<_>>()
        );
        assert_eq!(front.modes, modes);
        assert_eq!(front.title, title);
    }

    fn clear_opens_frame_reference(
        bytes: &[u8],
        in_frame: bool,
        uses_sync: &mut bool,
        awaiting: &mut bool,
    ) -> bool {
        const BEGIN: &[u8] = b"\x1b[?2026h";
        const END: &[u8] = b"\x1b[?2026l";
        const CLEAR: &[u8] = b"\x1b[2J";
        let find_all = |needle: &[u8]| -> Vec<usize> {
            bytes
                .windows(needle.len())
                .enumerate()
                .filter_map(|(i, w)| (w == needle).then_some(i))
                .collect()
        };
        let (begins, ends, clears) = (find_all(BEGIN), find_all(END), find_all(CLEAR));
        let mut events: Vec<(usize, u8)> = begins
            .iter()
            .map(|&i| (i, b'b'))
            .chain(ends.iter().map(|&i| (i, b'e')))
            .chain(clears.iter().map(|&i| (i, b'c')))
            .collect();
        events.sort_unstable();
        let mut in_frame = in_frame;
        if in_frame {
            *uses_sync = true;
        }
        let mut last_closed_end: Option<usize> = None;
        for (pos, kind) in events {
            match kind {
                b'b' => {
                    *uses_sync = true;
                    in_frame = true;
                    last_closed_end = None;
                }
                b'e' => {
                    if in_frame {
                        last_closed_end = Some(pos + END.len());
                    }
                    in_frame = false;
                    *awaiting = false;
                }
                _ if *uses_sync && !in_frame => {
                    *awaiting = true;
                    last_closed_end = None;
                }
                _ => {}
            }
        }
        last_closed_end == Some(bytes.len()) && !in_frame && !*awaiting
    }

    #[test]
    fn clear_opens_frame_matches_multi_scan_reference() {
        let cases: &[&[u8]] = &[
            b"",
            b"y\ny\ny\ny\nplain ascii without any escapes",
            b"\x1b",
            b"\x1b[",
            b"\x1b[2",
            b"\x1b[?2026",
            b"\x1b[2J",
            b"\x1b\x1b[2J",
            b"\x1b[31mred\x1b[0m\x1b[?2026h\x1b[2Jbody\x1b[?2026l\x1b[2J",
            b"\x1b[2J\x1b[?2026h\x1b[2J\x1b[?2026l",
            b"\x1b[?2026l\x1b[2J\x1b[?2026h\x1b[?2026l",
            b"\x1b[?2026h\x1b[?2026h\x1b[2J\x1b[?2026l\x1b[2J\x1b[?2026h",
            b"tail\x1b[?2026hpartial\x1b[?2026",
            b"body\x1b[?2026l",
            b"\x1b[?2026hbody\x1b[?2026ltrailing",
        ];
        for &bytes in cases {
            for in_frame in [false, true] {
                for init_uses in [false, true] {
                    for init_await in [false, true] {
                        let (mut u1, mut a1) = (init_uses, init_await);
                        let (mut u2, mut a2) = (init_uses, init_await);
                        let c1 = clear_opens_frame(bytes, in_frame, &mut u1, &mut a1);
                        let c2 = clear_opens_frame_reference(bytes, in_frame, &mut u2, &mut a2);
                        assert_eq!(
                            (u1, a1, c1),
                            (u2, a2, c2),
                            "mismatch for bytes={bytes:?} in_frame={in_frame} init=({init_uses},{init_await})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "manual release benchmark for clear_opens_frame single-pass scan"]
    fn bench_b1_clear_opens_frame() {
        use std::hint::black_box;
        use std::time::Instant;

        let plain: Vec<u8> = b"y\n".repeat(32_768); // 64 KiB plain flood chunk
        let sgr: Vec<u8> = b"\x1b[38;5;196mhello world 0123456789\x1b[0m\n".repeat(2_048); // ~70 KiB SGR chunk
        let iters = 4_000usize;

        for (name, chunk) in [("plain_64k", &plain), ("sgr_70k", &sgr)] {
            let t0 = Instant::now();
            let mut acc = 0usize;
            for _ in 0..iters {
                let (mut u, mut a) = (false, false);
                clear_opens_frame_reference(black_box(chunk), false, &mut u, &mut a);
                acc += usize::from(u) + usize::from(a);
            }
            let old_ms = t0.elapsed().as_secs_f64() * 1000.0;

            let t1 = Instant::now();
            for _ in 0..iters {
                let (mut u, mut a) = (false, false);
                clear_opens_frame(black_box(chunk), false, &mut u, &mut a);
                acc += usize::from(u) + usize::from(a);
            }
            let new_ms = t1.elapsed().as_secs_f64() * 1000.0;
            black_box(acc);

            let total_mb = (chunk.len() * iters) as f64 / (1024.0 * 1024.0);
            println!(
                "bench_b1_clear_opens_frame [{name}] bytes={} iters={iters}: old={old_ms:.2} ms ({:.1} MiB/s) new={new_ms:.2} ms ({:.1} MiB/s) speedup={:.2}x",
                chunk.len(),
                total_mb / (old_ms / 1000.0),
                total_mb / (new_ms / 1000.0),
                old_ms / new_ms.max(1e-9),
            );
        }
    }

    fn run_async_resize_against_mock_take(
        take_reply: serde_json::Value,
        preset_owner: Option<OwnerInfo>,
    ) -> (Vec<String>, Vec<TakeRefusal>, Vec<String>) {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::AtomicUsize;
        use termd_client::frame::{self, ty, FrameDecoder};

        static NEXT_TAG: AtomicUsize = AtomicUsize::new(1);
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let n = NEXT_TAG.fetch_add(1, Ordering::Relaxed);
        let scratch = Scratch(std::path::PathBuf::from(format!(
            "/tmp/g3d-tref-{}-{n}",
            std::process::id()
        )));
        let dir = &scratch.0;
        let _ = std::fs::remove_dir_all(dir);
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
        }
        let sock = dir.join("termd.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let (ops_tx, ops_rx) = std::sync::mpsc::channel::<String>();
        let server = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let mut buf = [0u8; 4096];
            let mut next = |s: &mut std::os::unix::net::UnixStream| loop {
                if let Some(f) = dec.next_frame().unwrap() {
                    return Some(f);
                }
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => return None,
                    Ok(n) => dec.feed(&buf[..n]),
                }
            };
            let _hello = next(&mut s).unwrap();
            let welcome = serde_json::json!({
                "proto": [1, 14], "daemon": "g3d-termd/mock", "engine": "mock",
                "features": ["raw", "cells", "take_if_vacant", "transient_take"],
                "max_frame": 16 << 20, "conn": 7
            });
            s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome))
                .unwrap();
            while let Some(f) = next(&mut s) {
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let op = v["op"].as_str().unwrap_or("").to_owned();
                let _ = ops_tx.send(op.clone());
                let mut body = if op == "take" {
                    take_reply.clone()
                } else {
                    serde_json::json!({ "ok": true })
                };
                body["req"] = v["req"].clone();
                s.write_all(&frame::encode_json(ty::REPLY, 0, &body))
                    .unwrap();
            }
        });

        let termd = termd_client::Termd::connect(
            &termd_client::Target::socket(sock),
            "take-refusal-ut",
            Box::new(|| {}),
        )
        .unwrap();
        let shared = dummy_shared();
        if let Some(owner) = preset_owner {
            shared.published.locked().meta.owner = Some(owner);
        }
        let cmds = Arc::new(AsyncCmdQueue::new());
        let woken = Arc::new(AtomicBool::new(false));
        let wake: Arc<dyn Fn() + Send + Sync> = {
            let woken = Arc::clone(&woken);
            Arc::new(move || woken.store(true, Ordering::Release))
        };
        let cmd_thread = {
            let (termd, cmds) = (termd.handle(), Arc::clone(&cmds));
            thread::spawn(move || run_async_cmd_worker(termd, cmds))
        };

        cmds.push(AsyncCmd::Resize {
            handle: 1,
            id: "t1".to_owned(),
            cols: 96,
            rows: 30,
            take_first: true,
            take_opts: TakeOptions {
                size: Some((96, 30)),
                if_vacant: true,
                transient: true,
                ..TakeOptions::default()
            },
            shared: Arc::clone(&shared),
            wake,
        });
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
        cmds.push(AsyncCmd::Barrier { done: done_tx });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("async cmd barrier");

        assert!(woken.load(Ordering::Acquire), "refusal must wake session");
        assert!(
            shared.has_news.load(Ordering::Acquire),
            "refusal must set has_news"
        );
        assert_eq!(
            shared.resizes_sent.load(Ordering::Relaxed),
            0,
            "refused take must not send resize"
        );

        let mut guard = shared.published.locked();
        let notices = std::mem::take(&mut guard.pending_notices);
        let refusals = std::mem::take(&mut guard.pending_take_refusals);
        drop(guard);

        cmds.close();
        cmd_thread.join().unwrap();
        drop(termd);
        server.join().unwrap();
        let ops: Vec<String> = ops_rx.try_iter().collect();
        (notices, refusals, ops)
    }

    #[test]
    fn async_resize_take_non_own_role_pushes_take_refusal() {
        let owner = OwnerInfo {
            conn: 42,
            client: "other-stage".to_owned(),
            transient: false,
        };
        let (notices, refusals, ops) = run_async_resize_against_mock_take(
            serde_json::json!({ "ok": true, "role": "attach" }),
            Some(owner.clone()),
        );
        assert_eq!(ops, vec!["take"]);
        assert_eq!(notices, vec!["owned by another viewer"]);
        assert_eq!(
            refusals.len(),
            1,
            "non-Own take reply during AsyncCmd::Resize must push TakeRefusal"
        );
        assert_eq!(refusals[0].code, code::OWNED);
        assert_eq!(refusals[0].owner, Some(owner));
    }

    #[test]
    fn async_resize_take_err_owned_pushes_take_refusal() {
        let (notices, refusals, ops) = run_async_resize_against_mock_take(
            serde_json::json!({
                "ok": false,
                "error": {
                    "code": "owned",
                    "message": "terminal is owned by peer-stage",
                    "owner": { "conn": 9, "client": "peer-stage", "transient": false }
                }
            }),
            None,
        );
        assert_eq!(ops, vec!["take"]);
        assert_eq!(notices, vec!["owned by peer-stage"]);
        assert_eq!(
            refusals.len(),
            1,
            "take_with Err(code::OWNED) during AsyncCmd::Resize must push TakeRefusal"
        );
        assert_eq!(refusals[0].code, code::OWNED);
        assert_eq!(
            refusals[0].owner,
            Some(OwnerInfo {
                conn: 9,
                client: "peer-stage".to_owned(),
                transient: false,
            })
        );
    }
}
