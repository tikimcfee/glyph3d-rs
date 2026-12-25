//! Shared session state types, fill-delta accumulator, clipboard queue, and atomic counters/flags.

use super::screen_sync::ping_pong_sync_screen;
#[cfg(doc)]
use super::TerminalSession;
use crate::conn::PanelConnState;
#[cfg(doc)]
use glyph_vt::Vt;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use term_cells::{Modes, Screen};
use termd_client::{OwnerInfo, Role, StateEvent, WriterInfo};

pub(super) fn epoch_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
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
    /// Times the session thread fell so far behind its stream that the hub dropped the unread
    /// screen content and the screen was asked for whole again.
    pub inbox_overflows: u64,
    /// Protocol 1.15 IO sliding-window acks sent to the daemon (`FRAME_ACK`, cells subscriptions
    /// only): total live non-`VIEW` `CELLS` frames acknowledged.
    pub window_acks: u64,
    /// Active leading-edge `pace_hz` configured for this session (`1..=1000` for `Mode::Cells`,
    /// `0` for `Mode::Raw`).
    pub pace_hz: u16,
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
    /// True when this fill included a whole-screen scrollback viewport repaint (entering, moving
    /// within, or returning from scrollback) rather than live in-place cell writes.
    pub scrollback_repaint: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct PendingFillDelta {
    pub(super) has_fill: bool,
    pub(super) delta: ScreenFillDelta,
}

impl PendingFillDelta {
    pub(super) fn capture_from_vt(&mut self, d: &glyph_vt::FillDelta, vt_errors: u64) {
        self.has_fill = true;
        self.delta.resized = d.resized;
        self.delta.scrolled_top = d.scrolled_top;
        self.delta.within_margins = d.within_margins();
        self.delta.vt_errors = vt_errors;
        self.delta.scrollback_repaint = false;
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

    pub(super) fn merge(&mut self, next: &ScreenFillDelta, cols: u16, rows: u16) {
        if !self.has_fill {
            self.has_fill = true;
            self.delta.resized = next.resized;
            self.delta.scrolled_top = next.scrolled_top;
            self.delta.within_margins = next.within_margins;
            self.delta.vt_errors = next.vt_errors;
            self.delta.scrollback_repaint = next.scrollback_repaint;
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
            self.delta.scrollback_repaint = false;
            self.delta.rewritten_cols.clear();
            return;
        }
        self.delta.scrollback_repaint |= next.scrollback_repaint;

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

    pub(super) fn take(&mut self) -> Option<ScreenFillDelta> {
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
pub(super) struct PublishedMeta {
    pub(super) state_cursor: Option<StateCursor>,
    pub(super) state_event: Option<StateEvent>,
    pub(super) created_at: Option<u64>,
    pub(super) osc_title: String,
    pub(super) pwd: Option<String>,
    pub(super) modes: Modes,
    pub(super) mouse_sgr: bool,
    pub(super) cursor_color: u32,
    pub(super) scrollback: ScrollbackState,
    pub(super) bell_total: u64,
    pub(super) role: Role,
    pub(super) owner: Option<OwnerInfo>,
    pub(super) last_writer: Option<WriterInfo>,
    pub(super) transient_own: bool,
    pub(super) cached_lease: Option<CachedLease>,
    pub(super) was_durable_owner: bool,
    pub(super) suspended: bool,
    pub(super) conn_state: PanelConnState,
    pub(super) exit: Option<ExitInfo>,
    pub(super) closed: bool,
    pub(super) last_error: Option<(String, String)>,
    pub(super) meta_gen: u64,
}

/// Upper bound on a single `OSC 52` clipboard write accepted from a terminal (1 MiB UTF-8).
pub const MAX_CLIPBOARD_WRITE_BYTES: usize = termd_client::MAX_CLIPBOARD_BYTES;
/// Maximum byte length accepted for an OSC 52 selection target string (e.g. `"c"`, `"p"`, `"cp"`).
const MAX_CLIPBOARD_SELECTION_BYTES: usize = 16;
/// Maximum queued unread `OSC 52` clipboard writes retained per session (oldest dropped first).
pub(crate) const MAX_PENDING_CLIPBOARD_WRITES: usize = 8;

/// One `OSC 52` clipboard write emitted by a terminal (`Raw` `VtEvent::ClipboardWrite` or
/// `Cells` `Event::Clipboard`).
///
/// `selection` names the OSC 52 target (`"c"` clipboard, `"p"` primary, etc.). An empty `text`
/// represents an explicit `OSC 52 ; <sel> ; ST` clear.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardWrite {
    pub selection: String,
    pub text: String,
}

/// Push a bounded `OSC 52` clipboard write onto `queue`, dropping invalid selections or oversized
/// payloads (`> MAX_CLIPBOARD_WRITE_BYTES`) and evicting the oldest entry if the queue is full.
pub(crate) fn push_clipboard_write(
    queue: &mut VecDeque<ClipboardWrite>,
    selection: String,
    text: String,
) -> bool {
    if text.len() > MAX_CLIPBOARD_WRITE_BYTES || selection.len() > MAX_CLIPBOARD_SELECTION_BYTES {
        return false;
    }
    if !selection.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return false;
    }
    let selection = if selection.is_empty() {
        "c".to_owned()
    } else {
        selection
    };
    while queue.len() >= MAX_PENDING_CLIPBOARD_WRITES {
        queue.pop_front();
    }
    queue.push_back(ClipboardWrite { selection, text });
    true
}

pub(super) struct PublishedSlot {
    pub(super) screen: Screen,
    pub(super) meta: PublishedMeta,
    pub(super) pending_delta: PendingFillDelta,
    pub(super) pending_notices: Vec<String>,
    pub(super) pending_take_refusals: Vec<TakeRefusal>,
    pub(super) pending_clipboard_writes: VecDeque<ClipboardWrite>,
}

/// Lock-free telemetry and pacing counters shared between `SessionWorker`, `TerminalSession`,
/// and the hub's async IO worker.
pub(crate) struct SessionCounters {
    pub(super) bytes_parsed: AtomicU64,
    pub(super) published_bytes: AtomicU64,
    pub(super) publishes: AtomicU64,
    pub(super) resizes_sent: AtomicU64,
    pub(super) repaints_sent: AtomicU64,
    pub(super) vt_errors: AtomicU64,
    pub(super) cells_frames: AtomicU64,
    pub(super) cells_wire_bytes: AtomicU64,
    pub(crate) inbox_overflows: AtomicU64,
    pub(super) window_acks: AtomicU64,
    pub(super) pace_hz: AtomicU16,
}

impl SessionCounters {
    pub(super) fn new(pace_hz: u16) -> Self {
        Self {
            bytes_parsed: AtomicU64::new(0),
            published_bytes: AtomicU64::new(0),
            publishes: AtomicU64::new(0),
            resizes_sent: AtomicU64::new(0),
            repaints_sent: AtomicU64::new(0),
            vt_errors: AtomicU64::new(0),
            cells_frames: AtomicU64::new(0),
            cells_wire_bytes: AtomicU64::new(0),
            inbox_overflows: AtomicU64::new(0),
            window_acks: AtomicU64::new(0),
            pace_hz: AtomicU16::new(pace_hz),
        }
    }

    pub(super) fn snapshot(&self) -> SessionStats {
        SessionStats {
            bytes_parsed: self.bytes_parsed.load(Ordering::Relaxed),
            published_bytes: self.published_bytes.load(Ordering::Acquire),
            publishes: self.publishes.load(Ordering::Relaxed),
            resizes_sent: self.resizes_sent.load(Ordering::Relaxed),
            repaints_sent: self.repaints_sent.load(Ordering::Relaxed),
            vt_errors: self.vt_errors.load(Ordering::Relaxed),
            cells_frames: self.cells_frames.load(Ordering::Relaxed),
            cells_wire_bytes: self.cells_wire_bytes.load(Ordering::Relaxed),
            inbox_overflows: self.inbox_overflows.load(Ordering::Relaxed),
            window_acks: self.window_acks.load(Ordering::Relaxed),
            pace_hz: self.pace_hz.load(Ordering::Acquire),
        }
    }
}

/// Lock-free coordination flags shared between the UI handle, `SessionWorker`, and async IO.
pub(crate) struct SessionFlags {
    pub(super) resize_asked: AtomicBool,
    pub(super) pending_live: AtomicBool,
    pub(super) panel_visible: AtomicBool,
    pub(super) awaiting_unsuspend_state: AtomicBool,
    /// The caller asked for this session's transient lease itself (`take` with `transient`,
    /// not a recall) and alone lets it go (`release`). Until it
    /// does, the session leaves that lease alone: no release when the panel or window is
    /// hidden, and no recall after a reconnect (the caller asks again if it still wants it).
    pub(super) caller_lease: AtomicBool,
}

impl SessionFlags {
    pub(super) fn new(panel_visible: bool) -> Self {
        Self {
            resize_asked: AtomicBool::new(false),
            pending_live: AtomicBool::new(false),
            panel_visible: AtomicBool::new(panel_visible),
            awaiting_unsuspend_state: AtomicBool::new(false),
            caller_lease: AtomicBool::new(false),
        }
    }
}

pub(crate) struct SessionShared {
    pub(super) published: Mutex<PublishedSlot>,
    pub(super) has_news: AtomicBool,
    pub(super) counters: SessionCounters,
    pub(super) flags: SessionFlags,
}

/// Ping-ponged `Arc<Screen>` front/back buffers (sharing the same `screen_id`) so callers
/// can hold `Arc::clone(session.screen_arc())` while `pump()` updates only dirty rows into
/// the unshared back buffer with zero full-grid clones.
pub(super) struct ScreenBuffers {
    front: Arc<Screen>,
    back: Arc<Screen>,
}

impl ScreenBuffers {
    pub(super) fn new(initial: &Screen) -> Self {
        Self {
            front: Arc::new(initial.clone()),
            back: Arc::new(initial.clone()),
        }
    }

    pub(super) fn front(&self) -> &Screen {
        &self.front
    }

    pub(super) fn front_arc(&self) -> &Arc<Screen> {
        &self.front
    }

    pub(super) fn sync_from(&mut self, published: &Screen, modes: Modes, title: &str) -> bool {
        ping_pong_sync_screen(published, modes, title, &mut self.front, &mut self.back)
    }
}

/// UI-thread buffers of notices, refusals, fill deltas, and `OSC 52` clipboard writes drained
/// out of [`PublishedSlot`] during [`TerminalSession::pump`].
#[derive(Default)]
pub(super) struct PumpedEvents {
    fill_delta: Option<ScreenFillDelta>,
    notices: Vec<String>,
    take_refusals: Vec<TakeRefusal>,
    clipboard_writes: VecDeque<ClipboardWrite>,
}

impl PumpedEvents {
    pub(super) fn extend_clipboard_from(&mut self, pending: &mut VecDeque<ClipboardWrite>) -> bool {
        let has_clipboard = !pending.is_empty();
        if has_clipboard {
            self.clipboard_writes.extend(pending.drain(..));
        }
        has_clipboard
    }

    pub(super) fn ingest(
        &mut self,
        fill_delta: Option<ScreenFillDelta>,
        notices: Vec<String>,
        refusals: Vec<TakeRefusal>,
        cols: u16,
        rows: u16,
    ) -> bool {
        let has_notices = !notices.is_empty();
        if has_notices {
            self.notices.extend(notices);
        }
        let has_refusals = !refusals.is_empty();
        if has_refusals {
            self.take_refusals.extend(refusals);
        }
        let has_fill_delta = fill_delta.is_some();
        if let Some(next) = fill_delta {
            match &mut self.fill_delta {
                Some(existing) => {
                    let mut acc = PendingFillDelta {
                        has_fill: true,
                        delta: std::mem::take(existing),
                    };
                    acc.merge(&next, cols, rows);
                    *existing = acc.delta;
                }
                None => self.fill_delta = Some(next),
            }
        }
        has_notices || has_refusals || has_fill_delta
    }

    pub(super) fn take_fill_delta(&mut self) -> Option<ScreenFillDelta> {
        self.fill_delta.take()
    }

    pub(super) fn take_notices(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notices)
    }

    pub(super) fn take_refusals(&mut self) -> Vec<TakeRefusal> {
        std::mem::take(&mut self.take_refusals)
    }

    pub(super) fn take_clipboard_write(&mut self) -> Option<ClipboardWrite> {
        self.clipboard_writes.pop_front()
    }
}
