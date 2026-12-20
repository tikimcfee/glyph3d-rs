//! The thread behind one live terminal. [`SessionWorker`] owns everything the thread knows about
//! it (the screen being built, the link to the daemon, who owns the terminal and what changed
//! since the last publish) and is the only writer of what [`SessionShared`] publishes.

use super::{
    cell_modes_to_wire_modes, cells_screen_modes, clear_opens_frame, clear_screen_cells,
    current_text_weight, daemon_repaints_after_grow, daemon_speaks_1_11, epoch_now_ms,
    feed_vt_slice, merge_wire_modes_for_proto, pack_size, push_clipboard_write,
    release_clear_hold_on_safety_timeout, room, screen_needs_sync, step_cells_clear_hold,
    sync_screen_into, unpack_size, wire_modes_to_cell_modes, AsyncCmd, CachedLease, ClipboardWrite,
    ExitInfo, PendingFillDelta, ScreenFillDelta, ScrollbackState, SessionShared, StateCursor,
    TakeRefusal,
};
use crate::cells::{Applied, CellsState, CellsStep};
use crate::coalesce::{CoalescePolicy, Coalescer, PublishDecision};
use crate::conn::{PanelConnState, PanelExitInfo};
use crate::hub::HubInner;
use crate::inbox::{SessionInbox, WorkerControl};
use crate::screen_text;
use glyph_vt::{Theme, Vt, VtEvent};
use local_sock::sync::Locked;
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::Instant;
use term_cells::{Modes, Screen};
use termd_client::{
    code, EndedInfo, Event, Modes as WireModes, OwnerInfo, Role, StateEvent, StateReason, StateYou,
    TakeOptions, WelcomeExt, WriterInfo,
};

/// What a worker starts from: the session as it stood when its subscription was answered.
pub(super) struct WorkerStart {
    pub(super) handle: u32,
    pub(super) session_id: String,
    pub(super) cols: u16,
    pub(super) rows: u16,
    pub(super) role: Role,
    pub(super) transient_own: bool,
    pub(super) lease: Option<CachedLease>,
    pub(super) was_durable_owner: bool,
    pub(super) created_at: Option<u64>,
    pub(super) conn_state: PanelConnState,
    pub(super) panel_visible: bool,
    pub(super) state_events_active: bool,
    pub(super) cells_mode: bool,
    pub(super) theme: Theme,
    pub(super) policy: CoalescePolicy,
    pub(super) vt: Vt,
    pub(super) inbox: Arc<SessionInbox>,
    pub(super) shared: Arc<SessionShared>,
    pub(super) hub_weak: Weak<HubInner>,
    pub(super) wake: Arc<dyn Fn() + Send + Sync>,
}

/// A whole screen the session thread owes itself since frames of its stream were dropped (its
/// inbox, or what the hub kept for it before the session existed, went past its bound:
/// [`crate::inbox`]).
///
/// It stays wanted until a whole screen arrives, whatever happens in between: a second overflow
/// may drop the very repaint the first one asked for, and a reconnect's restore screen may be
/// among the dropped frames, so a new gap always asks again and the answer is never assumed to
/// be on its way. Nothing of the old stream is applied while it is wanted.
#[derive(Default)]
struct Gap {
    wanted: bool,
    /// A request for it is with the daemon.
    asked: bool,
    /// Requests the daemon refused or let time out since the gap.
    refusals: u8,
}

/// How many refused or timed-out requests a gap's repaint is asked for before the thread stops
/// waiting for it and applies the stream as it comes (a screen that may be wrong for a while
/// reads better than one that never moves again).
const GAP_REPAINT_TRIES: u8 = 3;

/// Ownership answers that arrived out of band, applied after the events queued before them.
#[derive(Default)]
struct Refusals {
    released: bool,
    recall: bool,
    reclaim: bool,
}

pub(super) struct SessionWorker {
    handle: u32,
    session_id: String,
    policy: CoalescePolicy,
    inbox: Arc<SessionInbox>,
    shared: Arc<SessionShared>,
    hub_weak: Weak<HubInner>,
    wake: Arc<dyn Fn() + Send + Sync>,

    // The screen being built.
    vt: Vt,
    working_screen: Screen,
    theme: Theme,
    fill_scratch: PendingFillDelta,
    screen_cleared: bool,
    cleared_for_delta: bool,
    vt_errors_since_publish: u64,
    parsed_in_batch: u64,

    /// The subscription is in `mode: "cells"` (protocol 1.14), fixed for the life of the session.
    cells_active: bool,
    cells_state: CellsState,
    cells_fill: PendingFillDelta,
    cells_changed: bool,
    /// The whole screen owed since frames were dropped, if one is.
    gap: Gap,

    // When to publish.
    coalescer: Coalescer,
    /// The daemon sent a screen frame since it was last granted one (`CREDIT`): it sends no
    /// other for this terminal until it is granted again ([`Self::settle_credit`]). Cells
    /// sessions only.
    credit_owed: bool,
    /// `WaitRoom` (or `PublishMeta` while `!has_room`) withheld wire `CREDIT` for a dirty screen
    /// inside an active post-resize redraw hold. Once room returns, refresh `held_output_at` to
    /// `now` (bounded by `resize_hold_until`) so `resize_redraw_quiet` runs after `CREDIT` can be
    /// granted rather than expiring while `g3d-termd` was credit-starved.
    waited_for_room_with_credit_owed: bool,
    /// The terminal was shown again and its daemon is about to unsuspend it: the whole screen
    /// that follows is a boundary (handed over at once), as the one after a subscribe is.
    unsuspend_screen_due: bool,
    meta_dirty: bool,
    synth_dirty: bool,
    grow_repaint_due: Option<Instant>,
    /// End of a post-resize redraw hold armed by a resize *this session* requested
    /// (`send_resize`, `send_take_and_resize_with`, `resize`, `take(size)`, deferred resize).
    /// Distinguishes our own pre-`SIGWINCH` `CELLS (FULL)` from an unrequested external resize
    /// by another client.
    requested_resize_until: Option<Instant>,
    /// Latest `(cols, rows)` requested by this session, used to clear `requested_resize_until`
    /// once a resized screen at that target has published.
    requested_resize_target: Option<(u16, u16)>,
    text_at_resize: usize,
    output_since_resize_ask: bool,
    uses_sync_frames: bool,
    clear_awaits_frame: bool,

    // What the daemon last said about the terminal.
    state_events_active: bool,
    seen_cursor: Option<StateCursor>,
    latest_state_event: Option<StateEvent>,
    synthetic_ver: u64,
    created_at: Option<u64>,
    osc_title: String,
    prev_vt_title: String,
    pwd: Option<String>,
    mouse_sgr: bool,
    state_modes: Option<WireModes>,
    viewing_scrollback: bool,
    pending_scrollback_repaint: bool,
    scrollback_offset: u64,
    scrollback_max: u64,
    view_offset_zeroed: bool,
    bell_delta: u64,
    pending_clipboard_writes: VecDeque<ClipboardWrite>,
    exit_info: Option<ExitInfo>,
    closed: bool,
    last_error: Option<(String, String)>,

    // The link to the daemon, and whether anyone is looking.
    conn_state: PanelConnState,
    pending_live: Option<(String, u64)>,
    panel_visible: bool,
    current_suspended: bool,
    awaiting_unsuspend_state: bool,
    saw_unsuspended_state_while_hidden: bool,
    deferred_unsuspend_resize: Option<(u16, u16, bool)>,
    saw_state_this_conn: bool,

    // Who owns the terminal, and what to ask for again after a reconnect.
    current_role: Role,
    current_owner: Option<OwnerInfo>,
    current_writer: Option<WriterInfo>,
    transient_own: bool,
    last_transient_lease: Option<CachedLease>,
    was_durable_owner: bool,
    recall_sent_for_conn: bool,
    reclaim_sent_for_conn: bool,
}

impl SessionWorker {
    pub(super) fn new(mut start: WorkerStart) -> Self {
        let mut working_screen = Screen::new(start.cols, start.rows);
        if start.conn_state.is_live() {
            start.vt.fill(&mut working_screen);
        } else {
            clear_screen_cells(&mut working_screen);
        }
        let current_suspended = !start.panel_visible
            && start
                .hub_weak
                .upgrade()
                .is_some_and(|h| h.termd_handle().welcome().has_feature("suspend"));
        Self {
            handle: start.handle,
            session_id: start.session_id,
            inbox: start.inbox,
            shared: start.shared,
            hub_weak: start.hub_weak,
            wake: start.wake,
            vt: start.vt,
            working_screen,
            fill_scratch: PendingFillDelta::default(),
            screen_cleared: !start.conn_state.is_live(),
            cleared_for_delta: false,
            vt_errors_since_publish: 0,
            parsed_in_batch: 0,
            cells_active: start.cells_mode,
            cells_state: CellsState::new(&start.theme),
            cells_fill: PendingFillDelta::default(),
            cells_changed: false,
            gap: Gap::default(),
            theme: start.theme,
            coalescer: Coalescer::new(start.policy),
            credit_owed: false,
            waited_for_room_with_credit_owed: false,
            unsuspend_screen_due: false,
            policy: start.policy,
            meta_dirty: false,
            synth_dirty: false,
            grow_repaint_due: None,
            requested_resize_until: None,
            requested_resize_target: None,
            text_at_resize: 0,
            output_since_resize_ask: false,
            uses_sync_frames: false,
            clear_awaits_frame: false,
            state_events_active: start.state_events_active,
            seen_cursor: None,
            latest_state_event: None,
            synthetic_ver: 0,
            created_at: start.created_at,
            osc_title: String::new(),
            prev_vt_title: String::new(),
            pwd: None,
            mouse_sgr: false,
            state_modes: None,
            viewing_scrollback: false,
            pending_scrollback_repaint: false,
            scrollback_offset: 0,
            scrollback_max: 0,
            view_offset_zeroed: false,
            bell_delta: 0,
            pending_clipboard_writes: VecDeque::new(),
            exit_info: None,
            closed: false,
            last_error: None,
            conn_state: start.conn_state,
            pending_live: None,
            panel_visible: start.panel_visible,
            current_suspended,
            awaiting_unsuspend_state: false,
            saw_unsuspended_state_while_hidden: false,
            deferred_unsuspend_resize: None,
            saw_state_this_conn: false,
            current_role: start.role,
            current_owner: None,
            current_writer: None,
            transient_own: start.transient_own,
            last_transient_lease: start.lease,
            was_durable_owner: start.was_durable_owner,
            recall_sent_for_conn: false,
            reclaim_sent_for_conn: false,
        }
    }

    /// Runs until the terminal closes, its inbox shuts, or the hub goes away: drain what arrived,
    /// settle who owns the terminal, publish or wait.
    pub(super) fn run(mut self) {
        let mut batch: Vec<Event> = Vec::with_capacity(32);
        let mut controls: Vec<WorkerControl> = Vec::with_capacity(8);
        loop {
            let refusals = self.drain_controls(&mut controls);
            self.adopt_theme();
            let alive = self.drain_events(&mut batch);
            self.apply_refusals(&refusals);
            self.recover_ownership();
            self.repaint_after_grow(alive);

            let sync_active = self.sync_active();
            let now = Instant::now();
            let decision = self.decide(now, sync_active);
            self.zero_view_offset();
            if self.publish_suppressed() {
                return;
            }
            let proto_1_11 = self.daemon_proto_1_11();
            match decision {
                PublishDecision::PublishNow => {
                    self.publish(sync_active, proto_1_11, true);
                    if self.coalescer.sync_timed_out(now) {
                        release_clear_hold_on_safety_timeout(
                            sync_active,
                            &mut self.uses_sync_frames,
                            &mut self.clear_awaits_frame,
                        );
                    }
                    self.coalescer.record_published();
                }
                PublishDecision::PublishMeta => {
                    self.publish(sync_active, proto_1_11, false);
                    self.coalescer.record_meta_published();
                }
                PublishDecision::WaitRoom => {
                    if !alive {
                        if !self.publish_suppressed() {
                            self.publish(sync_active, proto_1_11, true);
                        }
                        return;
                    }
                    // Parked until the consumer has used the last screen. A grant owed to the
                    // daemon waits with this screen: it goes when this one has been used.
                    if self.park_for_room() {
                        self.shared.room_waits.fetch_add(1, Ordering::Relaxed);
                        let _ = self.inbox.wait_for_activity(self.grow_repaint_due);
                    }
                }
                PublishDecision::WaitUntil(deadline) => {
                    if !alive {
                        if !self.publish_suppressed() {
                            self.publish(sync_active, proto_1_11, true);
                        }
                        return;
                    }
                    // A hold has to see what the program sends next to know when it is over.
                    self.grant_credit();
                    let wake_at = self.grow_repaint_due.map_or(deadline, |g| deadline.min(g));
                    let _ = self.inbox.wait_for_activity(Some(wake_at));
                }
                PublishDecision::Idle => {
                    if !alive || self.closed {
                        return;
                    }
                    if self.settle_credit() && !self.park_for_room() {
                        // The consumer used the screen while this turn looked: the next turn
                        // grants.
                        continue;
                    }
                    if !self.inbox.wait_for_activity(self.grow_repaint_due) {
                        return;
                    }
                }
            }
        }
    }

    /// Says that this thread is about to wait for the consumer to use the screen that is out
    /// (so [`TerminalSession::frame_presented`] wakes it). `false` when the consumer has used
    /// it meanwhile and there is nothing to wait for.
    ///
    /// [`TerminalSession::frame_presented`]: super::TerminalSession::frame_presented
    fn park_for_room(&self) -> bool {
        self.shared.room.park()
    }

    /// With nothing left to hand over: grants the daemon its next screen frame if one is owed
    /// and everything it sent has been shown. Returns whether a grant is still owed and waits
    /// for the consumer to use the screen that is out.
    ///
    /// The grant goes when the client has shown what it was sent, not when it took it in: the
    /// daemon then reads the terminal as late as it can for the next frame, and one screen
    /// crosses the socket for each one shown.
    fn settle_credit(&mut self) -> bool {
        if !self.credit_owed || !self.visible() {
            return false;
        }
        if self.shared.room.state() != room::FREE {
            return true;
        }
        self.grant_credit();
        false
    }

    /// Sends the grant that is owed, if one is and the terminal is shown.
    ///
    /// A terminal that is not shown grants nothing, whatever it takes in: nothing more is sent
    /// for it, by a daemon that suspends it and by one that does not. The grant stays owed and
    /// goes when it is shown again and its screen has been used (or the daemon, unsuspending
    /// it, starts it afresh).
    fn grant_credit(&mut self) {
        if !self.visible() || !std::mem::take(&mut self.credit_owed) {
            return;
        }
        self.waited_for_room_with_credit_owed = false;
        debug_assert!(
            self.cells_active,
            "credit is only granted on Mode::Cells subscriptions"
        );
        if let Some(hub) = self.hub_weak.upgrade() {
            self.shared.grants.fetch_add(1, Ordering::Relaxed);
            hub.send_credit(self.handle);
        }
    }

    fn visible(&self) -> bool {
        self.panel_visible
    }

    fn sync_active(&self) -> bool {
        if self.cells_active {
            self.cells_state.sync_active
        } else {
            self.vt.synchronized_output()
        }
    }

    /// The panel or the hub is going away: nothing more may be published.
    fn publish_suppressed(&self) -> bool {
        self.hub_weak.upgrade().is_none_or(|h| h.is_closing())
    }

    fn daemon_proto_1_11(&self) -> bool {
        self.cells_active
            || self
                .hub_weak
                .upgrade()
                .is_some_and(|h| daemon_speaks_1_11(h.termd_handle().welcome().proto))
    }

    /// Whether to publish now, and if not, what to wait for first.
    fn decide(&mut self, now: Instant, sync_active: bool) -> PublishDecision {
        // A terminal that is not shown hands over no screen: it waits for no room, and no hold
        // applies to it (a hold would wait out its bound for a redraw the daemon will not
        // send). Its screen goes when it is shown again.
        if !self.visible() {
            self.waited_for_room_with_credit_owed = false;
            return self.coalescer.poll_unshown();
        }
        let live = !self.closed && self.exit_info.is_none() && self.conn_state.is_live();
        let has_room = self.shared.room.state() == room::FREE;
        if has_room
            && std::mem::take(&mut self.waited_for_room_with_credit_owed)
            && self.credit_owed
        {
            self.coalescer.refresh_held_output_if_active(now);
        }
        // Asked only inside the hold a resize started: a screen the program has cleared and
        // not yet repainted (under two fifths of the text it had) is not shown.
        let text_at_resize = self.text_at_resize;
        let (cells_active, screen, vt) = (self.cells_active, &self.working_screen, &self.vt);
        let blank_since_resize = || {
            live && text_at_resize > 0
                && current_text_weight(cells_active, screen, vt) * 5 < text_at_resize * 2
        };
        let decision = self.coalescer.poll(
            now,
            (sync_active || self.clear_awaits_frame) && live,
            has_room,
            blank_since_resize,
        );
        self.waited_for_room_with_credit_owed = live
            && !has_room
            && matches!(
                decision,
                PublishDecision::WaitRoom | PublishDecision::PublishMeta
            )
            && self.credit_owed
            && self.coalescer.has_held_output_in_resize_hold(now);
        decision
    }

    fn zero_view_offset(&mut self) {
        if self.view_offset_zeroed {
            self.view_offset_zeroed = false;
            if self.scrollback_offset != 0 {
                self.scrollback_offset = 0;
                self.meta_dirty = true;
            }
        }
    }

    /// Applies out-of-band directives (visibility, release, refusals). What must wait until the
    /// events already queued are applied comes back as [`Refusals`].
    fn drain_controls(&mut self, controls: &mut Vec<WorkerControl>) -> Refusals {
        controls.clear();
        self.inbox.drain_controls(controls);
        let mut refusals = Refusals::default();
        for ctrl in controls.drain(..) {
            match ctrl {
                WorkerControl::Visibility {
                    panel_visible,
                    awaiting_unsuspend,
                } => self.on_visibility(panel_visible, awaiting_unsuspend),
                // Room is read from the shared flag at the next decision.
                WorkerControl::Room => {}
                WorkerControl::ClearOwnershipOnRelease => {
                    // Applied after draining any pre-release `Event::State` already queued in
                    // `inbox` so an in-flight pre-release state cannot re-populate a released lease.
                    refusals.released = true;
                }
                WorkerControl::RecallRefused => {
                    refusals.recall = true;
                }
                WorkerControl::DurableReclaimRefused => {
                    refusals.reclaim = true;
                }
                WorkerControl::DeferredResize {
                    cols,
                    rows,
                    take_first,
                } => {
                    self.deferred_unsuspend_resize = Some((cols, rows, take_first));
                }
                WorkerControl::ViewReply { offset, max } => {
                    // The offsets only. Whether the screen is a scrollback page changes with
                    // the whole screen that follows the reply (`on_whole_screen`): until it
                    // arrives the page is still what is shown, and that screen has to find
                    // the session "viewing" to be the boundary it is.
                    self.scrollback_offset = offset;
                    self.scrollback_max = max.max(offset);
                    self.meta_dirty = true;
                    self.coalescer.mark_dirty();
                }
                WorkerControl::RepaintFailed => {
                    if self.gap.wanted {
                        // Asked again after this batch (`ask_for_owed_screen`), a few times. A
                        // cells mirror stays latched meanwhile: the gap asks, so a delta that
                        // follows nothing the mirror holds need not ask as well.
                        self.gap.asked = false;
                        self.gap.refusals = self.gap.refusals.saturating_add(1);
                        if self.gap.refusals >= GAP_REPAINT_TRIES {
                            log::warn!(
                                "terminal {}: no repaint after a gap in its stream ({} tries); \
                                 showing the stream as it comes",
                                self.session_id,
                                self.gap.refusals
                            );
                            self.gap = Gap::default();
                            // A cells mirror cannot show deltas without their base: it asks
                            // again itself at the next one, as after any failed resync.
                            self.cells_state.on_repaint_failed();
                        }
                    } else {
                        self.cells_state.on_repaint_failed();
                    }
                }
                #[cfg(test)]
                WorkerControl::FailForTest(why) => panic!("{why}"),
                #[cfg(test)]
                WorkerControl::StallForTest(gate) => drop(gate.locked()),
            }
        }
        refusals
    }

    fn on_visibility(&mut self, panel_visible: bool, awaiting_unsuspend: bool) {
        let prev_eff = self.visible();
        self.panel_visible = panel_visible;
        let next_eff = self.visible();
        if !next_eff {
            self.awaiting_unsuspend_state = false;
            self.saw_unsuspended_state_while_hidden = false;
            self.deferred_unsuspend_resize = None;
            self.unsuspend_screen_due = false;
            self.requested_resize_until = None;
            self.requested_resize_target = None;
            self.waited_for_room_with_credit_owed = false;
            // Reset point (7): hiding cancels any pending recall.
            if self.last_transient_lease.take().is_some() {
                self.transient_own = false;
                self.meta_dirty = true;
                self.coalescer.mark_dirty();
            }
        } else if !prev_eff {
            // The daemon is asked to unsuspend it: the whole screen it sends then is a
            // boundary, whichever way the state event raced this control. And a hold that
            // waited for a redraw while it was hidden does not outlive the reveal.
            self.unsuspend_screen_due = awaiting_unsuspend;
            self.clear_awaits_frame = false;
            if awaiting_unsuspend && self.saw_unsuspended_state_while_hidden {
                // `g3d-termd` already unsuspended this handle and delivered the
                // authoritative `EVENT state { you.suspended: false }` before this
                // visibility control landed (e.g. window restore racing
                // `BatchAttached`), so a redundant `Op::Suspend` is a server no-op;
                // release `awaiting_unsuspend_state` immediately.
                self.awaiting_unsuspend_state = false;
                self.shared
                    .awaiting_unsuspend_state
                    .store(false, Ordering::Release);
                self.saw_unsuspended_state_while_hidden = false;
                if self.conn_state.is_live() {
                    self.coalescer.mark_immediate();
                }
            } else {
                self.awaiting_unsuspend_state = awaiting_unsuspend;
                self.saw_unsuspended_state_while_hidden = false;
                if !self.awaiting_unsuspend_state && self.conn_state.is_live() {
                    // Non-suspend peer (e.g. legacy mock server): flush kept VT
                    // immediately.
                    self.coalescer.mark_immediate();
                }
            }
            // What was taken in while it was hidden is handed over when there is room, should
            // no whole screen follow.
            self.coalescer.mark_screen_dirty();
        } else {
            self.awaiting_unsuspend_state = awaiting_unsuspend;
        }
    }

    fn adopt_theme(&mut self) {
        if let Some(next_theme) = self.inbox.take_theme() {
            self.theme = next_theme;
            self.vt.set_theme(&self.theme);
            // Cells sessions re-resolve from the semantic mirror at 0 RTT.
            if let Some(delta) = self
                .cells_state
                .re_resolve_theme(&self.theme, &mut self.working_screen)
            {
                self.cells_fill
                    .merge(&delta, self.working_screen.cols, self.working_screen.rows);
                self.cells_changed = true;
            }
            if self.visible() {
                self.coalescer.mark_immediate();
            }
        }
    }

    /// Applies one quantum of queued events. Returns false once the inbox is closed.
    fn drain_events(&mut self, batch: &mut Vec<Event>) -> bool {
        batch.clear();
        let drained = self
            .inbox
            .drain_batch(batch, self.policy.feed_quantum_bytes);
        if drained.gap {
            // Before the batch is applied: its screen content was queued after the gap.
            self.on_gap();
        }
        let alive = drained.alive;
        if self.shared.resize_asked.swap(false, Ordering::AcqRel) {
            let target = unpack_size(self.shared.requested_size.swap(0, Ordering::AcqRel));
            self.note_resize_asked(Instant::now(), target);
        }
        self.parsed_in_batch = 0;
        for event in batch.drain(..) {
            self.on_event(event);
        }
        if self.parsed_in_batch > 0 {
            self.shared
                .bytes_parsed
                .fetch_add(self.parsed_in_batch, Ordering::Relaxed);
        }
        // After the batch: an event in it (a `Reconnected`) may be what makes asking possible.
        self.ask_for_owed_screen();
        alive
    }

    fn on_event(&mut self, event: Event) {
        match event {
            Event::State { state, .. } => self.on_state(*state),
            Event::Output { bytes, .. } => self.on_output(&bytes),
            Event::Repaint {
                cols,
                rows,
                view,
                bytes,
                ..
            } => self.on_repaint(cols, rows, view, &bytes),
            Event::Cells { payload, .. } => self.on_cells(&payload),
            Event::Bell { .. } => {
                self.bell_delta += 1;
                self.meta_dirty = true;
                self.coalescer.mark_dirty();
            }
            Event::Clipboard {
                selection, text, ..
            } => {
                if push_clipboard_write(&mut self.pending_clipboard_writes, selection, text) {
                    self.coalescer.mark_dirty();
                }
            }
            Event::Lagged { .. } => {
                if self.cells_active {
                    self.cells_state.on_lagged();
                }
            }
            Event::Exit {
                code, signal, seq, ..
            } => {
                self.exit_info = Some(ExitInfo { code, signal, seq });
                self.meta_dirty = true;
                self.coalescer.mark_immediate();
            }
            Event::Closed { ended, .. } => self.on_closed(ended),
            Event::TermError { code, message, .. } => {
                self.last_error = Some((code, message));
                self.meta_dirty = true;
                self.coalescer.mark_dirty();
            }
            Event::Reconnecting { .. } => self.on_reconnecting(),
            Event::Reconnected {
                instance,
                generation,
                ..
            } => self.on_reconnected(instance, generation),
            Event::Disconnected { code, message, .. } => {
                self.on_disconnected(code.as_deref(), message)
            }
            field if !self.state_events_active => self.on_field_event(field),
            _ => {}
        }
    }

    /// The one-field events a daemon before protocol 1.10 sends in place of `EVENT state`.
    fn on_field_event(&mut self, event: Event) {
        match event {
            Event::Size { cols, rows, .. } => self.on_size(cols, rows),
            Event::Title { title, .. } => {
                if self.osc_title != title {
                    self.osc_title = title;
                    self.meta_dirty = true;
                    self.synth_dirty = true;
                    self.coalescer.mark_dirty();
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
                if self.mouse_sgr != sgr || self.state_modes != Some(next_modes) {
                    self.mouse_sgr = sgr;
                    self.state_modes = Some(next_modes);
                    self.meta_dirty = true;
                    self.synth_dirty = true;
                    self.coalescer.mark_dirty();
                }
            }
            Event::Pwd { pwd: next_pwd, .. } => {
                if self.pwd.as_deref() != Some(next_pwd.as_str()) {
                    self.pwd = Some(next_pwd);
                    self.meta_dirty = true;
                    self.synth_dirty = true;
                    self.coalescer.mark_dirty();
                }
            }
            Event::Role { role, .. } => {
                self.current_role = role;
                if role != Role::Own {
                    self.transient_own = false;
                    self.last_transient_lease = None;
                }
                self.meta_dirty = true;
                self.synth_dirty = true;
                self.coalescer.mark_dirty();
            }
            Event::Owner { owner, .. } => {
                self.current_owner = owner;
                self.meta_dirty = true;
                self.synth_dirty = true;
                self.coalescer.mark_dirty();
            }
            Event::Writer { writer, .. } => {
                self.current_writer = writer;
                self.meta_dirty = true;
                self.synth_dirty = true;
                self.coalescer.mark_dirty();
            }
            _ => {}
        }
    }

    fn on_state(&mut self, state: StateEvent) {
        self.on_state_at(state, Instant::now());
    }

    fn on_state_at(&mut self, state: StateEvent, now: Instant) {
        if !self.accept_state(&state) {
            return;
        }
        self.adopt_size(state.cols, state.rows, now);
        self.osc_title.clone_from(&state.title);
        self.pwd = (!state.pwd.is_empty()).then(|| state.pwd.clone());
        self.mouse_sgr = state.modes.mouse_sgr;
        self.state_modes = Some(state.modes);
        self.current_role = state.you.role;
        self.current_owner = state.owner.clone();
        self.current_writer = state.last_writer.clone();
        self.transient_own = state.you.role == Role::Own && state.you.transient;
        self.current_suspended = state.you.suspended;
        if !self.visible() {
            self.saw_unsuspended_state_while_hidden = !state.you.suspended;
        }

        // Post-unsuspend authority rule (`rmuxai-lead` note): once the
        // authoritative `EVENT state` with `you.suspended == false` lands, clear
        // `awaiting_unsuspend_state` and apply all transitions strictly from it.
        if self.awaiting_unsuspend_state && !state.you.suspended {
            self.awaiting_unsuspend_state = false;
            self.shared
                .awaiting_unsuspend_state
                .store(false, Ordering::Release);
        }
        self.track_lease(&state);
        self.saw_state_this_conn = true;
        self.latest_state_event = Some(state);
        self.meta_dirty = true;
        self.coalescer.mark_dirty();
    }

    /// Moves the state cursor on to `state`, or returns false when it is older than what is shown.
    fn accept_state(&mut self, state: &StateEvent) -> bool {
        let current_instance = match &self.conn_state {
            PanelConnState::Live { instance, .. } if !instance.is_empty() => instance.clone(),
            _ => self
                .pending_live
                .as_ref()
                .map(|(inst, _)| inst.clone())
                .or_else(|| {
                    self.hub_weak
                        .upgrade()
                        .and_then(|h| h.termd_handle().welcome().instance)
                })
                .unwrap_or_default(),
        };
        let accept = self
            .seen_cursor
            .as_ref()
            .is_none_or(|c| c.accepts(&current_instance, state.generation, state.ver));
        if !accept {
            return false;
        }
        self.seen_cursor = Some(StateCursor {
            instance: current_instance,
            generation: state.generation,
            ver: state.ver,
        });
        self.created_at = Some(state.created_at);
        true
    }

    fn requested_resize_active(&self, now: Instant) -> bool {
        self.requested_resize_until.is_some_and(|until| now < until)
    }

    fn note_resize_asked(&mut self, now: Instant, target: Option<(u16, u16)>) {
        self.coalescer.arm_resize_hold(now);
        self.requested_resize_until = self.coalescer.resize_hold_until();
        self.requested_resize_target = target;
        self.text_at_resize = self.text_weight();
        self.output_since_resize_ask = false;
    }

    /// Resizes the `Vt` atomically if the authoritative PTY size changed.
    fn adopt_size(&mut self, cols: u16, rows: u16, now: Instant) {
        if cols == 0 || rows == 0 {
            return;
        }
        let resized = (self.vt.cols(), self.vt.rows()) != (cols, rows);
        if resized {
            self.vt.resize(cols, rows);
        }
        if resized {
            if self.cells_active {
                if self.requested_resize_active(now) {
                    self.coalescer.arm_resize_hold(now);
                    self.requested_resize_until = self.coalescer.resize_hold_until();
                }
            } else {
                self.shared
                    .working_size
                    .store(pack_size(cols, rows), Ordering::Release);
                self.viewing_scrollback = false;
                self.view_offset_zeroed = true;
                self.coalescer.note_resize(now);
            }
            if !self.output_since_resize_ask {
                self.text_at_resize = self.text_weight();
            }
        }
    }

    /// Ownership recovery, one `EVENT state` at a time: what to remember so a lease or a durable
    /// ownership lost with the connection can be asked for again (see [`Self::recover_ownership`]).
    fn track_lease(&mut self, state: &StateEvent) {
        // Reset point (4): generation mismatch clears any stale lease.
        if state.generation > 0
            && self
                .last_transient_lease
                .as_ref()
                .is_some_and(|l| l.generation != state.generation)
        {
            self.last_transient_lease = None;
        }

        match (state.you.role, state.you.transient) {
            (Role::Own, true) => {
                self.was_durable_owner = false;
                self.recall_sent_for_conn = false;
                // A lease the caller holds is its own to keep or let go:
                // never cached for a recall.
                if let Some(token) = state
                    .you
                    .lease
                    .as_ref()
                    .filter(|_| !self.shared.caller_lease.load(Ordering::Acquire))
                {
                    self.last_transient_lease = Some(CachedLease {
                        generation: state.generation,
                        lease: token.clone(),
                        size: (state.cols > 0 && state.rows > 0)
                            .then_some((state.cols, state.rows)),
                    });
                }
            }
            (Role::Own, false) => {
                // Reset point (1): durable Own clears transient lease.
                self.last_transient_lease = None;
                self.was_durable_owner = true;
                self.reclaim_sent_for_conn = false;
            }
            (Role::Watch, _) => {
                // Reset point (1): Watch clears both transient and durable flags.
                self.last_transient_lease = None;
                self.was_durable_owner = false;
            }
            (Role::Attach, _) => {
                if self.saw_state_this_conn {
                    // Reset point (2): live preemption while connected (or while
                    // suspended -> unsuspended) by another conn clears both flags.
                    if state
                        .owner
                        .as_ref()
                        .is_some_and(|o| o.conn != state.you.conn)
                    {
                        self.last_transient_lease = None;
                        self.was_durable_owner = false;
                    }
                    if matches!(
                        state.reason,
                        Some(StateReason::Release | StateReason::Upgrade)
                    ) {
                        self.last_transient_lease = None;
                        if state.reason == Some(StateReason::Release) {
                            self.was_durable_owner = false;
                        }
                    }
                } else {
                    // First `EVENT state` on a fresh/reconnected connection:
                    // - For durable owner: if another device took while offline,
                    //   clear `was_durable_owner` and never steal.
                    if state.owner.is_some() {
                        self.was_durable_owner = false;
                    }
                    // - For transient lease: keep `last_transient_lease` even if
                    //   `prior_owner` was reinstated on EOF, UNLESS `!visible`
                    //   on wake (reset point 7).
                    if !self.visible() {
                        self.last_transient_lease = None;
                    }
                }
            }
        }
    }

    /// Frames of this terminal's stream were dropped before they reached this thread
    /// ([`crate::inbox`]): a whole screen is owed, and nothing of the old stream is applied
    /// until it comes. A cells mirror drops deltas until a `FULL`; raw bytes are not fed.
    fn on_gap(&mut self) {
        self.shared.inbox_overflows.fetch_add(1, Ordering::Relaxed);
        self.gap = Gap {
            wanted: true,
            asked: false,
            refusals: 0,
        };
        if self.cells_active {
            self.cells_state.on_frames_dropped();
        }
    }

    /// Asks the daemon for the screen a gap owes, once per gap and again after a refusal, when
    /// there is a terminal and a connection to ask (during a reconnect the request waits for
    /// `Reconnected`, whose restore screen may itself have been dropped).
    fn ask_for_owed_screen(&mut self) {
        if !self.gap.wanted || self.gap.asked {
            return;
        }
        if self.closed || self.conn_state.is_ended() {
            self.gap = Gap::default();
            return;
        }
        if !self.may_paint() {
            return;
        }
        self.gap.asked = true;
        self.request_repaint(Some(Arc::clone(&self.inbox)));
    }

    /// A whole screen arrived: whatever gap there was is behind it.
    fn gap_closed(&mut self) {
        self.gap = Gap::default();
    }

    fn on_output(&mut self, bytes: &[u8]) {
        if !self.conn_state.is_live() || self.gap.wanted || self.cells_active {
            return;
        }
        self.parsed_in_batch += bytes.len() as u64;
        let in_frame_before = self.vt.synchronized_output();
        feed_vt_slice(
            &mut self.vt,
            bytes,
            &mut self.vt_errors_since_publish,
            &self.shared,
        );
        let mut had_clipboard = false;
        for ev in self.vt.drain_events() {
            if let VtEvent::ClipboardWrite { selection, text } = ev {
                let sel = if selection == 0 {
                    "c".to_owned()
                } else {
                    char::from(selection).to_string()
                };
                if push_clipboard_write(&mut self.pending_clipboard_writes, sel, text) {
                    had_clipboard = true;
                }
            }
        }
        if had_clipboard {
            self.coalescer.mark_dirty();
        }
        if self.visible() {
            self.coalescer.note_output(Instant::now());
        }
        self.output_since_resize_ask = true;
        clear_opens_frame(
            bytes,
            in_frame_before,
            &mut self.uses_sync_frames,
            &mut self.clear_awaits_frame,
        );
    }

    fn may_paint(&self) -> bool {
        self.pending_live.is_some() || self.conn_state.is_live()
    }

    fn on_repaint(&mut self, cols: u16, rows: u16, view: bool, bytes: &[u8]) {
        if !self.may_paint() || self.cells_active {
            return;
        }
        self.parsed_in_batch += bytes.len() as u64;
        self.gap_closed();
        self.vt = Vt::new(cols, rows, &self.theme);
        self.shared
            .working_size
            .store(pack_size(cols, rows), Ordering::Release);
        feed_vt_slice(
            &mut self.vt,
            bytes,
            &mut self.vt_errors_since_publish,
            &self.shared,
        );
        // Repaints replay terminal history/preamble: discard side-channel events so
        // reconnects never re-fire stale OSC 52 clipboard writes.
        let _ = self.vt.drain_events().count();
        self.prev_vt_title.clear();
        self.clear_awaits_frame = false;
        self.on_whole_screen(view);
    }

    /// A whole screen arrived: go `Live` if that was pending, follow it into or out of scrollback
    /// and publish at once.
    fn on_whole_screen(&mut self, view: bool) {
        if let Some((instance, generation)) = self.pending_live.take() {
            self.shared.pending_live.store(false, Ordering::Release);
            self.conn_state = PanelConnState::Live {
                instance,
                generation,
            };
            self.meta_dirty = true;
        }
        self.screen_cleared = false;
        self.cleared_for_delta = false;
        if view || self.viewing_scrollback {
            self.pending_scrollback_repaint = true;
        }
        if self.viewing_scrollback != view {
            self.viewing_scrollback = view;
            self.meta_dirty = true;
        }
        if !view {
            self.view_offset_zeroed = true;
            self.meta_dirty = true;
            self.grow_repaint_due = None;
        }
        if !self.state_events_active {
            self.synth_dirty = true;
        }
        self.coalescer.mark_immediate();
    }

    fn on_cells(&mut self, payload: &[u8]) {
        self.on_cells_at(payload, Instant::now());
    }

    fn on_cells_at(&mut self, payload: &[u8], now: Instant) {
        // By sending this frame the daemon used up the subscription's credit, whatever is
        // made of the frame here: it sends no other until it is granted again.
        let owed_before = std::mem::replace(&mut self.credit_owed, true);
        if !self.may_paint() {
            return;
        }
        self.shared.cells_frames.fetch_add(1, Ordering::Relaxed);
        self.shared
            .cells_wire_bytes
            .fetch_add(payload.len() as u64, Ordering::Relaxed);
        if !self.cells_active {
            self.cells_active = true;
            self.cells_state.reset();
        }
        let frame = match self.cells_state.decode(&self.session_id, payload) {
            Ok(frame) => frame,
            Err(step) => return self.on_cells_refused(step),
        };
        if frame.header.is_view() {
            // The answer to a request for scrollback: it left the credit as it was.
            self.credit_owed = owed_before;
        }
        if frame.header.uses_sync() {
            // A program opened a synchronized update since the last frame. (The daemon holds
            // an open update itself, so a frame that says `SYNC_ACTIVE` is rare now; this is
            // how the session knows to keep back a screen such a program has just emptied.)
            // Remembered until a kept-back screen times out: the daemon says it once for each
            // update, not on every frame.
            self.uses_sync_frames = true;
        }
        let full = frame.header.is_full();
        if !full && !self.conn_state.is_live() {
            return;
        }
        // A FULL is a lifecycle boundary (published at once, like a `REPAINT`)
        // when it ends a reconnect, a resync or the first subscribe, enters,
        // moves or leaves scrollback, or reflects an unrequested external
        // resize. When *this session* requested the resize (`requested_resize_hold`),
        // the daemon's immediate pre-`SIGWINCH` `FULL` enters the post-resize
        // redraw hold instead so the program's `SIGWINCH` redraw coalesces into
        // one publication (and `!has_room` stays respected). A same-size `FULL`
        // sent mid-stream also coalesces like a delta.
        let resync_full =
            full && (self.cells_state.last_frame_id.is_none() || self.cells_state.awaiting_resync);
        // DECSET 2026 Option A: a non-sync frame that empties a non-empty
        // screen opens a held frame, as a clear outside a sync frame does for
        // `raw`. Single-burst `?2026h...redraw...?2026l` frames arrive with
        // `SYNC_ACTIVE = 0` and visible text, releasing the hold immediately.
        let prev_sync = self.cells_state.sync_active;
        let next_sync = frame.header.is_sync_active();
        let watch_clear = self.uses_sync_frames && !prev_sync && !next_sync;
        let prev_has_text = watch_clear
            && !self.clear_awaits_frame
            && screen_text::has_visible_text(&self.working_screen);
        let frame_resizes = full
            && (frame.header.cols, frame.header.rows)
                != (self.working_screen.cols, self.working_screen.rows);
        if frame_resizes && !self.output_since_resize_ask && self.requested_resize_active(now) {
            self.text_at_resize = self.text_weight();
        }
        let applied =
            match self
                .cells_state
                .apply(&self.session_id, frame, &mut self.working_screen)
            {
                CellsStep::Applied(applied) => applied,
                step => return self.on_cells_refused(step),
            };
        if full {
            self.gap_closed();
            self.shared.working_size.store(
                pack_size(self.working_screen.cols, self.working_screen.rows),
                Ordering::Release,
            );
        }
        self.note_cells_applied(&applied, payload.len() as u64);
        // The whole screen a daemon sends when it unsuspends a terminal that is shown again.
        let after_unsuspend = full && std::mem::take(&mut self.unsuspend_screen_due);
        let requested_resize_hold = applied.fill.resized
            && self.requested_resize_active(now)
            && self.coalescer.resize_hold_active(now);
        let lifecycle = full
            && (resync_full
                || after_unsuspend
                || self.pending_live.is_some()
                || applied.view
                || self.viewing_scrollback
                || (applied.fill.resized && !requested_resize_hold));
        let need_next_text = !next_sync
            && !prev_sync
            && !lifecycle
            && (self.clear_awaits_frame || (watch_clear && prev_has_text));
        let next_has_text = need_next_text && screen_text::has_visible_text(&self.working_screen);
        step_cells_clear_hold(
            prev_sync,
            next_sync,
            lifecycle,
            prev_has_text,
            next_has_text,
            &mut self.uses_sync_frames,
            &mut self.clear_awaits_frame,
        );
        if lifecycle {
            if !next_sync {
                self.clear_awaits_frame = false;
            }
            self.on_whole_screen(applied.view);
        } else {
            if self.visible() {
                self.coalescer.note_output(now);
            }
            self.output_since_resize_ask = true;
        }
    }

    /// Clears a past decode error, counts the frame's bytes and keeps its fill for the next publish.
    fn note_cells_applied(&mut self, applied: &Applied, payload_len: u64) {
        if self
            .last_error
            .as_ref()
            .is_some_and(|(code, _)| code == "cells_decode")
        {
            self.last_error = None;
            self.meta_dirty = true;
        }
        match self.cells_state.last_cells_seq {
            None => {
                self.parsed_in_batch += payload_len;
                self.cells_state.last_cells_seq = Some(applied.seq);
            }
            Some(prev) if !applied.view => {
                self.parsed_in_batch += applied.seq.saturating_sub(prev);
                self.cells_state.last_cells_seq = Some(applied.seq);
            }
            Some(_) => {}
        }
        if applied.changed || applied.fill.resized {
            self.cells_fill.merge(
                &applied.fill,
                self.working_screen.cols,
                self.working_screen.rows,
            );
            self.cells_changed = true;
        }
    }

    fn on_cells_refused(&mut self, step: CellsStep) {
        match step {
            CellsStep::RequestRepaint => self.request_repaint(Some(Arc::clone(&self.inbox))),
            CellsStep::DecodeFailed(msg) => {
                self.last_error = Some(("cells_decode".to_owned(), msg));
                self.meta_dirty = true;
                self.coalescer.mark_dirty();
            }
            CellsStep::Dropped | CellsStep::Applied(_) => {}
        }
    }

    /// Asks the daemon for a whole screen. `inbox` is told if the request fails.
    fn request_repaint(&self, inbox: Option<Arc<SessionInbox>>) {
        if let Some(hub) = self.hub_weak.upgrade() {
            hub.send_async(AsyncCmd::Repaint {
                handle: self.handle,
                id: self.session_id.clone(),
                shared: Arc::clone(&self.shared),
                inbox,
            });
        }
    }

    fn text_weight(&self) -> usize {
        current_text_weight(self.cells_active, &self.working_screen, &self.vt)
    }

    fn on_size(&mut self, cols: u16, rows: u16) {
        let (prev_cols, prev_rows) = (self.vt.cols(), self.vt.rows());
        let on_alt = self.vt.modes().alt_screen;
        self.vt.resize(cols, rows);
        self.shared
            .working_size
            .store(pack_size(cols, rows), Ordering::Release);
        let grew_primary = !on_alt && (cols > prev_cols || rows > prev_rows);
        self.viewing_scrollback = false;
        self.pending_scrollback_repaint = false;
        self.view_offset_zeroed = true;
        self.meta_dirty = true;
        self.synth_dirty = true;
        self.coalescer.note_resize(Instant::now());
        if !self.output_since_resize_ask {
            self.text_at_resize = self.text_weight();
        }
        let daemon_repaints = self
            .hub_weak
            .upgrade()
            .is_some_and(|hub| daemon_repaints_after_grow(hub.termd_handle().welcome().proto));
        if on_alt || daemon_repaints {
            self.grow_repaint_due = None;
        } else if grew_primary || self.grow_repaint_due.is_some() {
            if self.policy.grow_repaint_settle.is_zero() {
                self.grow_repaint_due = None;
                self.request_repaint(None);
            } else {
                self.grow_repaint_due = Some(Instant::now() + self.policy.grow_repaint_settle);
            }
        }
    }

    fn on_closed(&mut self, ended: Option<EndedInfo>) {
        self.closed = true;
        self.deferred_unsuspend_resize = None;
        self.pending_live = None;
        self.shared.pending_live.store(false, Ordering::Release);
        self.credit_owed = false;
        self.waited_for_room_with_credit_owed = false;
        self.awaiting_unsuspend_state = false;
        self.saw_unsuspended_state_while_hidden = false;
        self.shared
            .awaiting_unsuspend_state
            .store(false, Ordering::Release);
        self.current_owner = None;
        self.current_writer = None;
        // Reset point (6): `no_terminal` / `EVENT closed` clears ownership recovery.
        self.last_transient_lease = None;
        self.was_durable_owner = false;
        self.transient_own = false;

        if !self.conn_state.is_ended() {
            if let Some(ended_info) = ended {
                let panel_exit = ended_info.exit.map(|e| PanelExitInfo {
                    code: e.code,
                    signal: e.signal,
                });
                if self.exit_info.is_none() {
                    if let Some(ref ex) = panel_exit {
                        self.exit_info = Some(ExitInfo {
                            code: ex.code,
                            signal: ex.signal.clone(),
                            seq: 0,
                        });
                    }
                }
                self.conn_state = PanelConnState::Ended {
                    exit: panel_exit,
                    ended_at_ms: Some(ended_info.at_ms),
                    ended_at_approx: false,
                    dismissible: true,
                };
                self.clear_on_leave_live();
            } else {
                self.conn_state = PanelConnState::Ended {
                    exit: self.exit_info.as_ref().map(|e| PanelExitInfo {
                        code: e.code,
                        signal: e.signal.clone(),
                    }),
                    ended_at_ms: Some(epoch_now_ms()),
                    ended_at_approx: false,
                    dismissible: false,
                };
            }
        }
        self.meta_dirty = true;
        self.coalescer.mark_immediate();
    }

    fn on_reconnecting(&mut self) {
        if self.conn_state.is_ended() {
            return;
        }
        self.deferred_unsuspend_resize = None;
        self.pending_live = None;
        self.shared.pending_live.store(false, Ordering::Release);
        // The subscription is put back with a grant of the daemon's own.
        self.credit_owed = false;
        self.waited_for_room_with_credit_owed = false;
        self.saw_state_this_conn = false;
        self.saw_unsuspended_state_while_hidden = false;
        self.recall_sent_for_conn = false;
        self.reclaim_sent_for_conn = false;
        self.current_owner = None;
        self.current_writer = None;
        self.conn_state = PanelConnState::Reconnecting;
        self.clear_on_leave_live();
        self.meta_dirty = true;
        self.coalescer.mark_immediate();
    }

    fn on_reconnected(&mut self, instance: Option<String>, generation: Option<u64>) {
        if self.conn_state.is_ended() {
            return;
        }
        let gen = generation.unwrap_or(0);
        if gen > 0
            && self
                .last_transient_lease
                .as_ref()
                .is_some_and(|l| l.generation != gen)
        {
            self.last_transient_lease = None;
            self.transient_own = false;
            self.meta_dirty = true;
        }
        self.pending_live = Some((instance.unwrap_or_default(), gen));
        self.shared.pending_live.store(true, Ordering::Release);
    }

    fn on_disconnected(&mut self, code: Option<&str>, message: String) {
        if self.conn_state.is_ended() {
            return;
        }
        self.deferred_unsuspend_resize = None;
        self.pending_live = None;
        self.shared.pending_live.store(false, Ordering::Release);
        self.credit_owed = false;
        self.waited_for_room_with_credit_owed = false;
        self.awaiting_unsuspend_state = false;
        self.saw_unsuspended_state_while_hidden = false;
        self.shared
            .awaiting_unsuspend_state
            .store(false, Ordering::Release);
        self.current_owner = None;
        self.current_writer = None;
        // Reset point (6): the connection is over, and ownership recovery with it.
        self.last_transient_lease = None;
        self.was_durable_owner = false;
        self.transient_own = false;
        self.conn_state = self.after_disconnect(code, message);
        self.clear_on_leave_live();
        self.meta_dirty = true;
        self.coalescer.mark_immediate();
    }

    /// What the panel shows once the daemon link ended with `code`.
    fn after_disconnect(&self, code: Option<&str>, detail: String) -> PanelConnState {
        if code != Some(code::EXITING) {
            return PanelConnState::Lost { detail };
        }
        PanelConnState::Ended {
            exit: self.exit_info.as_ref().map(|e| PanelExitInfo {
                code: e.code,
                signal: e.signal.clone(),
            }),
            ended_at_ms: Some(epoch_now_ms()),
            ended_at_approx: false,
            dismissible: false,
        }
    }

    /// Blanks the `Vt`, the CELLS mirror and the screen when the session leaves `Live`.
    fn clear_on_leave_live(&mut self) {
        // A request made on the connection that just went is void; the screen is still owed.
        self.gap.asked = false;
        self.cells_state.reset();
        self.cells_fill.take();
        self.cells_changed = false;
        let cols = self.vt.cols().max(1);
        let rows = self.vt.rows().max(1);
        self.vt = Vt::new(cols, rows, &self.theme);
        clear_screen_cells(&mut self.working_screen);
        self.clear_awaits_frame = false;
        self.grow_repaint_due = None;
        self.requested_resize_until = None;
        self.requested_resize_target = None;
        self.waited_for_room_with_credit_owed = false;
        self.viewing_scrollback = false;
        self.pending_scrollback_repaint = false;
        self.view_offset_zeroed = true;
        self.screen_cleared = true;
        self.cleared_for_delta = true;
    }

    /// Reset points (3) and (5): a release or a refused take ends recovery, after any
    /// `EVENT state` that was still queued when it ran.
    fn apply_refusals(&mut self, refusals: &Refusals) {
        if refusals.released {
            // Reset point (3): explicit release clears transient recall and durable reclaim even
            // if a pre-release `EVENT state` was still queued in `inbox` when release ran.
            if self.last_transient_lease.take().is_some()
                || self.was_durable_owner
                || self.transient_own
            {
                self.was_durable_owner = false;
                self.transient_own = false;
                self.meta_dirty = true;
                self.coalescer.mark_dirty();
            }
        }
        if refusals.recall {
            // Reset point (5): any take(recall) refusal clears cached lease immediately.
            if self.last_transient_lease.take().is_some() || self.transient_own {
                self.transient_own = false;
                self.meta_dirty = true;
                self.coalescer.mark_dirty();
            }
        }
        if refusals.reclaim && self.was_durable_owner {
            self.was_durable_owner = false;
            self.meta_dirty = true;
            self.coalescer.mark_dirty();
        }
    }

    /// The sole ownership-recovery controller. Runs only once `Live`, with an `EVENT state` from
    /// this connection, no unsuspend pending and every queued event applied.
    fn recover_ownership(&mut self) {
        let PanelConnState::Live { generation, .. } = self.conn_state else {
            return;
        };
        if self.inbox.has_queued_items() || self.awaiting_unsuspend_state {
            return;
        }
        self.flush_deferred_resize();
        if !self.visible() {
            if self.last_transient_lease.take().is_some() {
                self.transient_own = false;
                self.meta_dirty = true;
                self.coalescer.mark_dirty();
            }
        } else if self.current_role == Role::Attach && self.saw_state_this_conn {
            if let Some(lease) = self.last_transient_lease.clone() {
                if !self.recall_sent_for_conn {
                    self.recall_lease(lease, generation);
                }
            } else if self.was_durable_owner && !self.reclaim_sent_for_conn {
                self.reclaim_durable();
            }
        }
    }

    /// Sends the resize asked for while an unsuspend was pending, using the role and owner that
    /// came with it: never silently dropped.
    fn flush_deferred_resize(&mut self) {
        if !self.visible() || self.closed || self.exit_info.is_some() {
            return;
        }
        if let Some((cols, rows, take_first)) = self.deferred_unsuspend_resize.take() {
            if self.current_role == Role::Own || take_first {
                self.shared.note_resize_request(cols, rows);
                if let Some(hub) = self.hub_weak.upgrade() {
                    hub.send_async(AsyncCmd::Resize {
                        handle: self.handle,
                        id: self.session_id.clone(),
                        cols,
                        rows,
                        take_first,
                        take_opts: TakeOptions::default(),
                        shared: Arc::clone(&self.shared),
                        wake: hub.wake_fn(),
                    });
                }
            } else {
                // Demoted while hidden: push a refusal so the host snaps the
                // preview box back and offers ownership confirmation cleanly.
                {
                    let mut guard = self.shared.published.locked();
                    guard.pending_take_refusals.push(TakeRefusal {
                        code: code::NOT_OWNER.to_owned(),
                        message: "only the owner resizes; use take".to_owned(),
                        owner: self.current_owner.clone(),
                    });
                }
                self.shared.has_news.store(true, Ordering::Release);
                (self.wake)();
            }
        }
    }

    fn recall_lease(&mut self, lease: CachedLease, generation: u64) {
        if generation > 0 && lease.generation == generation {
            self.recall_sent_for_conn = true;
            if let Some(hub) = self.hub_weak.upgrade() {
                if hub.termd_handle().welcome().has_feature("lease_recall") {
                    hub.send_async(AsyncCmd::Take {
                        handle: self.handle,
                        id: self.session_id.clone(),
                        opts: TakeOptions {
                            size: lease.size,
                            if_vacant: true,
                            transient: true,
                            lease: Some(lease.lease),
                            recall: true,
                        },
                        silent_refusal: true,
                        reclaim_durable: false,
                        shared: Arc::clone(&self.shared),
                        inbox: Arc::clone(&self.inbox),
                        wake: hub.wake_fn(),
                    });
                } else {
                    self.last_transient_lease = None;
                    self.meta_dirty = true;
                    self.coalescer.mark_dirty();
                }
            }
        } else {
            self.last_transient_lease = None;
            self.meta_dirty = true;
            self.coalescer.mark_dirty();
        }
    }

    fn reclaim_durable(&mut self) {
        if self.current_owner.is_none() {
            self.reclaim_sent_for_conn = true;
            if let Some(hub) = self.hub_weak.upgrade() {
                hub.send_async(AsyncCmd::Take {
                    handle: self.handle,
                    id: self.session_id.clone(),
                    opts: TakeOptions {
                        size: None,
                        if_vacant: true,
                        transient: false,
                        lease: None,
                        recall: false,
                    },
                    silent_refusal: true,
                    reclaim_durable: true,
                    shared: Arc::clone(&self.shared),
                    inbox: Arc::clone(&self.inbox),
                    wake: hub.wake_fn(),
                });
            }
        } else {
            self.was_durable_owner = false;
            self.meta_dirty = true;
            self.coalescer.mark_dirty();
        }
    }

    fn repaint_after_grow(&mut self, alive: bool) {
        if let Some(due) = self.grow_repaint_due {
            if Instant::now() >= due {
                self.grow_repaint_due = None;
                if alive && !self.closed && self.exit_info.is_none() && self.conn_state.is_live() {
                    self.request_repaint(None);
                }
            }
        }
    }

    /// Publishes what changed since the last publish, and wakes the reader if anything did.
    /// Hands the consumer what changed. `with_screen: false` leaves the screen out of it (the
    /// consumer has no room for one): only what is not screen content goes.
    fn publish(&mut self, sync_active: bool, daemon_proto_1_11: bool, with_screen: bool) {
        self.fill_scratch.has_fill = false;
        let parsed_snapshot = self.shared.bytes_parsed.load(Ordering::Relaxed);
        let publish_screen = with_screen && (self.visible() || self.screen_cleared);
        if publish_screen {
            self.waited_for_room_with_credit_owed = false;
        }
        let (mut screen_changed, cursor_color) = if publish_screen {
            let (changed, color) = self.fill_working_screen(sync_active);
            (changed, Some(color))
        } else {
            (false, None)
        };
        if publish_screen && !self.screen_cleared {
            if self.viewing_scrollback && self.working_screen.cursor.visible {
                self.working_screen.cursor.visible = false;
                self.working_screen.generation += 1;
                screen_changed = true;
            }
            self.follow_screen_title();
        }
        if !self.state_events_active && (self.synth_dirty || (publish_screen && screen_changed)) {
            self.synthesize_state();
        }

        let stored =
            self.store_published(publish_screen, cursor_color, sync_active, daemon_proto_1_11);
        if publish_screen
            && self.fill_scratch.has_fill
            && self.fill_scratch.delta.resized
            && self.requested_resize_target
                == Some((self.working_screen.cols, self.working_screen.rows))
        {
            self.requested_resize_until = None;
            self.requested_resize_target = None;
        }
        let news = screen_changed || stored || self.fill_scratch.has_fill;
        // Counted before it is news: whoever takes the news finds it counted.
        if news {
            self.shared.publishes.fetch_add(1, Ordering::Relaxed);
        }
        // Also when these bytes left the screen as it was (e.g. no-op control sequences), so
        // waiters know they were processed and checked. Before the news flag, like the count:
        // whoever takes the news finds the bytes accounted for.
        if publish_screen {
            self.shared
                .published_bytes
                .store(parsed_snapshot, Ordering::Release);
        }
        // The consumer is woken for the first news it has not taken, not for each: what comes
        // after is in the slot when it looks.
        let woken_already = news && self.shared.has_news.swap(true, Ordering::AcqRel);
        if news && !woken_already {
            (self.wake)();
        }
    }

    /// Brings `working_screen` up to date and keeps the fill for the reader. Returns whether the
    /// screen changed, and its cursor color.
    fn fill_working_screen(&mut self, sync_active: bool) -> (bool, u32) {
        if self.screen_cleared {
            let cleared = std::mem::take(&mut self.cleared_for_delta);
            let vt_errors = std::mem::take(&mut self.vt_errors_since_publish);
            if cleared || vt_errors > 0 {
                self.fill_scratch.has_fill = true;
                self.fill_scratch.delta = ScreenFillDelta {
                    resized: cleared,
                    vt_errors,
                    ..ScreenFillDelta::default()
                };
            }
            return (cleared, self.vt.cursor_color());
        }
        if self.cells_active {
            let changed = self.finish_cells_screen(sync_active);
            if std::mem::take(&mut self.pending_scrollback_repaint) {
                self.fill_scratch.has_fill = true;
                self.fill_scratch.delta.scrollback_repaint = true;
            }
            return (changed, self.working_screen.cursor_color);
        }
        let changed = self.vt.fill(&mut self.working_screen);
        let vt_errors = std::mem::take(&mut self.vt_errors_since_publish);
        let scrollback_repaint = std::mem::take(&mut self.pending_scrollback_repaint);
        if changed {
            self.fill_scratch
                .capture_from_vt(self.vt.last_fill_delta(), vt_errors);
            if scrollback_repaint {
                self.fill_scratch.delta.scrollback_repaint = true;
            }
        } else if vt_errors > 0 || scrollback_repaint {
            self.fill_scratch.has_fill = true;
            self.fill_scratch.delta = ScreenFillDelta {
                vt_errors,
                scrollback_repaint,
                ..ScreenFillDelta::default()
            };
        }
        (changed, self.vt.cursor_color())
    }

    /// Cells session: every frame is already in `working_screen`, so only the modes and title
    /// (from `EVENT state` and `SYNC_ACTIVE`) are written here. No `Vt`.
    fn finish_cells_screen(&mut self, sync_active: bool) -> bool {
        let mut changed = std::mem::take(&mut self.cells_changed);
        let next_modes = cells_screen_modes(self.state_modes, sync_active);
        let mut meta_changed = false;
        if self.working_screen.modes != next_modes {
            self.working_screen.modes = next_modes;
            meta_changed = true;
        }
        if self.working_screen.title != self.osc_title {
            self.working_screen.title.clone_from(&self.osc_title);
            meta_changed = true;
        }
        if meta_changed {
            self.working_screen.generation += 1;
            changed = true;
        }
        self.vt_errors_since_publish = 0;
        if let Some(delta) = self.cells_fill.take() {
            self.fill_scratch.has_fill = true;
            self.fill_scratch.delta = delta;
        }
        changed
    }

    /// Takes on a title the program set on the screen itself.
    fn follow_screen_title(&mut self) {
        if self.working_screen.title == self.prev_vt_title {
            return;
        }
        self.prev_vt_title.clone_from(&self.working_screen.title);
        if !self.state_events_active && self.osc_title != self.working_screen.title {
            self.osc_title.clone_from(&self.working_screen.title);
            self.meta_dirty = true;
            self.synth_dirty = true;
        }
    }

    /// For a daemon without `state_table` (before protocol 1.10): a `StateEvent` made from what the
    /// `Vt` and the one-field events said, so readers have one `News::State` to follow.
    fn synthesize_state(&mut self) {
        let effective_modes = self
            .state_modes
            .map(wire_modes_to_cell_modes)
            .unwrap_or(self.working_screen.modes);
        let (inst, gen) = match &self.conn_state {
            PanelConnState::Live {
                instance,
                generation,
            } => (instance.clone(), *generation),
            _ => (String::new(), 0),
        };
        let needs_synth = self.synth_dirty
            || self.latest_state_event.as_ref().is_none_or(|prev| {
                prev.cols != self.working_screen.cols
                    || prev.rows != self.working_screen.rows
                    || prev.title != self.osc_title
                    || wire_modes_to_cell_modes(prev.modes) != effective_modes
            });
        if needs_synth {
            self.synthetic_ver += 1;
            self.synth_dirty = false;
            self.seen_cursor = Some(StateCursor {
                instance: inst,
                generation: gen,
                ver: self.synthetic_ver,
            });
            self.latest_state_event = Some(StateEvent {
                ver: self.synthetic_ver,
                generation: gen,
                created_at: self.created_at.unwrap_or(0),
                cols: self.working_screen.cols,
                rows: self.working_screen.rows,
                modes: cell_modes_to_wire_modes(effective_modes, self.mouse_sgr),
                title: self.osc_title.clone(),
                pwd: self.pwd.clone().unwrap_or_default(),
                owner: self.current_owner.clone(),
                last_writer: self.current_writer.clone(),
                you: StateYou {
                    conn: 0,
                    role: self.current_role,
                    transient: self.transient_own,
                    lease: self.last_transient_lease.as_ref().map(|l| l.lease.clone()),
                    viewport: None,
                    suspended: self.current_suspended,
                },
                reason: None,
            });
            self.meta_dirty = true;
        }
    }

    /// Copies the screen and what is known about the terminal into the published slot. Returns
    /// whether that changed anything a reader sees.
    fn store_published(
        &mut self,
        publish_screen: bool,
        cursor_color: Option<u32>,
        sync_active: bool,
        daemon_proto_1_11: bool,
    ) -> bool {
        let mut slot = self.shared.published.locked();
        let slot = &mut *slot;
        let base_modes = if publish_screen {
            self.working_screen.modes
        } else {
            slot.meta.modes
        };
        let modes = self.published_modes(base_modes, sync_active, daemon_proto_1_11);
        let mut copied = false;
        if publish_screen {
            let mut meta_changed = false;
            if self.working_screen.title != self.osc_title {
                self.working_screen.title.clone_from(&self.osc_title);
                meta_changed = true;
            }
            if daemon_proto_1_11 && self.working_screen.modes != modes {
                self.working_screen.modes = modes;
                meta_changed = true;
            }
            if meta_changed {
                self.working_screen.generation = self.working_screen.generation.saturating_add(1);
            }
            // A screen that its reader will see as changed takes the consumer's room (the
            // reader's own test: what a frame draws, so not the modes and not the title). It
            // says so here, with the slot held, and numbers the screen, before the consumer
            // can see it: the consumer's "used it" (`TerminalSession::frame_presented`) counts
            // only for the screen it took, so room is never returned for one it has not.
            if screen_needs_sync(&self.working_screen, &slot.screen) {
                self.shared.room.take();
            }
            copied = sync_screen_into(&self.working_screen, &self.osc_title, &mut slot.screen);
            if self.fill_scratch.has_fill {
                slot.pending_delta.merge(
                    &self.fill_scratch.delta,
                    self.working_screen.cols,
                    self.working_screen.rows,
                );
            }
        } else if self.cells_active {
            self.working_screen.modes = modes;
        }
        // A publication without a screen leaves the published one as it is: its readers get
        // the modes from `meta` (`TerminalSession::pump`), and a mode written here without a
        // generation would put the reader's copy ahead of the screen it is a copy of.
        if daemon_proto_1_11 && publish_screen {
            slot.screen.modes = modes;
        }

        let meta = &mut slot.meta;
        let mut updated = std::mem::take(&mut self.meta_dirty);
        updated |= replace_if_changed(&mut meta.state_cursor, &self.seen_cursor);
        updated |= replace_if_changed(&mut meta.state_event, &self.latest_state_event);
        updated |= replace_if_changed(&mut meta.created_at, &self.created_at);
        updated |= replace_if_changed(&mut meta.modes, &modes);
        if let Some(color) = cursor_color {
            updated |= replace_if_changed(&mut meta.cursor_color, &color);
        }
        updated |= replace_if_changed(&mut meta.osc_title, &self.osc_title);
        updated |= replace_if_changed(&mut meta.pwd, &self.pwd);
        updated |= replace_if_changed(&mut meta.mouse_sgr, &self.mouse_sgr);
        let scrollback = ScrollbackState {
            offset: self.scrollback_offset,
            max: self.scrollback_max.max(self.scrollback_offset),
            viewing: self.viewing_scrollback,
            at_bottom: self.scrollback_offset == 0 && !self.viewing_scrollback,
        };
        updated |= replace_if_changed(&mut meta.scrollback, &scrollback);
        updated |= self.bell_delta > 0;
        meta.bell_total += std::mem::take(&mut self.bell_delta);
        updated |= replace_if_changed(&mut meta.role, &self.current_role);
        updated |= replace_if_changed(&mut meta.owner, &self.current_owner);
        updated |= replace_if_changed(&mut meta.last_writer, &self.current_writer);
        updated |= replace_if_changed(&mut meta.transient_own, &self.transient_own);
        updated |= replace_if_changed(&mut meta.cached_lease, &self.last_transient_lease);
        updated |= replace_if_changed(&mut meta.was_durable_owner, &self.was_durable_owner);
        updated |= replace_if_changed(&mut meta.suspended, &self.current_suspended);
        updated |= replace_if_changed(&mut meta.conn_state, &self.conn_state);
        updated |= replace_if_changed(&mut meta.exit, &self.exit_info);
        updated |= replace_if_changed(&mut meta.closed, &self.closed);
        updated |= replace_if_changed(&mut meta.last_error, &self.last_error);
        let mut clipboard_pushed = false;
        while let Some(write) = self.pending_clipboard_writes.pop_front() {
            if push_clipboard_write(
                &mut slot.pending_clipboard_writes,
                write.selection,
                write.text,
            ) {
                clipboard_pushed = true;
            }
        }
        if updated {
            meta.meta_gen += 1;
        }
        copied || updated || clipboard_pushed
    }

    fn published_modes(&self, base: Modes, sync_active: bool, daemon_proto_1_11: bool) -> Modes {
        match (self.cells_active, self.state_modes) {
            (true, Some(wire)) => cells_screen_modes(Some(wire), sync_active),
            (true, None) => Modes {
                synchronized_output: sync_active,
                ..base
            },
            (false, Some(wire)) => merge_wire_modes_for_proto(base, wire, daemon_proto_1_11),
            (false, None) => base,
        }
    }
}

/// Copies `next` over `current` if they differ, and says whether they did.
fn replace_if_changed<T: Clone + PartialEq>(current: &mut T, next: &T) -> bool {
    let changed = *current != *next;
    if changed {
        current.clone_from(next);
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::dummy_shared;
    use std::sync::atomic::AtomicBool;

    /// A live 80x24 worker that nothing feeds: no hub, and an inbox of its own.
    fn live_worker(shared: &Arc<SessionShared>, role: Role) -> SessionWorker {
        let theme = Theme::default();
        SessionWorker::new(WorkerStart {
            handle: 1,
            session_id: "t".to_owned(),
            cols: 80,
            rows: 24,
            role,
            transient_own: false,
            lease: None,
            was_durable_owner: false,
            created_at: None,
            conn_state: PanelConnState::Live {
                instance: "inst".into(),
                generation: 1,
            },
            panel_visible: true,
            state_events_active: true,
            cells_mode: false,
            vt: Vt::new(80, 24, &theme),
            theme,
            policy: CoalescePolicy::default(),
            inbox: Arc::new(SessionInbox::new(4096)),
            shared: Arc::clone(shared),
            hub_weak: Weak::new(),
            wake: Arc::new(|| {}),
        })
    }

    fn row0(worker: &mut SessionWorker) -> String {
        worker.publish(false, false, true);
        screen_text::row_text(&worker.working_screen, 0)
    }

    fn raw_output(text: &str) -> Event {
        Event::Output {
            handle: 1,
            seq: 0,
            bytes: text.as_bytes().to_vec(),
        }
    }

    fn raw_repaint(text: &str) -> Event {
        Event::Repaint {
            handle: 1,
            seq: 0,
            cols: 80,
            rows: 24,
            view: false,
            bytes: text.as_bytes().to_vec(),
        }
    }

    #[test]
    fn a_raw_session_with_a_gap_feeds_nothing_until_a_whole_screen() {
        let shared = dummy_shared();
        let mut worker = live_worker(&shared, Role::Attach);
        worker.on_event(raw_output("before"));
        assert_eq!(row0(&mut worker), "before");

        // The hub dropped part of the stream: what still arrives of it follows a gap.
        worker.on_gap();
        assert_eq!(shared.inbox_overflows.load(Ordering::Relaxed), 1);
        worker.on_event(raw_output(" after-the-gap"));
        assert_eq!(row0(&mut worker), "before", "bytes after a gap were fed");

        worker.on_event(raw_repaint("whole"));
        assert!(!worker.gap.wanted);
        worker.on_event(raw_output(" and-on"));
        assert_eq!(row0(&mut worker), "whole and-on");
    }

    #[test]
    fn every_gap_asks_for_the_screen_again_until_one_arrives() {
        let shared = dummy_shared();
        let mut worker = live_worker(&shared, Role::Attach);
        worker.on_gap();
        worker.ask_for_owed_screen();
        assert!(worker.gap.wanted && worker.gap.asked);
        // Asked once per gap: a second look with the request out asks nothing.
        worker.ask_for_owed_screen();
        assert!(worker.gap.asked);

        // A second overflow may have dropped the repaint that was on its way: asked again.
        worker.on_gap();
        assert!(
            worker.gap.wanted && !worker.gap.asked,
            "the first request is taken as enough"
        );
        worker.ask_for_owed_screen();
        assert!(worker.gap.asked);

        // A refusal is asked again, a few times; then the stream is shown as it comes.
        let mut controls = Vec::new();
        for attempt in 1..GAP_REPAINT_TRIES {
            worker.inbox.push_control(WorkerControl::RepaintFailed);
            worker.drain_controls(&mut controls);
            assert!(
                worker.gap.wanted && !worker.gap.asked,
                "after refusal {attempt}"
            );
            worker.ask_for_owed_screen();
            assert!(worker.gap.asked);
        }
        worker.inbox.push_control(WorkerControl::RepaintFailed);
        worker.drain_controls(&mut controls);
        assert!(
            !worker.gap.wanted,
            "a screen the daemon will not send is waited for forever"
        );
        worker.on_event(raw_output("live again"));
        assert_eq!(row0(&mut worker), "live again");
    }

    #[test]
    fn a_cells_session_with_a_gap_drops_deltas_until_a_full() {
        let shared = dummy_shared();
        let mut worker = live_worker(&shared, Role::Attach);
        worker.cells_active = true;
        worker.on_gap();
        assert!(worker.cells_state.awaiting_resync);
        assert_eq!(worker.cells_state.last_frame_id, None);
        assert!(worker.gap.wanted);

        // A refused request is the gap's to ask again: the mirror stays latched, so the next
        // delta is dropped quietly instead of asking a second time.
        let mut controls = Vec::new();
        worker.ask_for_owed_screen();
        worker.inbox.push_control(WorkerControl::RepaintFailed);
        worker.drain_controls(&mut controls);
        assert!(worker.gap.wanted && !worker.gap.asked);
        assert!(
            worker.cells_state.awaiting_resync,
            "the mirror and the gap would both ask for the screen"
        );

        // Once the gap stops asking, the mirror is free to ask at its next delta: a cells
        // session cannot show a stream without its base.
        for _ in 1..GAP_REPAINT_TRIES {
            worker.ask_for_owed_screen();
            worker.inbox.push_control(WorkerControl::RepaintFailed);
            worker.drain_controls(&mut controls);
        }
        assert!(!worker.gap.wanted);
        assert!(
            !worker.cells_state.awaiting_resync,
            "nobody is left to ask for the screen the mirror waits for"
        );
    }

    /// The restore screen of a reconnect can be among the frames an overflow drops. The gap is
    /// seen while the session is still `Reconnecting`, when nothing can be asked; the screen is
    /// asked for once `Reconnected` has been applied, and its arrival makes the session live.
    #[test]
    fn a_gap_seen_while_reconnecting_asks_once_the_daemon_is_back() {
        let shared = dummy_shared();
        let mut worker = live_worker(&shared, Role::Attach);
        let mut batch = Vec::new();
        worker.on_event(Event::Reconnecting {
            planned: false,
            code: None,
            reason: "dropped".into(),
        });
        assert!(!worker.may_paint());

        // The hub queues the reconnect, the restore screen, and then more than the inbox holds.
        let inbox = Arc::clone(&worker.inbox);
        assert!(inbox.push_unbounded(Event::Reconnected {
            restart: false,
            instance: Some("inst".into()),
            generation: Some(1),
        }));
        assert!(inbox.push(raw_repaint("restore")));
        for _ in 0..8 {
            assert!(inbox.push(Event::Output {
                handle: 1,
                seq: 0,
                bytes: vec![b'y'; 1024],
            }));
        }
        while inbox.has_queued_items() {
            worker.drain_events(&mut batch);
        }
        assert!(worker.pending_live.is_some() && !worker.conn_state.is_live());
        assert!(
            worker.gap.wanted && worker.gap.asked,
            "the session waits for a whole screen nobody was asked for"
        );

        worker.on_event(raw_repaint("whole"));
        assert!(worker.conn_state.is_live() && !worker.gap.wanted);
        assert_eq!(row0(&mut worker), "whole");
    }

    /// A gap seen when there is nobody to ask (mid-reconnect) is asked about by a later drain,
    /// the one that brings the daemon back, not only by the drain that reported it.
    #[test]
    fn a_gap_nobody_could_be_asked_about_is_asked_about_when_someone_can() {
        let shared = dummy_shared();
        let mut worker = live_worker(&shared, Role::Attach);
        let mut batch = Vec::new();
        worker.on_event(Event::Reconnecting {
            planned: false,
            code: None,
            reason: "dropped".into(),
        });
        worker.inbox.mark_gap();
        worker.drain_events(&mut batch);
        assert!(worker.gap.wanted && !worker.gap.asked);

        assert!(worker.inbox.push_unbounded(Event::Reconnected {
            restart: false,
            instance: Some("inst".into()),
            generation: Some(1),
        }));
        worker.drain_events(&mut batch);
        assert!(
            worker.gap.asked,
            "the screen owed since the gap was never asked for"
        );
    }

    /// The screen a gap asks for arrives behind unread output and is as heavy as the inbox's
    /// whole bound. It is applied: an inbox that dropped it for its size would have the session
    /// ask again at every answer, for as long as its program kept writing.
    #[test]
    fn the_screen_a_gap_asked_for_is_applied_however_heavy_and_whatever_is_unread() {
        let shared = dummy_shared();
        let mut worker = live_worker(&shared, Role::Attach);
        let inbox = Arc::clone(&worker.inbox);
        let mut batch = Vec::new();
        inbox.mark_gap();
        worker.drain_events(&mut batch);
        assert!(worker.gap.wanted && worker.gap.asked);

        // 4 KiB of repaint (most of it SGR resets, which draw nothing) against a 4 KiB bound.
        assert!(inbox.push(raw_output("more")));
        assert!(inbox.push(raw_repaint(&format!("{}whole", "\x1b[0m".repeat(1024)))));
        assert!(inbox.push(raw_output(" and-on")));
        while inbox.has_queued_items() {
            worker.drain_events(&mut batch);
        }
        assert!(
            !worker.gap.wanted,
            "the answer was dropped and asked for again"
        );
        assert_eq!(shared.inbox_overflows.load(Ordering::Relaxed), 1);
        assert_eq!(row0(&mut worker), "whole and-on");
    }

    /// What a hub kept for the terminal before its session existed was cut at the bound: the
    /// session's first drain asks for the screen and feeds nothing of what followed the cut.
    #[test]
    fn a_stash_cut_before_the_session_existed_is_asked_about_at_the_first_drain() {
        let shared = dummy_shared();
        let mut worker = live_worker(&shared, Role::Attach);
        let mut early = crate::inbox::Backlog::default();
        for seq in 0..16 {
            early.push(
                Event::Output {
                    handle: 1,
                    seq,
                    bytes: vec![b'y'; 1024],
                },
                4096,
            );
        }
        worker.inbox.adopt(early);
        let mut batch = Vec::new();
        assert!(worker.inbox.has_queued_items());
        while worker.inbox.has_queued_items() {
            worker.drain_events(&mut batch);
        }
        assert!(worker.gap.wanted && worker.gap.asked);
        assert_eq!(
            row0(&mut worker),
            "",
            "bytes that followed the cut were fed"
        );
    }

    /// A terminal shrinks, its program draws for the new width, and a run of further state
    /// changes (a title spinner, say) takes the unread states past the inbox's bound. The
    /// states are thinned, and the screen is what it would be had they not been: the resize is
    /// still applied ahead of the output drawn for it. (From the second review, 2026-12-20.)
    #[test]
    fn thinned_states_leave_a_resize_ahead_of_the_output_drawn_for_it() {
        let state = |ver: u64, cols: u16, rows: u16| Event::State {
            handle: 1,
            state: Box::new(StateEvent {
                ver,
                generation: 1,
                created_at: 0,
                cols,
                rows,
                modes: termd_client::Modes::default(),
                title: String::new(),
                pwd: String::new(),
                owner: None,
                last_writer: None,
                you: termd_client::StateYou {
                    conn: 0,
                    role: Role::Attach,
                    transient: false,
                    lease: None,
                    viewport: None,
                    suspended: false,
                },
                reason: None,
            }),
        };
        let run = |more_states: u64| {
            let shared = dummy_shared();
            let mut worker = live_worker(&shared, Role::Attach);
            let inbox = Arc::clone(&worker.inbox);
            let mut batch = Vec::new();
            assert!(inbox.push(state(1, 10, 24)));
            // To the right margin, then a mark: the margin it was drawn for.
            assert!(inbox.push(raw_output("abc\x1b[999CZ")));
            for ver in 2..2 + more_states {
                assert!(inbox.push(state(ver, 10, 24)));
            }
            while inbox.has_queued_items() {
                worker.drain_events(&mut batch);
            }
            row0(&mut worker)
        };
        // Two more states fit in the worker's 4 KiB inbox; twenty are thinned.
        assert_eq!(run(2), "abc      Z");
        assert_eq!(
            run(20),
            "abc      Z",
            "the same stream shows differently once its states are thinned"
        );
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
        // A scrollback reply published by the worker advances `max` without clobbering unread
        // worker `meta_gen` changes.
        let mut worker = live_worker(&shared, Role::Attach);
        worker.scrollback_max = 42;
        worker.meta_dirty = true;
        worker.publish(false, false, true);
        let slot = shared.published.lock().unwrap();
        assert_eq!(slot.meta.scrollback.max, 42);
        assert_eq!(slot.meta.role, Role::Attach);
        assert!(slot.meta.meta_gen > seen_meta_gen);
    }

    #[test]
    fn publish_advances_published_bytes_after_screen_publish() {
        let shared = dummy_shared();
        let mut worker = live_worker(&shared, Role::Own);

        // Feeding bytes into `Vt` and advancing `bytes_parsed` must NOT advance `published_bytes`
        // while the coalescer has not published yet (or while the panel is hidden).
        worker.vt.feed(b"hello");
        shared.bytes_parsed.fetch_add(5, Ordering::Relaxed);
        assert_eq!(shared.published_bytes.load(Ordering::Acquire), 0);
        worker.panel_visible = false;
        worker.publish(false, false, true);
        assert_eq!(
            shared.published_bytes.load(Ordering::Acquire),
            0,
            "hidden publish must not advance published_bytes before the screen is published"
        );

        // Once published visibly, `published_bytes` catches up with `has_news` and the updated
        // screen already visible in the published slot.
        let woke = Arc::new(AtomicBool::new(false));
        let woke_cb = Arc::clone(&woke);
        worker.wake = Arc::new(move || woke_cb.store(true, Ordering::Release));
        worker.panel_visible = true;
        // The consumer took what the hidden publish left (its state), as `pump` does.
        shared.has_news.store(false, Ordering::Release);
        worker.publish(false, false, true);
        assert_eq!(shared.published_bytes.load(Ordering::Acquire), 5);
        assert!(shared.has_news.load(Ordering::Acquire));
        assert!(woke.load(Ordering::Acquire));
        let slot = shared.published.lock().unwrap();
        assert_eq!(slot.screen.row(0)[0].content, u32::from('h'));
    }

    /// The consumer is woken for the first news it has not taken, and not again until it has
    /// taken it: what is published meanwhile is in the slot when it looks.
    #[test]
    fn the_consumer_is_woken_for_the_first_news_it_has_not_taken() {
        let shared = dummy_shared();
        let mut worker = live_worker(&shared, Role::Own);
        let woken = Arc::new(std::sync::atomic::AtomicU64::new(0));
        worker.wake = {
            let woken = Arc::clone(&woken);
            Arc::new(move || {
                woken.fetch_add(1, Ordering::SeqCst);
            })
        };
        let ring = |worker: &mut SessionWorker| {
            worker.bell_delta += 1;
            worker.publish(false, false, false);
            woken.load(Ordering::SeqCst)
        };

        assert_eq!(ring(&mut worker), 1);
        assert_eq!(ring(&mut worker), 1, "the first has not been taken");
        assert_eq!(ring(&mut worker), 1);
        assert_eq!(shared.publishes.load(Ordering::Relaxed), 3);
        assert_eq!(shared.published.lock().unwrap().meta.bell_total, 3);

        // The consumer takes the news, as `TerminalSession::pump` does.
        assert!(shared.has_news.swap(false, Ordering::AcqRel));
        assert_eq!(ring(&mut worker), 2, "taken: the next is news again");
        assert_eq!(ring(&mut worker), 2);

        // A publication that changes nothing is not news and wakes nobody.
        assert!(shared.has_news.swap(false, Ordering::AcqRel));
        worker.publish(false, false, false);
        assert_eq!(woken.load(Ordering::SeqCst), 2);
        assert!(!shared.has_news.load(Ordering::Acquire));
    }

    /// A publication without a screen (the consumer has no room for one) hands over what is
    /// not screen content and leaves the published screen exactly as it is: its rows, its
    /// generation, and the modes it carries. The modes go in the metadata, where the reader
    /// takes them from.
    #[test]
    fn a_publication_without_a_screen_leaves_the_published_screen_as_it_is() {
        let shared = dummy_shared();
        let mut worker = live_worker(&shared, Role::Own);
        worker.vt.feed(b"first");
        worker.publish(false, true, true);
        let before = shared.published.lock().unwrap().screen.clone();
        assert_eq!(before.row(0)[0].content, u32::from('f'));
        assert!(!before.modes.bracketed_paste);
        assert_eq!(shared.room.state(), room::SPENT);

        // More output, a bell, and the terminal's state says bracketed paste is on.
        worker.vt.feed(b"\r\nsecond");
        worker.bell_delta += 1;
        worker.state_modes = Some(WireModes {
            bracketed_paste: true,
            ..cell_modes_to_wire_modes(before.modes, false)
        });
        worker.publish(false, true, false);

        let slot = shared.published.lock().unwrap();
        assert_eq!(slot.meta.bell_total, 1, "the bell is handed over");
        assert!(slot.meta.modes.bracketed_paste, "and the mode, as metadata");
        assert_eq!(slot.screen.generation, before.generation);
        assert_eq!(slot.screen.row_gen, before.row_gen);
        assert_eq!(slot.screen.modes, before.modes);
        assert_eq!(slot.screen.row(1)[0].content, before.row(1)[0].content);
        drop(slot);
        assert_eq!(
            shared.room.state(),
            room::SPENT,
            "it took no room and gave none back"
        );

        // With room again, the screen follows, the mode with it.
        worker.publish(false, true, true);
        let slot = shared.published.lock().unwrap();
        assert_eq!(slot.screen.row(1)[0].content, u32::from('s'));
        assert!(slot.screen.modes.bracketed_paste);
        assert!(slot.screen.generation > before.generation);
    }

    /// The payload of a screen frame whose first row starts with `ch`.
    fn cells_payload(frame_id: u64, flags: u32, ch: char) -> Vec<u8> {
        use termd_client::cells::{
            cells_flags, encode_cells_payload, CellsFrame, CellsHeader, WireCell, WireCursorShape,
            WireRow, WireStyle, CELLS_FORMAT_VER,
        };
        let view = flags & cells_flags::VIEW != 0;
        encode_cells_payload(&CellsFrame {
            header: CellsHeader {
                seq: frame_id,
                frame_id,
                cols: 80,
                rows: 24,
                flags,
                cursor_col: 0,
                cursor_row: 0,
                cursor_flags: CellsHeader::pack_cursor_flags(
                    !view,
                    false,
                    false,
                    WireCursorShape::Block,
                    false,
                ),
                format_ver: CELLS_FORMAT_VER,
                dirty_row_count: 1,
            },
            scroll: None,
            colors: None,
            styles: vec![WireStyle::DEFAULT],
            rows: vec![WireRow {
                row_y: 0,
                flags: 0,
                cells: vec![WireCell {
                    content: u32::from(ch),
                    style_idx: 0,
                    width: 1,
                }],
            }],
            clusters: Vec::new(),
            hyperlinks: None,
        })
        .expect("a valid frame")
    }

    /// Every screen frame the daemon sends uses up the subscription's credit, so the worker
    /// owes a grant for each, whatever it makes of the frame: except the answer to a request
    /// for scrollback, which the daemon does not count. Nothing stays owed once the connection
    /// drops (on reconnect it is put back with a grant of the daemon's own; on disconnect it is
    /// over).
    #[test]
    fn a_grant_is_owed_for_a_screen_frame_and_not_for_a_view_reply() {
        use termd_client::cells::cells_flags;
        let shared = dummy_shared();
        let mut worker = live_worker(&shared, Role::Own);
        assert!(!worker.credit_owed);

        // The answer to a scrollback request, with nothing owed before it.
        worker.on_cells(&cells_payload(
            1,
            cells_flags::FULL | cells_flags::VIEW,
            'v',
        ));
        assert!(worker.cells_active);
        assert!(!worker.credit_owed, "a view reply left the credit alone");

        worker.on_cells(&cells_payload(1, cells_flags::FULL, 'a'));
        assert!(worker.credit_owed);
        // A view reply does not settle what a frame before it owes.
        worker.on_cells(&cells_payload(
            1,
            cells_flags::FULL | cells_flags::VIEW,
            'v',
        ));
        assert!(worker.credit_owed);

        // A frame nothing can be made of was still sent.
        worker.credit_owed = false;
        worker.on_cells(b"not a frame");
        assert!(worker.credit_owed);

        // The connection dropped recoverably.
        worker.on_reconnecting();
        assert!(!worker.credit_owed);

        // The connection ended permanently.
        worker.on_reconnected(Some("inst".to_owned()), Some(2));
        worker.on_cells(&cells_payload(1, cells_flags::FULL, 'b'));
        assert!(worker.credit_owed);
        worker.on_disconnected(None, "older daemon".to_owned());
        assert!(!worker.credit_owed);
    }

    /// A terminal that is not shown grants nothing and waits for no room; shown, it grants
    /// when the room is back.
    #[test]
    fn a_hidden_terminal_keeps_its_grant_owed() {
        let shared = dummy_shared();
        let mut worker = live_worker(&shared, Role::Own);
        worker.cells_active = true;
        worker.credit_owed = true;

        worker.panel_visible = false;
        shared.room.set_state(room::SPENT);
        assert!(!worker.settle_credit(), "hidden: nothing to wait for");
        worker.grant_credit();
        assert!(worker.credit_owed, "hidden: and nothing granted");
        shared.room.set_state(room::FREE);
        assert!(!worker.settle_credit());
        assert!(worker.credit_owed, "not with room either");

        // A screen that was waiting for room when it was hidden waits for no room now (none
        // is handed over for a hidden terminal).
        worker.coalescer.note_output(Instant::now());
        shared.room.set_state(room::SPENT);
        assert_eq!(
            worker.decide(Instant::now(), false),
            PublishDecision::PublishNow
        );
        worker.panel_visible = true;
        assert_eq!(
            worker.decide(Instant::now(), false),
            PublishDecision::WaitRoom
        );
        worker.coalescer.record_published();

        shared.room.set_state(room::SPENT);
        assert!(
            worker.settle_credit(),
            "shown: owed until the screen is used"
        );
        assert!(worker.credit_owed);
        shared.room.set_state(room::FREE);
        assert!(!worker.settle_credit());
        assert!(!worker.credit_owed, "shown, with room: granted");
    }

    /// A hold is for a screen that is shown. Hidden while one is open, a terminal publishes
    /// what it has (to nobody: no screen is handed over for it) and starts no bound: waiting
    /// one out would end in "this program's update never closed", which is not what happened.
    #[test]
    fn a_hidden_terminal_applies_no_hold() {
        let shared = dummy_shared();
        let mut worker = live_worker(&shared, Role::Own);
        let t0 = Instant::now();
        worker.uses_sync_frames = true;
        worker.clear_awaits_frame = true;
        worker.coalescer.note_output(t0);
        assert!(
            matches!(worker.decide(t0, false), PublishDecision::WaitUntil(_)),
            "shown: the emptied screen is held for its redraw"
        );

        worker.panel_visible = false;
        assert_eq!(worker.decide(t0, false), PublishDecision::PublishNow);
        assert!(!worker
            .coalescer
            .sync_timed_out(t0 + std::time::Duration::from_secs(5)));
        worker.coalescer.record_published();
        assert_eq!(worker.decide(t0, false), PublishDecision::Idle);
        assert!(
            worker.uses_sync_frames,
            "and what is known of the program stays"
        );

        // Shown again, the daemon asked to unsuspend it: the whole screen that follows is a
        // boundary whether or not a state event got here while it was hidden, and the hold
        // that was waiting for a redraw is over.
        for state_seen_while_hidden in [false, true] {
            worker.panel_visible = false;
            worker.unsuspend_screen_due = false;
            worker.clear_awaits_frame = true;
            worker.saw_unsuspended_state_while_hidden = state_seen_while_hidden;
            worker.on_visibility(true, true);
            assert!(worker.unsuspend_screen_due, "{state_seen_while_hidden}");
            assert!(!worker.clear_awaits_frame, "{state_seen_while_hidden}");
            worker.coalescer.record_published();
        }
        // Hidden again: nothing is due.
        worker.on_visibility(false, false);
        assert!(!worker.unsuspend_screen_due);
    }

    /// A daemon that holds an open synchronized update itself never shows the session one, so
    /// it says so on the first frame after each update a program opens (`USES_SYNC`). The
    /// session remembers it across the frames that follow without the flag, and keeps back a
    /// screen such a program has just emptied, as it did when it saw the updates open itself.
    /// When a kept-back screen times out the program is taken not to work that way any more,
    /// and only another flagged frame says otherwise: the daemon sets the flag per update and
    /// not for the terminal's life, or a shell's `clear` after such a program would lag for
    /// good.
    #[test]
    fn a_program_the_daemon_says_uses_synchronized_updates_gets_the_clear_hold() {
        use termd_client::cells::cells_flags;
        let shared = dummy_shared();
        let mut worker = live_worker(&shared, Role::Own);
        let now = Instant::now();

        // Text, then an emptied screen, from a program nothing is known of: shown as it comes.
        worker.on_cells(&cells_payload(1, cells_flags::FULL, 'a'));
        worker.coalescer.record_published();
        worker.on_cells(&cells_payload(2, 0, ' '));
        assert!(!worker.uses_sync_frames && !worker.clear_awaits_frame);
        assert_eq!(worker.decide(now, false), PublishDecision::PublishNow);
        worker.coalescer.record_published();

        // A program opens an update: the frame after it says so. Its next write empties the
        // screen outside any update (a frame without the flag), and the redraw comes in an
        // update of its own.
        worker.on_cells(&cells_payload(3, cells_flags::USES_SYNC, 'b'));
        assert!(worker.uses_sync_frames);
        worker.coalescer.record_published();
        worker.on_cells(&cells_payload(4, 0, ' '));
        assert!(
            worker.uses_sync_frames && worker.clear_awaits_frame,
            "the emptied screen waits for the redraw"
        );
        assert!(matches!(
            worker.decide(now, false),
            PublishDecision::WaitUntil(_)
        ));
        worker.on_cells(&cells_payload(5, cells_flags::USES_SYNC, 'c'));
        assert!(!worker.clear_awaits_frame);
        assert_eq!(worker.decide(now, false), PublishDecision::PublishNow);
        worker.coalescer.record_published();

        // The program is gone and a shell empties the screen: kept back once, until the bound,
        // which also ends the belief that updates are in use here.
        worker.on_cells(&cells_payload(6, 0, ' '));
        assert!(worker.clear_awaits_frame);
        release_clear_hold_on_safety_timeout(
            false,
            &mut worker.uses_sync_frames,
            &mut worker.clear_awaits_frame,
        );
        worker.coalescer.record_published();
        // Plain frames leave it ended: the next emptied screen is shown as it comes.
        worker.on_cells(&cells_payload(7, 0, 'd'));
        worker.coalescer.record_published();
        worker.on_cells(&cells_payload(8, 0, ' '));
        assert!(
            !worker.uses_sync_frames && !worker.clear_awaits_frame,
            "a frame without the flag brought the hold back"
        );
        assert_eq!(worker.decide(now, false), PublishDecision::PublishNow);
        worker.coalescer.record_published();
        // Until a program opens an update again.
        worker.on_cells(&cells_payload(9, cells_flags::USES_SYNC, 'e'));
        assert!(worker.uses_sync_frames);
    }

    /// A changed screen takes the consumer's room; a publication that leaves the screen as it
    /// was takes none, so nothing has to give it back.
    #[test]
    fn only_a_changed_screen_takes_the_consumers_room() {
        let shared = dummy_shared();
        let mut worker = live_worker(&shared, Role::Own);
        assert_eq!(shared.room.state(), room::FREE);
        let used = || shared.room.set_state(room::FREE);

        // The first screen of a terminal is a change from the empty one it replaces (its
        // colours and its cursor, with not a byte of output yet).
        worker.publish(false, false, true);
        assert_eq!(shared.room.state(), room::SPENT);
        used();

        worker.bell_delta += 1;
        worker.publish(false, false, true);
        assert_eq!(
            shared.room.state(),
            room::FREE,
            "a bell with the screen unchanged"
        );

        // The terminal's state says a mode changed, and nothing else did: the published
        // screen carries the mode, and no frame draws a mode.
        let modes = shared.published.lock().unwrap().screen.modes;
        worker.state_modes = Some(WireModes {
            bracketed_paste: !modes.bracketed_paste,
            ..cell_modes_to_wire_modes(modes, false)
        });
        worker.publish(false, true, true);
        assert_ne!(shared.published.lock().unwrap().screen.modes, modes);
        assert_eq!(shared.room.state(), room::FREE, "a mode alone");

        // A new title, and nothing else.
        worker.osc_title = "a new title".into();
        worker.meta_dirty = true;
        worker.publish(false, true, true);
        assert_eq!(
            shared.published.lock().unwrap().meta.osc_title,
            "a new title"
        );
        assert_eq!(shared.room.state(), room::FREE, "a title alone");
        assert_eq!(shared.room.seq(), 1);

        worker.panel_visible = false;
        worker.vt.feed(b"unseen");
        worker.publish(false, false, true);
        assert_eq!(
            shared.room.state(),
            room::FREE,
            "a terminal that is not shown hands over no screen"
        );

        worker.panel_visible = true;
        worker.publish(false, false, true);
        assert_eq!(shared.room.state(), room::SPENT);
        assert_eq!(
            shared.published.lock().unwrap().screen.row(0)[0].content,
            u32::from('u')
        );
    }

    #[test]
    fn osc52_clipboard_writes_queue_bounded_and_repaint_does_not_replay_them() {
        let shared = dummy_shared();
        let mut worker = live_worker(&shared, Role::Own);
        worker.conn_state = PanelConnState::Live {
            instance: "inst".to_owned(),
            generation: 1,
        };

        // OSC 52 write ("hello" = aGVsbG8=) on live output queues cleanly and wakes.
        worker.on_output(b"\x1b]52;c;aGVsbG8=\x07");
        worker.publish(false, false, true);
        assert!(shared.has_news.load(Ordering::Acquire));
        assert_eq!(
            shared
                .published
                .lock()
                .unwrap()
                .pending_clipboard_writes
                .pop_front(),
            Some(ClipboardWrite {
                selection: "c".to_owned(),
                text: "hello".to_owned(),
            })
        );

        // Explicit OSC 52 clear (`ESC ] 52 ; p ; BEL`) queues an empty `text` write.
        worker.on_output(b"\x1b]52;p;\x07");
        worker.publish(false, false, true);
        assert_eq!(
            shared
                .published
                .lock()
                .unwrap()
                .pending_clipboard_writes
                .pop_front(),
            Some(ClipboardWrite {
                selection: "p".to_owned(),
                text: String::new(),
            })
        );

        // OSC 52 query (`?`) is never queued as a clipboard write.
        worker.on_output(b"\x1b]52;c;?\x07");
        worker.publish(false, false, true);
        assert!(shared
            .published
            .lock()
            .unwrap()
            .pending_clipboard_writes
            .is_empty());

        // Repaint preamble containing OSC 52 must NOT re-emit stale clipboard writes.
        worker.on_repaint(80, 24, false, b"\x1b]52;c;aGVsbG8=\x07");
        worker.publish(false, false, true);
        assert!(shared
            .published
            .lock()
            .unwrap()
            .pending_clipboard_writes
            .is_empty());
    }

    #[test]
    fn cells_mode_event_clipboard_surfaces_through_session_queue_and_filters_bad_writes() {
        let shared = dummy_shared();
        let mut worker = live_worker(&shared, Role::Own);
        worker.cells_active = true;
        worker.state_events_active = true;
        worker.conn_state = PanelConnState::Live {
            instance: "inst".to_owned(),
            generation: 1,
        };

        // Standard clipboard write ("c"), primary clear ("p", ""), default selection ("" -> "c").
        worker.on_event(Event::Clipboard {
            handle: 1,
            selection: "c".to_owned(),
            text: "from-cells".to_owned(),
        });
        worker.on_event(Event::Clipboard {
            handle: 1,
            selection: "p".to_owned(),
            text: String::new(),
        });
        worker.on_event(Event::Clipboard {
            handle: 1,
            selection: String::new(),
            text: "default-sel".to_owned(),
        });
        // Oversized (> 1 MiB) and invalid selection ("?" / control) are dropped safely.
        worker.on_event(Event::Clipboard {
            handle: 1,
            selection: "c".to_owned(),
            text: "x".repeat(crate::MAX_CLIPBOARD_WRITE_BYTES + 1),
        });
        worker.on_event(Event::Clipboard {
            handle: 1,
            selection: "?".to_owned(),
            text: "nope".to_owned(),
        });
        worker.publish(false, false, true);
        assert!(shared.has_news.load(Ordering::Acquire));

        let mut drained = Vec::new();
        while let Some(w) = shared
            .published
            .lock()
            .unwrap()
            .pending_clipboard_writes
            .pop_front()
        {
            drained.push(w);
        }
        assert_eq!(
            drained,
            vec![
                ClipboardWrite {
                    selection: "c".to_owned(),
                    text: "from-cells".to_owned(),
                },
                ClipboardWrite {
                    selection: "p".to_owned(),
                    text: String::new(),
                },
                ClipboardWrite {
                    selection: "c".to_owned(),
                    text: "default-sel".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn store_published_keeps_working_and_published_generation_aligned_across_title_and_modes() {
        let shared = dummy_shared();
        let mut worker = live_worker(&shared, Role::Own);
        worker.cells_active = true;
        let mut front = Screen::new(80, 24);
        let front_id = front.screen_id;
        let slot_id = shared.published.lock().unwrap().screen.screen_id;

        // Initial row write + publish.
        worker.working_screen.row_mut(0)[0].content = 'A' as u32;
        worker.working_screen.touch_row(0);
        assert!(worker.store_published(true, None, false, true));
        {
            let slot = shared.published.lock().unwrap();
            assert_eq!(slot.screen.screen_id, slot_id);
            assert_eq!(slot.screen.generation, worker.working_screen.generation);
            assert!(sync_screen_into(
                &slot.screen,
                &slot.screen.title,
                &mut front
            ));
            assert_eq!(front.screen_id, front_id);
            assert_eq!(front.generation, worker.working_screen.generation);
        }

        // Repeated OSC title spinner + sync-output mode toggles must keep all three generations
        // strictly equal and preserve row_gen on untouched rows.
        let prev_row0_gen = front.row_gen[0];
        for i in 0..5u32 {
            worker.osc_title = format!("spin-{i}");
            assert!(worker.store_published(true, None, i % 2 == 1, true));
            let slot = shared.published.lock().unwrap();
            assert_eq!(slot.screen.generation, worker.working_screen.generation);
            assert!(sync_screen_into(
                &slot.screen,
                &slot.screen.title,
                &mut front
            ));
            assert_eq!(front.generation, worker.working_screen.generation);
            assert_eq!(front.title, worker.osc_title);
            assert_eq!(front.modes.synchronized_output, i % 2 == 1);
            assert_eq!(front.row_gen[0], prev_row0_gen);
        }

        // Now touch row 3: row_gen[3] == generation > prev_gen across published + front screens.
        let prev_front_gen = front.generation;
        worker.working_screen.row_mut(3)[0].content = 'Q' as u32;
        worker.working_screen.touch_row(3);
        assert!(worker.store_published(true, None, false, true));
        let slot = shared.published.lock().unwrap();
        assert!(sync_screen_into(
            &slot.screen,
            &slot.screen.title,
            &mut front
        ));
        assert!(front.generation > prev_front_gen);
        assert_eq!(front.generation, worker.working_screen.generation);
        assert_eq!(front.row_gen[3], front.generation);
        assert_eq!(front.row_gen[0], prev_row0_gen);
        assert_eq!(front.row(3)[0].content, 'Q' as u32);
    }

    /// Encodes a `CELLS` frame at `(cols, rows)` whose first row contains `text`.
    fn cells_payload_sized(frame_id: u64, flags: u32, cols: u16, rows: u16, text: &str) -> Vec<u8> {
        use termd_client::cells::{
            cells_flags, encode_cells_payload, CellsFrame, CellsHeader, WireCell, WireCursorShape,
            WireRow, WireStyle, CELLS_FORMAT_VER,
        };
        let view = flags & cells_flags::VIEW != 0;
        let row_cells: Vec<WireCell> = text
            .chars()
            .map(|ch| WireCell {
                content: u32::from(ch),
                style_idx: 0,
                width: 1,
            })
            .collect();
        let rows_vec = if row_cells.is_empty() {
            Vec::new()
        } else {
            vec![WireRow {
                row_y: 0,
                flags: 0,
                cells: row_cells,
            }]
        };
        encode_cells_payload(&CellsFrame {
            header: CellsHeader {
                seq: frame_id * 10,
                frame_id,
                cols,
                rows,
                flags,
                cursor_col: 0,
                cursor_row: 0,
                cursor_flags: CellsHeader::pack_cursor_flags(
                    !view,
                    false,
                    false,
                    WireCursorShape::Block,
                    false,
                ),
                format_ver: CELLS_FORMAT_VER,
                dirty_row_count: rows_vec.len() as u16,
            },
            scroll: None,
            colors: None,
            styles: vec![WireStyle::DEFAULT],
            rows: rows_vec,
            clusters: Vec::new(),
            hyperlinks: None,
        })
        .expect("a valid sized frame")
    }

    fn state_event_sized(ver: u64, cols: u16, rows: u16) -> StateEvent {
        StateEvent {
            ver,
            generation: 1,
            created_at: 0,
            cols,
            rows,
            modes: WireModes::default(),
            title: String::new(),
            pwd: String::new(),
            owner: None,
            last_writer: None,
            you: StateYou {
                conn: 1,
                role: Role::Own,
                transient: false,
                lease: None,
                viewport: None,
                suspended: false,
            },
            reason: None,
        }
    }

    fn live_cells_worker(shared: &Arc<SessionShared>) -> SessionWorker {
        let mut worker = live_worker(shared, Role::Own);
        worker.cells_active = true;
        worker
    }

    /// Requested resize followed by an immediate pre-`SIGWINCH` `CELLS (FULL)` at the new
    /// size + a TUI `SIGWINCH` redraw inside `resize_redraw_quiet` must hold the pre-`SIGWINCH`
    /// grid (while granting wire `CREDIT` because `has_room == true`) and publish **EXACTLY
    /// ONCE** with the finished TUI redraw — never publishing the raw pre-`SIGWINCH` grid.
    #[test]
    fn requested_resize_full_holds_pre_sigwinch_and_publishes_tui_redraw_once() {
        use std::time::Duration;
        use termd_client::cells::cells_flags;

        let shared = dummy_shared();
        let mut worker = live_cells_worker(&shared);
        let policy = worker.policy;
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);

        // 1. Initial subscribe FULL publishes immediately (lifecycle boundary).
        worker.on_state_at(state_event_sized(1, 80, 24), t0);
        worker.on_cells_at(
            &cells_payload_sized(1, cells_flags::FULL, 80, 24, "before-resize"),
            t0,
        );
        assert_eq!(worker.decide(t0, false), PublishDecision::PublishNow);
        worker.publish(false, true, true);
        worker.coalescer.record_published();
        let seq_after_init = shared.room.seq();
        // Consumer presents the initial screen -> room is FREE.
        shared.room.set_state(room::FREE);
        worker.credit_owed = false;

        // 2. Session requests resize 80x24 -> 100x30.
        shared.note_resize_request(100, 30);
        assert!(shared.resize_asked.swap(false, Ordering::AcqRel));
        let target = unpack_size(shared.requested_size.swap(0, Ordering::AcqRel));
        assert_eq!(target, Some((100, 30)));
        worker.note_resize_asked(ms(1), target);

        // 3. Daemon sends EVENT state(100, 30) + raw pre-SIGWINCH CELLS(FULL, 100, 30).
        worker.on_state_at(state_event_sized(2, 100, 30), ms(2));
        worker.on_cells_at(
            &cells_payload_sized(1, cells_flags::FULL, 100, 30, "raw-pre-sigwinch"),
            ms(2),
        );
        // Metadata goes out alone first (without touching the published screen or room).
        assert_eq!(worker.decide(ms(2), false), PublishDecision::PublishMeta);
        worker.publish(false, true, false);
        worker.coalescer.record_meta_published();
        assert_eq!(shared.room.seq(), seq_after_init);
        assert_eq!(shared.room.state(), room::FREE);
        assert_eq!(
            screen_text::row_text(&shared.published.lock().unwrap().screen, 0),
            "before-resize",
            "raw pre-SIGWINCH grid must NOT publish immediately"
        );

        // Next decision enters WaitUntil(quiet_at) — never PublishNow!
        // Restoring `applied.fill.resized -> mark_immediate()` breaks this assertion immediately.
        assert_eq!(
            worker.decide(ms(2), false),
            PublishDecision::WaitUntil(ms(2) + policy.resize_redraw_quiet),
            "requested-resize pre-SIGWINCH FULL must enter resize hold instead of mark_immediate"
        );
        // Worker's WaitUntil arm grants wire CREDIT immediately so daemon sends the TUI redraw.
        assert!(worker.credit_owed);
        worker.grant_credit();
        assert!(!worker.credit_owed);

        // 4. TUI handles SIGWINCH and sends its redraw within `resize_redraw_quiet` (at +10 ms).
        worker.on_cells_at(
            &cells_payload_sized(2, 0, 100, 30, "tui-sigwinch-redraw"),
            ms(10),
        );
        assert_eq!(
            worker.decide(ms(10), false),
            PublishDecision::WaitUntil(ms(10) + policy.resize_redraw_quiet)
        );
        assert_eq!(
            worker.decide(ms(29), false),
            PublishDecision::WaitUntil(ms(10) + policy.resize_redraw_quiet)
        );
        assert_eq!(shared.room.seq(), seq_after_init);

        // 5. Quiet elapses -> publishes EXACTLY ONCE with the finished TUI redraw and `resized: true`.
        assert_eq!(
            worker.decide(ms(10) + policy.resize_redraw_quiet, false),
            PublishDecision::PublishNow
        );
        worker.publish(false, true, true);
        worker.coalescer.record_published();

        assert_eq!(
            shared.room.seq(),
            seq_after_init + 1,
            "must publish exactly once across resize + TUI redraw"
        );
        let slot = shared.published.lock().unwrap();
        assert_eq!((slot.screen.cols, slot.screen.rows), (100, 30));
        assert_eq!(
            screen_text::row_text(&slot.screen, 0),
            "tui-sigwinch-redraw"
        );
        assert!(
            slot.pending_delta.delta.resized,
            "merged fill delta must preserve resized = true"
        );
        drop(slot);
        // Requested-resize flag cleared once target published; coalescer hold stays active for
        // any late TUI clear/repaint within `resize_redraw_max`.
        assert!(worker.requested_resize_until.is_none());
        assert!(worker.coalescer.resize_hold_active(ms(30)));
    }

    /// A requested resize on an idle program that ignores `SIGWINCH` still publishes the
    /// resized `FULL` cleanly as soon as `resize_redraw_quiet` elapses (never stalls).
    #[test]
    fn requested_resize_idle_program_publishes_after_quiet_never_stalls() {
        use std::time::Duration;
        use termd_client::cells::cells_flags;

        let shared = dummy_shared();
        let mut worker = live_cells_worker(&shared);
        let quiet = worker.policy.resize_redraw_quiet;
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);

        worker.on_state_at(state_event_sized(1, 80, 24), t0);
        worker.on_cells_at(&cells_payload_sized(1, cells_flags::FULL, 80, 24, "$ "), t0);
        worker.publish(false, true, true);
        worker.coalescer.record_published();
        let seq0 = shared.room.seq();
        shared.room.set_state(room::FREE);

        shared.note_resize_request(100, 30);
        assert!(shared.resize_asked.swap(false, Ordering::AcqRel));
        worker.note_resize_asked(
            ms(1),
            unpack_size(shared.requested_size.swap(0, Ordering::AcqRel)),
        );

        worker.on_state_at(state_event_sized(2, 100, 30), ms(2));
        worker.on_cells_at(
            &cells_payload_sized(1, cells_flags::FULL, 100, 30, "$ "),
            ms(2),
        );
        assert_eq!(worker.decide(ms(2), false), PublishDecision::PublishMeta);
        worker.publish(false, true, false);
        worker.coalescer.record_meta_published();
        assert_eq!(
            worker.decide(ms(2), false),
            PublishDecision::WaitUntil(ms(2) + quiet)
        );
        assert_eq!(
            worker.decide(ms(2) + quiet - Duration::from_millis(1), false),
            PublishDecision::WaitUntil(ms(2) + quiet)
        );

        // No TUI redraw arrives; once `quiet` elapses, the resized screen publishes cleanly.
        assert_eq!(
            worker.decide(ms(2) + quiet, false),
            PublishDecision::PublishNow
        );
        worker.publish(false, true, true);
        worker.coalescer.record_published();
        assert_eq!(shared.room.seq(), seq0 + 1);
        let slot = shared.published.lock().unwrap();
        assert_eq!((slot.screen.cols, slot.screen.rows), (100, 30));
        assert_eq!(screen_text::row_text(&slot.screen, 0), "$");
    }

    /// `blank_since_resize`, `SYNC_ACTIVE`, and `USES_SYNC` clear holds all compose cleanly
    /// with a requested-resize `CELLS (FULL)`: a TUI that clears the screen right after the
    /// resize stays held past `resize_redraw_quiet` until it repaints (or `resize_redraw_max`
    /// expires), and an open `SYNC_ACTIVE` frame stays held past both.
    #[test]
    fn requested_resize_preserves_blank_and_sync_holds() {
        use std::time::Duration;
        use termd_client::cells::cells_flags;

        let shared = dummy_shared();
        let mut worker = live_cells_worker(&shared);
        let policy = worker.policy;
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);

        let full_line = "X".repeat(60);
        worker.on_state_at(state_event_sized(1, 80, 24), t0);
        worker.on_cells_at(
            &cells_payload_sized(1, cells_flags::FULL, 80, 24, &full_line),
            t0,
        );
        worker.publish(false, true, true);
        worker.coalescer.record_published();
        shared.room.set_state(room::FREE);

        // Subcase 1: TUI clears screen right after requested-resize FULL -> stays held past
        // `resize_redraw_quiet` via `blank_since_resize` until TUI paints (or 300 ms cap).
        shared.note_resize_request(100, 30);
        assert!(shared.resize_asked.swap(false, Ordering::AcqRel));
        worker.note_resize_asked(
            ms(1),
            unpack_size(shared.requested_size.swap(0, Ordering::AcqRel)),
        );
        worker.on_state_at(state_event_sized(2, 100, 30), ms(2));
        worker.on_cells_at(
            &cells_payload_sized(1, cells_flags::FULL, 100, 30, &full_line),
            ms(2),
        );
        assert_eq!(worker.decide(ms(2), false), PublishDecision::PublishMeta);
        worker.publish(false, true, false);
        worker.coalescer.record_meta_published();
        assert_eq!(
            worker.decide(ms(2), false),
            PublishDecision::WaitUntil(ms(2) + policy.resize_redraw_quiet)
        );
        // TUI clears screen at +5 ms (a FULL frame always carries frame_id = 1).
        worker.on_cells_at(
            &cells_payload_sized(1, cells_flags::FULL, 100, 30, ""),
            ms(5),
        );
        let cap = ms(2) + policy.resize_redraw_max;
        assert_eq!(
            worker.decide(ms(5) + policy.resize_redraw_quiet, false),
            PublishDecision::WaitUntil(cap),
            "blank screen after requested resize must stay held until repaint or cap"
        );
        // TUI repaints at +60 ms -> publishes once quiet at +80 ms.
        let repainted = "Y".repeat(60);
        worker.on_cells_at(&cells_payload_sized(2, 0, 100, 30, &repainted), ms(60));
        assert_eq!(
            worker.decide(ms(60) + policy.resize_redraw_quiet, false),
            PublishDecision::PublishNow
        );
        worker.publish(false, true, true);
        worker.coalescer.record_published();
        assert_eq!(
            screen_text::row_text(&shared.published.lock().unwrap().screen, 0),
            repainted
        );
        shared.room.set_state(room::FREE);

        // Subcase 2: Requested-resize FULL with `SYNC_ACTIVE` stays held past both `quiet`
        // AND `resize_redraw_max` until the sync frame closes.
        let t1 = ms(400);
        shared.note_resize_request(120, 36);
        assert!(shared.resize_asked.swap(false, Ordering::AcqRel));
        worker.note_resize_asked(
            t1,
            unpack_size(shared.requested_size.swap(0, Ordering::AcqRel)),
        );
        worker.on_cells_at(
            &cells_payload_sized(
                1,
                cells_flags::FULL | cells_flags::SYNC_ACTIVE,
                120,
                36,
                "half-sync-frame",
            ),
            t1 + Duration::from_millis(1),
        );
        let past_max = t1 + policy.resize_redraw_max + Duration::from_millis(50);
        assert!(
            matches!(
                worker.decide(past_max, worker.sync_active()),
                PublishDecision::WaitUntil(_)
            ),
            "SYNC_ACTIVE requested-resize FULL must not tear even past resize_redraw_max"
        );
        worker.on_cells_at(
            &cells_payload_sized(2, cells_flags::USES_SYNC, 120, 36, "complete-sync-frame"),
            past_max,
        );
        assert_eq!(
            worker.decide(past_max, worker.sync_active()),
            PublishDecision::PublishNow
        );
    }

    /// Preserves the `ec807ff6` invariant: while `!has_room`, a requested-resize `CELLS (FULL)`
    /// NEVER publishes and NEVER enters `WaitUntil` (which would grant wire `CREDIT`). Once
    /// room returns inside `resize_redraw_quiet`, the resize hold picks up and grants credit.
    #[test]
    fn requested_resize_without_room_never_publishes_or_grants_credit() {
        use std::time::Duration;
        use termd_client::cells::cells_flags;

        let shared = dummy_shared();
        let mut worker = live_cells_worker(&shared);
        let quiet = worker.policy.resize_redraw_quiet;
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);

        // Initial screen publishes and SPENDS room (`!has_room`).
        worker.on_state_at(state_event_sized(1, 80, 24), t0);
        worker.on_cells_at(&cells_payload_sized(1, cells_flags::FULL, 80, 24, "v1"), t0);
        worker.publish(false, true, true);
        worker.coalescer.record_published();
        assert_eq!(shared.room.state(), room::SPENT);
        let seq0 = shared.room.seq();

        // Request resize while `!has_room`.
        shared.note_resize_request(100, 30);
        assert!(shared.resize_asked.swap(false, Ordering::AcqRel));
        worker.note_resize_asked(
            ms(1),
            unpack_size(shared.requested_size.swap(0, Ordering::AcqRel)),
        );
        worker.on_state_at(state_event_sized(2, 100, 30), ms(2));
        worker.on_cells_at(
            &cells_payload_sized(1, cells_flags::FULL, 100, 30, "raw-pre-sigwinch"),
            ms(2),
        );
        assert!(worker.credit_owed);

        // Metadata goes out alone; screen stays parked in `WaitRoom` (never `WaitUntil`, never
        // `PublishNow`), even past `quiet` and `resize_redraw_max`.
        assert_eq!(worker.decide(ms(2), false), PublishDecision::PublishMeta);
        worker.publish(false, true, false);
        worker.coalescer.record_meta_published();
        assert_eq!(worker.decide(ms(2), false), PublishDecision::WaitRoom);
        assert_eq!(
            worker.decide(ms(2) + quiet, false),
            PublishDecision::WaitRoom
        );
        assert_eq!(
            worker.decide(ms(500), false),
            PublishDecision::WaitRoom,
            "expired resize hold must still wait for room"
        );
        assert!(worker.credit_owed, "no credit granted while !has_room");
        assert_eq!(shared.room.seq(), seq0);
        assert_eq!(
            screen_text::row_text(&shared.published.lock().unwrap().screen, 0),
            "v1"
        );

        // If room returns before `quiet` elapses (on a fresh resize), the hold picks up cleanly
        // and measures the full `quiet` window from when room returns (and credit can be granted).
        let mut worker2 = live_cells_worker(&dummy_shared());
        worker2.on_cells_at(&cells_payload_sized(1, cells_flags::FULL, 80, 24, "v1"), t0);
        worker2.publish(false, true, true);
        worker2.coalescer.record_published();
        worker2.shared.note_resize_request(100, 30);
        assert!(worker2.shared.resize_asked.swap(false, Ordering::AcqRel));
        worker2.note_resize_asked(
            ms(1),
            unpack_size(worker2.shared.requested_size.swap(0, Ordering::AcqRel)),
        );
        worker2.on_cells_at(
            &cells_payload_sized(1, cells_flags::FULL, 100, 30, "raw-pre-sigwinch"),
            ms(2),
        );
        assert_eq!(worker2.decide(ms(2), false), PublishDecision::WaitRoom);
        worker2.shared.room.set_state(room::FREE);
        assert_eq!(
            worker2.decide(ms(5), false),
            PublishDecision::WaitUntil(ms(5) + quiet)
        );
        assert_eq!(
            worker2.decide(ms(8), false),
            PublishDecision::WaitUntil(ms(5) + quiet),
            "subsequent poll while room stays free must keep the same deadline"
        );
    }

    /// Initial subscribe, unrequested external resize (even after a same-size attach take or
    /// after an earlier requested resize finished), unsuspend, and scrollback exit all stay
    /// immediate lifecycle boundaries (`PublishNow` even while `!has_room`).
    #[test]
    fn lifecycle_boundaries_stay_immediate_even_without_room() {
        use std::time::Duration;
        use termd_client::cells::cells_flags;

        let shared = dummy_shared();
        let mut worker = live_cells_worker(&shared);
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);

        // 1. Same-size attach request (`80x24` -> `80x24`) must NOT arm `resize_asked`.
        shared.note_resize_request(80, 24);
        assert!(!shared.resize_asked.load(Ordering::Acquire));

        // 2. Even if a different-size attach resize was queued BEFORE initial subscribe `FULL`
        //    arrived, initial subscribe `FULL` still publishes immediately (`resync_full`).
        shared.note_resize_request(120, 40);
        assert!(shared.resize_asked.swap(false, Ordering::AcqRel));
        worker.note_resize_asked(
            t0,
            unpack_size(shared.requested_size.swap(0, Ordering::AcqRel)),
        );
        shared.room.set_state(room::SPENT);
        worker.on_cells_at(
            &cells_payload_sized(1, cells_flags::FULL, 80, 24, "initial-sub"),
            ms(1),
        );
        assert_eq!(
            worker.decide(ms(1), false),
            PublishDecision::PublishNow,
            "initial subscribe FULL must remain lifecycle = true (zero 20 ms attach delay)"
        );
        worker.publish(false, true, true);
        worker.coalescer.record_published();

        // 3. Unrequested external resize (another client resized; no resize requested by us)
        //    arriving as `EVENT state(new_size)` + `CELLS (FULL, new_size)` publishes
        //    immediately even while `!has_room`.
        let shared2 = dummy_shared();
        let mut worker2 = live_cells_worker(&shared2);
        worker2.on_state_at(state_event_sized(1, 80, 24), t0);
        worker2.on_cells_at(
            &cells_payload_sized(1, cells_flags::FULL, 80, 24, "live"),
            t0,
        );
        worker2.publish(false, true, true);
        worker2.coalescer.record_published();
        assert_eq!(shared2.room.state(), room::SPENT);

        worker2.on_state_at(state_event_sized(2, 110, 32), ms(5));
        worker2.on_cells_at(
            &cells_payload_sized(1, cells_flags::FULL, 110, 32, "external-resize"),
            ms(5),
        );
        assert_eq!(
            worker2.decide(ms(5), false),
            PublishDecision::PublishNow,
            "unrequested external resize must stay lifecycle = true"
        );
        worker2.publish(false, true, true);
        worker2.coalescer.record_published();

        // 4. Unsuspend FULL publishes immediately even while `!has_room`.
        worker2.on_visibility(false, false);
        worker2.on_visibility(true, true);
        worker2.coalescer.record_published(); // simulate any reveal meta flush before FULL
        shared2.room.set_state(room::SPENT);
        worker2.on_cells_at(
            &cells_payload_sized(1, cells_flags::FULL, 120, 34, "unsuspended"),
            ms(10),
        );
        assert_eq!(
            worker2.decide(ms(10), false),
            PublishDecision::PublishNow,
            "unsuspend FULL must stay lifecycle = true"
        );
        worker2.publish(false, true, true);
        worker2.coalescer.record_published();

        // 5. Scrollback exit FULL publishes immediately even if a resize hold is armed and
        //    `!has_room`.
        worker2.on_cells_at(
            &cells_payload_sized(
                1,
                cells_flags::FULL | cells_flags::VIEW,
                120,
                34,
                "scrollback-page",
            ),
            ms(15),
        );
        assert_eq!(worker2.decide(ms(15), false), PublishDecision::PublishNow);
        worker2.publish(false, true, true);
        worker2.coalescer.record_published();
        assert!(worker2.viewing_scrollback);

        worker2.note_resize_asked(ms(16), Some((130, 36)));
        shared2.room.set_state(room::SPENT);
        worker2.on_state_at(state_event_sized(3, 130, 36), ms(17));
        assert!(
            worker2.viewing_scrollback,
            "cells adopt_size keeps viewing_scrollback until live FULL lands"
        );
        worker2.on_cells_at(
            &cells_payload_sized(1, cells_flags::FULL, 130, 36, "back-live"),
            ms(17),
        );
        assert_eq!(
            worker2.decide(ms(17), false),
            PublishDecision::PublishNow,
            "scrollback-exit FULL must stay lifecycle = true"
        );
        assert!(!worker2.viewing_scrollback);
    }

    /// If `EVENT state(new_size)` arrives *after* the requested-resize `CELLS (FULL, new_size)`,
    /// `adopt_size` must extend the hold window without clearing `held_output_at`, so the held
    /// pre-`SIGWINCH` screen never leaks prematurely.
    #[test]
    fn state_arriving_after_requested_resize_full_keeps_hold_intact() {
        use std::time::Duration;
        use termd_client::cells::cells_flags;

        let shared = dummy_shared();
        let mut worker = live_cells_worker(&shared);
        let quiet = worker.policy.resize_redraw_quiet;
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);

        worker.on_state_at(state_event_sized(1, 80, 24), t0);
        worker.on_cells_at(
            &cells_payload_sized(1, cells_flags::FULL, 80, 24, "before"),
            t0,
        );
        worker.publish(false, true, true);
        worker.coalescer.record_published();
        shared.room.set_state(room::FREE);

        shared.note_resize_request(100, 30);
        assert!(shared.resize_asked.swap(false, Ordering::AcqRel));
        worker.note_resize_asked(
            ms(1),
            unpack_size(shared.requested_size.swap(0, Ordering::AcqRel)),
        );

        // CELLS(FULL) lands BEFORE EVENT state.
        worker.on_cells_at(
            &cells_payload_sized(1, cells_flags::FULL, 100, 30, "raw-pre-sigwinch"),
            ms(2),
        );
        assert_eq!(
            worker.decide(ms(2), false),
            PublishDecision::WaitUntil(ms(2) + quiet)
        );

        // EVENT state(100, 30) lands 1 ms later: metadata publishes alone, screen stays held!
        worker.on_state_at(state_event_sized(2, 100, 30), ms(3));
        assert_eq!(worker.decide(ms(3), false), PublishDecision::PublishMeta);
        worker.publish(false, true, false);
        worker.coalescer.record_meta_published();
        assert_eq!(
            worker.decide(ms(3), false),
            PublishDecision::WaitUntil(ms(2) + quiet),
            "adopt_size must not clear held_output_at and leak pre-SIGWINCH FULL"
        );
    }

    /// Counterfactual test for the `WaitRoom` credit-starved quiet clock bug:
    /// while `!has_room`, `WaitRoom` deliberately withholds wire `CREDIT`, so `g3d-termd`
    /// cannot send the TUI's `SIGWINCH` redraw. When room returns after `> resize_redraw_quiet`
    /// (still `< resize_redraw_max`), the quiet clock must refresh to `now` so `decide` returns
    /// `WaitUntil` (allowing `CREDIT` to be granted for the TUI redraw) instead of `PublishNow`
    /// on the raw pre-`SIGWINCH` grid — while still strictly honoring `resize_redraw_max`.
    #[test]
    fn requested_resize_waitroom_refreshes_quiet_clock_when_room_returns_within_max() {
        use std::time::Duration;
        use termd_client::cells::cells_flags;

        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);

        // Subcase 1: `!has_room` lasts `quiet + 10 ms` (still `< max`).
        // Room returns -> `WaitUntil(t_room + quiet)` -> credit granted -> TUI redraw arrives
        // -> Stage receives 1 single publication with the TUI redraw.
        let shared = dummy_shared();
        let mut worker = live_cells_worker(&shared);
        let policy = worker.policy;
        let quiet = policy.resize_redraw_quiet;
        let max = policy.resize_redraw_max;

        worker.on_state_at(state_event_sized(1, 80, 24), t0);
        worker.on_cells_at(&cells_payload_sized(1, cells_flags::FULL, 80, 24, "v1"), t0);
        worker.publish(false, true, true);
        worker.coalescer.record_published();
        assert_eq!(shared.room.state(), room::SPENT);
        let seq0 = shared.room.seq();

        shared.note_resize_request(100, 30);
        assert!(shared.resize_asked.swap(false, Ordering::AcqRel));
        worker.note_resize_asked(
            ms(1),
            unpack_size(shared.requested_size.swap(0, Ordering::AcqRel)),
        );
        worker.on_state_at(state_event_sized(2, 100, 30), ms(2));
        worker.on_cells_at(
            &cells_payload_sized(1, cells_flags::FULL, 100, 30, "raw-pre-sigwinch"),
            ms(2),
        );
        assert!(worker.credit_owed);

        // Metadata goes out alone; screen parks in `WaitRoom` with zero credit granted.
        assert_eq!(worker.decide(ms(2), false), PublishDecision::PublishMeta);
        worker.publish(false, true, false);
        worker.coalescer.record_meta_published();
        assert_eq!(worker.decide(ms(2), false), PublishDecision::WaitRoom);

        // Even past `quiet`, while `!has_room` holds, STILL WaitRoom with zero credit/publish.
        let t_still_blocked = ms(2) + quiet + Duration::from_millis(5);
        assert_eq!(
            worker.decide(t_still_blocked, false),
            PublishDecision::WaitRoom
        );
        assert!(worker.credit_owed, "no credit granted while !has_room");
        assert_eq!(shared.room.seq(), seq0);

        // Room returns at `quiet + 10 ms` (still `< max`): quiet clock refreshes to `t_room`.
        let t_room = ms(2) + quiet + Duration::from_millis(10);
        assert!(t_room < ms(2) + max);
        shared.room.set_state(room::FREE);
        assert_eq!(
            worker.decide(t_room, false),
            PublishDecision::WaitUntil(t_room + quiet),
            "returning room after credit-starved WaitRoom must refresh quiet clock, not PublishNow"
        );
        // Subsequent poll before `t_room + quiet` must keep the same deadline (no infinite push).
        assert_eq!(
            worker.decide(t_room + Duration::from_millis(5), false),
            PublishDecision::WaitUntil(t_room + quiet)
        );
        // WaitUntil arm grants wire CREDIT so daemon sends TUI's SIGWINCH redraw.
        worker.grant_credit();
        assert!(!worker.credit_owed);

        // Daemon sends TUI redraw delta at `t_room + 8 ms` -> coalesces into 1 clean publish.
        let t_tui = t_room + Duration::from_millis(8);
        worker.on_cells_at(
            &cells_payload_sized(2, 0, 100, 30, "tui-after-waitroom"),
            t_tui,
        );
        assert_eq!(
            worker.decide(t_tui, false),
            PublishDecision::WaitUntil(t_tui + quiet)
        );
        assert_eq!(
            worker.decide(t_tui + quiet, false),
            PublishDecision::PublishNow
        );
        worker.publish(false, true, true);
        worker.coalescer.record_published();
        assert_eq!(
            shared.room.seq(),
            seq0 + 1,
            "must publish exactly once with the TUI redraw"
        );
        let slot = shared.published.lock().unwrap();
        assert_eq!((slot.screen.cols, slot.screen.rows), (100, 30));
        assert_eq!(screen_text::row_text(&slot.screen, 0), "tui-after-waitroom");
        assert!(slot.pending_delta.delta.resized);
        drop(slot);

        // Subcase 2: Room returns near `resize_redraw_max` (`max - 5 ms`):
        // refreshed quiet deadline must still be clamped to `resize_hold_until` (never extend max).
        let shared2 = dummy_shared();
        let mut worker2 = live_cells_worker(&shared2);
        worker2.on_state_at(state_event_sized(1, 80, 24), t0);
        worker2.on_cells_at(&cells_payload_sized(1, cells_flags::FULL, 80, 24, "v1"), t0);
        worker2.publish(false, true, true);
        worker2.coalescer.record_published();
        worker2.note_resize_asked(ms(1), Some((100, 30)));
        worker2.on_state_at(state_event_sized(2, 100, 30), ms(2));
        worker2.on_cells_at(
            &cells_payload_sized(1, cells_flags::FULL, 100, 30, "raw-pre-sigwinch"),
            ms(2),
        );
        assert_eq!(worker2.decide(ms(2), false), PublishDecision::PublishMeta);
        worker2.publish(false, true, false);
        worker2.coalescer.record_meta_published();
        assert_eq!(worker2.decide(ms(2), false), PublishDecision::WaitRoom);

        let hold_cap = ms(2) + max;
        let t_near_cap = hold_cap - Duration::from_millis(5);
        shared2.room.set_state(room::FREE);
        assert_eq!(
            worker2.decide(t_near_cap, false),
            PublishDecision::WaitUntil(hold_cap),
            "refreshed quiet deadline must clamp to resize_hold_until"
        );
        assert_eq!(
            worker2.decide(hold_cap, false),
            PublishDecision::PublishNow,
            "resize_redraw_max cap must still fire cleanly"
        );

        // Subcase 3: Room returns AFTER `resize_redraw_max` (`max + 10 ms` and exact `max`):
        // `resize_hold_until` already expired -> publishes immediately without hanging!
        for extra_ms in [0u64, 10u64] {
            let shared3 = dummy_shared();
            let mut worker3 = live_cells_worker(&shared3);
            worker3.on_state_at(state_event_sized(1, 80, 24), t0);
            worker3.on_cells_at(&cells_payload_sized(1, cells_flags::FULL, 80, 24, "v1"), t0);
            worker3.publish(false, true, true);
            worker3.coalescer.record_published();
            worker3.note_resize_asked(ms(1), Some((100, 30)));
            worker3.on_state_at(state_event_sized(2, 100, 30), ms(2));
            worker3.on_cells_at(
                &cells_payload_sized(1, cells_flags::FULL, 100, 30, "raw-pre-sigwinch"),
                ms(2),
            );
            assert_eq!(worker3.decide(ms(2), false), PublishDecision::PublishMeta);
            worker3.publish(false, true, false);
            worker3.coalescer.record_meta_published();
            assert_eq!(worker3.decide(ms(2), false), PublishDecision::WaitRoom);

            let t_past_max = ms(2) + max + Duration::from_millis(extra_ms);
            shared3.room.set_state(room::FREE);
            assert_eq!(
                worker3.decide(t_past_max, false),
                PublishDecision::PublishNow,
                "returning room at/after resize_redraw_max (+{extra_ms}ms) must publish immediately"
            );
        }
    }
}
