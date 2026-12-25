//! Cohesive internal state structs owned by [`super::SessionWorker`].

use crate::cells::CellsState;
use crate::conn::PanelConnState;
use crate::session::types::{
    ClipboardWrite, ExitInfo, PendingFillDelta, ScrollbackState, StateCursor,
};
use glyph_vt::Theme;
use std::collections::VecDeque;
use std::time::Instant;
use termd_client::{Modes as WireModes, StateEvent};

/// A whole screen the session thread owes itself since frames of its stream were dropped (its
/// inbox, or what the hub kept for it before the session existed, went past its bound:
/// [`crate::inbox`]).
///
/// It stays wanted until a whole screen arrives, whatever happens in between: a second overflow
/// may drop the very repaint the first one asked for, and a reconnect's restore screen may be
/// among the dropped frames, so a new gap always asks again and the answer is never assumed to
/// be on its way. Nothing of the old stream is applied while it is wanted.
#[derive(Default)]
pub(super) struct Gap {
    pub(super) wanted: bool,
    /// A request for it is with the daemon.
    pub(super) asked: bool,
    /// Requests the daemon refused or let time out since the gap.
    pub(super) refusals: u8,
}

/// How many refused or timed-out requests a gap's repaint is asked for before the thread stops
/// waiting for it and applies the stream as it comes (a screen that may be wrong for a while
/// reads better than one that never moves again).
pub(super) const GAP_REPAINT_TRIES: u8 = 3;

/// Protocol 1.15 `CELLS` semantic mirror and accumulated fill delta owned by the worker.
pub(super) struct CellsMirrorState {
    /// The subscription is in `mode: "cells"` (protocol 1.15), fixed for the life of the session.
    pub(super) active: bool,
    pub(super) state: CellsState,
    pub(super) fill: PendingFillDelta,
    pub(super) changed: bool,
}

impl CellsMirrorState {
    pub(super) fn new(active: bool, theme: &Theme) -> Self {
        Self {
            active,
            state: CellsState::new(theme),
            fill: PendingFillDelta::default(),
            changed: false,
        }
    }

    pub(super) fn clear_on_leave_live(&mut self) {
        self.state.reset();
        self.fill.take();
        self.changed = false;
    }
}

/// Publish-gating, DECSET 2026 clear-hold, and post-resize repaint state for the worker.
#[derive(Default)]
pub(super) struct SyncHoldState {
    /// The terminal was shown again and its daemon is about to unsuspend it: the whole screen
    /// that follows is a boundary (handed over at once), as the one after a subscribe is.
    pub(super) unsuspend_screen_due: bool,
    pub(super) grow_repaint_due: Option<Instant>,
    pub(super) text_at_resize: usize,
    pub(super) output_since_resize_ask: bool,
    pub(super) uses_sync_frames: bool,
    pub(super) clear_awaits_frame: bool,
}

/// Scrollback viewport tracking owned by the worker.
#[derive(Default)]
pub(super) struct ScrollbackTrack {
    pub(super) viewing: bool,
    pub(super) pending_repaint: bool,
    pub(super) offset: u64,
    pub(super) max: u64,
    pub(super) offset_zeroed: bool,
}

impl ScrollbackTrack {
    pub(super) fn snapshot(&self) -> ScrollbackState {
        ScrollbackState {
            offset: self.offset,
            max: self.max.max(self.offset),
            viewing: self.viewing,
            at_bottom: self.offset == 0 && !self.viewing,
        }
    }

    pub(super) fn on_view_reply(&mut self, offset: u64, max: u64) {
        self.offset = offset;
        self.max = max.max(offset);
    }

    pub(super) fn flush_zeroed(&mut self) -> bool {
        if self.offset_zeroed {
            self.offset_zeroed = false;
            if self.offset != 0 {
                self.offset = 0;
                return true;
            }
        }
        false
    }

    pub(super) fn on_leave_live(&mut self) {
        self.viewing = false;
        self.pending_repaint = false;
        self.offset_zeroed = true;
    }
}

/// Daemon-reported terminal metadata, title, modes, bells, clipboard writes, and exit state.
pub(super) struct TerminalMetaState {
    pub(super) state_events_active: bool,
    pub(super) seen_cursor: Option<StateCursor>,
    pub(super) latest_state_event: Option<StateEvent>,
    pub(super) synthetic_ver: u64,
    pub(super) created_at: Option<u64>,
    pub(super) osc_title: String,
    pub(super) prev_vt_title: String,
    pub(super) pwd: Option<String>,
    pub(super) mouse_sgr: bool,
    pub(super) state_modes: Option<WireModes>,
    pub(super) bell_delta: u64,
    pub(super) pending_clipboard_writes: VecDeque<ClipboardWrite>,
    pub(super) exit_info: Option<ExitInfo>,
    pub(super) closed: bool,
    pub(super) last_error: Option<(String, String)>,
}

impl TerminalMetaState {
    pub(super) fn new(state_events_active: bool, created_at: Option<u64>) -> Self {
        Self {
            state_events_active,
            seen_cursor: None,
            latest_state_event: None,
            synthetic_ver: 0,
            created_at,
            osc_title: String::new(),
            prev_vt_title: String::new(),
            pwd: None,
            mouse_sgr: false,
            state_modes: None,
            bell_delta: 0,
            pending_clipboard_writes: VecDeque::new(),
            exit_info: None,
            closed: false,
            last_error: None,
        }
    }
}

/// Daemon link lifecycle, visibility, suspend handshaking, and deferred-resize tracking.
pub(super) struct LinkState {
    pub(super) conn_state: PanelConnState,
    pub(super) pending_live: Option<(String, u64)>,
    pub(super) panel_visible: bool,
    pub(super) current_suspended: bool,
    pub(super) awaiting_unsuspend_state: bool,
    pub(super) saw_unsuspended_state_while_hidden: bool,
    pub(super) deferred_unsuspend_resize: Option<(u16, u16, bool)>,
    pub(super) saw_state_this_conn: bool,
}

impl LinkState {
    pub(super) fn new(
        conn_state: PanelConnState,
        panel_visible: bool,
        current_suspended: bool,
    ) -> Self {
        Self {
            conn_state,
            pending_live: None,
            panel_visible,
            current_suspended,
            awaiting_unsuspend_state: false,
            saw_unsuspended_state_while_hidden: false,
            deferred_unsuspend_resize: None,
            saw_state_this_conn: false,
        }
    }
}
