//! Unit tests for worker publication, window acks, clear holds, clipboard queuing, and
//! working/published screen generation alignment.

use super::{cells_payload, live_worker};
use crate::coalesce::PublishDecision;
use crate::conn::PanelConnState;
use crate::screen_text;
use crate::session::screen_sync::{
    cell_modes_to_wire_modes, release_clear_hold_on_safety_timeout, sync_screen_into,
};
use crate::session::tests::dummy_shared;
use crate::session::types::ClipboardWrite;
use crate::session::worker::SessionWorker;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use term_cells::Screen;
use termd_client::{Event, Modes as WireModes, Role};

#[test]
fn status_scrollback_update_preserves_unread_worker_meta_gen() {
    let shared = dummy_shared();
    let seen_meta_gen = shared.published.lock().unwrap().meta.meta_gen;
    {
        let mut slot = shared.published.lock().unwrap();
        slot.meta.role = Role::Attach;
        slot.meta.meta_gen += 1;
    }
    // A scrollback reply published by the worker advances `max` without clobbering unread
    // worker `meta_gen` changes.
    let mut worker = live_worker(&shared, Role::Attach);
    worker.scrollback.max = 42;
    worker.meta_dirty = true;
    worker.publish(false, false, true);
    let slot = shared.published.lock().unwrap();
    assert_eq!(slot.meta.scrollback.max, 42);
    assert_eq!(slot.meta.role, Role::Attach);
    assert!(slot.meta.meta_gen > seen_meta_gen);
}

#[test]
fn publish_advances_published_bytes_after_screen_publish() {
    let shared = dummy_shared();
    let mut worker = live_worker(&shared, Role::Own);

    // Feeding bytes into `Vt` and advancing `bytes_parsed` must NOT advance `published_bytes`
    // while the coalescer has not published yet (or while the panel is hidden).
    worker.vt.feed(b"hello");
    shared.counters.bytes_parsed.fetch_add(5, Ordering::Relaxed);
    assert_eq!(shared.counters.published_bytes.load(Ordering::Acquire), 0);
    worker.link.panel_visible = false;
    worker.publish(false, false, true);
    assert_eq!(
        shared.counters.published_bytes.load(Ordering::Acquire),
        0,
        "hidden publish must not advance published_bytes before the screen is published"
    );

    // Once published visibly, `published_bytes` catches up with `has_news` and the updated
    // screen already visible in the published slot.
    let woke = Arc::new(AtomicBool::new(false));
    let woke_cb = Arc::clone(&woke);
    worker.wake = Arc::new(move || woke_cb.store(true, Ordering::Release));
    worker.link.panel_visible = true;
    // The consumer took what the hidden publish left (its state), as `pump` does.
    shared.has_news.store(false, Ordering::Release);
    worker.publish(false, false, true);
    assert_eq!(shared.counters.published_bytes.load(Ordering::Acquire), 5);
    assert!(shared.has_news.load(Ordering::Acquire));
    assert!(woke.load(Ordering::Acquire));
    let slot = shared.published.lock().unwrap();
    assert_eq!(slot.screen.row(0)[0].content, u32::from('h'));
}

/// The consumer is woken for the first news it has not taken, and not again until it has
/// taken it: what is published meanwhile is in the slot when it looks.
#[test]
fn the_consumer_is_woken_for_the_first_news_it_has_not_taken() {
    let shared = dummy_shared();
    let mut worker = live_worker(&shared, Role::Own);
    let woken = Arc::new(std::sync::atomic::AtomicU64::new(0));
    worker.wake = {
        let woken = Arc::clone(&woken);
        Arc::new(move || {
            woken.fetch_add(1, Ordering::SeqCst);
        })
    };
    let ring = |worker: &mut SessionWorker| {
        worker.meta.bell_delta += 1;
        worker.publish(false, false, false);
        woken.load(Ordering::SeqCst)
    };

    assert_eq!(ring(&mut worker), 1);
    assert_eq!(ring(&mut worker), 1, "the first has not been taken");
    assert_eq!(ring(&mut worker), 1);
    assert_eq!(shared.counters.publishes.load(Ordering::Relaxed), 3);
    assert_eq!(shared.published.lock().unwrap().meta.bell_total, 3);

    // The consumer takes the news, as `TerminalSession::pump` does.
    assert!(shared.has_news.swap(false, Ordering::AcqRel));
    assert_eq!(ring(&mut worker), 2, "taken: the next is news again");
    assert_eq!(ring(&mut worker), 2);

    // A publication that changes nothing is not news and wakes nobody.
    assert!(shared.has_news.swap(false, Ordering::AcqRel));
    worker.publish(false, false, false);
    assert_eq!(woken.load(Ordering::SeqCst), 2);
    assert!(!shared.has_news.load(Ordering::Acquire));
}

/// A publication without a screen (e.g. metadata arriving while the screen is held) hands
/// over what is not screen content and leaves the published screen exactly as it is: its
/// rows, its generation, and the modes it carries. The modes go in the metadata, where the
/// reader takes them from.
#[test]
fn a_publication_without_a_screen_leaves_the_published_screen_as_it_is() {
    let shared = dummy_shared();
    let mut worker = live_worker(&shared, Role::Own);
    worker.vt.feed(b"first");
    worker.publish(false, true, true);
    let before = shared.published.lock().unwrap().screen.clone();
    assert_eq!(before.row(0)[0].content, u32::from('f'));
    assert!(!before.modes.bracketed_paste);

    // More output, a bell, and the terminal's state says bracketed paste is on.
    worker.vt.feed(b"\r\nsecond");
    worker.meta.bell_delta += 1;
    worker.meta.state_modes = Some(WireModes {
        bracketed_paste: true,
        ..cell_modes_to_wire_modes(before.modes, false)
    });
    worker.publish(false, true, false);

    let slot = shared.published.lock().unwrap();
    assert_eq!(slot.meta.bell_total, 1, "the bell is handed over");
    assert!(slot.meta.modes.bracketed_paste, "and the mode, as metadata");
    assert_eq!(slot.screen.generation, before.generation);
    assert_eq!(slot.screen.row_gen, before.row_gen);
    assert_eq!(slot.screen.modes, before.modes);
    assert_eq!(slot.screen.row(1)[0].content, before.row(1)[0].content);
    drop(slot);

    // When the screen publishes, the mode goes with it.
    worker.publish(false, true, true);
    let slot = shared.published.lock().unwrap();
    assert_eq!(slot.screen.row(1)[0].content, u32::from('s'));
    assert!(slot.screen.modes.bracketed_paste);
    assert!(slot.screen.generation > before.generation);
}

/// Protocol 1.15 IO sliding-window conservation: every non-`VIEW` `CELLS` frame is
/// unconditionally acked (including malformed frames, gap-wait dropped deltas, and frames
/// arriving while `!may_paint()`), while `VIEW` replies are never acked.
#[test]
fn every_non_view_cells_frame_acks_even_when_skipped_and_view_never_acks() {
    use termd_client::cells::cells_flags;
    let shared = dummy_shared();
    let mut worker = live_worker(&shared, Role::Own);
    let acks = || shared.counters.window_acks.load(Ordering::Relaxed);
    assert_eq!(acks(), 0);

    // Scrollback VIEW reply never acks.
    worker.on_cells(&cells_payload(
        1,
        cells_flags::FULL | cells_flags::VIEW,
        'v',
    ));
    assert!(worker.cells.active);
    assert_eq!(acks(), 0, "VIEW reply must never ack");

    // Live FULL frame acks 1.
    worker.on_cells(&cells_payload(1, cells_flags::FULL, 'a'));
    assert_eq!(acks(), 1);

    // Trailing VIEW reply still does not ack.
    worker.on_cells(&cells_payload(
        1,
        cells_flags::FULL | cells_flags::VIEW,
        'v',
    ));
    assert_eq!(acks(), 1);

    // Malformed non-VIEW frame still acks 1 so window cannot leak.
    worker.on_cells(b"not a frame");
    assert_eq!(acks(), 2);

    // Gap-wait dropped delta (awaiting resync FULL) STILL acks 1!
    worker.on_gap();
    worker.on_cells(&cells_payload(2, 0, 'd'));
    assert_eq!(acks(), 3, "gap-wait dropped delta must still ack");

    // Frames arriving while `!may_paint()` (mid-reconnect): non-VIEW acks, VIEW does not.
    worker.on_reconnecting();
    assert!(!worker.may_paint());
    worker.on_cells(&cells_payload(3, 0, 'x'));
    assert_eq!(
        acks(),
        4,
        "non-VIEW frame skipped at !may_paint() must still ack"
    );
    worker.on_cells(&cells_payload(
        1,
        cells_flags::FULL | cells_flags::VIEW,
        'v',
    ));
    assert_eq!(acks(), 4, "VIEW frame during !may_paint() must not ack");
}

/// A hold is for a screen that is shown. Hidden while one is open, a terminal publishes
/// what it has (to nobody: no screen is handed over for it) and starts no bound: waiting
/// one out would end in "this program's update never closed", which is not what happened.
#[test]
fn a_hidden_terminal_applies_no_hold() {
    let shared = dummy_shared();
    let mut worker = live_worker(&shared, Role::Own);
    let t0 = Instant::now();
    worker.hold.uses_sync_frames = true;
    worker.hold.clear_awaits_frame = true;
    worker.coalescer.note_output(t0);
    assert!(
        matches!(worker.decide(t0, false), PublishDecision::WaitUntil(_)),
        "shown: the emptied screen is held for its redraw"
    );

    worker.link.panel_visible = false;
    assert_eq!(worker.decide(t0, false), PublishDecision::PublishNow);
    assert!(!worker
        .coalescer
        .sync_timed_out(t0 + std::time::Duration::from_secs(5)));
    worker.coalescer.record_published();
    assert_eq!(worker.decide(t0, false), PublishDecision::Idle);
    assert!(
        worker.hold.uses_sync_frames,
        "and what is known of the program stays"
    );

    // Shown again, the daemon asked to unsuspend it: the whole screen that follows is a
    // boundary whether or not a state event got here while it was hidden, and the hold
    // that was waiting for a redraw is over.
    for state_seen_while_hidden in [false, true] {
        worker.link.panel_visible = false;
        worker.hold.unsuspend_screen_due = false;
        worker.hold.clear_awaits_frame = true;
        worker.link.saw_unsuspended_state_while_hidden = state_seen_while_hidden;
        worker.on_visibility(true, true);
        assert!(
            worker.hold.unsuspend_screen_due,
            "{state_seen_while_hidden}"
        );
        assert!(!worker.hold.clear_awaits_frame, "{state_seen_while_hidden}");
        worker.coalescer.record_published();
    }
    // Hidden again: nothing is due.
    worker.on_visibility(false, false);
    assert!(!worker.hold.unsuspend_screen_due);
}

/// A daemon that holds an open synchronized update itself never shows the session one, so
/// it says so on the first frame after each update a program opens (`USES_SYNC`). The
/// session remembers it across the frames that follow without the flag, and keeps back a
/// screen such a program has just emptied, as it did when it saw the updates open itself.
/// When a kept-back screen times out the program is taken not to work that way any more,
/// and only another flagged frame says otherwise: the daemon sets the flag per update and
/// not for the terminal's life, or a shell's `clear` after such a program would lag for
/// good.
#[test]
fn a_program_the_daemon_says_uses_synchronized_updates_gets_the_clear_hold() {
    use termd_client::cells::cells_flags;
    let shared = dummy_shared();
    let mut worker = live_worker(&shared, Role::Own);
    let now = Instant::now();

    // Text, then an emptied screen, from a program nothing is known of: shown as it comes.
    worker.on_cells(&cells_payload(1, cells_flags::FULL, 'a'));
    worker.coalescer.record_published();
    worker.on_cells(&cells_payload(2, 0, ' '));
    assert!(!worker.hold.uses_sync_frames && !worker.hold.clear_awaits_frame);
    assert_eq!(worker.decide(now, false), PublishDecision::PublishNow);
    worker.coalescer.record_published();

    // A program opens an update: the frame after it says so. Its next write empties the
    // screen outside any update (a frame without the flag), and the redraw comes in an
    // update of its own.
    worker.on_cells(&cells_payload(3, cells_flags::USES_SYNC, 'b'));
    assert!(worker.hold.uses_sync_frames);
    worker.coalescer.record_published();
    worker.on_cells(&cells_payload(4, 0, ' '));
    assert!(
        worker.hold.uses_sync_frames && worker.hold.clear_awaits_frame,
        "the emptied screen waits for the redraw"
    );
    assert!(matches!(
        worker.decide(now, false),
        PublishDecision::WaitUntil(_)
    ));
    worker.on_cells(&cells_payload(5, cells_flags::USES_SYNC, 'c'));
    assert!(!worker.hold.clear_awaits_frame);
    assert_eq!(worker.decide(now, false), PublishDecision::PublishNow);
    worker.coalescer.record_published();

    // The program is gone and a shell empties the screen: kept back once, until the bound,
    // which also ends the belief that updates are in use here.
    worker.on_cells(&cells_payload(6, 0, ' '));
    assert!(worker.hold.clear_awaits_frame);
    release_clear_hold_on_safety_timeout(
        false,
        &mut worker.hold.uses_sync_frames,
        &mut worker.hold.clear_awaits_frame,
    );
    worker.coalescer.record_published();
    // Plain frames leave it ended: the next emptied screen is shown as it comes.
    worker.on_cells(&cells_payload(7, 0, 'd'));
    worker.coalescer.record_published();
    worker.on_cells(&cells_payload(8, 0, ' '));
    assert!(
        !worker.hold.uses_sync_frames && !worker.hold.clear_awaits_frame,
        "a frame without the flag brought the hold back"
    );
    assert_eq!(worker.decide(now, false), PublishDecision::PublishNow);
    worker.coalescer.record_published();
    // Until a program opens an update again.
    worker.on_cells(&cells_payload(9, cells_flags::USES_SYNC, 'e'));
    assert!(worker.hold.uses_sync_frames);
}

/// Latest-wins mailbox: repeated publishes overwrite the published slot immediately without
/// waiting for the consumer, while a hidden terminal holds its screen out of the slot until
/// shown again.
#[test]
fn latest_wins_publishes_overwrite_slot_and_hidden_holds_screen_until_shown() {
    let shared = dummy_shared();
    let mut worker = live_worker(&shared, Role::Own);

    worker.vt.feed(b"first");
    worker.publish(false, false, true);
    let gen1 = shared.published.lock().unwrap().screen.generation;
    assert_eq!(
        screen_text::row_text(&shared.published.lock().unwrap().screen, 0),
        "first"
    );

    // Second publish overwrites the slot immediately with no consumer ack.
    worker.vt.feed(b"\x1b[2J\x1b[Hsecond");
    worker.publish(false, false, true);
    let gen2 = shared.published.lock().unwrap().screen.generation;
    assert!(gen2 > gen1);
    assert_eq!(
        screen_text::row_text(&shared.published.lock().unwrap().screen, 0),
        "second"
    );

    // Hidden terminal leaves the published slot untouched until shown again.
    worker.link.panel_visible = false;
    worker.vt.feed(b"\x1b[2J\x1b[Hunseen");
    worker.publish(false, false, true);
    assert_eq!(
        screen_text::row_text(&shared.published.lock().unwrap().screen, 0),
        "second"
    );

    worker.link.panel_visible = true;
    worker.publish(false, false, true);
    assert_eq!(
        screen_text::row_text(&shared.published.lock().unwrap().screen, 0),
        "unseen"
    );
}

#[test]
fn osc52_clipboard_writes_queue_bounded_and_repaint_does_not_replay_them() {
    let shared = dummy_shared();
    let mut worker = live_worker(&shared, Role::Own);
    worker.link.conn_state = PanelConnState::Live {
        instance: "inst".to_owned(),
        generation: 1,
    };

    // OSC 52 write ("hello" = aGVsbG8=) on live output queues cleanly and wakes.
    worker.on_output(b"\x1b]52;c;aGVsbG8=\x07");
    worker.publish(false, false, true);
    assert!(shared.has_news.load(Ordering::Acquire));
    assert_eq!(
        shared
            .published
            .lock()
            .unwrap()
            .pending_clipboard_writes
            .pop_front(),
        Some(ClipboardWrite {
            selection: "c".to_owned(),
            text: "hello".to_owned(),
        })
    );

    // Explicit OSC 52 clear (`ESC ] 52 ; p ; BEL`) queues an empty `text` write.
    worker.on_output(b"\x1b]52;p;\x07");
    worker.publish(false, false, true);
    assert_eq!(
        shared
            .published
            .lock()
            .unwrap()
            .pending_clipboard_writes
            .pop_front(),
        Some(ClipboardWrite {
            selection: "p".to_owned(),
            text: String::new(),
        })
    );

    // OSC 52 query (`?`) is never queued as a clipboard write.
    worker.on_output(b"\x1b]52;c;?\x07");
    worker.publish(false, false, true);
    assert!(shared
        .published
        .lock()
        .unwrap()
        .pending_clipboard_writes
        .is_empty());

    // Repaint preamble containing OSC 52 must NOT re-emit stale clipboard writes.
    worker.on_repaint(80, 24, false, b"\x1b]52;c;aGVsbG8=\x07");
    worker.publish(false, false, true);
    assert!(shared
        .published
        .lock()
        .unwrap()
        .pending_clipboard_writes
        .is_empty());
}

#[test]
fn cells_mode_event_clipboard_surfaces_through_session_queue_and_filters_bad_writes() {
    let shared = dummy_shared();
    let mut worker = live_worker(&shared, Role::Own);
    worker.cells.active = true;
    worker.meta.state_events_active = true;
    worker.link.conn_state = PanelConnState::Live {
        instance: "inst".to_owned(),
        generation: 1,
    };

    // Standard clipboard write ("c"), primary clear ("p", ""), default selection ("" -> "c").
    worker.on_event(Event::Clipboard {
        handle: 1,
        selection: "c".to_owned(),
        text: "from-cells".to_owned(),
    });
    worker.on_event(Event::Clipboard {
        handle: 1,
        selection: "p".to_owned(),
        text: String::new(),
    });
    worker.on_event(Event::Clipboard {
        handle: 1,
        selection: String::new(),
        text: "default-sel".to_owned(),
    });
    // Oversized (> 1 MiB) and invalid selection ("?" / control) are dropped safely.
    worker.on_event(Event::Clipboard {
        handle: 1,
        selection: "c".to_owned(),
        text: "x".repeat(crate::MAX_CLIPBOARD_WRITE_BYTES + 1),
    });
    worker.on_event(Event::Clipboard {
        handle: 1,
        selection: "?".to_owned(),
        text: "nope".to_owned(),
    });
    worker.publish(false, false, true);
    assert!(shared.has_news.load(Ordering::Acquire));

    let mut drained = Vec::new();
    while let Some(w) = shared
        .published
        .lock()
        .unwrap()
        .pending_clipboard_writes
        .pop_front()
    {
        drained.push(w);
    }
    assert_eq!(
        drained,
        vec![
            ClipboardWrite {
                selection: "c".to_owned(),
                text: "from-cells".to_owned(),
            },
            ClipboardWrite {
                selection: "p".to_owned(),
                text: String::new(),
            },
            ClipboardWrite {
                selection: "c".to_owned(),
                text: "default-sel".to_owned(),
            },
        ]
    );
}

#[test]
fn store_published_keeps_working_and_published_generation_aligned_across_title_and_modes() {
    let shared = dummy_shared();
    let mut worker = live_worker(&shared, Role::Own);
    worker.cells.active = true;
    let mut front = Screen::new(80, 24);
    let front_id = front.screen_id;
    let slot_id = shared.published.lock().unwrap().screen.screen_id;

    // Initial row write + publish.
    worker.working_screen.row_mut(0)[0].content = 'A' as u32;
    worker.working_screen.touch_row(0);
    assert!(worker.store_published(true, None, false, true));
    {
        let slot = shared.published.lock().unwrap();
        assert_eq!(slot.screen.screen_id, slot_id);
        assert_eq!(slot.screen.generation, worker.working_screen.generation);
        assert!(sync_screen_into(
            &slot.screen,
            &slot.screen.title,
            &mut front
        ));
        assert_eq!(front.screen_id, front_id);
        assert_eq!(front.generation, worker.working_screen.generation);
    }

    // Repeated OSC title spinner + sync-output mode toggles must keep all three generations
    // strictly equal and preserve row_gen on untouched rows.
    let prev_row0_gen = front.row_gen[0];
    for i in 0..5u32 {
        worker.meta.osc_title = format!("spin-{i}");
        assert!(worker.store_published(true, None, i % 2 == 1, true));
        let slot = shared.published.lock().unwrap();
        assert_eq!(slot.screen.generation, worker.working_screen.generation);
        assert!(sync_screen_into(
            &slot.screen,
            &slot.screen.title,
            &mut front
        ));
        assert_eq!(front.generation, worker.working_screen.generation);
        assert_eq!(front.title, worker.meta.osc_title);
        assert_eq!(front.modes.synchronized_output, i % 2 == 1);
        assert_eq!(front.row_gen[0], prev_row0_gen);
    }

    // Now touch row 3: row_gen[3] == generation > prev_gen across published + front screens.
    let prev_front_gen = front.generation;
    worker.working_screen.row_mut(3)[0].content = 'Q' as u32;
    worker.working_screen.touch_row(3);
    assert!(worker.store_published(true, None, false, true));
    let slot = shared.published.lock().unwrap();
    assert!(sync_screen_into(
        &slot.screen,
        &slot.screen.title,
        &mut front
    ));
    assert!(front.generation > prev_front_gen);
    assert_eq!(front.generation, worker.working_screen.generation);
    assert_eq!(front.row_gen[3], front.generation);
    assert_eq!(front.row_gen[0], prev_row0_gen);
    assert_eq!(front.row(3)[0].content, 'Q' as u32);
}
