//! Event draining, `EVENT state` / legacy field dispatch, size adoption, and link lifecycle
//! transitions on [`SessionWorker`].

use super::SessionWorker;
use crate::conn::{PanelConnState, PanelExitInfo};
use crate::session::screen_sync::{clear_screen_cells, daemon_repaints_after_grow};
use crate::session::types::{epoch_now_ms, push_clipboard_write, ExitInfo, StateCursor};
use glyph_vt::Vt;
use std::sync::atomic::Ordering;
use std::time::Instant;
use termd_client::{code, EndedInfo, Event, Modes as WireModes, Role, StateEvent};

impl SessionWorker {
    /// Applies one quantum of queued events. Returns false once the inbox is closed.
    pub(super) fn drain_events(&mut self, batch: &mut Vec<Event>) -> bool {
        batch.clear();
        let drained = self
            .inbox
            .drain_batch(batch, self.policy.feed_quantum_bytes);
        if drained.dropped_live_cells > 0 {
            // Replenish the daemon's IO sliding window for any live non-`VIEW` `CELLS` frames
            // dropped by inbox overflow before they reached `on_cells_at`.
            self.ack_cells(drained.dropped_live_cells);
        }
        if drained.gap {
            // Before the batch is applied: its screen content was queued after the gap.
            self.on_gap();
        }
        let alive = drained.alive;
        if self.shared.flags.resize_asked.swap(false, Ordering::AcqRel) {
            self.coalescer.note_resize(Instant::now());
            self.hold.text_at_resize = self.text_weight();
            self.hold.output_since_resize_ask = false;
        }
        self.parsed_in_batch = 0;
        for event in batch.drain(..) {
            self.on_event(event);
        }
        if self.parsed_in_batch > 0 {
            self.shared
                .counters
                .bytes_parsed
                .fetch_add(self.parsed_in_batch, Ordering::Relaxed);
        }
        // After the batch: an event in it (a `Reconnected`) may be what makes asking possible.
        self.ask_for_owed_screen();
        alive
    }

    pub(super) fn on_event(&mut self, event: Event) {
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
                self.meta.bell_delta += 1;
                self.meta_dirty = true;
                self.coalescer.mark_dirty();
            }
            Event::Clipboard {
                selection, text, ..
            } => {
                if push_clipboard_write(&mut self.meta.pending_clipboard_writes, selection, text) {
                    self.coalescer.mark_dirty();
                }
            }
            Event::Lagged { .. } => {
                if self.cells.active {
                    self.cells.state.on_lagged();
                }
            }
            Event::Exit {
                code, signal, seq, ..
            } => {
                self.meta.exit_info = Some(ExitInfo { code, signal, seq });
                self.meta_dirty = true;
                self.coalescer.mark_immediate();
            }
            Event::Closed { ended, .. } => self.on_closed(ended),
            Event::TermError { code, message, .. } => {
                self.meta.last_error = Some((code, message));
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
            field if !self.meta.state_events_active => self.on_field_event(field),
            _ => {}
        }
    }

    /// The one-field events a daemon before protocol 1.10 sends in place of `EVENT state`.
    fn on_field_event(&mut self, event: Event) {
        match event {
            Event::Size { cols, rows, .. } => self.on_size(cols, rows),
            Event::Title { title, .. } => {
                if self.meta.osc_title != title {
                    self.meta.osc_title = title;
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
                if self.meta.mouse_sgr != sgr || self.meta.state_modes != Some(next_modes) {
                    self.meta.mouse_sgr = sgr;
                    self.meta.state_modes = Some(next_modes);
                    self.meta_dirty = true;
                    self.synth_dirty = true;
                    self.coalescer.mark_dirty();
                }
            }
            Event::Pwd { pwd: next_pwd, .. } => {
                if self.meta.pwd.as_deref() != Some(next_pwd.as_str()) {
                    self.meta.pwd = Some(next_pwd);
                    self.meta_dirty = true;
                    self.synth_dirty = true;
                    self.coalescer.mark_dirty();
                }
            }
            Event::Role { role, .. } => {
                self.ownership.role = role;
                if role != Role::Own {
                    self.ownership.transient_own = false;
                    self.ownership.last_transient_lease = None;
                }
                self.meta_dirty = true;
                self.synth_dirty = true;
                self.coalescer.mark_dirty();
            }
            Event::Owner { owner, .. } => {
                self.ownership.owner = owner;
                self.meta_dirty = true;
                self.synth_dirty = true;
                self.coalescer.mark_dirty();
            }
            Event::Writer { writer, .. } => {
                self.ownership.writer = writer;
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

    pub(super) fn on_state_at(&mut self, state: StateEvent, now: Instant) {
        if !self.accept_state(&state) {
            return;
        }
        self.adopt_size(state.cols, state.rows, now);
        self.meta.osc_title.clone_from(&state.title);
        self.meta.pwd = (!state.pwd.is_empty()).then(|| state.pwd.clone());
        self.meta.mouse_sgr = state.modes.mouse_sgr;
        self.meta.state_modes = Some(state.modes);
        self.ownership.role = state.you.role;
        self.ownership.owner = state.owner.clone();
        self.ownership.writer = state.last_writer.clone();
        self.ownership.transient_own = state.you.role == Role::Own && state.you.transient;
        self.link.current_suspended = state.you.suspended;
        if !self.visible() {
            self.link.saw_unsuspended_state_while_hidden = !state.you.suspended;
        }

        // Post-unsuspend authority rule (`rmuxai-lead` note): once the
        // authoritative `EVENT state` with `you.suspended == false` lands, clear
        // `awaiting_unsuspend_state` and apply all transitions strictly from it.
        if self.link.awaiting_unsuspend_state && !state.you.suspended {
            self.link.awaiting_unsuspend_state = false;
            self.shared
                .flags
                .awaiting_unsuspend_state
                .store(false, Ordering::Release);
        }
        self.track_lease(&state);
        self.link.saw_state_this_conn = true;
        self.meta.latest_state_event = Some(state);
        self.meta_dirty = true;
        self.coalescer.mark_dirty();
    }

    /// Moves the state cursor on to `state`, or returns false when it is older than what is shown.
    fn accept_state(&mut self, state: &StateEvent) -> bool {
        let current_instance = match &self.link.conn_state {
            PanelConnState::Live { instance, .. } if !instance.is_empty() => instance.clone(),
            _ => self
                .link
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
            .meta
            .seen_cursor
            .as_ref()
            .is_none_or(|c| c.accepts(&current_instance, state.generation, state.ver));
        if !accept {
            return false;
        }
        self.meta.seen_cursor = Some(StateCursor {
            instance: current_instance,
            generation: state.generation,
            ver: state.ver,
        });
        self.meta.created_at = Some(state.created_at);
        true
    }

    /// Resizes the `Vt` atomically if the authoritative PTY size changed.
    fn adopt_size(&mut self, cols: u16, rows: u16, now: Instant) {
        if cols == 0 || rows == 0 {
            return;
        }
        let resized = (self.vt.cols(), self.vt.rows()) != (cols, rows);
        if resized {
            self.vt.resize(cols, rows);
            self.scrollback.viewing = false;
            self.scrollback.offset_zeroed = true;
            self.coalescer.note_resize(now);
            if !self.hold.output_since_resize_ask {
                self.hold.text_at_resize = self.text_weight();
            }
        }
    }

    fn on_size(&mut self, cols: u16, rows: u16) {
        let (prev_cols, prev_rows) = (self.vt.cols(), self.vt.rows());
        let on_alt = self.vt.modes().alt_screen;
        self.vt.resize(cols, rows);
        let grew_primary = !on_alt && (cols > prev_cols || rows > prev_rows);
        self.scrollback.on_leave_live();
        self.meta_dirty = true;
        self.synth_dirty = true;
        self.coalescer.note_resize(Instant::now());
        if !self.hold.output_since_resize_ask {
            self.hold.text_at_resize = self.text_weight();
        }
        let daemon_repaints = self
            .hub_weak
            .upgrade()
            .is_some_and(|hub| daemon_repaints_after_grow(hub.termd_handle().welcome().proto));
        if on_alt || daemon_repaints {
            self.hold.grow_repaint_due = None;
        } else if grew_primary || self.hold.grow_repaint_due.is_some() {
            if self.policy.grow_repaint_settle.is_zero() {
                self.hold.grow_repaint_due = None;
                self.request_repaint(None);
            } else {
                self.hold.grow_repaint_due = Some(Instant::now() + self.policy.grow_repaint_settle);
            }
        }
    }

    fn on_closed(&mut self, ended: Option<EndedInfo>) {
        self.meta.closed = true;
        self.link.deferred_unsuspend_resize = None;
        self.link.pending_live = None;
        self.shared
            .flags
            .pending_live
            .store(false, Ordering::Release);
        self.link.awaiting_unsuspend_state = false;
        self.link.saw_unsuspended_state_while_hidden = false;
        self.shared
            .flags
            .awaiting_unsuspend_state
            .store(false, Ordering::Release);
        self.ownership.clear_on_end();

        if !self.link.conn_state.is_ended() {
            if let Some(ended_info) = ended {
                let panel_exit = ended_info.exit.map(|e| PanelExitInfo {
                    code: e.code,
                    signal: e.signal,
                });
                if self.meta.exit_info.is_none() {
                    if let Some(ref ex) = panel_exit {
                        self.meta.exit_info = Some(ExitInfo {
                            code: ex.code,
                            signal: ex.signal.clone(),
                            seq: 0,
                        });
                    }
                }
                self.link.conn_state = PanelConnState::Ended {
                    exit: panel_exit,
                    ended_at_ms: Some(ended_info.at_ms),
                    ended_at_approx: false,
                    dismissible: true,
                };
                self.clear_on_leave_live();
            } else {
                self.link.conn_state = PanelConnState::Ended {
                    exit: self.meta.exit_info.as_ref().map(|e| PanelExitInfo {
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

    pub(super) fn on_reconnecting(&mut self) {
        if self.link.conn_state.is_ended() {
            return;
        }
        self.link.deferred_unsuspend_resize = None;
        self.link.pending_live = None;
        self.shared
            .flags
            .pending_live
            .store(false, Ordering::Release);
        self.link.saw_state_this_conn = false;
        self.link.saw_unsuspended_state_while_hidden = false;
        self.ownership.reset_on_reconnecting();
        self.link.conn_state = PanelConnState::Reconnecting;
        self.clear_on_leave_live();
        self.meta_dirty = true;
        self.coalescer.mark_immediate();
    }

    fn on_reconnected(&mut self, instance: Option<String>, generation: Option<u64>) {
        if self.link.conn_state.is_ended() {
            return;
        }
        let gen = generation.unwrap_or(0);
        if self.ownership.invalidate_stale_lease(gen) {
            self.meta_dirty = true;
        }
        self.link.pending_live = Some((instance.unwrap_or_default(), gen));
        self.shared
            .flags
            .pending_live
            .store(true, Ordering::Release);
    }

    fn on_disconnected(&mut self, code: Option<&str>, message: String) {
        if self.link.conn_state.is_ended() {
            return;
        }
        self.link.deferred_unsuspend_resize = None;
        self.link.pending_live = None;
        self.shared
            .flags
            .pending_live
            .store(false, Ordering::Release);
        self.link.awaiting_unsuspend_state = false;
        self.link.saw_unsuspended_state_while_hidden = false;
        self.shared
            .flags
            .awaiting_unsuspend_state
            .store(false, Ordering::Release);
        self.ownership.clear_on_end();
        self.link.conn_state = self.after_disconnect(code, message);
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
            exit: self.meta.exit_info.as_ref().map(|e| PanelExitInfo {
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
        self.cells.clear_on_leave_live();
        let cols = self.vt.cols().max(1);
        let rows = self.vt.rows().max(1);
        self.vt = Vt::new(cols, rows, &self.theme);
        clear_screen_cells(&mut self.working_screen);
        self.hold.clear_awaits_frame = false;
        self.hold.grow_repaint_due = None;
        self.scrollback.on_leave_live();
        self.screen_cleared = true;
        self.cleared_for_delta = true;
    }
}
