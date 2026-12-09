//! Per-terminal session: dedicated `Vt` worker thread, double-buffered `Screen` swap,
//! selection text extraction, and synchronous + non-blocking input helpers.

use crate::coalesce::{CoalescePolicy, Coalescer, PublishDecision};
use crate::hub::HubInner;
use crate::inbox::SessionInbox;
use glyph_vt::{Theme, Vt};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use term_cells::{Cell, Modes, Screen};
use termd_client::{
    code, Error, Event, Key, LinkState, Mouse, OwnerInfo, ReleaseReply, Role, SyncReply,
    TakeOptions, TakeReply, TermdHandle, View, ViewReply, WriterInfo,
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

/// Scrollback view position and history depth of a subscription (`offset = 0` is live).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollbackState {
    /// Rows scrolled back from the live bottom (`0` = live).
    pub offset: u64,
    /// History length (`max` scrollback rows reported by `g3d-termd` via `view` replies and
    /// `status_follow`'s `scrollback_rows`).
    pub max: u64,
    /// `true` when the viewer sits at the live bottom (`offset == 0 && !viewing`).
    pub at_bottom: bool,
    /// `true` while showing a scrollback view (`REPAINT` had `view` flag set; cursor hidden).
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
    /// Known scrollback history depth in rows (`self.max`).
    pub fn history_len(&self) -> u64 {
        self.max
    }

    /// Whether this terminal view sits at the live bottom (`self.at_bottom`).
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

/// Cached same-generation transient lease token returned by `g3d-termd` 1.9 (`transient_take`).
///
/// Retained across link or bus disconnects for seamless same-generation `lease_recall` and cleared
/// immediately on explicit `release`, durable `take`, role demotion, or `generation` increment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedLease {
    pub generation: u64,
    pub lease: String,
    pub size: Option<(u16, u16)>,
}

/// Structured refusal from an asynchronous `take` request (e.g. `code: "owned"` with `owner`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TakeRefusal {
    pub code: String,
    pub message: String,
    pub owner: Option<OwnerInfo>,
}

/// Live throughput and coalescing counters for a [`TerminalSession`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionStats {
    /// Total raw `OUTPUT` + `REPAINT` VT payload bytes fed into this session's emulator.
    pub bytes_parsed: u64,
    /// Total raw `OUTPUT` + `REPAINT` VT payload bytes already reflected in the latest published
    /// [`Screen`] snapshot (lags [`Self::bytes_parsed`] while output is held by the coalescer).
    pub published_bytes: u64,
    /// Total coalesced snapshots published from the session thread to the window slot.
    pub publishes: u64,
    /// Total `resize` RPCs actually sent over the wire for this session.
    pub resizes_sent: u64,
    /// Total explicit `repaint` RPCs actually sent over the wire for this session.
    pub repaints_sent: u64,
    /// Total malformed UTF-8 and malformed/aborted VT escape sequence errors observed by `Vt`.
    pub vt_errors: u64,
}

/// Accumulated per-fill delta across all [`Vt::fill`] runs between two window
/// [`TerminalSession::pump`] drains.
///
/// Mirrors `glyph_vt::FillDelta` with plain owned types so `Sessions::pump`
/// can hand it to `wall_core::wall::Wall::terminal_screen_filled` without
/// coupling `wall-core` to `glyph-vt`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScreenFillDelta {
    /// Whether the grid resized in any fill since the previous drain.
    pub resized: bool,
    /// Cumulative rows scrolled off row `0` since the previous drain.
    pub scrolled_top: u32,
    /// Whether any scroll since the previous drain was confined to margins
    /// (`DECSTBM` / `DECSLRM`), downward, or line-delete rather than a
    /// whole-screen upward scroll.
    pub within_margins: bool,
    /// Per-row half-open `(lo, hi)` column spans rewritten in place, aligned to
    /// the post-scroll row indices of the published [`Screen`] and trimmed of
    /// trailing `(0, 0)` rows (empty when no cells were rewritten in place).
    pub rewritten_cols: Vec<(u16, u16)>,
    /// Malformed UTF-8 and malformed/aborted VT escape sequence errors observed
    /// across all fills accumulated since the previous drain.
    pub vt_errors: u64,
}

/// Worker-to-window accumulator for [`ScreenFillDelta`] stored inside [`PublishedSlot`].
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
            // A margin scroll dominates a whole-screen scroll; because rows
            // outside the margin also shifted, mark all rows rewritten so no
            // selection is left pointing at stale rows.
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
    osc_title: String,
    pwd: Option<String>,
    modes: Modes,
    mouse_sgr: bool,
    cursor_color: u32,
    scrollback: ScrollbackState,
    bell_total: u64,
    role: Role,
    role_reason: Option<String>,
    role_seq: u64,
    owner: Option<OwnerInfo>,
    last_writer: Option<WriterInfo>,
    transient_own: bool,
    cached_lease: Option<CachedLease>,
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
    /// Set when the window asks for a resize, taken by the session thread: the program's
    /// redraw can reach the session before termd's `size` does, so the redraw hold
    /// ([`crate::coalesce::Coalescer::note_resize`]) starts at the ask.
    resize_asked: AtomicBool,
    /// `true` while `Event::Reconnected` or `EVENT link { state: "live" }` has armed a return
    /// to `Live` that is still awaiting its authoritative `REPAINT`.
    pending_live: AtomicBool,
    /// When `true` (e.g. local extra-ns `agents` / `gx-*` sessions), `Event::Closed` keeps the
    /// panel mounted as a cleared dismissible `[exited]` card until explicit `removed+cleanup` or
    /// user Dismiss (matching remote agents).
    dismissible_on_close: AtomicBool,
    /// Whether this panel is currently visible to the user (`panel_shown` / `panel_hidden`).
    visible: AtomicBool,
    /// Latched `true` once a peer refuses `op: "repaint"` with `unsupported` or `unknown_op` so
    /// subsequent hides keep feeding `Vt` silently rather than dropping bytes and freezing.
    repaint_unsupported: AtomicBool,
    /// Set when an explicit `repaint` request is refused (non-disconnect error) so `Sessions::pump`
    /// resubscribes the handle to pull an authoritative fresh `REPAINT`.
    needs_resubscribe: AtomicBool,
}

/// Non-blocking fire-and-forget commands dispatched from UI callbacks so the window thread
/// never waits on socket round-trips or slow PTY readers.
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
    /// Posted by a per-paste worker thread when `termd.paste` finishes for `handle` so the IO
    /// worker can release any held input commands queued behind that paste for the same terminal.
    PasteDone {
        handle: u32,
        gen: u64,
    },
    View {
        handle: u32,
        id: String,
        view: View,
        shared: Arc<SessionShared>,
        wake: Arc<dyn Fn() + Send + Sync>,
    },
    Repaint {
        handle: u32,
        id: String,
        shared: Arc<SessionShared>,
        inbox: Arc<SessionInbox>,
    },
    Take {
        handle: u32,
        id: String,
        opts: TakeOptions,
        silent_refusal: bool,
        shared: Arc<SessionShared>,
        wake: Arc<dyn Fn() + Send + Sync>,
    },
    Release {
        handle: u32,
        id: String,
        restore: Option<(u16, u16)>,
        shared: Arc<SessionShared>,
        wake: Arc<dyn Fn() + Send + Sync>,
    },
    Viewport {
        handle: u32,
        id: String,
        cols: u16,
        rows: u16,
    },
    Kill {
        id: String,
    },
    Unsubscribe {
        handle: u32,
    },
    Probe {
        reason: Option<String>,
    },
}

struct AsyncQueueState {
    cmds: VecDeque<AsyncCmd>,
    closed: bool,
}

/// Outbound async command queue that preserves FIFO ordering for input/lifecycle requests while
/// coalescing queued `Resize` (keeping only the latest `(cols, rows)` per handle) and
/// deduplicating queued `Repaint` per handle so a multi-step drag never queues a backlog of stale
/// synchronous RPCs.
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
///
/// Calling [`TerminalSession::pump`] swaps/copies only changed rows from the latest published
/// [`Screen`] in microseconds and never parses VT bytes on the window thread.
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
    unsubscribed: bool,
    worker: Option<JoinHandle<()>>,
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        if self.unsubscribed {
            return;
        }
        self.inbox.close();
        self.hub.unregister_session(self.handle);
        if let Some(join) = self.worker.take() {
            let _ = join.join();
        }
        // Unsubscribe whenever `Event::Closed` never ended the handle (including mux `[exited]`
        // panels, whose handles stay allocated until the user dismisses them).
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
        reason = "internal constructor wiring hub, subscription dimensions, conn state, theme, policy, inbox, and wake"
    )]
    pub(crate) fn spawn_worker(
        hub: Arc<HubInner>,
        id: String,
        handle: u32,
        role: Role,
        initial_transient: bool,
        initial_lease: Option<CachedLease>,
        cols: u16,
        rows: u16,
        initial_conn_state: PanelConnState,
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
        let initial_role_seq = hub.termd_handle().handle_role_seq(handle).unwrap_or(0);
        let initial_meta = PublishedMeta {
            osc_title: String::new(),
            pwd: None,
            modes: initial_modes,
            mouse_sgr: false,
            cursor_color: initial_cursor_color,
            scrollback: ScrollbackState::default(),
            bell_total: 0,
            role,
            role_reason: None,
            role_seq: initial_role_seq,
            owner: None,
            last_writer: None,
            transient_own: initial_transient,
            cached_lease: initial_lease,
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
            resize_asked: AtomicBool::new(false),
            pending_live: AtomicBool::new(false),
            dismissible_on_close: AtomicBool::new(false),
            visible: AtomicBool::new(true),
            repaint_unsupported: AtomicBool::new(false),
            needs_resubscribe: AtomicBool::new(false),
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
                    initial_conn_state,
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
            unsubscribed: false,
            worker: Some(worker),
        })
    }

    /// Terminal identifier in `g3d-termd`.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Numeric stream handle assigned by `g3d-termd`.
    pub fn handle(&self) -> u32 {
        self.handle
    }

    /// Latest swapped-in [`Screen`] (zero locking during rendering).
    pub fn screen(&self) -> &Screen {
        &self.front_screen
    }

    /// Updates this session's [`Theme`] (including `bold_is_bright`) on its worker thread and
    /// schedules an immediate re-fill + publish so existing cells reflect the new theme right away.
    pub fn set_theme(&self, theme: Theme) {
        self.inbox.set_theme(theme);
    }

    /// Resolved cursor colour (`0xAABBGGRR`).
    pub fn cursor_color(&self) -> u32 {
        self.meta.cursor_color
    }

    /// Display title: the program's `OSC 0`/`2` title when non-empty, else [`Self::id`].
    pub fn title(&self) -> &str {
        &self.display_title
    }

    /// Raw `OSC 0`/`2` title reported by the program (empty when unset).
    pub fn osc_title(&self) -> &str {
        &self.meta.osc_title
    }

    /// Working directory last reported by the program via `OSC 7`.
    pub fn pwd(&self) -> Option<&str> {
        self.meta.pwd.as_deref()
    }

    /// Active terminal input/screen modes (`alt_screen`, `mouse`, `bracketed_paste`, `app_cursor`, `focus_events`).
    pub fn modes(&self) -> Modes {
        self.meta.modes
    }

    /// Whether DECSET 1006 (`SGR` mouse encoding) is active on the daemon side.
    pub fn mouse_sgr(&self) -> bool {
        self.meta.mouse_sgr
    }

    /// Current scrollback view state (`offset`, `max`, `at_bottom`, `viewing`).
    pub fn scrollback(&self) -> ScrollbackState {
        self.meta.scrollback
    }

    /// Updates known scrollback history length (`max`) from `g3d-termd`'s pushed `status_follow`
    /// document (`scrollback_rows`), keeping `max >= offset` while scrolled back without
    /// fast-forwarding `seen_meta_gen` (which would swallow pending worker metadata updates such
    /// as `Role`, `Title`, `Modes`, or `Closed`).
    pub(crate) fn note_status_scrollback(&mut self, scrollback_rows: u64) {
        let mut guard = self
            .shared
            .published
            .lock()
            .expect("published mutex poisoned");
        apply_status_scrollback(&mut guard.meta, &mut self.meta, scrollback_rows);
    }

    /// Cumulative bell count observed on this session.
    pub fn bell_count(&self) -> u64 {
        self.meta.bell_total
    }

    /// Unread bell count waiting to be drained via [`Self::take_bell`].
    pub fn unread_bells(&self) -> u64 {
        self.meta.bell_total.saturating_sub(self.seen_bells)
    }

    /// Returns the number of bells rung since the previous call to `take_bell`.
    pub fn take_bell(&mut self) -> u64 {
        let delta = self.meta.bell_total.saturating_sub(self.seen_bells);
        self.seen_bells = self.meta.bell_total;
        delta
    }

    /// Current subscription role (`Own`, `Attach`, or `Watch`).
    pub fn role(&self) -> Role {
        self.meta.role
    }

    /// Wire reason carried by the most recent authoritative `EVENT role` transition (for example
    /// `Some("upgrade")`), or `None` when the role came from subscribe or a local RPC.
    pub fn role_reason(&self) -> Option<&str> {
        self.meta.role_reason.as_deref()
    }

    pub(crate) fn role_seq(&self) -> u64 {
        self.meta.role_seq
    }

    /// Current terminal owner reported by `EVENT owner` (protocol 1.9, `None` when vacant or 1.8).
    pub fn owner(&self) -> Option<&OwnerInfo> {
        self.meta.owner.as_ref()
    }

    /// Most recent interactive writer reported by `EVENT writer` (protocol 1.9, `None` when none).
    pub fn last_writer(&self) -> Option<&WriterInfo> {
        self.meta.last_writer.as_ref()
    }

    /// Whether this session currently holds a transient lease (`Role::Own` with `transient: true`).
    pub fn is_transient_owner(&self) -> bool {
        self.meta.role == Role::Own && self.meta.transient_own
    }

    /// Cached same-generation transient lease token, if one is currently held or retained for recall.
    pub fn cached_lease(&self) -> Option<&CachedLease> {
        self.meta.cached_lease.as_ref()
    }

    /// Whether this panel is currently visible (`panel_shown` vs `panel_hidden`).
    pub fn is_visible(&self) -> bool {
        self.shared.visible.load(Ordering::Acquire)
    }

    /// Marks this panel visible (`true`, `panel_shown`) or hidden (`false`, `panel_hidden`).
    ///
    /// - Durable owners (`Role::Own` with `!transient`) and non-owners (`Attach`/`Watch`) keep
    ///   their subscription and ownership untouched while hidden. On peers supporting `repaint`,
    ///   VT parsing pauses while hidden and the session worker requests an authoritative `REPAINT`
    ///   immediately on `panel_shown`; on mux peers lacking `repaint`, `Vt` keeps feeding silently
    ///   while screen fills/GPU publishes pause, flushing immediately on `panel_shown`.
    /// - Transient lessees (`Role::Own` with `transient`) release ownership immediately on
    ///   `panel_hidden` (restoring `pre_lease_size` and reinstating `prior_owner` with zero timer).
    pub fn set_visible(&self, visible: bool) {
        if self.shared.visible.swap(visible, Ordering::AcqRel) == visible {
            return;
        }
        self.inbox.set_visible(visible);
        if !visible {
            let is_transient = {
                let slot = self
                    .shared
                    .published
                    .lock()
                    .expect("published mutex poisoned");
                slot.meta.role == Role::Own && slot.meta.transient_own
            };
            if is_transient {
                self.send_release(None);
            }
        }
    }

    /// Consumes a pending resubscribe request triggered when an explicit `repaint` was refused.
    pub(crate) fn take_needs_resubscribe(&self) -> bool {
        self.shared.needs_resubscribe.swap(false, Ordering::AcqRel)
    }

    /// Whether this session has observed `repaint` returning `unsupported`/`unknown_op`.
    pub(crate) fn is_repaint_unsupported(&self) -> bool {
        self.shared.repaint_unsupported.load(Ordering::Acquire)
    }

    /// Propagates observed `repaint_unsupported` across a handle resubscribe.
    pub(crate) fn mark_repaint_unsupported(&self) {
        self.shared
            .repaint_unsupported
            .store(true, Ordering::Release);
    }

    /// Stops this session's worker thread and unsubscribes its handle synchronously on `g3d-termd`
    /// so the caller can immediately re-subscribe the same terminal on the same connection without
    /// hitting `already_subscribed`.
    pub(crate) fn unsubscribe_sync(&mut self) {
        if self.unsubscribed {
            return;
        }
        self.unsubscribed = true;
        self.inbox.close();
        self.hub.unregister_session(self.handle);
        if let Some(join) = self.worker.take() {
            let _ = join.join();
        }
        if !self.meta.closed && !self.hub.is_closing() {
            let _ = self.hub.termd_handle().unsubscribe(self.handle);
        }
    }

    /// Arms a cached transient lease carried across a bus-restart resubscribe: evaluated
    /// atomically on the session worker thread against its authoritative `visible`, `conn_state`,
    /// and `pending_live` state so `EVENT link { state: "live" }` can never be missed.
    pub(crate) fn arm_lease_recall(&mut self, lease: CachedLease) {
        {
            let mut slot = self
                .shared
                .published
                .lock()
                .expect("published mutex poisoned");
            // If this resubscribed session is read-only (`Role::Watch`) or has already reached
            // `Live` at a different generation (or ended / lost), the carried lease is already
            // stale: drop it immediately rather than exposing a transient stale `cached_lease`
            // before the worker wakes (or across a second bus drop / offline Watch reopen).
            let already_stale = slot.meta.role == Role::Watch
                || match &slot.meta.conn_state {
                    PanelConnState::Live { generation, .. } => {
                        *generation > 0 && *generation != lease.generation
                    }
                    PanelConnState::Lost { .. } | PanelConnState::Ended { .. } => true,
                    PanelConnState::Reconnecting { .. } => false,
                };
            if already_stale {
                if slot.meta.cached_lease.take().is_some() {
                    slot.meta.meta_gen += 1;
                }
                self.meta = slot.meta.clone();
                self.seen_meta_gen = slot.meta.meta_gen;
                return;
            }
            slot.meta.cached_lease = Some(lease.clone());
            slot.meta.meta_gen += 1;
            self.seen_meta_gen = slot.meta.meta_gen;
        }
        self.meta.cached_lease = Some(lease.clone());
        self.inbox.set_pending_recall(Some(lease));
    }

    /// Current per-panel connection state (`Live`, `Reconnecting`, `Lost`, or `Ended`).
    pub fn conn_state(&self) -> &PanelConnState {
        &self.meta.conn_state
    }

    /// `true` when the panel is connected (`PanelConnState::Live`) and not ended.
    pub fn is_live(&self) -> bool {
        self.meta.conn_state.is_live() && !self.is_ended()
    }

    /// Configures whether `Event::Closed` keeps this session mounted as a cleared dismissible
    /// `[exited]` card (used for local `agents` extra-ns `gx-*` panels so process exit matches
    /// remote agents until explicit cleanup).
    pub fn set_dismissible_on_close(&self, yes: bool) {
        self.shared
            .dismissible_on_close
            .store(yes, Ordering::Release);
    }

    /// `true` when a return-to-`Live` signal (`Event::Reconnected` or `EVENT link { state: "live" }`)
    /// has arrived and this session is waiting for its authoritative `REPAINT`.
    pub fn is_pending_live(&self) -> bool {
        self.shared.pending_live.load(Ordering::Acquire)
    }

    /// Updates `conn_state` directly on the window thread (e.g. when `DaemonEvent::Gone`
    /// with `brain_failed` is processed before the worker flushed), blanking `front_screen` and
    /// `Vt` whenever leaving `Live`. Returns `true` if the screen or state changed.
    pub(crate) fn set_conn_state_and_clear(&mut self, next: PanelConnState) -> bool {
        let mut changed = false;
        let leaving_live = !next.is_live();
        let drop_lease = next.is_ended()
            || matches!(
                next,
                PanelConnState::Lost {
                    reason: LostReason::NamespaceReset,
                    ..
                }
            );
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
            if drop_lease {
                if self.meta.cached_lease.take().is_some() {
                    changed = true;
                }
                self.meta.transient_own = false;
                self.inbox.set_pending_recall(None);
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
                if drop_lease {
                    slot.meta.cached_lease = None;
                    slot.meta.transient_own = false;
                }
                clear_screen_cells(&mut slot.screen);
            }
            slot.meta.meta_gen += 1;
            self.seen_meta_gen = slot.meta.meta_gen;
        }
        changed
    }

    /// Process exit details once the program has exited.
    pub fn exit_status(&self) -> Option<&ExitInfo> {
        self.meta.exit.as_ref()
    }

    /// `true` once the program has exited or the terminal has closed.
    pub fn is_ended(&self) -> bool {
        self.meta.exit.is_some() || self.meta.closed || self.meta.conn_state.is_ended()
    }

    /// `true` once `Event::Closed` has arrived for this handle.
    pub fn is_closed(&self) -> bool {
        self.meta.closed
    }

    /// Most recent asynchronous terminal error (`code`, `message`), if any.
    pub fn last_error(&self) -> Option<(&str, &str)> {
        self.meta
            .last_error
            .as_ref()
            .map(|(c, m)| (c.as_str(), m.as_str()))
    }

    /// Live byte-parse, screen-publish, VT error, and outbound resize/repaint RPC counters.
    pub fn stats(&self) -> SessionStats {
        SessionStats {
            bytes_parsed: self.shared.bytes_parsed.load(Ordering::Relaxed),
            published_bytes: self.shared.published_bytes.load(Ordering::Acquire),
            publishes: self.shared.publishes.load(Ordering::Relaxed),
            resizes_sent: self.shared.resizes_sent.load(Ordering::Relaxed),
            repaints_sent: self.shared.repaints_sent.load(Ordering::Relaxed),
            vt_errors: self.shared.vt_errors.load(Ordering::Relaxed),
        }
    }

    /// Swaps in any finished screen/metadata published since the last call without parsing VT
    /// bytes. Returns `true` iff the visible screen or session metadata changed.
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

    /// Takes the accumulated [`ScreenFillDelta`] from every worker fill drained by [`Self::pump`]
    /// since the previous take (`None` when no screen fill occurred).
    pub fn take_fill_delta(&mut self) -> Option<ScreenFillDelta> {
        self.last_fill_delta.take()
    }

    /// Drains user-visible asynchronous notices (such as a refused `take` before resize)
    /// collected since the previous call.
    pub fn take_notices(&mut self) -> Vec<String> {
        std::mem::take(&mut self.last_notices)
    }

    /// Drains structured asynchronous `take` refusals (e.g. `code: "owned"` with `OwnerInfo`)
    /// collected since the previous call.
    pub fn take_refusals(&mut self) -> Vec<TakeRefusal> {
        std::mem::take(&mut self.last_take_refusals)
    }

    /// Extracts stream selection text between `(col0, row0)` and `(col1, row1)` (`col` in
    /// `0..=cols`, end-exclusive) directly through the session's `Vt` emulator.
    ///
    /// Because the worker thread unlocks `Vt` at least every 16 KiB, this returns in microseconds
    /// even during a heavy output flood.
    pub fn text(&self, col0: u16, row0: u16, col1: u16, row1: u16) -> String {
        self.vt
            .lock()
            .expect("vt mutex poisoned")
            .text(col0, row0, col1, row1)
    }

    /// Extracts rectangular column-block selection text directly through `Vt`.
    pub fn block_text(&self, col0: u16, row0: u16, col1: u16, row1: u16) -> String {
        self.vt
            .lock()
            .expect("vt mutex poisoned")
            .block_text(col0, row0, col1, row1)
    }

    /// Extracts a single visual row (`0..cols`) with trailing whitespace trimmed through `Vt`.
    pub fn row_text(&self, row: u16) -> String {
        self.vt.lock().expect("vt mutex poisoned").row_text(row)
    }

    /// Returns the `OSC 8` hyperlink URI at `(col, row)` (`0`-based), or `None` when the cell
    /// carries no link or is out of bounds. Wide-character continuation cells resolve to their
    /// leading cell.
    pub fn link_at(&self, col: u16, row: u16) -> Option<String> {
        self.vt
            .lock()
            .expect("vt mutex poisoned")
            .hyperlink(col, row)
            .map(str::to_owned)
    }

    // ── Synchronous RPCs (block caller until daemon REPLY) ───────────────────

    /// Resizes the terminal in `g3d-termd` (requires [`Role::Own`]).
    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), Error> {
        self.shared.resizes_sent.fetch_add(1, Ordering::Relaxed);
        self.shared.resize_asked.store(true, Ordering::Release);
        self.hub.termd_handle().resize(self.handle, cols, rows)
    }

    /// Promotes this subscription to `own` synchronously with protocol 1.9 [`TakeOptions`].
    pub fn take(&mut self, opts: &TakeOptions) -> Result<TakeReply, Error> {
        if opts.size.is_some() {
            self.shared.resize_asked.store(true, Ordering::Release);
        }
        self.inbox.set_pending_recall(None);
        let termd = self.hub.termd_handle();
        let (reply, reply_seq) = termd.take_with_seq(self.handle, opts)?;
        {
            let mut guard = self
                .shared
                .published
                .lock()
                .expect("published mutex poisoned");
            if is_role_reply_current(&termd, self.handle, reply_seq, guard.meta.role_seq) {
                guard.meta.role_seq = reply_seq;
                apply_take_reply(&mut guard.meta, opts, &reply);
                guard.meta.meta_gen += 1;
            }
            self.meta = guard.meta.clone();
            self.seen_meta_gen = guard.meta.meta_gen;
        }
        Ok(reply)
    }

    /// (1.9, feature `release`) Gives up ownership synchronously, demoting in place to `attach`
    /// (`lossy`) and clearing any cached transient lease token.
    pub fn release(&mut self, restore: Option<(u16, u16)>) -> Result<ReleaseReply, Error> {
        self.inbox.set_pending_recall(None);
        let termd = self.hub.termd_handle();
        let pre_seq = termd.handle_role_seq(self.handle).unwrap_or(0);
        match termd.release_with_seq(self.handle, restore) {
            Ok((reply, reply_seq)) => {
                let mut guard = self
                    .shared
                    .published
                    .lock()
                    .expect("published mutex poisoned");
                if is_role_reply_current(&termd, self.handle, reply_seq, guard.meta.role_seq) {
                    guard.meta.role_seq = reply_seq;
                    guard.meta.role = reply.role;
                    guard.meta.role_reason = None;
                    guard.meta.transient_own = false;
                    guard.meta.cached_lease = None;
                    guard.meta.meta_gen += 1;
                }
                self.meta = guard.meta.clone();
                self.seen_meta_gen = guard.meta.meta_gen;
                Ok(reply)
            }
            Err((err, reply_seq)) => {
                let mut guard = self
                    .shared
                    .published
                    .lock()
                    .expect("published mutex poisoned");
                if apply_release_error(
                    &mut guard.meta,
                    &termd,
                    self.handle,
                    pre_seq,
                    reply_seq,
                    &err,
                ) {
                    guard.meta.meta_gen += 1;
                }
                self.meta = guard.meta.clone();
                self.seen_meta_gen = guard.meta.meta_gen;
                Err(err)
            }
        }
    }

    /// (1.9, feature `viewport`) Reports advisory viewer dimensions `(cols, rows)` synchronously
    /// without resizing the PTY.
    pub fn viewport(&self, cols: u16, rows: u16) -> Result<(), Error> {
        self.hub.termd_handle().viewport(self.handle, cols, rows)
    }

    /// (1.9, feature `sync`) Input-ordered barrier answering once all earlier input has been
    /// queued to the terminal.
    pub fn sync(&self) -> Result<SyncReply, Error> {
        self.hub.termd_handle().sync(self.handle)
    }

    /// Sends one W3C key event synchronously.
    pub fn key(&self, key: &Key) -> Result<(), Error> {
        self.hub.termd_handle().key(self.handle, key)
    }

    /// Pastes `text` synchronously (`allow_unsafe: true`, chunked with `more: true` past a frame).
    pub fn paste(&self, text: &str) -> Result<(), Error> {
        self.hub.termd_handle().paste(self.handle, text)
    }

    /// Pastes `text` synchronously with explicit `allow_unsafe`.
    pub fn paste_checked(&self, text: &str, allow_unsafe: bool) -> Result<(), Error> {
        self.hub
            .termd_handle()
            .paste_checked(self.handle, text, allow_unsafe)
    }

    /// Sends one pointer event synchronously.
    pub fn mouse(&self, mouse: &Mouse) -> Result<(), Error> {
        self.hub.termd_handle().mouse(self.handle, mouse)
    }

    /// Writes raw PTY input bytes synchronously.
    pub fn input(&self, bytes: &[u8]) -> Result<(), Error> {
        self.hub.termd_handle().input(self.handle, bytes)
    }

    /// Scrolls this subscriber's view into scrollback (`View::Delta`) or returns to live
    /// (`View::Live`), updating [`Self::scrollback`] with `(offset, max, at_bottom)` from the reply.
    pub fn view(&mut self, view: View) -> Result<ViewReply, Error> {
        let reply = self.hub.termd_handle().view(self.handle, view)?;
        {
            let mut guard = self
                .shared
                .published
                .lock()
                .expect("published mutex poisoned");
            guard.meta.scrollback.offset = reply.offset;
            guard.meta.scrollback.max = reply.max;
            if reply.offset == 0 {
                guard.meta.scrollback.viewing = false;
            }
            guard.meta.scrollback.at_bottom =
                guard.meta.scrollback.offset == 0 && !guard.meta.scrollback.viewing;
            guard.meta.meta_gen += 1;
            self.meta.scrollback = guard.meta.scrollback;
            self.seen_meta_gen = guard.meta.meta_gen;
        }
        Ok(reply)
    }

    /// Requests an explicit `REPAINT` from `g3d-termd`.
    pub fn repaint(&self) -> Result<(), Error> {
        self.shared.repaints_sent.fetch_add(1, Ordering::Relaxed);
        self.hub.termd_handle().repaint(self.handle)
    }

    /// Kills this terminal in `g3d-termd`.
    pub fn kill(&self) -> Result<(), Error> {
        self.hub.termd_handle().kill(&self.id)
    }

    // ── Non-blocking UI dispatchers (never stall the window event loop) ──────

    /// `true` when the panel is connected (`PanelConnState::Live`), not ended, and writable
    /// (`Role::Own` or `Role::Attach`; read-only `Role::Watch` blocks interactive PTY input).
    fn accepts_input(&self) -> bool {
        self.is_live() && self.meta.role != Role::Watch
    }

    /// Queues a key event in FIFO order without blocking the window thread.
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

    /// Queues a paste in strict per-terminal FIFO order with preceding and following keys/inputs
    /// without blocking the window thread or other terminals. The paste runs on its own worker
    /// thread (because `termd.paste` blocks if a PTY stops reading), while the IO worker holds
    /// only this terminal's subsequent input commands until the paste completes; other terminals
    /// and lifecycle commands such as `Kill` continue uninterrupted.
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

    /// Queues a pointer event in FIFO order without blocking the window thread.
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

    /// Queues a terminal resize without blocking the window thread, coalescing in place so only
    /// the latest `(cols, rows)` for this terminal is sent over the wire during a multi-step drag.
    pub fn send_resize(&self, cols: u16, rows: u16) {
        self.send_resize_inner(cols, rows, false);
    }

    /// Queues `take` followed immediately by `resize` on the FIFO IO worker for an attached
    /// non-owner (`Role::Attach`): if `take` succeeds and promotes this handle to `Role::Own`,
    /// publishes the updated role and sends `resize`; if `take` is refused, skips `resize`.
    pub fn send_take_and_resize(&self, cols: u16, rows: u16) {
        self.send_resize_inner(cols, rows, true);
    }

    fn send_resize_inner(&self, cols: u16, rows: u16, take_first: bool) {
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

    /// Queues a scrollback `view` step without blocking the window thread; updates `scrollback`
    /// and invokes `wake` once `ViewReply` arrives.
    pub fn send_view(&self, view: View) {
        if !self.is_live() {
            return;
        }
        self.hub.send_async(AsyncCmd::View {
            handle: self.handle,
            id: self.id.clone(),
            view,
            shared: Arc::clone(&self.shared),
            wake: self.hub.wake_fn(),
        });
    }

    /// Queues an explicit `repaint` request without blocking the window thread (deduplicated per handle).
    pub fn send_repaint(&self) {
        if !self.is_live() && !self.is_pending_live() {
            return;
        }
        self.hub.send_async(AsyncCmd::Repaint {
            handle: self.handle,
            id: self.id.clone(),
            shared: Arc::clone(&self.shared),
            inbox: Arc::clone(&self.inbox),
        });
    }

    /// Queues an explicit `take` with protocol 1.9 [`TakeOptions`] on the background IO worker
    /// without blocking the window thread.
    pub fn send_take(&self, opts: TakeOptions) {
        self.send_take_inner(opts, false);
    }

    fn send_take_inner(&self, opts: TakeOptions, silent_refusal: bool) {
        if !self.accepts_input() {
            return;
        }
        if opts.size.is_some() {
            self.shared.resize_asked.store(true, Ordering::Release);
        }
        self.inbox.set_pending_recall(None);
        self.hub.send_async(AsyncCmd::Take {
            handle: self.handle,
            id: self.id.clone(),
            opts,
            silent_refusal,
            shared: Arc::clone(&self.shared),
            wake: self.hub.wake_fn(),
        });
    }

    /// Queues an explicit `release` (protocol 1.9) on the background IO worker without blocking
    /// the window thread, immediately clearing any armed lease recall.
    ///
    /// Sent even while `Reconnecting` (only skipped once `Ended`/closed) so `mux.sock` clears any
    /// stored `saved_lease` / `owed_attach` on non-live remote handles before a reconnect recalls.
    pub fn send_release(&self, restore: Option<(u16, u16)>) {
        if self.meta.closed || self.meta.conn_state.is_ended() {
            return;
        }
        self.inbox.set_pending_recall(None);
        self.hub.send_async(AsyncCmd::Release {
            handle: self.handle,
            id: self.id.clone(),
            restore,
            shared: Arc::clone(&self.shared),
            wake: self.hub.wake_fn(),
        });
    }

    /// Queues an advisory `viewport` update (protocol 1.9, coalesced in place per handle) without
    /// blocking the window thread.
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

    /// Queues raw PTY input bytes in FIFO order without blocking the window thread.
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

// ── Background session worker ────────────────────────────────────────────────

/// Whether a daemon speaking `proto` repaints a raw subscriber by itself after a resize that
/// pulled scrollback rows onto the screen (protocol 1.6, PROTOCOL.md `resize`). One that does
/// is never asked for a repaint after a grow.
pub(crate) fn daemon_repaints_after_grow(proto: [u32; 2]) -> bool {
    proto[0] > 1 || (proto[0] == 1 && proto[1] >= 6)
}

/// Whether this session may safely pause `Vt::feed` while hidden and catch up via `op: "repaint"`
/// on `panel_shown`. Enabled by default for both local `g3d-termd` and `mux.sock` (which supports
/// per-handle `op: "repaint"`), and latched off per-session if a peer or older serving host ever
/// refuses `repaint` with `unsupported` or `unknown_op`.
fn can_pause_vt_while_hidden(shared: &SessionShared) -> bool {
    !shared.repaint_unsupported.load(Ordering::Acquire)
}

/// Evaluates an armed same-generation transient `lease` recall on the worker thread once the
/// target generation `gen` is known (`Live` or `pending_live`), dispatching a silent recall `take`
/// only when `visible`, `gen == lease.generation`, and the peer supports `lease_recall`.
#[expect(
    clippy::too_many_arguments,
    reason = "worker helper dispatching silent recall or clearing stale cached lease"
)]
fn try_dispatch_worker_recall(
    lease: CachedLease,
    visible: bool,
    gen: u64,
    handle: u32,
    session_id: &str,
    shared: &Arc<SessionShared>,
    hub_weak: &std::sync::Weak<HubInner>,
    clear_cached_lease: &mut bool,
) {
    if !visible {
        *clear_cached_lease = true;
        return;
    }
    if gen > 0 && lease.generation == gen {
        if let Some(hub) = hub_weak.upgrade() {
            if hub.termd_handle().welcome().has_feature("lease_recall") {
                hub.send_async(AsyncCmd::Take {
                    handle,
                    id: session_id.to_owned(),
                    opts: TakeOptions {
                        size: lease.size,
                        if_vacant: true,
                        transient: true,
                        lease: Some(lease.lease),
                        recall: true,
                    },
                    silent_refusal: true,
                    shared: Arc::clone(shared),
                    wake: hub.wake_fn(),
                });
                return;
            }
        }
    }
    *clear_cached_lease = true;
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
    mut conn_state: PanelConnState,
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
    let mut fill_scratch = PendingFillDelta::default();

    let mut osc_title = String::new();
    let mut prev_vt_title = String::new();
    let mut pwd: Option<String> = None;
    let mut mouse_sgr = false;
    let mut viewing_scrollback = false;
    let mut view_offset_zeroed = false;
    let mut bell_delta = 0u64;
    let mut vt_errors_since_publish = 0u64;
    let mut role_override: Option<(Role, Option<String>, u64)> = None;
    let mut owner_override: Option<Option<OwnerInfo>> = None;
    let mut writer_override: Option<Option<WriterInfo>> = None;
    let mut clear_cached_lease = false;
    let mut lease_check_gen: Option<u64> = None;
    let mut exit_info: Option<ExitInfo> = None;
    let mut closed = false;
    let mut last_error: Option<(String, String)> = None;
    let mut pending_live: Option<(String, u64)> = None;
    let mut screen_cleared = !conn_state.is_live();
    let mut cleared_for_delta = false;
    let mut meta_dirty = false;
    let mut visible = shared.visible.load(Ordering::Acquire);
    let mut skipped_while_hidden = false;
    let mut screen_dirty_while_hidden = false;
    let mut pending_recall: Option<CachedLease> = None;
    let mut grow_repaint_due: Option<Instant> = None;
    // The text the screen held when a resize was asked for (its weight, `vt_text_weight`),
    // and whether the program has written since: the redraw hold compares against it.
    let mut text_at_resize: usize = 0;
    let mut output_since_resize_ask = false;
    // A program that brackets its frames in synchronized output (DEC 2026) and clears the
    // screen outside one (agy, ~170 ms after a resize: `ESC[2J ESC[3J`, then its repaint in a
    // frame of its own) means the clear and the frame as one: hold from the clear until that
    // frame ends, as if the clear were inside it ([`clear_opens_frame`]).
    let mut uses_sync_frames = false;
    let mut clear_awaits_frame = false;

    loop {
        if let Some(next_vis) = inbox.take_visible() {
            visible = next_vis;
            if !visible {
                if pending_recall.take().is_some() {
                    clear_cached_lease = true;
                    meta_dirty = true;
                    coalescer.mark_immediate();
                }
            } else if skipped_while_hidden {
                if conn_state.is_live() && !closed {
                    if let Some(hub) = hub_weak.upgrade() {
                        hub.send_async(AsyncCmd::Repaint {
                            handle,
                            id: session_id.clone(),
                            shared: Arc::clone(&shared),
                            inbox: Arc::clone(&inbox),
                        });
                    }
                }
            } else if screen_dirty_while_hidden && conn_state.is_live() {
                screen_dirty_while_hidden = false;
                coalescer.mark_immediate();
            } else if conn_state.is_live() && meta_dirty {
                coalescer.mark_immediate();
            }
        }
        if let Some(directive) = inbox.take_pending_recall() {
            match directive {
                None => {
                    pending_recall = None;
                }
                Some(lease) => {
                    if !visible {
                        pending_recall = None;
                        clear_cached_lease = true;
                        meta_dirty = true;
                        coalescer.mark_immediate();
                    } else if conn_state.is_ended()
                        || matches!(conn_state, PanelConnState::Lost { .. })
                    {
                        pending_recall = None;
                    } else {
                        // Arm and evaluate after draining any queued wire events (so a same-write
                        // `EVENT link live` + `EVENT role watch` cancels recall before dispatch).
                        pending_recall = Some(lease);
                    }
                }
            }
        }
        if let Some(next_theme) = inbox.take_theme() {
            theme = next_theme;
            {
                let mut vt = vt_mutex.lock().expect("vt mutex poisoned");
                vt.set_theme(&theme);
            }
            if visible {
                coalescer.mark_immediate();
            } else {
                screen_dirty_while_hidden = true;
            }
        }
        batch.clear();
        let alive = inbox.drain_batch(&mut batch, policy.feed_quantum_bytes);
        if shared.resize_asked.swap(false, Ordering::AcqRel) {
            crate::trace::note(&session_id, || "ask resize".to_string());
            coalescer.note_resize(Instant::now());
            // The text to keep up: a screen that was blank before is not held.
            text_at_resize = vt_text_weight(&vt_mutex.lock().expect("vt mutex poisoned"));
            output_since_resize_ask = false;
        }

        if !batch.is_empty() {
            let mut parsed_this_batch = 0u64;
            for event in batch.drain(..) {
                match event {
                    Event::Output { bytes, .. } => {
                        // Only `Event::Repaint` returns a non-live session to `Live` (even while
                        // `pending_live` is armed), so partial output never draws before the
                        // authoritative repaint.
                        if !conn_state.is_live() {
                            continue;
                        }
                        if !visible {
                            if can_pause_vt_while_hidden(&shared) {
                                skipped_while_hidden = true;
                                continue;
                            }
                            // Peer refused `repaint` (`unsupported`/`unknown_op`): keep feeding
                            // `Vt` silently while pausing `vt.fill` / GPU publishes until `panel_shown`.
                            crate::trace::note(&session_id, || {
                                crate::trace::describe_output(&bytes)
                            });
                            parsed_this_batch += bytes.len() as u64;
                            let in_frame_before = vt_mutex
                                .lock()
                                .expect("vt mutex poisoned")
                                .synchronized_output();
                            for slice in bytes.chunks(policy.feed_quantum_bytes.max(1024)) {
                                let mut vt = vt_mutex.lock().expect("vt mutex poisoned");
                                feed_vt_slice(
                                    &mut vt,
                                    slice,
                                    &mut vt_errors_since_publish,
                                    &shared,
                                );
                            }
                            screen_dirty_while_hidden = true;
                            output_since_resize_ask = true;
                            clear_opens_frame(
                                &bytes,
                                in_frame_before,
                                &mut uses_sync_frames,
                                &mut clear_awaits_frame,
                            );
                            continue;
                        }
                        if skipped_while_hidden {
                            // Waiting for the authoritative `REPAINT` requested on `panel_shown`:
                            // never feed post-gap bytes into a pre-gap `Vt`.
                            continue;
                        }
                        crate::trace::note(&session_id, || crate::trace::describe_output(&bytes));
                        parsed_this_batch += bytes.len() as u64;
                        // Whether this payload starts inside a frame (one can span payloads).
                        let in_frame_before = vt_mutex
                            .lock()
                            .expect("vt mutex poisoned")
                            .synchronized_output();
                        for slice in bytes.chunks(policy.feed_quantum_bytes.max(1024)) {
                            let mut vt = vt_mutex.lock().expect("vt mutex poisoned");
                            feed_vt_slice(&mut vt, slice, &mut vt_errors_since_publish, &shared);
                        }
                        coalescer.note_output(Instant::now());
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
                        // A `REPAINT` arriving while not `Live` without an armed `pending_live`
                        // (`Event::Reconnected` or `EVENT link { state: "live" }` always precedes
                        // a fresh `REPAINT`) is stale/late and must NOT redraw old cells over a
                        // cleared card.
                        let may_paint = pending_live.is_some() || conn_state.is_live();
                        if !may_paint {
                            crate::trace::note(&session_id, || {
                                format!(
                                    "ignore repaint {cols}x{rows} while {:?}",
                                    conn_state.title_pill()
                                )
                            });
                            continue;
                        }
                        if !visible {
                            if can_pause_vt_while_hidden(&shared) {
                                skipped_while_hidden = true;
                                if let Some((instance, generation)) = pending_live.take() {
                                    shared.pending_live.store(false, Ordering::Release);
                                    conn_state = PanelConnState::Live {
                                        instance,
                                        generation,
                                    };
                                    meta_dirty = true;
                                    coalescer.mark_immediate();
                                }
                                continue;
                            }
                            // Peer refused `repaint`: apply `REPAINT` into `Vt` while hidden so
                            // `panel_shown` can publish the live screen immediately via `vt.fill`.
                            crate::trace::note(&session_id, || {
                                format!(
                                    "repaint(hidden) {cols}x{rows} view={view} {}B",
                                    bytes.len()
                                )
                            });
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
                            skipped_while_hidden = false;
                            screen_dirty_while_hidden = true;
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
                            coalescer.mark_immediate();
                            continue;
                        }
                        crate::trace::note(&session_id, || {
                            format!("repaint {cols}x{rows} view={view} {}B", bytes.len())
                        });
                        parsed_this_batch += bytes.len() as u64;
                        {
                            // Rebuild a clean `Vt` on every `REPAINT` so no truncated escape
                            // sequence, dynamic colour override, or un-reset DEC mode from before
                            // a lag resync or brain crash can bleed across the repaint boundary.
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
                        skipped_while_hidden = false;
                        screen_dirty_while_hidden = false;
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
                            // A live repaint already carries any scrollback rows `termd` pulled
                            // onto the active grid, so cancel any pending post-resize repaint.
                            grow_repaint_due = None;
                        }
                        // Every `REPAINT` is a single authoritative snapshot from `termd`
                        // (initial attach, scrollback view, reconnect, lag resync, or settled
                        // primary-grow pull-back), never a byte flood: publish immediately.
                        coalescer.mark_immediate();
                    }
                    Event::Size { cols, rows, .. } => {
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
                        if !visible {
                            screen_dirty_while_hidden = true;
                        }
                        coalescer.note_resize(Instant::now());
                        // Measure against the resized screen (a narrower one truncates its
                        // lines), unless the program has already started its redraw.
                        if !output_since_resize_ask {
                            text_at_resize =
                                vt_text_weight(&vt_mutex.lock().expect("vt mutex poisoned"));
                        }
                        // A primary-screen terminal that grows `cols` or `rows` pulls history
                        // rows out of the daemon's scrollback, and a raw subscriber needs a
                        // `REPAINT` to see them. A protocol 1.6 daemon (PROTOCOL.md `resize`,
                        // the T2 fix) sends one itself right after `size` whenever there is
                        // scrollback to pull, and a `size` it sends alone pulled nothing: asking
                        // it is never needed, and until 2026-11-27 this still asked once per
                        // drag, for a second copy of the screen it had just sent. A 1.5 daemon
                        // sends `size` alone either way, so: debounce and ask once after the
                        // drag settles (`grow_repaint_settle`) rather than on every
                        // intermediate step. Never on the alternate screen, where the program
                        // redraws itself. The daemon is asked for its protocol here, not once:
                        // an upgrade can change the brain under a live session.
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
                                        inbox: Arc::clone(&inbox),
                                    });
                                }
                            } else {
                                grow_repaint_due =
                                    Some(Instant::now() + policy.grow_repaint_settle);
                            }
                        }
                    }
                    Event::Title { title, .. } => {
                        if osc_title != title {
                            osc_title = title;
                            meta_dirty = true;
                            coalescer.mark_dirty();
                        }
                    }
                    Event::Modes { mouse_sgr: sgr, .. } => {
                        if mouse_sgr != sgr {
                            mouse_sgr = sgr;
                            meta_dirty = true;
                            coalescer.mark_dirty();
                        }
                    }
                    Event::Bell { .. } => {
                        bell_delta += 1;
                        meta_dirty = true;
                        coalescer.mark_dirty();
                    }
                    Event::Pwd { pwd: next_pwd, .. } => {
                        if pwd.as_deref() != Some(next_pwd.as_str()) {
                            pwd = Some(next_pwd);
                            meta_dirty = true;
                            coalescer.mark_dirty();
                        }
                    }
                    Event::Role {
                        role,
                        reason,
                        wire_seq,
                        ..
                    } => {
                        if role == Role::Watch {
                            pending_recall = None;
                            clear_cached_lease = true;
                        }
                        if role_override
                            .as_ref()
                            .is_none_or(|(_, _, prev_seq)| wire_seq >= *prev_seq)
                        {
                            role_override = Some((role, reason, wire_seq));
                            meta_dirty = true;
                            coalescer.mark_immediate();
                        }
                    }
                    Event::Owner { owner, .. } => {
                        owner_override = Some(owner);
                        meta_dirty = true;
                        coalescer.mark_dirty();
                    }
                    Event::Writer { writer, .. } => {
                        writer_override = Some(writer);
                        meta_dirty = true;
                        coalescer.mark_dirty();
                    }
                    Event::Lagged { .. } => {
                        crate::trace::note(&session_id, || "lagged".to_string());
                        // `termd-client` already triggers a repaint and `termd` pushes resync
                        // state; wait for the incoming `Repaint` to replace the screen cleanly.
                    }
                    Event::Exit {
                        code, signal, seq, ..
                    } => {
                        exit_info = Some(ExitInfo { code, signal, seq });
                        meta_dirty = true;
                        coalescer.mark_immediate();
                    }
                    Event::Closed { .. } => {
                        closed = true;
                        pending_live = None;
                        pending_recall = None;
                        shared.pending_live.store(false, Ordering::Release);
                        owner_override = Some(None);
                        writer_override = Some(None);
                        clear_cached_lease = true;
                        // Preserve an existing `Ended` state (for example a remote dismissible
                        // `[exited]` card with exact `ended_at_ms` / `exit`) so a subsequent
                        // `Event::Closed` from bridge cleanup or `NO_TERMINAL` re-subscribe never
                        // downgrades `dismissible: true` to `false` and unmounts a kept card.
                        if !conn_state.is_ended() {
                            let dismissible = shared.dismissible_on_close.load(Ordering::Acquire);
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
                                );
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
                            pending_live = None;
                            shared.pending_live.store(false, Ordering::Release);
                            owner_override = Some(None);
                            writer_override = Some(None);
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
                            if gen > 0 {
                                lease_check_gen = Some(gen);
                                meta_dirty = true;
                            }
                            pending_live = Some((instance.unwrap_or_default(), gen));
                            shared.pending_live.store(true, Ordering::Release);
                        }
                    }
                    Event::Disconnected { code, message, .. } => {
                        if !conn_state.is_ended() {
                            pending_live = None;
                            shared.pending_live.store(false, Ordering::Release);
                            owner_override = Some(None);
                            writer_override = Some(None);
                            // On a mux socket, `NAMESPACE_RESET` means the local bus bridge
                            // restarted (`BusDropped`), NOT that the remote `g3d-termd` instance
                            // reset: keep `cached_lease` so `MuxSubKind::Resubscribe` can recall
                            // it if the remote terminal is still on the same generation.
                            let is_mux = hub_weak
                                .upgrade()
                                .is_some_and(|h| h.termd_handle().welcome().has_feature("mux"));
                            if !is_mux
                                && matches!(
                                    code.as_deref(),
                                    Some(code::EXITING | code::NAMESPACE_RESET)
                                )
                            {
                                clear_cached_lease = true;
                                pending_recall = None;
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
                                Some(code::UNAVAILABLE) => PanelConnState::Lost {
                                    reason: LostReason::HostUnreachable,
                                    host: None,
                                    detail: message,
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
                            );
                            meta_dirty = true;
                            coalescer.mark_immediate();
                        }
                    }
                    Event::Link { link, .. } => match link.state {
                        LinkState::Live {
                            instance,
                            generation,
                        } => {
                            let (prev_inst, prev_gen) = match &conn_state {
                                PanelConnState::Live {
                                    instance: i,
                                    generation: g,
                                } => (i.clone(), *g),
                                _ => (String::new(), 0),
                            };
                            let inst = instance.unwrap_or(prev_inst);
                            let gen = generation.unwrap_or(prev_gen);
                            if gen > 0 {
                                lease_check_gen = Some(gen);
                                meta_dirty = true;
                            }
                            if conn_state.is_live() {
                                let next = PanelConnState::Live {
                                    instance: inst,
                                    generation: gen,
                                };
                                if conn_state != next {
                                    conn_state = next;
                                    meta_dirty = true;
                                    coalescer.mark_immediate();
                                } else if clear_cached_lease || lease_check_gen.is_some() {
                                    coalescer.mark_immediate();
                                }
                            } else {
                                // `EVENT link {state:"live"}` always precedes `REPAINT`; hold
                                // `(instance, generation)` so `REPAINT` swaps state + live cells
                                // atomically in one publish.
                                pending_live = Some((inst, gen));
                                shared.pending_live.store(true, Ordering::Release);
                                if clear_cached_lease || lease_check_gen.is_some() {
                                    coalescer.mark_immediate();
                                }
                            }
                        }
                        LinkState::Reconnecting { reason } => {
                            pending_live = None;
                            shared.pending_live.store(false, Ordering::Release);
                            owner_override = Some(None);
                            writer_override = Some(None);
                            conn_state = PanelConnState::Reconnecting {
                                reason: ReconnectReason::from_wire(reason.as_deref()),
                                host: link.host,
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
                            );
                            meta_dirty = true;
                            coalescer.mark_immediate();
                        }
                        LinkState::Lost { reason, message } => {
                            pending_live = None;
                            shared.pending_live.store(false, Ordering::Release);
                            owner_override = Some(None);
                            writer_override = Some(None);
                            let parsed_reason = LostReason::from_wire(reason.as_deref());
                            if parsed_reason == LostReason::NamespaceReset {
                                clear_cached_lease = true;
                                pending_recall = None;
                            }
                            conn_state = PanelConnState::Lost {
                                reason: parsed_reason,
                                host: link.host,
                                detail: message.unwrap_or_default(),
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
                            );
                            meta_dirty = true;
                            coalescer.mark_immediate();
                        }
                        LinkState::Ended {
                            ended_at_ms,
                            ended_at_approx,
                            exit,
                        } => {
                            pending_live = None;
                            pending_recall = None;
                            shared.pending_live.store(false, Ordering::Release);
                            owner_override = Some(None);
                            writer_override = Some(None);
                            clear_cached_lease = true;
                            let panel_exit = exit
                                .map(|ex| PanelExitInfo {
                                    code: ex.code,
                                    signal: ex.signal,
                                })
                                .or_else(|| {
                                    exit_info.as_ref().map(|e| PanelExitInfo {
                                        code: e.code,
                                        signal: e.signal.clone(),
                                    })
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
                                ended_at_ms,
                                ended_at_approx,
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
                            );
                            meta_dirty = true;
                            coalescer.mark_immediate();
                        }
                    },
                    _ => {}
                }
            }
            if parsed_this_batch > 0 {
                shared
                    .bytes_parsed
                    .fetch_add(parsed_this_batch, Ordering::Relaxed);
            }
        }

        // Evaluate any armed lease recall ONLY once `conn_state` is `Live` (after `REPAINT` has
        // landed in strict FIFO wire order behind `EVENT link live` and any same-write `EVENT role
        // watch`) and all queued wire events are drained, checking the effective role at dispatch
        // time (both worker state and wire-ordered `termd.handle_role`).
        if let PanelConnState::Live { generation, .. } = &conn_state {
            if pending_recall.is_some() && !inbox.has_queued_items() {
                let lease = pending_recall.take().expect("checked above");
                let effective_role =
                    role_override
                        .as_ref()
                        .map(|(r, _, _)| *r)
                        .unwrap_or_else(|| {
                            shared
                                .published
                                .lock()
                                .expect("published mutex poisoned")
                                .meta
                                .role
                        });
                let wire_is_watch = hub_weak
                    .upgrade()
                    .is_some_and(|h| h.termd_handle().handle_role(handle) == Some(Role::Watch));
                if effective_role == Role::Watch || wire_is_watch {
                    clear_cached_lease = true;
                    meta_dirty = true;
                    coalescer.mark_immediate();
                } else {
                    try_dispatch_worker_recall(
                        lease,
                        visible,
                        *generation,
                        handle,
                        &session_id,
                        &shared,
                        &hub_weak,
                        &mut clear_cached_lease,
                    );
                    if clear_cached_lease {
                        meta_dirty = true;
                        coalescer.mark_immediate();
                    }
                }
            }
        }

        if inbox.take_repaint_refused_if_drained()
            && conn_state.is_live()
            && !closed
            && skipped_while_hidden
        {
            // Keep `skipped_while_hidden = true` while resubscribe is in flight so post-gap
            // `Event::Output` never feeds into the pre-gap `Vt`. If `!conn_state.is_live()`
            // (for example `unavailable` after `EVENT link reconnecting`), wait for `EVENT link
            // live` + `REPAINT` instead of resubscribing.
            shared.needs_resubscribe.store(true, Ordering::Release);
            shared.has_news.store(true, Ordering::Release);
            wake();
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
                            inbox: Arc::clone(&inbox),
                        });
                    }
                }
            }
        }

        let sync_active = {
            let vt = vt_mutex.lock().expect("vt mutex poisoned");
            vt.synchronized_output()
        };

        let now = Instant::now();
        let decision = coalescer.poll(
            now,
            (sync_active || clear_awaits_frame)
                && !closed
                && exit_info.is_none()
                && conn_state.is_live(),
        );
        // A program that redraws on SIGWINCH by erasing first: while the resize hold lasts, a
        // screen that has lost most of its text (under 40% of what it held at the resize) is
        // held until the program paints again; the last whole screen stays up meanwhile. agy
        // erases all but a line or two, so "blank" alone is not the test.
        let decision = match (decision, coalescer.resize_hold_until(now)) {
            (PublishDecision::PublishNow, Some(until))
                if text_at_resize > 0
                    && !closed
                    && exit_info.is_none()
                    && conn_state.is_live()
                    && vt_text_weight(&vt_mutex.lock().expect("vt mutex poisoned")) * 5
                        < text_at_resize * 2 =>
            {
                PublishDecision::WaitUntil(until.min(now + policy.interval))
            }
            (d, _) => d,
        };
        match decision {
            PublishDecision::PublishNow => {
                crate::trace::note(&session_id, || {
                    let vt = vt_mutex.lock().expect("vt mutex poisoned");
                    format!(
                        "publish text={} sync={} clear_hold={clear_awaits_frame} resize_hold={}",
                        vt_text_weight(&vt),
                        vt.synchronized_output(),
                        coalescer.resize_hold_until(Instant::now()).is_some()
                    )
                });
                publish_snapshot(
                    &vt_mutex,
                    &mut working_screen,
                    &mut fill_scratch,
                    &shared,
                    &mut osc_title,
                    &mut prev_vt_title,
                    &pwd,
                    mouse_sgr,
                    viewing_scrollback,
                    &mut view_offset_zeroed,
                    &mut bell_delta,
                    &mut vt_errors_since_publish,
                    &mut role_override,
                    &mut owner_override,
                    &mut writer_override,
                    &mut clear_cached_lease,
                    &mut lease_check_gen,
                    &conn_state,
                    visible,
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
                    // Inbox closed while dirty bytes remain: flush final state before exiting.
                    publish_snapshot(
                        &vt_mutex,
                        &mut working_screen,
                        &mut fill_scratch,
                        &shared,
                        &mut osc_title,
                        &mut prev_vt_title,
                        &pwd,
                        mouse_sgr,
                        viewing_scrollback,
                        &mut view_offset_zeroed,
                        &mut bell_delta,
                        &mut vt_errors_since_publish,
                        &mut role_override,
                        &mut owner_override,
                        &mut writer_override,
                        &mut clear_cached_lease,
                        &mut lease_check_gen,
                        &conn_state,
                        visible,
                        screen_cleared,
                        &mut cleared_for_delta,
                        &exit_info,
                        closed,
                        &last_error,
                        &mut meta_dirty,
                        wake.as_ref(),
                    );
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
    reason = "clears worker-local VT and screen state in place when leaving Live"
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
) {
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

/// Releases an awaited outside-frame clear hold when the coalescer's `sync_timeout` safety
/// ceiling fires. Only resets `uses_sync_frames` when no DEC 2026 frame is currently open
/// (`!sync_active`), so a slow open `?2026h` repaint frame does not forget that the program
/// uses synchronized output.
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

/// Follows one `OUTPUT` payload for the synchronized-output clear hold: `uses_sync` once the
/// program has begun a DEC 2026 frame, and `awaiting` from a clear (`ESC[2J`) outside a frame
/// until the next frame's end (`ESC[?2026l`). `in_frame` is whether the payload starts inside
/// a frame an earlier one began. Escapes split across payloads are missed; the
/// coalescer's sync timeout bounds a hold that never sees its end.
fn clear_opens_frame(bytes: &[u8], in_frame: bool, uses_sync: &mut bool, awaiting: &mut bool) {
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
    // Walk the three in order: a frame's begin and end bracket it, a clear outside one opens
    // the hold, and an end closes it.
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

/// How much text `vt`'s screen shows: its visible non-space characters.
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
    reason = "borrows worker local state fields cleanly without allocating an intermediate struct per frame"
)]
fn publish_snapshot(
    vt_mutex: &Arc<Mutex<Vt>>,
    working_screen: &mut Screen,
    fill_scratch: &mut PendingFillDelta,
    shared: &Arc<SessionShared>,
    osc_title: &mut String,
    prev_vt_title: &mut String,
    pwd: &Option<String>,
    mouse_sgr: bool,
    viewing_scrollback: bool,
    view_offset_zeroed: &mut bool,
    bell_delta: &mut u64,
    vt_errors_since_publish: &mut u64,
    role_override: &mut Option<(Role, Option<String>, u64)>,
    owner_override: &mut Option<Option<OwnerInfo>>,
    writer_override: &mut Option<Option<WriterInfo>>,
    clear_cached_lease: &mut bool,
    lease_check_gen: &mut Option<u64>,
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
    let (mut screen_changed, cursor_color) = if !publish_screen {
        (false, None)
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
        // Disconnected or remote-ended panels stay completely blank (no ghost text, cursor hidden)
        // until `REPAINT` returns them to `Live`. Still drain any VT errors parsed before the
        // leave-live transition so they are never lost on `Ended` or misattributed after reconnect.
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
        if *osc_title != working_screen.title {
            osc_title.clone_from(&working_screen.title);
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
    if publish_screen && slot.meta.modes != slot.screen.modes {
        slot.meta.modes = slot.screen.modes;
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
    if slot.meta.scrollback.viewing != viewing_scrollback {
        slot.meta.scrollback.viewing = viewing_scrollback;
        metadata_updated = true;
    }
    if *view_offset_zeroed {
        *view_offset_zeroed = false;
        if slot.meta.scrollback.offset != 0 {
            slot.meta.scrollback.offset = 0;
            metadata_updated = true;
        }
    }
    let at_bottom = slot.meta.scrollback.offset == 0 && !slot.meta.scrollback.viewing;
    if slot.meta.scrollback.at_bottom != at_bottom {
        slot.meta.scrollback.at_bottom = at_bottom;
        metadata_updated = true;
    }
    if *bell_delta > 0 {
        slot.meta.bell_total += *bell_delta;
        *bell_delta = 0;
        metadata_updated = true;
    }
    if let Some((new_role, reason, ev_seq)) = role_override.take() {
        if ev_seq >= slot.meta.role_seq {
            let prev_seq = slot.meta.role_seq;
            slot.meta.role_seq = ev_seq;
            let prev_role = slot.meta.role;
            if prev_role != new_role {
                slot.meta.role = new_role;
                metadata_updated = true;
            }
            if slot.meta.role_reason != reason || (ev_seq > prev_seq && reason.is_some()) {
                slot.meta.role_reason = reason;
                metadata_updated = true;
            }
            if new_role != Role::Own {
                if slot.meta.transient_own || slot.meta.cached_lease.is_some() {
                    slot.meta.transient_own = false;
                    slot.meta.cached_lease = None;
                    metadata_updated = true;
                }
            } else if prev_role != Role::Own {
                let next_transient = slot.meta.cached_lease.is_some();
                if slot.meta.transient_own != next_transient {
                    slot.meta.transient_own = next_transient;
                    metadata_updated = true;
                }
            }
        }
    }
    if let Some(next_owner) = owner_override.take() {
        if slot.meta.owner != next_owner {
            slot.meta.owner = next_owner;
            metadata_updated = true;
        }
    }
    if let Some(next_writer) = writer_override.take() {
        if slot.meta.last_writer != next_writer {
            slot.meta.last_writer = next_writer;
            metadata_updated = true;
        }
    }
    if std::mem::take(clear_cached_lease)
        && (slot.meta.cached_lease.take().is_some() || slot.meta.transient_own)
    {
        slot.meta.transient_own = false;
        metadata_updated = true;
    }
    let active_gen = lease_check_gen.take().or(match conn_state {
        PanelConnState::Live { generation, .. } if *generation > 0 => Some(*generation),
        _ => None,
    });
    if let Some(gen) = active_gen {
        if slot
            .meta
            .cached_lease
            .as_ref()
            .is_some_and(|l| l.generation != gen)
        {
            slot.meta.cached_lease = None;
            slot.meta.transient_own = false;
            metadata_updated = true;
        }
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

fn is_role_reply_current(
    termd: &TermdHandle,
    handle: u32,
    reply_seq: u64,
    meta_role_seq: u64,
) -> bool {
    reply_seq > 0 && reply_seq >= meta_role_seq && termd.handle_role_seq(handle) == Some(reply_seq)
}

fn is_release_error_current(
    termd: &TermdHandle,
    handle: u32,
    pre_seq: u64,
    reply_seq: u64,
    meta_role_seq: u64,
) -> bool {
    if reply_seq > 0 {
        reply_seq >= meta_role_seq
            && termd
                .handle_role_seq(handle)
                .is_some_and(|cur| cur <= reply_seq)
    } else {
        meta_role_seq <= pre_seq
            && termd
                .handle_role_seq(handle)
                .is_none_or(|cur| cur <= pre_seq)
    }
}

fn apply_release_error(
    meta: &mut PublishedMeta,
    termd: &TermdHandle,
    handle: u32,
    pre_seq: u64,
    reply_seq: u64,
    err: &Error,
) -> bool {
    if err.is_code(code::NOT_OWNER) {
        if is_role_reply_current(termd, handle, reply_seq, meta.role_seq) {
            meta.role_seq = reply_seq;
            let mut changed = meta.cached_lease.take().is_some();
            if meta.role == Role::Own || meta.transient_own {
                meta.role = Role::Attach;
                meta.role_reason = None;
                meta.transient_own = false;
                changed = true;
            }
            return changed;
        }
        // `tracked.role` was already non-`Own` (for example downgraded to `Watch` or `Attach` by
        // a preceding `EVENT role`): do not promote `Watch` to `Attach` or advance `meta.role_seq`
        // past that queued `Event::Role`, just drop any stale lease/transient flag if current.
        if !is_release_error_current(termd, handle, pre_seq, reply_seq, meta.role_seq) {
            return false;
        }
        let mut changed = meta.cached_lease.take().is_some();
        if meta.transient_own {
            meta.transient_own = false;
            changed = true;
        }
        return changed;
    }
    if !is_release_error_current(termd, handle, pre_seq, reply_seq, meta.role_seq) {
        return false;
    }
    let mut changed = meta.cached_lease.take().is_some();
    if reply_seq > 0
        && !err.is_code(code::TOO_LARGE)
        && !err.is_code(code::BUSY)
        && meta.transient_own
    {
        meta.transient_own = false;
        changed = true;
    }
    changed
}

fn apply_take_reply(meta: &mut PublishedMeta, opts: &TakeOptions, reply: &TakeReply) {
    meta.role = reply.role;
    meta.role_reason = None;
    if reply.role == Role::Own {
        let is_transient = reply.transient.unwrap_or(opts.transient);
        meta.transient_own = is_transient;
        if is_transient {
            let gen = reply
                .generation
                .or(match &meta.conn_state {
                    PanelConnState::Live { generation, .. } if *generation > 0 => Some(*generation),
                    _ => None,
                })
                .unwrap_or(0);
            if let Some(token) = reply.lease.clone().or_else(|| opts.lease.clone()) {
                let size = reply
                    .cols
                    .zip(reply.rows)
                    .or(opts.size)
                    .or_else(|| meta.cached_lease.as_ref().and_then(|l| l.size));
                meta.cached_lease = Some(CachedLease {
                    generation: gen,
                    lease: token,
                    size,
                });
            }
        } else {
            meta.cached_lease = None;
        }
    } else {
        meta.transient_own = false;
        meta.cached_lease = None;
    }
}

/// Incrementally synchronises `src` into `dst`, copying only rows whose `row_gen` or `wrapped`
/// changed and reusing `dst`'s allocations. Preserves `src.row_gen` verbatim and advances
/// `dst.generation` monotonically so downstream GPU cell renderers upload only dirty row ranges.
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
                    let take_opts = TakeOptions::default();
                    match termd.take_with_seq(handle, &take_opts) {
                        Ok((reply, reply_seq)) => {
                            let new_role = reply.role;
                            let mut guard =
                                shared.published.lock().expect("published mutex poisoned");
                            let mut notify_window = false;
                            if is_role_reply_current(&termd, handle, reply_seq, guard.meta.role_seq)
                            {
                                guard.meta.role_seq = reply_seq;
                                if guard.meta.role_reason.take().is_some() {
                                    guard.meta.meta_gen += 1;
                                    notify_window = true;
                                }
                                if guard.meta.role != new_role {
                                    guard.meta.role = new_role;
                                    guard.meta.meta_gen += 1;
                                    notify_window = true;
                                }
                                if new_role == Role::Own
                                    && (guard.meta.transient_own
                                        || guard.meta.cached_lease.is_some())
                                {
                                    guard.meta.transient_own = false;
                                    guard.meta.cached_lease = None;
                                    guard.meta.meta_gen += 1;
                                    notify_window = true;
                                }
                            }
                            if new_role != Role::Own {
                                log::debug!(
                                    "terminal {id}: take returned {new_role:?}; skipping resize"
                                );
                                guard
                                    .pending_notices
                                    .push("owned by another viewer".to_owned());
                                drop(guard);
                                shared.has_news.store(true, Ordering::Release);
                                wake();
                                continue;
                            }
                            drop(guard);
                            if notify_window {
                                shared.has_news.store(true, Ordering::Release);
                                wake();
                            }
                        }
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
                if let Err((e, reply_seq)) = termd.resize_with_seq(handle, cols, rows) {
                    log::warn!("terminal {id}: resize to {cols}x{rows} was refused: {e}");
                    let mut notify = false;
                    let mut guard = shared.published.lock().expect("published mutex poisoned");
                    if e.is_code(code::NOT_OWNER)
                        && is_role_reply_current(&termd, handle, reply_seq, guard.meta.role_seq)
                    {
                        guard.meta.role_seq = reply_seq;
                        if guard.meta.role == Role::Own {
                            guard.meta.role = Role::Attach;
                            guard.meta.role_reason = None;
                            guard.meta.meta_gen += 1;
                            notify = true;
                        }
                        if guard.meta.transient_own || guard.meta.cached_lease.is_some() {
                            guard.meta.transient_own = false;
                            guard.meta.cached_lease = None;
                            guard.meta.meta_gen += 1;
                            notify = true;
                        }
                    }
                    if matches!(
                        e.code(),
                        Some(code::NOT_OWNER | code::TOO_LARGE | code::READ_ONLY | code::OWNED)
                    ) {
                        guard.pending_take_refusals.push(TakeRefusal {
                            code: e.code().unwrap_or("error").to_owned(),
                            message: e.to_string(),
                            owner: e.owner().cloned(),
                        });
                        notify = true;
                    }
                    drop(guard);
                    if notify {
                        shared.has_news.store(true, Ordering::Release);
                        wake();
                    }
                }
            }
            AsyncCmd::View {
                handle,
                id,
                view,
                shared,
                wake,
            } => match termd.view(handle, view) {
                Ok(reply) => {
                    let mut guard = shared.published.lock().expect("published mutex poisoned");
                    guard.meta.scrollback.offset = reply.offset;
                    guard.meta.scrollback.max = reply.max;
                    if reply.offset == 0 {
                        guard.meta.scrollback.viewing = false;
                    }
                    guard.meta.scrollback.at_bottom =
                        guard.meta.scrollback.offset == 0 && !guard.meta.scrollback.viewing;
                    guard.meta.meta_gen += 1;
                    drop(guard);
                    shared.has_news.store(true, Ordering::Release);
                    wake();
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
                if let Err((e, link_live_at_reply)) = termd.repaint_with_link_live(handle) {
                    if !id.is_empty() {
                        log::warn!("terminal {id}: repaint was refused: {e}");
                    }
                    if matches!(e, Error::Disconnected { .. }) {
                        continue;
                    }
                    // `unavailable` after wire-ordered `EVENT link` left `Live` (sampled inside
                    // the reader thread at the exact `REPLY` frame, before any following `EVENT
                    // link live` in the same read batch can flip it back) means the handle was
                    // already non-live: keep skipping and wait for `EVENT link live` + `REPAINT`.
                    // By contrast, `unavailable` while the handle was still live on the wire,
                    // `failed` (transient error on a live handle), `unsupported`/`unknown_op`, or
                    // any other wire refusal notifies the worker to recover via resubscribe.
                    if e.is_code(code::UNAVAILABLE) && !link_live_at_reply {
                        continue;
                    }
                    if e.is_code(code::UNSUPPORTED) || e.is_code(code::UNKNOWN_OP) {
                        shared.repaint_unsupported.store(true, Ordering::Release);
                    }
                    inbox.note_repaint_refused();
                }
            }
            AsyncCmd::Take {
                handle,
                id,
                opts,
                silent_refusal,
                shared,
                wake,
            } => {
                if opts.recall && termd.handle_role(handle) == Some(Role::Watch) {
                    let mut guard = shared.published.lock().expect("published mutex poisoned");
                    let changed =
                        guard.meta.cached_lease.take().is_some() || guard.meta.transient_own;
                    guard.meta.transient_own = false;
                    if changed {
                        guard.meta.meta_gen += 1;
                    }
                    drop(guard);
                    if changed {
                        shared.has_news.store(true, Ordering::Release);
                        wake();
                    }
                    continue;
                }
                match termd.take_with_seq(handle, &opts) {
                    Ok((reply, reply_seq)) => {
                        let mut guard = shared.published.lock().expect("published mutex poisoned");
                        let applied =
                            is_role_reply_current(&termd, handle, reply_seq, guard.meta.role_seq);
                        if applied {
                            guard.meta.role_seq = reply_seq;
                            apply_take_reply(&mut guard.meta, &opts, &reply);
                            guard.meta.meta_gen += 1;
                        }
                        drop(guard);
                        if applied {
                            shared.has_news.store(true, Ordering::Release);
                            wake();
                        }
                    }
                    Err(e) => {
                        log::debug!("terminal {id}: take was refused: {e}");
                        let mut guard = shared.published.lock().expect("published mutex poisoned");
                        let mut notify = false;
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
                            && (guard.meta.cached_lease.take().is_some()
                                || guard.meta.transient_own)
                        {
                            guard.meta.transient_own = false;
                            guard.meta.meta_gen += 1;
                            notify = true;
                        }
                        if let Some(owner) = e.owner().cloned() {
                            if guard.meta.owner.as_ref() != Some(&owner) {
                                guard.meta.owner = Some(owner);
                                guard.meta.meta_gen += 1;
                                notify = true;
                            }
                        }
                        if !silent_refusal {
                            guard.pending_take_refusals.push(TakeRefusal {
                                code: e.code().unwrap_or("error").to_owned(),
                                message: e.to_string(),
                                owner: e.owner().cloned(),
                            });
                            notify = true;
                        }
                        drop(guard);
                        if notify {
                            shared.has_news.store(true, Ordering::Release);
                            wake();
                        }
                    }
                }
            }
            AsyncCmd::Release {
                handle,
                id,
                restore,
                shared,
                wake,
            } => {
                let pre_seq = termd.handle_role_seq(handle).unwrap_or(0);
                match termd.release_with_seq(handle, restore) {
                    Ok((reply, reply_seq)) => {
                        let mut guard = shared.published.lock().expect("published mutex poisoned");
                        let applied =
                            is_role_reply_current(&termd, handle, reply_seq, guard.meta.role_seq);
                        if applied {
                            guard.meta.role_seq = reply_seq;
                            guard.meta.role = reply.role;
                            guard.meta.role_reason = None;
                            guard.meta.transient_own = false;
                            guard.meta.cached_lease = None;
                            guard.meta.meta_gen += 1;
                        }
                        drop(guard);
                        if applied {
                            shared.has_news.store(true, Ordering::Release);
                            wake();
                        }
                    }
                    Err((e, reply_seq)) => {
                        let mut guard = shared.published.lock().expect("published mutex poisoned");
                        if apply_release_error(
                            &mut guard.meta,
                            &termd,
                            handle,
                            pre_seq,
                            reply_seq,
                            &e,
                        ) {
                            guard.meta.meta_gen += 1;
                            drop(guard);
                            shared.has_news.store(true, Ordering::Release);
                            wake();
                        }
                        log::debug!("terminal {id}: release was refused: {e}");
                    }
                }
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
            AsyncCmd::Kill { id } => {
                if let Err(e) = termd.kill(&id) {
                    log::warn!("terminal {id}: kill was refused: {e}");
                }
            }
            AsyncCmd::Unsubscribe { handle } => {
                active_pastes.remove(&handle);
                let _ = termd.unsubscribe(handle);
            }
            AsyncCmd::Probe { reason } => {
                if let Err(e) = termd.probe(reason.as_deref()) {
                    log::debug!("termd probe ({reason:?}) failed: {e}");
                }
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

fn apply_status_scrollback(
    published_meta: &mut PublishedMeta,
    front_meta: &mut PublishedMeta,
    scrollback_rows: u64,
) {
    let next_max = scrollback_rows.max(published_meta.scrollback.offset);
    if published_meta.scrollback.max != next_max {
        published_meta.scrollback.max = next_max;
    }
    let front_max = scrollback_rows.max(front_meta.scrollback.offset);
    if front_meta.scrollback.max != front_max {
        front_meta.scrollback.max = front_max;
    }
}

#[cfg(test)]
mod tests {

    /// agy, after a resize: a clear outside any frame, then its repaint in a frame of its own,
    /// arriving as separate payloads (the frame itself split across two). The clear holds from
    /// its payload until the frame's end; a program that never used frames is not held; and a
    /// clear inside a frame needs no hold of its own.
    #[test]
    fn a_clear_outside_a_sync_frame_holds_until_the_next_frame_ends() {
        let (mut uses, mut awaiting) = (false, false);
        // A frame seen: the program uses them.
        clear_opens_frame(b"\x1b[?2026hhi\x1b[?2026l", false, &mut uses, &mut awaiting);
        assert!(uses && !awaiting);
        // The lone clear: the hold opens.
        clear_opens_frame(b"\x1b[2J\x1b[3J", false, &mut uses, &mut awaiting);
        assert!(awaiting);
        // The repaint's first half begins a frame: still holding.
        clear_opens_frame(b"\x1b[?2026h\x1b[Jrow one", false, &mut uses, &mut awaiting);
        assert!(awaiting);
        // Its second half ends the frame: the hold ends with it.
        clear_opens_frame(b"row two\x1b[?2026l", true, &mut uses, &mut awaiting);
        assert!(!awaiting);
        // A clear inside a frame (one an earlier payload began) opens no hold.
        clear_opens_frame(b"\x1b[2Jrepaint", true, &mut uses, &mut awaiting);
        assert!(!awaiting);
        // A clear and its whole frame in one payload: nothing left to hold.
        clear_opens_frame(
            b"\x1b[2J\x1b[?2026hall\x1b[?2026l",
            false,
            &mut uses,
            &mut awaiting,
        );
        assert!(!awaiting);
        // A program that never began a frame: its clear is just a clear.
        let (mut plain_uses, mut plain_awaiting) = (false, false);
        clear_opens_frame(b"\x1b[2J", false, &mut plain_uses, &mut plain_awaiting);
        assert!(!plain_uses && !plain_awaiting);
    }

    #[test]
    fn safety_timeout_drops_uses_sync_only_when_no_frame_is_open() {
        // Plain shell `clear` after a sync program exited (`sync_active = false`):
        // drops both `clear_awaits_frame` and `uses_sync_frames`.
        let (mut uses, mut awaiting) = (true, true);
        release_clear_hold_on_safety_timeout(false, &mut uses, &mut awaiting);
        assert!(!awaiting);
        assert!(!uses);

        // Slow repaint frame already opened `?2026h` (`sync_active = true`):
        // releases `clear_awaits_frame` but preserves `uses_sync_frames`.
        let (mut uses, mut awaiting) = (true, true);
        release_clear_hold_on_safety_timeout(true, &mut uses, &mut awaiting);
        assert!(!awaiting);
        assert!(
            uses,
            "an open DEC 2026 frame hitting safety timeout must keep uses_sync_frames"
        );
    }

    use super::*;

    fn dummy_shared() -> Arc<SessionShared> {
        Arc::new(SessionShared {
            published: Mutex::new(PublishedSlot {
                screen: Screen::new(80, 24),
                meta: PublishedMeta {
                    osc_title: String::new(),
                    pwd: None,
                    modes: Modes::default(),
                    mouse_sgr: false,
                    cursor_color: 0,
                    scrollback: ScrollbackState::default(),
                    bell_total: 0,
                    role: Role::Own,
                    role_reason: None,
                    role_seq: 0,
                    owner: None,
                    last_writer: None,
                    transient_own: false,
                    cached_lease: None,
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
            resize_asked: AtomicBool::new(false),
            pending_live: AtomicBool::new(false),
            dismissible_on_close: AtomicBool::new(false),
            visible: AtomicBool::new(true),
            repaint_unsupported: AtomicBool::new(false),
            needs_resubscribe: AtomicBool::new(false),
        })
    }

    #[test]
    fn a_daemon_repaints_after_a_grow_from_protocol_1_6_on() {
        for (proto, repaints) in [
            ([1, 0], false),
            ([1, 4], false),
            ([1, 5], false),
            ([1, 6], true),
            ([1, 7], true),
            ([1, 60], true),
            ([2, 0], true),
            ([0, 9], false),
        ] {
            assert_eq!(
                daemon_repaints_after_grow(proto),
                repaints,
                "protocol {proto:?}"
            );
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
                inbox: Arc::new(SessionInbox::new(4096)),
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
        assert_eq!(
            popped.len(),
            3,
            "14 resizes + 14 repaints on h1 + 1 resize on h2 -> 3 cmds"
        );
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

        // First fill: in-place rewrite on row 4 cols 2..6.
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
        // Second fill: whole-screen scroll up by 2 rows, plus rewrite on new row 2 cols 8..12
        // (same original row 4!) and new row 5 cols 0..4.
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
        // Third fill: whole-screen scroll up by 1 row with no in-place rewrites.
        acc.merge(&delta(false, 1, false, Vec::new()), 20, 6);

        let merged = acc.take().expect("accumulated delta");
        assert!(!merged.resized);
        assert_eq!(merged.scrolled_top, 3);
        assert!(!merged.within_margins);
        // Row 4 shifted up 2 -> row 2 unioned (2,6)U(8,12) = (2,12), then shifted up 1 -> row 1.
        // Row 5 shifted up 1 -> row 4.
        assert_eq!(
            merged.rewritten_cols,
            vec![(0, 0), (2, 12), (0, 0), (0, 0), (0, 4)]
        );
        assert_eq!(acc.take(), None);
    }

    #[test]
    fn fill_delta_preserves_margin_scroll_and_ors_resize_and_avoids_empty_alloc() {
        // Pure scroll without in-place rewrites keeps rewritten_cols unallocated.
        let mut pure = PendingFillDelta::default();
        pure.merge(&delta(false, 2, false, Vec::new()), 20, 6);
        pure.merge(&delta(false, 3, false, Vec::new()), 20, 6);
        let d = pure.take().expect("pure scroll");
        assert_eq!(d.scrolled_top, 5);
        assert!(!d.within_margins);
        assert_eq!(d.rewritten_cols.capacity(), 0);

        // Margin scroll followed by non-scrolling edit stays a margin scroll with spans unioned.
        let mut margin = PendingFillDelta::default();
        margin.merge(&delta(false, 0, true, vec![(0, 0), (0, 20)]), 20, 6);
        margin.merge(&delta(false, 0, false, vec![(3, 7)]), 20, 6);
        let d = margin.take().expect("margin scroll");
        assert!(d.within_margins);
        assert_eq!(d.rewritten_cols, vec![(3, 7), (0, 20)]);

        // Whole-screen scroll mixed with margin scroll stays a margin scroll and marks all rows.
        let mut mixed = PendingFillDelta::default();
        mixed.merge(&delta(false, 2, false, Vec::new()), 20, 4);
        mixed.merge(&delta(false, 0, true, vec![(0, 0), (0, 20)]), 20, 4);
        let d = mixed.take().expect("mixed");
        assert!(d.within_margins);
        assert_eq!(d.rewritten_cols, vec![(0, 20); 4]);

        // Resize ORs in either order, clears rewritten_cols, and still sums vt_errors.
        let mut resized = PendingFillDelta::default();
        let mut d1 = delta(false, 1, false, vec![(1, 5)]);
        d1.vt_errors = 2;
        let mut d2 = delta(true, 0, false, Vec::new());
        d2.vt_errors = 3;
        let mut d3 = delta(false, 0, false, vec![(0, 10)]);
        d3.vt_errors = 4;
        resized.merge(&d1, 20, 4);
        resized.merge(&d2, 30, 8);
        resized.merge(&d3, 30, 8);
        let d = resized.take().expect("resized");
        assert!(d.resized);
        assert!(d.rewritten_cols.is_empty());
        assert_eq!(d.vt_errors, 9);
    }

    #[test]
    fn sync_screen_into_copies_osc8_links_and_cursor_color_and_bumps_generation() {
        let mut src = Screen::new(20, 4);
        let mut dst = Screen::new(20, 4);
        assert!(sync_screen_into(&src, "", &mut dst) || dst.generation == src.generation);
        let g0 = dst.generation;

        // No changes -> returns false without bumping generation.
        assert!(!sync_screen_into(&src, "", &mut dst));
        assert_eq!(dst.generation, g0);

        // Mutating ONLY OSC 8 links on src must sync into dst and bump generation.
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
        let g1 = dst.generation;

        // Mutating ONLY cursor_color (OSC 12) must also sync and bump generation.
        src.cursor_color = term_cells::rgb(0xff, 0xaa, 0x00);
        assert!(sync_screen_into(&src, "", &mut dst));
        assert!(dst.generation > g1);
        assert_eq!(dst.cursor_color, src.cursor_color);
    }

    #[test]
    fn status_scrollback_update_preserves_unread_worker_meta_gen() {
        let shared = dummy_shared();
        let mut front = shared.published.lock().unwrap().meta.clone();
        let seen_meta_gen = front.meta_gen;

        // Simulate worker thread publishing `Role::Attach` (`meta_gen` 0 -> 1) before `pump()`.
        {
            let mut slot = shared.published.lock().unwrap();
            slot.meta.role = Role::Attach;
            slot.meta.meta_gen += 1;
        }

        // `DaemonEvent::Status` arrives in the same `Sessions::pump` pass with new `scrollback_rows`.
        {
            let mut slot = shared.published.lock().unwrap();
            apply_status_scrollback(&mut slot.meta, &mut front, 42);
            assert_eq!(slot.meta.scrollback.max, 42);
            assert_eq!(front.scrollback.max, 42);
            // Unread worker metadata change must still be visible (`meta_gen != seen_meta_gen`).
            assert_ne!(slot.meta.meta_gen, seen_meta_gen);
            assert_eq!(slot.meta.role, Role::Attach);
        }
    }

    #[test]
    fn stale_queued_role_event_never_clobbers_newer_take_reply_role_seq() {
        let shared = dummy_shared();
        {
            let mut slot = shared.published.lock().unwrap();
            slot.meta.role = Role::Own;
            slot.meta.role_seq = 10;
            slot.meta.transient_own = true;
            slot.meta.cached_lease = Some(CachedLease {
                generation: 1,
                lease: "L-NEW".into(),
                size: Some((60, 20)),
            });
        }

        let vt = Arc::new(Mutex::new(Vt::new(80, 24, &Theme::default())));
        let mut screen = Screen::new(80, 24);
        let mut fill_scratch = PendingFillDelta::default();
        let mut osc_title = String::new();
        let mut prev_vt_title = String::new();
        let mut view_offset_zeroed = false;
        let mut bell_delta = 0u64;
        let mut vt_errors_since_publish = 0u64;
        let mut owner_override = None;
        let mut writer_override = None;
        let mut clear_cached_lease = false;
        let mut lease_check_gen = None;
        let mut cleared_for_delta = false;
        let mut meta_dirty = true;
        let conn_state = PanelConnState::Live {
            instance: "inst".into(),
            generation: 1,
        };

        // Older queued `EVENT role attach` (`wire_seq = 9 < 10`) drained after `take` reply must
        // be ignored, preserving `Role::Own`, `transient_own`, and `cached_lease`.
        let mut stale_role = Some((Role::Attach, Some("taken".into()), 9u64));
        publish_snapshot(
            &vt,
            &mut screen,
            &mut fill_scratch,
            &shared,
            &mut osc_title,
            &mut prev_vt_title,
            &None,
            false,
            false,
            &mut view_offset_zeroed,
            &mut bell_delta,
            &mut vt_errors_since_publish,
            &mut stale_role,
            &mut owner_override,
            &mut writer_override,
            &mut clear_cached_lease,
            &mut lease_check_gen,
            &conn_state,
            true,
            false,
            &mut cleared_for_delta,
            &None,
            false,
            &None,
            &mut meta_dirty,
            &|| {},
        );
        {
            let slot = shared.published.lock().unwrap();
            assert_eq!(slot.meta.role, Role::Own);
            assert_eq!(slot.meta.role_reason, None);
            assert_eq!(slot.meta.role_seq, 10);
            assert!(slot.meta.transient_own);
            assert_eq!(
                slot.meta.cached_lease.as_ref().map(|l| l.lease.as_str()),
                Some("L-NEW")
            );
        }

        // Redundant `EVENT role own` (`wire_seq = 11`) while already `Own` with `transient_own`
        // (e.g. after `release` returned `too_large` and cleared `cached_lease`) must preserve
        // `transient_own = true`.
        {
            let mut slot = shared.published.lock().unwrap();
            slot.meta.cached_lease = None;
        }
        let mut same_own = Some((Role::Own, None, 11u64));
        meta_dirty = true;
        publish_snapshot(
            &vt,
            &mut screen,
            &mut fill_scratch,
            &shared,
            &mut osc_title,
            &mut prev_vt_title,
            &None,
            false,
            false,
            &mut view_offset_zeroed,
            &mut bell_delta,
            &mut vt_errors_since_publish,
            &mut same_own,
            &mut owner_override,
            &mut writer_override,
            &mut clear_cached_lease,
            &mut lease_check_gen,
            &conn_state,
            true,
            false,
            &mut cleared_for_delta,
            &None,
            false,
            &None,
            &mut meta_dirty,
            &|| {},
        );
        {
            let slot = shared.published.lock().unwrap();
            assert_eq!(slot.meta.role, Role::Own);
            assert_eq!(slot.meta.role_seq, 11);
            assert!(slot.meta.transient_own);
        }

        // Newer `EVENT role attach` (`wire_seq = 12 >= 11`) must demote cleanly and clear
        // `transient_own` and `cached_lease`.
        let mut newer_demote = Some((Role::Attach, Some("taken".into()), 12u64));
        meta_dirty = true;
        publish_snapshot(
            &vt,
            &mut screen,
            &mut fill_scratch,
            &shared,
            &mut osc_title,
            &mut prev_vt_title,
            &None,
            false,
            false,
            &mut view_offset_zeroed,
            &mut bell_delta,
            &mut vt_errors_since_publish,
            &mut newer_demote,
            &mut owner_override,
            &mut writer_override,
            &mut clear_cached_lease,
            &mut lease_check_gen,
            &conn_state,
            true,
            false,
            &mut cleared_for_delta,
            &None,
            false,
            &None,
            &mut meta_dirty,
            &|| {},
        );
        {
            let slot = shared.published.lock().unwrap();
            assert_eq!(slot.meta.role, Role::Attach);
            assert_eq!(slot.meta.role_reason.as_deref(), Some("taken"));
            assert_eq!(slot.meta.role_seq, 12);
            assert!(!slot.meta.transient_own);
            assert!(slot.meta.cached_lease.is_none());
        }
    }

    #[test]
    fn publish_snapshot_drains_vt_errors_on_screen_cleared_and_bumps_meta_on_repeat_role_reason() {
        let shared = dummy_shared();
        {
            let mut slot = shared.published.lock().unwrap();
            slot.meta.role = Role::Attach;
            slot.meta.role_reason = Some("upgrade".into());
            slot.meta.role_seq = 10;
            slot.meta.meta_gen = 5;
        }

        let vt = Arc::new(Mutex::new(Vt::new(80, 24, &Theme::default())));
        let mut screen = Screen::new(80, 24);
        let mut fill_scratch = PendingFillDelta::default();
        let mut osc_title = String::new();
        let mut prev_vt_title = String::new();
        let mut view_offset_zeroed = false;
        let mut bell_delta = 0u64;
        let mut vt_errors_since_publish = 2u64;
        let mut owner_override = None;
        let mut writer_override = None;
        let mut clear_cached_lease = false;
        let mut lease_check_gen = None;
        let mut cleared_for_delta = true;
        let mut meta_dirty = false;
        let recon = PanelConnState::Reconnecting {
            reason: ReconnectReason::HostOffline,
            host: Some("peer-a".into()),
        };

        // 1. `screen_cleared == true` with pending `vt_errors_since_publish == 2` must drain
        //    `vt_errors_since_publish` back to 0 and attach `vt_errors == 2` to `pending_delta`.
        let mut no_role = None;
        publish_snapshot(
            &vt,
            &mut screen,
            &mut fill_scratch,
            &shared,
            &mut osc_title,
            &mut prev_vt_title,
            &None,
            false,
            false,
            &mut view_offset_zeroed,
            &mut bell_delta,
            &mut vt_errors_since_publish,
            &mut no_role,
            &mut owner_override,
            &mut writer_override,
            &mut clear_cached_lease,
            &mut lease_check_gen,
            &recon,
            true,
            true,
            &mut cleared_for_delta,
            &None,
            false,
            &None,
            &mut meta_dirty,
            &|| {},
        );
        assert_eq!(vt_errors_since_publish, 0);
        {
            let mut slot = shared.published.lock().unwrap();
            let d = slot.pending_delta.take().expect("cleared delta");
            assert!(d.resized);
            assert_eq!(d.vt_errors, 2);
        }

        // 2. Second identical `EVENT role { Attach, Some("upgrade") }` with higher `wire_seq`
        //    must still bump `meta_gen` and wake so `Sessions::pump` emits the second `News::Role`.
        let gen_before = shared.published.lock().unwrap().meta.meta_gen;
        let woke = Arc::new(AtomicBool::new(false));
        let woke_cb = Arc::clone(&woke);
        let mut repeat_upgrade = Some((Role::Attach, Some("upgrade".into()), 20u64));
        publish_snapshot(
            &vt,
            &mut screen,
            &mut fill_scratch,
            &shared,
            &mut osc_title,
            &mut prev_vt_title,
            &None,
            false,
            false,
            &mut view_offset_zeroed,
            &mut bell_delta,
            &mut vt_errors_since_publish,
            &mut repeat_upgrade,
            &mut owner_override,
            &mut writer_override,
            &mut clear_cached_lease,
            &mut lease_check_gen,
            &recon,
            true,
            true,
            &mut cleared_for_delta,
            &None,
            false,
            &None,
            &mut meta_dirty,
            &move || woke_cb.store(true, Ordering::Release),
        );
        let slot = shared.published.lock().unwrap();
        assert_eq!(slot.meta.role_seq, 20);
        assert_eq!(slot.meta.role_reason.as_deref(), Some("upgrade"));
        assert!(slot.meta.meta_gen > gen_before);
        assert!(woke.load(Ordering::Acquire));
    }

    #[test]
    fn publish_snapshot_advances_published_bytes_after_screen_publish() {
        let theme = Theme::default();
        let vt = Arc::new(Mutex::new(Vt::new(80, 24, &theme)));
        let mut screen = Screen::new(80, 24);
        let shared = dummy_shared();
        let mut fill_scratch = PendingFillDelta::default();
        let mut osc_title = String::new();
        let mut prev_vt_title = String::new();
        let mut view_offset_zeroed = false;
        let mut bell_delta = 0u64;
        let mut vt_errors_since_publish = 0u64;
        let mut role_override = None;
        let mut owner_override = None;
        let mut writer_override = None;
        let mut clear_cached_lease = false;
        let mut lease_check_gen = None;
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
            &shared,
            &mut osc_title,
            &mut prev_vt_title,
            &None,
            false,
            false,
            &mut view_offset_zeroed,
            &mut bell_delta,
            &mut vt_errors_since_publish,
            &mut role_override,
            &mut owner_override,
            &mut writer_override,
            &mut clear_cached_lease,
            &mut lease_check_gen,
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
            &shared,
            &mut osc_title,
            &mut prev_vt_title,
            &None,
            false,
            false,
            &mut view_offset_zeroed,
            &mut bell_delta,
            &mut vt_errors_since_publish,
            &mut role_override,
            &mut owner_override,
            &mut writer_override,
            &mut clear_cached_lease,
            &mut lease_check_gen,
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
}
