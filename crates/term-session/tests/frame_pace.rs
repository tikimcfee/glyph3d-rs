//! When a session hands its screen over, and when it grants the daemon the next one, against a
//! scripted mock daemon (sockets in short private `/tmp/g3d-cf-*` dirs).
//!
//! A screen is handed to the consumer only when the consumer has room for one, and it has room
//! again when it has used the last: a host by presenting a frame that drew it
//! (`PublishPace::Frames`, `TerminalSession::frame_presented`), a consumer with no frame loop
//! by taking it (`PublishPace::Taken`). What is not screen content never waits for that. On a
//! cells subscription the daemon is granted its next screen frame (`CREDIT`) when the client has
//! shown what it was sent: one screen crosses the socket for each one shown.
//!
//! (That the host is woken once for news it has not taken is a unit test of the worker,
//! where no second thread makes "has not taken yet" a race:
//! `the_consumer_is_woken_for_the_first_news_it_has_not_taken`.)
//!
//! No sleeps and no clock in any rule here. A wait is for a state the session reports
//! (`waiting_for_frame`, its counters, what `pump` shows) or for a frame the mock daemon read,
//! with a deadline that only a failure reaches. "Nothing was sent" is read after a marker: an
//! `INPUT` frame the session sends through the same queue as its grants, which go out ahead
//! of what is queued, so a grant made before the marker was read by the daemon before it.

#[path = "support/mock_hub.rs"]
mod mock_hub;

use mock_hub::*;
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};
use term_session::{PublishPace, Role, SessionHub, SubscribeMode, TerminalSession};
use termd_client::cells::{cells_flags, encode_cells, CellsFrame};
use termd_client::frame::{self, RepaintHead};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// One terminal of a hub paced by `pace`, on a mock daemon, with nothing sent to it yet.
struct Rig {
    _scratch: Scratch,
    mock: Mock,
    wake: Arc<Wake>,
    hub: SessionHub,
    session: TerminalSession,
    handle: u32,
    next_frame: u64,
    marker: u8,
}

impl Rig {
    fn new(tag: &str, mode: SubscribeMode, pace: PublishPace) -> Self {
        let scratch = Scratch::new(tag);
        let pending = Mock::start(scratch.sock());
        let wake = Arc::new(Wake::default());
        let hub = hub_with(scratch.sock(), &wake, REQUEST_TIMEOUT, mode, pace);
        let (mock, handles) = pending.connected();
        let session = hub
            .attach_with_role("t1", Role::Attach, None, 0)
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
            marker: 0,
        }
    }

    /// A cells terminal that shows "ready": its first screen was handed over and taken, and
    /// not yet said to be used.
    fn cells(tag: &str, pace: PublishPace) -> Self {
        let mut rig = Self::new(tag, SubscribeMode::Cells, pace);
        rig.mock.state(rig.handle);
        rig.frame("ready");
        rig.shows("ready");
        rig
    }

    /// The daemon sends a screen frame whose first row is `text` (the first one sent is a
    /// `FULL`, the rest are deltas).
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

    /// Waits until taking the session's news shows `text` on the first row.
    fn shows(&mut self, text: &str) {
        let session = &mut self.session;
        assert!(
            self.wake.wait_until(WAIT, || row0(session) == text),
            "the session never showed {text:?}: it shows {:?}",
            self.session.row_text(0)
        );
    }

    /// Spins (no wake is owed for what this waits for) until `done`, or fails at the deadline.
    fn until(&self, what: &str, mut done: impl FnMut(&TerminalSession) -> bool) {
        let deadline = Instant::now() + WAIT;
        while !done(&self.session) {
            assert!(Instant::now() < deadline, "never: {what}");
            std::thread::yield_now();
        }
    }

    /// Waits until the session's thread is parked for the consumer to use the screen that is
    /// out. Only where it was not parked before: after a presented frame, or a first screen.
    fn parked(&self) {
        self.until(
            "parked for the consumer",
            TerminalSession::waiting_for_frame,
        );
    }

    /// The daemon sends a frame while the screen that is out has not been used. Returns once
    /// the session's thread has taken the frame in and is parked with a screen it may not
    /// hand over (its count of such waits moved: being parked alone would not say that this
    /// frame was looked at).
    fn frame_that_waits(&mut self, text: &str) {
        let waits = self.session.stats().room_waits;
        self.frame(text);
        self.until("a screen waits for room", |s| s.stats().room_waits > waits);
    }

    /// What the daemon read from the session before a marker sent now: the grants made up to
    /// here, in order.
    fn granted(&mut self) -> Vec<u32> {
        self.marker += 1;
        self.session.send_input(vec![b'#', self.marker]);
        grants_before_marker(&self.mock.sent, self.handle, self.marker)
    }

    /// Waits for the next thing the daemon reads from the session, which must be one grant.
    fn next_is_a_grant(&self) {
        assert_eq!(
            self.mock.sent.recv_timeout(WAIT).expect("a grant"),
            Sent::Credit(self.handle, Some(1))
        );
    }
}

fn grants_before_marker(sent: &Receiver<Sent>, handle: u32, marker: u8) -> Vec<u32> {
    let mut grants = Vec::new();
    loop {
        match sent.recv_timeout(WAIT).expect("the marker") {
            Sent::Credit(h, add) => {
                assert_eq!(add, Some(1), "a grant is for one frame");
                grants.push(h);
            }
            Sent::Input(h, bytes) => {
                assert_eq!((h, bytes), (handle, vec![b'#', marker]));
                return grants;
            }
        }
    }
}

/// A host that presents frames gets one screen for each frame that showed the last one: output
/// that arrives meanwhile waits, however much of it and for however long, and is handed over as
/// one screen the moment the host says the last was presented.
#[test]
fn a_host_that_presents_frames_gets_one_screen_for_each_one_it_shows() {
    let mut rig = Rig::cells("frames", PublishPace::Frames);
    let handed_over = rig.session.stats().publishes;

    rig.frame_that_waits("two");
    rig.frame_that_waits("three");
    assert!(!rig.session.pump(), "nothing is handed over meanwhile");
    assert_eq!(rig.session.row_text(0), "ready");
    assert_eq!(rig.session.stats().publishes, handed_over);

    rig.session.frame_presented();
    rig.shows("three");
    assert_eq!(
        rig.session.stats().publishes,
        handed_over + 1,
        "both frames came as one screen"
    );

    // And again from there: taking the screen is not using it.
    rig.frame_that_waits("four");
    assert!(!rig.session.pump());
    assert_eq!(rig.session.row_text(0), "three");
    rig.session.frame_presented();
    rig.shows("four");
}

/// A consumer with no frame loop has used a screen by taking it.
#[test]
fn a_consumer_with_no_frames_gets_the_next_screen_by_taking_the_last() {
    let mut rig = Rig::cells("taken", PublishPace::Taken);
    for text in ["two", "three", "four"] {
        rig.frame(text);
        rig.shows(text);
    }
    assert!(!rig.session.waiting_for_frame());
}

/// A bell, and the end of the program, reach the host while a screen waits for room. The bell
/// leaves the screen where it is; the end brings the last screen with it.
#[test]
fn what_is_not_screen_content_does_not_wait_for_room() {
    let mut rig = Rig::cells("meta", PublishPace::Frames);
    rig.frame_that_waits("two");

    rig.mock
        .event(rig.handle, &serde_json::json!({"ev": "bell"}));
    let (wake, session) = (&rig.wake, &mut rig.session);
    let mut bells = 0;
    assert!(
        wake.wait_until(WAIT, || {
            session.pump();
            bells += session.take_bell();
            bells == 1
        }),
        "the bell waited for the screen"
    );
    assert_eq!(rig.session.row_text(0), "ready", "the screen stayed");
    assert!(rig.session.waiting_for_frame());

    rig.mock.event(
        rig.handle,
        &serde_json::json!({"ev": "exit", "code": 0, "seq": 2}),
    );
    let (wake, session) = (&rig.wake, &mut rig.session);
    assert!(
        wake.wait_until(WAIT, || {
            session.pump();
            session.exit_status().is_some()
        }),
        "the exit waited for room"
    );
    assert_eq!(rig.session.row_text(0), "two", "with the last screen");
}

/// The daemon is granted its next screen frame when the screen made of the last was shown:
/// not when the frame was taken in, not when its screen was handed over or taken.
#[test]
fn the_daemon_is_granted_a_frame_when_the_last_was_shown() {
    let mut rig = Rig::cells("credit", PublishPace::Frames);
    rig.parked();
    assert_eq!(rig.granted(), [] as [u32; 0], "taken is not shown");

    rig.session.frame_presented();
    rig.next_is_a_grant();
    // One grant for it, and presenting again with nothing owed grants nothing.
    rig.session.frame_presented();
    assert_eq!(rig.granted(), [] as [u32; 0]);

    // A frame arrives while the screen of another is still out (a daemon sends a whole screen
    // without waiting for a grant when it must: after a resize, a repaint, a resync). The
    // grant goes when the screen that waited has been shown too, not when the first has: the
    // daemon is told "send" only when nothing it sent is still to be shown.
    rig.frame("two");
    rig.shows("two");
    rig.frame_that_waits("three");
    assert_eq!(
        rig.granted(),
        [] as [u32; 0],
        "a screen waiting for room asks for nothing"
    );
    rig.session.frame_presented();
    rig.shows("three");
    rig.parked();
    assert_eq!(rig.granted(), [] as [u32; 0], "a screen was still waiting");
    rig.session.frame_presented();
    rig.next_is_a_grant();
    assert_eq!(
        rig.granted(),
        [] as [u32; 0],
        "one grant for the two frames"
    );
    let stats = rig.session.stats();
    assert_eq!((stats.cells_frames, stats.grants), (3, 2));
}

/// A consumer with no frame loop grants by taking.
#[test]
fn a_consumer_with_no_frames_grants_by_taking() {
    let mut rig = Rig::cells("credit-taken", PublishPace::Taken);
    // `cells` took "ready" already.
    rig.next_is_a_grant();
    rig.frame("two");
    rig.shows("two");
    rig.next_is_a_grant();
    assert_eq!(rig.granted(), [] as [u32; 0]);
}

/// A terminal that is not shown gets no frame that would say its screen was used, and a held
/// screen has to see what follows to know when the hold is over: both grant at once.
#[test]
fn a_frame_that_is_not_handed_over_now_is_granted_at_once() {
    // Held: a frame inside a synchronized update (the daemon sends one only when it must).
    let mut rig = Rig::cells("credit-held", PublishPace::Frames);
    rig.session.frame_presented();
    rig.next_is_a_grant();
    let mut held = frame_with(2, 2, (80, 24), &[(0, "half".into())]);
    held.header.flags |= cells_flags::SYNC_ACTIVE;
    rig.send_frame(held);
    rig.next_is_a_grant();
    assert_eq!(rig.session.row_text(0), "ready", "and the screen is held");
    assert!(!rig.session.waiting_for_frame());
    drop(rig);

    // Not shown. Its screen is out and was never said to be used, and no frame will say so
    // now: hiding it grants at once, and so does a frame that arrives while it is hidden.
    let mut rig = Rig::cells("credit-hidden", PublishPace::Frames);
    rig.parked();
    assert_eq!(rig.granted(), [] as [u32; 0]);
    rig.session.set_visible(false);
    rig.next_is_a_grant();
    rig.frame("unseen");
    rig.next_is_a_grant();
    assert!(!rig.session.pump(), "no screen is handed over for it");
    assert_eq!(rig.session.row_text(0), "ready");
}

/// A raw subscription has no grants: its screens are paced by room alone. (That the answer to
/// a request for scrollback owes none either is a unit test of the worker, where "none was
/// sent" does not race with the worker's next turn:
/// `a_grant_is_owed_for_a_screen_frame_and_not_for_a_view_reply`.)
#[test]
fn a_raw_session_is_paced_by_room_and_never_grants() {
    let mut rig = Rig::new("credit-raw", SubscribeMode::Raw, PublishPace::Frames);
    rig.mock.state(rig.handle);
    let repaint = |rig: &Rig, seq: u64, text: &str| {
        let head = RepaintHead {
            seq,
            cols: 80,
            rows: 24,
            flags: 0,
        };
        rig.mock
            .send(&frame::encode_repaint(rig.handle, head, text.as_bytes()));
    };
    repaint(&rig, 4, "raw one");
    rig.shows("raw one");
    // Output while the first screen is out: it waits for the frame, as a cells screen does.
    rig.mock
        .send(&frame::encode_output(rig.handle, 10, b"\r\nmore"));
    rig.until(
        "parked for the consumer",
        TerminalSession::waiting_for_frame,
    );
    assert!(!rig.session.pump());
    assert_eq!(rig.session.row_text(1), "");
    rig.session.frame_presented();
    let (wake, session) = (&rig.wake, &mut rig.session);
    assert!(wake.wait_until(WAIT, || {
        session.pump();
        session.row_text(1) == "more"
    }));
    rig.session.frame_presented();
    assert_eq!(rig.granted(), [] as [u32; 0]);
    let _ = rig.hub.stop();
}
