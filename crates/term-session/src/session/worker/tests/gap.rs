//! Unit tests for worker inbox-gap resync, backlog overflow, and thinned-state ordering.

use super::{live_worker, raw_output, raw_repaint, row0};
use crate::inbox::WorkerControl;
use crate::session::tests::dummy_shared;
use crate::session::worker::state::GAP_REPAINT_TRIES;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use termd_client::{Event, Role, StateEvent};

#[test]
fn a_raw_session_with_a_gap_feeds_nothing_until_a_whole_screen() {
    let shared = dummy_shared();
    let mut worker = live_worker(&shared, Role::Attach);
    worker.on_event(raw_output("before"));
    assert_eq!(row0(&mut worker), "before");

    // The hub dropped part of the stream: what still arrives of it follows a gap.
    worker.on_gap();
    assert_eq!(shared.counters.inbox_overflows.load(Ordering::Relaxed), 1);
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
    worker.cells.active = true;
    worker.on_gap();
    assert!(worker.cells.state.awaiting_resync);
    assert_eq!(worker.cells.state.last_frame_id, None);
    assert!(worker.gap.wanted);

    // A refused request is the gap's to ask again: the mirror stays latched, so the next
    // delta is dropped quietly instead of asking a second time.
    let mut controls = Vec::new();
    worker.ask_for_owed_screen();
    worker.inbox.push_control(WorkerControl::RepaintFailed);
    worker.drain_controls(&mut controls);
    assert!(worker.gap.wanted && !worker.gap.asked);
    assert!(
        worker.cells.state.awaiting_resync,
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
        !worker.cells.state.awaiting_resync,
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
    assert!(worker.link.pending_live.is_some() && !worker.link.conn_state.is_live());
    assert!(
        worker.gap.wanted && worker.gap.asked,
        "the session waits for a whole screen nobody was asked for"
    );

    worker.on_event(raw_repaint("whole"));
    assert!(worker.link.conn_state.is_live() && !worker.gap.wanted);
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
    assert_eq!(shared.counters.inbox_overflows.load(Ordering::Relaxed), 1);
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
