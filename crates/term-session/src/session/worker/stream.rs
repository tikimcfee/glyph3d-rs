//! Raw VT and protocol 1.15 `CELLS` stream processing, whole-screen boundaries, and inbox-gap
//! resync handling on [`SessionWorker`].

use super::state::Gap;
use super::SessionWorker;
use crate::cells::{Applied, CellsStep};
use crate::conn::PanelConnState;
use crate::screen_text;
use crate::session::screen_sync::{clear_opens_frame, feed_vt_slice, step_cells_clear_hold};
use crate::session::types::push_clipboard_write;
use glyph_vt::{Vt, VtEvent};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

impl SessionWorker {
    /// Frames of this terminal's stream were dropped before they reached this thread
    /// ([`crate::inbox`]): a whole screen is owed, and nothing of the old stream is applied
    /// until it comes. A cells mirror drops deltas until a `FULL`; raw bytes are not fed.
    pub(super) fn on_gap(&mut self) {
        self.shared
            .counters
            .inbox_overflows
            .fetch_add(1, Ordering::Relaxed);
        self.gap = Gap {
            wanted: true,
            asked: false,
            refusals: 0,
        };
        if self.cells.active {
            self.cells.state.on_frames_dropped();
        }
    }

    /// Asks the daemon for the screen a gap owes, once per gap and again after a refusal, when
    /// there is a terminal and a connection to ask (during a reconnect the request waits for
    /// `Reconnected`, whose restore screen may itself have been dropped).
    pub(super) fn ask_for_owed_screen(&mut self) {
        if !self.gap.wanted || self.gap.asked {
            return;
        }
        if self.meta.closed || self.link.conn_state.is_ended() {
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

    pub(super) fn on_output(&mut self, bytes: &[u8]) {
        if !self.link.conn_state.is_live() || self.gap.wanted || self.cells.active {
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
                if push_clipboard_write(&mut self.meta.pending_clipboard_writes, sel, text) {
                    had_clipboard = true;
                }
            }
        }
        if had_clipboard {
            self.coalescer.mark_dirty();
        }
        self.hold.output_since_resize_ask = true;
        let sync_completed = clear_opens_frame(
            bytes,
            in_frame_before,
            &mut self.hold.uses_sync_frames,
            &mut self.hold.clear_awaits_frame,
        ) && !self.vt.synchronized_output()
            && !self.hold.clear_awaits_frame;
        if self.visible() {
            if sync_completed {
                self.coalescer.note_sync_frame_completed();
            } else {
                self.coalescer.note_output(Instant::now());
            }
        }
    }

    pub(super) fn on_repaint(&mut self, cols: u16, rows: u16, view: bool, bytes: &[u8]) {
        if !self.may_paint() || self.cells.active {
            return;
        }
        self.parsed_in_batch += bytes.len() as u64;
        self.gap_closed();
        self.vt = Vt::new(cols, rows, &self.theme);
        feed_vt_slice(
            &mut self.vt,
            bytes,
            &mut self.vt_errors_since_publish,
            &self.shared,
        );
        // Repaints replay terminal history/preamble: discard side-channel events so
        // reconnects never re-fire stale OSC 52 clipboard writes.
        let _ = self.vt.drain_events().count();
        self.meta.prev_vt_title.clear();
        self.hold.clear_awaits_frame = false;
        self.on_whole_screen(view);
    }

    /// A whole screen arrived: go `Live` if that was pending, follow it into or out of scrollback
    /// and publish at once.
    fn on_whole_screen(&mut self, view: bool) {
        if let Some((instance, generation)) = self.link.pending_live.take() {
            self.shared
                .flags
                .pending_live
                .store(false, Ordering::Release);
            self.link.conn_state = PanelConnState::Live {
                instance,
                generation,
            };
            self.meta_dirty = true;
        }
        self.screen_cleared = false;
        self.cleared_for_delta = false;
        if view || self.scrollback.viewing {
            self.scrollback.pending_repaint = true;
        }
        if self.scrollback.viewing != view {
            self.scrollback.viewing = view;
            self.meta_dirty = true;
        }
        if !view {
            self.scrollback.offset_zeroed = true;
            self.meta_dirty = true;
            self.hold.grow_repaint_due = None;
        }
        if !self.meta.state_events_active {
            self.synth_dirty = true;
        }
        self.coalescer.mark_immediate();
    }

    pub(super) fn on_cells(&mut self, payload: &[u8]) {
        self.on_cells_at(payload, Instant::now());
    }

    pub(super) fn on_cells_at(&mut self, payload: &[u8], now: Instant) {
        // Protocol 1.15 IO sliding-window conservation: unconditionally ack every non-`VIEW`
        // `CELLS` frame BEFORE any early return (`!may_paint()`, gap-wait dropped deltas, decode
        // failures) so skipped frames never leak `cells_window`. `VIEW` replies leave the daemon's
        // window untouched and must never be acked.
        if !termd_client::cells_payload_is_view(payload) {
            self.ack_cells(1);
        }
        if !self.may_paint() {
            return;
        }
        self.shared
            .counters
            .cells_frames
            .fetch_add(1, Ordering::Relaxed);
        self.shared
            .counters
            .cells_wire_bytes
            .fetch_add(payload.len() as u64, Ordering::Relaxed);
        if !self.cells.active {
            self.cells.active = true;
            self.cells.state.reset();
        }
        let frame = match self.cells.state.decode(&self.session_id, payload) {
            Ok(frame) => frame,
            Err(step) => return self.on_cells_refused(step),
        };
        let frame_uses_sync = frame.header.uses_sync();
        if frame_uses_sync {
            // A program opened a synchronized update since the last frame. (The daemon holds
            // an open update itself, so a frame that says `SYNC_ACTIVE` is rare now; this is
            // how the session knows to keep back a screen such a program has just emptied.)
            // Remembered until a kept-back screen times out: the daemon says it once for each
            // update, not on every frame.
            self.hold.uses_sync_frames = true;
        }
        let full = frame.header.is_full();
        if !full && !self.link.conn_state.is_live() {
            return;
        }
        // A FULL is a lifecycle boundary (published at once, like a `REPAINT`)
        // when it ends a reconnect, a resync or the first subscribe, enters,
        // moves or leaves scrollback, or changes the size. A daemon also sends
        // FULL mid-stream (its grid went fully dirty): that coalesces like a
        // delta.
        let resync_full =
            full && (self.cells.state.last_frame_id.is_none() || self.cells.state.awaiting_resync);
        // DECSET 2026 Option A: a non-sync frame that empties a non-empty
        // screen opens a held frame, as a clear outside a sync frame does for
        // `raw`. Single-burst `?2026h...redraw...?2026l` frames arrive with
        // `SYNC_ACTIVE = 0` and visible text, releasing the hold immediately.
        let prev_sync = self.cells.state.sync_active;
        let next_sync = frame.header.is_sync_active();
        let watch_clear = self.hold.uses_sync_frames && !prev_sync && !next_sync;
        let prev_has_text = watch_clear
            && !self.hold.clear_awaits_frame
            && screen_text::has_visible_text(&self.working_screen);
        let applied =
            match self
                .cells
                .state
                .apply(&self.session_id, frame, &mut self.working_screen)
            {
                CellsStep::Applied(applied) => applied,
                step => return self.on_cells_refused(step),
            };
        if full {
            self.gap_closed();
        }
        self.note_cells_applied(&applied, payload.len() as u64);
        // The whole screen a daemon sends when it unsuspends a terminal that is shown again.
        let after_unsuspend = full && std::mem::take(&mut self.hold.unsuspend_screen_due);
        let lifecycle = full
            && (resync_full
                || after_unsuspend
                || self.link.pending_live.is_some()
                || applied.view
                || self.scrollback.viewing
                || applied.fill.resized);
        let need_next_text = !next_sync
            && !prev_sync
            && !lifecycle
            && (self.hold.clear_awaits_frame || (watch_clear && prev_has_text));
        let next_has_text = need_next_text && screen_text::has_visible_text(&self.working_screen);
        step_cells_clear_hold(
            prev_sync,
            next_sync,
            lifecycle,
            prev_has_text,
            next_has_text,
            &mut self.hold.uses_sync_frames,
            &mut self.hold.clear_awaits_frame,
        );
        if lifecycle {
            if !next_sync {
                self.hold.clear_awaits_frame = false;
            }
            self.on_whole_screen(applied.view);
        } else {
            if self.visible() {
                // A frame that either carries `USES_SYNC` (daemon-coalesced `?2026h...?2026l`)
                // or closes an open `SYNC_ACTIVE` episode (`prev_sync && !next_sync`) is an
                // atomic DEC 2026 redraw boundary: skip the 20 ms `resize_redraw_quiet` stall
                // while still letting `Coalescer` enforce room, `clear_awaits_frame`, and
                // `blank_since_resize`.
                let sync_completed = (frame_uses_sync || prev_sync) && !next_sync;
                if sync_completed {
                    self.coalescer.note_sync_frame_completed();
                } else {
                    self.coalescer.note_output(now);
                }
            }
            self.hold.output_since_resize_ask = true;
        }
    }

    /// Clears a past decode error, counts the frame's bytes and keeps its fill for the next publish.
    fn note_cells_applied(&mut self, applied: &Applied, payload_len: u64) {
        if self
            .meta
            .last_error
            .as_ref()
            .is_some_and(|(code, _)| code == "cells_decode")
        {
            self.meta.last_error = None;
            self.meta_dirty = true;
        }
        match self.cells.state.last_cells_seq {
            None => {
                self.parsed_in_batch += payload_len;
                self.cells.state.last_cells_seq = Some(applied.seq);
            }
            Some(prev) if !applied.view => {
                self.parsed_in_batch += applied.seq.saturating_sub(prev);
                self.cells.state.last_cells_seq = Some(applied.seq);
            }
            Some(_) => {}
        }
        if applied.changed || applied.fill.resized {
            self.cells.fill.merge(
                &applied.fill,
                self.working_screen.cols,
                self.working_screen.rows,
            );
            self.cells.changed = true;
        }
    }

    fn on_cells_refused(&mut self, step: CellsStep) {
        match step {
            CellsStep::RequestRepaint => self.request_repaint(Some(Arc::clone(&self.inbox))),
            CellsStep::DecodeFailed(msg) => {
                self.meta.last_error = Some(("cells_decode".to_owned(), msg));
                self.meta_dirty = true;
                self.coalescer.mark_dirty();
            }
            CellsStep::Dropped | CellsStep::Applied(_) => {}
        }
    }
}
