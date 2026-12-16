//! The thread behind one live terminal. [`SessionWorker`] owns everything the thread knows about
//! it (the screen being built, the link to the daemon, who owns the terminal and what changed
//! since the last publish) and is the only writer of what [`SessionShared`] publishes.

use super::{
    clear_opens_frame, clear_screen_cells, current_text_weight, daemon_repaints_after_grow,
    daemon_speaks_1_11, epoch_now_ms, feed_vt_slice, publish_snapshot,
    release_clear_hold_on_safety_timeout, step_cells_clear_hold, AsyncCmd, CachedLease, ExitInfo,
    PendingFillDelta, SessionShared, StateCursor, TakeRefusal,
};
use crate::cells::{Applied, CellsState, CellsStep};
use crate::coalesce::{CoalescePolicy, Coalescer, PublishDecision};
use crate::conn::{LostReason, PanelConnState, PanelExitInfo, ReconnectReason};
use crate::hub::HubInner;
use crate::inbox::{SessionInbox, WorkerControl};
use crate::screen_text;
use glyph_vt::{Theme, Vt};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;
use term_cells::Screen;
use termd_client::{
    code, EndedInfo, Event, Modes as WireModes, OwnerInfo, Role, StateEvent, StateReason,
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
    pub(super) window_suspended: bool,
    pub(super) state_events_active: bool,
    pub(super) cells_mode: bool,
    pub(super) theme: Theme,
    pub(super) policy: CoalescePolicy,
    pub(super) vt_mutex: Arc<Mutex<Vt>>,
    pub(super) inbox: Arc<SessionInbox>,
    pub(super) shared: Arc<SessionShared>,
    pub(super) hub_weak: Weak<HubInner>,
    pub(super) wake: Arc<dyn Fn() + Send + Sync>,
}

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
    vt_mutex: Arc<Mutex<Vt>>,
    working_screen: Screen,
    theme: Theme,
    fill_scratch: PendingFillDelta,
    screen_cleared: bool,
    cleared_for_delta: bool,
    vt_errors_since_publish: u64,
    parsed_in_batch: u64,

    /// The subscription is in `mode: "cells"` (protocol 1.11). A `REPAINT` or `OUTPUT` after a
    /// downgrade reconnect turns it off.
    cells_active: bool,
    cells_state: CellsState,
    cells_fill: PendingFillDelta,
    cells_changed: bool,

    // When to publish.
    coalescer: Coalescer,
    meta_dirty: bool,
    synth_dirty: bool,
    grow_repaint_due: Option<Instant>,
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
    scrollback_offset: u64,
    scrollback_max: u64,
    view_offset_zeroed: bool,
    bell_delta: u64,
    exit_info: Option<ExitInfo>,
    closed: bool,
    last_error: Option<(String, String)>,

    // The link to the daemon, and whether anyone is looking.
    conn_state: PanelConnState,
    pending_live: Option<(String, u64)>,
    panel_visible: bool,
    window_suspended: bool,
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
    pub(super) fn new(start: WorkerStart) -> Self {
        let mut working_screen = Screen::new(start.cols, start.rows);
        if start.conn_state.is_live() {
            let mut vt = start.vt_mutex.lock().expect("vt mutex poisoned");
            vt.fill(&mut working_screen);
        } else {
            clear_screen_cells(&mut working_screen);
        }
        let current_suspended = !(start.panel_visible && !start.window_suspended)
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
            vt_mutex: start.vt_mutex,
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
            theme: start.theme,
            coalescer: Coalescer::new(start.policy),
            policy: start.policy,
            meta_dirty: false,
            synth_dirty: false,
            grow_repaint_due: None,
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
            scrollback_offset: 0,
            scrollback_max: 0,
            view_offset_zeroed: false,
            bell_delta: 0,
            exit_info: None,
            closed: false,
            last_error: None,
            conn_state: start.conn_state,
            pending_live: None,
            panel_visible: start.panel_visible,
            window_suspended: start.window_suspended,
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
                    self.publish(sync_active, proto_1_11);
                    if self.coalescer.sync_timed_out(now) {
                        release_clear_hold_on_safety_timeout(
                            sync_active,
                            &mut self.uses_sync_frames,
                            &mut self.clear_awaits_frame,
                        );
                    }
                    self.coalescer.record_published(Instant::now());
                }
                PublishDecision::WaitUntil(deadline) => {
                    if !alive {
                        if !self.publish_suppressed() {
                            self.publish(sync_active, proto_1_11);
                        }
                        return;
                    }
                    let wake_at = self.grow_repaint_due.map_or(deadline, |g| deadline.min(g));
                    let _ = self.inbox.wait_for_activity(Some(wake_at));
                }
                PublishDecision::Idle => {
                    if !alive || self.closed {
                        return;
                    }
                    if !self.inbox.wait_for_activity(self.grow_repaint_due) {
                        return;
                    }
                }
            }
        }
    }

    fn visible(&self) -> bool {
        self.panel_visible && !self.window_suspended
    }

    fn sync_active(&self) -> bool {
        if self.cells_active {
            self.cells_state.sync_active
        } else {
            self.vt_mutex
                .lock()
                .expect("vt mutex poisoned")
                .synchronized_output()
        }
    }

    /// The panel or the hub is going away: nothing more may be published.
    fn publish_suppressed(&self) -> bool {
        self.shared.suppress_publish.load(Ordering::Acquire)
            || self.hub_weak.upgrade().is_none_or(|h| h.is_closing())
    }

    fn daemon_proto_1_11(&self) -> bool {
        self.cells_active
            || self
                .hub_weak
                .upgrade()
                .is_some_and(|h| daemon_speaks_1_11(h.termd_handle().welcome().proto))
    }

    /// Whether to publish now, and if not, how long to wait for more output first.
    fn decide(&mut self, now: Instant, sync_active: bool) -> PublishDecision {
        let decision = self.coalescer.poll(
            now,
            (sync_active || self.clear_awaits_frame)
                && !self.closed
                && self.exit_info.is_none()
                && self.conn_state.is_live(),
        );
        match (decision, self.coalescer.resize_hold_until(now)) {
            (PublishDecision::PublishNow, Some(until))
                if self.text_at_resize > 0
                    && !self.closed
                    && self.exit_info.is_none()
                    && self.conn_state.is_live()
                    && self.text_weight() * 5 < self.text_at_resize * 2 =>
            {
                PublishDecision::WaitUntil(until.min(now + self.policy.interval))
            }
            (d, _) => d,
        }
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
                    window_suspended,
                    awaiting_unsuspend,
                } => self.on_visibility(panel_visible, window_suspended, awaiting_unsuspend),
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
                    self.scrollback_offset = offset;
                    self.scrollback_max = max.max(offset);
                    if offset == 0 {
                        self.viewing_scrollback = false;
                    }
                    self.meta_dirty = true;
                    self.coalescer.mark_immediate();
                }
                WorkerControl::RepaintFailed => {
                    self.cells_state.on_repaint_failed();
                }
            }
        }
        refusals
    }

    fn on_visibility(
        &mut self,
        panel_visible: bool,
        window_suspended: bool,
        awaiting_unsuspend: bool,
    ) {
        let prev_eff = self.visible();
        self.panel_visible = panel_visible;
        self.window_suspended = window_suspended;
        let next_eff = self.visible();
        if !next_eff {
            self.awaiting_unsuspend_state = false;
            self.saw_unsuspended_state_while_hidden = false;
            self.deferred_unsuspend_resize = None;
            // Reset point (7): hiding cancels any pending recall.
            if self.last_transient_lease.take().is_some() {
                self.transient_own = false;
                self.meta_dirty = true;
                self.coalescer.mark_immediate();
            }
        } else if !prev_eff {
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
        } else {
            self.awaiting_unsuspend_state = awaiting_unsuspend;
        }
    }

    fn adopt_theme(&mut self) {
        if let Some(next_theme) = self.inbox.take_theme() {
            self.theme = next_theme;
            {
                let mut vt = self.vt_mutex.lock().expect("vt mutex poisoned");
                vt.set_theme(&self.theme);
            }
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
        let alive = self
            .inbox
            .drain_batch(batch, self.policy.feed_quantum_bytes);
        if self.shared.resize_asked.swap(false, Ordering::AcqRel) {
            self.coalescer.note_resize(Instant::now());
            self.text_at_resize = self.text_weight();
            self.output_since_resize_ask = false;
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
                self.coalescer.mark_immediate();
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
        if !self.accept_state(&state) {
            return;
        }
        self.adopt_size(state.cols, state.rows);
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

    /// Resizes the `Vt` atomically if the authoritative PTY size changed.
    fn adopt_size(&mut self, cols: u16, rows: u16) {
        if cols == 0 || rows == 0 {
            return;
        }
        let resized = {
            let mut vt = self.vt_mutex.lock().expect("vt mutex poisoned");
            let prev = (vt.cols(), vt.rows());
            if prev != (cols, rows) {
                vt.resize(cols, rows);
                true
            } else {
                false
            }
        };
        if resized {
            self.viewing_scrollback = false;
            self.view_offset_zeroed = true;
            self.coalescer.note_resize(Instant::now());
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

    fn on_output(&mut self, bytes: &[u8]) {
        if !self.conn_state.is_live() {
            return;
        }
        if self.cells_active {
            // Raw bytes on a cells session: the handle was resubscribed raw.
            self.leave_cells_mode();
        }
        self.parsed_in_batch += bytes.len() as u64;
        let in_frame_before = self
            .vt_mutex
            .lock()
            .expect("vt mutex poisoned")
            .synchronized_output();
        for slice in bytes.chunks(self.policy.feed_quantum_bytes.max(1024)) {
            let mut vt = self.vt_mutex.lock().expect("vt mutex poisoned");
            feed_vt_slice(
                &mut vt,
                slice,
                &mut self.vt_errors_since_publish,
                &self.shared,
            );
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

    fn leave_cells_mode(&mut self) {
        self.cells_active = false;
        self.cells_state.reset();
        self.cells_fill.take();
    }

    fn may_paint(&self) -> bool {
        self.pending_live.is_some() || self.conn_state.is_live()
    }

    fn on_repaint(&mut self, cols: u16, rows: u16, view: bool, bytes: &[u8]) {
        if !self.may_paint() {
            return;
        }
        if self.cells_active {
            // A downgrade reconnect resubscribed this handle raw.
            self.leave_cells_mode();
        }
        self.parsed_in_batch += bytes.len() as u64;
        {
            let mut vt = self.vt_mutex.lock().expect("vt mutex poisoned");
            *vt = Vt::new(cols, rows, &self.theme);
            for slice in bytes.chunks(self.policy.feed_quantum_bytes.max(1024)) {
                feed_vt_slice(
                    &mut vt,
                    slice,
                    &mut self.vt_errors_since_publish,
                    &self.shared,
                );
            }
        }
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
        let full = frame.header.is_full();
        if !full && !self.conn_state.is_live() {
            return;
        }
        // A FULL is a lifecycle boundary (published at once, like a `REPAINT`)
        // when it ends a reconnect, a resync or the first subscribe, enters,
        // moves or leaves scrollback, or changes the size. A daemon also sends
        // FULL mid-stream (its grid went fully dirty): that coalesces like a
        // delta.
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
        let applied =
            match self
                .cells_state
                .apply(&self.session_id, frame, &mut self.working_screen)
            {
                CellsStep::Applied(applied) => applied,
                step => return self.on_cells_refused(step),
            };
        self.note_cells_applied(&applied, payload.len() as u64);
        let lifecycle = full
            && (resync_full
                || self.pending_live.is_some()
                || applied.view
                || self.viewing_scrollback
                || applied.fill.resized);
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
                self.coalescer.note_output(Instant::now());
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
                self.coalescer.mark_immediate();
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
        current_text_weight(self.cells_active, &self.working_screen, &self.vt_mutex)
    }

    fn on_size(&mut self, cols: u16, rows: u16) {
        let (grew_primary, on_alt) = {
            let mut vt = self.vt_mutex.lock().expect("vt mutex poisoned");
            let prev_cols = vt.cols();
            let prev_rows = vt.rows();
            let alt = vt.modes().alt_screen;
            vt.resize(cols, rows);
            (!alt && (cols > prev_cols || rows > prev_rows), alt)
        };
        self.viewing_scrollback = false;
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
                let dismissible = self.shared.dismissible_on_close.load(Ordering::Acquire);
                self.conn_state = PanelConnState::Ended {
                    exit: self.exit_info.as_ref().map(|e| PanelExitInfo {
                        code: e.code,
                        signal: e.signal.clone(),
                    }),
                    ended_at_ms: Some(epoch_now_ms()),
                    ended_at_approx: false,
                    dismissible,
                };
                if dismissible {
                    self.clear_on_leave_live();
                }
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
        self.saw_state_this_conn = false;
        self.saw_unsuspended_state_while_hidden = false;
        self.recall_sent_for_conn = false;
        self.reclaim_sent_for_conn = false;
        self.current_owner = None;
        self.current_writer = None;
        self.conn_state = PanelConnState::Reconnecting {
            reason: ReconnectReason::TermdRestart,
            host: None,
        };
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
        self.awaiting_unsuspend_state = false;
        self.saw_unsuspended_state_while_hidden = false;
        self.shared
            .awaiting_unsuspend_state
            .store(false, Ordering::Release);
        self.current_owner = None;
        self.current_writer = None;
        // Reset point (6): permanent disconnect (`Lost`/`Ended`) clears
        // ownership recovery unless the connection is riding a bus/host
        // link outage (`host_offline`, `not_ready`, `bus_down`).
        let recoverable_bus_link = matches!(
            code,
            Some(code::HOST_OFFLINE | code::NOT_READY | code::BUS_DOWN)
        );
        if !recoverable_bus_link {
            self.last_transient_lease = None;
            self.was_durable_owner = false;
            self.transient_own = false;
        }
        self.conn_state = self.after_disconnect(code, message);
        self.clear_on_leave_live();
        self.meta_dirty = true;
        self.coalescer.mark_immediate();
    }

    /// What the panel shows once the daemon link ended with `code`.
    fn after_disconnect(&self, code: Option<&str>, message: String) -> PanelConnState {
        match code {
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
                exit: self.exit_info.as_ref().map(|e| PanelExitInfo {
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
            Some(code::HOST_OFFLINE | code::NOT_READY) => PanelConnState::Reconnecting {
                reason: ReconnectReason::HostOffline,
                host: None,
            },
            Some(code::BUS_DOWN) => PanelConnState::Reconnecting {
                reason: ReconnectReason::BusDropped,
                host: None,
            },
            _ => PanelConnState::Lost {
                reason: LostReason::HolderLost,
                host: None,
                detail: message,
            },
        }
    }

    /// Blanks the `Vt`, the CELLS mirror and the screen when the session leaves `Live`.
    fn clear_on_leave_live(&mut self) {
        self.cells_state.reset();
        self.cells_fill.take();
        self.cells_changed = false;
        {
            let mut vt = self.vt_mutex.lock().expect("vt mutex poisoned");
            let cols = vt.cols().max(1);
            let rows = vt.rows().max(1);
            *vt = Vt::new(cols, rows, &self.theme);
        }
        clear_screen_cells(&mut self.working_screen);
        self.clear_awaits_frame = false;
        self.grow_repaint_due = None;
        self.viewing_scrollback = false;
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
                self.coalescer.mark_immediate();
            }
        }
        if refusals.recall {
            // Reset point (5): any take(recall) refusal clears cached lease immediately.
            if self.last_transient_lease.take().is_some() || self.transient_own {
                self.transient_own = false;
                self.meta_dirty = true;
                self.coalescer.mark_immediate();
            }
        }
        if refusals.reclaim && self.was_durable_owner {
            self.was_durable_owner = false;
            self.meta_dirty = true;
            self.coalescer.mark_immediate();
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
                self.coalescer.mark_immediate();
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
                self.shared.resize_asked.store(true, Ordering::Release);
                if let Some(hub) = self.hub_weak.upgrade() {
                    hub.send_async(AsyncCmd::Resize {
                        handle: self.handle,
                        id: self.session_id.clone(),
                        cols,
                        rows,
                        take_first,
                        shared: Arc::clone(&self.shared),
                        wake: hub.wake_fn(),
                    });
                }
            } else {
                // Demoted while hidden: push a refusal so `wall-core` snaps the
                // preview box back and offers ownership confirmation cleanly.
                if let Ok(mut guard) = self.shared.published.lock() {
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
                    self.coalescer.mark_immediate();
                }
            }
        } else {
            self.last_transient_lease = None;
            self.meta_dirty = true;
            self.coalescer.mark_immediate();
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
            self.coalescer.mark_immediate();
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

    fn publish(&mut self, sync_active: bool, daemon_proto_1_11: bool) {
        let visible = self.visible();
        publish_snapshot(
            &self.vt_mutex,
            &mut self.working_screen,
            &mut self.fill_scratch,
            self.cells_active.then_some((
                &mut self.cells_fill,
                &mut self.cells_changed,
                sync_active,
            )),
            daemon_proto_1_11,
            &self.shared,
            self.state_events_active,
            &mut self.seen_cursor,
            &mut self.latest_state_event,
            &mut self.synthetic_ver,
            &mut self.synth_dirty,
            self.created_at,
            &mut self.osc_title,
            &mut self.prev_vt_title,
            &self.pwd,
            self.mouse_sgr,
            self.state_modes,
            self.viewing_scrollback,
            self.scrollback_offset,
            self.scrollback_max,
            &mut self.bell_delta,
            &mut self.vt_errors_since_publish,
            self.current_role,
            &self.current_owner,
            &self.current_writer,
            self.transient_own,
            &self.last_transient_lease,
            self.was_durable_owner,
            self.current_suspended,
            &self.conn_state,
            visible,
            self.screen_cleared,
            &mut self.cleared_for_delta,
            &self.exit_info,
            self.closed,
            &self.last_error,
            &mut self.meta_dirty,
            self.wake.as_ref(),
        );
    }
}
