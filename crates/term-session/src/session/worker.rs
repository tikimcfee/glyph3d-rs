//! The thread behind one live terminal. [`SessionWorker`] owns everything the thread knows about
//! it (the screen being built, the link to the daemon, who owns the terminal and what changed
//! since the last publish) and is the only writer of what [`SessionShared`] publishes.

mod events;
mod ownership;
mod publish;
mod state;
mod stream;
#[cfg(test)]
mod tests;
#[cfg(test)]
#[path = "verify_worker.rs"]
mod verify_worker;

use self::ownership::{OwnershipState, Refusals};
use self::state::{
    CellsMirrorState, Gap, LinkState, ScrollbackTrack, SyncHoldState, TerminalMetaState,
    GAP_REPAINT_TRIES,
};
use super::async_io::AsyncCmd;
use super::screen_sync::{
    clear_screen_cells, current_text_weight, daemon_speaks_1_11,
    release_clear_hold_on_safety_timeout,
};
use super::types::{CachedLease, PendingFillDelta, SessionShared};
use crate::coalesce::{CoalescePolicy, Coalescer, PublishDecision};
use crate::conn::PanelConnState;
use crate::hub::HubInner;
use crate::inbox::{SessionInbox, WorkerControl};
use glyph_vt::{Theme, Vt};
#[cfg(test)]
use local_sock::sync::Locked;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::Instant;
use term_cells::Screen;
use termd_client::{Event, Role, WelcomeExt};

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

/// Result of one publish decision and dispatch step ([`SessionWorker::step_publish`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PublishStepOutcome {
    /// Published screen (and metadata) and recorded completion on the coalescer.
    PublishedScreen,
    /// Published non-screen metadata only (screen held) and recorded completion on the coalescer.
    PublishedMeta,
    /// Screen publish is held; wait for inbox activity until this deadline.
    WaitUntil(Instant),
    /// Nothing to publish now; wait for inbox activity until this optional grow-repaint deadline.
    Idle(Option<Instant>),
    /// Inbox closed (after flushing any final held screen) or terminal closed while idle.
    Exit,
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
    cells: CellsMirrorState,
    /// The whole screen owed since frames were dropped, if one is.
    gap: Gap,

    // When to publish.
    coalescer: Coalescer,
    hold: SyncHoldState,
    meta_dirty: bool,
    synth_dirty: bool,

    // Daemon-reported terminal state, scrollback, connection link, and ownership recovery.
    meta: TerminalMetaState,
    scrollback: ScrollbackTrack,
    link: LinkState,
    ownership: OwnershipState,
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
        let screen_cleared = !start.conn_state.is_live();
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
            screen_cleared,
            cleared_for_delta: false,
            vt_errors_since_publish: 0,
            parsed_in_batch: 0,
            cells: CellsMirrorState::new(start.cells_mode, &start.theme),
            gap: Gap::default(),
            theme: start.theme,
            coalescer: Coalescer::new(start.policy),
            hold: SyncHoldState::default(),
            policy: start.policy,
            meta_dirty: false,
            synth_dirty: false,
            meta: TerminalMetaState::new(start.state_events_active, start.created_at),
            scrollback: ScrollbackTrack::default(),
            link: LinkState::new(start.conn_state, start.panel_visible, current_suspended),
            ownership: OwnershipState::new(
                start.role,
                start.transient_own,
                start.lease,
                start.was_durable_owner,
            ),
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

            if self.publish_suppressed() {
                return;
            }
            match self.step_publish(alive, Instant::now()) {
                PublishStepOutcome::PublishedScreen | PublishStepOutcome::PublishedMeta => {}
                PublishStepOutcome::WaitUntil(wake_at) => {
                    let _ = self.inbox.wait_for_activity(Some(wake_at));
                }
                PublishStepOutcome::Idle(wake_at) => {
                    if !self.inbox.wait_for_activity(wake_at) {
                        return;
                    }
                }
                PublishStepOutcome::Exit => return,
            }
        }
    }

    /// Evaluates [`Self::decide`], dispatches the resulting screen or metadata publish, updates
    /// clear-hold safety-timeout state, and records completion on the coalescer.
    ///
    /// Called by [`Self::run`] once `publish_suppressed()` is checked; also invoked directly by
    /// synchronous verification suites with synthetic `Instant` offsets.
    pub(crate) fn step_publish(&mut self, alive: bool, now: Instant) -> PublishStepOutcome {
        let sync_active = self.sync_active();
        let decision = self.decide(now, sync_active);
        self.zero_view_offset();
        let proto_1_11 = self.daemon_proto_1_11();
        match decision {
            PublishDecision::PublishNow => {
                self.publish(sync_active, proto_1_11, true);
                if self.coalescer.sync_timed_out(now) {
                    release_clear_hold_on_safety_timeout(
                        sync_active,
                        &mut self.hold.uses_sync_frames,
                        &mut self.hold.clear_awaits_frame,
                    );
                }
                self.coalescer.record_published();
                PublishStepOutcome::PublishedScreen
            }
            PublishDecision::PublishMeta => {
                self.publish(sync_active, proto_1_11, false);
                self.coalescer.record_meta_published();
                PublishStepOutcome::PublishedMeta
            }
            PublishDecision::WaitUntil(deadline) => {
                if !alive {
                    self.publish(sync_active, proto_1_11, true);
                    return PublishStepOutcome::Exit;
                }
                let wake_at = self
                    .hold
                    .grow_repaint_due
                    .map_or(deadline, |g| deadline.min(g));
                PublishStepOutcome::WaitUntil(wake_at)
            }
            PublishDecision::Idle => {
                if !alive || self.meta.closed {
                    return PublishStepOutcome::Exit;
                }
                PublishStepOutcome::Idle(self.hold.grow_repaint_due)
            }
        }
    }

    /// Replenishes the daemon's protocol 1.15 IO sliding window (`FRAME_ACK`) by `count` frames via
    /// the hub's dedicated `"term-session-ack"` thread.
    fn ack_cells(&self, count: u32) {
        if count == 0 {
            return;
        }
        self.shared
            .counters
            .window_acks
            .fetch_add(u64::from(count), Ordering::Relaxed);
        if let Some(hub) = self.hub_weak.upgrade() {
            hub.send_ack(self.handle, count);
        }
    }

    fn visible(&self) -> bool {
        self.link.panel_visible
    }

    fn sync_active(&self) -> bool {
        if self.cells.active {
            self.cells.state.sync_active
        } else {
            self.vt.synchronized_output()
        }
    }

    /// The panel or the hub is going away: nothing more may be published.
    fn publish_suppressed(&self) -> bool {
        self.hub_weak.upgrade().is_none_or(|h| h.is_closing())
    }

    fn daemon_proto_1_11(&self) -> bool {
        self.cells.active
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
            return self.coalescer.poll_unshown();
        }
        let live =
            !self.meta.closed && self.meta.exit_info.is_none() && self.link.conn_state.is_live();
        // Asked only inside the hold a resize started: a screen the program has cleared and
        // not yet repainted (under two fifths of the text it had) is not shown.
        let text_at_resize = self.hold.text_at_resize;
        let (cells_active, screen, vt) = (self.cells.active, &self.working_screen, &self.vt);
        let blank_since_resize = || {
            live && text_at_resize > 0
                && current_text_weight(cells_active, screen, vt) * 5 < text_at_resize * 2
        };
        self.coalescer.poll(
            now,
            (sync_active || self.hold.clear_awaits_frame) && live,
            blank_since_resize,
        )
    }

    fn zero_view_offset(&mut self) {
        if self.scrollback.flush_zeroed() {
            self.meta_dirty = true;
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
                    self.link.deferred_unsuspend_resize = Some((cols, rows, take_first));
                }
                WorkerControl::ViewReply { offset, max } => {
                    // The offsets only. Whether the screen is a scrollback page changes with
                    // the whole screen that follows the reply (`on_whole_screen`): until it
                    // arrives the page is still what is shown, and that screen has to find
                    // the session "viewing" to be the boundary it is.
                    self.scrollback.on_view_reply(offset, max);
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
                            self.cells.state.on_repaint_failed();
                        }
                    } else {
                        self.cells.state.on_repaint_failed();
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
        self.link.panel_visible = panel_visible;
        let next_eff = self.visible();
        if !next_eff {
            self.link.awaiting_unsuspend_state = false;
            self.link.saw_unsuspended_state_while_hidden = false;
            self.link.deferred_unsuspend_resize = None;
            self.hold.unsuspend_screen_due = false;
            // Reset point (7): hiding cancels any pending recall.
            if self.ownership.clear_lease_on_hide() {
                self.meta_dirty = true;
                self.coalescer.mark_dirty();
            }
        } else if !prev_eff {
            // The daemon is asked to unsuspend it: the whole screen it sends then is a
            // boundary, whichever way the state event raced this control. And a hold that
            // waited for a redraw while it was hidden does not outlive the reveal.
            self.hold.unsuspend_screen_due = awaiting_unsuspend;
            self.hold.clear_awaits_frame = false;
            if awaiting_unsuspend && self.link.saw_unsuspended_state_while_hidden {
                // `g3d-termd` already unsuspended this handle and delivered the
                // authoritative `EVENT state { you.suspended: false }` before this
                // visibility control landed (e.g. window restore racing
                // `BatchAttached`), so a redundant `Op::Suspend` is a server no-op;
                // release `awaiting_unsuspend_state` immediately.
                self.link.awaiting_unsuspend_state = false;
                self.shared
                    .flags
                    .awaiting_unsuspend_state
                    .store(false, Ordering::Release);
                self.link.saw_unsuspended_state_while_hidden = false;
                if self.link.conn_state.is_live() {
                    self.coalescer.mark_immediate();
                }
            } else {
                self.link.awaiting_unsuspend_state = awaiting_unsuspend;
                self.link.saw_unsuspended_state_while_hidden = false;
                if !self.link.awaiting_unsuspend_state && self.link.conn_state.is_live() {
                    // Non-suspend peer (e.g. legacy mock server): flush kept VT
                    // immediately.
                    self.coalescer.mark_immediate();
                }
            }
            // What was taken in while it was hidden is handed over when there is room, should
            // no whole screen follow.
            self.coalescer.mark_screen_dirty();
        } else {
            self.link.awaiting_unsuspend_state = awaiting_unsuspend;
        }
    }

    fn adopt_theme(&mut self) {
        if let Some(next_theme) = self.inbox.take_theme() {
            self.theme = next_theme;
            self.vt.set_theme(&self.theme);
            // Cells sessions re-resolve from the semantic mirror at 0 RTT.
            if let Some(delta) = self
                .cells
                .state
                .re_resolve_theme(&self.theme, &mut self.working_screen)
            {
                self.cells
                    .fill
                    .merge(&delta, self.working_screen.cols, self.working_screen.rows);
                self.cells.changed = true;
            }
            if self.visible() {
                self.coalescer.mark_immediate();
            }
        }
    }

    fn may_paint(&self) -> bool {
        self.link.pending_live.is_some() || self.link.conn_state.is_live()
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
        current_text_weight(self.cells.active, &self.working_screen, &self.vt)
    }

    fn repaint_after_grow(&mut self, alive: bool) {
        if let Some(due) = self.hold.grow_repaint_due {
            if Instant::now() >= due {
                self.hold.grow_repaint_due = None;
                if alive
                    && !self.meta.closed
                    && self.meta.exit_info.is_none()
                    && self.link.conn_state.is_live()
                {
                    self.request_repaint(None);
                }
            }
        }
    }
}
