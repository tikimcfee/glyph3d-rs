//! Formal verification & deterministic simulation suite for `term-session`.
//!
//! Each section is labeled by what it actually verifies:
//! - **Real production SUT verification:**
//!   - Section 2 (`coalescer_sut_conformance_and_refinement`): drives real
//!     `crate::coalesce::Coalescer` via `refine_out` and `conform` (zero sleeps; synthetic
//!     `Instant` offsets) against the `CoalesceModel` reference state machine.
//!   - Section 3 (`cells_state_and_backlog_pbt_with_shortlex_and_reach`): ShortLex + SwarmMask +
//!     `ReachTracker` PBT driving real `CellsState`, `Screen`, `Backlog`, `SessionInbox`, and
//!     `Coalescer`, checking wire-level credit & connection conservation, shadow `BacklogOracle`,
//!     structural invariants, and an independent cell-by-cell `RefGrid` screen-content oracle.
//! - **Abstract protocol & concurrency design specs (model-only — do not pin production worker
//!   internals):**
//!   - Section 1 (`cells_credit_window_and_dec2026_bfs_and_liveness`): abstract finite-state
//!     protocol spec (`ProtoModel`; touches production only via `CELLS_INFLIGHT_WINDOW`).
//!   - Section 4 (`cells_producer_worker_dpor_and_weak_mem`): abstract 3-actor DPOR pipeline over
//!     a toy `VecDeque<usize>` inbox + integer credits and a two-atomic `WeakMem` mailbox spec
//!     (only `CellsState::decode`/`apply` on 4 fixed frames runs production code).
//! - **Fail-first break gate:**
//!   - Section 5 (`term_session_break_gate_mutations`): verifies non-vacuity of the spec models
//!     and SUT/oracle checks (`assert_all_break`).

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use glyph_verify::break_gate::{assert_all_break, breaks, BreakOptions};
use glyph_verify::conc::{
    explore_dpor, ConcAccess, ConcConfig, ConcEvent, ConcFailure, ConcRunEnd, ConcRunResult,
    ConcVerdict, RelayDetector, RelayStatus, WeakMem,
};
use glyph_verify::conform::{ConformOptions, RefineOptions, Refused, Snapshot, Sut, SweepMode};
use glyph_verify::liveness::{Fairness, LivenessOptions, Property, Temporal};
use glyph_verify::model::{spec, FailureId, FailureKind, Model, Named, Proof, Witness};
use glyph_verify::pbt::{self, TrialOptions};
use glyph_verify::reach::{swarm_fault_mask, swarm_mask, ReachKind, ReachTracker};
use glyph_verify::space::ExploreOptions;
use glyph_verify::tape::Tape;
use glyph_vt::Theme;
use term_cells::{attrs, rgb, Screen, CLUSTER_BASE};
use termd_client::cells::{
    cells_flags, encode_cells_payload, CellsFrame, CellsHeader, ColorOverrides, ColorSpec,
    PaletteOverride, ScrollShift, WireCell, WireCursorShape, WireHyperlinks, WireLinkSpan, WireRow,
    WireStyle, CELLS_CLUSTER_BASE, CELLS_FORMAT_VER,
};
use termd_client::{Event, Modes, Role, StateEvent, StateYou, CELLS_INFLIGHT_WINDOW};

use super::{CellsState, CellsStep};
use crate::coalesce::{CoalescePolicy, Coalescer, PublishDecision};
use crate::inbox::{event_byte_weight, Backlog, SessionInbox};
use crate::session::MAX_PENDING_CLIPBOARD_WRITES;

// ═══════════════════════════════════════════════════════════════════════════════════════════════
// 1. [ABSTRACT PROTOCOL DESIGN SPEC] Coupled CELLS 0x86 + FRAME_ACK W=3 + Resync + DEC 2026
//    Model-only BFS & Tarjan SCC liveness (touches production only via `CELLS_INFLIGHT_WINDOW`;
//    verifies the protocol design, not `SessionWorker` implementation).
// ═══════════════════════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SyncPhase {
    Off,
    Active,
    TimedOut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ProtoState {
    burst_active: bool,
    in_flight: u8,
    wire_full: u8,
    wire_delta: u8,
    wire_ack: u8,
    synced: bool,
    awaiting_resync: bool,
    repaint_requested: bool,
    sync_phase: SyncPhase,
    resize_hold: bool,
    dirty_screen: bool,
    dirty_meta: bool,
    delta_applied_during_resync: bool,
    half_frame_published: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ProtoAct {
    StartBurst,
    IdleTick,
    EndBurst,
    SendDelta,
    SendResyncFull,
    RecvFull,
    RecvDeltaPlain,
    RecvDeltaSyncOpen,
    RecvDeltaGap,
    InboxOverflowDrop,
    RecvAck,
    EmitMeta,
    TriggerResize,
    SyncEnd,
    SyncTimeout,
    HungSyncStutter,
    ResizeQuietExpire,
    PublishMeta,
    PublishScreen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProtoPred {
    SyncDirty,
    ScreenClean,
    AwaitingResync,
    Synchronized,
    InFlightPos,
    InFlightZero,
    MetaDirty,
    MetaClean,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProtoLaw {
    EndBurst,
    DrainFull,
    DrainDelta,
    RecvAck,
    SendResyncFull,
    SyncTimeout,
    ResizeResolve,
    PublishMeta,
    PublishScreen,
}

#[derive(Clone, Copy, Debug)]
struct ProtoModel {
    max_window: u8,
    bug_drop_leaks_credit: bool,
    bug_apply_delta_during_resync: bool,
    bug_publish_half_sync: bool,
    bug_block_meta_under_hold: bool,
    bug_no_sync_timeout: bool,
}

impl ProtoModel {
    const fn clean() -> Self {
        Self {
            max_window: CELLS_INFLIGHT_WINDOW as u8,
            bug_drop_leaks_credit: false,
            bug_apply_delta_during_resync: false,
            bug_publish_half_sync: false,
            bug_block_meta_under_hold: false,
            bug_no_sync_timeout: false,
        }
    }

    const fn can_publish_meta(&self, s: &ProtoState) -> bool {
        if !s.dirty_meta {
            return false;
        }
        if self.bug_block_meta_under_hold
            && (matches!(s.sync_phase, SyncPhase::Active) || s.resize_hold)
        {
            return false;
        }
        true
    }

    const fn is_quiescent(s: &ProtoState) -> bool {
        !s.burst_active
            && s.in_flight == 0
            && !s.awaiting_resync
            && !s.dirty_screen
            && !s.dirty_meta
            && !s.resize_hold
            && matches!(s.sync_phase, SyncPhase::Off)
    }
}

impl Named<ProtoAct> for ProtoModel {
    fn action_name(&self, a: &ProtoAct) -> String {
        format!("{a:?}")
    }
}

impl Model<ProtoState, ProtoAct> for ProtoModel {
    fn init(&self, out: &mut Vec<ProtoState>) {
        out.push(ProtoState {
            burst_active: true,
            in_flight: 0,
            wire_full: 0,
            wire_delta: 0,
            wire_ack: 0,
            synced: true,
            awaiting_resync: false,
            repaint_requested: false,
            sync_phase: SyncPhase::Off,
            resize_hold: false,
            dirty_screen: false,
            dirty_meta: false,
            delta_applied_during_resync: false,
            half_frame_published: false,
        });
    }

    fn actions(&self, s: &ProtoState, out: &mut Vec<ProtoAct>) {
        if Self::is_quiescent(s) {
            out.push(ProtoAct::StartBurst);
            out.push(ProtoAct::IdleTick);
        }
        if s.burst_active {
            out.push(ProtoAct::EndBurst);
            if s.in_flight < self.max_window {
                out.push(ProtoAct::SendDelta);
            }
            if !s.dirty_meta {
                out.push(ProtoAct::EmitMeta);
            }
            if !s.resize_hold {
                out.push(ProtoAct::TriggerResize);
            }
            if s.wire_delta > 0 {
                out.push(ProtoAct::InboxOverflowDrop);
            }
        }
        if s.repaint_requested && s.wire_full == 0 && s.in_flight < self.max_window {
            out.push(ProtoAct::SendResyncFull);
        }
        if s.wire_full > 0 {
            out.push(ProtoAct::RecvFull);
        }
        if s.wire_delta > 0 {
            out.push(ProtoAct::RecvDeltaPlain);
            if !s.awaiting_resync && s.burst_active {
                if s.sync_phase == SyncPhase::Off {
                    out.push(ProtoAct::RecvDeltaSyncOpen);
                }
                out.push(ProtoAct::RecvDeltaGap);
            }
        }
        if s.wire_ack > 0 {
            out.push(ProtoAct::RecvAck);
        }
        if s.sync_phase == SyncPhase::Active {
            out.push(ProtoAct::SyncEnd);
            out.push(ProtoAct::HungSyncStutter);
            if !self.bug_no_sync_timeout && s.dirty_screen {
                out.push(ProtoAct::SyncTimeout);
            }
        }
        if s.resize_hold {
            out.push(ProtoAct::ResizeQuietExpire);
        }
        if self.can_publish_meta(s) {
            out.push(ProtoAct::PublishMeta);
        }
        if s.dirty_screen
            && !s.resize_hold
            && (s.sync_phase != SyncPhase::Active || self.bug_publish_half_sync)
        {
            out.push(ProtoAct::PublishScreen);
        }
    }

    fn step(&self, s: &ProtoState, a: &ProtoAct) -> Option<ProtoState> {
        let mut n = *s;
        match *a {
            ProtoAct::StartBurst => {
                if !Self::is_quiescent(s) {
                    return None;
                }
                n.burst_active = true;
            }
            ProtoAct::IdleTick => {
                if !Self::is_quiescent(s) {
                    return None;
                }
            }
            ProtoAct::EndBurst => {
                if !s.burst_active {
                    return None;
                }
                n.burst_active = false;
            }
            ProtoAct::SendDelta => {
                if !s.burst_active || s.in_flight >= self.max_window {
                    return None;
                }
                n.in_flight += 1;
                n.wire_delta += 1;
            }
            ProtoAct::SendResyncFull => {
                if !s.repaint_requested || s.wire_full > 0 || s.in_flight >= self.max_window {
                    return None;
                }
                n.in_flight += 1;
                n.wire_full += 1;
                n.repaint_requested = false;
            }
            ProtoAct::RecvFull => {
                if s.wire_full == 0 {
                    return None;
                }
                n.wire_full -= 1;
                n.wire_ack += 1;
                n.awaiting_resync = false;
                n.synced = true;
                n.dirty_screen = true;
                n.sync_phase = SyncPhase::Off;
            }
            ProtoAct::RecvDeltaPlain => {
                if s.wire_delta == 0 {
                    return None;
                }
                n.wire_delta -= 1;
                n.wire_ack += 1;
                if s.awaiting_resync {
                    if self.bug_apply_delta_during_resync {
                        n.delta_applied_during_resync = true;
                        n.dirty_screen = true;
                    }
                } else {
                    n.dirty_screen = true;
                }
            }
            ProtoAct::RecvDeltaSyncOpen => {
                if s.wire_delta == 0
                    || s.awaiting_resync
                    || !s.burst_active
                    || s.sync_phase != SyncPhase::Off
                {
                    return None;
                }
                n.wire_delta -= 1;
                n.wire_ack += 1;
                n.sync_phase = SyncPhase::Active;
                n.dirty_screen = true;
            }
            ProtoAct::RecvDeltaGap => {
                if s.wire_delta == 0 || s.awaiting_resync || !s.burst_active {
                    return None;
                }
                n.wire_delta -= 1;
                n.wire_ack += 1;
                n.awaiting_resync = true;
                n.repaint_requested = true;
                n.synced = false;
            }
            ProtoAct::InboxOverflowDrop => {
                if !s.burst_active || s.wire_delta == 0 {
                    return None;
                }
                let dropped = s.wire_full + s.wire_delta;
                n.wire_full = 0;
                n.wire_delta = 0;
                if !self.bug_drop_leaks_credit {
                    n.wire_ack += dropped;
                }
                n.awaiting_resync = true;
                n.repaint_requested = true;
                n.synced = false;
            }
            ProtoAct::RecvAck => {
                if s.wire_ack == 0 {
                    return None;
                }
                n.wire_ack -= 1;
                n.in_flight = n.in_flight.saturating_sub(1);
            }
            ProtoAct::EmitMeta => {
                if !s.burst_active || s.dirty_meta {
                    return None;
                }
                n.dirty_meta = true;
            }
            ProtoAct::TriggerResize => {
                if !s.burst_active || s.resize_hold {
                    return None;
                }
                n.resize_hold = true;
                n.dirty_screen = true;
            }
            ProtoAct::SyncEnd => {
                if s.sync_phase != SyncPhase::Active {
                    return None;
                }
                n.sync_phase = SyncPhase::Off;
            }
            ProtoAct::SyncTimeout => {
                if self.bug_no_sync_timeout || s.sync_phase != SyncPhase::Active || !s.dirty_screen
                {
                    return None;
                }
                n.sync_phase = SyncPhase::TimedOut;
            }
            ProtoAct::HungSyncStutter => {
                if s.sync_phase != SyncPhase::Active {
                    return None;
                }
            }
            ProtoAct::ResizeQuietExpire => {
                if !s.resize_hold {
                    return None;
                }
                n.resize_hold = false;
            }
            ProtoAct::PublishMeta => {
                if !self.can_publish_meta(s) {
                    return None;
                }
                n.dirty_meta = false;
            }
            ProtoAct::PublishScreen => {
                if !s.dirty_screen || s.resize_hold {
                    return None;
                }
                if s.sync_phase == SyncPhase::Active {
                    if !self.bug_publish_half_sync {
                        return None;
                    }
                    n.half_frame_published = true;
                }
                n.dirty_screen = false;
                if n.sync_phase == SyncPhase::TimedOut {
                    n.sync_phase = SyncPhase::Off;
                }
            }
        }
        Some(n)
    }

    fn check(&self, s: &ProtoState, out: &mut Vec<FailureId>) {
        if s.in_flight > CELLS_INFLIGHT_WINDOW as u8 {
            out.push(FailureId::custom("credit_window", "in_flight_exceeded"));
        }
        let accounted = s
            .wire_full
            .saturating_add(s.wire_delta)
            .saturating_add(s.wire_ack);
        if s.in_flight != accounted {
            out.push(FailureId::custom(
                "credit_window",
                "credit_conservation_broken",
            ));
        }
        if s.delta_applied_during_resync {
            out.push(FailureId::custom(
                "cells_resync",
                "delta_applied_during_resync",
            ));
        }
        if s.half_frame_published {
            out.push(FailureId::custom("dec2026", "half_frame_published"));
        }
        if s.dirty_meta && !self.can_publish_meta(s) {
            out.push(FailureId::custom("coalesce_meta", "meta_blocked_by_hold"));
        }
    }
}

impl Temporal<ProtoState, ProtoAct, ProtoPred, ProtoLaw> for ProtoModel {
    fn holds(&self, p: &ProtoPred, s: &ProtoState) -> bool {
        match p {
            ProtoPred::SyncDirty => s.dirty_screen && s.sync_phase == SyncPhase::Active,
            ProtoPred::ScreenClean => !s.dirty_screen,
            ProtoPred::AwaitingResync => s.awaiting_resync,
            ProtoPred::Synchronized => !s.awaiting_resync && s.synced,
            ProtoPred::InFlightPos => s.in_flight > 0,
            ProtoPred::InFlightZero => s.in_flight == 0,
            ProtoPred::MetaDirty => s.dirty_meta,
            ProtoPred::MetaClean => !s.dirty_meta,
        }
    }

    fn law(&self, a: &ProtoAct) -> Option<ProtoLaw> {
        match a {
            ProtoAct::EndBurst => Some(ProtoLaw::EndBurst),
            ProtoAct::RecvFull => Some(ProtoLaw::DrainFull),
            ProtoAct::RecvDeltaPlain => Some(ProtoLaw::DrainDelta),
            ProtoAct::RecvAck => Some(ProtoLaw::RecvAck),
            ProtoAct::SendResyncFull => Some(ProtoLaw::SendResyncFull),
            ProtoAct::SyncTimeout => Some(ProtoLaw::SyncTimeout),
            ProtoAct::ResizeQuietExpire => Some(ProtoLaw::ResizeResolve),
            ProtoAct::PublishMeta => Some(ProtoLaw::PublishMeta),
            ProtoAct::PublishScreen => Some(ProtoLaw::PublishScreen),
            _ => None,
        }
    }

    fn law_bit(&self, l: &ProtoLaw) -> u8 {
        match l {
            ProtoLaw::EndBurst => 0,
            ProtoLaw::DrainFull => 1,
            ProtoLaw::DrainDelta => 2,
            ProtoLaw::RecvAck => 3,
            ProtoLaw::SendResyncFull => 4,
            ProtoLaw::SyncTimeout => 5,
            ProtoLaw::ResizeResolve => 6,
            ProtoLaw::PublishMeta => 7,
            ProtoLaw::PublishScreen => 8,
        }
    }

    fn properties(&self, props: &mut Vec<Property<ProtoPred>>, fair: &mut Vec<Fairness<ProtoLaw>>) {
        props.push(Property::LeadsTo {
            trigger: ProtoPred::SyncDirty,
            response: ProtoPred::ScreenClean,
        });
        props.push(Property::LeadsTo {
            trigger: ProtoPred::AwaitingResync,
            response: ProtoPred::Synchronized,
        });
        props.push(Property::LeadsTo {
            trigger: ProtoPred::InFlightPos,
            response: ProtoPred::InFlightZero,
        });
        props.push(Property::AlwaysEventually {
            pred: ProtoPred::InFlightZero,
        });
        props.push(Property::LeadsTo {
            trigger: ProtoPred::MetaDirty,
            response: ProtoPred::MetaClean,
        });

        fair.push(Fairness::Weak {
            law: ProtoLaw::EndBurst,
        });
        fair.push(Fairness::Weak {
            law: ProtoLaw::DrainFull,
        });
        fair.push(Fairness::Weak {
            law: ProtoLaw::DrainDelta,
        });
        fair.push(Fairness::Weak {
            law: ProtoLaw::RecvAck,
        });
        // Strong fairness: `SendResyncFull` can be intermittently disabled when `in_flight == W`
        // until `RecvAck` frees a credit, so Strong fairness models guaranteed resync dispatch.
        fair.push(Fairness::Strong {
            law: ProtoLaw::SendResyncFull,
        });
        fair.push(Fairness::Weak {
            law: ProtoLaw::SyncTimeout,
        });
        fair.push(Fairness::Weak {
            law: ProtoLaw::ResizeResolve,
        });
        fair.push(Fairness::Weak {
            law: ProtoLaw::PublishMeta,
        });
        fair.push(Fairness::Weak {
            law: ProtoLaw::PublishScreen,
        });
    }
}

#[test]
fn cells_credit_window_and_dec2026_bfs_and_liveness() {
    let model = spec(ProtoModel::clean());
    let space = model.explore(&ExploreOptions {
        name: "cells_proto_bfs".to_owned(),
        deadlock: true,
        ..ExploreOptions::default()
    });
    assert!(space.is_exhausted());
    assert!(
        space.states_len() >= 100,
        "protocol state space too small/vacuous: {} states",
        space.states_len()
    );
    // Confirm the BFS space actually visits key boundary states (full W=3 window, resync, DEC 2026).
    let mut saw_full_window = false;
    let mut saw_resync = false;
    let mut saw_sync_meta = false;
    for i in 0..space.states_len() {
        let s = space.get(i).expect("valid index");
        if s.in_flight == CELLS_INFLIGHT_WINDOW as u8 {
            saw_full_window = true;
        }
        if s.awaiting_resync {
            saw_resync = true;
        }
        if s.sync_phase == SyncPhase::Active && s.dirty_meta {
            saw_sync_meta = true;
        }
    }
    assert!(saw_full_window, "must reach in_flight == W (3)");
    assert!(saw_resync, "must reach awaiting_resync recovery branch");
    assert!(saw_sync_meta, "must reach dirty_meta during DEC 2026");

    model.liveness(
        &space,
        &LivenessOptions {
            name: "cells_proto_liveness".to_owned(),
        },
    );
}

// ═══════════════════════════════════════════════════════════════════════════════════════════════
// 2. [REAL PRODUCTION SUT] Coalescer Conformance & Step-for-Step Refinement (Zero Real Sleeps)
//    Drives real `crate::coalesce::Coalescer` with synthetic `Instant` offsets against the
//    `CoalesceModel` reference state machine via `refine_out` and `conform`.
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

#[test]
fn coalescer_sut_conformance_and_refinement() {
    let model = spec(CoalesceModel);
    let space = model.explore(&ExploreOptions {
        name: "coalescer_spec".to_owned(),
        ..ExploreOptions::default()
    });
    assert!(space.is_exhausted());
    assert!(
        space.states_len() >= 100,
        "coalescer state space unexpectedly small: {}",
        space.states_len()
    );

    // 1. Snapshot-based step-for-step refinement proving BOTH exact state equivalence AND exact
    //    `PublishDecision` / `WaitUntil` / `sync_timed_out` / lazy-`blank_since_resize` output
    //    agreement on every reachable transition of the REAL `Coalescer`.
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
            name: "coalescer_refine".to_owned(),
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

    // 2. Pure from-scratch `conform` replay (no snapshot reconstruction — every state and edge
    //    replayed directly from `Coalescer::new(policy)` on a clean subset of the spec).
    let mut conform_sut = RealCoalescerSut::new(false);
    model.conform(
        &space,
        &mut conform_sut,
        &ConformOptions {
            name: "coalescer_conform".to_owned(),
            mode: SweepMode::FirstFailure,
        },
    );
}

// ═══════════════════════════════════════════════════════════════════════════════════════════════
// 3. [REAL PRODUCTION SUT] CellsState + Screen + Backlog/SessionInbox + Coalescer PBT
//    ShortLex + SwarmMask + `ReachTracker` driving real `CellsState`, `Screen`, `Backlog`,
//    `SessionInbox`, and `Coalescer`, verified by wire-level conservation invariants,
//    shadow `BacklogOracle`, and an independent cell-by-cell `RefGrid` screen-content oracle.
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

/// Shadow reference model of `crate::inbox::Backlog` accounting (`content_bytes`, `tail_bytes`,
/// `wholes`, `other_bytes`, `gap`, `dropped_live_cells`, `thin_others`). Wire-level conservation
/// (`live_pushed == live_drained + dropped`, `conn_pushed == conn_drained`) and [`RefGrid`] are
/// checked independently of this shadow.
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
    fn push(&mut self, event: Event, max_bytes: usize, bug_drop_no_credit: bool) {
        let w = event_byte_weight(&event);
        let c = oracle_content_of(&event);
        match c {
            OracleContent::Whole => {
                if self.content_bytes > 0 && self.content_bytes + w > max_bytes {
                    self.drop_content(bug_drop_no_credit);
                }
            }
            OracleContent::Part => {
                if self.tail_bytes > 0 && self.tail_bytes + w > max_bytes {
                    self.drop_content(bug_drop_no_credit);
                    if oracle_is_live_cells(&event) && !bug_drop_no_credit {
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

    fn drop_content(&mut self, bug_drop_no_credit: bool) {
        if !bug_drop_no_credit {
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

#[derive(Clone, Copy, Debug, Default)]
struct PbtMutants {
    backlog_drops_without_credit: bool,
    cells_accepts_delta_across_gap: bool,
    scroll_skips_screen_cells: bool,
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
    let (cursor_col, cursor_row, cursor_flags) = if view {
        (
            0,
            0,
            CellsHeader::pack_cursor_flags(false, false, false, WireCursorShape::Block, false),
        )
    } else {
        (
            (tape.pick(u64::from(cols)) as u16).min(cols.saturating_sub(1)),
            (tape.pick(u64::from(rows)) as u16).min(rows.saturating_sub(1)),
            CellsHeader::pack_cursor_flags(true, tape.bool(), false, WireCursorShape::Block, false),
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
        || screen.row_gen.len() != usize::from(screen.rows)
        || screen.wrapped.len() != usize::from(screen.rows)
    {
        return false;
    }
    if screen.row_gen.iter().any(|&g| g > screen.generation) {
        return false;
    }
    for c in &screen.cells {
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

/// Independent reference screen-grid oracle tracking visible cell contents (`0`/blank, scalar,
/// or grapheme cluster), cell widths, soft-wrap flags, and hyperlink spans directly from
/// accepted wire [`CellsFrame`]s — sharing zero code with [`CellsState`].
#[derive(Clone, Debug)]
struct RefGrid {
    cols: u16,
    rows: u16,
    cells: Vec<RefCellContent>,
    widths: Vec<u8>,
    wrapped: Vec<bool>,
    /// `(row, start_col, end_col, uri)` sorted by `(row, start_col)`.
    spans: Vec<(u16, u16, u16, String)>,
}

impl RefGrid {
    fn new(cols: u16, rows: u16) -> Self {
        let n = usize::from(cols) * usize::from(rows);
        Self {
            cols,
            rows,
            cells: vec![RefCellContent::Blank; n],
            widths: vec![1; n],
            wrapped: vec![false; usize::from(rows)],
            spans: Vec::new(),
        }
    }

    fn write_row(&mut self, frame: &CellsFrame, row: &WireRow) {
        let cols = usize::from(self.cols);
        let base = usize::from(row.row_y) * cols;
        for x in 0..cols {
            let (content, width) = match row.cells.get(x) {
                None => (RefCellContent::Blank, 1),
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
                    (content, wc.width)
                }
            };
            self.cells[base + x] = content;
            self.widths[base + x] = width;
        }
        // Wide tail (`width == 0` following a `width == 2` head) always carries blank content.
        for x in 1..cols {
            if self.widths[base + x] == 0 && self.widths[base + x - 1] == 2 {
                self.cells[base + x] = RefCellContent::Blank;
            }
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
        let old_widths = self.widths.clone();
        let old_wrapped = self.wrapped.clone();

        for r in s.top..s.bottom {
            let src = i32::from(r) - delta;
            let dst_base = usize::from(r) * cols;
            if src >= top && src < bottom {
                let src_base = src as usize * cols;
                self.cells[dst_base..dst_base + cols]
                    .clone_from_slice(&old_cells[src_base..src_base + cols]);
                self.widths[dst_base..dst_base + cols]
                    .copy_from_slice(&old_widths[src_base..src_base + cols]);
                self.wrapped[usize::from(r)] = old_wrapped[src as usize];
            } else {
                self.cells[dst_base..dst_base + cols].fill(RefCellContent::Blank);
                self.widths[dst_base..dst_base + cols].fill(1);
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

    /// Applies an accepted `CellsFrame` to the reference grid.
    /// Note: in [`CellsState::apply`], `FULL | VIEW` scrollback frames also execute `apply_full`
    /// and paint the viewport into `screen` (hiding the cursor), so `FULL` replaces `RefGrid`
    /// unconditionally while `DELTA` applies `ScrollShift` then overwrites dirty rows.
    fn apply(&mut self, frame: &CellsFrame) {
        let h = &frame.header;
        if h.is_full() {
            *self = Self::new(h.cols, h.rows);
        } else if let Some(s) = frame.scroll {
            self.apply_scroll(s);
        }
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
    }

    fn matches(&self, screen: &Screen) -> bool {
        if (screen.cols, screen.rows) != (self.cols, self.rows) {
            return false;
        }
        if screen.cells.len() != self.cells.len() || screen.wrapped != self.wrapped {
            return false;
        }
        for (idx, cell) in screen.cells.iter().enumerate() {
            if cell.width != self.widths[idx] {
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
            if actual != self.cells[idx] {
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

fn pbt_reach_template() -> ReachTracker {
    let mut rt = ReachTracker::new();
    for name in [
        "credit_conservation",
        "backlog_byte_accounting",
        "conn_events_preserved",
        "screen_invariants",
        "screen_content_matches_ref",
        "view_hides_cursor",
        "no_delta_during_resync",
        "no_delta_across_gap_or_mismatch",
        "repaint_failed_clears_latch",
    ] {
        rt.expect(ReachKind::Always, name);
    }
    for name in [
        "full_applied",
        "delta_applied",
        "view_applied",
        "request_repaint",
        "dropped_delta",
        "decode_failed",
        "backlog_overflow_dropped_live_cells",
        "backlog_thin_others",
        "backlog_adopt_early",
        "sync_active_applied",
        "has_scroll_applied",
        "subregion_scroll_applied",
        "scroll_moves_unwritten_diff_row",
        "conceal_blanked",
        "reverse_video_applied",
        "dec2026_timeout",
        "repaint_failed_recovery",
        "lag_resync_recovery",
        "size_mismatch_resync",
        "gap_resync",
        "cluster_and_link_applied",
    ] {
        rt.expect(ReachKind::Sometimes, name);
    }
    rt
}

fn run_cells_and_backlog_trial(
    tape: &mut Tape,
    rt: &mut ReachTracker,
    mutants: PbtMutants,
) -> bool {
    // Groce swarm masks: action subset + fault subset (0 = off so ShortLex strips unused faults).
    let action_mask = swarm_mask(tape, 8);
    let fault_mask = swarm_fault_mask(tape, 6);
    tape.show("action_mask", action_mask.bits());
    tape.show("fault_mask", fault_mask.bits());

    // 1. Standalone `Backlog` with tiny `max_bytes` (512 B) adopted into `SessionInbox::new(4096)`.
    let mut early = Backlog::default();
    let mut early_oracle = BacklogOracle::default();
    let mut live_pushed = 0u64;
    let mut live_drained = 0u64;
    let mut total_dropped_live_cells = 0u64;
    let mut conn_pushed: Vec<ConnTag> = Vec::new();
    let mut conn_drained: Vec<ConnTag> = Vec::new();

    const SHAPES: &[(u16, u16)] = &[(4, 2), (6, 3), (3, 3), (8, 4)];
    let (mut cur_cols, mut cur_rows) = SHAPES[tape.pick(SHAPES.len() as u64) as usize];
    let mut next_frame_id = 1u64;
    let mut seq = 1u64;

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
                early_oracle.push(ev, tiny_max, mutants.backlog_drops_without_credit);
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

    let mut state = CellsState::new(&Theme::default());
    let mut screen = Screen::new(cur_cols, cur_rows);
    let mut ref_grid: Option<RefGrid> = None;
    let mut coalescer = Coalescer::new(test_coalesce_policy());
    let t0 = Instant::now();
    let mut clock_ms = 0u64;
    let mut ver = 1u64;

    let steps = 10 + tape.pick(18) as usize;
    for step in 0..steps {
        let op = tape.pick(12);
        match op {
            // Push valid live FULL (possibly resizing or changing REVERSE_VIDEO/SYNC_ACTIVE).
            0 | 1 => {
                if tape.bool() {
                    (cur_cols, cur_rows) = SHAPES[tape.pick(SHAPES.len() as u64) as usize];
                }
                let sync = fault_mask.enabled(0) && tape.bool();
                let rev = tape.bool();
                let payload = build_wire_cells_frame(
                    tape, cur_cols, cur_rows, 1, seq, true, false, sync, rev, false, 0,
                );
                next_frame_id = 2;
                seq += 10;
                live_pushed += 1;
                let ev = Event::Cells { handle: 1, payload };
                assert!(inbox.push(ev.clone()));
                oracle.push(ev, max_bytes, mutants.backlog_drops_without_credit);
            }
            // Push valid live DELTA (with optional HAS_SCROLL, SYNC_ACTIVE, REVERSE_VIDEO, or heavy valid URI payload for overflow).
            2 | 3 => {
                let expected_id = state.last_frame_id.map_or(next_frame_id, |id| id + 1);
                let sync = tape.bool();
                let rev = tape.bool();
                let scroll = tape.bool();
                // Fault bit 1: large valid hyperlink URI payload (~2.5 KiB) to trigger bounded Backlog overflow!
                let pad = if fault_mask.enabled(1) && tape.pick(3) == 0 {
                    2400
                } else {
                    0
                };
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
                    pad,
                );
                next_frame_id = expected_id + 1;
                seq += 10;
                live_pushed += 1;
                let ev = Event::Cells { handle: 1, payload };
                assert!(inbox.push(ev.clone()));
                oracle.push(ev, max_bytes, mutants.backlog_drops_without_credit);
            }
            // Push VIEW frame (must NEVER consume or return FRAME_ACK credits!).
            4 => {
                let payload = build_wire_cells_frame(
                    tape, cur_cols, cur_rows, 1, seq, true, true, false, false, false, 0,
                );
                let ev = Event::Cells { handle: 1, payload };
                assert!(inbox.push(ev.clone()));
                oracle.push(ev, max_bytes, mutants.backlog_drops_without_credit);
            }
            // Push out-of-order gap delta or size-mismatch delta.
            5 => {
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
                live_pushed += 1;
                let ev = Event::Cells { handle: 1, payload };
                assert!(inbox.push(ev.clone()));
                oracle.push(ev, max_bytes, mutants.backlog_drops_without_credit);
            }
            // Push corrupt CELLS payload (triggers RequestRepaint then DecodeFailed on 2nd consecutive).
            6 => {
                let corrupt = if tape.bool() {
                    vec![0xde, 0xad, 0xbe, 0xef, 0x01]
                } else {
                    // Valid header format but 4096x4096 exceeds MAX_VIEWER_CELLS (2 Mi).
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
                // Note: a 5-byte corrupt payload does not have VIEW bit set -> counts as live!
                if !termd_client::cells_payload_is_view(&corrupt) {
                    live_pushed += 1;
                }
                let ev = Event::Cells {
                    handle: 1,
                    payload: corrupt,
                };
                assert!(inbox.push(ev.clone()));
                oracle.push(ev, max_bytes, mutants.backlog_drops_without_credit);
            }
            // Flood non-content events (State, Size, Title, Bell, Clipboard) + connection events to exercise `thin_others`.
            7 => {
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
                // Burst enough titles/states/sizes/clipboards to cross `max_bytes` and fire `thin_others`.
                let burst = if fault_mask.enabled(2) || tape.bool() {
                    18
                } else {
                    3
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
                    oracle.push(ev, max_bytes, mutants.backlog_drops_without_credit);
                }
                rt.sometimes("backlog_thin_others", oracle.thinning_drops > 0);
            }
            // Control operations: on_lagged / on_repaint_failed / theme re-resolve.
            8 => match tape.pick(3) {
                0 => {
                    state.on_lagged();
                    rt.sometimes("lag_resync_recovery", state.lag_resync_pending);
                }
                1 => {
                    let was_awaiting = state.awaiting_resync;
                    state.on_repaint_failed();
                    if !rt.always("repaint_failed_clears_latch", !state.awaiting_resync) {
                        return false;
                    }
                    rt.sometimes("repaint_failed_recovery", was_awaiting);
                }
                _ => {
                    let alt = Theme {
                        fg: rgb(0xaa, 0xbb, 0xcc),
                        ..Theme::default()
                    };
                    let _ = state.re_resolve_theme(&alt, &mut screen);
                    if !rt.always("screen_invariants", check_screen_invariants(&screen)) {
                        return false;
                    }
                    if let Some(ref grid) = ref_grid {
                        if !rt.always("screen_content_matches_ref", grid.matches(&screen)) {
                            return false;
                        }
                    }
                }
            },
            // Drain batch from `SessionInbox` and feed into real `CellsState` + `Screen` + `Coalescer`.
            _ => {
                let budget = match tape.pick(3) {
                    0 => 512,
                    1 => 4096,
                    _ => usize::MAX,
                };
                if !drain_and_apply_batch(
                    &inbox,
                    &mut oracle,
                    &mut state,
                    &mut screen,
                    &mut ref_grid,
                    &mut coalescer,
                    t0,
                    &mut clock_ms,
                    budget,
                    mutants,
                    rt,
                    &mut live_drained,
                    &mut total_dropped_live_cells,
                    &mut conn_drained,
                ) {
                    return false;
                }
            }
        }

        // Check `Backlog` byte-accounting & counter invariants after every step.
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
        let credit_ok = live_pushed
            == live_drained
                + total_dropped_live_cells
                + u64::from(oracle.dropped_live_cells)
                + oracle.live_cells_in_queue();
        if !rt.always("credit_conservation", credit_ok) {
            return false;
        }
    }

    // Final full drain so zero events remain queued and end-to-end credit & connection conservation hold.
    while inbox.has_queued_items() || oracle.gap || oracle.dropped_live_cells > 0 {
        if !drain_and_apply_batch(
            &inbox,
            &mut oracle,
            &mut state,
            &mut screen,
            &mut ref_grid,
            &mut coalescer,
            t0,
            &mut clock_ms,
            usize::MAX,
            mutants,
            rt,
            &mut live_drained,
            &mut total_dropped_live_cells,
            &mut conn_drained,
        ) {
            return false;
        }
    }

    if !rt.always(
        "credit_conservation",
        live_pushed == live_drained + total_dropped_live_cells,
    ) {
        return false;
    }
    if !rt.always("conn_events_preserved", conn_pushed == conn_drained) {
        return false;
    }
    if !rt.always("screen_invariants", check_screen_invariants(&screen)) {
        return false;
    }
    true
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

#[expect(
    clippy::too_many_arguments,
    reason = "single-step inbox drain feeding real CellsState, Screen, RefGrid, Coalescer, and ReachTracker"
)]
fn drain_and_apply_batch(
    inbox: &SessionInbox,
    oracle: &mut BacklogOracle,
    state: &mut CellsState,
    screen: &mut Screen,
    ref_grid: &mut Option<RefGrid>,
    coalescer: &mut Coalescer,
    t0: Instant,
    clock_ms: &mut u64,
    budget: usize,
    mutants: PbtMutants,
    rt: &mut ReachTracker,
    live_drained: &mut u64,
    total_dropped_live_cells: &mut u64,
    conn_drained: &mut Vec<ConnTag>,
) -> bool {
    let mut batch = Vec::new();
    let drained = inbox.drain_batch(&mut batch, budget);
    let (exp_batch, exp_gap, exp_dropped) = oracle.drain_batch(budget);

    let effective_dropped = if mutants.backlog_drops_without_credit {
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
    if drained.gap {
        state.on_frames_dropped();
    }

    for ev in batch {
        if let Some(tag) = conn_tag_of(&ev) {
            conn_drained.push(tag);
            continue;
        }
        let Event::Cells { payload, .. } = ev else {
            continue;
        };
        if !termd_client::cells_payload_is_view(&payload) {
            *live_drained += 1;
        }
        let was_resync = state.awaiting_resync || state.lag_resync_pending;
        let prev_frame_id = state.last_frame_id;
        let prev_dims = (state.cols, state.rows);

        match state.decode("verify", &payload) {
            Ok(frame) => {
                let h = frame.header;
                let is_delta = !h.is_full();
                let has_scroll = frame.scroll.is_some();
                let is_gap =
                    is_delta && prev_frame_id.map(|f| f.wrapping_add(1)) != Some(h.frame_id);
                let is_size_mismatch = is_delta && (h.cols, h.rows) != prev_dims;

                let accepted_frame = frame.clone();
                let prev_reverse = state.reverse_video;
                let pre_cells = if mutants.scroll_skips_screen_cells && has_scroll {
                    Some(screen.cells.clone())
                } else {
                    None
                };

                // Mutant: deliberately bypass gap/mismatch rejection by pretending `last_frame_id` matched.
                if mutants.cells_accepts_delta_across_gap && is_delta && !was_resync && is_gap {
                    state.last_frame_id = Some(h.frame_id.wrapping_sub(1));
                }

                let step = state.apply("verify", frame, screen);
                if is_delta
                    && was_resync
                    && !rt.always("no_delta_during_resync", matches!(step, CellsStep::Dropped))
                {
                    return false;
                }
                if is_delta
                    && !was_resync
                    && (is_gap || is_size_mismatch)
                    && !rt.always(
                        "no_delta_across_gap_or_mismatch",
                        !matches!(step, CellsStep::Applied(_)),
                    )
                {
                    return false;
                }
                match step {
                    CellsStep::Applied(ap) => {
                        if !h.is_full()
                            && !rt.always("screen_content_matches_ref", ref_grid.is_some())
                        {
                            return false;
                        }

                        // Mutant simulating broken `CellsState::apply_scroll` missing
                        // `screen.cells.copy_within`: restore non-vacated, non-dirty scrolled rows
                        // to their pre-scroll `screen.cells` when no color/reverse-video change
                        // forced full-row re-resolution.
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

                        let scroll_moved_unwritten_diff = if let (Some(prev_ref), Some(s)) =
                            (ref_grid.as_ref(), accepted_frame.scroll)
                        {
                            let recolor = accepted_frame.colors.is_some()
                                || accepted_frame.header.is_reverse_video() != prev_reverse;
                            let cols = usize::from(prev_ref.cols);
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
                                    prev_ref.cells[src * cols..(src + 1) * cols]
                                        != prev_ref.cells[dst * cols..(dst + 1) * cols]
                                })
                        } else {
                            false
                        };
                        let has_subregion_scroll = accepted_frame
                            .scroll
                            .is_some_and(|s| s.top > 0 || s.bottom < h.rows);
                        let has_conceal = accepted_frame.rows.iter().any(|r| {
                            r.cells.iter().any(|wc| {
                                wc.content != 0
                                    && accepted_frame.styles[usize::from(wc.style_idx)].attrs
                                        & attrs::CONCEAL
                                        != 0
                            })
                        });

                        let grid = ref_grid.get_or_insert_with(|| RefGrid::new(h.cols, h.rows));
                        grid.apply(&accepted_frame);
                        if !rt.always("screen_content_matches_ref", grid.matches(screen)) {
                            return false;
                        }
                        if !rt.always("view_hides_cursor", !ap.view || !screen.cursor.visible) {
                            return false;
                        }

                        rt.sometimes("full_applied", ap.full);
                        rt.sometimes("delta_applied", !ap.full);
                        rt.sometimes("view_applied", ap.view);
                        rt.sometimes("sync_active_applied", ap.sync_active);
                        rt.sometimes("has_scroll_applied", has_scroll);
                        rt.sometimes("subregion_scroll_applied", has_subregion_scroll);
                        rt.sometimes(
                            "scroll_moves_unwritten_diff_row",
                            scroll_moved_unwritten_diff,
                        );
                        rt.sometimes("conceal_blanked", has_conceal);
                        rt.sometimes("reverse_video_applied", h.is_reverse_video());
                        rt.sometimes(
                            "cluster_and_link_applied",
                            !screen.clusters.is_empty() && !screen.link_spans.is_empty(),
                        );

                        // Drive real `Coalescer` with synthetic `Instant` when `SYNC_ACTIVE` is set
                        // so `dec2026_timeout` is exercised against real production types.
                        let now = t0 + Duration::from_millis(*clock_ms);
                        if ap.full {
                            coalescer.mark_immediate();
                        } else {
                            coalescer.note_output(now);
                        }
                        if matches!(
                            coalescer.poll(now, ap.sync_active, || false),
                            PublishDecision::WaitUntil(_)
                        ) && ap.sync_active
                        {
                            *clock_ms += u64::from(COALESCE_SYNC_TIMEOUT_TICKS) * COALESCE_TICK_MS;
                            let later = t0 + Duration::from_millis(*clock_ms);
                            let dec = coalescer.poll(later, true, || false);
                            let timed_out = coalescer.sync_timed_out(later);
                            rt.sometimes(
                                "dec2026_timeout",
                                timed_out && dec == PublishDecision::PublishNow,
                            );
                            coalescer.record_published();
                        } else {
                            coalescer.record_published();
                        }
                    }
                    CellsStep::RequestRepaint => {
                        rt.sometimes("request_repaint", true);
                        rt.sometimes("gap_resync", is_gap && !is_size_mismatch);
                        rt.sometimes("size_mismatch_resync", is_size_mismatch);
                    }
                    CellsStep::Dropped => {
                        rt.sometimes("dropped_delta", true);
                    }
                    CellsStep::DecodeFailed(_) => {
                        rt.sometimes("decode_failed", true);
                    }
                }
            }
            Err(step) => match step {
                CellsStep::RequestRepaint => {
                    rt.sometimes("request_repaint", true);
                }
                CellsStep::Dropped => {
                    rt.sometimes("dropped_delta", true);
                }
                CellsStep::DecodeFailed(_) => {
                    rt.sometimes("decode_failed", true);
                }
                CellsStep::Applied(_) => unreachable!("decode never returns Applied"),
            },
        }
        if !rt.always("screen_invariants", check_screen_invariants(screen)) {
            return false;
        }
        if let Some(ref grid) = ref_grid {
            if !rt.always("screen_content_matches_ref", grid.matches(screen)) {
                return false;
            }
        }
    }
    true
}

#[test]
fn cells_state_and_backlog_pbt_with_shortlex_and_reach() {
    let template = pbt_reach_template();
    let mut campaign_reach = template.clone();
    let opts = TrialOptions {
        name: "cells_backlog_pbt".to_owned(),
        seed: 0x51a7_c311,
        trials: 80,
        shrink_replays: 256,
        ..TrialOptions::default()
    };
    let proof = pbt::check(&opts, |tape| {
        let mut rt = template.clone();
        let ok = run_cells_and_backlog_trial(tape, &mut rt, PbtMutants::default());
        if !tape.is_rejected() && ok && !rt.failed() {
            campaign_reach.merge(&rt);
        }
        ok && !rt.failed()
    });
    proof.assert_ok();
    campaign_reach.assert_all();
}

// ═══════════════════════════════════════════════════════════════════════════════════════════════
// 4. [ABSTRACT CONCURRENCY DESIGN SPEC] 3-Actor Pipeline DPOR + RelayDetector + WeakMem
//    Model-only concurrency spec over a toy `VecDeque<usize>` inbox (single-oldest drop, NOT
//    production `Backlog`'s drop-all rule), integer credits, and an abstract two-atomic
//    `WeakMem` mailbox spec (not wired to `session/worker.rs`). The only production code
//    executed here is `CellsState::decode`/`apply` on 4 fixed frames.
// ═══════════════════════════════════════════════════════════════════════════════════════════════

const OBJ_CREDIT: u64 = 1;
const OBJ_INBOX: u64 = 2;
const OBJ_MAILBOX: u64 = 3;

#[derive(Clone, Copy, Debug, Default)]
struct DporMutants {
    leak_credit_on_overflow: bool,
    drop_worker_wakeup: bool,
    stale_mailbox_overwrite: bool,
}

fn make_dpor_payloads() -> [Vec<u8>; 4] {
    let mk = |full: bool, frame_id: u64, seq: u64, ch: u8| -> Vec<u8> {
        let frame = CellsFrame {
            header: CellsHeader {
                seq,
                frame_id,
                cols: 2,
                rows: 1,
                flags: if full { cells_flags::FULL } else { 0 },
                cursor_col: 0,
                cursor_row: 0,
                cursor_flags: CellsHeader::pack_cursor_flags(
                    true,
                    false,
                    false,
                    WireCursorShape::Block,
                    false,
                ),
                format_ver: CELLS_FORMAT_VER,
                dirty_row_count: 1,
            },
            scroll: None,
            colors: None,
            styles: vec![WireStyle::DEFAULT],
            rows: vec![WireRow {
                row_y: 0,
                flags: 0,
                cells: vec![WireCell {
                    content: u32::from(ch),
                    style_idx: 0,
                    width: 1,
                }],
            }],
            clusters: Vec::new(),
            hyperlinks: None,
        };
        encode_cells_payload(&frame).expect("valid DPOR cells payload")
    };
    // Frame 0: initial FULL; Frames 1..=2: sequential deltas; Frame 3: resync FULL so every
    // overflow schedule recovers cleanly through real `CellsState::apply`.
    [
        mk(true, 1, 10, b'A'),
        mk(false, 2, 20, b'B'),
        mk(false, 3, 30, b'C'),
        mk(true, 1, 40, b'D'),
    ]
}

fn dpor_cells_pipeline(
    prefix: &[u16],
    payloads: &[Vec<u8>; 4],
    mutants: DporMutants,
) -> ConcRunResult {
    const N_FRAMES: u64 = 4; // > CELLS_INFLIGHT_WINDOW (3), forcing credit backpressure!
    const INBOX_CAP: usize = 2;
    const W: u32 = CELLS_INFLIGHT_WINDOW as u32;

    // Shared abstract state across Actor 0 (Producer), Actor 1 (Worker), Actor 2 (UI Reader).
    let mut daemon_credits: u32 = W;
    let mut inbox: VecDeque<usize> = VecDeque::new();
    let mut inbox_dropped: u32 = 0;
    let mut inbox_gap = false;
    let mut inbox_closed = false;
    let mut worker_parked = false;
    let mut producer_parked = false;

    let mut mailbox_gen: u64 = 0;
    let mut mailbox_payload: u64 = 0;
    let mut mailbox_dirty = false;
    let mut worker_done = false;
    let mut ui_done = false;

    // Actor-local state (Actor 1 feeds 4 fixed frames through `CellsState` + `Screen`).
    let mut sent: u64 = 0;
    let mut prod_holding_credit = false;
    let mut prod_done = false;

    let mut cells_state = CellsState::new(&Theme::default());
    let mut screen = Screen::new(2, 1);
    let mut worker_pending_acks: u32 = 0;
    let mut worker_screen_gen: u64 = 0;
    let mut worker_dirty = false;
    let mut drained_count: u64 = 0;
    let mut acked_total: u64 = 0;

    let mut ui_seen_gen: u64 = 0;
    let mut gen_regressed = false;
    let mut torn_read = false;

    let mut relay = RelayDetector::with_capacity(16, 8);
    let mut relay_tripped: Option<String> = None;

    let mut choices = Vec::new();
    let mut events = Vec::new();
    let mut enabled_at = Vec::new();
    let mut last_actor = 0u16;

    let progress_hash = |sent: u64,
                         drained: u64,
                         acked: u64,
                         mgen: u64,
                         ugen: u64,
                         closed: bool,
                         wdone: bool|
     -> u64 {
        sent | (drained << 8)
            | (acked << 16)
            | (mgen << 24)
            | (ugen << 32)
            | (u64::from(closed) << 40)
            | (u64::from(wdone) << 41)
    };

    for step in 0..64usize {
        let mut en = Vec::with_capacity(3);
        // Actor 0 (Daemon Producer): enabled when holding a credit to push, or has credit for next frame.
        if !prod_done && (prod_holding_credit || (sent < N_FRAMES && daemon_credits > 0)) {
            en.push(0);
        }
        // Actor 1 (abstract worker): enabled whenever awake and not finished (either processes
        // inbox/ack/publish/close work, or explicitly parks on an empty inbox).
        if !worker_done && !worker_parked {
            en.push(1);
        }
        // Actor 2 (UI Reader): enabled when mailbox was published (`mailbox_dirty`) or worker finished.
        if !ui_done && (mailbox_dirty || worker_done) {
            en.push(2);
        }
        if en.is_empty() {
            break;
        }
        let actor = prefix
            .get(step)
            .copied()
            .filter(|a| en.contains(a))
            .unwrap_or_else(|| {
                if en.contains(&last_actor) {
                    last_actor
                } else {
                    en[0]
                }
            });
        last_actor = actor;
        enabled_at.push(en);
        choices.push(actor);

        let ev = match actor {
            0 => {
                if !prod_holding_credit && sent < N_FRAMES {
                    // Step 0a: acquire credit from daemon `W=3` sliding window.
                    daemon_credits -= 1;
                    prod_holding_credit = true;
                    producer_parked = false;
                    ConcEvent {
                        actor: 0,
                        obj: OBJ_CREDIT,
                        access: ConcAccess::Rmw,
                        site: 1,
                        value: u64::from(daemon_credits),
                        progress: progress_hash(
                            sent,
                            drained_count,
                            acked_total,
                            mailbox_gen,
                            ui_seen_gen,
                            inbox_closed,
                            worker_done,
                        ),
                    }
                } else {
                    // Step 0b: push CELLS frame into bounded inbox (closing on final frame) & wake worker.
                    let idx = sent as usize;
                    sent += 1;
                    prod_holding_credit = false;
                    if inbox.len() >= INBOX_CAP {
                        let _ = inbox.pop_front();
                        inbox_gap = true;
                        if !mutants.leak_credit_on_overflow {
                            inbox_dropped += 1;
                        }
                    }
                    inbox.push_back(idx);
                    if sent == N_FRAMES {
                        inbox_closed = true;
                        prod_done = true;
                    }
                    let ph = progress_hash(
                        sent,
                        drained_count,
                        acked_total,
                        mailbox_gen,
                        ui_seen_gen,
                        inbox_closed,
                        worker_done,
                    );
                    if worker_parked && !mutants.drop_worker_wakeup {
                        worker_parked = false;
                        if let st @ (RelayStatus::Cycle { .. } | RelayStatus::WakeStorm { .. }) =
                            relay.record_wake(0, 1, ph)
                        {
                            relay_tripped = Some(format!("{st:?}"));
                        }
                    }
                    if sent < N_FRAMES && daemon_credits == 0 {
                        producer_parked = true;
                    }
                    ConcEvent {
                        actor: 0,
                        obj: OBJ_INBOX,
                        access: ConcAccess::Write,
                        site: 2,
                        value: sent,
                        progress: ph,
                    }
                }
            }
            1 => {
                if !inbox.is_empty() || inbox_dropped > 0 {
                    // Step 1a: drain the model's `VecDeque` inbox, decode/apply the fixed frames
                    // through `CellsState` onto `Screen`, and tally credit returns.
                    let dropped = std::mem::take(&mut inbox_dropped);
                    if std::mem::take(&mut inbox_gap) {
                        cells_state.on_frames_dropped();
                    }
                    let mut popped = 0u32;
                    while let Some(idx) = inbox.pop_front() {
                        popped += 1;
                        drained_count += 1;
                        let frame = cells_state
                            .decode("dpor", &payloads[idx])
                            .expect("valid pre-encoded frame");
                        if let CellsStep::Applied(_) = cells_state.apply("dpor", frame, &mut screen)
                        {
                            worker_screen_gen = screen.generation;
                            worker_dirty = true;
                        }
                    }
                    worker_pending_acks += dropped + popped;
                    ConcEvent {
                        actor: 1,
                        obj: OBJ_INBOX,
                        access: ConcAccess::Rmw,
                        site: 10,
                        value: worker_screen_gen,
                        progress: progress_hash(
                            sent,
                            drained_count,
                            acked_total,
                            mailbox_gen,
                            ui_seen_gen,
                            inbox_closed,
                            worker_done,
                        ),
                    }
                } else if worker_pending_acks > 0 {
                    // Step 1b: return `FRAME_ACK` credits to daemon window.
                    let grant = std::mem::take(&mut worker_pending_acks);
                    daemon_credits += grant;
                    acked_total += u64::from(grant);
                    let ph = progress_hash(
                        sent,
                        drained_count,
                        acked_total,
                        mailbox_gen,
                        ui_seen_gen,
                        inbox_closed,
                        worker_done,
                    );
                    if producer_parked {
                        producer_parked = false;
                        if let st @ (RelayStatus::Cycle { .. } | RelayStatus::WakeStorm { .. }) =
                            relay.record_wake(1, 0, ph)
                        {
                            relay_tripped = Some(format!("{st:?}"));
                        }
                    }
                    ConcEvent {
                        actor: 1,
                        obj: OBJ_CREDIT,
                        access: ConcAccess::Rmw,
                        site: 11,
                        value: u64::from(daemon_credits),
                        progress: ph,
                    }
                } else if worker_dirty {
                    // Step 1c: latest-wins mailbox publish.
                    worker_dirty = false;
                    // Mutant `stale_mailbox_overwrite`: triggers only under a real interleaving
                    // where UI already swapped an earlier generation (`ui_seen_gen > 0`), so DPOR
                    // must reverse the `OBJ_MAILBOX` race rather than finding it on schedule 1.
                    let next_gen = if mutants.stale_mailbox_overwrite && ui_seen_gen > 0 {
                        ui_seen_gen - 1
                    } else {
                        worker_screen_gen
                    };
                    mailbox_payload = next_gen;
                    mailbox_gen = next_gen;
                    mailbox_dirty = true;
                    let ph = progress_hash(
                        sent,
                        drained_count,
                        acked_total,
                        mailbox_gen,
                        ui_seen_gen,
                        inbox_closed,
                        worker_done,
                    );
                    if let st @ (RelayStatus::Cycle { .. } | RelayStatus::WakeStorm { .. }) =
                        relay.record_wake(1, 2, ph)
                    {
                        relay_tripped = Some(format!("{st:?}"));
                    }
                    ConcEvent {
                        actor: 1,
                        obj: OBJ_MAILBOX,
                        access: ConcAccess::Write,
                        site: 12,
                        value: mailbox_gen,
                        progress: ph,
                    }
                } else if inbox_closed {
                    // Step 1d: cleanly exit once inbox is closed and drained.
                    worker_done = true;
                    ConcEvent {
                        actor: 1,
                        obj: OBJ_MAILBOX,
                        access: ConcAccess::Write,
                        site: 13,
                        value: mailbox_gen,
                        progress: progress_hash(
                            sent,
                            drained_count,
                            acked_total,
                            mailbox_gen,
                            ui_seen_gen,
                            inbox_closed,
                            worker_done,
                        ),
                    }
                } else {
                    // Step 1e: park waiting on inbox activity.
                    worker_parked = true;
                    ConcEvent {
                        actor: 1,
                        obj: OBJ_INBOX,
                        access: ConcAccess::Park,
                        site: 14,
                        value: 0,
                        progress: progress_hash(
                            sent,
                            drained_count,
                            acked_total,
                            mailbox_gen,
                            ui_seen_gen,
                            inbox_closed,
                            worker_done,
                        ),
                    }
                }
            }
            _ => {
                // Actor 2 (UI Reader): latest-wins mailbox swap.
                let g = mailbox_gen;
                let p = mailbox_payload;
                mailbox_dirty = false;
                if g < ui_seen_gen {
                    gen_regressed = true;
                }
                if p != g {
                    torn_read = true;
                }
                ui_seen_gen = g;
                if worker_done && !mailbox_dirty {
                    ui_done = true;
                }
                ConcEvent {
                    actor: 2,
                    obj: OBJ_MAILBOX,
                    access: ConcAccess::Rmw,
                    site: 20,
                    value: g,
                    progress: progress_hash(
                        sent,
                        drained_count,
                        acked_total,
                        mailbox_gen,
                        ui_seen_gen,
                        inbox_closed,
                        worker_done,
                    ),
                }
            }
        };
        events.push(ev);
    }

    // Report pending guarded events for any blocked actor so DPOR reversals stay sound.
    let mut pending = Vec::new();
    if !prod_done {
        pending.push(ConcEvent {
            actor: 0,
            obj: OBJ_CREDIT,
            access: ConcAccess::Read,
            site: 1,
            value: 0,
            progress: 0,
        });
    }
    if !worker_done {
        pending.push(ConcEvent {
            actor: 1,
            obj: OBJ_INBOX,
            access: ConcAccess::Read,
            site: 10,
            value: 0,
            progress: 0,
        });
    }
    if !ui_done {
        pending.push(ConcEvent {
            actor: 2,
            obj: OBJ_MAILBOX,
            access: ConcAccess::Read,
            site: 20,
            value: 0,
            progress: 0,
        });
    }

    let end = if let Some(msg) = relay_tripped {
        ConcRunEnd::Failed {
            tag: "relay_livelock".to_owned(),
            message: msg,
        }
    } else if gen_regressed {
        ConcRunEnd::Failed {
            tag: "stale_gen_regression".to_owned(),
            message: format!("UI generation regressed below {ui_seen_gen}"),
        }
    } else if torn_read {
        ConcRunEnd::Failed {
            tag: "torn_mailbox_read".to_owned(),
            message: "UI read mismatched generation/payload".to_owned(),
        }
    } else if !prod_done || !worker_done || !ui_done {
        ConcRunEnd::Failed {
            tag: "deadlock_or_dropped_wakeup".to_owned(),
            message: format!(
                "unfinished actors: prod_done={prod_done}, worker_done={worker_done}, ui_done={ui_done}, credits={daemon_credits}"
            ),
        }
    } else if daemon_credits != W {
        ConcRunEnd::Failed {
            tag: "credit_leak".to_owned(),
            message: format!("expected {W} returned credits, got {daemon_credits}"),
        }
    } else if ui_seen_gen != worker_screen_gen || ui_seen_gen == 0 {
        ConcRunEnd::Failed {
            tag: "missed_final_publish".to_owned(),
            message: format!("UI saw gen {ui_seen_gen}, worker finalized {worker_screen_gen}"),
        }
    } else {
        ConcRunEnd::Ok
    };

    ConcRunResult {
        events,
        choices,
        enabled_at,
        end,
        pending,
    }
}

/// Abstract [`WeakMem`] design spec for a two-atomic latest-wins publication protocol
/// (not wired to `session/worker.rs`'s mutex-backed screen handoff):
/// Actor 0 writes payload (`addr 0`) then publishes generation (`addr 1`) with `pub_ord`;
/// Actor 1 reads generation (`addr 1`) with `read_ord` then reads payload (`addr 0`) with
/// `Relaxed`. Returns `Err(detail)` if any allowed read-version pair exposes a stale/torn
/// payload (`gen == k && payload < k * 100`).
fn check_weak_mem_mailbox(pub_ord: Ordering, read_ord: Ordering) -> Result<(), String> {
    const ADDR_PAYLOAD: u16 = 0;
    const ADDR_GEN: u16 = 1;

    let mut mem = WeakMem::new(2, 2);
    // Worker publishes frame 1 then frame 2 (latest-wins overwrite).
    mem.write(0, ADDR_PAYLOAD, 100, Ordering::Relaxed);
    mem.write(0, ADDR_GEN, 1, pub_ord);
    mem.write(0, ADDR_PAYLOAD, 200, Ordering::Relaxed);
    mem.write(0, ADDR_GEN, 2, pub_ord);

    for gv in mem.read_versions(1, ADDR_GEN, read_ord) {
        let mut after_gen = mem.clone();
        let gen = after_gen.apply_read(1, ADDR_GEN, gv, read_ord);
        for pv in after_gen.read_versions(1, ADDR_PAYLOAD, Ordering::Relaxed) {
            let mut after_pay = after_gen.clone();
            let payload = after_pay.apply_read(1, ADDR_PAYLOAD, pv, Ordering::Relaxed);
            if gen > 0 && payload < gen * 100 {
                return Err(format!(
                    "stale mailbox payload under ({pub_ord:?}/{read_ord:?}): gen={gen}, payload={payload}"
                ));
            }
        }
    }
    Ok(())
}

#[test]
fn cells_producer_worker_dpor_and_weak_mem() {
    let payloads = make_dpor_payloads();
    let cfg = ConcConfig {
        max_actors: 3,
        max_preemptions: 24,
        max_schedules: 20_000,
        max_steps: 64,
    };
    let verdict = explore_dpor(cfg, |p| {
        dpor_cells_pipeline(p, &payloads, DporMutants::default())
    });
    match verdict {
        ConcVerdict::Proved { schedules, steps } => {
            assert!(
                schedules >= 5 && steps >= 30,
                "DPOR unexpectedly trivial: {schedules} schedules, {steps} steps"
            );
        }
        other => panic!("DPOR expected Proved on clean cells pipeline, got {other:?}"),
    }

    // Release-Acquire mailbox publication MUST forbid stale/torn payloads across all WeakMem views.
    check_weak_mem_mailbox(Ordering::Release, Ordering::Acquire)
        .expect("Release/Acquire latest-wins mailbox must never expose stale payload");

    // Relaxed mailbox publication MUST admit stale reordering (non-vacuity of WeakMem check).
    assert!(
        check_weak_mem_mailbox(Ordering::Relaxed, Ordering::Relaxed).is_err(),
        "Relaxed mailbox must allow stale payload reordering under WeakMem"
    );

    // RelayDetector catches a wake-relay livelock cycle (0 <-> 1 without progress).
    let mut rd = RelayDetector::with_capacity(8, 8);
    assert_eq!(rd.record_wake(0, 1, 42), RelayStatus::Ok);
    assert!(matches!(
        rd.record_wake(1, 0, 42),
        RelayStatus::Cycle { a: 1, b: 0, .. }
    ));
}

// ═══════════════════════════════════════════════════════════════════════════════════════════════
// 5. Fail-First Counterfactual Mutation Gate (`assert_all_break`)
//    Proves non-vacuity of the checkers and oracles above. Mutants 1, 2, and 6–9 mutate the
//    abstract spec models (`ProtoModel`, `dpor_cells_pipeline`, `WeakMem`); Mutants 3–5 and 10
//    inject faults in the SUT wrappers/PBT harness to prove `refine_out`, credit conservation,
//    gap rejection, and `RefGrid` catch those bug classes.
// ═══════════════════════════════════════════════════════════════════════════════════════════════

fn conc_verdict_to_proof(suite: &str, verdict: ConcVerdict) -> Proof<()> {
    match verdict {
        ConcVerdict::Proved { schedules, steps } => Proof::Sampled {
            accepted: schedules + steps,
            rejected: 0,
        },
        ConcVerdict::Bounded { schedules, .. } => Proof::Unknown {
            reason: glyph_verify::model::UnknownReason::BudgetExceeded,
            detail: format!("{suite}: bounded after {schedules} schedules"),
        },
        ConcVerdict::Failed {
            failure: ConcFailure { tag, message, .. },
        } => Proof::Violated {
            id: FailureId::in_suite(suite, tag.clone(), FailureKind::Custom(tag)),
            detail: message,
            witness: Witness::Trace {
                steps: Vec::new(),
                root: None,
            },
            secondary: Vec::new(),
        },
    }
}

#[test]
fn term_session_break_gate_mutations() {
    let mut verdicts = Vec::new();

    // Mutant 1: Daemon credit window allows W=4 (> CELLS_INFLIGHT_WINDOW = 3) -> caught by BFS!
    let m1_model = spec(ProtoModel {
        max_window: CELLS_INFLIGHT_WINDOW as u8 + 1,
        ..ProtoModel::clean()
    });
    let m1 = m1_model.try_explore(&ExploreOptions {
        name: "m1_credit_w4".to_owned(),
        deadlock: true,
        ..ExploreOptions::default()
    });
    verdicts.push(breaks(
        "credit_window_w4_overflow",
        &m1.verdict,
        BreakOptions::default()
            .op("credit_window")
            .kind(FailureKind::Custom("in_flight_exceeded".to_owned())),
    ));

    // Mutant 2: DEC 2026 missing `sync_timeout` -> caught by Tarjan SCC liveness!
    let m2_model = spec(ProtoModel {
        bug_no_sync_timeout: true,
        ..ProtoModel::clean()
    });
    let m2_space = m2_model.explore(&ExploreOptions {
        name: "m2_no_sync_timeout_bfs".to_owned(),
        deadlock: true,
        ..ExploreOptions::default()
    });
    let m2_live = m2_model.try_liveness(
        &m2_space,
        &LivenessOptions {
            name: "m2_no_sync_timeout_live".to_owned(),
        },
    );
    verdicts.push(breaks(
        "dec2026_missing_sync_timeout",
        &m2_live,
        BreakOptions::default().op("~>").kind(FailureKind::Liveness),
    ));

    // Mutant 3: Coalescer blocks `dirty_meta` during active DEC 2026 -> caught by SUT `try_refine_out`!
    let coalescer_spec = spec(CoalesceModel);
    let coalescer_space = coalescer_spec.explore(&ExploreOptions {
        name: "m3_coalesce_spec".to_owned(),
        ..ExploreOptions::default()
    });
    let mut buggy_coalescer = RealCoalescerSut::new(true);
    let m3_proof = coalescer_spec.try_refine_out(
        &coalescer_space,
        &mut buggy_coalescer,
        &RefineOptions {
            name: "m3_coalesce_blocks_meta".to_owned(),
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
        &m3_proof,
        BreakOptions::default().kind(FailureKind::ConformOutput),
    ));

    // Mutant 4: Backlog forgets to count `dropped_live_cells` on overflow -> caught by `pbt::simulate`
    // pinning the exact `credit_conservation` ReachKind::Always invariant + shrunk `bt1_` token!
    let m4_tmpl = pbt_reach_template();
    let m4_sim = pbt::simulate(
        &TrialOptions {
            name: "m4_backlog_credit_leak".to_owned(),
            seed: 1,
            trials: 40,
            shrink_replays: 128,
            ..TrialOptions::default()
        },
        &m4_tmpl,
        |tape, rt| {
            let _ = run_cells_and_backlog_trial(
                tape,
                rt,
                PbtMutants {
                    backlog_drops_without_credit: true,
                    ..PbtMutants::default()
                },
            );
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
        "backlog_forgets_dropped_live_cells",
        &m4_sim.verdict,
        BreakOptions::default().kind(FailureKind::Reach {
            kind: ReachKind::Always,
            name: "credit_conservation".to_owned(),
        }),
    ));

    // Mutant 5: CellsState applies a delta across a `frame_id` gap -> caught by `pbt::simulate`
    // pinning the exact `no_delta_across_gap_or_mismatch` ReachKind::Always invariant + shrunk `bt1_` token!
    let m5_sim = pbt::simulate(
        &TrialOptions {
            name: "m5_cells_delta_across_gap".to_owned(),
            seed: 2,
            trials: 40,
            shrink_replays: 128,
            ..TrialOptions::default()
        },
        &m4_tmpl,
        |tape, rt| {
            let _ = run_cells_and_backlog_trial(
                tape,
                rt,
                PbtMutants {
                    cells_accepts_delta_across_gap: true,
                    ..PbtMutants::default()
                },
            );
        },
    );
    assert!(
        matches!(
            &m5_sim.verdict,
            Proof::Violated { witness, .. } if witness.token().is_some()
        ),
        "m5 must emit a shrunk bt1_ replay token"
    );
    verdicts.push(breaks(
        "cells_state_applies_delta_across_gap",
        &m5_sim.verdict,
        BreakOptions::default().kind(FailureKind::Reach {
            kind: ReachKind::Always,
            name: "no_delta_across_gap_or_mismatch".to_owned(),
        }),
    ));

    // Mutant 6: DPOR pipeline leaks credit on inbox overflow -> caught by `explore_dpor`!
    let payloads = make_dpor_payloads();
    let dpor_cfg = ConcConfig {
        max_actors: 3,
        max_preemptions: 24,
        max_schedules: 5_000,
        max_steps: 64,
    };
    let m6_conc = explore_dpor(dpor_cfg, |p| {
        dpor_cells_pipeline(
            p,
            &payloads,
            DporMutants {
                leak_credit_on_overflow: true,
                ..DporMutants::default()
            },
        )
    });
    let m6_proof = conc_verdict_to_proof("m6_dpor_credit_leak", m6_conc);
    verdicts.push(breaks(
        "dpor_overflow_credit_leak",
        &m6_proof,
        BreakOptions::default()
            .op("credit_leak")
            .kind(FailureKind::Custom("credit_leak".to_owned())),
    ));

    // Mutant 7: DPOR pipeline drops worker wakeup after park -> caught by `explore_dpor`!
    let m7_conc = explore_dpor(dpor_cfg, |p| {
        dpor_cells_pipeline(
            p,
            &payloads,
            DporMutants {
                drop_worker_wakeup: true,
                ..DporMutants::default()
            },
        )
    });
    let m7_proof = conc_verdict_to_proof("m7_dpor_dropped_wakeup", m7_conc);
    verdicts.push(breaks(
        "dpor_dropped_worker_wakeup",
        &m7_proof,
        BreakOptions::default()
            .op("deadlock_or_dropped_wakeup")
            .kind(FailureKind::Custom("deadlock_or_dropped_wakeup".to_owned())),
    ));

    // Mutant 8: DPOR mailbox regresses to stale generation -> caught by `explore_dpor`!
    let m8_conc = explore_dpor(dpor_cfg, |p| {
        dpor_cells_pipeline(
            p,
            &payloads,
            DporMutants {
                stale_mailbox_overwrite: true,
                ..DporMutants::default()
            },
        )
    });
    let m8_proof = conc_verdict_to_proof("m8_dpor_stale_gen", m8_conc);
    verdicts.push(breaks(
        "dpor_stale_mailbox_regression",
        &m8_proof,
        BreakOptions::default()
            .op("stale_gen_regression")
            .kind(FailureKind::Custom("stale_gen_regression".to_owned())),
    ));

    // Mutant 9: WeakMem missing release-acquire barrier on latest-wins mailbox -> caught by `WeakMem`!
    let m9_proof: Proof<()> = match check_weak_mem_mailbox(Ordering::Relaxed, Ordering::Relaxed) {
        Ok(()) => Proof::Sampled {
            accepted: 1,
            rejected: 0,
        },
        Err(detail) => Proof::Violated {
            id: FailureId::in_suite(
                "m9_weak_mem_relaxed",
                "mailbox_barrier",
                FailureKind::Custom("stale_mailbox_payload".to_owned()),
            ),
            detail,
            witness: Witness::Trace {
                steps: Vec::new(),
                root: None,
            },
            secondary: Vec::new(),
        },
    };
    verdicts.push(breaks(
        "weak_mem_missing_release_acquire_barrier",
        &m9_proof,
        BreakOptions::default()
            .op("mailbox_barrier")
            .kind(FailureKind::Custom("stale_mailbox_payload".to_owned())),
    ));

    // Mutant 10: `CellsState::apply_scroll` skips `screen.cells.copy_within` -> caught by
    // `RefGrid` (`screen_content_matches_ref` ReachKind::Always invariant + shrunk `bt1_` token)!
    let m10_sim = pbt::simulate(
        &TrialOptions {
            name: "m10_scroll_skips_screen_cells".to_owned(),
            seed: 3,
            trials: 40,
            shrink_replays: 128,
            ..TrialOptions::default()
        },
        &m4_tmpl,
        |tape, rt| {
            let _ = run_cells_and_backlog_trial(
                tape,
                rt,
                PbtMutants {
                    scroll_skips_screen_cells: true,
                    ..PbtMutants::default()
                },
            );
        },
    );
    assert!(
        matches!(
            &m10_sim.verdict,
            Proof::Violated { witness, .. } if witness.token().is_some()
        ),
        "m10 must emit a shrunk bt1_ replay token"
    );
    verdicts.push(breaks(
        "apply_scroll_skips_screen_cells",
        &m10_sim.verdict,
        BreakOptions::default().kind(FailureKind::Reach {
            kind: ReachKind::Always,
            name: "screen_content_matches_ref".to_owned(),
        }),
    ));

    assert_eq!(verdicts.len(), 10);
    assert_all_break(&verdicts);
}
