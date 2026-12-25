//! Per-terminal session: single-writer `TerminalView` driven by `g3d-termd` 1.10 `EVENT state`,
//! dedicated worker thread, double-buffered `Screen` swap, `Op::Suspend` visibility gating,
//! separate `Reply -> Notice/TakeRefusal` channel, and sole ownership-recovery controller.
//!
//! The worker fills `working_screen` one of two ways: a `raw` subscription feeds `OUTPUT` /
//! `REPAINT` bytes through a local `glyph_vt::Vt`; a protocol 1.11 `cells` subscription applies
//! `CELLS` frames through the semantic mirror in `crate::cells` (no local VT parse), taking modes
//! and title from `EVENT state` and DECSET 2026 from `SYNC_ACTIVE`. Selection text and links are
//! read from the published `Screen` in both cases (`crate::screen_text`).

mod async_io;
mod commands;
#[cfg(test)]
mod fuzz_sync;
mod screen_sync;
#[cfg(test)]
mod tests;
mod types;
mod worker;

pub(crate) use async_io::{
    run_ack_worker, run_async_cmd_worker, AckQueue, AsyncCmd, AsyncCmdQueue,
};
pub(crate) use screen_sync::clear_screen_cells;
pub use screen_sync::{merge_wire_modes, merge_wire_modes_for_proto};
#[cfg(test)]
use screen_sync::{ping_pong_sync_screen, sync_screen_into};
pub use types::{
    CachedLease, ClipboardWrite, ExitInfo, ScreenFillDelta, ScrollbackState, SessionStats,
    StateCursor, TakeRefusal, MAX_CLIPBOARD_WRITE_BYTES,
};
pub(crate) use types::{SessionShared, MAX_PENDING_CLIPBOARD_WRITES};

use crate::coalesce::CoalescePolicy;
use crate::conn::PanelConnState;
use crate::hub::HubInner;
use crate::inbox::{SessionInbox, WorkerControl};
use crate::screen_text;
use glyph_vt::{Theme, Vt};
use local_sock::sync::Locked;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
#[cfg(test)]
use term_cells::Cell;
use term_cells::{Modes, Screen};
use termd_client::{
    Error, OwnerInfo, Role, Suspend, WelcomeExt, WriterInfo, MAX_PACE_HZ, MIN_PACE_HZ,
};
use types::{
    PendingFillDelta, PublishedMeta, PublishedSlot, PumpedEvents, ScreenBuffers, SessionCounters,
    SessionFlags,
};
use worker::{SessionWorker, WorkerStart};

/// Window-side handle to one live terminal running its emulator on its own background thread.
pub struct TerminalSession {
    hub: Arc<HubInner>,
    id: String,
    handle: u32,
    inbox: Arc<SessionInbox>,
    shared: Arc<SessionShared>,
    screens: ScreenBuffers,
    pumped: PumpedEvents,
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
        state_events: bool,
        cells_mode: bool,
        initial_pace_hz: u16,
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
        let screens = ScreenBuffers::new(&initial_screen);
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
            counters: SessionCounters::new(if cells_mode { initial_pace_hz } else { 0 }),
            flags: SessionFlags::new(panel_visible),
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
            screens,
            pumped: PumpedEvents::default(),
            meta: initial_meta,
            seen_bells: 0,
            seen_meta_gen: 0,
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
        self.screens.front()
    }

    /// Cheap zero-copy handle to the latest pumped [`Screen`] (`Arc::clone` instead of copying
    /// the full cell grid on every tick).
    #[must_use]
    pub fn screen_arc(&self) -> &Arc<Screen> {
        self.screens.front_arc()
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
        if self.is_transient_owner() && !self.shared.flags.caller_lease.load(Ordering::Acquire) {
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
        self.shared
            .flags
            .awaiting_unsuspend_state
            .load(Ordering::Acquire)
    }

    pub fn is_visible(&self) -> bool {
        self.shared.flags.panel_visible.load(Ordering::Acquire)
    }

    /// Active leading-edge `pace_hz` configured for this session (`1..=1000` for `Mode::Cells`,
    /// `0` for `Mode::Raw`).
    #[must_use]
    pub fn pace_hz(&self) -> u16 {
        self.shared.counters.pace_hz.load(Ordering::Acquire)
    }

    /// Updates this session's leading-edge `pace_hz` cap on `g3d-termd` (`Op::SetPace`, protocol
    /// 1.15), clamped to `1..=1000` Hz. Non-blocking: queued onto the hub's async IO worker with
    /// per-handle coalescing.
    pub fn set_pace_hz(&self, hz: u16) {
        let clamped = hz.clamp(MIN_PACE_HZ, MAX_PACE_HZ);
        if self.shared.counters.pace_hz.load(Ordering::Acquire) == 0 {
            // Raw subscription: no daemon pace bucket.
            return;
        }
        self.shared
            .counters
            .pace_hz
            .store(clamped, Ordering::Release);
        if self.meta.closed || self.meta.conn_state.is_ended() {
            return;
        }
        if !self.hub.termd_handle().welcome().has_feature("pace") {
            return;
        }
        self.hub.send_async(AsyncCmd::SetPace {
            handle: self.handle,
            id: self.id.clone(),
            hz: clamped,
        });
    }

    /// Marks this panel visible or hidden, and sends termd the matching per-handle suspend.
    ///
    /// - Hiding releases any transient lease first (in FIFO order), then sends the suspend.
    /// - Showing marks `awaiting_unsuspend_state = true` so pre-hide `role`/`owner`/`size` never
    ///   drive decisions before the post-unsuspend `EVENT state` lands.
    pub fn set_visible(&self, visible: bool) {
        let prev_panel = self
            .shared
            .flags
            .panel_visible
            .swap(visible, Ordering::AcqRel);
        if prev_panel == visible {
            return;
        }
        let supports_suspend = self.hub.termd_handle().welcome().has_feature("suspend");
        let can_send_suspend =
            supports_suspend && !self.meta.closed && !self.meta.conn_state.is_ended();
        let awaiting = visible && can_send_suspend;
        self.shared
            .flags
            .awaiting_unsuspend_state
            .store(awaiting, Ordering::Release);
        if !visible {
            let is_transient = {
                let slot = self.shared.published.locked();
                slot.meta.role == Role::Own && slot.meta.transient_own
            };
            if is_transient && !self.shared.flags.caller_lease.load(Ordering::Acquire) {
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
        self.shared.flags.pending_live.load(Ordering::Acquire)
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
        self.shared.counters.snapshot()
    }

    /// Swaps in any finished screen/metadata published by `SessionWorker` since the last call.
    /// Returns `true` iff the visible screen, metadata, notices, refusals, fill delta, or queued
    /// `OSC 52` clipboard writes changed.
    pub fn pump(&mut self) -> bool {
        if !self.shared.has_news.swap(false, Ordering::Acquire) {
            return false;
        }
        let mut guard = self.shared.published.locked();
        let meta_changed = guard.meta.meta_gen != self.seen_meta_gen;
        let screen_changed =
            self.screens
                .sync_from(&guard.screen, guard.meta.modes, &guard.meta.osc_title);
        let fill_delta = guard.pending_delta.take();
        let notices = std::mem::take(&mut guard.pending_notices);
        let refusals = std::mem::take(&mut guard.pending_take_refusals);
        let has_clipboard = self
            .pumped
            .extend_clipboard_from(&mut guard.pending_clipboard_writes);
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
        let front = self.screens.front();
        let has_pumped = self
            .pumped
            .ingest(fill_delta, notices, refusals, front.cols, front.rows);
        screen_changed || meta_changed || has_pumped || has_clipboard
    }

    pub fn take_fill_delta(&mut self) -> Option<ScreenFillDelta> {
        self.pumped.take_fill_delta()
    }

    pub fn take_notices(&mut self) -> Vec<String> {
        self.pumped.take_notices()
    }

    pub fn take_refusals(&mut self) -> Vec<TakeRefusal> {
        self.pumped.take_refusals()
    }

    /// Pop the next queued `OSC 52` clipboard write emitted by this terminal (`Raw` VT
    /// `VtEvent::ClipboardWrite` or `Cells` `Event::Clipboard`), if any. Lock-free on the UI
    /// thread because [`Self::pump`] drains pending writes under the same lock acquisition.
    #[must_use]
    pub fn take_clipboard_write(&mut self) -> Option<ClipboardWrite> {
        self.pumped.take_clipboard_write()
    }

    /// Stream text of the displayed screen between two cell boundaries (`Vt::text` rules;
    /// read from the last [`Self::pump`]ed screen, for `raw` and `cells` sessions alike).
    pub fn text(&self, col0: u16, row0: u16, col1: u16, row1: u16) -> String {
        screen_text::text(self.screens.front(), col0, row0, col1, row1)
    }

    /// Rectangular selection text of the displayed screen (`Vt::block_text` rules).
    pub fn block_text(&self, col0: u16, row0: u16, col1: u16, row1: u16) -> String {
        screen_text::block_text(self.screens.front(), col0, row0, col1, row1)
    }

    /// One displayed row, trailing whitespace trimmed (`Vt::row_text` rules).
    pub fn row_text(&self, row: u16) -> String {
        screen_text::row_text(self.screens.front(), row)
    }

    /// The `OSC 8` hyperlink URI under a displayed cell (a wide tail resolves its head).
    pub fn link_at(&self, col: u16, row: u16) -> Option<String> {
        self.screens
            .front()
            .hyperlink_at(col, row)
            .map(str::to_owned)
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
    shared.flags.pending_live.store(false, Ordering::Release);
    shared
        .flags
        .awaiting_unsuspend_state
        .store(false, Ordering::Release);
    shared.has_news.store(true, Ordering::Release);
    wake();
}
