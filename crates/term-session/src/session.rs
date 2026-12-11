//! Per-terminal session: single-writer `TerminalView` driven by `g3d-termd` 1.10 `EVENT state`,
//! dedicated worker thread, double-buffered `Screen` swap, `Op::Suspend` visibility gating,
//! separate `Reply -> Notice/TakeRefusal` channel, and sole ownership-recovery controller.
//!
//! The worker fills `working_screen` one of two ways: a `raw` subscription feeds `OUTPUT` /
//! `REPAINT` bytes through a local `glyph_vt::Vt`; a protocol 1.11 `cells` subscription applies
//! `CELLS` frames through the semantic mirror in `crate::cells` (no local VT parse), taking modes
//! and title from `EVENT state` and DECSET 2026 from `SYNC_ACTIVE`. Selection text and links are
//! read from the published `Screen` in both cases (`crate::screen_text`).

use crate::cells::{CellsState, CellsStep};
use crate::coalesce::{CoalescePolicy, Coalescer, PublishDecision};
use crate::hub::HubInner;
use crate::inbox::{SessionInbox, WorkerControl};
use crate::screen_text;
use glyph_vt::{Theme, Vt};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use term_cells::{Cell, Modes, MouseFormat, MouseTracking, Screen};
use termd_client::{
    code, Error, Event, Key, Modes as WireModes, Mouse, OwnerInfo, ReleaseReply, Role, StateEvent,
    StateReason, StateYou, Suspend, SyncReply, TakeOptions, TakeReply, TermdHandle, View,
    ViewReply, WelcomeExt, WriterInfo,
};
use wall_core::conn::{LostReason, PanelConnState, PanelExitInfo, ReconnectReason};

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

impl ScrollbackState {
    pub fn history_len(&self) -> u64 {
        self.max
    }

    pub fn is_at_bottom(&self) -> bool {
        self.at_bottom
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
            self.delta.rewritten_cols.clear();
            return;
        }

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

struct PublishedSlot {
    screen: Screen,
    meta: PublishedMeta,
    pending_delta: PendingFillDelta,
    pending_notices: Vec<String>,
    pending_take_refusals: Vec<TakeRefusal>,
}

pub(crate) struct SessionShared {
    published: Mutex<PublishedSlot>,
    has_news: AtomicBool,
    bytes_parsed: AtomicU64,
    published_bytes: AtomicU64,
    publishes: AtomicU64,
    resizes_sent: AtomicU64,
    repaints_sent: AtomicU64,
    vt_errors: AtomicU64,
    cells_frames: AtomicU64,
    cells_wire_bytes: AtomicU64,
    resize_asked: AtomicBool,
    pending_live: AtomicBool,
    dismissible_on_close: AtomicBool,
    panel_visible: AtomicBool,
    window_suspended: AtomicBool,
    awaiting_unsuspend_state: AtomicBool,
    /// Set by `set_conn_state_and_clear` before closing the inbox and joining the worker so
    /// `session_worker_loop` exits without publishing a stale `Live` / ghost-text snapshot.
    suppress_publish: AtomicBool,
    /// The caller asked for this session's transient lease itself (`take` with `transient`,
    /// not a recall: the wall's fullscreen hold) and alone lets it go (`release`). Until it
    /// does, the session leaves that lease alone: no release when the panel or window is
    /// hidden, and no recall after a reconnect (the caller asks again if it still wants it).
    caller_lease: AtomicBool,
}

impl SessionShared {
    fn effective_visible(&self) -> bool {
        self.panel_visible.load(Ordering::Acquire) && !self.window_suspended.load(Ordering::Acquire)
    }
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
}

struct AsyncQueueState {
    cmds: VecDeque<AsyncCmd>,
    closed: bool,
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
        let mut guard = self.state.lock().expect("async cmd queue mutex poisoned");
        if guard.closed {
            return;
        }
        match &cmd {
            AsyncCmd::Resize {
                handle,
                cols,
                rows,
                take_first,
                ..
            } => {
                for existing in &mut guard.cmds {
                    if let AsyncCmd::Resize {
                        handle: h,
                        cols: existing_cols,
                        rows: existing_rows,
                        take_first: existing_take,
                        ..
                    } = existing
                    {
                        if h == handle {
                            *existing_cols = *cols;
                            *existing_rows = *rows;
                            *existing_take |= *take_first;
                            return;
                        }
                    }
                }
            }
            AsyncCmd::Repaint { handle, .. } => {
                let already_queued = guard
                    .cmds
                    .iter()
                    .any(|c| matches!(c, AsyncCmd::Repaint { handle: h, .. } if h == handle));
                if already_queued {
                    return;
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
        let mut guard = self.state.lock().expect("async cmd queue mutex poisoned");
        while guard.cmds.is_empty() && !guard.closed {
            guard = self.cv.wait(guard).expect("async cmd queue mutex poisoned");
        }
        guard.cmds.pop_front()
    }

    pub(crate) fn close(&self) {
        let mut guard = self.state.lock().expect("async cmd queue mutex poisoned");
        guard.closed = true;
        self.cv.notify_all();
    }
}

/// Window-side handle to one live terminal running its emulator on its own background thread.
pub struct TerminalSession {
    hub: Arc<HubInner>,
    id: String,
    handle: u32,
    vt: Arc<Mutex<Vt>>,
    inbox: Arc<SessionInbox>,
    shared: Arc<SessionShared>,
    front_screen: Screen,
    last_fill_delta: Option<ScreenFillDelta>,
    last_notices: Vec<String>,
    last_take_refusals: Vec<TakeRefusal>,
    meta: PublishedMeta,
    display_title: String,
    seen_bells: u64,
    seen_meta_gen: u64,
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
        window_suspended: bool,
        dismissible_on_close: bool,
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
        let front_screen = initial_screen.clone();
        let initial_suspended = !(panel_visible && !window_suspended)
            && hub.termd_handle().welcome().has_feature("suspend");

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
            }),
            has_news: AtomicBool::new(false),
            bytes_parsed: AtomicU64::new(0),
            published_bytes: AtomicU64::new(0),
            publishes: AtomicU64::new(0),
            resizes_sent: AtomicU64::new(0),
            repaints_sent: AtomicU64::new(0),
            vt_errors: AtomicU64::new(0),
            cells_frames: AtomicU64::new(0),
            cells_wire_bytes: AtomicU64::new(0),
            resize_asked: AtomicBool::new(false),
            pending_live: AtomicBool::new(false),
            dismissible_on_close: AtomicBool::new(dismissible_on_close),
            panel_visible: AtomicBool::new(panel_visible),
            window_suspended: AtomicBool::new(window_suspended),
            awaiting_unsuspend_state: AtomicBool::new(false),
            suppress_publish: AtomicBool::new(false),
            caller_lease: AtomicBool::new(false),
        });

        let vt = Arc::new(Mutex::new(initial_vt));
        let worker_vt = Arc::clone(&vt);
        let worker_inbox = Arc::clone(&inbox);
        let worker_shared = Arc::clone(&shared);
        let worker_hub = Arc::downgrade(&hub);
        let worker_id = id.clone();
        let thread_name = format!("term-vt:{id}");

        let worker = thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                session_worker_loop(
                    handle,
                    worker_id,
                    cols,
                    rows,
                    role,
                    initial_transient,
                    initial_lease,
                    initial_durable,
                    initial_created_at,
                    initial_conn_state,
                    panel_visible,
                    window_suspended,
                    state_events,
                    cells_mode,
                    theme,
                    policy,
                    worker_vt,
                    worker_inbox,
                    worker_shared,
                    worker_hub,
                    wake,
                );
            })
            .map_err(Error::Io)?;

        Ok(Self {
            hub,
            display_title: id.clone(),
            id,
            handle,
            vt,
            inbox,
            shared,
            front_screen,
            last_fill_delta: None,
            last_notices: Vec::new(),
            last_take_refusals: Vec::new(),
            meta: initial_meta,
            seen_bells: 0,
            seen_meta_gen: 0,
            worker: Some(worker),
        })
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

    pub(crate) fn note_status_scrollback(&mut self, scrollback_rows: u64) {
        let next_max = scrollback_rows.max(self.meta.scrollback.offset);
        self.meta.scrollback.max = next_max;
        self.inbox
            .push_control(WorkerControl::StatusScrollback { max: next_max });
    }

    pub fn bell_count(&self) -> u64 {
        self.meta.bell_total
    }

    pub fn unread_bells(&self) -> u64 {
        self.meta.bell_total.saturating_sub(self.seen_bells)
    }

    pub fn take_bell(&mut self) -> u64 {
        let delta = self.meta.bell_total.saturating_sub(self.seen_bells);
        self.seen_bells = self.meta.bell_total;
        delta
    }

    pub fn role(&self) -> Role {
        self.meta.role
    }

    pub fn owner(&self) -> Option<&OwnerInfo> {
        self.meta.owner.as_ref()
    }

    pub fn last_writer(&self) -> Option<&WriterInfo> {
        self.meta.last_writer.as_ref()
    }

    pub fn state_cursor(&self) -> Option<&StateCursor> {
        self.meta.state_cursor.as_ref()
    }

    pub fn state_event(&self) -> Option<&StateEvent> {
        self.meta.state_event.as_ref()
    }

    pub fn created_at(&self) -> Option<u64> {
        self.meta.created_at
    }

    pub fn is_transient_owner(&self) -> bool {
        self.meta.role == Role::Own && self.meta.transient_own
    }

    pub fn cached_lease(&self) -> Option<&CachedLease> {
        self.meta.cached_lease.as_ref()
    }

    pub fn was_durable_owner(&self) -> bool {
        self.meta.was_durable_owner
    }

    pub fn is_suspended(&self) -> bool {
        self.meta.suspended
    }

    pub fn is_awaiting_unsuspend_state(&self) -> bool {
        self.shared.awaiting_unsuspend_state.load(Ordering::Acquire)
    }

    /// Whether this panel itself is shown (`wall.show` vs `wall.hide`).
    pub fn is_panel_visible(&self) -> bool {
        self.shared.panel_visible.load(Ordering::Acquire)
    }

    /// Effective visibility (`panel_visible && !window_suspended`).
    pub fn is_visible(&self) -> bool {
        self.shared.effective_visible()
    }

    /// Marks this individual panel visible (`wall.show`) or hidden (`wall.hide`).
    ///
    /// Per-handle suspend (`handle_suspended`) is orthogonal to connection-wide window suspend
    /// (`conn_suspended`), so `Op::Suspend { handle: Some(h), all: None, suspended: !visible }` is
    /// ALWAYS sent whenever `panel_visible` changes, even while the window is suspended.
    ///
    /// - When effective visibility transitions `true -> false`: releases any transient lease first
    ///   (in FIFO order), then sends per-handle suspend.
    /// - When effective visibility transitions `false -> true`: marks `awaiting_unsuspend_state =
    ///   true` so pre-hide `role`/`owner`/`size` never drive decisions before the post-unsuspend
    ///   `EVENT state` lands.
    pub fn set_visible(&self, visible: bool) {
        let prev_panel = self.shared.panel_visible.swap(visible, Ordering::AcqRel);
        if prev_panel == visible {
            return;
        }
        let win_susp = self.shared.window_suspended.load(Ordering::Acquire);
        let prev_eff = prev_panel && !win_susp;
        let next_eff = visible && !win_susp;
        let supports_suspend = self.hub.termd_handle().welcome().has_feature("suspend");
        let can_send_suspend =
            supports_suspend && !self.meta.closed && !self.meta.conn_state.is_ended();

        if prev_eff && !next_eff {
            self.shared
                .awaiting_unsuspend_state
                .store(false, Ordering::Release);
            let is_transient = {
                let slot = self
                    .shared
                    .published
                    .lock()
                    .expect("published mutex poisoned");
                slot.meta.role == Role::Own && slot.meta.transient_own
            };
            if is_transient && !self.shared.caller_lease.load(Ordering::Acquire) {
                self.send_release(None);
            }
            self.inbox.push_control(WorkerControl::Visibility {
                panel_visible: visible,
                window_suspended: win_susp,
                awaiting_unsuspend: false,
            });
        } else if !prev_eff && next_eff {
            let awaiting = can_send_suspend;
            self.shared
                .awaiting_unsuspend_state
                .store(awaiting, Ordering::Release);
            self.inbox.push_control(WorkerControl::Visibility {
                panel_visible: visible,
                window_suspended: win_susp,
                awaiting_unsuspend: awaiting,
            });
        } else {
            // Window is currently suspended (`prev_eff == false && next_eff == false`): still keep
            // worker `panel_visible` and termd's orthogonal per-handle `handle_suspended` in sync
            // so restoring the window later unfreezes shown panels and keeps hidden ones quiet.
            self.inbox.push_control(WorkerControl::Visibility {
                panel_visible: visible,
                window_suspended: win_susp,
                awaiting_unsuspend: false,
            });
        }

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

    /// Updates window-wide suspension state locally on this session without emitting a per-handle
    /// `Op::Suspend` (because `Sessions::set_window_suspended` sends ONE connection-wide
    /// `Op::Suspend { all: Some(true), suspended }` frame per connected hub).
    pub(crate) fn note_window_suspended(&self, window_suspended: bool) {
        let prev_win = self
            .shared
            .window_suspended
            .swap(window_suspended, Ordering::AcqRel);
        if prev_win == window_suspended {
            return;
        }
        let panel_vis = self.shared.panel_visible.load(Ordering::Acquire);
        let prev_eff = panel_vis && !prev_win;
        let next_eff = panel_vis && !window_suspended;
        let supports_suspend = self.hub.termd_handle().welcome().has_feature("suspend");
        if prev_eff && !next_eff {
            self.shared
                .awaiting_unsuspend_state
                .store(false, Ordering::Release);
            let is_transient = {
                let slot = self
                    .shared
                    .published
                    .lock()
                    .expect("published mutex poisoned");
                slot.meta.role == Role::Own && slot.meta.transient_own
            };
            if is_transient && !self.shared.caller_lease.load(Ordering::Acquire) {
                self.send_release(None);
            }
            self.inbox.push_control(WorkerControl::Visibility {
                panel_visible: panel_vis,
                window_suspended,
                awaiting_unsuspend: false,
            });
        } else if !prev_eff && next_eff {
            let awaiting =
                supports_suspend && !self.meta.closed && !self.meta.conn_state.is_ended();
            self.shared
                .awaiting_unsuspend_state
                .store(awaiting, Ordering::Release);
            self.inbox.push_control(WorkerControl::Visibility {
                panel_visible: panel_vis,
                window_suspended,
                awaiting_unsuspend: awaiting,
            });
        } else {
            // Individually hidden panel while window visibility toggles: keep worker's
            // `window_suspended` accurate without marking `awaiting_unsuspend_state`.
            self.inbox.push_control(WorkerControl::Visibility {
                panel_visible: panel_vis,
                window_suspended,
                awaiting_unsuspend: false,
            });
        }
    }

    pub fn conn_state(&self) -> &PanelConnState {
        &self.meta.conn_state
    }

    pub fn is_live(&self) -> bool {
        self.meta.conn_state.is_live() && !self.is_ended()
    }

    pub fn set_dismissible_on_close(&self, yes: bool) {
        self.shared
            .dismissible_on_close
            .store(yes, Ordering::Release);
    }

    pub fn is_pending_live(&self) -> bool {
        self.shared.pending_live.load(Ordering::Acquire)
    }

    /// Updates transport `conn_state` on the window thread (e.g. `HostLink(down)` or
    /// `DaemonEvent::Gone`), blanking `front_screen`, `slot.screen`, and `Vt` whenever leaving
    /// `Live`.
    ///
    /// Preserves the single-writer invariant: whenever `leaving_live` is true, this suppresses any
    /// final worker publish, closes the inbox, unregisters the handle, and joins `self.worker`
    /// BEFORE touching `self.vt` or `self.shared.published`, so a queued `Event::Disconnected` or
    /// coalesced output burst can never race in after teardown and clobber `next` or paint ghost
    /// text.
    pub(crate) fn set_conn_state_and_clear(&mut self, next: PanelConnState) -> bool {
        let mut changed = false;
        let leaving_live = !next.is_live();
        let drop_ownership = next.is_ended() || next.is_lost();
        if leaving_live {
            self.shared.suppress_publish.store(true, Ordering::Release);
            self.inbox.close();
            self.hub.unregister_session(self.handle);
            if let Some(join) = self.worker.take() {
                let _ = join.join();
            }
        }
        if self.meta.conn_state != next {
            self.meta.conn_state = next.clone();
            changed = true;
        }
        if leaving_live {
            if self.meta.owner.take().is_some() {
                changed = true;
            }
            if self.meta.last_writer.take().is_some() {
                changed = true;
            }
            if drop_ownership {
                if self.meta.cached_lease.take().is_some() {
                    changed = true;
                }
                self.meta.transient_own = false;
                self.meta.was_durable_owner = false;
            }
            let needs_clear = self.front_screen.cursor.visible
                || self.front_screen.cells.iter().any(|c| *c != Cell::BLANK)
                || !self.front_screen.clusters.is_empty()
                || !self.front_screen.link_spans.is_empty();
            if needs_clear {
                let theme = self.hub.current_theme();
                let (cols, rows) = (self.front_screen.cols.max(1), self.front_screen.rows.max(1));
                {
                    let mut vt = self.vt.lock().expect("vt mutex poisoned");
                    *vt = Vt::new(cols, rows, &theme);
                }
                clear_screen_cells(&mut self.front_screen);
                changed = true;
            }
        }
        if changed {
            let mut slot = self
                .shared
                .published
                .lock()
                .expect("published mutex poisoned");
            slot.meta.conn_state = next;
            if leaving_live {
                slot.meta.owner = None;
                slot.meta.last_writer = None;
                if drop_ownership {
                    slot.meta.cached_lease = None;
                    slot.meta.transient_own = false;
                    slot.meta.was_durable_owner = false;
                }
                clear_screen_cells(&mut slot.screen);
            }
            slot.meta.meta_gen += 1;
            self.seen_meta_gen = slot.meta.meta_gen;
        }
        changed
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
        }
    }

    /// Swaps in any finished screen/metadata published by `session_worker_loop` since the last
    /// call. Returns `true` iff the visible screen, metadata, notices, or refusals changed.
    pub fn pump(&mut self) -> bool {
        if !self.shared.has_news.swap(false, Ordering::Acquire) {
            return false;
        }
        let mut guard = self
            .shared
            .published
            .lock()
            .expect("published mutex poisoned");
        let screen_changed =
            sync_screen_into(&guard.screen, &guard.screen.title, &mut self.front_screen);
        let fill_delta = guard.pending_delta.take();
        let notices = std::mem::take(&mut guard.pending_notices);
        let refusals = std::mem::take(&mut guard.pending_take_refusals);
        let meta_changed = guard.meta.meta_gen != self.seen_meta_gen;
        if meta_changed {
            self.meta = guard.meta.clone();
            self.seen_meta_gen = guard.meta.meta_gen;
            self.front_screen.modes = self.meta.modes;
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
        screen_changed || meta_changed || has_notices || has_refusals || has_fill_delta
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

    pub fn paste_checked(&self, text: &str, allow_unsafe: bool) -> Result<(), Error> {
        self.hub
            .termd_handle()
            .paste_checked(self.handle, text, allow_unsafe)
    }

    pub fn mouse(&self, mouse: &Mouse) -> Result<(), Error> {
        self.hub.termd_handle().mouse(self.handle, mouse)
    }

    pub fn input(&self, bytes: &[u8]) -> Result<(), Error> {
        self.hub.termd_handle().input(self.handle, bytes)
    }

    pub fn view(&mut self, view: View) -> Result<ViewReply, Error> {
        let reply = self.hub.termd_handle().view(self.handle, view)?;
        self.meta.scrollback.offset = reply.offset;
        self.meta.scrollback.max = reply.max.max(reply.offset);
        if reply.offset == 0 {
            self.meta.scrollback.viewing = false;
        }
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
        self.send_resize_inner(cols, rows, false);
    }

    pub fn send_take_and_resize(&self, cols: u16, rows: u16) {
        self.send_resize_inner(cols, rows, true);
    }

    fn send_resize_inner(&self, cols: u16, rows: u16, take_first: bool) {
        if self.is_awaiting_unsuspend_state()
            && (self.is_live() || self.is_pending_live())
            && self.role() != Role::Watch
        {
            if take_first {
                // Never blindly steal ownership before post-unsuspend `EVENT state` reveals the
                // current owner; emit a refusal so `wall-core` snaps any preview box back.
                if let Ok(mut guard) = self.shared.published.lock() {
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

    pub fn send_repaint(&self) {
        if !self.is_live() && !self.is_pending_live() {
            return;
        }
        self.hub.send_async(AsyncCmd::Repaint {
            handle: self.handle,
            id: self.id.clone(),
            shared: Arc::clone(&self.shared),
            inbox: None,
        });
    }

    pub fn send_take(&self, opts: TakeOptions) {
        if !self.accepts_input() {
            return;
        }
        if self.is_awaiting_unsuspend_state() {
            // Never blindly send a pre-hide `take` before post-unsuspend `EVENT state` lands;
            // push a refusal so `wall-core` snaps any preview box back instead of sticking.
            if let Ok(mut guard) = self.shared.published.lock() {
                guard.pending_take_refusals.push(TakeRefusal {
                    code: code::BUSY.to_owned(),
                    message: "panel is refreshing after show; retry".to_owned(),
                    owner: None,
                });
            }
            self.shared.has_news.store(true, Ordering::Release);
            (self.hub.wake_fn())();
            return;
        }
        if opts.size.is_some() {
            self.shared.resize_asked.store(true, Ordering::Release);
        }
        if opts.transient && !opts.recall {
            self.shared.caller_lease.store(true, Ordering::Release);
        }
        self.hub.send_async(AsyncCmd::Take {
            handle: self.handle,
            id: self.id.clone(),
            opts,
            silent_refusal: false,
            reclaim_durable: false,
            shared: Arc::clone(&self.shared),
            inbox: Arc::clone(&self.inbox),
            wake: self.hub.wake_fn(),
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
fn current_text_weight(cells_active: bool, working_screen: &Screen, vt_mutex: &Mutex<Vt>) -> usize {
    if cells_active {
        screen_text::text_weight(working_screen)
    } else {
        vt_text_weight(&vt_mutex.lock().expect("vt mutex poisoned"))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker entrypoint owns all per-session handles moved onto its dedicated OS thread"
)]
fn session_worker_loop(
    handle: u32,
    session_id: String,
    initial_cols: u16,
    initial_rows: u16,
    mut current_role: Role,
    mut transient_own: bool,
    mut last_transient_lease: Option<CachedLease>,
    mut was_durable_owner: bool,
    mut created_at: Option<u64>,
    mut conn_state: PanelConnState,
    mut panel_visible: bool,
    mut window_suspended: bool,
    state_events_active: bool,
    cells_mode: bool,
    mut theme: Theme,
    policy: CoalescePolicy,
    vt_mutex: Arc<Mutex<Vt>>,
    inbox: Arc<SessionInbox>,
    shared: Arc<SessionShared>,
    hub_weak: std::sync::Weak<HubInner>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let mut working_screen = Screen::new(initial_cols, initial_rows);
    if conn_state.is_live() {
        let mut vt = vt_mutex.lock().expect("vt mutex poisoned");
        vt.fill(&mut working_screen);
    } else {
        clear_screen_cells(&mut working_screen);
    }

    let mut coalescer = Coalescer::new(policy);
    let mut batch: Vec<Event> = Vec::with_capacity(32);
    let mut controls: Vec<WorkerControl> = Vec::with_capacity(8);
    let mut fill_scratch = PendingFillDelta::default();
    // Protocol 1.11 `CELLS`: the semantic mirror, its fill deltas since the last publish, and
    // whether the screen changed since then. `cells_active` holds while the subscription is in
    // `mode: "cells"` (a `REPAINT`/`OUTPUT` after a downgrade reconnect turns it off).
    let mut cells_active = cells_mode;
    let mut cells_state = CellsState::new(&theme);
    let mut cells_fill = PendingFillDelta::default();
    let mut cells_changed = false;

    let mut seen_cursor: Option<StateCursor> = None;
    let mut latest_state_event: Option<StateEvent> = None;
    let mut synthetic_ver: u64 = 0;

    let mut osc_title = String::new();
    let mut prev_vt_title = String::new();
    let mut pwd: Option<String> = None;
    let mut mouse_sgr = false;
    let mut state_modes: Option<WireModes> = None;
    let mut viewing_scrollback = false;
    let mut scrollback_offset: u64 = 0;
    let mut scrollback_max: u64 = 0;
    let mut view_offset_zeroed = false;
    let mut bell_delta = 0u64;
    let mut vt_errors_since_publish = 0u64;

    let mut current_owner: Option<OwnerInfo> = None;
    let mut current_writer: Option<WriterInfo> = None;
    let mut current_suspended = !(panel_visible && !window_suspended)
        && hub_weak
            .upgrade()
            .is_some_and(|h| h.termd_handle().welcome().has_feature("suspend"));
    let mut awaiting_unsuspend_state = false;
    let mut saw_unsuspended_state_while_hidden = false;
    let mut deferred_unsuspend_resize: Option<(u16, u16, bool)> = None;
    let mut saw_state_this_conn = false;
    let mut recall_sent_for_conn = false;
    let mut reclaim_sent_for_conn = false;

    let mut exit_info: Option<ExitInfo> = None;
    let mut closed = false;
    let mut last_error: Option<(String, String)> = None;
    let mut pending_live: Option<(String, u64)> = None;
    let mut screen_cleared = !conn_state.is_live();
    let mut cleared_for_delta = false;
    let mut meta_dirty = false;
    let mut synth_dirty = false;
    let mut grow_repaint_due: Option<Instant> = None;
    let mut text_at_resize: usize = 0;
    let mut output_since_resize_ask = false;
    let mut uses_sync_frames = false;
    let mut clear_awaits_frame = false;

    loop {
        // 1. Drain out-of-band control directives (visibility, release, refusal resets).
        controls.clear();
        inbox.drain_controls(&mut controls);
        let mut clear_release_this_iter = false;
        let mut recall_refused_this_iter = false;
        let mut durable_reclaim_refused_this_iter = false;
        for ctrl in controls.drain(..) {
            match ctrl {
                WorkerControl::Visibility {
                    panel_visible: pv,
                    window_suspended: ws,
                    awaiting_unsuspend,
                } => {
                    let prev_eff = panel_visible && !window_suspended;
                    panel_visible = pv;
                    window_suspended = ws;
                    let next_eff = panel_visible && !window_suspended;
                    if !next_eff {
                        awaiting_unsuspend_state = false;
                        saw_unsuspended_state_while_hidden = false;
                        deferred_unsuspend_resize = None;
                        // Reset point (7): hiding cancels any pending recall.
                        if last_transient_lease.take().is_some() {
                            transient_own = false;
                            meta_dirty = true;
                            coalescer.mark_immediate();
                        }
                    } else if !prev_eff {
                        if awaiting_unsuspend && saw_unsuspended_state_while_hidden {
                            // `g3d-termd` already unsuspended this handle and delivered the
                            // authoritative `EVENT state { you.suspended: false }` before this
                            // visibility control landed (e.g. window restore racing
                            // `BatchAttached`), so a redundant `Op::Suspend` is a server no-op;
                            // release `awaiting_unsuspend_state` immediately.
                            awaiting_unsuspend_state = false;
                            shared
                                .awaiting_unsuspend_state
                                .store(false, Ordering::Release);
                            saw_unsuspended_state_while_hidden = false;
                            if conn_state.is_live() {
                                coalescer.mark_immediate();
                            }
                        } else {
                            awaiting_unsuspend_state = awaiting_unsuspend;
                            saw_unsuspended_state_while_hidden = false;
                            if !awaiting_unsuspend_state && conn_state.is_live() {
                                // Non-suspend peer (e.g. legacy mock server): flush kept VT
                                // immediately.
                                coalescer.mark_immediate();
                            }
                        }
                    } else {
                        awaiting_unsuspend_state = awaiting_unsuspend;
                    }
                }
                WorkerControl::ClearOwnershipOnRelease => {
                    // Applied after draining any pre-release `Event::State` already queued in
                    // `inbox` so an in-flight pre-release state cannot re-populate a released lease.
                    clear_release_this_iter = true;
                }
                WorkerControl::RecallRefused => {
                    recall_refused_this_iter = true;
                }
                WorkerControl::DurableReclaimRefused => {
                    durable_reclaim_refused_this_iter = true;
                }
                WorkerControl::DeferredResize {
                    cols,
                    rows,
                    take_first,
                } => {
                    deferred_unsuspend_resize = Some((cols, rows, take_first));
                }
                WorkerControl::ViewReply { offset, max } => {
                    scrollback_offset = offset;
                    scrollback_max = max.max(offset);
                    if offset == 0 {
                        viewing_scrollback = false;
                    }
                    meta_dirty = true;
                    coalescer.mark_immediate();
                }
                WorkerControl::StatusScrollback { max } => {
                    let next_max = max.max(scrollback_offset);
                    if scrollback_max != next_max {
                        scrollback_max = next_max;
                        meta_dirty = true;
                        coalescer.mark_dirty();
                    }
                }
                WorkerControl::RepaintFailed => {
                    cells_state.on_repaint_failed();
                }
            }
        }

        let effective_visible = panel_visible && !window_suspended;

        if let Some(next_theme) = inbox.take_theme() {
            theme = next_theme;
            {
                let mut vt = vt_mutex.lock().expect("vt mutex poisoned");
                vt.set_theme(&theme);
            }
            // Cells sessions re-resolve from the semantic mirror at 0 RTT.
            if let Some(delta) = cells_state.re_resolve_theme(&theme, &mut working_screen) {
                cells_fill.merge(&delta, working_screen.cols, working_screen.rows);
                cells_changed = true;
            }
            if effective_visible {
                coalescer.mark_immediate();
            }
        }

        batch.clear();
        let alive = inbox.drain_batch(&mut batch, policy.feed_quantum_bytes);
        if shared.resize_asked.swap(false, Ordering::AcqRel) {
            crate::trace::note(&session_id, || "ask resize".to_string());
            coalescer.note_resize(Instant::now());
            text_at_resize = current_text_weight(cells_active, &working_screen, &vt_mutex);
            output_since_resize_ask = false;
        }

        if !batch.is_empty() {
            let mut parsed_this_batch = 0u64;
            for event in batch.drain(..) {
                match event {
                    Event::State { state, .. } => {
                        let current_instance = match &conn_state {
                            PanelConnState::Live { instance, .. } if !instance.is_empty() => {
                                instance.clone()
                            }
                            _ => pending_live
                                .as_ref()
                                .map(|(inst, _)| inst.clone())
                                .or_else(|| {
                                    hub_weak
                                        .upgrade()
                                        .and_then(|h| h.termd_handle().welcome().instance)
                                })
                                .unwrap_or_default(),
                        };
                        let accept = seen_cursor.as_ref().is_none_or(|c| {
                            c.accepts(&current_instance, state.generation, state.ver)
                        });
                        if !accept {
                            continue;
                        }
                        seen_cursor = Some(StateCursor {
                            instance: current_instance,
                            generation: state.generation,
                            ver: state.ver,
                        });
                        created_at = Some(state.created_at);

                        // Resize `Vt` atomically if the authoritative PTY size changed.
                        if state.cols > 0 && state.rows > 0 {
                            let resized = {
                                let mut vt = vt_mutex.lock().expect("vt mutex poisoned");
                                let prev = (vt.cols(), vt.rows());
                                if prev != (state.cols, state.rows) {
                                    vt.resize(state.cols, state.rows);
                                    true
                                } else {
                                    false
                                }
                            };
                            if resized {
                                viewing_scrollback = false;
                                view_offset_zeroed = true;
                                coalescer.note_resize(Instant::now());
                                if !output_since_resize_ask {
                                    text_at_resize = current_text_weight(
                                        cells_active,
                                        &working_screen,
                                        &vt_mutex,
                                    );
                                }
                            }
                        }

                        osc_title.clone_from(&state.title);
                        pwd = (!state.pwd.is_empty()).then(|| state.pwd.clone());
                        mouse_sgr = state.modes.mouse_sgr;
                        state_modes = Some(state.modes);
                        current_role = state.you.role;
                        current_owner = state.owner.clone();
                        current_writer = state.last_writer.clone();
                        transient_own = state.you.role == Role::Own && state.you.transient;
                        current_suspended = state.you.suspended;
                        if !effective_visible {
                            saw_unsuspended_state_while_hidden = !state.you.suspended;
                        }

                        // Post-unsuspend authority rule (`rmuxai-lead` note): once the
                        // authoritative `EVENT state` with `you.suspended == false` lands, clear
                        // `awaiting_unsuspend_state` and apply all transitions strictly from it.
                        if awaiting_unsuspend_state && !state.you.suspended {
                            awaiting_unsuspend_state = false;
                            shared
                                .awaiting_unsuspend_state
                                .store(false, Ordering::Release);
                        }

                        // Ownership-recovery state machine (7 reset points for transient lease +
                        // durable-owner wake reclaim).
                        // Reset point (4): generation mismatch clears any stale lease.
                        if state.generation > 0
                            && last_transient_lease
                                .as_ref()
                                .is_some_and(|l| l.generation != state.generation)
                        {
                            last_transient_lease = None;
                        }

                        match (state.you.role, state.you.transient) {
                            (Role::Own, true) => {
                                was_durable_owner = false;
                                recall_sent_for_conn = false;
                                // A lease the caller holds is its own to keep or let go:
                                // never cached for a recall.
                                if let Some(token) = state
                                    .you
                                    .lease
                                    .as_ref()
                                    .filter(|_| !shared.caller_lease.load(Ordering::Acquire))
                                {
                                    last_transient_lease = Some(CachedLease {
                                        generation: state.generation,
                                        lease: token.clone(),
                                        size: (state.cols > 0 && state.rows > 0)
                                            .then_some((state.cols, state.rows)),
                                    });
                                }
                            }
                            (Role::Own, false) => {
                                // Reset point (1): durable Own clears transient lease.
                                last_transient_lease = None;
                                was_durable_owner = true;
                                reclaim_sent_for_conn = false;
                            }
                            (Role::Watch, _) => {
                                // Reset point (1): Watch clears both transient and durable flags.
                                last_transient_lease = None;
                                was_durable_owner = false;
                            }
                            (Role::Attach, _) => {
                                if saw_state_this_conn {
                                    // Reset point (2): live preemption while connected (or while
                                    // suspended -> unsuspended) by another conn clears both flags.
                                    if state
                                        .owner
                                        .as_ref()
                                        .is_some_and(|o| o.conn != state.you.conn)
                                    {
                                        last_transient_lease = None;
                                        was_durable_owner = false;
                                    }
                                    if matches!(
                                        state.reason,
                                        Some(StateReason::Release | StateReason::Upgrade)
                                    ) {
                                        last_transient_lease = None;
                                        if state.reason == Some(StateReason::Release) {
                                            was_durable_owner = false;
                                        }
                                    }
                                } else {
                                    // First `EVENT state` on a fresh/reconnected connection:
                                    // - For durable owner: if another device took while offline,
                                    //   clear `was_durable_owner` and never steal.
                                    if state.owner.is_some() {
                                        was_durable_owner = false;
                                    }
                                    // - For transient lease: keep `last_transient_lease` even if
                                    //   `prior_owner` was reinstated on EOF, UNLESS `!visible`
                                    //   on wake (reset point 7).
                                    if !effective_visible {
                                        last_transient_lease = None;
                                    }
                                }
                            }
                        }

                        saw_state_this_conn = true;
                        latest_state_event = Some(*state);
                        meta_dirty = true;
                        coalescer.mark_dirty();
                    }
                    Event::Output { bytes, .. } => {
                        if !conn_state.is_live() {
                            continue;
                        }
                        if cells_active {
                            // Raw bytes on a cells session: the handle was resubscribed raw.
                            cells_active = false;
                            cells_state.reset();
                            cells_fill.take();
                        }
                        crate::trace::note(&session_id, || crate::trace::describe_output(&bytes));
                        parsed_this_batch += bytes.len() as u64;
                        let in_frame_before = vt_mutex
                            .lock()
                            .expect("vt mutex poisoned")
                            .synchronized_output();
                        for slice in bytes.chunks(policy.feed_quantum_bytes.max(1024)) {
                            let mut vt = vt_mutex.lock().expect("vt mutex poisoned");
                            feed_vt_slice(&mut vt, slice, &mut vt_errors_since_publish, &shared);
                        }
                        if effective_visible {
                            coalescer.note_output(Instant::now());
                        }
                        output_since_resize_ask = true;
                        clear_opens_frame(
                            &bytes,
                            in_frame_before,
                            &mut uses_sync_frames,
                            &mut clear_awaits_frame,
                        );
                    }
                    Event::Repaint {
                        cols,
                        rows,
                        view,
                        bytes,
                        ..
                    } => {
                        let may_paint = pending_live.is_some() || conn_state.is_live();
                        if !may_paint {
                            continue;
                        }
                        crate::trace::note(&session_id, || {
                            format!("repaint {cols}x{rows} view={view} {}B", bytes.len())
                        });
                        if cells_active {
                            // A downgrade reconnect resubscribed this handle raw.
                            cells_active = false;
                            cells_state.reset();
                            cells_fill.take();
                        }
                        parsed_this_batch += bytes.len() as u64;
                        {
                            let mut vt = vt_mutex.lock().expect("vt mutex poisoned");
                            *vt = Vt::new(cols, rows, &theme);
                            for slice in bytes.chunks(policy.feed_quantum_bytes.max(1024)) {
                                feed_vt_slice(
                                    &mut vt,
                                    slice,
                                    &mut vt_errors_since_publish,
                                    &shared,
                                );
                            }
                        }
                        if let Some((instance, generation)) = pending_live.take() {
                            shared.pending_live.store(false, Ordering::Release);
                            conn_state = PanelConnState::Live {
                                instance,
                                generation,
                            };
                            meta_dirty = true;
                        }
                        prev_vt_title.clear();
                        clear_awaits_frame = false;
                        screen_cleared = false;
                        cleared_for_delta = false;
                        if viewing_scrollback != view {
                            viewing_scrollback = view;
                            meta_dirty = true;
                        }
                        if !view {
                            view_offset_zeroed = true;
                            meta_dirty = true;
                            grow_repaint_due = None;
                        }
                        if !state_events_active {
                            synth_dirty = true;
                        }
                        coalescer.mark_immediate();
                    }
                    Event::Cells { payload, .. } => {
                        let may_paint = pending_live.is_some() || conn_state.is_live();
                        if !may_paint {
                            continue;
                        }
                        shared.cells_frames.fetch_add(1, Ordering::Relaxed);
                        shared
                            .cells_wire_bytes
                            .fetch_add(payload.len() as u64, Ordering::Relaxed);
                        if !cells_active {
                            cells_active = true;
                            cells_state.reset();
                        }
                        let frame = match cells_state.decode(&session_id, &payload) {
                            Ok(frame) => frame,
                            Err(step) => {
                                match step {
                                    CellsStep::RequestRepaint => {
                                        if let Some(hub) = hub_weak.upgrade() {
                                            hub.send_async(AsyncCmd::Repaint {
                                                handle,
                                                id: session_id.clone(),
                                                shared: Arc::clone(&shared),
                                                inbox: Some(Arc::clone(&inbox)),
                                            });
                                        }
                                    }
                                    CellsStep::DecodeFailed(msg) => {
                                        last_error = Some(("cells_decode".to_owned(), msg));
                                        meta_dirty = true;
                                        coalescer.mark_immediate();
                                    }
                                    CellsStep::Dropped | CellsStep::Applied(_) => {}
                                }
                                continue;
                            }
                        };
                        let full = frame.header.is_full();
                        if !full && !conn_state.is_live() {
                            continue;
                        }
                        crate::trace::note(&session_id, || {
                            format!(
                                "cells {}x{} full={full} view={} rows={} {}B",
                                frame.header.cols,
                                frame.header.rows,
                                frame.header.is_view(),
                                frame.rows.len(),
                                payload.len()
                            )
                        });
                        // A FULL is a lifecycle boundary (published at once, like a `REPAINT`)
                        // when it ends a reconnect, a resync or the first subscribe, enters,
                        // moves or leaves scrollback, or changes the size. A daemon also sends
                        // FULL mid-stream (its grid went fully dirty): that coalesces like a
                        // delta.
                        let resync_full = full
                            && (cells_state.last_frame_id.is_none() || cells_state.awaiting_resync);
                        // DECSET 2026 Option A: a non-sync frame that empties a non-empty
                        // screen opens a held frame, as a clear outside a sync frame does for
                        // `raw`. Single-burst `?2026h...redraw...?2026l` frames arrive with
                        // `SYNC_ACTIVE = 0` and visible text, releasing the hold immediately.
                        let prev_sync = cells_state.sync_active;
                        let next_sync = frame.header.is_sync_active();
                        let watch_clear = uses_sync_frames && !prev_sync && !next_sync;
                        let prev_has_text = watch_clear
                            && !clear_awaits_frame
                            && screen_text::has_visible_text(&working_screen);
                        let applied =
                            match cells_state.apply(&session_id, frame, &mut working_screen) {
                                CellsStep::Applied(applied) => applied,
                                CellsStep::Dropped => continue,
                                CellsStep::RequestRepaint => {
                                    if let Some(hub) = hub_weak.upgrade() {
                                        hub.send_async(AsyncCmd::Repaint {
                                            handle,
                                            id: session_id.clone(),
                                            shared: Arc::clone(&shared),
                                            inbox: Some(Arc::clone(&inbox)),
                                        });
                                    }
                                    continue;
                                }
                                CellsStep::DecodeFailed(msg) => {
                                    last_error = Some(("cells_decode".to_owned(), msg));
                                    meta_dirty = true;
                                    coalescer.mark_immediate();
                                    continue;
                                }
                            };
                        if last_error
                            .as_ref()
                            .is_some_and(|(code, _)| code == "cells_decode")
                        {
                            last_error = None;
                            meta_dirty = true;
                        }
                        match cells_state.last_cells_seq {
                            None => {
                                parsed_this_batch += payload.len() as u64;
                                cells_state.last_cells_seq = Some(applied.seq);
                            }
                            Some(prev) if !applied.view => {
                                parsed_this_batch += applied.seq.saturating_sub(prev);
                                cells_state.last_cells_seq = Some(applied.seq);
                            }
                            Some(_) => {}
                        }
                        if applied.changed || applied.fill.resized {
                            cells_fill.merge(
                                &applied.fill,
                                working_screen.cols,
                                working_screen.rows,
                            );
                            cells_changed = true;
                        }
                        let lifecycle = full
                            && (resync_full
                                || pending_live.is_some()
                                || applied.view
                                || viewing_scrollback
                                || applied.fill.resized);
                        let need_next_text = !next_sync
                            && !prev_sync
                            && !lifecycle
                            && (clear_awaits_frame || (watch_clear && prev_has_text));
                        let next_has_text =
                            need_next_text && screen_text::has_visible_text(&working_screen);
                        step_cells_clear_hold(
                            prev_sync,
                            next_sync,
                            lifecycle,
                            prev_has_text,
                            next_has_text,
                            &mut uses_sync_frames,
                            &mut clear_awaits_frame,
                        );
                        if lifecycle {
                            if let Some((instance, generation)) = pending_live.take() {
                                shared.pending_live.store(false, Ordering::Release);
                                conn_state = PanelConnState::Live {
                                    instance,
                                    generation,
                                };
                                meta_dirty = true;
                            }
                            if !next_sync {
                                clear_awaits_frame = false;
                            }
                            screen_cleared = false;
                            cleared_for_delta = false;
                            if viewing_scrollback != applied.view {
                                viewing_scrollback = applied.view;
                                meta_dirty = true;
                            }
                            if !applied.view {
                                view_offset_zeroed = true;
                                meta_dirty = true;
                                grow_repaint_due = None;
                            }
                            if !state_events_active {
                                synth_dirty = true;
                            }
                            coalescer.mark_immediate();
                        } else {
                            if effective_visible {
                                coalescer.note_output(Instant::now());
                            }
                            output_since_resize_ask = true;
                        }
                    }
                    Event::Size { cols, rows, .. } => {
                        if state_events_active {
                            continue;
                        }
                        crate::trace::note(&session_id, || format!("size {cols}x{rows}"));
                        let (grew_primary, on_alt) = {
                            let mut vt = vt_mutex.lock().expect("vt mutex poisoned");
                            let prev_cols = vt.cols();
                            let prev_rows = vt.rows();
                            let alt = vt.modes().alt_screen;
                            vt.resize(cols, rows);
                            (!alt && (cols > prev_cols || rows > prev_rows), alt)
                        };
                        viewing_scrollback = false;
                        view_offset_zeroed = true;
                        meta_dirty = true;
                        synth_dirty = true;
                        coalescer.note_resize(Instant::now());
                        if !output_since_resize_ask {
                            text_at_resize =
                                current_text_weight(cells_active, &working_screen, &vt_mutex);
                        }
                        let daemon_repaints = hub_weak.upgrade().is_some_and(|hub| {
                            daemon_repaints_after_grow(hub.termd_handle().welcome().proto)
                        });
                        if on_alt || daemon_repaints {
                            grow_repaint_due = None;
                        } else if grew_primary || grow_repaint_due.is_some() {
                            if policy.grow_repaint_settle.is_zero() {
                                grow_repaint_due = None;
                                if let Some(hub) = hub_weak.upgrade() {
                                    hub.send_async(AsyncCmd::Repaint {
                                        handle,
                                        id: session_id.clone(),
                                        shared: Arc::clone(&shared),
                                        inbox: None,
                                    });
                                }
                            } else {
                                grow_repaint_due =
                                    Some(Instant::now() + policy.grow_repaint_settle);
                            }
                        }
                    }
                    Event::Title { title, .. } => {
                        if state_events_active {
                            continue;
                        }
                        if osc_title != title {
                            osc_title = title;
                            meta_dirty = true;
                            synth_dirty = true;
                            coalescer.mark_dirty();
                        }
                    }
                    Event::Modes {
                        alt,
                        mouse,
                        mouse_sgr: sgr,
                        bracketed_paste,
                        app_cursor,
                        focus,
                        ..
                    } => {
                        if state_events_active {
                            continue;
                        }
                        let next_modes = WireModes {
                            alt,
                            mouse,
                            mouse_sgr: sgr,
                            bracketed_paste,
                            app_cursor,
                            focus,
                            mouse_tracking: None,
                            mouse_format: None,
                            kitty_keyboard: None,
                        };
                        if mouse_sgr != sgr || state_modes != Some(next_modes) {
                            mouse_sgr = sgr;
                            state_modes = Some(next_modes);
                            meta_dirty = true;
                            synth_dirty = true;
                            coalescer.mark_dirty();
                        }
                    }
                    Event::Bell { .. } => {
                        bell_delta += 1;
                        meta_dirty = true;
                        coalescer.mark_dirty();
                    }
                    Event::Pwd { pwd: next_pwd, .. } => {
                        if state_events_active {
                            continue;
                        }
                        if pwd.as_deref() != Some(next_pwd.as_str()) {
                            pwd = Some(next_pwd);
                            meta_dirty = true;
                            synth_dirty = true;
                            coalescer.mark_dirty();
                        }
                    }
                    Event::Role { role, .. } => {
                        if state_events_active {
                            continue;
                        }
                        current_role = role;
                        if role != Role::Own {
                            transient_own = false;
                            last_transient_lease = None;
                        }
                        meta_dirty = true;
                        synth_dirty = true;
                        coalescer.mark_immediate();
                    }
                    Event::Owner { owner, .. } => {
                        if state_events_active {
                            continue;
                        }
                        current_owner = owner;
                        meta_dirty = true;
                        synth_dirty = true;
                        coalescer.mark_dirty();
                    }
                    Event::Writer { writer, .. } => {
                        if state_events_active {
                            continue;
                        }
                        current_writer = writer;
                        meta_dirty = true;
                        synth_dirty = true;
                        coalescer.mark_dirty();
                    }
                    Event::Lagged { .. } => {
                        crate::trace::note(&session_id, || "lagged".to_string());
                        if cells_active {
                            cells_state.on_lagged();
                        }
                    }
                    Event::Exit {
                        code, signal, seq, ..
                    } => {
                        exit_info = Some(ExitInfo { code, signal, seq });
                        meta_dirty = true;
                        coalescer.mark_immediate();
                    }
                    Event::Closed { ended, .. } => {
                        closed = true;
                        deferred_unsuspend_resize = None;
                        pending_live = None;
                        shared.pending_live.store(false, Ordering::Release);
                        awaiting_unsuspend_state = false;
                        saw_unsuspended_state_while_hidden = false;
                        shared
                            .awaiting_unsuspend_state
                            .store(false, Ordering::Release);
                        current_owner = None;
                        current_writer = None;
                        // Reset point (6): `no_terminal` / `EVENT closed` clears ownership recovery.
                        last_transient_lease = None;
                        was_durable_owner = false;
                        transient_own = false;

                        if !conn_state.is_ended() {
                            if let Some(ended_info) = ended {
                                let panel_exit = ended_info.exit.map(|e| PanelExitInfo {
                                    code: e.code,
                                    signal: e.signal,
                                });
                                if exit_info.is_none() {
                                    if let Some(ref ex) = panel_exit {
                                        exit_info = Some(ExitInfo {
                                            code: ex.code,
                                            signal: ex.signal.clone(),
                                            seq: 0,
                                        });
                                    }
                                }
                                conn_state = PanelConnState::Ended {
                                    exit: panel_exit,
                                    ended_at_ms: Some(ended_info.at_ms),
                                    ended_at_approx: false,
                                    dismissible: true,
                                };
                                clear_session_on_leave_live(
                                    &vt_mutex,
                                    &mut working_screen,
                                    &theme,
                                    &mut clear_awaits_frame,
                                    &mut grow_repaint_due,
                                    &mut viewing_scrollback,
                                    &mut view_offset_zeroed,
                                    &mut screen_cleared,
                                    &mut cleared_for_delta,
                                    &mut cells_state,
                                    &mut cells_fill,
                                    &mut cells_changed,
                                );
                            } else {
                                let dismissible =
                                    shared.dismissible_on_close.load(Ordering::Acquire);
                                conn_state = PanelConnState::Ended {
                                    exit: exit_info.as_ref().map(|e| PanelExitInfo {
                                        code: e.code,
                                        signal: e.signal.clone(),
                                    }),
                                    ended_at_ms: Some(epoch_now_ms()),
                                    ended_at_approx: false,
                                    dismissible,
                                };
                                if dismissible {
                                    clear_session_on_leave_live(
                                        &vt_mutex,
                                        &mut working_screen,
                                        &theme,
                                        &mut clear_awaits_frame,
                                        &mut grow_repaint_due,
                                        &mut viewing_scrollback,
                                        &mut view_offset_zeroed,
                                        &mut screen_cleared,
                                        &mut cleared_for_delta,
                                        &mut cells_state,
                                        &mut cells_fill,
                                        &mut cells_changed,
                                    );
                                }
                            }
                        }
                        meta_dirty = true;
                        coalescer.mark_immediate();
                    }
                    Event::TermError { code, message, .. } => {
                        last_error = Some((code, message));
                        meta_dirty = true;
                        coalescer.mark_dirty();
                    }
                    Event::Reconnecting { .. } => {
                        if !conn_state.is_ended() {
                            deferred_unsuspend_resize = None;
                            pending_live = None;
                            shared.pending_live.store(false, Ordering::Release);
                            saw_state_this_conn = false;
                            saw_unsuspended_state_while_hidden = false;
                            recall_sent_for_conn = false;
                            reclaim_sent_for_conn = false;
                            current_owner = None;
                            current_writer = None;
                            conn_state = PanelConnState::Reconnecting {
                                reason: ReconnectReason::TermdRestart,
                                host: None,
                            };
                            clear_session_on_leave_live(
                                &vt_mutex,
                                &mut working_screen,
                                &theme,
                                &mut clear_awaits_frame,
                                &mut grow_repaint_due,
                                &mut viewing_scrollback,
                                &mut view_offset_zeroed,
                                &mut screen_cleared,
                                &mut cleared_for_delta,
                                &mut cells_state,
                                &mut cells_fill,
                                &mut cells_changed,
                            );
                            meta_dirty = true;
                            coalescer.mark_immediate();
                        }
                    }
                    Event::Reconnected {
                        instance,
                        generation,
                        ..
                    } => {
                        if !conn_state.is_ended() {
                            let gen = generation.unwrap_or(0);
                            if gen > 0
                                && last_transient_lease
                                    .as_ref()
                                    .is_some_and(|l| l.generation != gen)
                            {
                                last_transient_lease = None;
                                transient_own = false;
                                meta_dirty = true;
                            }
                            pending_live = Some((instance.unwrap_or_default(), gen));
                            shared.pending_live.store(true, Ordering::Release);
                        }
                    }
                    Event::Disconnected { code, message, .. } if !conn_state.is_ended() => {
                        deferred_unsuspend_resize = None;
                        pending_live = None;
                        shared.pending_live.store(false, Ordering::Release);
                        awaiting_unsuspend_state = false;
                        saw_unsuspended_state_while_hidden = false;
                        shared
                            .awaiting_unsuspend_state
                            .store(false, Ordering::Release);
                        current_owner = None;
                        current_writer = None;
                        // Reset point (6): permanent disconnect (`Lost`/`Ended`) clears
                        // ownership recovery unless the parent `Sessions` is riding a bus/host
                        // link outage (`host_offline`, `not_ready`, `bus_down`).
                        let recoverable_bus_link = matches!(
                            code.as_deref(),
                            Some(code::HOST_OFFLINE | code::NOT_READY | code::BUS_DOWN)
                        );
                        if !recoverable_bus_link {
                            last_transient_lease = None;
                            was_durable_owner = false;
                            transient_own = false;
                        }
                        conn_state = match code.as_deref() {
                            Some(code::BRAIN_FAILED) => PanelConnState::Lost {
                                reason: LostReason::BrainFailed,
                                host: None,
                                detail: message,
                            },
                            Some(code::NAMESPACE_RESET) => PanelConnState::Lost {
                                reason: LostReason::NamespaceReset,
                                host: None,
                                detail: message,
                            },
                            Some(code::EXITING) => PanelConnState::Ended {
                                exit: exit_info.as_ref().map(|e| PanelExitInfo {
                                    code: e.code,
                                    signal: e.signal.clone(),
                                }),
                                ended_at_ms: Some(epoch_now_ms()),
                                ended_at_approx: false,
                                dismissible: false,
                            },
                            Some(code::TIMEOUT) => PanelConnState::Lost {
                                reason: LostReason::Timeout,
                                host: None,
                                detail: message,
                            },
                            Some(code::UNAVAILABLE | code::NO_HOST) => PanelConnState::Lost {
                                reason: LostReason::HostUnreachable,
                                host: None,
                                detail: message,
                            },
                            Some(code::REFUSED | code::NOT_FOUND) => PanelConnState::Lost {
                                reason: LostReason::Refused,
                                host: None,
                                detail: message,
                            },
                            Some(code::HOST_OFFLINE | code::NOT_READY) => {
                                PanelConnState::Reconnecting {
                                    reason: ReconnectReason::HostOffline,
                                    host: None,
                                }
                            }
                            Some(code::BUS_DOWN) => PanelConnState::Reconnecting {
                                reason: ReconnectReason::BusDropped,
                                host: None,
                            },
                            _ => PanelConnState::Lost {
                                reason: LostReason::HolderLost,
                                host: None,
                                detail: message,
                            },
                        };
                        clear_session_on_leave_live(
                            &vt_mutex,
                            &mut working_screen,
                            &theme,
                            &mut clear_awaits_frame,
                            &mut grow_repaint_due,
                            &mut viewing_scrollback,
                            &mut view_offset_zeroed,
                            &mut screen_cleared,
                            &mut cleared_for_delta,
                            &mut cells_state,
                            &mut cells_fill,
                            &mut cells_changed,
                        );
                        meta_dirty = true;
                        coalescer.mark_immediate();
                    }
                    _ => {}
                }
            }
            if parsed_this_batch > 0 {
                shared
                    .bytes_parsed
                    .fetch_add(parsed_this_batch, Ordering::Relaxed);
            }
        }

        if clear_release_this_iter {
            // Reset point (3): explicit release clears transient recall and durable reclaim even
            // if a pre-release `EVENT state` was still queued in `inbox` when release ran.
            if last_transient_lease.take().is_some() || was_durable_owner || transient_own {
                was_durable_owner = false;
                transient_own = false;
                meta_dirty = true;
                coalescer.mark_immediate();
            }
        }
        if recall_refused_this_iter {
            // Reset point (5): any take(recall) refusal clears cached lease immediately.
            if last_transient_lease.take().is_some() || transient_own {
                transient_own = false;
                meta_dirty = true;
                coalescer.mark_immediate();
            }
        }
        if durable_reclaim_refused_this_iter && was_durable_owner {
            was_durable_owner = false;
            meta_dirty = true;
            coalescer.mark_immediate();
        }

        // 2. Sole ownership-recovery controller (runs ONLY once `Live`, `!awaiting_unsuspend_state`,
        //    `saw_state_this_conn`, and all queued wire events have drained).
        if let PanelConnState::Live { generation, .. } = &conn_state {
            if !inbox.has_queued_items() && !awaiting_unsuspend_state {
                // Flush any user resize queued during the brief `awaiting_unsuspend_state`
                // window using the fresh post-unsuspend role/owner (never silently dropping it).
                if effective_visible && !closed && exit_info.is_none() {
                    if let Some((cols, rows, take_first)) = deferred_unsuspend_resize.take() {
                        if current_role == Role::Own || take_first {
                            shared.resize_asked.store(true, Ordering::Release);
                            if let Some(hub) = hub_weak.upgrade() {
                                hub.send_async(AsyncCmd::Resize {
                                    handle,
                                    id: session_id.clone(),
                                    cols,
                                    rows,
                                    take_first,
                                    shared: Arc::clone(&shared),
                                    wake: hub.wake_fn(),
                                });
                            }
                        } else {
                            // Demoted while hidden: push a refusal so `wall-core` snaps the
                            // preview box back and offers ownership confirmation cleanly.
                            if let Ok(mut guard) = shared.published.lock() {
                                guard.pending_take_refusals.push(TakeRefusal {
                                    code: code::NOT_OWNER.to_owned(),
                                    message: "only the owner resizes; use take".to_owned(),
                                    owner: current_owner.clone(),
                                });
                            }
                            shared.has_news.store(true, Ordering::Release);
                            wake();
                        }
                    }
                }
                if !effective_visible {
                    if last_transient_lease.take().is_some() {
                        transient_own = false;
                        meta_dirty = true;
                        coalescer.mark_immediate();
                    }
                } else if current_role == Role::Attach && saw_state_this_conn {
                    if let Some(lease) = last_transient_lease.clone() {
                        if !recall_sent_for_conn {
                            if *generation > 0 && lease.generation == *generation {
                                recall_sent_for_conn = true;
                                if let Some(hub) = hub_weak.upgrade() {
                                    if hub.termd_handle().welcome().has_feature("lease_recall") {
                                        hub.send_async(AsyncCmd::Take {
                                            handle,
                                            id: session_id.clone(),
                                            opts: TakeOptions {
                                                size: lease.size,
                                                if_vacant: true,
                                                transient: true,
                                                lease: Some(lease.lease),
                                                recall: true,
                                            },
                                            silent_refusal: true,
                                            reclaim_durable: false,
                                            shared: Arc::clone(&shared),
                                            inbox: Arc::clone(&inbox),
                                            wake: hub.wake_fn(),
                                        });
                                    } else {
                                        last_transient_lease = None;
                                        meta_dirty = true;
                                        coalescer.mark_immediate();
                                    }
                                }
                            } else {
                                last_transient_lease = None;
                                meta_dirty = true;
                                coalescer.mark_immediate();
                            }
                        }
                    } else if was_durable_owner && !reclaim_sent_for_conn {
                        if current_owner.is_none() {
                            reclaim_sent_for_conn = true;
                            if let Some(hub) = hub_weak.upgrade() {
                                hub.send_async(AsyncCmd::Take {
                                    handle,
                                    id: session_id.clone(),
                                    opts: TakeOptions {
                                        size: None,
                                        if_vacant: true,
                                        transient: false,
                                        lease: None,
                                        recall: false,
                                    },
                                    silent_refusal: true,
                                    reclaim_durable: true,
                                    shared: Arc::clone(&shared),
                                    inbox: Arc::clone(&inbox),
                                    wake: hub.wake_fn(),
                                });
                            }
                        } else {
                            was_durable_owner = false;
                            meta_dirty = true;
                            coalescer.mark_immediate();
                        }
                    }
                }
            }
        }

        if let Some(due) = grow_repaint_due {
            if Instant::now() >= due {
                grow_repaint_due = None;
                if alive && !closed && exit_info.is_none() && conn_state.is_live() {
                    if let Some(hub) = hub_weak.upgrade() {
                        hub.send_async(AsyncCmd::Repaint {
                            handle,
                            id: session_id.clone(),
                            shared: Arc::clone(&shared),
                            inbox: None,
                        });
                    }
                }
            }
        }

        let sync_active = if cells_active {
            cells_state.sync_active
        } else {
            vt_mutex
                .lock()
                .expect("vt mutex poisoned")
                .synchronized_output()
        };

        let now = Instant::now();
        let decision = coalescer.poll(
            now,
            (sync_active || clear_awaits_frame)
                && !closed
                && exit_info.is_none()
                && conn_state.is_live(),
        );
        let decision = match (decision, coalescer.resize_hold_until(now)) {
            (PublishDecision::PublishNow, Some(until))
                if text_at_resize > 0
                    && !closed
                    && exit_info.is_none()
                    && conn_state.is_live()
                    && current_text_weight(cells_active, &working_screen, &vt_mutex) * 5
                        < text_at_resize * 2 =>
            {
                PublishDecision::WaitUntil(until.min(now + policy.interval))
            }
            (d, _) => d,
        };
        if view_offset_zeroed {
            view_offset_zeroed = false;
            if scrollback_offset != 0 {
                scrollback_offset = 0;
                meta_dirty = true;
            }
        }

        let publish_suppressed = shared.suppress_publish.load(Ordering::Acquire)
            || hub_weak.upgrade().is_none_or(|h| h.is_closing());
        if publish_suppressed {
            return;
        }

        let daemon_proto_1_11 = cells_active
            || hub_weak
                .upgrade()
                .is_some_and(|h| daemon_speaks_1_11(h.termd_handle().welcome().proto));

        match decision {
            PublishDecision::PublishNow => {
                publish_snapshot(
                    &vt_mutex,
                    &mut working_screen,
                    &mut fill_scratch,
                    cells_active.then_some((&mut cells_fill, &mut cells_changed, sync_active)),
                    daemon_proto_1_11,
                    &shared,
                    state_events_active,
                    &mut seen_cursor,
                    &mut latest_state_event,
                    &mut synthetic_ver,
                    &mut synth_dirty,
                    created_at,
                    &mut osc_title,
                    &mut prev_vt_title,
                    &pwd,
                    mouse_sgr,
                    state_modes,
                    viewing_scrollback,
                    scrollback_offset,
                    scrollback_max,
                    &mut bell_delta,
                    &mut vt_errors_since_publish,
                    current_role,
                    &current_owner,
                    &current_writer,
                    transient_own,
                    &last_transient_lease,
                    was_durable_owner,
                    current_suspended,
                    &conn_state,
                    effective_visible,
                    screen_cleared,
                    &mut cleared_for_delta,
                    &exit_info,
                    closed,
                    &last_error,
                    &mut meta_dirty,
                    wake.as_ref(),
                );
                if coalescer.sync_timed_out(now) {
                    release_clear_hold_on_safety_timeout(
                        sync_active,
                        &mut uses_sync_frames,
                        &mut clear_awaits_frame,
                    );
                }
                coalescer.record_published(Instant::now());
            }
            PublishDecision::WaitUntil(deadline) => {
                if !alive {
                    if !shared.suppress_publish.load(Ordering::Acquire)
                        && hub_weak.upgrade().is_some_and(|h| !h.is_closing())
                    {
                        publish_snapshot(
                            &vt_mutex,
                            &mut working_screen,
                            &mut fill_scratch,
                            cells_active.then_some((
                                &mut cells_fill,
                                &mut cells_changed,
                                sync_active,
                            )),
                            daemon_proto_1_11,
                            &shared,
                            state_events_active,
                            &mut seen_cursor,
                            &mut latest_state_event,
                            &mut synthetic_ver,
                            &mut synth_dirty,
                            created_at,
                            &mut osc_title,
                            &mut prev_vt_title,
                            &pwd,
                            mouse_sgr,
                            state_modes,
                            viewing_scrollback,
                            scrollback_offset,
                            scrollback_max,
                            &mut bell_delta,
                            &mut vt_errors_since_publish,
                            current_role,
                            &current_owner,
                            &current_writer,
                            transient_own,
                            &last_transient_lease,
                            was_durable_owner,
                            current_suspended,
                            &conn_state,
                            effective_visible,
                            screen_cleared,
                            &mut cleared_for_delta,
                            &exit_info,
                            closed,
                            &last_error,
                            &mut meta_dirty,
                            wake.as_ref(),
                        );
                    }
                    return;
                }
                let wake_at = grow_repaint_due.map_or(deadline, |g| deadline.min(g));
                let _ = inbox.wait_for_activity(Some(wake_at));
                continue;
            }
            PublishDecision::Idle => {
                if !alive || closed {
                    return;
                }
                if !inbox.wait_for_activity(grow_repaint_due) {
                    return;
                }
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "clears worker-local VT, CELLS mirror and screen state in place when leaving Live"
)]
fn clear_session_on_leave_live(
    vt_mutex: &Arc<Mutex<Vt>>,
    working_screen: &mut Screen,
    theme: &Theme,
    clear_awaits_frame: &mut bool,
    grow_repaint_due: &mut Option<Instant>,
    viewing_scrollback: &mut bool,
    view_offset_zeroed: &mut bool,
    screen_cleared: &mut bool,
    cleared_for_delta: &mut bool,
    cells_state: &mut CellsState,
    cells_fill: &mut PendingFillDelta,
    cells_changed: &mut bool,
) {
    cells_state.reset();
    cells_fill.take();
    *cells_changed = false;
    {
        let mut vt = vt_mutex.lock().expect("vt mutex poisoned");
        let cols = vt.cols().max(1);
        let rows = vt.rows().max(1);
        *vt = Vt::new(cols, rows, theme);
    }
    clear_screen_cells(working_screen);
    *clear_awaits_frame = false;
    *grow_repaint_due = None;
    *viewing_scrollback = false;
    *view_offset_zeroed = true;
    *screen_cleared = true;
    *cleared_for_delta = true;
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

fn clear_opens_frame(bytes: &[u8], mut in_frame: bool, uses_sync: &mut bool, awaiting: &mut bool) {
    const BEGIN: &[u8] = b"\x1b[?2026h";
    const END: &[u8] = b"\x1b[?2026l";
    const CLEAR: &[u8] = b"\x1b[2J";
    if in_frame {
        *uses_sync = true;
    }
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
            i = pos + BEGIN.len();
        } else if tail.starts_with(END) {
            in_frame = false;
            *awaiting = false;
            i = pos + END.len();
        } else if tail.starts_with(CLEAR) {
            if *uses_sync && !in_frame {
                *awaiting = true;
            }
            i = pos + CLEAR.len();
        } else {
            i = pos + 1;
        }
    }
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

#[expect(
    clippy::too_many_arguments,
    reason = "borrows worker local state cleanly without allocating an intermediate struct per frame"
)]
fn publish_snapshot(
    vt_mutex: &Arc<Mutex<Vt>>,
    working_screen: &mut Screen,
    fill_scratch: &mut PendingFillDelta,
    cells: Option<(&mut PendingFillDelta, &mut bool, bool)>,
    daemon_proto_1_11: bool,
    shared: &Arc<SessionShared>,
    state_events_active: bool,
    seen_cursor: &mut Option<StateCursor>,
    latest_state_event: &mut Option<StateEvent>,
    synthetic_ver: &mut u64,
    synth_dirty: &mut bool,
    created_at: Option<u64>,
    osc_title: &mut String,
    prev_vt_title: &mut String,
    pwd: &Option<String>,
    mouse_sgr: bool,
    state_modes: Option<WireModes>,
    viewing_scrollback: bool,
    scrollback_offset: u64,
    scrollback_max: u64,
    bell_delta: &mut u64,
    vt_errors_since_publish: &mut u64,
    current_role: Role,
    current_owner: &Option<OwnerInfo>,
    current_writer: &Option<WriterInfo>,
    transient_own: bool,
    last_transient_lease: &Option<CachedLease>,
    was_durable_owner: bool,
    current_suspended: bool,
    conn_state: &PanelConnState,
    visible: bool,
    screen_cleared: bool,
    cleared_for_delta: &mut bool,
    exit_info: &Option<ExitInfo>,
    closed: bool,
    last_error: &Option<(String, String)>,
    meta_dirty: &mut bool,
    wake: &(dyn Fn() + Send + Sync),
) {
    fill_scratch.has_fill = false;
    let parsed_snapshot = shared.bytes_parsed.load(Ordering::Relaxed);
    let publish_screen = visible || screen_cleared;
    let cells_sync_active = cells.as_ref().map(|(_, _, s)| *s);
    let (mut screen_changed, cursor_color) = if !publish_screen {
        (false, None)
    } else if let (false, Some((cells_fill, cells_changed, sync_active))) = (screen_cleared, cells)
    {
        // Cells session: the worker already applied every frame to `working_screen`; only the
        // modes and title (from `EVENT state` and `SYNC_ACTIVE`) are written here. No `Vt`.
        let mut changed = std::mem::take(cells_changed);
        let next_modes = cells_screen_modes(state_modes, sync_active);
        let mut meta_changed = false;
        if working_screen.modes != next_modes {
            working_screen.modes = next_modes;
            meta_changed = true;
        }
        if working_screen.title != *osc_title {
            working_screen.title.clone_from(osc_title);
            meta_changed = true;
        }
        if meta_changed {
            working_screen.generation += 1;
            changed = true;
        }
        *vt_errors_since_publish = 0;
        if let Some(delta) = cells_fill.take() {
            fill_scratch.has_fill = true;
            fill_scratch.delta = delta;
        }
        (changed, Some(working_screen.cursor_color))
    } else if !screen_cleared {
        let mut vt = vt_mutex.lock().expect("vt mutex poisoned");
        let changed = vt.fill(working_screen);
        let vt_errors = std::mem::take(vt_errors_since_publish);
        if changed {
            fill_scratch.capture_from_vt(vt.last_fill_delta(), vt_errors);
        } else if vt_errors > 0 {
            fill_scratch.has_fill = true;
            fill_scratch.delta = ScreenFillDelta {
                resized: false,
                scrolled_top: 0,
                within_margins: false,
                rewritten_cols: Vec::new(),
                vt_errors,
            };
        }
        (changed, Some(vt.cursor_color()))
    } else {
        let cleared = std::mem::take(cleared_for_delta);
        let vt_errors = std::mem::take(vt_errors_since_publish);
        if cleared || vt_errors > 0 {
            fill_scratch.has_fill = true;
            fill_scratch.delta = ScreenFillDelta {
                resized: cleared,
                scrolled_top: 0,
                within_margins: false,
                rewritten_cols: Vec::new(),
                vt_errors,
            };
        }
        let cursor_color = vt_mutex.lock().expect("vt mutex poisoned").cursor_color();
        (cleared, Some(cursor_color))
    };

    if publish_screen && !screen_cleared && viewing_scrollback && working_screen.cursor.visible {
        working_screen.cursor.visible = false;
        working_screen.generation += 1;
        screen_changed = true;
    }

    if publish_screen && !screen_cleared && working_screen.title != *prev_vt_title {
        prev_vt_title.clone_from(&working_screen.title);
        if !state_events_active && *osc_title != working_screen.title {
            osc_title.clone_from(&working_screen.title);
            *meta_dirty = true;
            *synth_dirty = true;
        }
    }

    // For legacy pre-1.10 mock servers that do not advertise `state_table`, synthesize a
    // monotonic `StateEvent` from VT/event state so `Sessions::pump` has one uniform `News::State`
    // surface without maintaining legacy diff fields.
    if !state_events_active && (*synth_dirty || (publish_screen && screen_changed)) {
        let effective_modes = state_modes
            .map(wire_modes_to_cell_modes)
            .unwrap_or(working_screen.modes);
        let (inst, gen) = match conn_state {
            PanelConnState::Live {
                instance,
                generation,
            } => (instance.clone(), *generation),
            _ => (String::new(), 0),
        };
        let needs_synth = *synth_dirty
            || latest_state_event.as_ref().is_none_or(|prev| {
                prev.cols != working_screen.cols
                    || prev.rows != working_screen.rows
                    || prev.title != *osc_title
                    || wire_modes_to_cell_modes(prev.modes) != effective_modes
            });
        if needs_synth {
            *synthetic_ver += 1;
            *synth_dirty = false;
            *seen_cursor = Some(StateCursor {
                instance: inst,
                generation: gen,
                ver: *synthetic_ver,
            });
            *latest_state_event = Some(StateEvent {
                ver: *synthetic_ver,
                generation: gen,
                created_at: created_at.unwrap_or(0),
                cols: working_screen.cols,
                rows: working_screen.rows,
                modes: cell_modes_to_wire_modes(effective_modes, mouse_sgr),
                title: osc_title.clone(),
                pwd: pwd.clone().unwrap_or_default(),
                owner: current_owner.clone(),
                last_writer: current_writer.clone(),
                you: StateYou {
                    conn: 0,
                    role: current_role,
                    transient: transient_own,
                    lease: last_transient_lease.as_ref().map(|l| l.lease.clone()),
                    viewport: None,
                    suspended: current_suspended,
                },
                reason: None,
            });
            *meta_dirty = true;
        }
    }

    let mut slot = shared.published.lock().expect("published mutex poisoned");
    let copied = if publish_screen {
        let copied = sync_screen_into(working_screen, osc_title, &mut slot.screen);
        if fill_scratch.has_fill {
            slot.pending_delta.merge(
                &fill_scratch.delta,
                working_screen.cols,
                working_screen.rows,
            );
        }
        copied
    } else {
        false
    };

    let mut metadata_updated = *meta_dirty;
    if slot.meta.state_cursor != *seen_cursor {
        slot.meta.state_cursor.clone_from(seen_cursor);
        metadata_updated = true;
    }
    if slot.meta.state_event != *latest_state_event {
        slot.meta.state_event.clone_from(latest_state_event);
        metadata_updated = true;
    }
    if slot.meta.created_at != created_at {
        slot.meta.created_at = created_at;
        metadata_updated = true;
    }
    let base_modes = if publish_screen {
        slot.screen.modes
    } else {
        slot.meta.modes
    };
    let next_modes = if let Some(sync_active) = cells_sync_active {
        match state_modes {
            Some(wire) => cells_screen_modes(Some(wire), sync_active),
            None => Modes {
                synchronized_output: sync_active,
                ..base_modes
            },
        }
    } else {
        match state_modes {
            Some(wire) => merge_wire_modes_for_proto(base_modes, wire, daemon_proto_1_11),
            None => base_modes,
        }
    };
    if cells_sync_active.is_some() && !publish_screen {
        working_screen.modes = next_modes;
    }
    if daemon_proto_1_11 && slot.screen.modes != next_modes {
        slot.screen.modes = next_modes;
    }
    if slot.meta.modes != next_modes {
        slot.meta.modes = next_modes;
        metadata_updated = true;
    }
    if let Some(cc) = cursor_color {
        if slot.meta.cursor_color != cc {
            slot.meta.cursor_color = cc;
            metadata_updated = true;
        }
    }
    if slot.meta.osc_title != *osc_title {
        slot.meta.osc_title.clone_from(osc_title);
        metadata_updated = true;
    }
    if slot.meta.pwd != *pwd {
        slot.meta.pwd.clone_from(pwd);
        metadata_updated = true;
    }
    if slot.meta.mouse_sgr != mouse_sgr {
        slot.meta.mouse_sgr = mouse_sgr;
        metadata_updated = true;
    }
    let next_scrollback = ScrollbackState {
        offset: scrollback_offset,
        max: scrollback_max.max(scrollback_offset),
        viewing: viewing_scrollback,
        at_bottom: scrollback_offset == 0 && !viewing_scrollback,
    };
    if slot.meta.scrollback != next_scrollback {
        slot.meta.scrollback = next_scrollback;
        metadata_updated = true;
    }
    if *bell_delta > 0 {
        slot.meta.bell_total += *bell_delta;
        *bell_delta = 0;
        metadata_updated = true;
    }
    if slot.meta.role != current_role {
        slot.meta.role = current_role;
        metadata_updated = true;
    }
    if slot.meta.owner != *current_owner {
        slot.meta.owner.clone_from(current_owner);
        metadata_updated = true;
    }
    if slot.meta.last_writer != *current_writer {
        slot.meta.last_writer.clone_from(current_writer);
        metadata_updated = true;
    }
    if slot.meta.transient_own != transient_own {
        slot.meta.transient_own = transient_own;
        metadata_updated = true;
    }
    if slot.meta.cached_lease != *last_transient_lease {
        slot.meta.cached_lease.clone_from(last_transient_lease);
        metadata_updated = true;
    }
    if slot.meta.was_durable_owner != was_durable_owner {
        slot.meta.was_durable_owner = was_durable_owner;
        metadata_updated = true;
    }
    if slot.meta.suspended != current_suspended {
        slot.meta.suspended = current_suspended;
        metadata_updated = true;
    }
    if slot.meta.conn_state != *conn_state {
        slot.meta.conn_state.clone_from(conn_state);
        metadata_updated = true;
    }
    if slot.meta.exit != *exit_info {
        slot.meta.exit.clone_from(exit_info);
        metadata_updated = true;
    }
    if slot.meta.closed != closed {
        slot.meta.closed = closed;
        metadata_updated = true;
    }
    if slot.meta.last_error != *last_error {
        slot.meta.last_error.clone_from(last_error);
        metadata_updated = true;
    }
    if metadata_updated {
        slot.meta.meta_gen += 1;
    }
    *meta_dirty = false;
    drop(slot);

    if screen_changed || copied || metadata_updated || fill_scratch.has_fill {
        shared.publishes.fetch_add(1, Ordering::Relaxed);
        shared.has_news.store(true, Ordering::Release);
        if publish_screen {
            shared
                .published_bytes
                .store(parsed_snapshot, Ordering::Release);
        }
        wake();
    } else if publish_screen {
        // Screen was unchanged for these bytes (e.g. no-op control sequences): still advance
        // `published_bytes` so waiters know the coalescer has processed and checked them.
        shared
            .published_bytes
            .store(parsed_snapshot, Ordering::Release);
    }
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

    dst.generation = dst.generation.saturating_add(1).max(src.generation);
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

fn send_immediate_input(termd: &TermdHandle, cmd: AsyncCmd) {
    match cmd {
        AsyncCmd::Key { handle, id, key } => {
            if let Err(e) = termd.key(handle, &key) {
                log::warn!("terminal {id}: key {:?} was not sent: {e}", key.code);
            }
        }
        AsyncCmd::Mouse { handle, id, mouse } => {
            if let Err(e) = termd.mouse(handle, &mouse) {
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

/// Runs outbound async RPCs without ever mutating `PublishedMeta` (single-writer invariant:
/// replies only push onto `pending_notices`/`pending_take_refusals` or post `WorkerControl`
/// reset signals to `session_worker_loop`).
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
                shared,
                wake,
            } => {
                if take_first {
                    match termd.take_with(handle, &TakeOptions::default()) {
                        Ok(reply) if reply.role != Role::Own => {
                            log::debug!(
                                "terminal {id}: take returned {:?}; skipping resize",
                                reply.role
                            );
                            let mut guard =
                                shared.published.lock().expect("published mutex poisoned");
                            guard
                                .pending_notices
                                .push("owned by another viewer".to_owned());
                            drop(guard);
                            shared.has_news.store(true, Ordering::Release);
                            wake();
                            continue;
                        }
                        Ok(_) => {}
                        Err(e) => {
                            log::debug!("terminal {id}: take before resize was refused: {e}");
                            let notice = format_take_refused(&e);
                            let mut guard =
                                shared.published.lock().expect("published mutex poisoned");
                            guard.pending_notices.push(notice);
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
                        let mut guard = shared.published.lock().expect("published mutex poisoned");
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
                        let mut guard = shared.published.lock().expect("published mutex poisoned");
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

    fn dummy_shared() -> Arc<SessionShared> {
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
            }),
            has_news: AtomicBool::new(false),
            bytes_parsed: AtomicU64::new(0),
            published_bytes: AtomicU64::new(0),
            publishes: AtomicU64::new(0),
            resizes_sent: AtomicU64::new(0),
            repaints_sent: AtomicU64::new(0),
            vt_errors: AtomicU64::new(0),
            cells_frames: AtomicU64::new(0),
            cells_wire_bytes: AtomicU64::new(0),
            resize_asked: AtomicBool::new(false),
            pending_live: AtomicBool::new(false),
            dismissible_on_close: AtomicBool::new(false),
            panel_visible: AtomicBool::new(true),
            window_suspended: AtomicBool::new(false),
            awaiting_unsuspend_state: AtomicBool::new(false),
            suppress_publish: AtomicBool::new(false),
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
            shared: Arc::clone(&s2),
            wake: Arc::clone(&wake),
        });
        q.close();

        let mut popped = Vec::new();
        while let Some(cmd) = q.pop() {
            popped.push(cmd);
        }
        assert_eq!(popped.len(), 3);
        assert!(matches!(
            popped[0],
            AsyncCmd::Resize {
                handle: 1,
                cols: 94,
                rows: 38,
                take_first: true,
                ..
            }
        ));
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
    fn status_scrollback_update_preserves_unread_worker_meta_gen() {
        let shared = dummy_shared();
        let seen_meta_gen = shared.published.lock().unwrap().meta.meta_gen;
        {
            let mut slot = shared.published.lock().unwrap();
            slot.meta.role = Role::Attach;
            slot.meta.meta_gen += 1;
        }
        // Routing `StatusScrollback` through `publish_snapshot` on the worker advances `max`
        // without clobbering unread worker `meta_gen` changes.
        let theme = Theme::default();
        let vt = Arc::new(Mutex::new(Vt::new(80, 24, &theme)));
        let mut screen = Screen::new(80, 24);
        let mut fill_scratch = PendingFillDelta::default();
        let mut seen_cursor = None;
        let mut latest_state_event = None;
        let mut synthetic_ver = 0u64;
        let mut synth_dirty = false;
        let mut osc_title = String::new();
        let mut prev_vt_title = String::new();
        let mut bell_delta = 0u64;
        let mut vt_errors_since_publish = 0u64;
        let mut cleared_for_delta = false;
        let mut meta_dirty = true;
        let live = PanelConnState::Live {
            instance: "inst".into(),
            generation: 1,
        };
        publish_snapshot(
            &vt,
            &mut screen,
            &mut fill_scratch,
            None,
            false,
            &shared,
            true,
            &mut seen_cursor,
            &mut latest_state_event,
            &mut synthetic_ver,
            &mut synth_dirty,
            None,
            &mut osc_title,
            &mut prev_vt_title,
            &None,
            false,
            None,
            false,
            0,
            42,
            &mut bell_delta,
            &mut vt_errors_since_publish,
            Role::Attach,
            &None,
            &None,
            false,
            &None,
            false,
            false,
            &live,
            true,
            false,
            &mut cleared_for_delta,
            &None,
            false,
            &None,
            &mut meta_dirty,
            &|| {},
        );
        let slot = shared.published.lock().unwrap();
        assert_eq!(slot.meta.scrollback.max, 42);
        assert_eq!(slot.meta.role, Role::Attach);
        assert!(slot.meta.meta_gen > seen_meta_gen);
    }
    #[test]
    fn publish_snapshot_advances_published_bytes_after_screen_publish() {
        let theme = Theme::default();
        let vt = Arc::new(Mutex::new(Vt::new(80, 24, &theme)));
        let mut screen = Screen::new(80, 24);
        let shared = dummy_shared();
        let mut fill_scratch = PendingFillDelta::default();
        let mut seen_cursor = None;
        let mut latest_state_event = None;
        let mut synthetic_ver = 0u64;
        let mut synth_dirty = false;
        let mut osc_title = String::new();
        let mut prev_vt_title = String::new();
        let mut bell_delta = 0u64;
        let mut vt_errors_since_publish = 0u64;
        let mut cleared_for_delta = false;
        let mut meta_dirty = false;
        let live = PanelConnState::Live {
            instance: "inst".into(),
            generation: 1,
        };

        // Feeding bytes into `Vt` and advancing `bytes_parsed` must NOT advance `published_bytes`
        // while the coalescer has not published yet (or while the panel is hidden).
        vt.lock().unwrap().feed(b"hello");
        shared.bytes_parsed.fetch_add(5, Ordering::Relaxed);
        assert_eq!(shared.published_bytes.load(Ordering::Acquire), 0);

        publish_snapshot(
            &vt,
            &mut screen,
            &mut fill_scratch,
            None,
            false,
            &shared,
            true,
            &mut seen_cursor,
            &mut latest_state_event,
            &mut synthetic_ver,
            &mut synth_dirty,
            None,
            &mut osc_title,
            &mut prev_vt_title,
            &None,
            false,
            None,
            false,
            0,
            0,
            &mut bell_delta,
            &mut vt_errors_since_publish,
            Role::Own,
            &None,
            &None,
            false,
            &None,
            false,
            false,
            &live,
            false, // hidden: screen not published
            false,
            &mut cleared_for_delta,
            &None,
            false,
            &None,
            &mut meta_dirty,
            &|| {},
        );
        assert_eq!(
            shared.published_bytes.load(Ordering::Acquire),
            0,
            "hidden publish must not advance published_bytes before the screen is published"
        );

        // Once published visibly, `published_bytes` catches up with `has_news` and the updated
        // screen already visible in the published slot.
        let woke = Arc::new(AtomicBool::new(false));
        let woke_cb = Arc::clone(&woke);
        publish_snapshot(
            &vt,
            &mut screen,
            &mut fill_scratch,
            None,
            false,
            &shared,
            true,
            &mut seen_cursor,
            &mut latest_state_event,
            &mut synthetic_ver,
            &mut synth_dirty,
            None,
            &mut osc_title,
            &mut prev_vt_title,
            &None,
            false,
            None,
            false,
            0,
            0,
            &mut bell_delta,
            &mut vt_errors_since_publish,
            Role::Own,
            &None,
            &None,
            false,
            &None,
            false,
            false,
            &live,
            true,
            false,
            &mut cleared_for_delta,
            &None,
            false,
            &None,
            &mut meta_dirty,
            &move || woke_cb.store(true, Ordering::Release),
        );
        assert_eq!(shared.published_bytes.load(Ordering::Acquire), 5);
        assert!(shared.has_news.load(Ordering::Acquire));
        assert!(woke.load(Ordering::Acquire));
        let slot = shared.published.lock().unwrap();
        assert_eq!(slot.screen.row(0)[0].content, u32::from('h'));
    }

    fn clear_opens_frame_reference(
        bytes: &[u8],
        in_frame: bool,
        uses_sync: &mut bool,
        awaiting: &mut bool,
    ) {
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
        for (_, kind) in events {
            match kind {
                b'b' => {
                    *uses_sync = true;
                    in_frame = true;
                }
                b'e' => {
                    in_frame = false;
                    *awaiting = false;
                }
                _ if *uses_sync && !in_frame => *awaiting = true,
                _ => {}
            }
        }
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
        ];
        for &bytes in cases {
            for in_frame in [false, true] {
                for init_uses in [false, true] {
                    for init_await in [false, true] {
                        let (mut u1, mut a1) = (init_uses, init_await);
                        let (mut u2, mut a2) = (init_uses, init_await);
                        clear_opens_frame(bytes, in_frame, &mut u1, &mut a1);
                        clear_opens_frame_reference(bytes, in_frame, &mut u2, &mut a2);
                        assert_eq!(
                            (u1, a1),
                            (u2, a2),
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
}
