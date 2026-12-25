//! Formal verification & deterministic simulation suite for `term-session` cells, backlog, and
//! coalescing.
//!
//! Every test in this module drives **real production code** against an independent reference
//! oracle (no stand-in protocol or toy concurrency models) and is named for the promise it keeps:
//! - `coalescer_publishes_meta_immediately_and_honors_sync_and_resize_holds`: drives real
//!   [`Coalescer`] via exhaustive BFS + snapshot-based `refine_out` against `CoalesceModel`.
//! - `coalescer_unshown_and_immediate_boundaries_never_stall`: drives real [`Coalescer`] via
//!   from-scratch `conform` replay and checks unshown / immediate boundary invariants on every
//!   reachable state.
//! - `cells_screen_matches_reference_grid_across_scroll_deltas_and_resync`: drives real
//!   [`CellsState`] and [`Screen`] with ShortLex + swarm-masked `Tape` PBT against the independent
//!   cell-by-cell `RefGrid` oracle.
//! - `backlog_never_leaks_live_frame_acks_or_drops_connection_events`: drives real [`Backlog`]
//!   and [`SessionInbox`] with ShortLex + swarm-masked `Tape` PBT against `BacklogOracle`.
//! - `cells_recovery_drops_deltas_until_full_and_unblocks_on_repaint_failure`: drives real
//!   [`CellsState`] and [`Screen`] across gaps, size mismatches, lag, overflow, decode errors, and
//!   repaint failures.
//! - `cells_and_coalescer_oracles_catch_injected_production_faults`: fail-first `assert_all_break`
//!   gate proving each real-SUT oracle catches injected faults (with shrunk `bt1_` replay tokens).

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use glyph_verify::break_gate::{assert_all_break, breaks, BreakOptions};
use glyph_verify::conform::{ConformOptions, RefineOptions, Refused, Snapshot, Sut, SweepMode};
use glyph_verify::model::{spec, FailureKind, Model, Named, Proof};
use glyph_verify::pbt::{self, TrialOptions};
use glyph_verify::reach::{swarm_fault_mask, swarm_mask, ReachKind, ReachTracker};
use glyph_verify::space::ExploreOptions;
use glyph_verify::tape::Tape;
use glyph_vt::Theme;
use term_cells::{attrs, rgb, Cursor, CursorShape, Screen, CLUSTER_BASE};
use termd_client::cells::{
    cells_flags, encode_cells_payload, CellsFrame, CellsHeader, ColorOverrides, ColorSpec,
    PaletteOverride, ScrollShift, WireCell, WireCursorShape, WireHyperlinks, WireLinkSpan, WireRow,
    WireStyle, CELLS_CLUSTER_BASE, CELLS_FORMAT_VER,
};
use termd_client::{Event, Modes, Role, StateEvent, StateYou};

use super::{CellsState, CellsStep};
use crate::coalesce::{CoalescePolicy, Coalescer, PublishDecision};
use crate::inbox::{event_byte_weight, Backlog, SessionInbox};
use crate::session::MAX_PENDING_CLIPBOARD_WRITES;

// ═══════════════════════════════════════════════════════════════════════════════════════════════
// 1. Coalescer Reference Model & Real Production SUT (`crate::coalesce::Coalescer`)
// ═══════════════════════════════════════════════════════════════════════════════════════════════

const COALESCE_TICK_MS: u64 = 10;
const COALESCE_QUIET_TICKS: u8 = 2; // 20 ms
const COALESCE_RESIZE_MAX_TICKS: u8 = 3; // 30 ms
const COALESCE_SYNC_TIMEOUT_TICKS: u8 = 2; // 20 ms
const COALESCE_MAX_TICK: u8 = 3; // 0, 10, 20, 30 ms
const COALESCE_MAX_DEADLINE_TICK: u8 = COALESCE_MAX_TICK + COALESCE_RESIZE_MAX_TICKS;

const fn test_coalesce_policy() -> CoalescePolicy {
    CoalescePolicy {
        feed_quantum_bytes: 16 * 1024,
        sync_timeout: Duration::from_millis(COALESCE_SYNC_TIMEOUT_TICKS as u64 * COALESCE_TICK_MS),
        grow_repaint_settle: Duration::from_millis(COALESCE_TICK_MS),
        inbox_max_bytes: 4096,
        resize_redraw_quiet: Duration::from_millis(COALESCE_QUIET_TICKS as u64 * COALESCE_TICK_MS),
        resize_redraw_max: Duration::from_millis(
            COALESCE_RESIZE_MAX_TICKS as u64 * COALESCE_TICK_MS,
        ),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum AbsDecision {
    Idle,
    PublishNow,
    PublishMeta,
    WaitUntil(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CoalesceState {
    tick: u8,
    dirty_screen: bool,
    dirty_meta: bool,
    immediate: bool,
    sync_deadline: Option<u8>,
    /// Active resize hold deadline (`Some(u)` iff `u > tick`).
    resize_hold_until: Option<u8>,
    /// Active quiet deadline (`Some(q)` iff `!immediate && resize_hold_until == Some(u) && q > tick`).
    quiet_until: Option<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum CoalesceAct {
    NoteOutput,
    NoteResize,
    NoteSyncFrameCompleted,
    MarkDirty,
    MarkScreenDirty,
    MarkImmediate,
    Poll {
        sync_output: bool,
        blank_since_resize: bool,
    },
    PollUnshown,
    RecordPublished,
    RecordMetaPublished,
    AdvanceTick,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CoalesceOutput {
    decision: Option<AbsDecision>,
    sync_timed_out: bool,
    blank_asked: bool,
}

struct CoalesceModel;

impl CoalesceModel {
    fn eval_step(s: &CoalesceState, a: &CoalesceAct) -> Option<(CoalesceState, CoalesceOutput)> {
        let mut n = *s;
        let mut decision = None;
        let mut blank_asked = false;
        match *a {
            CoalesceAct::NoteOutput => {
                n.dirty_screen = true;
                n.immediate = false;
                if let Some(u) = n.resize_hold_until {
                    if n.tick < u {
                        n.quiet_until = Some((n.tick + COALESCE_QUIET_TICKS).min(u));
                    }
                }
            }
            CoalesceAct::NoteResize => {
                n.dirty_screen = true;
                n.immediate = false;
                n.resize_hold_until = Some(n.tick + COALESCE_RESIZE_MAX_TICKS);
                n.quiet_until = None;
            }
            CoalesceAct::NoteSyncFrameCompleted => {
                n.dirty_screen = true;
                n.immediate = false;
                n.quiet_until = None;
            }
            CoalesceAct::MarkDirty => {
                n.dirty_meta = true;
            }
            CoalesceAct::MarkScreenDirty => {
                n.dirty_screen = true;
            }
            CoalesceAct::MarkImmediate => {
                n.dirty_screen = true;
                n.dirty_meta = true;
                n.immediate = true;
                n.quiet_until = None;
            }
            CoalesceAct::Poll {
                sync_output,
                blank_since_resize,
            } => {
                let dec = if !n.dirty_screen && !n.dirty_meta {
                    n.sync_deadline = None;
                    AbsDecision::Idle
                } else if n.immediate {
                    AbsDecision::PublishNow
                } else {
                    if n.resize_hold_until.is_some_and(|u| n.tick >= u) {
                        n.resize_hold_until = None;
                        n.quiet_until = None;
                    }
                    if !n.dirty_screen {
                        AbsDecision::PublishMeta
                    } else {
                        let held = {
                            let mut h = None;
                            if sync_output {
                                let d = *n
                                    .sync_deadline
                                    .get_or_insert(n.tick + COALESCE_SYNC_TIMEOUT_TICKS);
                                if n.tick < d {
                                    h = Some(d);
                                }
                            } else {
                                n.sync_deadline = None;
                            }
                            if h.is_none() {
                                if let Some(u) = n.resize_hold_until {
                                    if let Some(q) = n.quiet_until {
                                        if n.tick < q {
                                            h = Some(q);
                                        }
                                    }
                                    if h.is_none() {
                                        blank_asked = true;
                                        if blank_since_resize {
                                            h = Some(u);
                                        }
                                    }
                                }
                            }
                            h
                        };
                        match held {
                            None => AbsDecision::PublishNow,
                            Some(until) => {
                                if n.dirty_meta {
                                    AbsDecision::PublishMeta
                                } else {
                                    AbsDecision::WaitUntil(until)
                                }
                            }
                        }
                    }
                };
                decision = Some(dec);
            }
            CoalesceAct::PollUnshown => {
                n.sync_deadline = None;
                decision = Some(if n.dirty_screen || n.dirty_meta {
                    AbsDecision::PublishNow
                } else {
                    AbsDecision::Idle
                });
            }
            CoalesceAct::RecordPublished => {
                n.dirty_screen = false;
                n.dirty_meta = false;
                n.immediate = false;
                n.sync_deadline = None;
                n.quiet_until = None;
            }
            CoalesceAct::RecordMetaPublished => {
                n.dirty_meta = false;
            }
            CoalesceAct::AdvanceTick => {
                if n.tick >= COALESCE_MAX_TICK {
                    return None;
                }
                n.tick += 1;
                if n.resize_hold_until.is_some_and(|u| n.tick >= u) {
                    n.resize_hold_until = None;
                    n.quiet_until = None;
                } else if n.quiet_until.is_some_and(|q| n.tick >= q) {
                    n.quiet_until = None;
                }
            }
        }
        let sync_timed_out = n.sync_deadline.is_some_and(|d| n.tick >= d);
        Some((
            n,
            CoalesceOutput {
                decision,
                sync_timed_out,
                blank_asked,
            },
        ))
    }
}

impl Named<CoalesceAct> for CoalesceModel {
    fn action_name(&self, a: &CoalesceAct) -> String {
        match *a {
            CoalesceAct::NoteOutput => "note_output".to_owned(),
            CoalesceAct::NoteResize => "note_resize".to_owned(),
            CoalesceAct::NoteSyncFrameCompleted => "note_sync_frame_completed".to_owned(),
            CoalesceAct::MarkDirty => "mark_dirty".to_owned(),
            CoalesceAct::MarkScreenDirty => "mark_screen_dirty".to_owned(),
            CoalesceAct::MarkImmediate => "mark_immediate".to_owned(),
            CoalesceAct::Poll {
                sync_output,
                blank_since_resize,
            } => format!("poll(sync={sync_output},blank={blank_since_resize})"),
            CoalesceAct::PollUnshown => "poll_unshown".to_owned(),
            CoalesceAct::RecordPublished => "record_published".to_owned(),
            CoalesceAct::RecordMetaPublished => "record_meta_published".to_owned(),
            CoalesceAct::AdvanceTick => "advance_tick".to_owned(),
        }
    }
}

impl Model<CoalesceState, CoalesceAct> for CoalesceModel {
    fn init(&self, out: &mut Vec<CoalesceState>) {
        out.push(CoalesceState {
            tick: 0,
            dirty_screen: false,
            dirty_meta: false,
            immediate: false,
            sync_deadline: None,
            resize_hold_until: None,
            quiet_until: None,
        });
    }

    fn actions(&self, _s: &CoalesceState, out: &mut Vec<CoalesceAct>) {
        out.push(CoalesceAct::NoteOutput);
        out.push(CoalesceAct::NoteResize);
        out.push(CoalesceAct::NoteSyncFrameCompleted);
        out.push(CoalesceAct::MarkDirty);
        out.push(CoalesceAct::MarkScreenDirty);
        out.push(CoalesceAct::MarkImmediate);
        out.push(CoalesceAct::Poll {
            sync_output: false,
            blank_since_resize: false,
        });
        out.push(CoalesceAct::Poll {
            sync_output: false,
            blank_since_resize: true,
        });
        out.push(CoalesceAct::Poll {
            sync_output: true,
            blank_since_resize: false,
        });
        out.push(CoalesceAct::Poll {
            sync_output: true,
            blank_since_resize: true,
        });
        out.push(CoalesceAct::PollUnshown);
        out.push(CoalesceAct::RecordPublished);
        out.push(CoalesceAct::RecordMetaPublished);
        // Offered even at `tick == COALESCE_MAX_TICK` so conform/refine test illegal-action refusal.
        out.push(CoalesceAct::AdvanceTick);
    }

    fn step(&self, s: &CoalesceState, a: &CoalesceAct) -> Option<CoalesceState> {
        Self::eval_step(s, a).map(|(next, _)| next)
    }
}

/// Real production [`Coalescer`] wrapper driven with synthetic `Instant` offsets (zero sleeps)
/// and observed purely through public [`Coalescer`] API probes.
struct RealCoalescerSut {
    policy: CoalescePolicy,
    t0: Instant,
    tick: u8,
    real: Coalescer,
    /// Optional snapshot base plus subsequent applied actions so `observe()` can clone via
    /// pure public-API replay without mutating `self.real`.
    base_snap: Option<CoalesceState>,
    tail_ops: Vec<CoalesceAct>,
    last_out: CoalesceOutput,
    /// Break-gate mutant toggle: blocks `PublishMeta` during DEC 2026 (`sync_output == true`).
    bug_block_meta_during_sync: bool,
}

impl RealCoalescerSut {
    fn new(bug_block_meta_during_sync: bool) -> Self {
        let policy = test_coalesce_policy();
        Self {
            policy,
            t0: Instant::now(),
            tick: 0,
            real: Coalescer::new(policy),
            base_snap: None,
            tail_ops: Vec::new(),
            last_out: CoalesceOutput {
                decision: None,
                sync_timed_out: false,
                blank_asked: false,
            },
            bug_block_meta_during_sync,
        }
    }

    fn at_from(t0: Instant, tick: u8) -> Instant {
        t0 + Duration::from_millis(u64::from(tick) * COALESCE_TICK_MS)
    }

    fn at(&self, tick: u8) -> Instant {
        Self::at_from(self.t0, tick)
    }

    fn to_abs_decision_from(t0: Instant, dec: PublishDecision) -> AbsDecision {
        match dec {
            PublishDecision::Idle => AbsDecision::Idle,
            PublishDecision::PublishNow => AbsDecision::PublishNow,
            PublishDecision::PublishMeta => AbsDecision::PublishMeta,
            PublishDecision::WaitUntil(inst) => {
                let ms = inst.saturating_duration_since(t0).as_millis() as u64;
                assert_eq!(
                    ms % COALESCE_TICK_MS,
                    0,
                    "WaitUntil offset {ms}ms not aligned to tick"
                );
                AbsDecision::WaitUntil((ms / COALESCE_TICK_MS) as u8)
            }
        }
    }

    fn to_abs_decision(&self, dec: PublishDecision) -> AbsDecision {
        Self::to_abs_decision_from(self.t0, dec)
    }

    fn build_from_snap(&self, snap: CoalesceState) -> Coalescer {
        let mut c = Coalescer::new(self.policy);
        if let Some(d) = snap.sync_deadline {
            c.mark_screen_dirty();
            let _ = c.poll(self.at(d - COALESCE_SYNC_TIMEOUT_TICKS), true, || false);
        }
        if let Some(u) = snap.resize_hold_until {
            c.note_resize(self.at(u - COALESCE_RESIZE_MAX_TICKS));
            if !snap.dirty_screen {
                c.record_published();
            }
        }
        if let Some(q) = snap.quiet_until {
            let u = snap
                .resize_hold_until
                .expect("quiet_until requires active resize_hold_until");
            let held_at = if q < u {
                q - COALESCE_QUIET_TICKS
            } else {
                u.saturating_sub(1)
            };
            c.note_output(self.at(held_at));
        }
        if snap.immediate {
            c.mark_immediate();
            if !snap.dirty_meta {
                c.record_meta_published();
            }
        } else {
            if snap.dirty_screen {
                c.mark_screen_dirty();
            }
            if snap.dirty_meta {
                c.mark_dirty();
            }
        }
        c
    }

    fn apply_raw(
        policy: CoalescePolicy,
        t0: Instant,
        bug_block_meta_during_sync: bool,
        c: &mut Coalescer,
        tick: &mut u8,
        act: &CoalesceAct,
    ) -> Result<CoalesceOutput, Refused> {
        let mut decision = None;
        let mut blank_asked = false;
        match *act {
            CoalesceAct::NoteOutput => c.note_output(Self::at_from(t0, *tick)),
            CoalesceAct::NoteResize => c.note_resize(Self::at_from(t0, *tick)),
            CoalesceAct::NoteSyncFrameCompleted => c.note_sync_frame_completed(),
            CoalesceAct::MarkDirty => c.mark_dirty(),
            CoalesceAct::MarkScreenDirty => c.mark_screen_dirty(),
            CoalesceAct::MarkImmediate => c.mark_immediate(),
            CoalesceAct::Poll {
                sync_output,
                blank_since_resize,
            } => {
                let now = Self::at_from(t0, *tick);
                let mut dec = c.poll(now, sync_output, || {
                    blank_asked = true;
                    blank_since_resize
                });
                if bug_block_meta_during_sync && sync_output && dec == PublishDecision::PublishMeta
                {
                    dec = PublishDecision::WaitUntil(now + policy.sync_timeout);
                }
                decision = Some(Self::to_abs_decision_from(t0, dec));
            }
            CoalesceAct::PollUnshown => {
                decision = Some(Self::to_abs_decision_from(t0, c.poll_unshown()));
            }
            CoalesceAct::RecordPublished => c.record_published(),
            CoalesceAct::RecordMetaPublished => c.record_meta_published(),
            CoalesceAct::AdvanceTick => {
                if *tick >= COALESCE_MAX_TICK {
                    return Err(Refused);
                }
                *tick += 1;
            }
        }
        let sync_timed_out = c.sync_timed_out(Self::at_from(t0, *tick));
        Ok(CoalesceOutput {
            decision,
            sync_timed_out,
            blank_asked,
        })
    }

    fn clone_real(&self) -> Coalescer {
        let (mut c, mut t) = match self.base_snap {
            Some(snap) => (self.build_from_snap(snap), snap.tick),
            None => (Coalescer::new(self.policy), 0),
        };
        for act in &self.tail_ops {
            let _ = Self::apply_raw(
                self.policy,
                self.t0,
                self.bug_block_meta_during_sync,
                &mut c,
                &mut t,
                act,
            );
        }
        debug_assert_eq!(t, self.tick);
        c
    }

    /// Observe the exact black-box equivalence state of the real [`Coalescer`] purely through
    /// public methods (`sync_timed_out`, `poll`, `record_meta_published`, `record_published`,
    /// `note_sync_frame_completed`, `mark_screen_dirty`).
    fn probe_black_box(&self) -> CoalesceState {
        // 1. Exact `sync_deadline` via `&self` `sync_timed_out`.
        let sync_deadline =
            (0..=COALESCE_MAX_DEADLINE_TICK).find(|&k| self.real.sync_timed_out(self.at(k)));

        // 2. Exact `(dirty_screen, dirty_meta, immediate)` via public poll at `t0` (where any
        //    existing `sync_deadline >= 2 > 0`, so active sync always holds unless `immediate`).
        let mut p = self.clone_real();
        let (dirty_screen, dirty_meta, immediate) = match p.poll(self.t0, true, || true) {
            PublishDecision::Idle => (false, false, false),
            PublishDecision::WaitUntil(_) => (true, false, false),
            PublishDecision::PublishMeta => {
                p.record_meta_published();
                match p.poll(self.t0, true, || true) {
                    PublishDecision::Idle => (false, true, false),
                    PublishDecision::WaitUntil(_) => (true, true, false),
                    other => unreachable!("unexpected probe result after meta clear: {other:?}"),
                }
            }
            PublishDecision::PublishNow => {
                p.note_sync_frame_completed();
                let meta = matches!(p.poll(self.t0, true, || true), PublishDecision::PublishMeta);
                (true, meta, true)
            }
        };

        // 3. Exact active `resize_hold_until` (> `self.tick`).
        let mut pr = self.clone_real();
        pr.record_published();
        pr.mark_screen_dirty();
        let resize_hold_until = match pr.poll(self.at(self.tick), false, || true) {
            PublishDecision::WaitUntil(u) => {
                match self.to_abs_decision(PublishDecision::WaitUntil(u)) {
                    AbsDecision::WaitUntil(ut) => Some(ut),
                    _ => unreachable!(),
                }
            }
            PublishDecision::PublishNow => None,
            other => unreachable!("unexpected resize probe result: {other:?}"),
        };

        // 4. Exact active `quiet_until` (> `self.tick`) when `!immediate` and resize hold active.
        let quiet_until = if !immediate && resize_hold_until.is_some() {
            let mut pq = self.clone_real();
            pq.record_meta_published();
            pq.mark_screen_dirty();
            match pq.poll(self.at(self.tick), false, || false) {
                PublishDecision::WaitUntil(q) => {
                    match self.to_abs_decision(PublishDecision::WaitUntil(q)) {
                        AbsDecision::WaitUntil(qt) => Some(qt),
                        _ => unreachable!(),
                    }
                }
                PublishDecision::PublishNow => None,
                other => unreachable!("unexpected quiet probe result: {other:?}"),
            }
        } else {
            None
        };

        CoalesceState {
            tick: self.tick,
            dirty_screen,
            dirty_meta,
            immediate,
            sync_deadline,
            resize_hold_until,
            quiet_until,
        }
    }
}

impl Sut<CoalesceState, CoalesceAct> for RealCoalescerSut {
    fn reset(&mut self) {
        self.tick = 0;
        self.real = Coalescer::new(self.policy);
        self.base_snap = None;
        self.tail_ops.clear();
        self.last_out = CoalesceOutput {
            decision: None,
            sync_timed_out: false,
            blank_asked: false,
        };
    }

    fn apply(&mut self, action: &CoalesceAct) -> Result<(), Refused> {
        let mut c_tick = self.tick;
        let out = Self::apply_raw(
            self.policy,
            self.t0,
            self.bug_block_meta_during_sync,
            &mut self.real,
            &mut c_tick,
            action,
        )?;
        self.tick = c_tick;
        self.tail_ops.push(*action);
        self.last_out = out;
        Ok(())
    }

    fn observe(&self) -> CoalesceState {
        self.probe_black_box()
    }
}

impl Snapshot<CoalesceState> for RealCoalescerSut {
    fn save(&self) -> CoalesceState {
        self.observe()
    }

    fn restore(&mut self, snap: CoalesceState) {
        self.tick = snap.tick;
        self.real = self.build_from_snap(snap);
        self.base_snap = Some(snap);
        self.tail_ops.clear();
        self.last_out = CoalesceOutput {
            decision: None,
            sync_timed_out: self.real.sync_timed_out(self.at(self.tick)),
            blank_asked: false,
        };
    }
}

/// Promise: [`Coalescer`] always publishes non-screen metadata immediately even while a DEC 2026
/// or resize hold keeps the screen back, enforces `sync_timeout`, `resize_redraw_quiet`, and lazy
/// `blank_since_resize` holds, and lets completed atomic sync frames skip the quiet wait.
///
/// Method: Exhaustive BFS over `CoalesceModel` plus snapshot-based step-for-step `refine_out`
/// driving real [`Coalescer`] with synthetic `Instant` offsets (zero real sleeps).
#[test]
fn coalescer_publishes_meta_immediately_and_honors_sync_and_resize_holds() {
    let model = spec(CoalesceModel);
    let space = model.explore(&ExploreOptions {
        name: "coalescer_holds_spec".to_owned(),
        ..ExploreOptions::default()
    });
    assert!(space.is_exhausted());
    assert!(
        space.states_len() >= 100,
        "coalescer state space unexpectedly small: {}",
        space.states_len()
    );

    let mut sut = RealCoalescerSut::new(false);
    let mut checked_outputs = 0u64;
    let mut saw_sync_timeout = false;
    let mut saw_publish_meta_under_hold = false;
    let mut saw_blank_hold = false;
    let mut saw_quiet_skip_sync_complete = false;
    model.refine_out(
        &space,
        &mut sut,
        &RefineOptions {
            name: "coalescer_holds_refine".to_owned(),
            max_stutter: 0,
            mode: SweepMode::FirstFailure,
        },
        |&obs| obs,
        |prev, act, sut| {
            let (_, exp) = CoalesceModel::eval_step(prev, act).expect("legal edge");
            checked_outputs += 1;
            if exp.sync_timed_out && matches!(exp.decision, Some(AbsDecision::PublishNow)) {
                saw_sync_timeout = true;
            }
            if matches!(exp.decision, Some(AbsDecision::PublishMeta))
                && matches!(
                    act,
                    CoalesceAct::Poll {
                        sync_output: true,
                        ..
                    }
                )
                && prev.dirty_screen
            {
                saw_publish_meta_under_hold = true;
            }
            if exp.blank_asked && matches!(exp.decision, Some(AbsDecision::WaitUntil(_))) {
                saw_blank_hold = true;
            }
            if matches!(act, CoalesceAct::NoteSyncFrameCompleted) && prev.quiet_until.is_some() {
                saw_quiet_skip_sync_complete = true;
            }
            sut.last_out == exp
        },
    );
    assert!(checked_outputs > 1000);
    assert!(saw_sync_timeout, "refinement must cover DEC 2026 timeout");
    assert!(
        saw_publish_meta_under_hold,
        "refinement must cover PublishMeta bypassing active DEC 2026"
    );
    assert!(
        saw_blank_hold,
        "refinement must cover blank_since_resize hold"
    );
    assert!(
        saw_quiet_skip_sync_complete,
        "refinement must cover note_sync_frame_completed skipping resize quiet"
    );
}

/// Promise: An unshown terminal (`poll_unshown`) never stalls behind or arms a hold, and an
/// immediate boundary (`mark_immediate`) always publishes at once from any reachable [`Coalescer`]
/// state regardless of active sync or resize holds.
///
/// Method: From-scratch `conform` replay directly from `Coalescer::new(policy)` (no snapshot
/// reconstruction) across the full reachable state space, plus an exhaustive per-state check of
/// `poll_unshown` and `mark_immediate` on the real [`Coalescer`].
#[test]
fn coalescer_unshown_and_immediate_boundaries_never_stall() {
    let model = spec(CoalesceModel);
    let space = model.explore(&ExploreOptions {
        name: "coalescer_boundaries_spec".to_owned(),
        ..ExploreOptions::default()
    });
    assert!(space.is_exhausted());

    // 1. Pure from-scratch `conform` replay directly from `Coalescer::new(policy)`.
    let mut conform_sut = RealCoalescerSut::new(false);
    model.conform(
        &space,
        &mut conform_sut,
        &ConformOptions {
            name: "coalescer_boundaries_conform".to_owned(),
            mode: SweepMode::FirstFailure,
        },
    );

    // 2. From every reachable state, `poll_unshown` never waits or keeps a `sync_deadline`, and
    //    `mark_immediate` followed by `poll(sync=true, blank=true)` always returns `PublishNow`.
    let mut probe = RealCoalescerSut::new(false);
    let far_future = probe.at(COALESCE_MAX_DEADLINE_TICK + 10);
    for idx in 0..space.states_len() {
        let s = *space.get(idx).expect("valid state index");

        probe.restore(s);
        let unshown_dec = probe.real.poll_unshown();
        let expected_unshown = if s.dirty_screen || s.dirty_meta {
            PublishDecision::PublishNow
        } else {
            PublishDecision::Idle
        };
        assert_eq!(
            unshown_dec, expected_unshown,
            "poll_unshown must never wait from state {s:?}"
        );
        assert!(
            !probe.real.sync_timed_out(far_future),
            "poll_unshown must clear sync_deadline from state {s:?}"
        );

        probe.restore(s);
        probe.real.mark_immediate();
        let imm_dec = probe.real.poll(probe.at(s.tick), true, || true);
        assert_eq!(
            imm_dec,
            PublishDecision::PublishNow,
            "mark_immediate must publish immediately from state {s:?}"
        );
    }
}

// ═══════════════════════════════════════════════════════════════════════════════════════════════
// 2. Shared Real-SUT Wire Frame Builders & Independent Oracles (`RefGrid`, `BacklogOracle`)
// ═══════════════════════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OracleContent {
    Whole,
    Part,
    None,
}

fn oracle_content_of(event: &Event) -> OracleContent {
    match event {
        Event::Repaint { .. } => OracleContent::Whole,
        Event::Cells { payload, .. } if termd_client::cells_payload_is_full(payload) => {
            OracleContent::Whole
        }
        Event::Output { .. } | Event::Cells { .. } => OracleContent::Part,
        _ => OracleContent::None,
    }
}

fn oracle_is_live_cells(event: &Event) -> bool {
    matches!(event, Event::Cells { payload, .. } if !termd_client::cells_payload_is_view(payload))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ConnTag {
    Reconnecting(String),
    Reconnected(Option<u64>),
    Disconnected(String),
}

fn conn_tag_of(event: &Event) -> Option<ConnTag> {
    match event {
        Event::Reconnecting { reason, .. } => Some(ConnTag::Reconnecting(reason.clone())),
        Event::Reconnected { generation, .. } => Some(ConnTag::Reconnected(*generation)),
        Event::Disconnected { message, .. } => Some(ConnTag::Disconnected(message.clone())),
        _ => None,
    }
}

/// Independent reference model of [`Backlog`] accounting (`content_bytes`, `tail_bytes`, `wholes`,
/// `other_bytes`, `gap`, `dropped_live_cells`, `thin_others`). Wire-level frame-ack conservation
/// (`live_pushed == live_drained + dropped_live_cells`) and connection-event preservation
/// (`conn_pushed == conn_drained`) are checked independently of this oracle.
#[derive(Default)]
struct BacklogOracle {
    items: VecDeque<Event>,
    content_bytes: usize,
    tail_bytes: usize,
    wholes: usize,
    other_bytes: usize,
    thinned_to: usize,
    gap: bool,
    dropped_live_cells: u32,
    thinning_drops: usize,
}

impl BacklogOracle {
    fn push(&mut self, event: Event, max_bytes: usize, bug_drop_no_ack: bool) {
        let w = event_byte_weight(&event);
        let c = oracle_content_of(&event);
        match c {
            OracleContent::Whole => {
                if self.content_bytes > 0 && self.content_bytes + w > max_bytes {
                    self.drop_content(bug_drop_no_ack);
                }
            }
            OracleContent::Part => {
                if self.tail_bytes > 0 && self.tail_bytes + w > max_bytes {
                    self.drop_content(bug_drop_no_ack);
                    if oracle_is_live_cells(&event) && !bug_drop_no_ack {
                        self.dropped_live_cells = self.dropped_live_cells.saturating_add(1);
                    }
                    self.gap = true;
                    return;
                }
            }
            OracleContent::None => {
                if self.other_bytes > 0 && self.other_bytes + w > max_bytes + self.thinned_to {
                    self.thin_others();
                }
            }
        }
        self.append(event, w, c);
    }

    fn push_unbounded(&mut self, event: Event) {
        let w = event_byte_weight(&event);
        let c = oracle_content_of(&event);
        self.append(event, w, c);
    }

    fn append(&mut self, event: Event, w: usize, c: OracleContent) {
        match c {
            OracleContent::Whole => {
                self.content_bytes += w;
                self.wholes += 1;
                self.tail_bytes = 0;
            }
            OracleContent::Part => {
                self.content_bytes += w;
                self.tail_bytes += w;
            }
            OracleContent::None => self.other_bytes += w,
        }
        self.items.push_back(event);
    }

    fn pop_front(&mut self) -> Option<Event> {
        let ev = self.items.pop_front()?;
        let w = event_byte_weight(&ev);
        match oracle_content_of(&ev) {
            OracleContent::Whole => {
                self.content_bytes = self.content_bytes.saturating_sub(w);
                self.wholes = self.wholes.saturating_sub(1);
            }
            OracleContent::Part => {
                self.content_bytes = self.content_bytes.saturating_sub(w);
                if self.wholes == 0 {
                    self.tail_bytes = self.tail_bytes.saturating_sub(w);
                }
            }
            OracleContent::None => {
                self.other_bytes = self.other_bytes.saturating_sub(w);
                self.thinned_to = self.thinned_to.min(self.other_bytes);
            }
        }
        Some(ev)
    }

    fn drop_content(&mut self, bug_drop_no_ack: bool) {
        if !bug_drop_no_ack {
            let dropped = self
                .items
                .iter()
                .filter(|e| oracle_is_live_cells(e))
                .count();
            self.dropped_live_cells = self
                .dropped_live_cells
                .saturating_add(u32::try_from(dropped).unwrap_or(u32::MAX));
        }
        self.items
            .retain(|e| oracle_content_of(e) == OracleContent::None);
        self.content_bytes = 0;
        self.tail_bytes = 0;
        self.wholes = 0;
    }

    fn thin_others(&mut self) {
        let before = self.items.len();
        let mut seen: Vec<std::mem::Discriminant<Event>> = Vec::new();
        let mut selections: Vec<String> = Vec::new();
        let (mut state_kept, mut size_kept) = (false, false);
        let mut kept: VecDeque<Event> = VecDeque::with_capacity(self.items.len());
        while let Some(ev) = self.items.pop_back() {
            let keep = match &ev {
                _ if oracle_content_of(&ev) != OracleContent::None => {
                    (state_kept, size_kept) = (false, false);
                    true
                }
                Event::Reconnecting { .. }
                | Event::Reconnected { .. }
                | Event::Disconnected { .. } => true,
                Event::State { .. } => !std::mem::replace(&mut state_kept, true),
                Event::Size { .. } => !std::mem::replace(&mut size_kept, true),
                Event::Clipboard { selection, .. } => {
                    let is_new = selections.len() < MAX_PENDING_CLIPBOARD_WRITES
                        && !selections.iter().any(|s| s == selection);
                    if is_new {
                        selections.push(selection.clone());
                    }
                    is_new
                }
                other => {
                    let kind = std::mem::discriminant(other);
                    let is_new = !seen.contains(&kind);
                    if is_new {
                        seen.push(kind);
                    }
                    is_new
                }
            };
            if keep {
                kept.push_front(ev);
            }
        }
        self.other_bytes = kept
            .iter()
            .filter(|e| oracle_content_of(e) == OracleContent::None)
            .map(event_byte_weight)
            .sum();
        self.thinned_to = self.other_bytes;
        self.thinning_drops += before.saturating_sub(kept.len());
        self.items = kept;
    }

    fn adopt(&mut self, mut earlier: BacklogOracle) {
        let later_gap = self.gap;
        let later_dropped = self.dropped_live_cells;
        while let Some(ev) = self.pop_front() {
            earlier.push_unbounded(ev);
        }
        earlier.gap |= later_gap;
        earlier.dropped_live_cells = earlier.dropped_live_cells.saturating_add(later_dropped);
        *self = earlier;
    }

    fn drain_batch(&mut self, budget: usize) -> (Vec<Event>, bool, u32) {
        let gap = std::mem::take(&mut self.gap);
        let dropped = std::mem::take(&mut self.dropped_live_cells);
        let mut out = Vec::new();
        let mut taken = 0usize;
        while let Some(front) = self.items.front() {
            let w = event_byte_weight(front);
            if !out.is_empty() && taken + w > budget {
                break;
            }
            let ev = self.pop_front().expect("checked front");
            taken += w;
            out.push(ev);
            if taken >= budget {
                break;
            }
        }
        (out, gap, dropped)
    }

    fn bytes(&self) -> usize {
        self.content_bytes + self.other_bytes
    }

    fn live_cells_in_queue(&self) -> u64 {
        self.items
            .iter()
            .filter(|e| oracle_is_live_cells(e))
            .count() as u64
    }

    fn recomputed_counters(&self) -> (usize, usize, usize, usize) {
        let (mut content, mut tail, mut wholes, mut others) = (0, 0, 0, 0);
        for ev in &self.items {
            let w = event_byte_weight(ev);
            match oracle_content_of(ev) {
                OracleContent::Whole => {
                    content += w;
                    wholes += 1;
                    tail = 0;
                }
                OracleContent::Part => {
                    content += w;
                    tail += w;
                }
                OracleContent::None => others += w,
            }
        }
        (content, tail, wholes, others)
    }
}

fn make_state_event(ver: u64, cols: u16, rows: u16) -> Event {
    Event::State {
        handle: 1,
        state: Box::new(StateEvent {
            ver,
            generation: 1,
            created_at: 0,
            cols,
            rows,
            modes: Modes::default(),
            title: String::new(),
            pwd: String::new(),
            owner: None,
            last_writer: None,
            you: StateYou {
                conn: 0,
                role: Role::Attach,
                transient: false,
                lease: None,
                viewport: None,
                suspended: false,
            },
            reason: None,
        }),
    }
}

const TEST_SHAPES: &[(u16, u16)] = &[(4, 2), (6, 3), (3, 3), (8, 4)];

#[expect(
    clippy::too_many_arguments,
    reason = "deterministic cells frame builder parameterized by tape-selected features"
)]
fn build_wire_cells_frame(
    tape: &mut Tape,
    cols: u16,
    rows: u16,
    frame_id: u64,
    seq: u64,
    full: bool,
    view: bool,
    sync_active: bool,
    reverse_video: bool,
    with_scroll: bool,
    pad_uri_bytes: usize,
) -> Vec<u8> {
    let mut flags = if full { cells_flags::FULL } else { 0 };
    if view {
        flags |= cells_flags::VIEW;
    }
    if sync_active {
        flags |= cells_flags::SYNC_ACTIVE;
    }
    if reverse_video {
        flags |= cells_flags::REVERSE_VIDEO;
    }
    let scroll = if !full && with_scroll && rows >= 2 {
        flags |= cells_flags::HAS_SCROLL;
        let (top, bottom) = if rows >= 3 && tape.bool() {
            let t = tape.pick(u64::from(rows - 1)) as u16;
            let min_b = t + 2;
            let b = if min_b < rows {
                min_b + (tape.pick(u64::from(rows - min_b + 1)) as u16)
            } else {
                rows
            };
            (t, b)
        } else {
            (0, rows)
        };
        let span = bottom - top;
        let mag = if span > 2 {
            1 + (tape.pick(u64::from(span - 1)) as i16)
        } else {
            1
        };
        let delta = if tape.bool() { -mag } else { mag };
        Some(ScrollShift { top, bottom, delta })
    } else {
        None
    };

    let colors = if tape.pick(4) == 0 {
        flags |= cells_flags::HAS_COLORS;
        Some(ColorOverrides {
            fg: ColorSpec::Rgb(0xee, 0xdd, 0xcc),
            bg: ColorSpec::Default,
            cursor: ColorSpec::Rgb(0x44, 0x88, 0xcc),
            palette: vec![PaletteOverride {
                idx: 1,
                r: 0xd0,
                g: 0x30,
                b: 0x30,
            }],
        })
    } else {
        None
    };

    let styles = vec![
        WireStyle::DEFAULT,
        WireStyle {
            fg: ColorSpec::Palette(1),
            bg: ColorSpec::Rgb(0x10, 0x20, 0x30),
            ul: ColorSpec::Rgb(0x80, 0x90, 0xa0),
            attrs: attrs::BOLD | (attrs::UNDERLINE_SINGLE << attrs::UNDERLINE_SHIFT),
        },
        WireStyle {
            fg: ColorSpec::Default,
            bg: ColorSpec::Default,
            ul: ColorSpec::Default,
            attrs: attrs::INVERSE,
        },
        WireStyle {
            fg: ColorSpec::Palette(2),
            bg: ColorSpec::Default,
            ul: ColorSpec::Default,
            attrs: attrs::CONCEAL,
        },
        WireStyle {
            fg: ColorSpec::Rgb(0x33, 0x99, 0xdd),
            bg: ColorSpec::Palette(4),
            ul: ColorSpec::Rgb(0xff, 0x00, 0x80),
            attrs: attrs::ITALIC | attrs::STRIKE,
        },
    ];

    let mut wire_rows = Vec::new();
    let mut clusters = Vec::new();
    let mut uris = Vec::new();
    let mut link_spans = Vec::new();

    for y in 0..rows {
        if !full && tape.bool() {
            continue;
        }
        let mut cells = Vec::with_capacity(usize::from(cols));
        let mut x = 0u16;
        while x < cols {
            match tape.pick(4) {
                0 => {
                    let ch = b'a' + (tape.pick(26) as u8);
                    cells.push(WireCell {
                        content: u32::from(ch),
                        style_idx: tape.pick(styles.len() as u64) as u16,
                        width: 1,
                    });
                    x += 1;
                }
                1 if x + 2 <= cols => {
                    let cid = CELLS_CLUSTER_BASE + clusters.len() as u32;
                    clusters.push(if tape.bool() {
                        "e\u{0301}".to_owned()
                    } else {
                        "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}".to_owned()
                    });
                    let sidx = tape.pick(styles.len() as u64) as u16;
                    cells.push(WireCell {
                        content: cid,
                        style_idx: sidx,
                        width: 2,
                    });
                    cells.push(WireCell {
                        content: 0,
                        style_idx: sidx,
                        width: 0,
                    });
                    x += 2;
                }
                _ => {
                    cells.push(WireCell {
                        content: 0,
                        style_idx: 0,
                        width: 1,
                    });
                    x += 1;
                }
            }
        }
        wire_rows.push(WireRow {
            row_y: y,
            flags: u8::from(tape.bool()),
            cells,
        });
        if cols >= 2 && tape.pick(3) == 0 {
            let uid = uris.len() as u16;
            uris.push(format!("https://example.invalid/{frame_id}/{y}"));
            link_spans.push(WireLinkSpan {
                row: y,
                start_col: 0,
                end_col: 2.min(cols),
                uri_idx: uid,
            });
        }
    }

    if pad_uri_bytes > 0 && cols >= 2 {
        // Ensure row 0 exists so the long valid hyperlink span references a valid row.
        if wire_rows.first().is_none_or(|r| r.row_y != 0) {
            wire_rows.insert(
                0,
                WireRow {
                    row_y: 0,
                    flags: 0,
                    cells: vec![WireCell {
                        content: u32::from(b'X'),
                        style_idx: 0,
                        width: 1,
                    }],
                },
            );
        }
        link_spans.retain(|sp| sp.row != 0);
        let uid = uris.len() as u16;
        uris.push(format!("https://pad.invalid/{}", "p".repeat(pad_uri_bytes)));
        link_spans.insert(
            0,
            WireLinkSpan {
                row: 0,
                start_col: 0,
                end_col: 2.min(cols),
                uri_idx: uid,
            },
        );
    }

    let hyperlinks = if link_spans.is_empty() {
        None
    } else {
        flags |= cells_flags::HAS_HYPERLINKS;
        Some(WireHyperlinks {
            uris,
            spans: link_spans,
        })
    };

    let frame_id = if full { 1 } else { frame_id.max(1) };
    let cursor_shape = match tape.pick(4) {
        0 => WireCursorShape::Block,
        1 => WireCursorShape::Bar,
        2 => WireCursorShape::Underline,
        _ => WireCursorShape::BlockHollow,
    };
    let (cursor_col, cursor_row, cursor_flags) = if view {
        // Wire spec requires `VIEW` frames to carry hidden cursor at (0, 0).
        (
            0,
            0,
            CellsHeader::pack_cursor_flags(false, false, false, cursor_shape, false),
        )
    } else {
        (
            (tape.pick(u64::from(cols)) as u16).min(cols.saturating_sub(1)),
            (tape.pick(u64::from(rows)) as u16).min(rows.saturating_sub(1)),
            CellsHeader::pack_cursor_flags(
                tape.bool(),
                tape.bool(),
                tape.bool(),
                cursor_shape,
                false,
            ),
        )
    };
    let frame = CellsFrame {
        header: CellsHeader {
            seq,
            frame_id,
            cols,
            rows,
            flags,
            cursor_col,
            cursor_row,
            cursor_flags,
            format_ver: CELLS_FORMAT_VER,
            dirty_row_count: wire_rows.len() as u16,
        },
        scroll,
        colors,
        styles,
        rows: wire_rows,
        clusters,
        hyperlinks,
    };
    encode_cells_payload(&frame).expect("generated valid CELLS frame")
}

fn check_screen_invariants(screen: &Screen) -> bool {
    let expected = usize::from(screen.cols) * usize::from(screen.rows);
    if screen.cells.len() != expected
        || screen.styles.is_empty()
        || screen.row_gen.len() != usize::from(screen.rows)
        || screen.wrapped.len() != usize::from(screen.rows)
    {
        return false;
    }
    if screen.row_gen.iter().any(|&g| g > screen.generation) {
        return false;
    }
    for c in &screen.cells {
        if usize::from(c.style) >= screen.styles.len() {
            return false;
        }
        if c.content >= CLUSTER_BASE {
            let idx = (c.content - CLUSTER_BASE) as usize;
            if idx >= screen.clusters.len() {
                return false;
            }
        } else if c.content != 0 && char::from_u32(c.content).is_none() {
            return false;
        }
        if c.width > 2 {
            return false;
        }
    }
    let mut prev: Option<(u16, u16)> = None;
    for sp in &screen.link_spans {
        if sp.row >= screen.rows || sp.start_col >= sp.end_col || sp.end_col > screen.cols {
            return false;
        }
        if (sp.link_id as usize) >= screen.hyperlinks.len() {
            return false;
        }
        if let Some((pr, pe)) = prev {
            if (sp.row, sp.start_col) < (pr, pe) {
                return false;
            }
        }
        prev = Some((sp.row, sp.end_col));
    }
    if screen.cursor.visible
        && (screen.cursor.col >= screen.cols || screen.cursor.row >= screen.rows)
    {
        return false;
    }
    true
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RefCellContent {
    Blank,
    Scalar(u32),
    Cluster(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RefSemanticCell {
    content: RefCellContent,
    fg: ColorSpec,
    bg: ColorSpec,
    ul: ColorSpec,
    attrs: u16,
    width: u8,
}

impl RefSemanticCell {
    fn blank() -> Self {
        Self {
            content: RefCellContent::Blank,
            fg: ColorSpec::Default,
            bg: ColorSpec::Default,
            ul: ColorSpec::Default,
            attrs: 0,
            width: 1,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RefResolvedCell {
    content: RefCellContent,
    fg: u32,
    bg: u32,
    ul: u32,
    attrs: u16,
    width: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RefResolvedDefaults {
    default_fg: u32,
    default_bg: u32,
    cursor_color: u32,
}

/// Independent reference screen-grid oracle tracking visible cell contents (`0`/blank, scalar,
/// or grapheme cluster), resolved cell styles (`fg`, `bg`, `ul`, `attrs`), cell widths, soft-wrap
/// flags, hyperlink spans, theme/override default colors, cursor state (`col`, `row`, `visible`,
/// `shape`, `blink`), and monotonic `Screen::generation` / per-row `row_gen` parity directly from
/// accepted wire [`CellsFrame`]s — sharing zero code with [`CellsState`].
#[derive(Clone, Debug)]
struct RefGrid {
    cols: u16,
    rows: u16,
    cells: Vec<RefSemanticCell>,
    wrapped: Vec<bool>,
    /// `(row, start_col, end_col, uri)` sorted by `(row, start_col)`.
    spans: Vec<(u16, u16, u16, String)>,
    theme: Theme,
    overrides: ColorOverrides,
    reverse_video: bool,
    cursor: Cursor,
    resolved_cells: Vec<RefResolvedCell>,
    resolved_defaults: RefResolvedDefaults,
    prev_generation: u64,
    expect_generation_advance: bool,
    changed_rows: Vec<bool>,
}

impl RefGrid {
    fn from_initial_screen(screen: &Screen, theme: &Theme) -> Self {
        let cols = screen.cols;
        let rows = screen.rows;
        let n = usize::from(cols) * usize::from(rows);
        let resolved_cells = screen
            .cells
            .iter()
            .map(|c| {
                let st = screen.cell_style(c);
                RefResolvedCell {
                    content: if c.content == 0 {
                        RefCellContent::Blank
                    } else if c.content < CLUSTER_BASE {
                        RefCellContent::Scalar(c.content)
                    } else {
                        RefCellContent::Cluster(
                            screen
                                .clusters
                                .get((c.content - CLUSTER_BASE) as usize)
                                .cloned()
                                .unwrap_or_default(),
                        )
                    },
                    fg: st.fg,
                    bg: st.bg,
                    ul: st.ul,
                    attrs: st.attrs,
                    width: c.width,
                }
            })
            .collect();
        Self {
            cols,
            rows,
            cells: vec![RefSemanticCell::blank(); n],
            wrapped: screen.wrapped.clone(),
            spans: Vec::new(),
            theme: theme.clone(),
            overrides: ColorOverrides::default(),
            reverse_video: false,
            cursor: screen.cursor,
            resolved_cells,
            resolved_defaults: RefResolvedDefaults {
                default_fg: screen.default_fg,
                default_bg: screen.default_bg,
                cursor_color: screen.cursor_color,
            },
            prev_generation: screen.generation,
            expect_generation_advance: false,
            changed_rows: vec![false; usize::from(rows)],
        }
    }

    fn resolve_palette(&self) -> ([u32; 256], RefResolvedDefaults) {
        let mut palette = [0u32; 256];
        for (i, &c) in self.theme.palette.iter().enumerate() {
            palette[i] = c | 0xff00_0000;
        }
        let cube_level = |v: usize| -> u8 {
            if v == 0 {
                0
            } else {
                (v * 40 + 55) as u8
            }
        };
        for r in 0..6usize {
            for g in 0..6usize {
                for b in 0..6usize {
                    palette[16 + r * 36 + g * 6 + b] =
                        rgb(cube_level(r), cube_level(g), cube_level(b));
                }
            }
        }
        for i in 0..24usize {
            let v = (i * 10 + 8) as u8;
            palette[232 + i] = rgb(v, v, v);
        }
        for p in &self.overrides.palette {
            palette[usize::from(p.idx)] = rgb(p.r, p.g, p.b);
        }

        let base_fg = match self.overrides.fg {
            ColorSpec::Rgb(r, g, b) => rgb(r, g, b),
            _ => self.theme.fg | 0xff00_0000,
        };
        let base_bg = match self.overrides.bg {
            ColorSpec::Rgb(r, g, b) => rgb(r, g, b),
            _ => self.theme.bg | 0xff00_0000,
        };
        let (default_fg, default_bg) = if self.reverse_video {
            (base_bg, base_fg)
        } else {
            (base_fg, base_bg)
        };
        let cursor_color = match self.overrides.cursor {
            ColorSpec::Rgb(r, g, b) => rgb(r, g, b),
            _ if self.theme.cursor >> 24 != 0 => self.theme.cursor | 0xff00_0000,
            _ => 0,
        };
        (
            palette,
            RefResolvedDefaults {
                default_fg,
                default_bg,
                cursor_color,
            },
        )
    }

    fn compute_resolved(&self) -> (Vec<RefResolvedCell>, RefResolvedDefaults) {
        let (palette, defaults) = self.resolve_palette();
        let lookup = |spec: ColorSpec| -> Option<u32> {
            match spec {
                ColorSpec::Default => None,
                ColorSpec::Palette(i) => Some(palette[usize::from(i)]),
                ColorSpec::Rgb(r, g, b) => Some(rgb(r, g, b)),
            }
        };

        let cols = usize::from(self.cols);
        let rows = usize::from(self.rows);
        let mut out = Vec::with_capacity(cols * rows);
        for r in 0..rows {
            let base = r * cols;
            for x in 0..cols {
                let sc = &self.cells[base + x];
                let has_ul_color = attrs::underline(sc.attrs) != attrs::UNDERLINE_NONE
                    && sc.ul != ColorSpec::Default;
                let mut cell_attrs = sc.attrs & !attrs::UNDERLINE_COLOR;
                if has_ul_color {
                    cell_attrs |= attrs::UNDERLINE_COLOR;
                }
                let bold = cell_attrs & attrs::BOLD != 0;
                let mut fg = match sc.fg {
                    ColorSpec::Palette(i) if self.theme.bold_is_bright && bold && i < 8 => {
                        palette[usize::from(i) + 8]
                    }
                    spec => lookup(spec).unwrap_or(defaults.default_fg),
                };
                let mut bg = lookup(sc.bg).unwrap_or(0);
                let ul = if has_ul_color {
                    lookup(sc.ul).unwrap_or(0)
                } else {
                    0
                };
                if cell_attrs & attrs::INVERSE != 0 {
                    let swapped_fg = if bg != 0 { bg } else { defaults.default_bg };
                    bg = fg;
                    fg = swapped_fg;
                }
                let content = if cell_attrs & attrs::CONCEAL != 0 {
                    RefCellContent::Blank
                } else {
                    sc.content.clone()
                };
                out.push(RefResolvedCell {
                    content,
                    fg,
                    bg,
                    ul,
                    attrs: cell_attrs,
                    width: sc.width,
                });
            }
            // Wide tail (`width == 0` following a `width == 2` head) copies its head's resolved
            // style and carries blank content.
            for x in 1..cols {
                if out[base + x].width == 0 && out[base + x - 1].width == 2 {
                    let head = out[base + x - 1].clone();
                    out[base + x] = RefResolvedCell {
                        content: RefCellContent::Blank,
                        width: 0,
                        ..head
                    };
                }
            }
        }
        (out, defaults)
    }

    fn write_row(&mut self, frame: &CellsFrame, row: &WireRow) {
        let cols = usize::from(self.cols);
        let base = usize::from(row.row_y) * cols;
        for x in 0..cols {
            let cell = match row.cells.get(x) {
                None => RefSemanticCell::blank(),
                Some(wc) => {
                    let style = frame.styles[usize::from(wc.style_idx)];
                    let content = if wc.content == 0 || style.attrs & attrs::CONCEAL != 0 {
                        RefCellContent::Blank
                    } else if wc.content < CELLS_CLUSTER_BASE {
                        RefCellContent::Scalar(wc.content)
                    } else {
                        let text = &frame.clusters[(wc.content - CELLS_CLUSTER_BASE) as usize];
                        let mut chars = text.chars();
                        match (chars.next(), chars.next()) {
                            (None, _) => RefCellContent::Blank,
                            (Some(ch), None) => RefCellContent::Scalar(u32::from(ch)),
                            (Some(_), Some(_)) => RefCellContent::Cluster(text.clone()),
                        }
                    };
                    RefSemanticCell {
                        content,
                        fg: style.fg,
                        bg: style.bg,
                        ul: style.ul,
                        attrs: style.attrs,
                        width: wc.width,
                    }
                }
            };
            self.cells[base + x] = cell;
        }
        self.wrapped[usize::from(row.row_y)] = row.is_soft_wrapped();
        self.spans.retain(|sp| sp.0 != row.row_y);
    }

    /// Protocol 1.11–1.15 `ScrollShift`: shifts rows in half-open `[top..bottom)` by `delta`
    /// (`delta < 0` moves rows up; `delta > 0` moves rows down), blanking vacated rows and
    /// shifting/pruning hyperlink spans inside `[top..bottom)`.
    fn apply_scroll(&mut self, s: ScrollShift) {
        let cols = usize::from(self.cols);
        let top = i32::from(s.top);
        let bottom = i32::from(s.bottom);
        let delta = i32::from(s.delta);
        let old_cells = self.cells.clone();
        let old_wrapped = self.wrapped.clone();

        for r in s.top..s.bottom {
            let src = i32::from(r) - delta;
            let dst_base = usize::from(r) * cols;
            if src >= top && src < bottom {
                let src_base = src as usize * cols;
                self.cells[dst_base..dst_base + cols]
                    .clone_from_slice(&old_cells[src_base..src_base + cols]);
                self.wrapped[usize::from(r)] = old_wrapped[src as usize];
            } else {
                self.cells[dst_base..dst_base + cols].fill(RefSemanticCell::blank());
                self.wrapped[usize::from(r)] = false;
            }
        }
        self.spans.retain_mut(|sp| {
            if sp.0 < s.top || sp.0 >= s.bottom {
                return true;
            }
            let moved = i32::from(sp.0) + delta;
            if moved < top || moved >= bottom {
                return false;
            }
            sp.0 = moved as u16;
            true
        });
    }

    /// Updates the theme before any `FULL` frame has been applied (mirrors `CellsState::re_resolve_theme`
    /// returning `None` when `!self.mirrors(screen)`).
    fn set_theme_unapplied(&mut self, theme: &Theme) {
        self.theme = theme.clone();
    }

    /// Re-resolves the grid under a new [`Theme`] after a `FULL` frame has been applied, recording
    /// expected generation and per-row `row_gen` updates.
    fn apply_theme(&mut self, theme: &Theme, prev_gen: u64) {
        let prev_resolved = self.resolved_cells.clone();
        let prev_defaults = self.resolved_defaults.clone();
        self.theme = theme.clone();
        let (new_resolved, new_defaults) = self.compute_resolved();

        let cols = usize::from(self.cols);
        let mut changed_rows = vec![false; usize::from(self.rows)];
        for (r, slot) in changed_rows.iter_mut().enumerate() {
            let range = r * cols..(r + 1) * cols;
            *slot = new_resolved[range.clone()] != prev_resolved[range];
        }
        let any_changed = changed_rows.iter().any(|&c| c) || new_defaults != prev_defaults;
        self.resolved_cells = new_resolved;
        self.resolved_defaults = new_defaults;
        self.prev_generation = prev_gen;
        self.expect_generation_advance = any_changed;
        self.changed_rows = changed_rows;
    }

    /// Applies an accepted `CellsFrame` to the reference grid and computes expected style, cursor,
    /// default color, and monotonic `generation` / `row_gen` parity relative to `prev_gen`.
    /// Note: in [`CellsState::apply`], `FULL | VIEW` scrollback frames also execute `apply_full`
    /// and paint the viewport into `screen` (hiding the cursor), so `FULL` replaces cell contents
    /// unconditionally while `DELTA` applies `ScrollShift` then overwrites dirty rows.
    fn apply(&mut self, frame: &CellsFrame, prev_gen: u64) {
        let prev_cols = self.cols;
        let prev_rows = self.rows;
        let prev_resolved = self.resolved_cells.clone();
        let prev_wrapped = self.wrapped.clone();
        let prev_spans = self.spans.clone();
        let prev_cursor = self.cursor;
        let prev_defaults = self.resolved_defaults.clone();

        let h = &frame.header;
        if h.is_full() {
            self.cols = h.cols;
            self.rows = h.rows;
            let n = usize::from(h.cols) * usize::from(h.rows);
            self.cells = vec![RefSemanticCell::blank(); n];
            self.wrapped = vec![false; usize::from(h.rows)];
            self.spans.clear();
            self.overrides = frame.colors.clone().unwrap_or_default();
        } else {
            if let Some(s) = frame.scroll {
                self.apply_scroll(s);
            }
            if let Some(c) = &frame.colors {
                self.overrides = c.clone();
            }
        }
        self.reverse_video = h.is_reverse_video();
        for row in &frame.rows {
            self.write_row(frame, row);
        }
        if let Some(links) = &frame.hyperlinks {
            for sp in &links.spans {
                self.spans.push((
                    sp.row,
                    sp.start_col,
                    sp.end_col,
                    links.uris[usize::from(sp.uri_idx)].clone(),
                ));
            }
            if !h.is_full() {
                self.spans.sort_by_key(|sp| (sp.0, sp.1));
            }
        }
        self.cursor = Cursor {
            col: h.cursor_col,
            row: h.cursor_row,
            visible: h.cursor_visible() && !h.is_view(),
            shape: match h.cursor_shape() {
                Some(WireCursorShape::Bar) => CursorShape::Bar,
                Some(WireCursorShape::Underline) => CursorShape::Underline,
                Some(WireCursorShape::BlockHollow) => CursorShape::BlockHollow,
                _ => CursorShape::Block,
            },
            blink: h.cursor_blink(),
            wide_tail: h.cursor_wide_tail(),
        };

        let (new_resolved, new_defaults) = self.compute_resolved();
        let resized = (prev_cols, prev_rows) != (self.cols, self.rows);
        let cols = usize::from(self.cols);
        let mut changed_rows = vec![false; usize::from(self.rows)];
        if resized {
            changed_rows.fill(true);
        } else {
            let scroll_range = if !h.is_full() {
                frame.scroll.map(|s| s.top..s.bottom)
            } else {
                None
            };
            for (r, slot) in changed_rows.iter_mut().enumerate() {
                let in_scroll = scroll_range
                    .as_ref()
                    .is_some_and(|sr| sr.contains(&(r as u16)));
                let range = r * cols..(r + 1) * cols;
                *slot = in_scroll
                    || new_resolved[range.clone()] != prev_resolved[range]
                    || self.wrapped[r] != prev_wrapped[r];
            }
        }
        let any_changed = resized
            || changed_rows.iter().any(|&c| c)
            || self.spans != prev_spans
            || self.cursor != prev_cursor
            || new_defaults != prev_defaults;

        self.resolved_cells = new_resolved;
        self.resolved_defaults = new_defaults;
        self.prev_generation = prev_gen;
        self.expect_generation_advance = any_changed;
        self.changed_rows = changed_rows;
    }

    fn matches(&self, screen: &Screen) -> bool {
        if (screen.cols, screen.rows) != (self.cols, self.rows) {
            return false;
        }
        // Monotonic generation parity: never regresses, advances strictly whenever any visible
        // cell/style/cursor/default/link/size/scroll changed, and every changed row stamps
        // `row_gen[r] > prev_generation`.
        if screen.generation < self.prev_generation {
            return false;
        }
        if self.expect_generation_advance && screen.generation <= self.prev_generation {
            return false;
        }
        for (r, &row_changed) in self.changed_rows.iter().enumerate() {
            if row_changed
                && (screen.row_gen[r] <= self.prev_generation
                    || screen.row_gen[r] > screen.generation)
            {
                return false;
            }
        }
        // Panel defaults and cursor parity (position, visibility, shape, blink).
        if screen.default_fg != self.resolved_defaults.default_fg
            || screen.default_bg != self.resolved_defaults.default_bg
            || screen.cursor_color != self.resolved_defaults.cursor_color
        {
            return false;
        }
        if screen.cursor != self.cursor {
            return false;
        }
        // Grid content, width, style (`fg`, `bg`, `ul`, `attrs`), and soft-wrap parity.
        if screen.cells.len() != self.resolved_cells.len() || screen.wrapped != self.wrapped {
            return false;
        }
        for (idx, cell) in screen.cells.iter().enumerate() {
            let exp = &self.resolved_cells[idx];
            let st = screen.cell_style(cell);
            if cell.width != exp.width
                || st.fg != exp.fg
                || st.bg != exp.bg
                || st.ul != exp.ul
                || st.attrs != exp.attrs
                || cell._pad != 0
            {
                return false;
            }
            let actual = if cell.content == 0 {
                RefCellContent::Blank
            } else if cell.content < CLUSTER_BASE {
                RefCellContent::Scalar(cell.content)
            } else {
                let Some(text) = screen.clusters.get((cell.content - CLUSTER_BASE) as usize) else {
                    return false;
                };
                RefCellContent::Cluster(text.clone())
            };
            if actual != exp.content {
                return false;
            }
        }
        if screen.link_spans.len() != self.spans.len() {
            return false;
        }
        for (actual_sp, exp_sp) in screen.link_spans.iter().zip(self.spans.iter()) {
            let Some(uri) = screen.hyperlinks.get(actual_sp.link_id as usize) else {
                return false;
            };
            if (actual_sp.row, actual_sp.start_col, actual_sp.end_col)
                != (exp_sp.0, exp_sp.1, exp_sp.2)
                || uri != &exp_sp.3
            {
                return false;
            }
        }
        true
    }
}

fn events_match_oracle(actual: &[Event], expected: &[Event]) -> bool {
    if actual.len() != expected.len() {
        return false;
    }
    actual
        .iter()
        .zip(expected.iter())
        .all(|(a, b)| match (a, b) {
            (Event::Cells { payload: pa, .. }, Event::Cells { payload: pb, .. }) => pa == pb,
            (Event::State { state: sa, .. }, Event::State { state: sb, .. }) => sa.ver == sb.ver,
            (Event::Size { seq: sa, .. }, Event::Size { seq: sb, .. }) => sa == sb,
            (Event::Title { title: ta, .. }, Event::Title { title: tb, .. }) => ta == tb,
            (
                Event::Clipboard {
                    selection: sa,
                    text: ta,
                    ..
                },
                Event::Clipboard {
                    selection: sb,
                    text: tb,
                    ..
                },
            ) => sa == sb && ta == tb,
            (a, b) => {
                std::mem::discriminant(a) == std::mem::discriminant(b)
                    && conn_tag_of(a) == conn_tag_of(b)
            }
        })
}

// ═══════════════════════════════════════════════════════════════════════════════════════════════
// 3. Real `CellsState` + `Screen` + `RefGrid` Screen-Content Verification
// ═══════════════════════════════════════════════════════════════════════════════════════════════

fn cells_screen_reach_template() -> ReachTracker {
    let mut rt = ReachTracker::new();
    for name in [
        "screen_invariants",
        "screen_content_matches_ref",
        "view_hides_cursor",
        "applied_changed_matches_generation",
    ] {
        rt.expect(ReachKind::Always, name);
    }
    for name in [
        "full_applied",
        "delta_applied",
        "view_applied",
        "has_scroll_applied",
        "subregion_scroll_applied",
        "scroll_moves_unwritten_diff_row",
        "conceal_blanked",
        "reverse_video_applied",
        "cluster_and_link_applied",
        "theme_reresolved",
        "resync_full_recovered",
        "non_default_style_checked",
        "non_block_cursor_shape_checked",
        "hidden_live_cursor_checked",
        "cursor_blink_and_position_varied",
        "generation_advanced",
    ] {
        rt.expect(ReachKind::Sometimes, name);
    }
    rt
}

fn run_cells_screen_trial(
    tape: &mut Tape,
    rt: &mut ReachTracker,
    bug_scroll_skips_screen_cells: bool,
) -> bool {
    let action_mask = swarm_mask(tape, 6);
    let fault_mask = swarm_fault_mask(tape, 4);
    tape.show("action_mask", action_mask.bits());
    tape.show("fault_mask", fault_mask.bits());

    let (mut cur_cols, mut cur_rows) = TEST_SHAPES[tape.pick(TEST_SHAPES.len() as u64) as usize];
    let default_theme = Theme::default();
    let mut state = CellsState::new(&default_theme);
    let mut screen = Screen::new(cur_cols, cur_rows);
    let mut ref_grid = RefGrid::from_initial_screen(&screen, &default_theme);
    let mut has_applied_frame = false;
    let mut next_frame_id = 1u64;
    let mut seq = 1u64;
    let mut theme_toggle = false;

    let steps = 12 + tape.pick(20) as usize;
    for _ in 0..steps {
        let op = tape.pick(8);
        match op {
            // Apply live FULL (possibly resizing or toggling REVERSE_VIDEO / HAS_COLORS).
            0 | 1 => {
                if tape.bool() {
                    (cur_cols, cur_rows) =
                        TEST_SHAPES[tape.pick(TEST_SHAPES.len() as u64) as usize];
                }
                let was_resync = state.awaiting_resync || state.lag_resync_pending;
                let sync = tape.bool();
                let rev = tape.bool();
                let payload = build_wire_cells_frame(
                    tape, cur_cols, cur_rows, 1, seq, true, false, sync, rev, false, 0,
                );
                next_frame_id = 2;
                seq += 10;
                let frame = state.decode("screen-verify", &payload).expect("valid FULL");
                let accepted_frame = frame.clone();
                let prev_gen = screen.generation;
                let CellsStep::Applied(ap) = state.apply("screen-verify", frame, &mut screen)
                else {
                    return false;
                };
                ref_grid.apply(&accepted_frame, prev_gen);
                has_applied_frame = true;
                if !rt.always("screen_invariants", check_screen_invariants(&screen)) {
                    return false;
                }
                if !rt.always("screen_content_matches_ref", ref_grid.matches(&screen)) {
                    return false;
                }
                if !rt.always(
                    "applied_changed_matches_generation",
                    ap.changed == (screen.generation > prev_gen),
                ) {
                    return false;
                }
                if !rt.always("view_hides_cursor", !ap.view || !screen.cursor.visible) {
                    return false;
                }
                rt.sometimes("full_applied", ap.full);
                rt.sometimes(
                    "reverse_video_applied",
                    accepted_frame.header.is_reverse_video(),
                );
                rt.sometimes("resync_full_recovered", was_resync);
                rt.sometimes(
                    "cluster_and_link_applied",
                    !screen.clusters.is_empty() && !screen.link_spans.is_empty(),
                );
                rt.sometimes(
                    "non_default_style_checked",
                    screen.cells.iter().any(|c| {
                        let st = screen.cell_style(c);
                        st.bg != 0 && st.ul != 0 && st.attrs != 0
                    }),
                );
                rt.sometimes(
                    "non_block_cursor_shape_checked",
                    screen.cursor.shape != CursorShape::Block,
                );
                rt.sometimes("hidden_live_cursor_checked", !screen.cursor.visible);
                rt.sometimes(
                    "cursor_blink_and_position_varied",
                    screen.cursor.visible
                        && screen.cursor.blink
                        && (screen.cursor.col > 0 || screen.cursor.row > 0),
                );
                rt.sometimes("generation_advanced", screen.generation > prev_gen);
            }
            // Apply sequential live DELTA (with optional full/subregion ScrollShift, CONCEAL, clusters, links).
            2..=4 => {
                let expected_id = state.last_frame_id.map_or(next_frame_id, |id| id + 1);
                let sync = tape.bool();
                let rev = tape.bool();
                let scroll = tape.bool();
                let payload = build_wire_cells_frame(
                    tape,
                    cur_cols,
                    cur_rows,
                    expected_id,
                    seq,
                    false,
                    false,
                    sync,
                    rev,
                    scroll,
                    0,
                );
                next_frame_id = expected_id + 1;
                seq += 10;
                let frame = state
                    .decode("screen-verify", &payload)
                    .expect("valid DELTA");
                let accepted_frame = frame.clone();
                let prev_reverse = state.reverse_video;
                let has_scroll = frame.scroll.is_some();
                let pre_cells = if bug_scroll_skips_screen_cells && has_scroll {
                    Some(screen.cells.clone())
                } else {
                    None
                };
                let prev_gen = screen.generation;

                let step = state.apply("screen-verify", frame, &mut screen);
                if let CellsStep::Applied(ap) = step {
                    if !rt.always("screen_content_matches_ref", has_applied_frame) {
                        return false;
                    }
                    // Break-gate mutant simulating broken `CellsState::apply_scroll` missing
                    // `screen.cells.copy_within`: restore non-vacated, non-dirty scrolled rows.
                    if let (Some(pre), Some(s)) = (pre_cells, accepted_frame.scroll) {
                        let recolor = accepted_frame.colors.is_some()
                            || accepted_frame.header.is_reverse_video() != prev_reverse;
                        if !recolor {
                            let cols = usize::from(screen.cols);
                            let k = s.delta.unsigned_abs();
                            let dst_rows = if s.delta < 0 {
                                s.top..(s.bottom - k)
                            } else {
                                (s.top + k)..s.bottom
                            };
                            for r in dst_rows {
                                let is_dirty = accepted_frame
                                    .rows
                                    .binary_search_by_key(&r, |wr| wr.row_y)
                                    .is_ok();
                                if !is_dirty {
                                    let base = usize::from(r) * cols;
                                    screen.cells[base..base + cols]
                                        .copy_from_slice(&pre[base..base + cols]);
                                }
                            }
                        }
                    }

                    let scroll_moved_unwritten_diff = if let Some(s) = accepted_frame.scroll {
                        let recolor = accepted_frame.colors.is_some()
                            || accepted_frame.header.is_reverse_video() != prev_reverse;
                        let cols = usize::from(ref_grid.cols);
                        let k = s.delta.unsigned_abs();
                        let dst_rows = if s.delta < 0 {
                            s.top..(s.bottom - k)
                        } else {
                            (s.top + k)..s.bottom
                        };
                        !recolor
                            && dst_rows.into_iter().any(|r| {
                                let is_dirty = accepted_frame
                                    .rows
                                    .binary_search_by_key(&r, |wr| wr.row_y)
                                    .is_ok();
                                if is_dirty {
                                    return false;
                                }
                                let src = (i32::from(r) - i32::from(s.delta)) as usize;
                                let dst = usize::from(r);
                                ref_grid.resolved_cells[src * cols..(src + 1) * cols]
                                    != ref_grid.resolved_cells[dst * cols..(dst + 1) * cols]
                            })
                    } else {
                        false
                    };
                    let has_subregion_scroll = accepted_frame
                        .scroll
                        .is_some_and(|s| s.top > 0 || s.bottom < accepted_frame.header.rows);
                    let has_conceal = accepted_frame.rows.iter().any(|r| {
                        r.cells.iter().any(|wc| {
                            wc.content != 0
                                && accepted_frame.styles[usize::from(wc.style_idx)].attrs
                                    & attrs::CONCEAL
                                    != 0
                        })
                    });

                    ref_grid.apply(&accepted_frame, prev_gen);
                    if !rt.always("screen_invariants", check_screen_invariants(&screen)) {
                        return false;
                    }
                    if !rt.always("screen_content_matches_ref", ref_grid.matches(&screen)) {
                        return false;
                    }
                    if !rt.always(
                        "applied_changed_matches_generation",
                        ap.changed == (screen.generation > prev_gen),
                    ) {
                        return false;
                    }
                    if !rt.always("view_hides_cursor", !ap.view || !screen.cursor.visible) {
                        return false;
                    }
                    rt.sometimes("delta_applied", !ap.full);
                    rt.sometimes("has_scroll_applied", has_scroll);
                    rt.sometimes("subregion_scroll_applied", has_subregion_scroll);
                    rt.sometimes(
                        "scroll_moves_unwritten_diff_row",
                        scroll_moved_unwritten_diff,
                    );
                    rt.sometimes("conceal_blanked", has_conceal);
                    rt.sometimes(
                        "reverse_video_applied",
                        accepted_frame.header.is_reverse_video(),
                    );
                    rt.sometimes(
                        "cluster_and_link_applied",
                        !screen.clusters.is_empty() && !screen.link_spans.is_empty(),
                    );
                    rt.sometimes(
                        "non_default_style_checked",
                        screen.cells.iter().any(|c| {
                            let st = screen.cell_style(c);
                            st.bg != 0 && st.ul != 0 && st.attrs != 0
                        }),
                    );
                    rt.sometimes(
                        "non_block_cursor_shape_checked",
                        screen.cursor.shape != CursorShape::Block,
                    );
                    rt.sometimes("hidden_live_cursor_checked", !screen.cursor.visible);
                    rt.sometimes("generation_advanced", screen.generation > prev_gen);
                }
            }
            // Apply FULL | VIEW scrollback frame: paints viewport into `Screen` and hides cursor.
            5 => {
                let payload = build_wire_cells_frame(
                    tape, cur_cols, cur_rows, 1, seq, true, true, false, false, false, 0,
                );
                let frame = state.decode("screen-verify", &payload).expect("valid VIEW");
                let accepted_frame = frame.clone();
                let prev_gen = screen.generation;
                let CellsStep::Applied(ap) = state.apply("screen-verify", frame, &mut screen)
                else {
                    return false;
                };
                ref_grid.apply(&accepted_frame, prev_gen);
                has_applied_frame = true;
                if !rt.always("screen_invariants", check_screen_invariants(&screen)) {
                    return false;
                }
                if !rt.always("screen_content_matches_ref", ref_grid.matches(&screen)) {
                    return false;
                }
                if !rt.always(
                    "applied_changed_matches_generation",
                    ap.changed == (screen.generation > prev_gen),
                ) {
                    return false;
                }
                if !rt.always("view_hides_cursor", !ap.view || !screen.cursor.visible) {
                    return false;
                }
                rt.sometimes("view_applied", ap.view);
            }
            // Live 0-RTT theme re-resolution must preserve cell content/widths/links while
            // updating resolved colors, defaults, and monotonic generation identically to `RefGrid`.
            6 => {
                theme_toggle = !theme_toggle;
                let alt = if theme_toggle {
                    Theme {
                        fg: rgb(0xaa, 0xbb, 0xcc),
                        bg: rgb(0x11, 0x12, 0x13),
                        cursor: rgb(0xee, 0x55, 0x22),
                        bold_is_bright: !default_theme.bold_is_bright,
                        ..Theme::default()
                    }
                } else {
                    Theme::default()
                };
                let prev_gen = screen.generation;
                let mirrors_screen = state.last_frame_id.is_some();
                let delta = state.re_resolve_theme(&alt, &mut screen);
                rt.sometimes("theme_reresolved", delta.is_some());
                if mirrors_screen {
                    ref_grid.apply_theme(&alt, prev_gen);
                    if !rt.always("screen_invariants", check_screen_invariants(&screen)) {
                        return false;
                    }
                    if !rt.always("screen_content_matches_ref", ref_grid.matches(&screen)) {
                        return false;
                    }
                    if !rt.always(
                        "applied_changed_matches_generation",
                        delta.is_some() == (screen.generation > prev_gen),
                    ) {
                        return false;
                    }
                } else {
                    ref_grid.set_theme_unapplied(&alt);
                    if !rt.always("screen_invariants", check_screen_invariants(&screen)) {
                        return false;
                    }
                    if !rt.always(
                        "applied_changed_matches_generation",
                        delta.is_none() && screen.generation == prev_gen,
                    ) {
                        return false;
                    }
                }
            }
            // Trigger resync (`on_frames_dropped` or `on_lagged`) so subsequent FULL proves clean resync.
            _ => {
                if fault_mask.enabled(0) || tape.bool() {
                    if tape.bool() {
                        state.on_frames_dropped();
                    } else {
                        state.on_lagged();
                    }
                }
            }
        }
    }
    rt.always("screen_invariants", check_screen_invariants(&screen))
}

/// Promise: Across arbitrary `FULL`, `DELTA`, `VIEW`, scrolled (`HAS_SCROLL` full and subregion),
/// concealed, wide-cluster, hyperlinked, reverse-video, theme-re-resolved, and post-resync frames,
/// [`CellsState`] keeps [`Screen`] structurally valid and cell-for-cell identical to the
/// independent `RefGrid` oracle, and `VIEW` frames always hide the cursor.
///
/// Method: ShortLex + Groce swarm-masked `Tape` PBT with `ReachTracker` driving real
/// [`CellsState`] and [`Screen`].
#[test]
fn cells_screen_matches_reference_grid_across_scroll_deltas_and_resync() {
    let template = cells_screen_reach_template();
    let mut campaign_reach = template.clone();
    let opts = TrialOptions {
        name: "cells_screen_ref_grid".to_owned(),
        seed: 0x51a7_c311,
        trials: 80,
        shrink_replays: 256,
        ..TrialOptions::default()
    };
    let proof = pbt::check(&opts, |tape| {
        let mut rt = template.clone();
        let ok = run_cells_screen_trial(tape, &mut rt, false);
        if !tape.is_rejected() && ok && !rt.failed() {
            campaign_reach.merge(&rt);
        }
        ok && !rt.failed()
    });
    proof.assert_ok();
    campaign_reach.assert_all();
}

// ═══════════════════════════════════════════════════════════════════════════════════════════════
// 4. Real `Backlog` + `SessionInbox` Conservation, Byte Accounting, & Barrier Verification
// ═══════════════════════════════════════════════════════════════════════════════════════════════

fn backlog_reach_template() -> ReachTracker {
    let mut rt = ReachTracker::new();
    for name in [
        "in_flight_window_conservation",
        "backlog_byte_accounting",
        "conn_events_preserved",
        "state_size_barrier_preserved",
    ] {
        rt.expect(ReachKind::Always, name);
    }
    for name in [
        "backlog_adopt_early",
        "backlog_overflow_dropped_live_cells",
        "backlog_thin_others",
        "view_dropped_never_counted_as_live",
        "state_size_barrier_kept_across_thin",
    ] {
        rt.expect(ReachKind::Sometimes, name);
    }
    rt
}

/// Checks whether a `State` with `ver` and `Size` with `seq` pushed directly before a content
/// frame remained ahead of that content frame in `items` after thinning.
fn barrier_present_before_content(
    items: &VecDeque<Event>,
    state_ver: u64,
    size_seq: u64,
    marker_payload: &[u8],
) -> bool {
    let Some(content_pos) = items
        .iter()
        .position(|e| matches!(e, Event::Cells { payload, .. } if payload == marker_payload))
    else {
        // Content was dropped by an overflow (not thinned); barrier check only applies while held.
        return true;
    };
    let has_state = items
        .iter()
        .take(content_pos)
        .any(|e| matches!(e, Event::State { state, .. } if state.ver == state_ver));
    let has_size = items
        .iter()
        .take(content_pos)
        .any(|e| matches!(e, Event::Size { seq, .. } if *seq == size_seq));
    has_state && has_size
}

fn run_backlog_trial(tape: &mut Tape, rt: &mut ReachTracker, bug_drop_no_ack: bool) -> bool {
    let action_mask = swarm_mask(tape, 6);
    let fault_mask = swarm_fault_mask(tape, 4);
    tape.show("action_mask", action_mask.bits());
    tape.show("fault_mask", fault_mask.bits());

    let mut early = Backlog::default();
    let mut early_oracle = BacklogOracle::default();
    let mut live_pushed = 0u64;
    let mut live_drained = 0u64;
    let mut total_dropped_live_cells = 0u64;
    let mut conn_pushed: Vec<ConnTag> = Vec::new();
    let mut conn_drained: Vec<ConnTag> = Vec::new();

    let (cur_cols, cur_rows) = TEST_SHAPES[tape.pick(TEST_SHAPES.len() as u64) as usize];
    let mut next_frame_id = 1u64;
    let mut seq = 1u64;
    let mut ver = 1u64;

    if tape.bool() {
        let tiny_max = 256 + (tape.pick(3) as usize) * 128;
        let early_n = tape.pick(4) as usize;
        for i in 0..early_n {
            let ev = if i == 0 && tape.bool() {
                let tag = ConnTag::Reconnecting(format!("early-{i}"));
                conn_pushed.push(tag);
                Event::Reconnecting {
                    planned: false,
                    code: None,
                    reason: format!("early-{i}"),
                }
            } else {
                let pad = if tape.bool() { 260 } else { 0 };
                let payload = build_wire_cells_frame(
                    tape,
                    cur_cols,
                    cur_rows,
                    next_frame_id,
                    seq,
                    i == 0,
                    false,
                    false,
                    false,
                    false,
                    pad,
                );
                next_frame_id = if i == 0 { 2 } else { next_frame_id + 1 };
                seq += 10;
                live_pushed += 1;
                Event::Cells { handle: 1, payload }
            };
            if conn_tag_of(&ev).is_some() {
                early.push_unbounded(ev.clone());
                early_oracle.push_unbounded(ev);
            } else {
                early.push(ev.clone(), tiny_max);
                early_oracle.push(ev, tiny_max, bug_drop_no_ack);
            }
            if !rt.always(
                "backlog_byte_accounting",
                early.bytes() == early_oracle.bytes(),
            ) {
                return false;
            }
        }
        rt.sometimes("backlog_adopt_early", early_n > 0);
    }

    let max_bytes = 4096usize;
    let inbox = SessionInbox::new(max_bytes);
    let mut oracle = BacklogOracle::default();
    if !early.is_empty() || early_oracle.gap || early_oracle.dropped_live_cells > 0 {
        inbox.adopt(early);
        oracle.adopt(early_oracle);
    }

    let steps = 12 + tape.pick(18) as usize;
    for step in 0..steps {
        let op = tape.pick(9);
        match op {
            // Push live FULL frame.
            0 => {
                let payload = build_wire_cells_frame(
                    tape, cur_cols, cur_rows, 1, seq, true, false, false, false, false, 0,
                );
                next_frame_id = 2;
                seq += 10;
                live_pushed += 1;
                let ev = Event::Cells { handle: 1, payload };
                assert!(inbox.push(ev.clone()));
                oracle.push(ev, max_bytes, bug_drop_no_ack);
            }
            // Push live DELTA frame (optionally heavy ~2.4 KiB URI payload to force bounded overflow).
            1 | 2 => {
                let pad = if fault_mask.enabled(0) || tape.pick(3) == 0 {
                    2400
                } else {
                    0
                };
                let payload = build_wire_cells_frame(
                    tape,
                    cur_cols,
                    cur_rows,
                    next_frame_id,
                    seq,
                    false,
                    false,
                    false,
                    false,
                    false,
                    pad,
                );
                next_frame_id += 1;
                seq += 10;
                live_pushed += 1;
                let ev = Event::Cells { handle: 1, payload };
                assert!(inbox.push(ev.clone()));
                oracle.push(ev, max_bytes, bug_drop_no_ack);
            }
            // Push VIEW frame (possibly heavy; must NEVER count toward live frame acks even if dropped!).
            3 => {
                let pad = if fault_mask.enabled(1) && tape.bool() {
                    2400
                } else {
                    0
                };
                let had_view_before = oracle
                    .items
                    .iter()
                    .filter(|e| matches!(e, Event::Cells { payload, .. } if termd_client::cells_payload_is_view(payload)))
                    .count();
                let payload = build_wire_cells_frame(
                    tape, cur_cols, cur_rows, 1, seq, true, true, false, false, false, pad,
                );
                let ev = Event::Cells { handle: 1, payload };
                assert!(inbox.push(ev.clone()));
                oracle.push(ev, max_bytes, bug_drop_no_ack);
                let has_view_after = oracle
                    .items
                    .iter()
                    .filter(|e| matches!(e, Event::Cells { payload, .. } if termd_client::cells_payload_is_view(payload)))
                    .count();
                if has_view_after <= had_view_before {
                    rt.sometimes("view_dropped_never_counted_as_live", true);
                }
            }
            // Push corrupt non-VIEW CELLS payload (still counts as a live frame on the wire!).
            4 => {
                let corrupt = vec![0xde, 0xad, 0xbe, 0xef, 0x01];
                assert!(!termd_client::cells_payload_is_view(&corrupt));
                live_pushed += 1;
                let ev = Event::Cells {
                    handle: 1,
                    payload: corrupt,
                };
                assert!(inbox.push(ev.clone()));
                oracle.push(ev, max_bytes, bug_drop_no_ack);
            }
            // Push State + Size barrier before a content frame, then flood non-content events to trigger `thin_others`.
            5 | 6 => {
                if action_mask.enabled(0) || tape.bool() {
                    let conn_ev = match tape.pick(3) {
                        0 => {
                            let reason = format!("r-{step}");
                            conn_pushed.push(ConnTag::Reconnecting(reason.clone()));
                            Event::Reconnecting {
                                planned: false,
                                code: None,
                                reason,
                            }
                        }
                        1 => {
                            let g = Some(step as u64);
                            conn_pushed.push(ConnTag::Reconnected(g));
                            Event::Reconnected {
                                restart: true,
                                instance: None,
                                generation: g,
                            }
                        }
                        _ => {
                            let msg = format!("d-{step}");
                            conn_pushed.push(ConnTag::Disconnected(msg.clone()));
                            Event::Disconnected {
                                restart: false,
                                code: None,
                                message: msg,
                            }
                        }
                    };
                    assert!(inbox.push_unbounded(conn_ev.clone()));
                    oracle.push_unbounded(conn_ev);
                }

                // Barrier check: place a fresh `State` + `Size` right ahead of a `FULL` content
                // frame, then push enough trailing `State`/`Size`/`Title`/`Clipboard` events to
                // force `thin_others`. The pre-content `State` and `Size` must both survive!
                ver += 1;
                let barrier_state_ver = ver;
                let st_ev = make_state_event(barrier_state_ver, cur_cols, cur_rows);
                assert!(inbox.push(st_ev.clone()));
                oracle.push(st_ev, max_bytes, bug_drop_no_ack);

                ver += 1;
                let barrier_size_seq = ver;
                let sz_ev = Event::Size {
                    handle: 1,
                    cols: cur_cols,
                    rows: cur_rows,
                    seq: barrier_size_seq,
                };
                assert!(inbox.push(sz_ev.clone()));
                oracle.push(sz_ev, max_bytes, bug_drop_no_ack);

                let marker_payload = build_wire_cells_frame(
                    tape, cur_cols, cur_rows, 1, seq, true, false, false, false, false, 0,
                );
                next_frame_id = 2;
                seq += 10;
                live_pushed += 1;
                let content_ev = Event::Cells {
                    handle: 1,
                    payload: marker_payload.clone(),
                };
                assert!(inbox.push(content_ev.clone()));
                oracle.push(content_ev, max_bytes, bug_drop_no_ack);

                let thin_before = oracle.thinning_drops;
                let burst = if fault_mask.enabled(2) || tape.bool() {
                    18
                } else {
                    4
                };
                for k in 0..burst {
                    ver += 1;
                    let ev = match k % 4 {
                        0 => make_state_event(ver, cur_cols, cur_rows),
                        1 => Event::Size {
                            handle: 1,
                            cols: cur_cols,
                            rows: cur_rows,
                            seq: ver,
                        },
                        2 => Event::Title {
                            handle: 1,
                            title: format!("{:x>280}", k),
                        },
                        _ => Event::Clipboard {
                            handle: 1,
                            selection: format!("s{}", k % 3),
                            text: format!("{:y>260}", k),
                        },
                    };
                    assert!(inbox.push(ev.clone()));
                    oracle.push(ev, max_bytes, bug_drop_no_ack);
                }
                let thinned_now = oracle.thinning_drops > thin_before;
                rt.sometimes("backlog_thin_others", thinned_now);
                let barrier_ok = barrier_present_before_content(
                    &oracle.items,
                    barrier_state_ver,
                    barrier_size_seq,
                    &marker_payload,
                );
                if !rt.always("state_size_barrier_preserved", barrier_ok) {
                    return false;
                }
                rt.sometimes(
                    "state_size_barrier_kept_across_thin",
                    thinned_now && barrier_ok,
                );
            }
            // Drain batch from `SessionInbox` with varying byte budgets and verify against `BacklogOracle`.
            _ => {
                let budget = match tape.pick(3) {
                    0 => 512,
                    1 => 4096,
                    _ => usize::MAX,
                };
                if !drain_and_check_backlog(
                    &inbox,
                    &mut oracle,
                    budget,
                    bug_drop_no_ack,
                    rt,
                    &mut live_drained,
                    &mut total_dropped_live_cells,
                    &mut conn_drained,
                ) {
                    return false;
                }
            }
        }

        let (rc, rt_bytes, rw, ro) = oracle.recomputed_counters();
        let accounting_ok = inbox.queued_bytes() == oracle.bytes()
            && (
                oracle.content_bytes,
                oracle.tail_bytes,
                oracle.wholes,
                oracle.other_bytes,
            ) == (rc, rt_bytes, rw, ro)
            && inbox.has_queued_items() == !oracle.items.is_empty();
        if !rt.always("backlog_byte_accounting", accounting_ok) {
            return false;
        }
        let window_ok = live_pushed
            == live_drained
                + total_dropped_live_cells
                + u64::from(oracle.dropped_live_cells)
                + oracle.live_cells_in_queue();
        if !rt.always("in_flight_window_conservation", window_ok) {
            return false;
        }
    }

    // Final full drain so zero events remain queued and end-to-end window & connection conservation hold.
    const MAX_DRAIN_STEPS: usize = 4096;
    let mut drain_steps = 0usize;
    while inbox.has_queued_items() || oracle.gap || oracle.dropped_live_cells > 0 {
        drain_steps += 1;
        assert!(
            drain_steps <= MAX_DRAIN_STEPS,
            "SessionInbox drain stalled after {MAX_DRAIN_STEPS} steps (queued={}, gap={}, dropped={})",
            inbox.has_queued_items(),
            oracle.gap,
            oracle.dropped_live_cells
        );
        if !drain_and_check_backlog(
            &inbox,
            &mut oracle,
            usize::MAX,
            bug_drop_no_ack,
            rt,
            &mut live_drained,
            &mut total_dropped_live_cells,
            &mut conn_drained,
        ) {
            return false;
        }
    }

    if !rt.always(
        "in_flight_window_conservation",
        live_pushed == live_drained + total_dropped_live_cells,
    ) {
        return false;
    }
    if !rt.always("conn_events_preserved", conn_pushed == conn_drained) {
        return false;
    }
    true
}

#[expect(
    clippy::too_many_arguments,
    reason = "single-step inbox drain verifying real SessionInbox against BacklogOracle"
)]
fn drain_and_check_backlog(
    inbox: &SessionInbox,
    oracle: &mut BacklogOracle,
    budget: usize,
    bug_drop_no_ack: bool,
    rt: &mut ReachTracker,
    live_drained: &mut u64,
    total_dropped_live_cells: &mut u64,
    conn_drained: &mut Vec<ConnTag>,
) -> bool {
    let mut batch = Vec::new();
    let drained = inbox.drain_batch(&mut batch, budget);
    let (exp_batch, exp_gap, exp_dropped) = oracle.drain_batch(budget);

    let effective_dropped = if bug_drop_no_ack {
        0
    } else {
        drained.dropped_live_cells
    };
    if !rt.always(
        "backlog_byte_accounting",
        drained.gap == exp_gap
            && effective_dropped == exp_dropped
            && events_match_oracle(&batch, &exp_batch),
    ) {
        return false;
    }
    if effective_dropped > 0 {
        *total_dropped_live_cells += u64::from(effective_dropped);
        rt.sometimes("backlog_overflow_dropped_live_cells", true);
    }

    for ev in batch {
        if let Some(tag) = conn_tag_of(&ev) {
            conn_drained.push(tag);
        } else if oracle_is_live_cells(&ev) {
            *live_drained += 1;
        }
    }
    true
}

/// Promise: [`Backlog`] and [`SessionInbox`] never leak live frame-ack slots across bounded
/// overflows or early adoption (`live_pushed == live_drained + dropped_live_cells`), keep exact
/// byte accounting, never drop or reorder connection events, and preserve `State`/`Size` barriers
/// ahead of queued screen content when thinning non-content floods.
///
/// Method: ShortLex + Groce swarm-masked `Tape` PBT with `ReachTracker` driving real [`Backlog`]
/// and [`SessionInbox`] against `BacklogOracle`.
#[test]
fn backlog_never_leaks_live_frame_acks_or_drops_connection_events() {
    let template = backlog_reach_template();
    let mut campaign_reach = template.clone();
    let opts = TrialOptions {
        name: "backlog_window_and_conn".to_owned(),
        seed: 0x51a7_b4c0,
        trials: 80,
        shrink_replays: 256,
        ..TrialOptions::default()
    };
    let proof = pbt::check(&opts, |tape| {
        let mut rt = template.clone();
        let ok = run_backlog_trial(tape, &mut rt, false);
        if !tape.is_rejected() && ok && !rt.failed() {
            campaign_reach.merge(&rt);
        }
        ok && !rt.failed()
    });
    proof.assert_ok();
    campaign_reach.assert_all();
}

// ═══════════════════════════════════════════════════════════════════════════════════════════════
// 5. Real `CellsState` Resync, Gap, Lag, Decode-Failure, & Repaint-Failure Recovery Verification
// ═══════════════════════════════════════════════════════════════════════════════════════════════

fn cells_recovery_reach_template() -> ReachTracker {
    let mut rt = ReachTracker::new();
    for name in [
        "no_delta_during_resync",
        "no_delta_across_gap_or_mismatch",
        "at_most_one_repaint_per_recovery",
        "repaint_failed_clears_latch",
        "full_clears_recovery",
        "screen_invariants",
    ] {
        rt.expect(ReachKind::Always, name);
    }
    for name in [
        "gap_resync",
        "size_mismatch_resync",
        "lag_resync_recovery",
        "frames_dropped_recovery",
        "dropped_delta",
        "request_repaint",
        "decode_failed",
        "repaint_failed_recovery",
        "repaint_failed_retry_requested",
    ] {
        rt.expect(ReachKind::Sometimes, name);
    }
    rt
}

fn run_cells_recovery_trial(
    tape: &mut Tape,
    rt: &mut ReachTracker,
    bug_accepts_delta_across_gap: bool,
) -> bool {
    let action_mask = swarm_mask(tape, 6);
    let fault_mask = swarm_fault_mask(tape, 4);
    tape.show("action_mask", action_mask.bits());
    tape.show("fault_mask", fault_mask.bits());

    let (mut cur_cols, mut cur_rows) = TEST_SHAPES[tape.pick(TEST_SHAPES.len() as u64) as usize];
    let mut state = CellsState::new(&Theme::default());
    let mut screen = Screen::new(cur_cols, cur_rows);
    let mut next_frame_id = 1u64;
    let mut seq = 1u64;
    let mut just_failed_repaint = false;
    let mut repaints_in_episode = 0u32;
    let mut after_frames_dropped = false;
    let mut repaints_after_frames_dropped = 0u32;

    let steps = 14 + tape.pick(22) as usize;
    for _ in 0..steps {
        let op = tape.pick(8);
        match op {
            // Valid live FULL: must always succeed and clear `awaiting_resync` / `lag_resync_pending`.
            0 => {
                if tape.bool() {
                    (cur_cols, cur_rows) =
                        TEST_SHAPES[tape.pick(TEST_SHAPES.len() as u64) as usize];
                }
                let payload = build_wire_cells_frame(
                    tape, cur_cols, cur_rows, 1, seq, true, false, false, false, false, 0,
                );
                next_frame_id = 2;
                seq += 10;
                let frame = state.decode("recovery", &payload).expect("valid FULL");
                let step = state.apply("recovery", frame, &mut screen);
                let ok = matches!(step, CellsStep::Applied(_))
                    && !state.awaiting_resync
                    && !state.lag_resync_pending;
                if !rt.always("full_clears_recovery", ok) {
                    return false;
                }
                just_failed_repaint = false;
                repaints_in_episode = 0;
                after_frames_dropped = false;
                repaints_after_frames_dropped = 0;
            }
            // Sequential valid DELTA.
            1 | 2 => {
                let expected_id = state.last_frame_id.map_or(next_frame_id, |id| id + 1);
                let payload = build_wire_cells_frame(
                    tape,
                    cur_cols,
                    cur_rows,
                    expected_id,
                    seq,
                    false,
                    false,
                    false,
                    false,
                    false,
                    0,
                );
                next_frame_id = expected_id + 1;
                seq += 10;
                let was_resync = state.awaiting_resync || state.lag_resync_pending;
                let prev_frame_id = state.last_frame_id;
                let prev_dims = (state.cols, state.rows);
                let frame = state.decode("recovery", &payload).expect("valid DELTA");
                let h = frame.header;
                let is_gap = prev_frame_id.map(|f| f.wrapping_add(1)) != Some(h.frame_id);
                let is_size_mismatch = (h.cols, h.rows) != prev_dims;
                let step = state.apply("recovery", frame, &mut screen);
                if was_resync
                    && !rt.always("no_delta_during_resync", matches!(step, CellsStep::Dropped))
                {
                    return false;
                }
                if !was_resync
                    && (is_gap || is_size_mismatch)
                    && !rt.always(
                        "no_delta_across_gap_or_mismatch",
                        !matches!(step, CellsStep::Applied(_)),
                    )
                {
                    return false;
                }
                match step {
                    CellsStep::Dropped => {
                        rt.sometimes("dropped_delta", true);
                    }
                    CellsStep::RequestRepaint => {
                        repaints_in_episode += 1;
                        if after_frames_dropped {
                            repaints_after_frames_dropped += 1;
                        }
                        rt.sometimes("request_repaint", true);
                        rt.sometimes("repaint_failed_retry_requested", just_failed_repaint);
                        just_failed_repaint = false;
                    }
                    CellsStep::Applied(_) | CellsStep::DecodeFailed(_) => {
                        just_failed_repaint = false;
                    }
                }
            }
            // Out-of-order frame_id gap or size-mismatch DELTA.
            3 | 4 => {
                let bad_size = tape.bool();
                let (c, r) = if bad_size {
                    (cur_cols + 1, cur_rows)
                } else {
                    (cur_cols, cur_rows)
                };
                let bad_id = if bad_size {
                    state.last_frame_id.map_or(next_frame_id, |id| id + 1)
                } else {
                    state.last_frame_id.map_or(5, |id| id + 3)
                };
                let payload = build_wire_cells_frame(
                    tape, c, r, bad_id, seq, false, false, false, false, false, 0,
                );
                seq += 10;
                let was_resync = state.awaiting_resync || state.lag_resync_pending;
                let prev_frame_id = state.last_frame_id;
                let prev_dims = (state.cols, state.rows);
                let frame = state
                    .decode("recovery", &payload)
                    .expect("valid wire frame");
                let h = frame.header;
                let is_gap = prev_frame_id.map(|f| f.wrapping_add(1)) != Some(h.frame_id);
                let is_size_mismatch = (h.cols, h.rows) != prev_dims;

                // Break-gate mutant: deliberately bypass gap rejection by rewriting `last_frame_id`.
                if bug_accepts_delta_across_gap && !was_resync && is_gap && !is_size_mismatch {
                    state.last_frame_id = Some(h.frame_id.wrapping_sub(1));
                }

                let step = state.apply("recovery", frame, &mut screen);
                if was_resync
                    && !rt.always("no_delta_during_resync", matches!(step, CellsStep::Dropped))
                {
                    return false;
                }
                if !was_resync
                    && (is_gap || is_size_mismatch)
                    && !rt.always(
                        "no_delta_across_gap_or_mismatch",
                        !matches!(step, CellsStep::Applied(_)),
                    )
                {
                    return false;
                }
                match step {
                    CellsStep::RequestRepaint => {
                        repaints_in_episode += 1;
                        if after_frames_dropped {
                            repaints_after_frames_dropped += 1;
                        }
                        rt.sometimes("request_repaint", true);
                        rt.sometimes("gap_resync", is_gap && !is_size_mismatch);
                        rt.sometimes("size_mismatch_resync", is_size_mismatch);
                        rt.sometimes("repaint_failed_retry_requested", just_failed_repaint);
                        just_failed_repaint = false;
                    }
                    CellsStep::Dropped => {
                        rt.sometimes("dropped_delta", true);
                    }
                    CellsStep::Applied(_) | CellsStep::DecodeFailed(_) => {}
                }
            }
            // Corrupt bytes or oversized 4096x4096 header (1st -> RequestRepaint/Dropped, 2nd+ -> DecodeFailed).
            5 => {
                let corrupt = if tape.bool() {
                    vec![0xde, 0xad, 0xbe, 0xef, 0x01]
                } else {
                    let big = CellsFrame {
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
                    };
                    encode_cells_payload(&big).expect("valid oversized header")
                };
                match state.decode("recovery", &corrupt) {
                    Ok(_) => unreachable!("corrupt/oversized frame must not decode"),
                    Err(CellsStep::RequestRepaint) => {
                        repaints_in_episode += 1;
                        if after_frames_dropped {
                            repaints_after_frames_dropped += 1;
                        }
                        rt.sometimes("request_repaint", true);
                    }
                    Err(CellsStep::Dropped) => {
                        rt.sometimes("dropped_delta", true);
                    }
                    Err(CellsStep::DecodeFailed(_)) => {
                        rt.sometimes("decode_failed", true);
                    }
                    Err(CellsStep::Applied(_)) => unreachable!("decode never returns Applied"),
                }
            }
            // Control signals: `on_lagged`, `on_frames_dropped`, `on_repaint_failed`.
            _ => match tape.pick(3) {
                0 => {
                    state.on_lagged();
                    rt.sometimes("lag_resync_recovery", state.lag_resync_pending);
                }
                1 => {
                    state.on_frames_dropped();
                    after_frames_dropped = true;
                    repaints_after_frames_dropped = 0;
                    rt.sometimes(
                        "frames_dropped_recovery",
                        state.awaiting_resync && !state.lag_resync_pending,
                    );
                }
                _ => {
                    let was_awaiting = state.awaiting_resync;
                    state.on_repaint_failed();
                    if !rt.always("repaint_failed_clears_latch", !state.awaiting_resync) {
                        return false;
                    }
                    repaints_in_episode = 0;
                    after_frames_dropped = false;
                    repaints_after_frames_dropped = 0;
                    if was_awaiting {
                        just_failed_repaint = true;
                        rt.sometimes("repaint_failed_recovery", true);
                    }
                }
            },
        }
        if !rt.always(
            "at_most_one_repaint_per_recovery",
            repaints_in_episode <= 1 && repaints_after_frames_dropped == 0,
        ) {
            return false;
        }
        if !rt.always("screen_invariants", check_screen_invariants(&screen)) {
            return false;
        }
    }
    true
}

/// Promise: On any `frame_id` gap, size mismatch, overflow (`on_frames_dropped`), lag
/// (`on_lagged`), or malformed payload, [`CellsState`] requests at most one repaint, drops all
/// subsequent deltas until a valid `FULL` arrives (or surfaces `DecodeFailed` on persistent decode
/// failures without repaint storms), and clears its `awaiting_resync` latch on
/// `on_repaint_failed()` so recovery can retry instead of latching frozen.
///
/// Method: ShortLex + Groce swarm-masked `Tape` PBT with `ReachTracker` driving real
/// [`CellsState`] and [`Screen`].
#[test]
fn cells_recovery_drops_deltas_until_full_and_unblocks_on_repaint_failure() {
    let template = cells_recovery_reach_template();
    let mut campaign_reach = template.clone();
    let opts = TrialOptions {
        name: "cells_recovery_pbt".to_owned(),
        seed: 0x51a7_7ec0,
        trials: 80,
        shrink_replays: 256,
        ..TrialOptions::default()
    };
    let proof = pbt::check(&opts, |tape| {
        let mut rt = template.clone();
        let ok = run_cells_recovery_trial(tape, &mut rt, false);
        if !tape.is_rejected() && ok && !rt.failed() {
            campaign_reach.merge(&rt);
        }
        ok && !rt.failed()
    });
    proof.assert_ok();
    campaign_reach.assert_all();
}

// ═══════════════════════════════════════════════════════════════════════════════════════════════
// 6. Real-SUT Fail-First Counterfactual Mutation Gate (`assert_all_break`)
// ═══════════════════════════════════════════════════════════════════════════════════════════════

/// Promise: Every real-SUT verification oracle in this suite (`Coalescer` refinement,
/// `BacklogOracle` window conservation, `CellsState` gap rejection, and `RefGrid` scroll
/// verification) catches its corresponding injected fault and emits a shrunk `bt1_` replay token
/// for every PBT failure.
///
/// Method: Fail-first `assert_all_break` mutation gate over real production SUT wrappers and
/// oracles (zero stand-in models).
#[test]
fn cells_and_coalescer_oracles_catch_injected_production_faults() {
    let mut verdicts = Vec::new();

    // Mutant 1: Coalescer blocks `dirty_meta` during active DEC 2026 -> caught by `try_refine_out`.
    let coalescer_spec = spec(CoalesceModel);
    let coalescer_space = coalescer_spec.explore(&ExploreOptions {
        name: "m1_coalesce_spec".to_owned(),
        ..ExploreOptions::default()
    });
    let mut buggy_coalescer = RealCoalescerSut::new(true);
    let m1_proof = coalescer_spec.try_refine_out(
        &coalescer_space,
        &mut buggy_coalescer,
        &RefineOptions {
            name: "m1_coalesce_blocks_meta".to_owned(),
            max_stutter: 0,
            mode: SweepMode::FirstFailure,
        },
        |&obs| obs,
        |prev, act, sut| {
            let (_, exp) = CoalesceModel::eval_step(prev, act).expect("legal edge");
            sut.last_out == exp
        },
    );
    verdicts.push(breaks(
        "coalescer_blocks_dirty_meta_during_dec2026",
        &m1_proof,
        BreakOptions::default().kind(FailureKind::ConformOutput),
    ));

    // Mutant 2: Backlog forgets to count `dropped_live_cells` on overflow -> caught by
    // `in_flight_window_conservation` + shrunk `bt1_` replay token.
    let backlog_tmpl = backlog_reach_template();
    let m2_sim = pbt::simulate(
        &TrialOptions {
            name: "m2_backlog_window_leak".to_owned(),
            seed: 1,
            trials: 40,
            shrink_replays: 128,
            ..TrialOptions::default()
        },
        &backlog_tmpl,
        |tape, rt| {
            let _ = run_backlog_trial(tape, rt, true);
        },
    );
    assert!(
        matches!(
            &m2_sim.verdict,
            Proof::Violated { witness, .. } if witness.token().is_some()
        ),
        "m2 must emit a shrunk bt1_ replay token"
    );
    verdicts.push(breaks(
        "backlog_forgets_dropped_live_cells",
        &m2_sim.verdict,
        BreakOptions::default().kind(FailureKind::Reach {
            kind: ReachKind::Always,
            name: "in_flight_window_conservation".to_owned(),
        }),
    ));

    // Mutant 3: CellsState applies a delta across a `frame_id` gap -> caught by
    // `no_delta_across_gap_or_mismatch` + shrunk `bt1_` replay token.
    let recovery_tmpl = cells_recovery_reach_template();
    let m3_sim = pbt::simulate(
        &TrialOptions {
            name: "m3_cells_delta_across_gap".to_owned(),
            seed: 2,
            trials: 40,
            shrink_replays: 128,
            ..TrialOptions::default()
        },
        &recovery_tmpl,
        |tape, rt| {
            let _ = run_cells_recovery_trial(tape, rt, true);
        },
    );
    assert!(
        matches!(
            &m3_sim.verdict,
            Proof::Violated { witness, .. } if witness.token().is_some()
        ),
        "m3 must emit a shrunk bt1_ replay token"
    );
    verdicts.push(breaks(
        "cells_state_applies_delta_across_gap",
        &m3_sim.verdict,
        BreakOptions::default().kind(FailureKind::Reach {
            kind: ReachKind::Always,
            name: "no_delta_across_gap_or_mismatch".to_owned(),
        }),
    ));

    // Mutant 4: `CellsState::apply_scroll` skips `screen.cells.copy_within` -> caught by
    // `RefGrid` (`screen_content_matches_ref`) + shrunk `bt1_` replay token.
    let screen_tmpl = cells_screen_reach_template();
    let m4_sim = pbt::simulate(
        &TrialOptions {
            name: "m4_scroll_skips_screen_cells".to_owned(),
            seed: 3,
            trials: 40,
            shrink_replays: 128,
            ..TrialOptions::default()
        },
        &screen_tmpl,
        |tape, rt| {
            let _ = run_cells_screen_trial(tape, rt, true);
        },
    );
    assert!(
        matches!(
            &m4_sim.verdict,
            Proof::Violated { witness, .. } if witness.token().is_some()
        ),
        "m4 must emit a shrunk bt1_ replay token"
    );
    verdicts.push(breaks(
        "apply_scroll_skips_screen_cells",
        &m4_sim.verdict,
        BreakOptions::default().kind(FailureKind::Reach {
            kind: ReachKind::Always,
            name: "screen_content_matches_ref".to_owned(),
        }),
    ));

    assert_eq!(verdicts.len(), 4);
    assert_all_break(&verdicts);
}
