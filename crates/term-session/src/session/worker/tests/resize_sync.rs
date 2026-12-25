//! Unit tests for continuous live drag, post-resize holds, lifecycle boundaries, and completed
//! atomic DEC 2026 sync redraws.

use super::{cells_payload_sized, live_cells_worker, state_event_sized};
use crate::coalesce::PublishDecision;
use crate::screen_text;
use crate::session::tests::dummy_shared;
use std::time::{Duration, Instant};
use termd_client::cells::cells_flags;

/// Continuous live drag: 8 consecutive resizes arriving 10 ms apart (`< resize_redraw_quiet`
/// = 20 ms), even with intervening TUI deltas at +5 ms, must publish EVERY resized
/// `CELLS (FULL)` immediately without freezing behind the 20 ms / 300 ms hold, while
/// non-lifecycle mid-drag TUI deltas still wait for `resize_redraw_quiet`.
#[test]
fn continuous_live_drag_publishes_every_resized_full_immediately_without_freezing() {
    let shared = dummy_shared();
    let mut worker = live_cells_worker(&shared);
    let quiet = worker.policy.resize_redraw_quiet;
    let t0 = Instant::now();
    let ms = |n: u64| t0 + Duration::from_millis(n);

    // Initial subscribe screen 80x24 publishes and is presented.
    worker.on_state_at(state_event_sized(1, 80, 24), t0);
    worker.on_cells_at(
        &cells_payload_sized(1, cells_flags::FULL, 80, 24, "init"),
        t0,
    );
    assert_eq!(worker.decide(t0, false), PublishDecision::PublishNow);
    worker.publish(false, true, true);
    worker.coalescer.record_published();

    for step in 1u16..=8 {
        let t = ms(u64::from(step) * 10);
        let cols = 80 + step;
        let label = format!("drag-{step}");
        // Simulate `send_resize(cols, 24)` followed by `EVENT state` + resized `CELLS (FULL)`.
        worker.coalescer.note_resize(t);
        worker.hold.text_at_resize = worker.text_weight();
        worker.hold.output_since_resize_ask = false;
        worker.on_state_at(state_event_sized(u64::from(step) + 1, cols, 24), t);
        worker.on_cells_at(
            &cells_payload_sized(1, cells_flags::FULL, cols, 24, &label),
            t,
        );
        assert_eq!(
            worker.decide(t, false),
            PublishDecision::PublishNow,
            "drag step {step} ({cols}x24) at +{}ms must publish immediately, not freeze behind quiet hold",
            step * 10
        );
        worker.publish(false, true, true);
        worker.coalescer.record_published();
        let slot = shared.published.lock().unwrap();
        assert_eq!((slot.screen.cols, slot.screen.rows), (cols, 24));
        assert_eq!(screen_text::row_text(&slot.screen, 0), label);
        assert!(slot.pending_delta.delta.resized);
        drop(slot);

        // Even if a non-lifecycle TUI delta arrives 5 ms later and enters the quiet hold,
        // the next drag resize 5 ms after that (< 20 ms quiet!) still publishes immediately!
        let t_delta = t + Duration::from_millis(5);
        worker.on_cells_at(
            &cells_payload_sized(2, 0, cols, 24, "tui-mid-drag"),
            t_delta,
        );
        assert_eq!(
            worker.decide(t_delta, false),
            PublishDecision::WaitUntil(t_delta + quiet)
        );
    }
}

/// A requested resize on an idle program publishes the resized `CELLS (FULL)` immediately
/// at zero delay (`PublishNow`, never waiting for `resize_redraw_quiet`).
#[test]
fn requested_resize_idle_program_publishes_resized_full_at_zero_delay() {
    let shared = dummy_shared();
    let mut worker = live_cells_worker(&shared);
    let t0 = Instant::now();
    let ms = |n: u64| t0 + Duration::from_millis(n);

    worker.on_state_at(state_event_sized(1, 80, 24), t0);
    worker.on_cells_at(&cells_payload_sized(1, cells_flags::FULL, 80, 24, "$ "), t0);
    worker.publish(false, true, true);
    worker.coalescer.record_published();

    worker.coalescer.note_resize(ms(1));
    worker.on_state_at(state_event_sized(2, 100, 30), ms(2));
    worker.on_cells_at(
        &cells_payload_sized(1, cells_flags::FULL, 100, 30, "$ "),
        ms(2),
    );
    assert_eq!(
        worker.decide(ms(2), false),
        PublishDecision::PublishNow,
        "resized CELLS (FULL) must publish immediately without a 20 ms stall"
    );
    worker.publish(false, true, true);
    worker.coalescer.record_published();
    let slot = shared.published.lock().unwrap();
    assert_eq!((slot.screen.cols, slot.screen.rows), (100, 30));
    assert_eq!(screen_text::row_text(&slot.screen, 0), "$");
    assert!(slot.pending_delta.delta.resized);
}

/// After an immediate resized `CELLS (FULL)` publishes, `blank_since_resize`,
/// `SYNC_ACTIVE` (`?2026h`), and `USES_SYNC` clear-holds all remain intact for subsequent
/// post-resize redraws.
#[test]
fn post_resize_blank_clear_and_sync_active_holds_remain_intact() {
    let shared = dummy_shared();
    let mut worker = live_cells_worker(&shared);
    let policy = worker.policy;
    let t0 = Instant::now();
    let ms = |n: u64| t0 + Duration::from_millis(n);

    let full_line = "X".repeat(60);
    worker.on_state_at(state_event_sized(1, 80, 24), t0);
    worker.on_cells_at(
        &cells_payload_sized(1, cells_flags::FULL, 80, 24, &full_line),
        t0,
    );
    worker.publish(false, true, true);
    worker.coalescer.record_published();

    // Subcase 1: Resized FULL publishes immediately; subsequent blank clear from TUI stays
    // held past `resize_redraw_quiet` via `blank_since_resize` until repaint or max cap.
    worker.coalescer.note_resize(ms(1));
    worker.hold.text_at_resize = worker.text_weight();
    worker.hold.output_since_resize_ask = false;
    worker.on_state_at(state_event_sized(2, 100, 30), ms(2));
    worker.on_cells_at(
        &cells_payload_sized(1, cells_flags::FULL, 100, 30, &full_line),
        ms(2),
    );
    assert_eq!(worker.decide(ms(2), false), PublishDecision::PublishNow);
    worker.publish(false, true, true);
    worker.coalescer.record_published();

    // TUI clears screen at +5 ms (same-size FULL -> non-lifecycle -> enters resize hold).
    worker.on_cells_at(
        &cells_payload_sized(1, cells_flags::FULL, 100, 30, ""),
        ms(5),
    );
    let cap = ms(2) + policy.resize_redraw_max;
    assert_eq!(
        worker.decide(ms(5) + policy.resize_redraw_quiet, false),
        PublishDecision::WaitUntil(cap),
        "blank screen after resize must stay held until repaint or cap"
    );
    // TUI repaints at +60 ms -> publishes once quiet at +80 ms.
    let repainted = "Y".repeat(60);
    worker.on_cells_at(&cells_payload_sized(2, 0, 100, 30, &repainted), ms(60));
    assert_eq!(
        worker.decide(ms(60) + policy.resize_redraw_quiet, false),
        PublishDecision::PublishNow
    );
    worker.publish(false, true, true);
    worker.coalescer.record_published();
    assert_eq!(
        screen_text::row_text(&shared.published.lock().unwrap().screen, 0),
        repainted
    );

    // Subcase 2: Post-resize `SYNC_ACTIVE` (`?2026h`) delta stays held past both `quiet`
    // AND `resize_redraw_max` until the sync frame closes, and `USES_SYNC` clear-hold works.
    let t1 = ms(400);
    worker.on_state_at(state_event_sized(3, 120, 36), t1);
    worker.on_cells_at(
        &cells_payload_sized(1, cells_flags::FULL, 120, 36, &repainted),
        t1,
    );
    assert_eq!(worker.decide(t1, false), PublishDecision::PublishNow);
    worker.publish(false, true, true);
    worker.coalescer.record_published();

    worker.on_cells_at(
        &cells_payload_sized(2, cells_flags::SYNC_ACTIVE, 120, 36, "half-sync-frame"),
        t1 + Duration::from_millis(1),
    );
    let past_max = t1 + policy.resize_redraw_max + Duration::from_millis(50);
    assert!(
        matches!(
            worker.decide(past_max, worker.sync_active()),
            PublishDecision::WaitUntil(_)
        ),
        "SYNC_ACTIVE frame must not tear even past resize_redraw_max"
    );
    worker.on_cells_at(
        &cells_payload_sized(3, cells_flags::USES_SYNC, 120, 36, "complete-sync-frame"),
        past_max,
    );
    assert_eq!(
        worker.decide(past_max, worker.sync_active()),
        PublishDecision::PublishNow
    );
    worker.publish(false, true, true);
    worker.coalescer.record_published();

    // Blank clear after `USES_SYNC` engages `clear_awaits_frame` until next non-empty redraw.
    let t_clear = past_max + Duration::from_millis(10);
    worker.on_cells_at(
        &cells_payload_sized(1, cells_flags::FULL, 120, 36, ""),
        t_clear,
    );
    assert!(worker.hold.clear_awaits_frame);
    assert!(matches!(
        worker.decide(t_clear, worker.sync_active()),
        PublishDecision::WaitUntil(_)
    ));
    worker.on_cells_at(
        &cells_payload_sized(2, 0, 120, 36, "after-clear"),
        t_clear + Duration::from_millis(5),
    );
    assert!(!worker.hold.clear_awaits_frame);
    assert_eq!(
        worker.decide(t_clear + Duration::from_millis(5), worker.sync_active()),
        PublishDecision::PublishNow
    );
}

/// Initial subscribe, external and requested resizes, unsuspend, and scrollback exit all
/// remain immediate lifecycle boundaries (`PublishNow` even inside a resize hold).
#[test]
fn lifecycle_boundaries_stay_immediate() {
    let shared = dummy_shared();
    let mut worker = live_cells_worker(&shared);
    let t0 = Instant::now();
    let ms = |n: u64| t0 + Duration::from_millis(n);

    // 1. Initial subscribe FULL publishes immediately even if resize_asked.
    worker.coalescer.note_resize(t0);
    worker.on_cells_at(
        &cells_payload_sized(1, cells_flags::FULL, 80, 24, "initial-sub"),
        ms(1),
    );
    assert_eq!(
        worker.decide(ms(1), false),
        PublishDecision::PublishNow,
        "initial subscribe FULL must remain lifecycle = true"
    );
    worker.publish(false, true, true);
    worker.coalescer.record_published();

    // 2. Unrequested external resize publishes immediately.
    let shared2 = dummy_shared();
    let mut worker2 = live_cells_worker(&shared2);
    worker2.on_state_at(state_event_sized(1, 80, 24), t0);
    worker2.on_cells_at(
        &cells_payload_sized(1, cells_flags::FULL, 80, 24, "live"),
        t0,
    );
    worker2.publish(false, true, true);
    worker2.coalescer.record_published();

    worker2.on_state_at(state_event_sized(2, 110, 32), ms(5));
    worker2.on_cells_at(
        &cells_payload_sized(1, cells_flags::FULL, 110, 32, "external-resize"),
        ms(5),
    );
    assert_eq!(
        worker2.decide(ms(5), false),
        PublishDecision::PublishNow,
        "external resize FULL must stay lifecycle = true"
    );
    worker2.publish(false, true, true);
    worker2.coalescer.record_published();

    // 3. Unsuspend FULL publishes immediately.
    worker2.on_visibility(false, false);
    worker2.on_visibility(true, true);
    worker2.coalescer.record_published();
    worker2.on_cells_at(
        &cells_payload_sized(1, cells_flags::FULL, 120, 34, "unsuspended"),
        ms(10),
    );
    assert_eq!(
        worker2.decide(ms(10), false),
        PublishDecision::PublishNow,
        "unsuspend FULL must stay lifecycle = true"
    );
    worker2.publish(false, true, true);
    worker2.coalescer.record_published();

    // 4. Scrollback enter (`FULL | VIEW`) and scrollback exit (`FULL` live): both immediate!
    worker2.on_cells_at(
        &cells_payload_sized(
            1,
            cells_flags::FULL | cells_flags::VIEW,
            120,
            34,
            "scrollback-page",
        ),
        ms(15),
    );
    assert_eq!(worker2.decide(ms(15), false), PublishDecision::PublishNow);
    worker2.publish(false, true, true);
    worker2.coalescer.record_published();
    assert!(worker2.scrollback.viewing);

    worker2.on_state_at(state_event_sized(3, 130, 36), ms(17));
    worker2.on_cells_at(
        &cells_payload_sized(1, cells_flags::FULL, 130, 36, "back-live"),
        ms(17),
    );
    assert_eq!(
        worker2.decide(ms(17), false),
        PublishDecision::PublishNow,
        "scrollback-exit FULL must stay lifecycle = true"
    );
    assert!(!worker2.scrollback.viewing);
}

/// If `CELLS (FULL, new_size)` arrives before `EVENT state(new_size)`, the resized screen
/// publishes immediately and the trailing `EVENT state` updates metadata cleanly without
/// stalling.
#[test]
fn requested_resize_full_publishes_immediately_even_if_state_arrives_after() {
    let shared = dummy_shared();
    let mut worker = live_cells_worker(&shared);
    let t0 = Instant::now();
    let ms = |n: u64| t0 + Duration::from_millis(n);

    worker.on_state_at(state_event_sized(1, 80, 24), t0);
    worker.on_cells_at(
        &cells_payload_sized(1, cells_flags::FULL, 80, 24, "before"),
        t0,
    );
    worker.publish(false, true, true);
    worker.coalescer.record_published();

    worker.coalescer.note_resize(ms(1));
    worker.on_cells_at(
        &cells_payload_sized(1, cells_flags::FULL, 100, 30, "resized-first"),
        ms(2),
    );
    assert_eq!(worker.decide(ms(2), false), PublishDecision::PublishNow);
    worker.publish(false, true, true);
    worker.coalescer.record_published();
    assert_eq!(
        screen_text::row_text(&shared.published.lock().unwrap().screen, 0),
        "resized-first"
    );

    // Trailing EVENT state(100, 30) adopts the size and updates metadata cleanly without stalling.
    worker.on_state_at(state_event_sized(2, 100, 30), ms(3));
    assert_eq!(worker.decide(ms(3), false), PublishDecision::PublishNow);
    worker.publish(false, true, true);
    worker.coalescer.record_published();
    let slot = shared.published.lock().unwrap();
    assert_eq!((slot.screen.cols, slot.screen.rows), (100, 30));
    assert_eq!(
        slot.meta.state_event.as_ref().map(|s| (s.cols, s.rows)),
        Some((100, 30))
    );
}

/// Inside `resize_hold_until`, a completed atomic DEC 2026 `CELLS` redraw (`USES_SYNC` with
/// `!SYNC_ACTIVE`, or the closing edge `prev_sync && !next_sync`) skips the 20 ms
/// `resize_redraw_quiet` stall and publishes at once, while mid-sync (`SYNC_ACTIVE`),
/// blank/cleared screens (`blank_since_resize` / `clear_awaits_frame`), and non-sync frames
/// keep their existing hold rules.
#[test]
fn post_resize_completed_atomic_sync_cells_skips_quiet_hold_while_guards_remain() {
    let shared = dummy_shared();
    let mut worker = live_cells_worker(&shared);
    let policy = worker.policy;
    let quiet = policy.resize_redraw_quiet;
    let t0 = Instant::now();
    let ms = |n: u64| t0 + Duration::from_millis(n);

    let full_a = "A".repeat(60);
    worker.on_state_at(state_event_sized(1, 80, 24), t0);
    worker.on_cells_at(
        &cells_payload_sized(1, cells_flags::FULL, 80, 24, &full_a),
        t0,
    );
    worker.publish(false, true, true);
    worker.coalescer.record_published();

    // Resize at +1 ms arms `resize_hold_until = ms(1) + 300 ms`; resized FULL publishes at once.
    worker.coalescer.note_resize(ms(1));
    worker.hold.text_at_resize = worker.text_weight();
    worker.hold.output_since_resize_ask = false;
    worker.on_state_at(state_event_sized(2, 100, 30), ms(1));
    worker.on_cells_at(
        &cells_payload_sized(1, cells_flags::FULL, 100, 30, &full_a),
        ms(1),
    );
    assert_eq!(worker.decide(ms(1), false), PublishDecision::PublishNow);
    worker.publish(false, true, true);
    worker.coalescer.record_published();
    let cap = ms(1) + policy.resize_redraw_max;

    // (a1) Single-burst completed atomic DEC 2026 redraw (`USES_SYNC`, `!SYNC_ACTIVE`,
    //      non-blank) at +5 ms publishes immediately (NO 20 ms `resize_redraw_quiet` stall!).
    let full_b = "B".repeat(60);
    worker.on_cells_at(
        &cells_payload_sized(2, cells_flags::USES_SYNC, 100, 30, &full_b),
        ms(5),
    );
    assert!(!worker.sync_active());
    assert_eq!(
        worker.decide(ms(5), worker.sync_active()),
        PublishDecision::PublishNow,
        "completed atomic DEC 2026 redraw inside resize hold must publish at 0 ms delay"
    );
    worker.publish(false, true, true);
    worker.coalescer.record_published();
    assert_eq!(
        screen_text::row_text(&shared.published.lock().unwrap().screen, 0),
        full_b
    );

    // (a2) Multiple rapid completed atomic DEC 2026 frames inside the 300 ms window all
    //      publish immediately at 0 ms delay.
    for (idx, offset) in [(3u64, 15u64), (4, 25), (5, 35)] {
        let line = format!("{}frame-{idx}", "C".repeat(52));
        worker.on_cells_at(
            &cells_payload_sized(idx, cells_flags::USES_SYNC, 100, 30, &line),
            ms(offset),
        );
        assert_eq!(
            worker.decide(ms(offset), worker.sync_active()),
            PublishDecision::PublishNow,
            "rapid atomic DEC 2026 frame {idx} at +{offset}ms must publish immediately"
        );
        worker.publish(false, true, true);
        worker.coalescer.record_published();
    }

    // (a3) Multi-frame DEC 2026: mid-sync (`SYNC_ACTIVE = 1`) at +50 ms MUST stay held, and
    //      the closing frame (`SYNC_ACTIVE = 0`, `USES_SYNC = 0` — no new `?2026h`) at +55 ms
    //      publishes immediately without a 20 ms quiet stall.
    let full_mid = "M".repeat(60);
    worker.on_cells_at(
        &cells_payload_sized(
            6,
            cells_flags::SYNC_ACTIVE | cells_flags::USES_SYNC,
            100,
            30,
            &full_mid,
        ),
        ms(50),
    );
    assert!(worker.sync_active());
    assert_eq!(
        worker.decide(ms(50), worker.sync_active()),
        PublishDecision::WaitUntil(ms(50) + policy.sync_timeout),
        "mid-sync SYNC_ACTIVE frame must stay held"
    );
    let full_closed = "D".repeat(60);
    worker.on_cells_at(&cells_payload_sized(7, 0, 100, 30, &full_closed), ms(55));
    assert!(!worker.sync_active());
    assert_eq!(
        worker.decide(ms(55), worker.sync_active()),
        PublishDecision::PublishNow,
        "closing edge of multi-frame DEC 2026 update must publish immediately"
    );
    worker.publish(false, true, true);
    worker.coalescer.record_published();

    // (b1) Blank / mostly-cleared atomic DEC 2026 frame (< 40% text, so `blank_since_resize`
    //      is true while `has_visible_text` is still true) MUST stay held until `cap`.
    worker.on_cells_at(
        &cells_payload_sized(8, cells_flags::USES_SYNC, 100, 30, "S"),
        ms(80),
    );
    assert!(!worker.hold.clear_awaits_frame);
    assert_eq!(
        worker.decide(ms(80), worker.sync_active()),
        PublishDecision::WaitUntil(cap),
        "mostly-blank atomic DEC 2026 frame must still be held by blank_since_resize"
    );
    // Completely blank frame opens `clear_awaits_frame` and holds on `sync_timeout`.
    worker.on_cells_at(
        &cells_payload_sized(1, cells_flags::FULL | cells_flags::USES_SYNC, 100, 30, ""),
        ms(90),
    );
    assert!(worker.hold.clear_awaits_frame);
    assert_eq!(
        worker.decide(ms(90), worker.sync_active()),
        PublishDecision::WaitUntil(ms(90) + policy.sync_timeout),
        "completely blank atomic DEC 2026 frame must hold via clear_awaits_frame"
    );
    // Non-blank atomic DEC 2026 repaint clears `clear_awaits_frame` and publishes at once.
    let full_e = "E".repeat(60);
    worker.on_cells_at(
        &cells_payload_sized(2, cells_flags::USES_SYNC, 100, 30, &full_e),
        ms(95),
    );
    assert!(!worker.hold.clear_awaits_frame);
    assert_eq!(
        worker.decide(ms(95), worker.sync_active()),
        PublishDecision::PublishNow
    );
    worker.publish(false, true, true);
    worker.coalescer.record_published();

    // (b2) Plain non-sync delta (`flags = 0`, `!prev_sync`) inside `resize_hold_until` STILL
    //      obeys the 20 ms `resize_redraw_quiet` hold (even when `uses_sync_frames` was
    //      latched by an earlier TUI).
    let full_f = "F".repeat(60);
    worker.on_cells_at(&cells_payload_sized(3, 0, 100, 30, &full_f), ms(110));
    assert!(worker.hold.uses_sync_frames);
    assert_eq!(
        worker.decide(ms(110), worker.sync_active()),
        PublishDecision::WaitUntil(ms(110) + quiet),
        "plain non-sync frame inside resize hold must still wait resize_redraw_quiet"
    );
    assert_eq!(
        worker.decide(ms(110) + quiet, worker.sync_active()),
        PublishDecision::PublishNow
    );
    worker.publish(false, true, true);
    worker.coalescer.record_published();

    // (b3) Fresh non-sync worker (`!uses_sync_frames`): plain post-resize delta waits 20 ms.
    let shared2 = dummy_shared();
    let mut plain_worker = live_cells_worker(&shared2);
    plain_worker.on_state_at(state_event_sized(1, 80, 24), t0);
    plain_worker.on_cells_at(
        &cells_payload_sized(1, cells_flags::FULL, 80, 24, &full_a),
        t0,
    );
    plain_worker.publish(false, true, true);
    plain_worker.coalescer.record_published();

    plain_worker.coalescer.note_resize(ms(1));
    plain_worker.hold.text_at_resize = plain_worker.text_weight();
    plain_worker.on_state_at(state_event_sized(2, 100, 30), ms(1));
    plain_worker.on_cells_at(
        &cells_payload_sized(1, cells_flags::FULL, 100, 30, &full_a),
        ms(1),
    );
    plain_worker.publish(false, true, true);
    plain_worker.coalescer.record_published();

    plain_worker.on_cells_at(&cells_payload_sized(2, 0, 100, 30, &full_b), ms(5));
    assert!(!plain_worker.hold.uses_sync_frames);
    assert_eq!(
        plain_worker.decide(ms(5), false),
        PublishDecision::WaitUntil(ms(5) + quiet),
        "non-sync program must still wait resize_redraw_quiet"
    );
}
