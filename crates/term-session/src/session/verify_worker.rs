//! Formal verification & deterministic simulation suite driving the **real [`SessionWorker`]**
//! synchronously in-process with synthetic `Instant` offsets and zero OS sockets.
//!
//! Note on scope: tests construct `SessionWorker` with `hub_weak: Weak::new()`, so
//! `shared.window_acks` verifies `SessionWorker::ack_cells` counting across every worker and
//! inbox path, while live `AckQueue` Unix-socket `FRAME_ACK` delivery is covered in
//! `tests/cells_session.rs` and `tests/frame_pace.rs`.
//!
//! Every test is named for the promise it keeps:
//! - `every_live_cells_frame_is_acked_exactly_once`: proves 100% in-flight window conservation
//!   (`shared.window_acks == total_live_cells_pushed`) for live non-`VIEW` `CELLS` frames across
//!   real [`Backlog`], [`SessionInbox`], and [`SessionWorker`] paths (`FULL`, `DELTA`,
//!   malformed/oversized bytes, inbox overflows, gaps, reconnects, visibility toggles, lag,
//!   `RepaintFailed`, and terminal close/disconnect).
//! - `view_cells_frames_never_consume_or_ack_window_slots`: proves `VIEW` scrollback `CELLS`
//!   frames (valid, truncated/malformed, early-backlog, overflow-evicted, during disconnect /
//!   resync / hidden / close) never consume or ack in-flight window slots.
//! - `sync_clear_hold_never_flashes_blank_or_stalls_past_timeout`: proves DECSET 2026 /
//!   `USES_SYNC` clear-hold and `SYNC_ACTIVE` anti-tear invariants on real [`SessionWorker`]
//!   (`on_cells_at`, `step_publish`, `decide`, `publish`, `on_visibility`, `on_state_at`, and
//!   `Coalescer`) across clears, redraws, resizes, metadata events, hide/show toggles, and
//!   synthetic time advances.
//! - `step_publish_flushes_held_screen_and_exits_when_inbox_closes`: verifies the `!alive`
//!   final-flush and closed-idle exit paths of real [`SessionWorker::step_publish`].
//! - `step_publish_wait_until_clamps_to_earlier_grow_repaint_due`: verifies `WaitUntil` honors
//!   an earlier `grow_repaint_due` deadline without delaying an earlier coalescer deadline.
//! - `worker_oracles_catch_injected_ack_leak_and_blank_flash_faults`: fail-first
//!   `assert_all_break` mutation gate proving both real-worker oracles catch injected window-ack
//!   leaks, bogus `VIEW` acks, premature blank flashes, and missing timeout resets with shrunk
//!   `bt1_` replay tokens.

#![forbid(unsafe_code)]

use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use glyph_verify::break_gate::{assert_all_break, breaks, BreakOptions};
use glyph_verify::model::{FailureKind, Proof};
use glyph_verify::pbt::{self, TrialOptions};
use glyph_verify::reach::{swarm_fault_mask, swarm_mask, ReachKind, ReachTracker};
use glyph_verify::tape::Tape;
use glyph_vt::{Theme, Vt};
use termd_client::cells::{
    cells_flags, encode_cells_payload, CellsFrame, CellsHeader, WireCell, WireCursorShape,
    WireHyperlinks, WireLinkSpan, WireRow, WireStyle, CELLS_FORMAT_VER,
};
use termd_client::{Event, Modes as WireModes, Role, StateEvent, StateYou};

use super::{PublishStepOutcome, SessionShared, SessionWorker, WorkerStart, GAP_REPAINT_TRIES};
use crate::coalesce::CoalescePolicy;
use crate::conn::PanelConnState;
use crate::inbox::{Backlog, SessionInbox, WorkerControl};
use crate::screen_text;
use crate::session::tests::dummy_shared;

const WORKER_SYNC_TIMEOUT_MS: u64 = 40;
const WORKER_RESIZE_QUIET_MS: u64 = 20;
const WORKER_RESIZE_MAX_MS: u64 = 60;
const MAX_DRAIN_STEPS: usize = 4096;

const fn worker_verify_policy() -> CoalescePolicy {
    CoalescePolicy {
        feed_quantum_bytes: 1024,
        sync_timeout: Duration::from_millis(WORKER_SYNC_TIMEOUT_MS),
        grow_repaint_settle: Duration::from_millis(10),
        inbox_max_bytes: 4096,
        resize_redraw_quiet: Duration::from_millis(WORKER_RESIZE_QUIET_MS),
        resize_redraw_max: Duration::from_millis(WORKER_RESIZE_MAX_MS),
    }
}

fn make_cells_worker(
    shared: &Arc<SessionShared>,
    policy: CoalescePolicy,
    inbox_max_bytes: usize,
) -> SessionWorker {
    let theme = Theme::default();
    SessionWorker::new(WorkerStart {
        handle: 1,
        session_id: "verify-worker".to_owned(),
        cols: 80,
        rows: 24,
        role: Role::Own,
        transient_own: false,
        lease: None,
        was_durable_owner: false,
        created_at: None,
        conn_state: PanelConnState::Live {
            instance: "inst".to_owned(),
            generation: 1,
        },
        panel_visible: true,
        state_events_active: true,
        cells_mode: true,
        vt: Vt::new(80, 24, &theme),
        theme,
        policy,
        inbox: Arc::new(SessionInbox::new(inbox_max_bytes)),
        shared: Arc::clone(shared),
        hub_weak: Weak::new(),
        wake: Arc::new(|| {}),
    })
}

fn encode_worker_cells_frame(
    frame_id: u64,
    seq: u64,
    cols: u16,
    rows: u16,
    flags: u32,
    row0_text: &str,
    pad_uri_bytes: usize,
) -> Vec<u8> {
    let view = flags & cells_flags::VIEW != 0;
    let row0_cells: Vec<WireCell> = row0_text
        .chars()
        .take(usize::from(cols))
        .map(|ch| WireCell {
            content: u32::from(ch),
            style_idx: 0,
            width: 1,
        })
        .collect();
    let is_full = flags & cells_flags::FULL != 0;
    let wire_rows = if is_full && row0_cells.is_empty() && pad_uri_bytes == 0 {
        Vec::new()
    } else {
        vec![WireRow {
            row_y: 0,
            flags: 0,
            cells: row0_cells,
        }]
    };
    let mut final_flags = flags;
    let hyperlinks = if pad_uri_bytes > 0 && cols >= 2 {
        final_flags |= cells_flags::HAS_HYPERLINKS;
        Some(WireHyperlinks {
            uris: vec![format!("https://pad.invalid/{}", "p".repeat(pad_uri_bytes))],
            spans: vec![WireLinkSpan {
                row: 0,
                start_col: 0,
                end_col: 2.min(cols),
                uri_idx: 0,
            }],
        })
    } else {
        None
    };
    encode_cells_payload(&CellsFrame {
        header: CellsHeader {
            seq,
            frame_id,
            cols,
            rows,
            flags: final_flags,
            cursor_col: 0,
            cursor_row: 0,
            cursor_flags: CellsHeader::pack_cursor_flags(
                !view,
                false,
                false,
                WireCursorShape::Block,
                false,
            ),
            format_ver: CELLS_FORMAT_VER,
            dirty_row_count: wire_rows.len() as u16,
        },
        scroll: None,
        colors: None,
        styles: vec![WireStyle::DEFAULT],
        rows: wire_rows,
        clusters: Vec::new(),
        hyperlinks,
    })
    .expect("valid worker CELLS payload")
}

fn make_worker_state_event(ver: u64, cols: u16, rows: u16, suspended: bool) -> StateEvent {
    StateEvent {
        ver,
        generation: 1,
        created_at: 0,
        cols,
        rows,
        modes: WireModes::default(),
        title: format!("title-{ver}"),
        pwd: String::new(),
        owner: None,
        last_writer: None,
        you: StateYou {
            conn: 1,
            role: Role::Own,
            transient: false,
            lease: None,
            viewport: None,
            suspended,
        },
        reason: None,
    }
}

/// Runs the real [`SessionWorker::step_publish`] directly; optional counterfactual perturbations
/// inject faults into real worker state for the break gate without copying any publish logic.
fn step_real_worker_publish(
    worker: &mut SessionWorker,
    now: Instant,
    mutants: ClearHoldMutants,
) -> PublishStepOutcome {
    if mutants.drop_clear_hold_before_publish && worker.hold.clear_awaits_frame {
        worker.hold.clear_awaits_frame = false;
    }
    let clear_timed_out = mutants.restore_clear_hold_after_timeout
        && worker.hold.clear_awaits_frame
        && worker.coalescer.sync_timed_out(now);
    let saved_uses_sync = worker.hold.uses_sync_frames;
    let outcome = worker.step_publish(true, now);
    if clear_timed_out && outcome == PublishStepOutcome::PublishedScreen {
        worker.hold.clear_awaits_frame = true;
        worker.hold.uses_sync_frames = saved_uses_sync;
    }
    outcome
}

// ═══════════════════════════════════════════════════════════════════════════════════════════════
// 1. Real `SessionWorker` In-Flight Window / Frame-Ack Conservation
// ═══════════════════════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Copy, Debug, Default)]
struct AckMutants {
    leak_overflow_ack: bool,
    ack_view_frame: bool,
}

fn live_ack_conservation_reach_template() -> ReachTracker {
    let mut rt = ReachTracker::new();
    for name in [
        "acks_never_exceed_pushed",
        "all_live_frames_conserved_at_drain",
    ] {
        rt.expect(ReachKind::Always, name);
    }
    for name in [
        "adopted_early_overflow",
        "overflow_dropped_live_cells",
        "acked_while_not_may_paint",
        "acked_delta_while_pending_live",
        "acked_delta_dropped_during_resync",
        "acked_malformed_non_view",
        "gap_exhausted_by_repaint_failed",
        "visibility_toggled",
    ] {
        rt.expect(ReachKind::Sometimes, name);
    }
    rt
}

fn view_never_acks_reach_template() -> ReachTracker {
    let mut rt = ReachTracker::new();
    for name in ["view_never_acks", "acks_equal_live_only"] {
        rt.expect(ReachKind::Always, name);
    }
    for name in [
        "valid_view_frame_no_ack",
        "malformed_view_frame_no_ack",
        "view_evicted_on_overflow_no_ack",
        "view_during_not_may_paint_no_ack",
        "view_during_resync_no_ack",
        "view_after_close_no_ack",
    ] {
        rt.expect(ReachKind::Sometimes, name);
    }
    rt
}

fn drain_worker_step(
    worker: &mut SessionWorker,
    controls: &mut Vec<WorkerControl>,
    batch: &mut Vec<Event>,
    mutants: AckMutants,
    rt: &mut ReachTracker,
    track_overflow_reach: bool,
) {
    let refusals = worker.drain_controls(controls);
    let acks_before = worker.shared.counters.window_acks.load(Ordering::Relaxed);
    let overflows_before = worker
        .shared
        .counters
        .inbox_overflows
        .load(Ordering::Relaxed);

    let _ = worker.drain_events(batch);

    worker.apply_refusals(&refusals);
    let acks_after = worker.shared.counters.window_acks.load(Ordering::Relaxed);
    let overflows_after = worker
        .shared
        .counters
        .inbox_overflows
        .load(Ordering::Relaxed);
    if overflows_after > overflows_before && acks_after > acks_before {
        if mutants.leak_overflow_ack {
            worker
                .shared
                .counters
                .window_acks
                .fetch_sub(1, Ordering::Relaxed);
        }
        if track_overflow_reach {
            rt.sometimes("overflow_dropped_live_cells", true);
        }
    }
}

fn drain_worker_until_empty(
    worker: &mut SessionWorker,
    controls: &mut Vec<WorkerControl>,
    batch: &mut Vec<Event>,
    mutants: AckMutants,
    rt: &mut ReachTracker,
    track_overflow_reach: bool,
) {
    let mut steps = 0usize;
    while worker.inbox.has_queued_items() {
        steps += 1;
        assert!(
            steps <= MAX_DRAIN_STEPS,
            "SessionWorker drain stalled after {MAX_DRAIN_STEPS} steps with queued items remaining"
        );
        drain_worker_step(worker, controls, batch, mutants, rt, track_overflow_reach);
    }
}

fn run_worker_live_ack_conservation_trial(
    tape: &mut Tape,
    rt: &mut ReachTracker,
    mutants: AckMutants,
) -> bool {
    let action_mask = swarm_mask(tape, 8);
    let fault_mask = swarm_fault_mask(tape, 6);
    tape.show("action_mask", action_mask.bits());
    tape.show("fault_mask", fault_mask.bits());

    let shared = dummy_shared();
    let policy = worker_verify_policy();
    let mut worker = make_cells_worker(&shared, policy, 4096);
    let mut controls = Vec::new();
    let mut batch = Vec::new();

    const SHAPES: &[(u16, u16)] = &[(20, 6), (40, 12), (80, 24)];
    let (mut cols, mut rows) = SHAPES[tape.pick(SHAPES.len() as u64) as usize];
    let mut next_frame_id = 1u64;
    let mut seq = 1u64;
    let mut total_live_pushed = 0u64;

    // 1. Optional pre-session `Backlog` adopted into `worker.inbox` (including early overflow!).
    if tape.bool() {
        let mut early = Backlog::default();
        let tiny_max = 320usize;
        let early_count = 1 + tape.pick(4) as usize;
        for i in 0..early_count {
            let is_full = i == 0;
            let flags = if is_full { cells_flags::FULL } else { 0 };
            let pad = if tape.bool() { 300 } else { 0 };
            let payload = encode_worker_cells_frame(
                if is_full { 1 } else { next_frame_id },
                seq,
                cols,
                rows,
                flags,
                "early",
                pad,
            );
            seq += 10;
            total_live_pushed += 1;
            next_frame_id = if is_full { 2 } else { next_frame_id + 1 };
            early.push(Event::Cells { handle: 1, payload }, tiny_max);
        }
        worker.inbox.adopt(early);
        drain_worker_step(&mut worker, &mut controls, &mut batch, mutants, rt, true);
        if shared.counters.inbox_overflows.load(Ordering::Relaxed) > 0 {
            rt.sometimes("adopted_early_overflow", true);
        }
        if !rt.always(
            "acks_never_exceed_pushed",
            shared.counters.window_acks.load(Ordering::Relaxed) <= total_live_pushed,
        ) {
            return false;
        }
    }

    let steps = 16 + tape.pick(22) as usize;
    for step in 0..steps {
        let op = tape.pick(11);
        match op {
            // Push valid live FULL (possibly resizing).
            0 | 1 => {
                if tape.bool() {
                    (cols, rows) = SHAPES[tape.pick(SHAPES.len() as u64) as usize];
                }
                let mut flags = cells_flags::FULL;
                if tape.bool() {
                    flags |= cells_flags::USES_SYNC;
                }
                let payload =
                    encode_worker_cells_frame(1, seq, cols, rows, flags, "full-screen", 0);
                next_frame_id = 2;
                seq += 10;
                total_live_pushed += 1;
                assert!(worker.inbox.push(Event::Cells { handle: 1, payload }));
            }
            // Push valid live DELTA (sequential, gap, size-mismatch, or heavy URI causing real inbox overflow).
            2 | 3 => {
                let kind = tape.pick(4);
                let (dcols, drows, fid, pad) = match kind {
                    0 => (
                        cols,
                        rows,
                        worker
                            .cells
                            .state
                            .last_frame_id
                            .map_or(next_frame_id, |f| f + 1),
                        if fault_mask.enabled(0) || tape.pick(3) == 0 {
                            2500
                        } else {
                            0
                        },
                    ),
                    1 => (
                        cols,
                        rows,
                        worker.cells.state.last_frame_id.map_or(5, |f| f + 3),
                        0,
                    ),
                    2 => (
                        cols + 1,
                        rows,
                        worker
                            .cells
                            .state
                            .last_frame_id
                            .map_or(next_frame_id, |f| f + 1),
                        0,
                    ),
                    _ => (
                        cols,
                        rows,
                        worker
                            .cells
                            .state
                            .last_frame_id
                            .map_or(next_frame_id, |f| f + 1),
                        0,
                    ),
                };
                let payload =
                    encode_worker_cells_frame(fid, seq, dcols, drows, 0, "delta-row", pad);
                next_frame_id = fid + 1;
                seq += 10;
                total_live_pushed += 1;
                assert!(worker.inbox.push(Event::Cells { handle: 1, payload }));
            }
            // Push malformed non-VIEW bytes: garbage or oversized 4096x4096 header.
            4 => match tape.pick(2) {
                0 => {
                    let garbage = vec![0xba, 0xad, 0xf0, 0x0d, 0x42];
                    assert!(!termd_client::cells_payload_is_view(&garbage));
                    total_live_pushed += 1;
                    assert!(worker.inbox.push(Event::Cells {
                        handle: 1,
                        payload: garbage,
                    }));
                    rt.sometimes("acked_malformed_non_view", true);
                }
                _ => {
                    let big = encode_cells_payload(&CellsFrame {
                        header: CellsHeader {
                            seq,
                            frame_id: 1,
                            cols: 4096,
                            rows: 4096,
                            flags: cells_flags::FULL,
                            cursor_col: 0,
                            cursor_row: 0,
                            cursor_flags: 0,
                            format_ver: CELLS_FORMAT_VER,
                            dirty_row_count: 0,
                        },
                        scroll: None,
                        colors: None,
                        styles: vec![WireStyle::DEFAULT],
                        rows: Vec::new(),
                        clusters: Vec::new(),
                        hyperlinks: None,
                    })
                    .expect("oversized header encodes");
                    assert!(!termd_client::cells_payload_is_view(&big));
                    total_live_pushed += 1;
                    assert!(worker.inbox.push(Event::Cells {
                        handle: 1,
                        payload: big,
                    }));
                    rt.sometimes("acked_malformed_non_view", true);
                }
            },
            // Connection lifecycle + lag + metadata events.
            5 => match tape.pick(4) {
                0 => {
                    if worker.link.conn_state.is_live() {
                        assert!(worker.inbox.push_unbounded(Event::Reconnecting {
                            planned: false,
                            code: None,
                            reason: format!("reconn-{step}"),
                        }));
                    } else if worker.link.pending_live.is_none() {
                        assert!(worker.inbox.push_unbounded(Event::Reconnected {
                            restart: false,
                            instance: Some("inst".to_owned()),
                            generation: Some(1),
                        }));
                    } else {
                        assert!(worker.inbox.push_unbounded(Event::Reconnecting {
                            planned: false,
                            code: None,
                            reason: format!("reconn-again-{step}"),
                        }));
                    }
                }
                1 => {
                    assert!(worker.inbox.push_unbounded(Event::Reconnecting {
                        planned: false,
                        code: None,
                        reason: format!("reconn-seq-{step}"),
                    }));
                    assert!(worker.inbox.push_unbounded(Event::Reconnected {
                        restart: false,
                        instance: Some("inst".to_owned()),
                        generation: Some(1),
                    }));
                }
                2 => {
                    assert!(worker.inbox.push(Event::Lagged {
                        handle: 1,
                        dropped: 7,
                        seq,
                    }));
                }
                _ => {
                    assert!(worker.inbox.push(Event::Bell { handle: 1 }));
                }
            },
            // Controls: visibility toggles, RepaintFailed (including exhausting GAP_REPAINT_TRIES), direct on_gap.
            6 => match tape.pick(3) {
                0 => {
                    let vis = tape.bool();
                    let unsuspend = vis && tape.bool();
                    worker.inbox.push_control(WorkerControl::Visibility {
                        panel_visible: vis,
                        awaiting_unsuspend: unsuspend,
                    });
                    rt.sometimes("visibility_toggled", true);
                }
                1 => {
                    let times = if fault_mask.enabled(1) && worker.gap.wanted {
                        usize::from(GAP_REPAINT_TRIES)
                    } else {
                        1
                    };
                    for _ in 0..times {
                        worker.inbox.push_control(WorkerControl::RepaintFailed);
                        drain_worker_step(
                            &mut worker,
                            &mut controls,
                            &mut batch,
                            mutants,
                            rt,
                            true,
                        );
                    }
                    if !worker.gap.wanted && !worker.cells.state.awaiting_resync && times > 1 {
                        rt.sometimes("gap_exhausted_by_repaint_failed", true);
                    }
                }
                _ => {
                    worker.on_gap();
                    worker.ask_for_owed_screen();
                }
            },
            // Direct targeted probes on the worker's early-return live-delta ack paths.
            7 => {
                drain_worker_until_empty(&mut worker, &mut controls, &mut batch, mutants, rt, true);
                drain_worker_step(&mut worker, &mut controls, &mut batch, mutants, rt, true);
                if !rt.always(
                    "all_live_frames_conserved_at_drain",
                    shared.counters.window_acks.load(Ordering::Relaxed) == total_live_pushed,
                ) {
                    return false;
                }

                let not_may_paint = !worker.may_paint();
                let pending_live_only =
                    worker.link.pending_live.is_some() && !worker.link.conn_state.is_live();
                let awaiting_resync = worker.cells.state.awaiting_resync;
                let acks_before_probe = shared.counters.window_acks.load(Ordering::Relaxed);
                let delta_payload =
                    encode_worker_cells_frame(next_frame_id, seq, cols, rows, 0, "branch-probe", 0);
                next_frame_id += 1;
                seq += 10;
                total_live_pushed += 1;
                assert!(worker.inbox.push(Event::Cells {
                    handle: 1,
                    payload: delta_payload,
                }));
                drain_worker_step(&mut worker, &mut controls, &mut batch, mutants, rt, true);
                let acks_after_probe = shared.counters.window_acks.load(Ordering::Relaxed);
                if acks_after_probe == acks_before_probe + 1 {
                    rt.sometimes("acked_while_not_may_paint", not_may_paint);
                    rt.sometimes("acked_delta_while_pending_live", pending_live_only);
                    rt.sometimes(
                        "acked_delta_dropped_during_resync",
                        !not_may_paint && !pending_live_only && awaiting_resync,
                    );
                }
            }
            // Drain one quantum from `worker.inbox` through real `SessionWorker::drain_events`.
            _ => {
                worker.policy.feed_quantum_bytes = match tape.pick(3) {
                    0 => 256,
                    1 => 1024,
                    _ => usize::MAX,
                };
                drain_worker_step(&mut worker, &mut controls, &mut batch, mutants, rt, true);
            }
        }

        if !rt.always(
            "acks_never_exceed_pushed",
            shared.counters.window_acks.load(Ordering::Relaxed) <= total_live_pushed,
        ) {
            return false;
        }
    }

    // Optional end-of-session close/disconnect with a trailing live frame in flight.
    if fault_mask.enabled(2) {
        if tape.bool() {
            assert!(worker.inbox.push_unbounded(Event::Disconnected {
                restart: false,
                code: None,
                message: "link-lost".to_owned(),
            }));
        } else {
            assert!(worker.inbox.push_unbounded(Event::Closed {
                handle: 1,
                ended: None,
            }));
        }
        let trailing_live =
            encode_worker_cells_frame(next_frame_id, seq, cols, rows, 0, "after-close", 0);
        total_live_pushed += 1;
        assert!(worker.inbox.push(Event::Cells {
            handle: 1,
            payload: trailing_live,
        }));
    }

    // Final full drain (including one trailing drain for empty-queue `dropped_live_cells`).
    worker.policy.feed_quantum_bytes = usize::MAX;
    drain_worker_until_empty(&mut worker, &mut controls, &mut batch, mutants, rt, true);
    drain_worker_step(&mut worker, &mut controls, &mut batch, mutants, rt, true);

    if !rt.always(
        "acks_never_exceed_pushed",
        shared.counters.window_acks.load(Ordering::Relaxed) <= total_live_pushed,
    ) {
        return false;
    }
    rt.always(
        "all_live_frames_conserved_at_drain",
        shared.counters.window_acks.load(Ordering::Relaxed) == total_live_pushed,
    )
}

fn run_worker_view_no_ack_trial(
    tape: &mut Tape,
    rt: &mut ReachTracker,
    mutants: AckMutants,
) -> bool {
    let fault_mask = swarm_fault_mask(tape, 4);
    tape.show("fault_mask", fault_mask.bits());

    let shared = dummy_shared();
    let policy = worker_verify_policy();
    let mut worker = make_cells_worker(&shared, policy, 1024);
    let mut controls = Vec::new();
    let mut batch = Vec::new();

    const SHAPES: &[(u16, u16)] = &[(20, 6), (40, 12), (80, 24)];
    let (mut cols, mut rows) = SHAPES[tape.pick(SHAPES.len() as u64) as usize];
    let mut next_frame_id = 1u64;
    let mut seq = 1u64;
    let mut total_live_pushed = 0u64;

    // Optional early `Backlog` containing `VIEW` frames (possibly overflowing alongside live frames).
    if tape.bool() {
        let mut early = Backlog::default();
        let tiny_max = 320usize;
        let view_payload = encode_worker_cells_frame(
            1,
            seq,
            cols,
            rows,
            cells_flags::FULL | cells_flags::VIEW,
            "early-view",
            300,
        );
        seq += 10;
        assert!(termd_client::cells_payload_is_view(&view_payload));
        early.push(
            Event::Cells {
                handle: 1,
                payload: view_payload,
            },
            tiny_max,
        );
        if tape.bool() {
            let live_payload =
                encode_worker_cells_frame(1, seq, cols, rows, cells_flags::FULL, "early-live", 300);
            seq += 10;
            next_frame_id = 2;
            total_live_pushed += 1;
            early.push(
                Event::Cells {
                    handle: 1,
                    payload: live_payload,
                },
                tiny_max,
            );
        }
        worker.inbox.adopt(early);
        drain_worker_until_empty(&mut worker, &mut controls, &mut batch, mutants, rt, false);
        drain_worker_step(&mut worker, &mut controls, &mut batch, mutants, rt, false);
        if !rt.always(
            "acks_equal_live_only",
            shared.counters.window_acks.load(Ordering::Relaxed) == total_live_pushed,
        ) {
            return false;
        }
    }

    let steps = 14 + tape.pick(18) as usize;
    for step in 0..steps {
        let op = tape.pick(8);
        match op {
            // Isolated valid `FULL | VIEW` probe: drain first, push VIEW, drain, assert 0 acks added.
            0 | 1 => {
                drain_worker_until_empty(
                    &mut worker,
                    &mut controls,
                    &mut batch,
                    mutants,
                    rt,
                    false,
                );
                drain_worker_step(&mut worker, &mut controls, &mut batch, mutants, rt, false);
                let not_may_paint = !worker.may_paint();
                let awaiting_resync = worker.cells.state.awaiting_resync;
                let acks_before = shared.counters.window_acks.load(Ordering::Relaxed);
                let payload = encode_worker_cells_frame(
                    1,
                    seq,
                    cols,
                    rows,
                    cells_flags::FULL | cells_flags::VIEW,
                    "scrollback-view",
                    0,
                );
                seq += 10;
                assert!(termd_client::cells_payload_is_view(&payload));
                assert!(worker.inbox.push(Event::Cells { handle: 1, payload }));
                drain_worker_until_empty(
                    &mut worker,
                    &mut controls,
                    &mut batch,
                    mutants,
                    rt,
                    false,
                );
                if mutants.ack_view_frame {
                    worker.ack_cells(1);
                }
                let acks_after = shared.counters.window_acks.load(Ordering::Relaxed);
                if !rt.always("view_never_acks", acks_after == acks_before) {
                    return false;
                }
                rt.sometimes("valid_view_frame_no_ack", true);
                rt.sometimes("view_during_not_may_paint_no_ack", not_may_paint);
                rt.sometimes("view_during_resync_no_ack", awaiting_resync);
            }
            // Isolated malformed/truncated `VIEW` probe: header carries VIEW bit, decode fails, 0 acks.
            2 => {
                drain_worker_until_empty(
                    &mut worker,
                    &mut controls,
                    &mut batch,
                    mutants,
                    rt,
                    false,
                );
                drain_worker_step(&mut worker, &mut controls, &mut batch, mutants, rt, false);
                let acks_before = shared.counters.window_acks.load(Ordering::Relaxed);
                let mut truncated_view = encode_worker_cells_frame(
                    1,
                    seq,
                    cols,
                    rows,
                    cells_flags::FULL | cells_flags::VIEW,
                    "truncated-view",
                    0,
                );
                seq += 10;
                truncated_view.truncate(33);
                assert!(termd_client::cells_payload_is_view(&truncated_view));
                assert!(worker.inbox.push(Event::Cells {
                    handle: 1,
                    payload: truncated_view,
                }));
                drain_worker_until_empty(
                    &mut worker,
                    &mut controls,
                    &mut batch,
                    mutants,
                    rt,
                    false,
                );
                let acks_after = shared.counters.window_acks.load(Ordering::Relaxed);
                if !rt.always("view_never_acks", acks_after == acks_before) {
                    return false;
                }
                rt.sometimes("malformed_view_frame_no_ack", true);
            }
            // Oversized `VIEW` frames causing inbox overflow eviction: evicted VIEW frames add 0 acks.
            3 => {
                drain_worker_until_empty(
                    &mut worker,
                    &mut controls,
                    &mut batch,
                    mutants,
                    rt,
                    false,
                );
                drain_worker_step(&mut worker, &mut controls, &mut batch, mutants, rt, false);
                let acks_before = shared.counters.window_acks.load(Ordering::Relaxed);
                let v1 = encode_worker_cells_frame(
                    1,
                    seq,
                    cols,
                    rows,
                    cells_flags::FULL | cells_flags::VIEW,
                    "big-view-1",
                    900,
                );
                seq += 10;
                let v2 = encode_worker_cells_frame(
                    1,
                    seq,
                    cols,
                    rows,
                    cells_flags::FULL | cells_flags::VIEW,
                    "big-view-2",
                    900,
                );
                seq += 10;
                assert!(termd_client::cells_payload_is_view(&v1));
                assert!(termd_client::cells_payload_is_view(&v2));
                assert!(worker.inbox.push(Event::Cells {
                    handle: 1,
                    payload: v1,
                }));
                assert!(worker.inbox.push(Event::Cells {
                    handle: 1,
                    payload: v2,
                }));
                drain_worker_until_empty(
                    &mut worker,
                    &mut controls,
                    &mut batch,
                    mutants,
                    rt,
                    false,
                );
                drain_worker_step(&mut worker, &mut controls, &mut batch, mutants, rt, false);
                let acks_after = shared.counters.window_acks.load(Ordering::Relaxed);
                if !rt.always("view_never_acks", acks_after == acks_before) {
                    return false;
                }
                rt.sometimes("view_evicted_on_overflow_no_ack", true);
            }
            // Interleave a live frame so VIEW frames are tested alongside real window accounting.
            4 => {
                if tape.bool() {
                    (cols, rows) = SHAPES[tape.pick(SHAPES.len() as u64) as usize];
                }
                let is_full = tape.bool();
                let fid = if is_full { 1 } else { next_frame_id };
                let flags = if is_full { cells_flags::FULL } else { 0 };
                let payload = encode_worker_cells_frame(fid, seq, cols, rows, flags, "live", 0);
                next_frame_id = fid + 1;
                seq += 10;
                total_live_pushed += 1;
                assert!(worker.inbox.push(Event::Cells { handle: 1, payload }));
            }
            // Connection state transitions (Reconnecting / Reconnected / Lagged).
            5 => match tape.pick(3) {
                0 => {
                    assert!(worker.inbox.push_unbounded(Event::Reconnecting {
                        planned: false,
                        code: None,
                        reason: format!("view-reconn-{step}"),
                    }));
                }
                1 => {
                    assert!(worker.inbox.push_unbounded(Event::Reconnected {
                        restart: false,
                        instance: Some("inst".to_owned()),
                        generation: Some(1),
                    }));
                }
                _ => {
                    assert!(worker.inbox.push(Event::Lagged {
                        handle: 1,
                        dropped: 3,
                        seq,
                    }));
                }
            },
            // Visibility toggle or forced resync gap.
            6 => {
                if tape.bool() {
                    worker.inbox.push_control(WorkerControl::Visibility {
                        panel_visible: tape.bool(),
                        awaiting_unsuspend: false,
                    });
                } else {
                    worker.cells.state.on_frames_dropped();
                }
            }
            // Drain step.
            _ => {
                drain_worker_step(&mut worker, &mut controls, &mut batch, mutants, rt, false);
            }
        }
    }

    // Trailing `VIEW` frame after close/disconnect must never ack.
    drain_worker_until_empty(&mut worker, &mut controls, &mut batch, mutants, rt, false);
    drain_worker_step(&mut worker, &mut controls, &mut batch, mutants, rt, false);
    if !rt.always(
        "acks_equal_live_only",
        shared.counters.window_acks.load(Ordering::Relaxed) == total_live_pushed,
    ) {
        return false;
    }
    if tape.bool() {
        assert!(worker.inbox.push_unbounded(Event::Disconnected {
            restart: false,
            code: None,
            message: "view-link-lost".to_owned(),
        }));
    } else {
        assert!(worker.inbox.push_unbounded(Event::Closed {
            handle: 1,
            ended: None,
        }));
    }
    let acks_before_closed_view = shared.counters.window_acks.load(Ordering::Relaxed);
    let trailing_view = encode_worker_cells_frame(
        1,
        seq + 10,
        cols,
        rows,
        cells_flags::FULL | cells_flags::VIEW,
        "view-after-close",
        0,
    );
    assert!(worker.inbox.push(Event::Cells {
        handle: 1,
        payload: trailing_view,
    }));
    drain_worker_until_empty(&mut worker, &mut controls, &mut batch, mutants, rt, false);
    drain_worker_step(&mut worker, &mut controls, &mut batch, mutants, rt, false);
    let acks_after_closed_view = shared.counters.window_acks.load(Ordering::Relaxed);
    if !rt.always(
        "view_never_acks",
        acks_after_closed_view == acks_before_closed_view,
    ) {
        return false;
    }
    rt.sometimes("view_after_close_no_ack", true);
    rt.always(
        "acks_equal_live_only",
        acks_after_closed_view == total_live_pushed,
    )
}

/// Promise: Every live non-`VIEW` `CELLS` frame pushed into a real [`SessionInbox`] +
/// [`SessionWorker`] is counted by `SessionWorker::ack_cells` into `shared.window_acks` **exactly
/// once** across every path (valid `FULL`/`DELTA`, gap/size-mismatch drops, resync/lag drops,
/// malformed/oversized bytes, inbox overflow drops, early `Backlog::adopt`, `!may_paint()`
/// reconnect/disconnect/close, visibility toggles, and `RepaintFailed`). Live `AckQueue`
/// Unix-socket `FRAME_ACK` delivery is verified separately in `tests/cells_session.rs` and
/// `tests/frame_pace.rs`.
///
/// Method: ShortLex + Groce swarm-masked `Tape` PBT with `ReachTracker` driving real
/// [`Backlog`], [`SessionInbox`], and [`SessionWorker`] synchronously in-process (`hub_weak: Weak::new()`).
#[test]
fn every_live_cells_frame_is_acked_exactly_once() {
    let template = live_ack_conservation_reach_template();
    let mut campaign_reach = template.clone();
    let opts = TrialOptions {
        name: "worker_live_ack_conservation".to_owned(),
        seed: 0x51a7_ac01,
        trials: 120,
        shrink_replays: 256,
        ..TrialOptions::default()
    };
    let proof = pbt::check(&opts, |tape| {
        let mut rt = template.clone();
        let ok = run_worker_live_ack_conservation_trial(tape, &mut rt, AckMutants::default());
        if !tape.is_rejected() && ok && !rt.failed() {
            campaign_reach.merge(&rt);
        }
        ok && !rt.failed()
    });
    proof.assert_ok();
    campaign_reach.assert_all();
}

/// Promise: `VIEW` (`FULL | VIEW`) scrollback `CELLS` frames — valid, truncated/malformed,
/// adopted from early `Backlog`, evicted on inbox overflow, or delivered during disconnect /
/// resync / hidden / close — **never** consume or ack in-flight window slots.
///
/// Method: ShortLex + Groce swarm-masked `Tape` PBT with `ReachTracker` driving real
/// [`Backlog`], [`SessionInbox`], and [`SessionWorker`] synchronously in-process.
#[test]
fn view_cells_frames_never_consume_or_ack_window_slots() {
    let template = view_never_acks_reach_template();
    let mut campaign_reach = template.clone();
    let opts = TrialOptions {
        name: "worker_view_never_acks".to_owned(),
        seed: 0x51a7_a01e,
        trials: 100,
        shrink_replays: 256,
        ..TrialOptions::default()
    };
    let proof = pbt::check(&opts, |tape| {
        let mut rt = template.clone();
        let ok = run_worker_view_no_ack_trial(tape, &mut rt, AckMutants::default());
        if !tape.is_rejected() && ok && !rt.failed() {
            campaign_reach.merge(&rt);
        }
        ok && !rt.failed()
    });
    proof.assert_ok();
    campaign_reach.assert_all();
}

// ═══════════════════════════════════════════════════════════════════════════════════════════════
// 2. Real `SessionWorker` DEC 2026 / `USES_SYNC` Clear-Hold & Anti-Tear Verification
// ═══════════════════════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Copy, Debug, Default)]
struct ClearHoldMutants {
    drop_clear_hold_before_publish: bool,
    restore_clear_hold_after_timeout: bool,
}

fn clear_hold_reach_template() -> ReachTracker {
    let mut rt = ReachTracker::new();
    for name in [
        "clear_hold_blocks_blank_flash",
        "sync_active_blocks_half_frame",
        "redraw_releases_clear_hold_immediately",
        "never_stalls_past_timeout",
        "hidden_never_arms_hold",
        "meta_publishes_without_flashing_screen",
    ] {
        rt.expect(ReachKind::Always, name);
    }
    for name in [
        "clear_hold_armed",
        "clear_hold_released_by_plain_redraw",
        "clear_hold_released_by_uses_sync_redraw",
        "clear_hold_released_by_timeout",
        "post_timeout_plain_clear_publishes_immediately",
        "sync_active_held_then_closed",
        "sync_active_released_by_timeout",
        "meta_published_during_clear_hold",
        "resize_full_released_clear_hold",
        "hidden_skipped_clear_hold",
        "reveal_cleared_hold_and_published",
    ] {
        rt.expect(ReachKind::Sometimes, name);
    }
    rt
}

fn published_has_visible_text(shared: &Arc<SessionShared>) -> bool {
    let slot = shared.published.lock().unwrap();
    screen_text::has_visible_text(&slot.screen)
}

fn run_worker_clear_hold_trial(
    tape: &mut Tape,
    rt: &mut ReachTracker,
    mutants: ClearHoldMutants,
) -> bool {
    let fault_mask = swarm_fault_mask(tape, 4);
    tape.show("fault_mask", fault_mask.bits());

    let shared = dummy_shared();
    let policy = worker_verify_policy();
    let mut worker = make_cells_worker(&shared, policy, 4096);
    let t0 = Instant::now();
    let mut clock_ms = 0u64;
    let at = |ms: u64| t0 + Duration::from_millis(ms);

    let (mut cols, mut rows) = (80u16, 24u16);
    let mut seq = 1u64;
    let mut state_ver = 1u64;

    // Seed an initial live visible screen with text so every trial starts from a realistic painted panel.
    // When bit 3 (`USES_SYNC` redraws) is off, start from a `USES_SYNC` initial frame to model a
    // sync-using TUI exiting back to a plain shell.
    let init_line = "A".repeat(40);
    worker.on_state_at(make_worker_state_event(state_ver, cols, rows, false), at(0));
    let init_uses_sync = !fault_mask.enabled(3) || tape.bool();
    let init_flags = if init_uses_sync {
        cells_flags::FULL | cells_flags::USES_SYNC
    } else {
        cells_flags::FULL
    };
    let init_payload = encode_worker_cells_frame(1, seq, cols, rows, init_flags, &init_line, 0);
    let mut next_frame_id = 2u64;
    seq += 10;
    worker.on_cells_at(&init_payload, at(0));
    let dec0 = step_real_worker_publish(&mut worker, at(0), mutants);
    if dec0 != PublishStepOutcome::PublishedScreen || !published_has_visible_text(&shared) {
        return false;
    }

    let mut clear_hold_armed_at: Option<u64> = None;
    let mut sync_hold_armed_at: Option<u64> = None;
    let mut last_resize_at: Option<u64> = None;
    let mut clear_hold_timed_out_once = false;

    // Build this trial's active operation table from the Groce `fault_mask`:
    // core ops explore blank clears, plain redraws, metadata bells, and synthetic clock advances;
    // fault bits add Resize (0), `SYNC_ACTIVE` (1), Visibility hide/show (2), and repeated
    // `USES_SYNC` redraws (3).
    let mut enabled_ops: Vec<u8> = vec![0, 1, 3, 7];
    if fault_mask.enabled(0) {
        enabled_ops.push(4);
    }
    if fault_mask.enabled(1) {
        enabled_ops.push(5);
    }
    if fault_mask.enabled(2) {
        enabled_ops.push(6);
    }
    if fault_mask.enabled(3) {
        enabled_ops.push(2);
    }

    let steps = 20 + tape.pick(24) as usize;
    for step in 0..steps {
        let now = at(clock_ms);
        let op = enabled_ops[tape.pick(enabled_ops.len() as u64) as usize];
        match op {
            // 0. Non-lifecycle blank clear frame (same-size FULL or DELTA emptying row 0).
            0 => {
                let was_visible = worker.visible();
                let uses_sync_before = worker.hold.uses_sync_frames;
                let prev_sync = worker.sync_active();
                let prev_working_has_text = screen_text::has_visible_text(&worker.working_screen);
                let prev_pub_has_text = published_has_visible_text(&shared);
                let was_clear_hold = worker.hold.clear_awaits_frame;

                let use_full = tape.bool();
                let is_lifecycle = use_full && worker.hold.unsuspend_screen_due;
                let fid = if use_full { 1 } else { next_frame_id };
                let with_uses_sync = fault_mask.enabled(3) && tape.pick(4) == 2;
                let mut flags = if use_full { cells_flags::FULL } else { 0 };
                if with_uses_sync {
                    flags |= cells_flags::USES_SYNC;
                }
                let blank_text = if use_full { "" } else { " " };
                let payload = encode_worker_cells_frame(fid, seq, cols, rows, flags, blank_text, 0);
                next_frame_id = fid + 1;
                seq += 10;
                worker.on_cells_at(&payload, now);

                let expected_clear_hold = !is_lifecycle
                    && (uses_sync_before || with_uses_sync)
                    && !prev_sync
                    && prev_working_has_text
                    && !was_clear_hold;

                if was_visible && expected_clear_hold {
                    let dec = step_real_worker_publish(&mut worker, now, mutants);
                    // Must NEVER publish the blank screen right away (WaitUntil, or PublishedMeta
                    // leaving `published.screen` intact with visible text!).
                    let held_ok = worker.hold.clear_awaits_frame
                        && !matches!(dec, PublishStepOutcome::PublishedScreen)
                        && (!prev_pub_has_text || published_has_visible_text(&shared));
                    if !rt.always("clear_hold_blocks_blank_flash", held_ok) {
                        return false;
                    }
                    // If `PublishedMeta` drained metadata, the follow-up decision must be `WaitUntil`.
                    let dec2 = if dec == PublishStepOutcome::PublishedMeta {
                        step_real_worker_publish(&mut worker, now, mutants)
                    } else {
                        dec
                    };
                    if !rt.always(
                        "clear_hold_blocks_blank_flash",
                        matches!(dec2, PublishStepOutcome::WaitUntil(_))
                            && (!prev_pub_has_text || published_has_visible_text(&shared)),
                    ) {
                        return false;
                    }
                    clear_hold_armed_at.get_or_insert(clock_ms);
                    rt.sometimes("clear_hold_armed", true);
                } else if !was_visible {
                    let dec = step_real_worker_publish(&mut worker, now, mutants);
                    let hidden_ok = !matches!(dec, PublishStepOutcome::WaitUntil(_))
                        && !worker
                            .coalescer
                            .sync_timed_out(now + Duration::from_secs(10));
                    if !rt.always("hidden_never_arms_hold", hidden_ok) {
                        return false;
                    }
                    rt.sometimes(
                        "hidden_skipped_clear_hold",
                        uses_sync_before && prev_working_has_text,
                    );
                } else {
                    // Visible plain clear when `!uses_sync_frames` (e.g. after a previous timeout!)
                    // should publish immediately outside resize holds.
                    let in_resize_hold =
                        last_resize_at.is_some_and(|r| clock_ms < r + WORKER_RESIZE_MAX_MS);
                    let dec = step_real_worker_publish(&mut worker, now, mutants);
                    if !uses_sync_before
                        && !with_uses_sync
                        && !prev_sync
                        && prev_working_has_text
                        && !in_resize_hold
                        && clear_hold_timed_out_once
                    {
                        rt.sometimes(
                            "post_timeout_plain_clear_publishes_immediately",
                            dec == PublishStepOutcome::PublishedScreen
                                && !worker.hold.clear_awaits_frame,
                        );
                    }
                    if dec == PublishStepOutcome::PublishedScreen {
                        clear_hold_armed_at = None;
                        sync_hold_armed_at = None;
                    }
                }
            }
            // 1. Plain redraw frame (`USES_SYNC = 0, SYNC_ACTIVE = 0`) with visible text.
            1 => {
                let was_clear_hold = worker.hold.clear_awaits_frame;
                let was_sync = worker.sync_active();
                let was_visible = worker.visible();
                let in_resize_hold =
                    last_resize_at.is_some_and(|r| clock_ms < r + WORKER_RESIZE_MAX_MS);
                let line = format!("{}{}", "R".repeat(36), step % 10);
                let payload =
                    encode_worker_cells_frame(next_frame_id, seq, cols, rows, 0, &line, 0);
                next_frame_id += 1;
                seq += 10;
                worker.on_cells_at(&payload, now);

                let dec = step_real_worker_publish(&mut worker, now, mutants);
                if was_clear_hold {
                    let immediate_expected = was_visible && !in_resize_hold;
                    let ok = !worker.hold.clear_awaits_frame
                        && (!immediate_expected
                            || (dec == PublishStepOutcome::PublishedScreen
                                && published_has_visible_text(&shared)));
                    if !rt.always("redraw_releases_clear_hold_immediately", ok) {
                        return false;
                    }
                    clear_hold_armed_at = None;
                    rt.sometimes("clear_hold_released_by_plain_redraw", immediate_expected);
                } else if was_sync && was_visible {
                    // Closing edge (`prev_sync && !next_sync`) skips resize quiet and publishes at once!
                    let ok = !worker.sync_active()
                        && dec == PublishStepOutcome::PublishedScreen
                        && published_has_visible_text(&shared);
                    if !rt.always("redraw_releases_clear_hold_immediately", ok) {
                        return false;
                    }
                    sync_hold_armed_at = None;
                    rt.sometimes("sync_active_held_then_closed", true);
                } else if !was_visible {
                    let hidden_ok = !matches!(dec, PublishStepOutcome::WaitUntil(_))
                        && !worker
                            .coalescer
                            .sync_timed_out(now + Duration::from_secs(10));
                    if !rt.always("hidden_never_arms_hold", hidden_ok) {
                        return false;
                    }
                } else if dec == PublishStepOutcome::PublishedScreen {
                    clear_hold_armed_at = None;
                    sync_hold_armed_at = None;
                }
            }
            // 2. Atomic `USES_SYNC` redraw with visible text (`SYNC_ACTIVE = 0`).
            2 => {
                let was_clear_hold = worker.hold.clear_awaits_frame;
                let was_visible = worker.visible();
                let line = format!("{}{}", "U".repeat(36), step % 10);
                let use_full = tape.bool();
                let fid = if use_full { 1 } else { next_frame_id };
                let flags = cells_flags::USES_SYNC | if use_full { cells_flags::FULL } else { 0 };
                let payload = encode_worker_cells_frame(fid, seq, cols, rows, flags, &line, 0);
                next_frame_id = fid + 1;
                seq += 10;
                worker.on_cells_at(&payload, now);

                if was_clear_hold && !worker.sync_active() {
                    let released = !worker.hold.clear_awaits_frame;
                    let dec = step_real_worker_publish(&mut worker, now, mutants);
                    let ok = released
                        && (!was_visible
                            || (dec == PublishStepOutcome::PublishedScreen
                                && published_has_visible_text(&shared)));
                    if !rt.always("redraw_releases_clear_hold_immediately", ok) {
                        return false;
                    }
                    clear_hold_armed_at = None;
                    rt.sometimes("clear_hold_released_by_uses_sync_redraw", was_visible);
                } else {
                    let dec = step_real_worker_publish(&mut worker, now, mutants);
                    if !was_visible {
                        let hidden_ok = !matches!(dec, PublishStepOutcome::WaitUntil(_))
                            && !worker
                                .coalescer
                                .sync_timed_out(now + Duration::from_secs(10));
                        if !rt.always("hidden_never_arms_hold", hidden_ok) {
                            return false;
                        }
                    } else if dec == PublishStepOutcome::PublishedScreen {
                        clear_hold_armed_at = None;
                        sync_hold_armed_at = None;
                    }
                }
            }
            // 3. Metadata event (`Event::Bell`) during active hold: must publish meta without touching screen!
            3 => {
                let was_held = worker.visible()
                    && (clear_hold_armed_at.is_some() || sync_hold_armed_at.is_some());
                let (gen_before, bell_before, text_before) = {
                    let slot = shared.published.lock().unwrap();
                    (
                        slot.screen.generation,
                        slot.meta.bell_total,
                        screen_text::has_visible_text(&slot.screen),
                    )
                };
                worker.on_event(Event::Bell { handle: 1 });
                let dec = step_real_worker_publish(&mut worker, now, mutants);
                if was_held && dec == PublishStepOutcome::PublishedMeta {
                    let (gen_after, bell_after, text_after) = {
                        let slot = shared.published.lock().unwrap();
                        (
                            slot.screen.generation,
                            slot.meta.bell_total,
                            screen_text::has_visible_text(&slot.screen),
                        )
                    };
                    let meta_ok = gen_after == gen_before
                        && bell_after == bell_before + 1
                        && text_after == text_before;
                    if !rt.always("meta_publishes_without_flashing_screen", meta_ok) {
                        return false;
                    }
                    rt.sometimes(
                        "meta_published_during_clear_hold",
                        worker.hold.clear_awaits_frame,
                    );
                } else if dec == PublishStepOutcome::PublishedScreen {
                    clear_hold_armed_at = None;
                    sync_hold_armed_at = None;
                }
            }
            // 4. Resize (`note_resize` + `on_state_at` + optional immediate resized `CELLS (FULL)`).
            4 => {
                let was_clear_hold = worker.hold.clear_awaits_frame;
                let was_visible = worker.visible();
                let next_cols = if cols == 80 { 96 } else { 80 };
                let next_rows = if rows == 24 { 28 } else { 24 };
                state_ver += 1;
                worker.coalescer.note_resize(now);
                worker.hold.text_at_resize = worker.text_weight();
                worker.hold.output_since_resize_ask = false;
                worker.on_state_at(
                    make_worker_state_event(state_ver, next_cols, next_rows, false),
                    now,
                );
                last_resize_at = Some(clock_ms);

                if tape.pick(3) != 0 {
                    cols = next_cols;
                    rows = next_rows;
                    let line = format!("{}resize", "Z".repeat(34));
                    let payload =
                        encode_worker_cells_frame(1, seq, cols, rows, cells_flags::FULL, &line, 0);
                    next_frame_id = 2;
                    seq += 10;
                    worker.on_cells_at(&payload, now);
                    let dec = step_real_worker_publish(&mut worker, now, mutants);
                    if was_visible {
                        let ok = !worker.hold.clear_awaits_frame
                            && dec == PublishStepOutcome::PublishedScreen
                            && published_has_visible_text(&shared);
                        if !rt.always("redraw_releases_clear_hold_immediately", ok) {
                            return false;
                        }
                        clear_hold_armed_at = None;
                        sync_hold_armed_at = None;
                        rt.sometimes("resize_full_released_clear_hold", was_clear_hold);
                    }
                } else {
                    let dec = step_real_worker_publish(&mut worker, now, mutants);
                    if dec == PublishStepOutcome::PublishedScreen {
                        clear_hold_armed_at = None;
                        sync_hold_armed_at = None;
                    }
                }
            }
            // 5. Open or continue `SYNC_ACTIVE = 1` (mid-sync half frame).
            5 => {
                let was_visible = worker.visible();
                let already_timed_out = worker.coalescer.sync_timed_out(now);
                let half_text = if tape.bool() { "" } else { "half-sync" };
                let payload = encode_worker_cells_frame(
                    next_frame_id,
                    seq,
                    cols,
                    rows,
                    cells_flags::SYNC_ACTIVE | cells_flags::USES_SYNC,
                    half_text,
                    0,
                );
                next_frame_id += 1;
                seq += 10;
                worker.on_cells_at(&payload, now);
                clear_hold_armed_at = None;

                let dec = step_real_worker_publish(&mut worker, now, mutants);
                if was_visible && !already_timed_out {
                    let held = !matches!(dec, PublishStepOutcome::PublishedScreen);
                    if !rt.always("sync_active_blocks_half_frame", held) {
                        return false;
                    }
                    sync_hold_armed_at.get_or_insert(clock_ms);
                } else if !was_visible {
                    let hidden_ok = !matches!(dec, PublishStepOutcome::WaitUntil(_))
                        && !worker
                            .coalescer
                            .sync_timed_out(now + Duration::from_secs(10));
                    if !rt.always("hidden_never_arms_hold", hidden_ok) {
                        return false;
                    }
                } else if dec == PublishStepOutcome::PublishedScreen {
                    sync_hold_armed_at = None;
                }
            }
            // 6. Visibility hide / reveal toggle (`on_visibility`).
            6 => {
                if worker.visible() {
                    worker.on_visibility(false, false);
                    let dec = step_real_worker_publish(&mut worker, now, mutants);
                    let hidden_ok = !matches!(dec, PublishStepOutcome::WaitUntil(_))
                        && !worker
                            .coalescer
                            .sync_timed_out(now + Duration::from_secs(10));
                    if !rt.always("hidden_never_arms_hold", hidden_ok) {
                        return false;
                    }
                    clear_hold_armed_at = None;
                    sync_hold_armed_at = None;
                } else {
                    let awaiting_unsuspend = tape.bool();
                    worker.on_visibility(true, awaiting_unsuspend);
                    if !rt.always("hidden_never_arms_hold", !worker.hold.clear_awaits_frame) {
                        return false;
                    }
                    if awaiting_unsuspend && tape.bool() {
                        let line = format!("{}unsuspend", "W".repeat(30));
                        let payload = encode_worker_cells_frame(
                            1,
                            seq,
                            cols,
                            rows,
                            cells_flags::FULL,
                            &line,
                            0,
                        );
                        next_frame_id = 2;
                        seq += 10;
                        worker.on_cells_at(&payload, now);
                    }
                    let dec = step_real_worker_publish(&mut worker, now, mutants);
                    if dec == PublishStepOutcome::PublishedScreen {
                        clear_hold_armed_at = None;
                        sync_hold_armed_at = None;
                        rt.sometimes("reveal_cleared_hold_and_published", true);
                    }
                }
            }
            // 7. Advance synthetic clock and step `step_publish`, enforcing bounded timeouts!
            _ => {
                let dt = match tape.pick(4) {
                    0 => 10,
                    1 => 20,
                    2 => WORKER_SYNC_TIMEOUT_MS,
                    _ => WORKER_SYNC_TIMEOUT_MS,
                };
                clock_ms += dt;
                let later = at(clock_ms);
                let was_clear_hold = worker.hold.clear_awaits_frame;
                let was_sync = worker.sync_active();
                let clear_past_due = clear_hold_armed_at
                    .is_some_and(|armed| clock_ms >= armed + WORKER_SYNC_TIMEOUT_MS)
                    && last_resize_at.is_none_or(|r| clock_ms >= r + WORKER_RESIZE_MAX_MS);
                let sync_past_due = sync_hold_armed_at
                    .is_some_and(|armed| clock_ms >= armed + WORKER_SYNC_TIMEOUT_MS)
                    && last_resize_at.is_none_or(|r| clock_ms >= r + WORKER_RESIZE_MAX_MS);

                let dec = step_real_worker_publish(&mut worker, later, mutants);
                if worker.visible() && clear_past_due {
                    let released_ok = dec == PublishStepOutcome::PublishedScreen
                        && !worker.hold.clear_awaits_frame
                        && (was_sync || !worker.hold.uses_sync_frames);
                    if !rt.always("never_stalls_past_timeout", released_ok) {
                        return false;
                    }
                    clear_hold_armed_at = None;
                    clear_hold_timed_out_once = true;
                    rt.sometimes("clear_hold_released_by_timeout", was_clear_hold);
                } else if worker.visible() && sync_past_due {
                    let released_ok = dec == PublishStepOutcome::PublishedScreen;
                    if !rt.always("never_stalls_past_timeout", released_ok) {
                        return false;
                    }
                    sync_hold_armed_at = None;
                    rt.sometimes("sync_active_released_by_timeout", was_sync);
                } else if dec == PublishStepOutcome::PublishedScreen {
                    if was_clear_hold && !worker.hold.clear_awaits_frame {
                        clear_hold_timed_out_once = true;
                        rt.sometimes("clear_hold_released_by_timeout", true);
                    }
                    clear_hold_armed_at = None;
                    sync_hold_armed_at = None;
                }
            }
        }
    }

    // End-of-trial liveness drain: any active hold on a visible terminal MUST release once
    // `sync_timeout + resize_redraw_max` elapses (never stalls permanently).
    if worker.visible() && (clear_hold_armed_at.is_some() || sync_hold_armed_at.is_some()) {
        clock_ms += WORKER_SYNC_TIMEOUT_MS + WORKER_RESIZE_MAX_MS;
        let end_now = at(clock_ms);
        let was_clear = worker.hold.clear_awaits_frame;
        let was_sync = worker.sync_active();
        let dec = step_real_worker_publish(&mut worker, end_now, mutants);
        let drained_ok = matches!(
            dec,
            PublishStepOutcome::PublishedScreen | PublishStepOutcome::Idle(_)
        ) && !worker.hold.clear_awaits_frame
            && (!was_clear || was_sync || !worker.hold.uses_sync_frames);
        if !rt.always("never_stalls_past_timeout", drained_ok) {
            return false;
        }
        if was_clear {
            rt.sometimes("clear_hold_released_by_timeout", true);
        }
        if was_sync {
            rt.sometimes("sync_active_released_by_timeout", true);
        }
    }

    true
}

/// Promise: Under a sync-using program (`USES_SYNC` / `SYNC_ACTIVE`), real [`SessionWorker`]
/// holds cleared non-empty screens and half-drawn `SYNC_ACTIVE` frames without flashing blank,
/// publishes metadata without touching the held screen, releases immediately on valid redraws or
/// lifecycle boundaries, never arms holds when hidden, and never stalls past `sync_timeout`
/// (resetting `uses_sync_frames` on clear-hold timeout so plain shell clears do not lag).
///
/// Method: ShortLex + Groce swarm-masked `Tape` PBT with `ReachTracker` driving real
/// [`SessionWorker`] (`on_cells_at`, `step_publish`, `decide`, `publish`, `on_visibility`,
/// `on_state_at`, and `Coalescer`) with synthetic `Instant` offsets and zero real sleeps.
#[test]
fn sync_clear_hold_never_flashes_blank_or_stalls_past_timeout() {
    let template = clear_hold_reach_template();
    let mut campaign_reach = template.clone();
    let opts = TrialOptions {
        name: "worker_sync_clear_hold".to_owned(),
        seed: 0x51a7_c1ea,
        trials: 160,
        shrink_replays: 256,
        ..TrialOptions::default()
    };
    let proof = pbt::check(&opts, |tape| {
        let mut rt = template.clone();
        let ok = run_worker_clear_hold_trial(tape, &mut rt, ClearHoldMutants::default());
        if !tape.is_rejected() && ok && !rt.failed() {
            campaign_reach.merge(&rt);
        }
        ok && !rt.failed()
    });
    proof.assert_ok();
    campaign_reach.assert_all();
}

/// Promise: When the inbox closes while a screen publish is held (`alive == false`), real
/// [`SessionWorker::step_publish`] flushes the held screen and returns [`PublishStepOutcome::Exit`];
/// when idle and `closed`, it returns [`PublishStepOutcome::Exit`] without waiting.
///
/// Method: direct calls to production [`SessionWorker::step_publish`].
#[test]
fn step_publish_flushes_held_screen_and_exits_when_inbox_closes() {
    let shared = dummy_shared();
    let mut worker = make_cells_worker(&shared, worker_verify_policy(), 4096);
    let t0 = Instant::now();
    worker.on_state_at(make_worker_state_event(1, 80, 24, false), t0);
    let init = encode_worker_cells_frame(
        1,
        1,
        80,
        24,
        cells_flags::FULL | cells_flags::USES_SYNC,
        "initial-line",
        0,
    );
    worker.on_cells_at(&init, t0);
    assert_eq!(
        worker.step_publish(true, t0),
        PublishStepOutcome::PublishedScreen
    );

    // Mid-sync frame puts `step_publish` in `WaitUntil`.
    let mid = encode_worker_cells_frame(
        2,
        2,
        80,
        24,
        cells_flags::SYNC_ACTIVE | cells_flags::USES_SYNC,
        "final-flushed",
        0,
    );
    worker.on_cells_at(&mid, t0);
    assert!(matches!(
        worker.step_publish(true, t0),
        PublishStepOutcome::WaitUntil(_)
    ));
    // Inbox closes (`alive == false`): `step_publish` flushes the held screen and exits.
    assert_eq!(worker.step_publish(false, t0), PublishStepOutcome::Exit);
    assert_eq!(
        screen_text::row_text(&shared.published.lock().unwrap().screen, 0),
        "final-flushed"
    );

    // Idle while closed exits cleanly without blocking on inbox wait.
    let shared2 = dummy_shared();
    let mut worker2 = make_cells_worker(&shared2, worker_verify_policy(), 4096);
    assert_eq!(
        worker2.step_publish(true, t0),
        PublishStepOutcome::Idle(None)
    );
    worker2.meta.closed = true;
    assert_eq!(worker2.step_publish(true, t0), PublishStepOutcome::Exit);
}

/// Promise: when `grow_repaint_due` is earlier than the coalescer's `WaitUntil` deadline,
/// [`SessionWorker::step_publish`] wakes at `grow_repaint_due` (`deadline.min(g)`), and when
/// `grow_repaint_due` is later than the coalescer deadline, it keeps the earlier coalescer
/// deadline.
///
/// Method: direct calls to production [`SessionWorker::step_publish`] with synthetic `Instant`
/// offsets.
#[test]
fn step_publish_wait_until_clamps_to_earlier_grow_repaint_due() {
    let shared = dummy_shared();
    let mut worker = make_cells_worker(&shared, worker_verify_policy(), 4096);
    let t0 = Instant::now();
    worker.on_state_at(make_worker_state_event(1, 80, 24, false), t0);
    let init = encode_worker_cells_frame(
        1,
        1,
        80,
        24,
        cells_flags::FULL | cells_flags::USES_SYNC,
        "initial-line",
        0,
    );
    worker.on_cells_at(&init, t0);
    assert_eq!(
        worker.step_publish(true, t0),
        PublishStepOutcome::PublishedScreen
    );

    // Mid-sync frame puts `step_publish` into `WaitUntil(coalescer_deadline)` where
    // `coalescer_deadline == t0 + WORKER_SYNC_TIMEOUT_MS` (40 ms).
    let mid = encode_worker_cells_frame(
        2,
        2,
        80,
        24,
        cells_flags::SYNC_ACTIVE | cells_flags::USES_SYNC,
        "held-mid-sync",
        0,
    );
    worker.on_cells_at(&mid, t0);
    let coalescer_deadline = t0 + Duration::from_millis(WORKER_SYNC_TIMEOUT_MS);
    assert_eq!(
        worker.step_publish(true, t0),
        PublishStepOutcome::WaitUntil(coalescer_deadline)
    );

    // Earlier `grow_repaint_due` (10 ms < 40 ms) pulls the `WaitUntil` wake earlier.
    let earlier_grow = t0 + Duration::from_millis(10);
    worker.hold.grow_repaint_due = Some(earlier_grow);
    assert_eq!(
        worker.step_publish(true, t0),
        PublishStepOutcome::WaitUntil(earlier_grow)
    );

    // Later `grow_repaint_due` (100 ms > 40 ms) never delays the coalescer's earlier deadline.
    let later_grow = t0 + Duration::from_millis(100);
    worker.hold.grow_repaint_due = Some(later_grow);
    assert_eq!(
        worker.step_publish(true, t0),
        PublishStepOutcome::WaitUntil(coalescer_deadline)
    );
}

// ═══════════════════════════════════════════════════════════════════════════════════════════════
// 3. Real-Worker Fail-First Counterfactual Mutation Gate (`assert_all_break`)
// ═══════════════════════════════════════════════════════════════════════════════════════════════

/// Promise: The real [`SessionWorker`] verification oracles catch dropped-cell window-ack leaks,
/// bogus `VIEW` frame acks, premature blank flashes on clear-hold bypass, and missing safety
/// timeout resets, each emitting a shrunk `bt1_` replay token.
///
/// Method: Fail-first `assert_all_break` mutation gate over real [`SessionWorker`] PBT drivers.
#[test]
fn worker_oracles_catch_injected_ack_leak_and_blank_flash_faults() {
    let mut verdicts = Vec::new();
    let live_ack_tmpl = live_ack_conservation_reach_template();
    let view_ack_tmpl = view_never_acks_reach_template();
    let clear_tmpl = clear_hold_reach_template();

    // Mutant 1: Leaking a dropped-live-cell overflow ack breaks window conservation.
    let m1 = pbt::simulate(
        &TrialOptions {
            name: "m1_worker_overflow_ack_leak".to_owned(),
            seed: 11,
            trials: 40,
            shrink_replays: 128,
            ..TrialOptions::default()
        },
        &live_ack_tmpl,
        |tape, rt| {
            let _ = run_worker_live_ack_conservation_trial(
                tape,
                rt,
                AckMutants {
                    leak_overflow_ack: true,
                    ..AckMutants::default()
                },
            );
        },
    );
    assert!(
        matches!(
            &m1.verdict,
            Proof::Violated { witness, .. } if witness.token().is_some()
        ),
        "m1 must emit a shrunk bt1_ replay token"
    );
    verdicts.push(breaks(
        "worker_skips_dropped_live_cells_ack",
        &m1.verdict,
        BreakOptions::default().kind(FailureKind::Reach {
            kind: ReachKind::Always,
            name: "all_live_frames_conserved_at_drain".to_owned(),
        }),
    ));

    // Mutant 2: Accidentally acking a `VIEW` frame violates `view_never_acks`.
    let m2 = pbt::simulate(
        &TrialOptions {
            name: "m2_worker_acks_view".to_owned(),
            seed: 12,
            trials: 40,
            shrink_replays: 128,
            ..TrialOptions::default()
        },
        &view_ack_tmpl,
        |tape, rt| {
            let _ = run_worker_view_no_ack_trial(
                tape,
                rt,
                AckMutants {
                    ack_view_frame: true,
                    ..AckMutants::default()
                },
            );
        },
    );
    assert!(
        matches!(
            &m2.verdict,
            Proof::Violated { witness, .. } if witness.token().is_some()
        ),
        "m2 must emit a shrunk bt1_ replay token"
    );
    verdicts.push(breaks(
        "worker_erroneously_acks_view_frame",
        &m2.verdict,
        BreakOptions::default().kind(FailureKind::Reach {
            kind: ReachKind::Always,
            name: "view_never_acks".to_owned(),
        }),
    ));

    // Mutant 3: Dropping `clear_awaits_frame` before real `step_publish` flashes a blank screen.
    let m3 = pbt::simulate(
        &TrialOptions {
            name: "m3_worker_flashes_blank".to_owned(),
            seed: 13,
            trials: 40,
            shrink_replays: 128,
            ..TrialOptions::default()
        },
        &clear_tmpl,
        |tape, rt| {
            let _ = run_worker_clear_hold_trial(
                tape,
                rt,
                ClearHoldMutants {
                    drop_clear_hold_before_publish: true,
                    ..ClearHoldMutants::default()
                },
            );
        },
    );
    assert!(
        matches!(
            &m3.verdict,
            Proof::Violated { witness, .. } if witness.token().is_some()
        ),
        "m3 must emit a shrunk bt1_ replay token"
    );
    verdicts.push(breaks(
        "worker_flashes_blank_bypassing_clear_hold",
        &m3.verdict,
        BreakOptions::default().kind(FailureKind::Reach {
            kind: ReachKind::Always,
            name: "clear_hold_blocks_blank_flash".to_owned(),
        }),
    ));

    // Mutant 4: Leaving `clear_awaits_frame` / `uses_sync_frames` set past safety timeout stalls.
    let m4 = pbt::simulate(
        &TrialOptions {
            name: "m4_worker_missing_timeout_reset".to_owned(),
            seed: 14,
            trials: 40,
            shrink_replays: 128,
            ..TrialOptions::default()
        },
        &clear_tmpl,
        |tape, rt| {
            let _ = run_worker_clear_hold_trial(
                tape,
                rt,
                ClearHoldMutants {
                    restore_clear_hold_after_timeout: true,
                    ..ClearHoldMutants::default()
                },
            );
        },
    );
    assert!(
        matches!(
            &m4.verdict,
            Proof::Violated { witness, .. } if witness.token().is_some()
        ),
        "m4 must emit a shrunk bt1_ replay token"
    );
    verdicts.push(breaks(
        "worker_skips_clear_hold_timeout_reset",
        &m4.verdict,
        BreakOptions::default().kind(FailureKind::Reach {
            kind: ReachKind::Always,
            name: "never_stalls_past_timeout".to_owned(),
        }),
    ));

    assert_eq!(verdicts.len(), 4);
    assert_all_break(&verdicts);
}
