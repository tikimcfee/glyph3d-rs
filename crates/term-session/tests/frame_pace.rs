//! Protocol 1.15 decoupled latest-wins mailbox, accumulating IO sliding-window `AckQueue`,
//! `Op::Suspend` visibility gating, and `set_pace_hz` tests against a scripted mock daemon
//! (sockets in short private `/tmp/g3d-cf-*` dirs).
//!
//! No sleeps and no wall-clock timing dependencies: every wait is on the hub's wake signal,
//! session counters, or frames read by the mock daemon.

#[path = "support/mock_hub.rs"]
mod mock_hub;

use mock_hub::*;
use std::sync::Arc;
use std::time::{Duration, Instant};
use term_session::{Role, SessionHub, SubscribeMode, TerminalSession, View};
use termd_client::cells::{cells_flags, encode_cells, CellsFrame, CellsHeader, WireCursorShape};
use termd_client::frame::{self, RepaintHead};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

struct Rig {
    _scratch: Scratch,
    mock: Mock,
    wake: Arc<Wake>,
    hub: SessionHub,
    session: TerminalSession,
    handle: u32,
    next_frame: u64,
    /// Total `FRAME_ACK` counts summed across all `FRAME_ACK` frames read by the mock daemon so far.
    acks_read: u64,
}

impl Rig {
    fn new(tag: &str, mode: SubscribeMode, pace_hz: Option<u16>) -> Self {
        let scratch = Scratch::new(tag);
        let pending = Mock::start(scratch.sock());
        let wake = Arc::new(Wake::default());
        let hub = hub_with(scratch.sock(), &wake, REQUEST_TIMEOUT, mode);
        let (mock, handles) = pending.connected();
        let session = hub
            .attach_with_role_and_pace("t1", Role::Attach, None, 0, pace_hz)
            .expect("attach t1");
        let handle = handles.recv_timeout(WAIT).unwrap();
        Self {
            _scratch: scratch,
            mock,
            wake,
            hub,
            session,
            handle,
            next_frame: 1,
            acks_read: 0,
        }
    }

    /// A cells terminal that shows "ready" on row 0 and has acked its initial `FULL`.
    fn cells(tag: &str) -> Self {
        let mut rig = Self::new(tag, SubscribeMode::Cells, None);
        rig.mock.state(rig.handle);
        rig.frame("ready");
        rig.shows("ready");
        rig.wait_wire_acks(1);
        rig
    }

    fn frame(&mut self, text: &str) {
        let f = frame_with(
            self.next_frame,
            self.next_frame,
            (80, 24),
            &[(0, text.into())],
        );
        self.send_frame(f);
    }

    fn send_frame(&mut self, f: CellsFrame) {
        self.next_frame = f.header.frame_id + 1;
        self.mock.send(&encode_cells(self.handle, &f).unwrap());
    }

    fn shows(&mut self, text: &str) {
        let session = &mut self.session;
        assert!(
            self.wake.wait_until(WAIT, || row0(session) == text),
            "the session never showed {text:?}: it shows {:?}",
            self.session.row_text(0)
        );
    }

    fn until(&self, what: &str, mut done: impl FnMut(&TerminalSession) -> bool) {
        let deadline = Instant::now() + WAIT;
        while !done(&self.session) {
            assert!(Instant::now() < deadline, "never: {what}");
            std::thread::yield_now();
        }
    }

    /// Drains `Sent::FrameAck` frames from the mock daemon until total acknowledged count reaches
    /// `want_total` (accumulating `add` across coalesced `FRAME_ACK(handle, add)` frames).
    fn wait_wire_acks(&mut self, want_total: u64) {
        let deadline = Instant::now() + WAIT;
        while self.acks_read < want_total {
            let rem = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or_else(|| {
                    panic!(
                        "timed out waiting for wire acks: read {}, wanted {want_total}",
                        self.acks_read
                    )
                });
            match self.mock.sent.recv_timeout(rem).expect("mock sent frame") {
                Sent::FrameAck(h, Some(add)) => {
                    assert_eq!(h, self.handle);
                    assert!(add >= 1);
                    self.acks_read += u64::from(add);
                }
                Sent::FrameAck(h, None) => panic!("malformed FRAME_ACK frame on handle {h}"),
                _ => {}
            }
        }
        assert_eq!(
            self.acks_read, want_total,
            "wire FRAME_ACK total exceeded expected count"
        );
    }
}

/// Latest-wins mailbox: multiple screen frames publish straight into `PublishedSlot` without
/// waiting for the consumer to present or even pump intermediate screens; a single `pump()`
/// observes the newest screen, and every live frame is acked on the IO sliding window.
#[test]
fn latest_wins_mailbox_overwrites_without_waiting_for_consumer() {
    let mut rig = Rig::cells("latest-wins");
    let pub0 = rig.session.stats().publishes;

    // Send 3 deltas without calling `pump()` or any present callback in between.
    rig.frame("two");
    rig.frame("three");
    rig.frame("four");

    // All 3 live deltas are decoded, published into the mailbox without waiting for `pump()`,
    // and acked immediately (initial 1 + 3 = 4).
    rig.until("all 4 frames decoded and published", |s| {
        s.stats().cells_frames == 4 && s.stats().publishes > pub0
    });
    rig.wait_wire_acks(4);
    assert_eq!(rig.session.stats().window_acks, 4);

    // One `pump()` observes the latest screen ("four") immediately.
    rig.shows("four");
}

/// What is not screen content (bell, clipboard, title, exit) publishes immediately even while
/// an active DEC 2026 synchronized update holds the screen back.
#[test]
fn what_is_not_screen_content_publishes_while_sync_hold_keeps_screen_back() {
    let mut rig = Rig::cells("meta-sync");

    let mut held = frame_with(2, 2, (80, 24), &[(0, "half".into())]);
    held.header.flags |= cells_flags::SYNC_ACTIVE;
    rig.send_frame(held);
    rig.until("sync frame decoded", |s| s.stats().cells_frames == 2);
    rig.wait_wire_acks(2);
    assert!(!rig.session.pump());
    assert_eq!(rig.session.row_text(0), "ready", "screen stays held");

    rig.mock
        .event(rig.handle, &serde_json::json!({"ev": "bell"}));
    let (wake, session) = (&rig.wake, &mut rig.session);
    let mut bells = 0;
    assert!(wake.wait_until(WAIT, || {
        session.pump();
        bells += session.take_bell();
        bells == 1
    }));
    assert_eq!(rig.session.row_text(0), "ready", "screen stays held");

    let generation = rig.session.screen().generation;
    rig.mock.event(
        rig.handle,
        &serde_json::json!({"ev": "clipboard", "selection": "c", "text": "copied"}),
    );
    let (wake, session) = (&rig.wake, &mut rig.session);
    let mut copied = None;
    assert!(wake.wait_until(WAIT, || {
        session.pump();
        copied = copied.take().or_else(|| session.take_clipboard_write());
        copied.is_some()
    }));
    assert_eq!(copied.unwrap().text, "copied");

    rig.mock.state_titled(rig.handle, 2, "a new title");
    let (wake, session) = (&rig.wake, &mut rig.session);
    assert!(wake.wait_until(WAIT, || {
        session.pump();
        session.title() == "a new title"
    }));
    assert_eq!(rig.session.row_text(0), "ready");
    assert_eq!(rig.session.screen().generation, generation);
    assert_eq!(rig.session.screen().title, "a new title");

    // Exit boundary flushes the last screen with it.
    rig.mock.event(
        rig.handle,
        &serde_json::json!({"ev": "exit", "code": 0, "seq": 2}),
    );
    let (wake, session) = (&rig.wake, &mut rig.session);
    assert!(wake.wait_until(WAIT, || {
        session.pump();
        session.exit_status().is_some()
    }));
    assert_eq!(rig.session.row_text(0), "half");
}

/// Accumulating IO `AckQueue` sends the exact total frame-ack count for every non-`VIEW` `CELLS`
/// frame (even when burst-decoded back-to-back or skipped during gap resync wait), and NEVER
/// acks `VIEW` frames.
#[test]
fn gap_wait_dropped_deltas_still_ack_and_view_frames_never_ack() {
    let mut rig = Rig::cells("ack-exact");

    // Send a VIEW frame: must NOT produce any wire FRAME_ACK.
    let mut page = frame_with(1, 1, (80, 24), &[(0, "history".into())]);
    page.header.flags = cells_flags::FULL | cells_flags::VIEW;
    page.header.cursor_flags =
        CellsHeader::pack_cursor_flags(false, false, false, WireCursorShape::Block, false);
    rig.send_frame(page);
    rig.shows("history");
    assert_eq!(rig.session.stats().window_acks, 1);

    // Return live with a FULL (frame_id=1 -> ack #2).
    let live = frame_with(1, 2, (80, 24), &[(0, "live".into())]);
    rig.send_frame(live);
    rig.shows("live");
    rig.wait_wire_acks(2);
    assert_eq!(rig.session.stats().window_acks, 2);

    // Now inject a frame_id gap (5, 6, 7): CellsState requests repaint on 5 and drops 5, 6, 7
    // while awaiting resync FULL. ALL THREE non-VIEW deltas MUST still be acked so the daemon's
    // sliding window never leaks!
    for id in [5u64, 6, 7] {
        let gap_delta = frame_with(id, id, (80, 24), &[(0, format!("gap-{id}"))]);
        rig.send_frame(gap_delta);
    }
    rig.until("gap deltas processed", |s| s.stats().cells_frames == 6);
    rig.wait_wire_acks(5);
    assert_eq!(rig.session.stats().window_acks, 5);
    assert_eq!(
        rig.session.row_text(0),
        "live",
        "dropped gap deltas must not corrupt screen"
    );

    // Resync FULL recovers the screen and acks #6.
    let resync = frame_with(1, 10, (80, 24), &[(0, "resynced".into())]);
    rig.send_frame(resync);
    rig.shows("resynced");
    rig.wait_wire_acks(6);
    assert_eq!(rig.session.stats().window_acks, 6);
}

/// `set_visible(false)` sends `Op::Suspend { handle, suspended: true }` and keeps the published
/// screen frozen; `set_visible(true)` sends `Op::Suspend { handle, suspended: false }` and
/// delivers the daemon's unsuspend `FULL` immediately.
#[test]
fn visibility_suspends_via_op_suspend_and_unsuspend_delivers_fresh_full() {
    let mut rig = Rig::cells("vis-suspend");

    rig.session.set_visible(false);
    let susp = loop {
        if let Sent::Suspend(h, all, suspended) =
            rig.mock.sent.recv_timeout(WAIT).expect("suspend req")
        {
            break (h, all, suspended);
        }
    };
    assert_eq!(susp, (Some(rig.handle), None, true));

    // Any in-flight frame received while hidden is still IO-acked (so the window stays clean)
    // and never mutates the published screen until visible again.
    rig.frame("in-flight");
    rig.until("in-flight frame received", |s| s.stats().cells_frames == 2);
    rig.wait_wire_acks(2);
    assert!(!rig.session.pump());
    assert_eq!(rig.session.row_text(0), "ready");

    rig.session.set_visible(true);
    let unsusp = loop {
        if let Sent::Suspend(h, all, suspended) =
            rig.mock.sent.recv_timeout(WAIT).expect("unsuspend req")
        {
            break (h, all, suspended);
        }
    };
    assert_eq!(unsusp, (Some(rig.handle), None, false));

    rig.mock.state_titled(rig.handle, 2, "t");
    let fresh = frame_with(1, 9, (80, 24), &[(0, "fresh".into())]);
    rig.send_frame(fresh);
    rig.shows("fresh");
    rig.wait_wire_acks(3);
}

/// Initial `pace_hz` override on attach and runtime `set_pace_hz` send `Op::SetPace` and clamp
/// out-of-range values to `1..=1000` Hz.
#[test]
fn attach_pace_hz_and_set_pace_hz_send_op_set_pace_and_clamp() {
    let rig = Rig::new("set-pace", SubscribeMode::Cells, Some(120));
    assert_eq!(rig.session.pace_hz(), 120);
    assert_eq!(rig.session.stats().pace_hz, 120);

    rig.session.set_pace_hz(240);
    assert_eq!(rig.session.pace_hz(), 240);
    let got = loop {
        if let Sent::SetPace(h, all, hz) = rig.mock.sent.recv_timeout(WAIT).expect("set_pace 240") {
            break (h, all, hz);
        }
    };
    assert_eq!(got, (Some(rig.handle), None, 240));

    // Out-of-range values clamp cleanly to 1..=1000.
    rig.session.set_pace_hz(0);
    assert_eq!(rig.session.pace_hz(), 1);
    let got_min = loop {
        if let Sent::SetPace(h, all, hz) = rig.mock.sent.recv_timeout(WAIT).expect("set_pace 1") {
            break (h, all, hz);
        }
    };
    assert_eq!(got_min, (Some(rig.handle), None, 1));

    rig.session.set_pace_hz(5000);
    assert_eq!(rig.session.pace_hz(), 1000);
    let got_max = loop {
        if let Sent::SetPace(h, all, hz) = rig.mock.sent.recv_timeout(WAIT).expect("set_pace 1000")
        {
            break (h, all, hz);
        }
    };
    assert_eq!(got_max, (Some(rig.handle), None, 1000));
}

/// A raw subscription publishes latest-wins without sending any `FRAME_ACK` frames or `SetPace`.
#[test]
fn raw_session_never_sends_frame_ack() {
    let mut rig = Rig::new("raw-no-ack", SubscribeMode::Raw, None);
    assert_eq!(rig.session.pace_hz(), 0);
    rig.mock.state(rig.handle);
    let head = RepaintHead {
        seq: 4,
        cols: 80,
        rows: 24,
        flags: 0,
    };
    rig.mock
        .send(&frame::encode_repaint(rig.handle, head, b"raw one"));
    rig.shows("raw one");

    for (seq, text) in [(10, "more"), (17, "tail one"), (27, "tail two")] {
        rig.mock.send(&frame::encode_output(
            rig.handle,
            seq,
            format!("\r\n{text}").as_bytes(),
        ));
    }
    let (wake, session) = (&rig.wake, &mut rig.session);
    assert!(wake.wait_until(WAIT, || {
        session.pump();
        (0..24).any(|row| session.row_text(row) == "tail two")
    }));
    rig.session.set_pace_hz(120);
    assert_eq!(rig.session.pace_hz(), 0);
    assert_eq!(rig.session.stats().window_acks, 0);
    assert!(rig.mock.sent.try_recv().is_err());
    let _ = rig.hub.stop();
}

/// Back from scrollback: the whole live screen that follows the daemon's reply publishes at once,
/// and `at_bottom` flips back to `true` only once that live screen arrives.
#[test]
fn the_screen_that_returns_from_scrollback_publishes_immediately() {
    let mut rig = Rig::cells("view-live");
    let mut page = frame_with(1, 1, (80, 24), &[(0, "old lines".into())]);
    page.header.flags = cells_flags::FULL | cells_flags::VIEW;
    page.header.cursor_flags =
        CellsHeader::pack_cursor_flags(false, false, false, WireCursorShape::Block, false);
    rig.send_frame(page);
    rig.shows("old lines");
    assert!(rig.session.scrollback().viewing);
    assert_eq!(rig.session.stats().window_acks, 1, "VIEW must not ack");

    let reply = rig.session.view(View::Live).expect("the view request");
    assert_eq!((reply.offset, reply.max), (0, 10));
    assert_eq!(rig.session.scrollback().max, 10);
    assert!(
        rig.session.scrollback().viewing && !rig.session.scrollback().at_bottom,
        "the page is still what is shown: not at the bottom yet"
    );
    let (wake, session) = (&rig.wake, &mut rig.session);
    let mut told = false;
    assert!(wake.wait_until(WAIT, || {
        told |= session.pump();
        told
    }));
    assert!(rig.session.scrollback().viewing && !rig.session.scrollback().at_bottom);
    assert_eq!(rig.session.row_text(0), "old lines");

    let live = frame_with(1, 7, (80, 24), &[(0, "live again".into())]);
    rig.send_frame(live);
    rig.shows("live again");
    assert!(!rig.session.scrollback().viewing);
    assert!(rig.session.scrollback().at_bottom);
    rig.wait_wire_acks(2);
}
