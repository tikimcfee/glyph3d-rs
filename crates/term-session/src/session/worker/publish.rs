//! Screen materialization, legacy state synthesis, and published-slot commits on [`SessionWorker`].

use super::SessionWorker;
#[cfg(doc)]
use crate::coalesce::PublishDecision;
use crate::conn::PanelConnState;
use crate::session::screen_sync::{
    cell_modes_to_wire_modes, cells_screen_modes, merge_wire_modes_for_proto, sync_screen_into,
    wire_modes_to_cell_modes,
};
use crate::session::types::{push_clipboard_write, ScreenFillDelta, StateCursor};
use local_sock::sync::Locked;
use std::sync::atomic::Ordering;
use term_cells::Modes;
use termd_client::{StateEvent, StateYou};

impl SessionWorker {
    /// Publishes what changed since the last publish, and wakes the reader if anything did.
    /// `with_screen: false` leaves the screen out of it (used for [`PublishDecision::PublishMeta`]
    /// while screen publishing is held): only non-screen metadata goes.
    pub(super) fn publish(
        &mut self,
        sync_active: bool,
        daemon_proto_1_11: bool,
        with_screen: bool,
    ) {
        self.fill_scratch.has_fill = false;
        let parsed_snapshot = self.shared.counters.bytes_parsed.load(Ordering::Relaxed);
        let publish_screen = with_screen && (self.visible() || self.screen_cleared);
        let (mut screen_changed, cursor_color) = if publish_screen {
            let (changed, color) = self.fill_working_screen(sync_active);
            (changed, Some(color))
        } else {
            (false, None)
        };
        if publish_screen && !self.screen_cleared {
            if self.scrollback.viewing && self.working_screen.cursor.visible {
                self.working_screen.cursor.visible = false;
                self.working_screen.generation += 1;
                screen_changed = true;
            }
            self.follow_screen_title();
        }
        if !self.meta.state_events_active
            && (self.synth_dirty || (publish_screen && screen_changed))
        {
            self.synthesize_state();
        }

        let stored =
            self.store_published(publish_screen, cursor_color, sync_active, daemon_proto_1_11);
        let news = screen_changed || stored || self.fill_scratch.has_fill;
        // Counted before it is news: whoever takes the news finds it counted.
        if news {
            self.shared
                .counters
                .publishes
                .fetch_add(1, Ordering::Relaxed);
        }
        // Also when these bytes left the screen as it was (e.g. no-op control sequences), so
        // waiters know they were processed and checked. Before the news flag, like the count:
        // whoever takes the news finds the bytes accounted for.
        if publish_screen {
            self.shared
                .counters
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
        if self.cells.active {
            let changed = self.finish_cells_screen(sync_active);
            if std::mem::take(&mut self.scrollback.pending_repaint) {
                self.fill_scratch.has_fill = true;
                self.fill_scratch.delta.scrollback_repaint = true;
            }
            return (changed, self.working_screen.cursor_color);
        }
        let changed = self.vt.fill(&mut self.working_screen);
        let vt_errors = std::mem::take(&mut self.vt_errors_since_publish);
        let scrollback_repaint = std::mem::take(&mut self.scrollback.pending_repaint);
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
        let mut changed = std::mem::take(&mut self.cells.changed);
        let next_modes = cells_screen_modes(self.meta.state_modes, sync_active);
        let mut meta_changed = false;
        if self.working_screen.modes != next_modes {
            self.working_screen.modes = next_modes;
            meta_changed = true;
        }
        if self.working_screen.title != self.meta.osc_title {
            self.working_screen.title.clone_from(&self.meta.osc_title);
            meta_changed = true;
        }
        if meta_changed {
            self.working_screen.generation += 1;
            changed = true;
        }
        self.vt_errors_since_publish = 0;
        if let Some(delta) = self.cells.fill.take() {
            self.fill_scratch.has_fill = true;
            self.fill_scratch.delta = delta;
        }
        changed
    }

    /// Takes on a title the program set on the screen itself.
    fn follow_screen_title(&mut self) {
        if self.working_screen.title == self.meta.prev_vt_title {
            return;
        }
        self.meta
            .prev_vt_title
            .clone_from(&self.working_screen.title);
        if !self.meta.state_events_active && self.meta.osc_title != self.working_screen.title {
            self.meta.osc_title.clone_from(&self.working_screen.title);
            self.meta_dirty = true;
            self.synth_dirty = true;
        }
    }

    /// For a daemon without `state_table` (before protocol 1.10): a `StateEvent` made from what the
    /// `Vt` and the one-field events said, so readers have one `News::State` to follow.
    fn synthesize_state(&mut self) {
        let effective_modes = self
            .meta
            .state_modes
            .map(wire_modes_to_cell_modes)
            .unwrap_or(self.working_screen.modes);
        let (inst, gen) = match &self.link.conn_state {
            PanelConnState::Live {
                instance,
                generation,
            } => (instance.clone(), *generation),
            _ => (String::new(), 0),
        };
        let needs_synth = self.synth_dirty
            || self.meta.latest_state_event.as_ref().is_none_or(|prev| {
                prev.cols != self.working_screen.cols
                    || prev.rows != self.working_screen.rows
                    || prev.title != self.meta.osc_title
                    || wire_modes_to_cell_modes(prev.modes) != effective_modes
            });
        if needs_synth {
            self.meta.synthetic_ver += 1;
            self.synth_dirty = false;
            self.meta.seen_cursor = Some(StateCursor {
                instance: inst,
                generation: gen,
                ver: self.meta.synthetic_ver,
            });
            self.meta.latest_state_event = Some(StateEvent {
                ver: self.meta.synthetic_ver,
                generation: gen,
                created_at: self.meta.created_at.unwrap_or(0),
                cols: self.working_screen.cols,
                rows: self.working_screen.rows,
                modes: cell_modes_to_wire_modes(effective_modes, self.meta.mouse_sgr),
                title: self.meta.osc_title.clone(),
                pwd: self.meta.pwd.clone().unwrap_or_default(),
                owner: self.ownership.owner.clone(),
                last_writer: self.ownership.writer.clone(),
                you: StateYou {
                    conn: 0,
                    role: self.ownership.role,
                    transient: self.ownership.transient_own,
                    lease: self
                        .ownership
                        .last_transient_lease
                        .as_ref()
                        .map(|l| l.lease.clone()),
                    viewport: None,
                    suspended: self.link.current_suspended,
                },
                reason: None,
            });
            self.meta_dirty = true;
        }
    }

    /// Copies the screen and what is known about the terminal into the published slot. Returns
    /// whether that changed anything a reader sees.
    pub(super) fn store_published(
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
            if self.working_screen.title != self.meta.osc_title {
                self.working_screen.title.clone_from(&self.meta.osc_title);
                meta_changed = true;
            }
            if daemon_proto_1_11 && self.working_screen.modes != modes {
                self.working_screen.modes = modes;
                meta_changed = true;
            }
            if meta_changed {
                self.working_screen.generation = self.working_screen.generation.saturating_add(1);
            }
            copied = sync_screen_into(&self.working_screen, &self.meta.osc_title, &mut slot.screen);
            if self.fill_scratch.has_fill {
                slot.pending_delta.merge(
                    &self.fill_scratch.delta,
                    self.working_screen.cols,
                    self.working_screen.rows,
                );
            }
        } else if self.cells.active {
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
        updated |= replace_if_changed(&mut meta.state_cursor, &self.meta.seen_cursor);
        updated |= replace_if_changed(&mut meta.state_event, &self.meta.latest_state_event);
        updated |= replace_if_changed(&mut meta.created_at, &self.meta.created_at);
        updated |= replace_if_changed(&mut meta.modes, &modes);
        if let Some(color) = cursor_color {
            updated |= replace_if_changed(&mut meta.cursor_color, &color);
        }
        updated |= replace_if_changed(&mut meta.osc_title, &self.meta.osc_title);
        updated |= replace_if_changed(&mut meta.pwd, &self.meta.pwd);
        updated |= replace_if_changed(&mut meta.mouse_sgr, &self.meta.mouse_sgr);
        let scrollback = self.scrollback.snapshot();
        updated |= replace_if_changed(&mut meta.scrollback, &scrollback);
        updated |= self.meta.bell_delta > 0;
        meta.bell_total += std::mem::take(&mut self.meta.bell_delta);
        updated |= replace_if_changed(&mut meta.role, &self.ownership.role);
        updated |= replace_if_changed(&mut meta.owner, &self.ownership.owner);
        updated |= replace_if_changed(&mut meta.last_writer, &self.ownership.writer);
        updated |= replace_if_changed(&mut meta.transient_own, &self.ownership.transient_own);
        updated |= replace_if_changed(&mut meta.cached_lease, &self.ownership.last_transient_lease);
        updated |= replace_if_changed(
            &mut meta.was_durable_owner,
            &self.ownership.was_durable_owner,
        );
        updated |= replace_if_changed(&mut meta.suspended, &self.link.current_suspended);
        updated |= replace_if_changed(&mut meta.conn_state, &self.link.conn_state);
        updated |= replace_if_changed(&mut meta.exit, &self.meta.exit_info);
        updated |= replace_if_changed(&mut meta.closed, &self.meta.closed);
        updated |= replace_if_changed(&mut meta.last_error, &self.meta.last_error);
        let mut clipboard_pushed = false;
        while let Some(write) = self.meta.pending_clipboard_writes.pop_front() {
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
        match (self.cells.active, self.meta.state_modes) {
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
