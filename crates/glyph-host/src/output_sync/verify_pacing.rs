//! Formal verification and deterministic property-testing suite for real [`OutputSyncState`]
//! (and [`crate::screens::OutputDrawState`], which owns it) across all three production pacing
//! modes: `WaylandFrame`, `DisplayLink`, and `TimerPaced`.
//!
//! Every test is named for the production promise it enforces; the verification method
//! (exhaustive BFS, Tarjan SCC fairness liveness, `Snapshot` SUT refinement via `try_refine_out`,
//! or deterministic `Tape` + `ReachTracker` differential simulation) is stated in its doc comment.
//! Zero stand-ins, zero sleeps, zero `unsafe`.

use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use glyph_verify::{
    simulate, spec, ExploreOptions, FailureId, Fairness, LivenessOptions, Model, Named, Property,
    ReachKind, ReachTracker, RefineOptions, Refused, Snapshot, Sut, Temporal, TrialOptions,
};

use super::*;
use crate::screens::{AcquireHoldCause, OutputDrawState};

const INTERVAL_60: Duration = Duration::from_micros(16_667);
const REFRESH_60_SECS: f64 = 1.0 / 60.0;

// =============================================================================
// Promise 1: Pending damage is always eventually drawn under fair VSync/frame
// callbacks, and quiet outputs settle to 0 Hz idle (nothing spins).
// =============================================================================

/// Abstract clock phase relative to the last present (`DisplayLink`) or active slot (`TimerPaced`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum TimePhase {
    /// No phase anchor (`dl_last_present_t == None` / `next_slot == None`), or `WaylandFrame`.
    Unanchored,
    /// `DisplayLink`: `media_now <= last_t + 1.5 ms` (inside late-arrival guard and `< refresh`).
    /// `TimerPaced`: `now < next_slot` (gated before slot).
    EarlyWindow,
    /// `DisplayLink`: `last_t + 1.5 ms < media_now < last_t + refresh` (past guard, burst window).
    /// `TimerPaced`: `now >= next_slot` (slot reached).
    DueOrBurstWindow,
    /// `DisplayLink`: `media_now >= last_t + refresh` (ready for immediate Frame 0 from `Idle`).
    PastRefresh,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct PacingState {
    phase: TimePhase,
    dl_active: bool,
    dl_dirty: bool,
    redraw_deferred: bool,
    needs_redraw: bool,
    pending_damage: bool,
    animating: bool,
    quiesced: bool,
}

impl PacingState {
    const fn in_flight(self) -> bool {
        self.needs_redraw && !self.redraw_deferred
    }

    const fn is_settled_idle(self) -> bool {
        !self.needs_redraw
            && !self.redraw_deferred
            && !self.dl_active
            && !self.dl_dirty
            && !self.pending_damage
            && !self.animating
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum PacingAct {
    Damage,
    StartAnim,
    StopAnim,
    Quiesce,
    AdvanceTime,
    Vsync,
    ReleaseTimer,
    Present,
    UnsolicitedPresent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PacingPred {
    HasPendingDamage,
    NoPendingDamage,
    Quiesced,
    SettledIdle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PacingLaw {
    AdvanceTime,
    Vsync,
    ReleaseTimer,
    Present,
}

#[derive(Clone, Copy)]
struct PacingModel {
    mode: OutputSyncMode,
}

impl Model<PacingState, PacingAct> for PacingModel {
    fn init(&self, out: &mut Vec<PacingState>) {
        out.push(PacingState {
            phase: TimePhase::Unanchored,
            dl_active: false,
            dl_dirty: false,
            redraw_deferred: false,
            needs_redraw: false,
            pending_damage: false,
            animating: false,
            quiesced: false,
        });
    }

    fn actions(&self, _s: &PacingState, out: &mut Vec<PacingAct>) {
        out.push(PacingAct::Damage);
        out.push(PacingAct::StartAnim);
        out.push(PacingAct::StopAnim);
        out.push(PacingAct::Quiesce);
        out.push(PacingAct::AdvanceTime);
        if self.mode == OutputSyncMode::DisplayLink {
            out.push(PacingAct::Vsync);
        }
        if self.mode == OutputSyncMode::TimerPaced {
            out.push(PacingAct::ReleaseTimer);
        }
        out.push(PacingAct::Present);
        out.push(PacingAct::UnsolicitedPresent);
    }

    fn step(&self, s: &PacingState, a: &PacingAct) -> Option<PacingState> {
        let mut next = *s;
        match *a {
            PacingAct::Damage => {
                if s.quiesced {
                    return None;
                }
                let in_flight = s.in_flight();
                match self.mode {
                    OutputSyncMode::WaylandFrame => {
                        next.redraw_deferred = false;
                        next.needs_redraw = true;
                        next.pending_damage = true;
                    }
                    OutputSyncMode::DisplayLink => {
                        if !in_flight {
                            if !s.dl_active {
                                let ready_frame0 = matches!(
                                    s.phase,
                                    TimePhase::Unanchored | TimePhase::PastRefresh
                                );
                                if ready_frame0 {
                                    next.dl_dirty = false;
                                    next.redraw_deferred = false;
                                } else {
                                    next.dl_dirty = true;
                                    next.dl_active = true;
                                    next.redraw_deferred = true;
                                }
                            } else {
                                next.dl_dirty = true;
                                next.redraw_deferred = true;
                            }
                        }
                        next.needs_redraw = true;
                        next.pending_damage = true;
                    }
                    OutputSyncMode::TimerPaced => {
                        if s.phase == TimePhase::EarlyWindow {
                            if !in_flight {
                                next.redraw_deferred = true;
                            }
                        } else {
                            next.redraw_deferred = false;
                        }
                        next.needs_redraw = true;
                        next.pending_damage = true;
                    }
                }
                Some(next)
            }
            PacingAct::StartAnim => {
                if s.quiesced || s.animating {
                    return None;
                }
                let in_flight = s.in_flight();
                next.animating = true;
                match self.mode {
                    OutputSyncMode::WaylandFrame => {
                        if !in_flight {
                            next.redraw_deferred = false;
                        }
                        next.needs_redraw = true;
                    }
                    OutputSyncMode::DisplayLink => {
                        if in_flight {
                            next.needs_redraw = true;
                        } else if !s.dl_active {
                            let ready_frame0 =
                                matches!(s.phase, TimePhase::Unanchored | TimePhase::PastRefresh);
                            if ready_frame0 {
                                next.dl_dirty = false;
                                next.redraw_deferred = false;
                            } else {
                                next.dl_dirty = true;
                                next.dl_active = true;
                                next.redraw_deferred = true;
                            }
                            next.needs_redraw = true;
                        } else if s.dl_dirty {
                            next.needs_redraw = true;
                        }
                    }
                    OutputSyncMode::TimerPaced => {
                        if !in_flight {
                            next.redraw_deferred = s.phase == TimePhase::EarlyWindow;
                        }
                        next.needs_redraw = true;
                    }
                }
                Some(next)
            }
            PacingAct::StopAnim => {
                if !s.animating {
                    return None;
                }
                next.animating = false;
                Some(next)
            }
            PacingAct::Quiesce => {
                if s.quiesced {
                    return None;
                }
                next.quiesced = true;
                next.animating = false;
                Some(next)
            }
            PacingAct::AdvanceTime => match self.mode {
                OutputSyncMode::WaylandFrame => None,
                OutputSyncMode::DisplayLink => match s.phase {
                    TimePhase::EarlyWindow => {
                        next.phase = TimePhase::DueOrBurstWindow;
                        Some(next)
                    }
                    TimePhase::DueOrBurstWindow => {
                        next.phase = TimePhase::PastRefresh;
                        Some(next)
                    }
                    TimePhase::Unanchored | TimePhase::PastRefresh => None,
                },
                OutputSyncMode::TimerPaced => match s.phase {
                    TimePhase::EarlyWindow => {
                        next.phase = TimePhase::DueOrBurstWindow;
                        Some(next)
                    }
                    TimePhase::Unanchored
                    | TimePhase::DueOrBurstWindow
                    | TimePhase::PastRefresh => None,
                },
            },
            PacingAct::Vsync => {
                if self.mode != OutputSyncMode::DisplayLink {
                    return None;
                }
                if !s.dl_active {
                    // Stale VSync while Idle is a pure no-op preserving in-flight Frame 0.
                    return Some(next);
                }
                if s.in_flight() {
                    // Frame already in flight: stay Active, keep needs_redraw, no duplicate draw.
                    return Some(next);
                }
                if !s.dl_dirty && !s.animating {
                    next.dl_active = false;
                    next.dl_dirty = false;
                    next.redraw_deferred = false;
                    next.needs_redraw = false;
                    next.phase = TimePhase::Unanchored;
                    return Some(next);
                }
                if s.phase == TimePhase::EarlyWindow {
                    // Late-arrival guard (<= 1.5 ms): skip drawing while staying Active.
                    next.needs_redraw = s.dl_dirty;
                    return Some(next);
                }
                next.dl_dirty = false;
                next.redraw_deferred = false;
                next.needs_redraw = true;
                Some(next)
            }
            PacingAct::ReleaseTimer => {
                if self.mode != OutputSyncMode::TimerPaced
                    || !s.needs_redraw
                    || !s.redraw_deferred
                    || s.phase == TimePhase::EarlyWindow
                {
                    return None;
                }
                next.redraw_deferred = false;
                Some(next)
            }
            PacingAct::Present => {
                if !s.in_flight() {
                    return None;
                }
                next.pending_damage = false;
                match self.mode {
                    OutputSyncMode::WaylandFrame => {
                        next.redraw_deferred = false;
                        next.needs_redraw = s.animating;
                    }
                    OutputSyncMode::DisplayLink => {
                        next.phase = TimePhase::EarlyWindow;
                        next.dl_dirty = false;
                        next.redraw_deferred = false;
                        next.needs_redraw = false;
                        if s.animating && !s.dl_active {
                            next.dl_active = true;
                        }
                    }
                    OutputSyncMode::TimerPaced => {
                        next.phase = TimePhase::EarlyWindow;
                        if s.animating {
                            next.redraw_deferred = true;
                            next.needs_redraw = true;
                        } else {
                            next.redraw_deferred = false;
                            next.needs_redraw = false;
                        }
                    }
                }
                Some(next)
            }
            PacingAct::UnsolicitedPresent => {
                // Unsolicited OS expose/space-switch while deferred/dirty (covers t531 race).
                if s.quiesced || s.in_flight() || !(s.dl_dirty || s.redraw_deferred) {
                    return None;
                }
                next.pending_damage = false;
                match self.mode {
                    OutputSyncMode::WaylandFrame => None,
                    OutputSyncMode::DisplayLink => {
                        next.phase = TimePhase::EarlyWindow;
                        next.dl_dirty = false;
                        next.redraw_deferred = false;
                        next.needs_redraw = false;
                        if s.animating && !s.dl_active {
                            next.dl_active = true;
                        }
                        Some(next)
                    }
                    OutputSyncMode::TimerPaced => {
                        next.phase = TimePhase::EarlyWindow;
                        if s.animating {
                            next.redraw_deferred = true;
                            next.needs_redraw = true;
                        } else {
                            next.redraw_deferred = false;
                            next.needs_redraw = false;
                        }
                        Some(next)
                    }
                }
            }
        }
    }

    fn check(&self, s: &PacingState, out: &mut Vec<FailureId>) {
        // 1. Pending damage must always retain an active wakeup path (never stranded).
        if s.pending_damage {
            let has_wakeup = match self.mode {
                OutputSyncMode::WaylandFrame => s.in_flight(),
                OutputSyncMode::DisplayLink => {
                    s.in_flight() || (s.dl_active && s.dl_dirty && s.redraw_deferred)
                }
                OutputSyncMode::TimerPaced => {
                    s.in_flight() || (s.needs_redraw && s.redraw_deferred)
                }
            };
            if !has_wakeup {
                out.push(FailureId::custom("pacing", "stranded_pending_damage"));
            }
        }
        // 2. `dl_dirty` may only be set on an active deferred DisplayLink output.
        if s.dl_dirty
            && (self.mode != OutputSyncMode::DisplayLink
                || !s.dl_active
                || !s.redraw_deferred
                || !s.needs_redraw)
        {
            out.push(FailureId::custom("display_link", "orphaned_dl_dirty"));
        }
        // 3. Mode isolation invariants.
        if self.mode == OutputSyncMode::WaylandFrame
            && (s.redraw_deferred || s.dl_active || s.dl_dirty)
        {
            out.push(FailureId::custom("wayland", "unexpected_defer_or_dl"));
        }
        if self.mode != OutputSyncMode::DisplayLink && (s.dl_active || s.dl_dirty) {
            out.push(FailureId::custom("mode", "dl_state_in_non_dl_mode"));
        }
        // 4. `redraw_deferred` must never be set when `needs_redraw` is false.
        if s.redraw_deferred && !s.needs_redraw {
            out.push(FailureId::custom("pacing", "deferred_without_needs_redraw"));
        }
    }
}

impl Named<PacingAct> for PacingModel {
    fn action_name(&self, a: &PacingAct) -> String {
        match a {
            PacingAct::Damage => "damage".to_owned(),
            PacingAct::StartAnim => "start_anim".to_owned(),
            PacingAct::StopAnim => "stop_anim".to_owned(),
            PacingAct::Quiesce => "quiesce".to_owned(),
            PacingAct::AdvanceTime => "advance_time".to_owned(),
            PacingAct::Vsync => "vsync".to_owned(),
            PacingAct::ReleaseTimer => "release_timer".to_owned(),
            PacingAct::Present => "present".to_owned(),
            PacingAct::UnsolicitedPresent => "unsolicited_present".to_owned(),
        }
    }
}

impl Temporal<PacingState, PacingAct, PacingPred, PacingLaw> for PacingModel {
    fn holds(&self, p: &PacingPred, s: &PacingState) -> bool {
        match p {
            PacingPred::HasPendingDamage => s.pending_damage,
            PacingPred::NoPendingDamage => !s.pending_damage,
            PacingPred::Quiesced => s.quiesced,
            PacingPred::SettledIdle => s.is_settled_idle(),
        }
    }

    fn law(&self, a: &PacingAct) -> Option<PacingLaw> {
        match a {
            PacingAct::AdvanceTime => Some(PacingLaw::AdvanceTime),
            PacingAct::Vsync => Some(PacingLaw::Vsync),
            PacingAct::ReleaseTimer => Some(PacingLaw::ReleaseTimer),
            PacingAct::Present => Some(PacingLaw::Present),
            _ => None,
        }
    }

    fn law_bit(&self, l: &PacingLaw) -> u8 {
        match l {
            PacingLaw::AdvanceTime => 0,
            PacingLaw::Vsync => 1,
            PacingLaw::ReleaseTimer => 2,
            PacingLaw::Present => 3,
        }
    }
}

/// Concrete snapshot of [`RealOutputSyncSut`]: restores the exact bit-for-bit [`OutputSyncState`]
/// and timestamps, while hashing/comparing on the time-translation-invariant concrete sync key
/// so `try_refine_out` explores every concrete realization without unbounded clock drift.
#[derive(Clone, Debug)]
struct RealOutputSyncSnap {
    sync: OutputSyncState,
    now: Instant,
    media_now: f64,
    needs_redraw: bool,
    animating: bool,
    pending_damage: bool,
    quiesced: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct SyncSnapKey {
    mode_id: u8,
    dl_id: u8,
    dl_dirty: bool,
    dl_animating: bool,
    redraw_deferred: bool,
    slot_rel: Option<(bool, u128)>,
    present_rel_us: Option<i64>,
    needs_redraw: bool,
    animating: bool,
    pending_damage: bool,
    quiesced: bool,
}

impl RealOutputSyncSnap {
    fn canonical_key(&self) -> SyncSnapKey {
        let mode_id = match self.sync.mode {
            OutputSyncMode::WaylandFrame => 0,
            OutputSyncMode::DisplayLink => 1,
            OutputSyncMode::TimerPaced => 2,
        };
        let dl_id = match self.sync.dl_state {
            DisplayLinkState::Idle => 0,
            DisplayLinkState::Active => 1,
        };
        let slot_rel = self.sync.next_slot.map(|slot| {
            if slot > self.now {
                (true, slot.duration_since(self.now).as_nanos())
            } else {
                (false, self.now.duration_since(slot).as_nanos())
            }
        });
        let present_rel_us = self
            .sync
            .dl_last_present_t
            .map(|t| ((self.media_now - t) * 1_000_000.0).round() as i64);
        SyncSnapKey {
            mode_id,
            dl_id,
            dl_dirty: self.sync.dl_dirty,
            dl_animating: self.sync.dl_animating,
            redraw_deferred: self.sync.redraw_deferred,
            slot_rel,
            present_rel_us,
            needs_redraw: self.needs_redraw,
            animating: self.animating,
            pending_damage: self.pending_damage,
            quiesced: self.quiesced,
        }
    }
}

impl PartialEq for RealOutputSyncSnap {
    fn eq(&self, other: &Self) -> bool {
        self.canonical_key() == other.canonical_key()
    }
}

impl Eq for RealOutputSyncSnap {}

impl Hash for RealOutputSyncSnap {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.canonical_key().hash(state);
    }
}

/// Real [`OutputSyncState`] SUT driver for `try_refine_out`: delegates pacing and refusal checks
/// directly to [`OutputSyncState`] methods without duplicating production guard logic.
struct RealOutputSyncSut {
    mode: OutputSyncMode,
    base_instant: Instant,
    sync: OutputSyncState,
    now: Instant,
    media_now: f64,
    needs_redraw: bool,
    animating: bool,
    pending_damage: bool,
    quiesced: bool,
    prev_gated: u64,
    last_effect: SyncEffect,
    last_schedule: Option<RedrawSchedule>,
}

impl RealOutputSyncSut {
    fn new(mode: OutputSyncMode) -> Self {
        let base_instant = Instant::now();
        Self {
            mode,
            base_instant,
            sync: OutputSyncState::new(mode, INTERVAL_60),
            now: base_instant,
            media_now: 1.0,
            needs_redraw: false,
            animating: false,
            pending_damage: false,
            quiesced: false,
            prev_gated: 0,
            last_effect: SyncEffect::default(),
            last_schedule: None,
        }
    }

    fn observe_phase(&self) -> TimePhase {
        match self.sync.mode {
            OutputSyncMode::WaylandFrame => TimePhase::Unanchored,
            OutputSyncMode::DisplayLink => match self.sync.dl_last_present_t {
                None => TimePhase::Unanchored,
                Some(last_t) => {
                    if self.media_now <= last_t + DISPLAY_LINK_LATE_ARRIVAL_GUARD_SECS {
                        TimePhase::EarlyWindow
                    } else if (self.media_now - last_t) < self.sync.refresh_interval.as_secs_f64() {
                        TimePhase::DueOrBurstWindow
                    } else {
                        TimePhase::PastRefresh
                    }
                }
            },
            OutputSyncMode::TimerPaced => match self.sync.next_slot {
                None => TimePhase::Unanchored,
                Some(slot) if self.now < slot => TimePhase::EarlyWindow,
                Some(_) => TimePhase::DueOrBurstWindow,
            },
        }
    }

    fn verify_step_output(&self, prev: &PacingState, act: &PacingAct) -> bool {
        // Universal post-step invariants read directly from real `OutputSyncState`.
        if self.sync.is_display_link_paused() != (self.sync.dl_state == DisplayLinkState::Idle) {
            return false;
        }
        if self.sync.timer_deadline(false, self.needs_redraw).is_some() {
            return false;
        }
        match self.mode {
            OutputSyncMode::WaylandFrame | OutputSyncMode::DisplayLink => {
                if self.sync.next_slot.is_some() {
                    return false;
                }
                if self.sync.timer_deadline(true, self.needs_redraw).is_some() {
                    return false;
                }
            }
            OutputSyncMode::TimerPaced => {
                let want_deadline = if self.needs_redraw && self.sync.redraw_deferred {
                    self.sync.next_slot
                } else {
                    None
                };
                if self.sync.timer_deadline(true, self.needs_redraw) != want_deadline {
                    return false;
                }
            }
        }

        // Settled quiet outputs must NEVER wake, request redraws, unpause, or schedule timers.
        if prev.quiesced && prev.is_settled_idle() && self.last_effect != SyncEffect::default() {
            return false;
        }

        let gated_delta = self.sync.gated_redraws.saturating_sub(self.prev_gated);
        match *act {
            PacingAct::Damage => {
                let Some(sched) = self.last_schedule else {
                    return false;
                };
                match self.mode {
                    OutputSyncMode::WaylandFrame => {
                        sched == RedrawSchedule::Request
                            && self.last_effect.request_redraw
                            && self.last_effect.display_link_paused.is_none()
                            && self.last_effect.wait_until.is_none()
                            && gated_delta == 0
                    }
                    OutputSyncMode::DisplayLink => {
                        if prev.in_flight() {
                            sched == RedrawSchedule::Skip
                                && self.last_effect == SyncEffect::default()
                                && gated_delta == 0
                        } else if !prev.dl_active
                            && matches!(prev.phase, TimePhase::Unanchored | TimePhase::PastRefresh)
                        {
                            sched == RedrawSchedule::Request
                                && self.last_effect.request_redraw
                                && self.last_effect.display_link_paused.is_none()
                                && gated_delta == 0
                        } else if !prev.dl_active {
                            sched == RedrawSchedule::DeferredDisplayLink
                                && !self.last_effect.request_redraw
                                && self.last_effect.display_link_paused == Some(false)
                                && gated_delta == 1
                        } else {
                            sched == RedrawSchedule::DeferredDisplayLink
                                && self.last_effect == SyncEffect::default()
                                && gated_delta == 1
                        }
                    }
                    OutputSyncMode::TimerPaced => {
                        if prev.phase == TimePhase::EarlyWindow {
                            if prev.in_flight() {
                                sched == RedrawSchedule::Skip
                                    && self.last_effect == SyncEffect::default()
                                    && gated_delta == 0
                            } else {
                                matches!(sched, RedrawSchedule::Gated(s) if Some(s) == self.sync.next_slot)
                                    && !self.last_effect.request_redraw
                                    && self.last_effect.wait_until == self.sync.next_slot
                                    && gated_delta == 1
                            }
                        } else {
                            sched == RedrawSchedule::Request
                                && self.last_effect.request_redraw
                                && self.last_effect.wait_until.is_none()
                                && gated_delta == 0
                        }
                    }
                }
            }
            PacingAct::StartAnim => {
                if gated_delta != 0 {
                    return false;
                }
                match self.mode {
                    OutputSyncMode::WaylandFrame => {
                        self.last_effect.request_redraw == !prev.in_flight()
                            && self.last_effect.wait_until.is_none()
                    }
                    OutputSyncMode::DisplayLink => {
                        if prev.in_flight() || prev.dl_active {
                            self.last_effect == SyncEffect::default()
                        } else if matches!(
                            prev.phase,
                            TimePhase::Unanchored | TimePhase::PastRefresh
                        ) {
                            self.last_effect.request_redraw
                                && self.last_effect.display_link_paused.is_none()
                        } else {
                            !self.last_effect.request_redraw
                                && self.last_effect.display_link_paused == Some(false)
                        }
                    }
                    OutputSyncMode::TimerPaced => {
                        if prev.in_flight() {
                            self.last_effect == SyncEffect::default()
                        } else if prev.phase == TimePhase::EarlyWindow {
                            !self.last_effect.request_redraw
                                && self.last_effect.wait_until == self.sync.next_slot
                        } else {
                            self.last_effect.request_redraw && self.last_effect.wait_until.is_none()
                        }
                    }
                }
            }
            PacingAct::Vsync => {
                if !prev.dl_active || prev.in_flight() {
                    self.last_effect == SyncEffect::default()
                } else if !prev.dl_dirty && !prev.animating {
                    !self.last_effect.request_redraw
                        && self.last_effect.display_link_paused == Some(true)
                        && self.sync.dl_last_present_t.is_none()
                } else if prev.phase == TimePhase::EarlyWindow {
                    self.last_effect == SyncEffect::default()
                        && self.sync.dl_state == DisplayLinkState::Active
                } else {
                    self.last_effect.request_redraw
                        && self.last_effect.display_link_paused.is_none()
                        && !self.sync.dl_dirty
                        && !self.sync.redraw_deferred
                }
            }
            PacingAct::Present | PacingAct::UnsolicitedPresent => match self.mode {
                OutputSyncMode::WaylandFrame => {
                    self.last_effect.request_redraw == prev.animating
                        && self.last_effect.display_link_paused.is_none()
                        && self.last_effect.wait_until.is_none()
                }
                OutputSyncMode::DisplayLink => {
                    let want_unpause = (prev.animating && !prev.dl_active).then_some(false);
                    !self.last_effect.request_redraw
                        && self.last_effect.display_link_paused == want_unpause
                        && self.sync.dl_last_present_t == Some(self.media_now)
                }
                OutputSyncMode::TimerPaced => {
                    if prev.animating {
                        !self.last_effect.request_redraw
                            && self.last_effect.wait_until == self.sync.next_slot
                    } else {
                        self.last_effect == SyncEffect::default()
                    }
                }
            },
            PacingAct::StopAnim
            | PacingAct::Quiesce
            | PacingAct::AdvanceTime
            | PacingAct::ReleaseTimer => gated_delta == 0,
        }
    }
}

impl Sut<PacingState, PacingAct> for RealOutputSyncSut {
    fn reset(&mut self) {
        self.sync = OutputSyncState::new(self.mode, INTERVAL_60);
        self.now = self.base_instant;
        self.media_now = 1.0;
        self.needs_redraw = false;
        self.animating = false;
        self.pending_damage = false;
        self.quiesced = false;
        self.prev_gated = 0;
        self.last_effect = SyncEffect::default();
        self.last_schedule = None;
    }

    fn apply(&mut self, a: &PacingAct) -> Result<(), Refused> {
        self.prev_gated = self.sync.gated_redraws;
        self.last_effect = SyncEffect::default();
        self.last_schedule = None;
        match *a {
            PacingAct::Damage => {
                if self.quiesced {
                    return Err(Refused);
                }
                let already_in_flight = self.needs_redraw && !self.sync.redraw_deferred;
                let (sched, eff) =
                    self.sync
                        .on_mark_redraw(self.now, self.media_now, already_in_flight);
                self.needs_redraw = true;
                self.pending_damage = true;
                self.last_schedule = Some(sched);
                self.last_effect = eff;
                Ok(())
            }
            PacingAct::StartAnim => {
                if self.quiesced || self.animating {
                    return Err(Refused);
                }
                let already_in_flight = self.needs_redraw && !self.sync.redraw_deferred;
                let (eff, set_needs) =
                    self.sync
                        .on_mark_animating(self.now, self.media_now, already_in_flight);
                self.animating = true;
                if set_needs {
                    self.needs_redraw = true;
                }
                self.last_effect = eff;
                Ok(())
            }
            PacingAct::StopAnim => {
                if !self.animating {
                    return Err(Refused);
                }
                self.animating = false;
                Ok(())
            }
            PacingAct::Quiesce => {
                if self.quiesced {
                    return Err(Refused);
                }
                self.quiesced = true;
                self.animating = false;
                Ok(())
            }
            PacingAct::AdvanceTime => match self.sync.mode {
                OutputSyncMode::WaylandFrame => Err(Refused),
                OutputSyncMode::DisplayLink => {
                    let last_t = self.sync.dl_last_present_t.ok_or(Refused)?;
                    if self.media_now <= last_t + DISPLAY_LINK_LATE_ARRIVAL_GUARD_SECS {
                        let target = last_t + 0.005;
                        self.now += Duration::from_secs_f64((target - self.media_now).max(0.0));
                        self.media_now = target;
                        Ok(())
                    } else if (self.media_now - last_t) < self.sync.refresh_interval.as_secs_f64() {
                        let target = last_t + 0.020;
                        self.now += Duration::from_secs_f64((target - self.media_now).max(0.0));
                        self.media_now = target;
                        Ok(())
                    } else {
                        Err(Refused)
                    }
                }
                OutputSyncMode::TimerPaced => {
                    let slot = self.sync.next_slot.ok_or(Refused)?;
                    if self.now >= slot {
                        return Err(Refused);
                    }
                    let delta = slot.duration_since(self.now);
                    self.now = slot;
                    self.media_now += delta.as_secs_f64();
                    Ok(())
                }
            },
            PacingAct::Vsync => {
                // Delegate all DisplayLink VSync guards directly to `OutputSyncState::on_vsync`.
                let (eff, next_needs) = self.sync.on_vsync(
                    self.media_now,
                    REFRESH_60_SECS,
                    true,
                    self.animating,
                    self.needs_redraw,
                );
                self.needs_redraw = next_needs;
                self.last_effect = eff;
                Ok(())
            }
            PacingAct::ReleaseTimer => {
                // Delegate every timer-release guard directly to `OutputSyncState::release_due_timer`.
                if !self.sync.release_due_timer(self.now, self.needs_redraw) {
                    return Err(Refused);
                }
                Ok(())
            }
            PacingAct::Present => {
                if !(self.needs_redraw && !self.sync.redraw_deferred) {
                    return Err(Refused);
                }
                self.sync
                    .on_acquire_completed(self.now, Duration::from_micros(200));
                let (eff, next_needs) =
                    self.sync
                        .on_presented(self.now, self.media_now, self.animating);
                self.needs_redraw = next_needs;
                self.pending_damage = false;
                self.last_effect = eff;
                Ok(())
            }
            PacingAct::UnsolicitedPresent => {
                let in_flight = self.needs_redraw && !self.sync.redraw_deferred;
                if self.quiesced || in_flight || !(self.sync.dl_dirty || self.sync.redraw_deferred)
                {
                    return Err(Refused);
                }
                self.sync
                    .on_acquire_completed(self.now, Duration::from_micros(200));
                let (eff, next_needs) =
                    self.sync
                        .on_presented(self.now, self.media_now, self.animating);
                self.needs_redraw = next_needs;
                self.pending_damage = false;
                self.last_effect = eff;
                Ok(())
            }
        }
    }

    fn observe(&self) -> PacingState {
        PacingState {
            phase: self.observe_phase(),
            dl_active: self.sync.dl_state == DisplayLinkState::Active,
            dl_dirty: self.sync.dl_dirty,
            redraw_deferred: self.sync.redraw_deferred,
            needs_redraw: self.needs_redraw,
            pending_damage: self.pending_damage,
            animating: self.animating,
            quiesced: self.quiesced,
        }
    }
}

impl Snapshot<RealOutputSyncSnap> for RealOutputSyncSut {
    fn save(&self) -> RealOutputSyncSnap {
        RealOutputSyncSnap {
            sync: self.sync,
            now: self.now,
            media_now: self.media_now,
            needs_redraw: self.needs_redraw,
            animating: self.animating,
            pending_damage: self.pending_damage,
            quiesced: self.quiesced,
        }
    }

    fn restore(&mut self, snap: RealOutputSyncSnap) {
        self.sync = snap.sync;
        self.now = snap.now;
        self.media_now = snap.media_now;
        self.needs_redraw = snap.needs_redraw;
        self.animating = snap.animating;
        self.pending_damage = snap.pending_damage;
        self.quiesced = snap.quiesced;
        self.prev_gated = snap.sync.gated_redraws;
        self.last_effect = SyncEffect::default();
        self.last_schedule = None;
    }
}

/// Promise: an output with pending damage is always eventually drawn under fair VSync / frame
/// callbacks, and settles to true 0 Hz idle once quiet (nothing spins).
///
/// Method: exhaustive BFS state-space exploration (`Spec::explore`), iterative Tarjan SCC
/// temporal liveness (`Spec::liveness_of` with `LeadsTo` under Weak fairness), and exact
/// `Snapshot` SUT refinement (`Spec::try_refine_out`) directly driving real [`OutputSyncState`]
/// across all three production modes (`WaylandFrame`, `DisplayLink`, `TimerPaced`).
#[test]
fn pending_damage_is_always_eventually_drawn_and_quiet_outputs_settle_to_idle() {
    for (mode, label) in [
        (OutputSyncMode::WaylandFrame, "wayland_frame"),
        (OutputSyncMode::DisplayLink, "display_link"),
        (OutputSyncMode::TimerPaced, "timer_paced"),
    ] {
        let model = PacingModel { mode };
        let sp = spec(model);

        // 1. Exhaustive BFS safety exploration over the exact state graph.
        let space = sp.explore(&ExploreOptions {
            name: format!("pacing_safety_{label}"),
            ..ExploreOptions::default()
        });
        assert!(
            space.states_len() >= 6,
            "{label}: state space unexpectedly tiny ({})",
            space.states_len()
        );

        // 2. Tarjan SCC fairness liveness:
        //    (a) Pending damage always eventually reaches `NoPendingDamage` (drawn).
        //    (b) Once quiet (`Quiesced`), the output always eventually settles to 0 Hz `SettledIdle`.
        let props = [
            Property::LeadsTo {
                trigger: PacingPred::HasPendingDamage,
                response: PacingPred::NoPendingDamage,
            },
            Property::LeadsTo {
                trigger: PacingPred::Quiesced,
                response: PacingPred::SettledIdle,
            },
        ];
        let mut fair = vec![Fairness::Weak {
            law: PacingLaw::Present,
        }];
        match mode {
            OutputSyncMode::WaylandFrame => {}
            OutputSyncMode::DisplayLink => {
                fair.push(Fairness::Weak {
                    law: PacingLaw::AdvanceTime,
                });
                fair.push(Fairness::Weak {
                    law: PacingLaw::Vsync,
                });
            }
            OutputSyncMode::TimerPaced => {
                fair.push(Fairness::Weak {
                    law: PacingLaw::AdvanceTime,
                });
                fair.push(Fairness::Weak {
                    law: PacingLaw::ReleaseTimer,
                });
            }
        }
        sp.liveness_of(
            &space,
            &props,
            &fair,
            &LivenessOptions {
                name: format!("pacing_liveness_{label}"),
            },
        );

        // 3. Exact `Snapshot` SUT refinement directly against real `OutputSyncState`, checking
        //    every edge's post-state, refusal decision, `SyncEffect`, `RedrawSchedule`,
        //    `gated_redraws` delta, `timer_deadline`, and zero-spin quiescent invariant.
        let mut sut = RealOutputSyncSut::new(mode);
        let verdict = sp.try_refine_out(
            &space,
            &mut sut,
            &RefineOptions {
                name: format!("pacing_refine_{label}"),
                ..RefineOptions::default()
            },
            |&obs| obs,
            |prev, act, s| s.verify_step_output(prev, act),
        );
        verdict.assert_proved();
    }
}

// =============================================================================
// Promise 2: DisplayLink 1.5 ms late-arrival guard skips D1 while staying Active
// so D2 draws coalesced damage (no lost frame, Metal FIFO depth <= 1, 0 Hz idle).
// =============================================================================

/// Promise: DisplayLink leading-edge Frame 0 runs immediately from idle, burst commits unpause
/// once and coalesce, the 1.5 ms late-arrival guard skips `D_1` while staying `Active` so `D_2`
/// draws all coalesced damage with Metal FIFO depth `<= 1`, and clean quiet VSyncs pause back to
/// true 0 Hz (`setPaused(true)`).
///
/// Method: deterministic `Tape` + `ReachTracker` property simulation driving real
/// [`OutputSyncState`] against an independent Metal 1-deep scanout FIFO & frame-delivery oracle
/// across 30–360 Hz ProMotion refresh intervals, exact `1.5 ms` guard boundaries, in-flight
/// VSync races, unsolicited OS presents, and invalid refresh-rate updates.
#[test]
fn display_link_late_arrival_guard_skips_d1_coalesces_to_d2_and_pauses_cleanly_at_idle() {
    let mut tmpl = ReachTracker::new();
    tmpl.expect(ReachKind::Always, "fifo_depth_le_1");
    tmpl.expect(ReachKind::Always, "never_uses_timer_deadline");
    tmpl.expect(ReachKind::Always, "late_guard_never_draws_on_d1");
    tmpl.expect(ReachKind::Always, "d2_draws_coalesced_damage");
    tmpl.expect(ReachKind::Always, "clean_idle_pauses_to_zero_hz");
    tmpl.expect(ReachKind::Always, "stale_vsync_preserves_idle");
    tmpl.expect(ReachKind::Always, "refresh_interval_clamped");
    tmpl.expect(
        ReachKind::Always,
        "in_flight_vsync_never_clobbers_or_doubles",
    );
    tmpl.expect(ReachKind::Sometimes, "hit_frame0_immediate");
    tmpl.expect(ReachKind::Sometimes, "hit_burst_unpause");
    tmpl.expect(ReachKind::Sometimes, "hit_late_arrival_skip_d1");
    tmpl.expect(ReachKind::Sometimes, "hit_exact_guard_boundary_skip");
    tmpl.expect(ReachKind::Sometimes, "hit_d2_coalesced_draw");
    tmpl.expect(ReachKind::Sometimes, "hit_in_flight_vsync");
    tmpl.expect(ReachKind::Sometimes, "hit_clean_idle_pause");
    tmpl.expect(ReachKind::Sometimes, "hit_stale_vsync_while_idle");
    tmpl.expect(ReachKind::Sometimes, "hit_unsolicited_present_while_dirty");
    tmpl.expect(ReachKind::Sometimes, "hit_promotion_rate_change");

    let sim = simulate(
        &TrialOptions {
            name: "display_link_late_arrival_and_fifo".to_owned(),
            seed: 0x51a6_e002,
            trials: 160,
            shrink_replays: 256,
            ..TrialOptions::default()
        },
        &tmpl,
        |tape, rt| {
            let rates_hz = [30u32, 48, 60, 90, 120, 144, 240, 360];
            let mut rate_hz = rates_hz[tape.pick(rates_hz.len() as u64) as usize];
            let mut refresh_secs = 1.0 / f64::from(rate_hz);
            let mut sync = OutputSyncState::new(
                OutputSyncMode::DisplayLink,
                Duration::from_secs_f64(refresh_secs),
            );
            let base = Instant::now();
            let mut now = base;
            let mut media_now = 10.0_f64;
            let mut needs_redraw = false;
            let mut animating = false;
            let mut unpresented_damage = false;
            let mut in_flight_draws: u32 = 0;
            // Next scanout deadline for the most recently presented frame when queued within
            // `1.5 ms` of the upcoming VSync (missed V_1, occupying the 1-deep FIFO slot until V_2).
            let mut queued_scanout_until: Option<f64> = None;

            let mut next_vsync = media_now + refresh_secs;
            let steps = tape.uint_span(20, 48) as usize;

            for step in 0..steps {
                if tape.draw_limit_hit() {
                    break;
                }
                rt.always(
                    "never_uses_timer_deadline",
                    sync.next_slot.is_none()
                        && sync.timer_deadline(true, needs_redraw).is_none()
                        && sync.timer_deadline(false, needs_redraw).is_none(),
                );
                let ri = sync.refresh_interval.as_secs_f64();
                rt.always(
                    "refresh_interval_clamped",
                    (MIN_REFRESH_INTERVAL_SECS - 1e-9..=MAX_REFRESH_INTERVAL_SECS + 1e-9)
                        .contains(&ri),
                );

                // Pick scenario actions with explicit exercise of the late-arrival window.
                let op = if step == 0 {
                    0 // Start with a leading-edge Frame 0.
                } else {
                    tape.pick(8)
                };

                match op {
                    0 => {
                        // Damage event (either spaced >= refresh or inside burst window).
                        let want_late_frame0 =
                            sync.dl_state == DisplayLinkState::Idle && !needs_redraw && tape.bool();
                        if want_late_frame0 {
                            // Position Frame 0 right before `next_vsync` so its present lands
                            // inside the 1.5 ms WindowServer latch margin (`<= 1.5 ms`).
                            let min_t = sync
                                .dl_last_present_t
                                .map_or(media_now, |t| t + refresh_secs + 0.0005);
                            while next_vsync < min_t + 0.002 {
                                next_vsync += refresh_secs;
                            }
                            let margin_us = if tape.bool() {
                                // Exact 1.5 ms boundary!
                                1500
                            } else {
                                tape.uint_span(100, 1499)
                            };
                            let target = (next_vsync - (margin_us as f64) * 1e-6).max(min_t);
                            if target > media_now {
                                now += Duration::from_secs_f64(target - media_now);
                                media_now = target;
                            }
                        } else {
                            let dt_us = tape.uint_span(50, (refresh_secs * 1_200_000.0) as u64);
                            let dt = Duration::from_micros(dt_us);
                            now += dt;
                            media_now += dt.as_secs_f64();
                            while next_vsync < media_now {
                                next_vsync += refresh_secs;
                            }
                        }

                        let was_idle = sync.dl_state == DisplayLinkState::Idle;
                        let already_in_flight = needs_redraw && !sync.redraw_deferred;
                        let (sched, eff) = sync.on_mark_redraw(now, media_now, already_in_flight);
                        needs_redraw = true;
                        unpresented_damage = true;

                        if eff.request_redraw {
                            in_flight_draws += 1;
                            if was_idle {
                                rt.sometimes("hit_frame0_immediate", true);
                            }
                            // Frame 0 only runs when Idle and >= refresh since last present, so
                            // any previous queued scanout has already scanned out.
                            queued_scanout_until = None;
                        }
                        if sched == RedrawSchedule::DeferredDisplayLink
                            && eff.display_link_paused == Some(false)
                        {
                            rt.sometimes("hit_burst_unpause", true);
                        }
                        rt.always("fifo_depth_le_1", in_flight_draws <= 1);
                    }
                    1 => {
                        // Present an in-flight redraw (or occasional unsolicited OS expose).
                        let already_in_flight = needs_redraw && !sync.redraw_deferred;
                        let unsolicited = !already_in_flight && sync.dl_dirty && tape.bool();
                        if already_in_flight || unsolicited {
                            let present_t = media_now;
                            let was_dirty = sync.dl_dirty;
                            let (eff, next_needs) = sync.on_presented(now, present_t, animating);
                            needs_redraw = next_needs;
                            unpresented_damage = false;
                            if already_in_flight {
                                in_flight_draws = in_flight_draws.saturating_sub(1);
                            }
                            if unsolicited && was_dirty {
                                rt.sometimes(
                                    "hit_unsolicited_present_while_dirty",
                                    !sync.dl_dirty && !(needs_redraw && !sync.redraw_deferred),
                                );
                            }
                            // If this present landed within 1.5 ms before `next_vsync`, WindowServer
                            // missed V_1 and holds this drawable in the 1-deep FIFO until V_2.
                            if next_vsync <= present_t + DISPLAY_LINK_LATE_ARRIVAL_GUARD_SECS {
                                queued_scanout_until = Some(next_vsync + refresh_secs);
                            } else {
                                queued_scanout_until = None;
                            }
                            let _ = eff;
                            rt.always("fifo_depth_le_1", in_flight_draws <= 1);
                        }
                    }
                    2 | 3 => {
                        // Hardware CADisplayLink VSync callback at `next_vsync` (or exact boundary).
                        let use_exact_boundary = sync.dl_state == DisplayLinkState::Active
                            && (sync.dl_dirty || animating)
                            && !(needs_redraw && !sync.redraw_deferred)
                            && sync.dl_last_present_t.is_some_and(|t| {
                                let edge = t + DISPLAY_LINK_LATE_ARRIVAL_GUARD_SECS;
                                edge >= media_now && edge <= next_vsync + 1e-6
                            })
                            && tape.bool();

                        let vsync_t = if use_exact_boundary {
                            sync.dl_last_present_t.unwrap() + DISPLAY_LINK_LATE_ARRIVAL_GUARD_SECS
                        } else {
                            if next_vsync < media_now {
                                while next_vsync <= media_now {
                                    next_vsync += refresh_secs;
                                }
                            }
                            next_vsync
                        };
                        if vsync_t > media_now {
                            now += Duration::from_secs_f64(vsync_t - media_now);
                            media_now = vsync_t;
                        }
                        if queued_scanout_until.is_some_and(|q| vsync_t >= q - 1e-9) {
                            queued_scanout_until = None;
                        }

                        // Optionally test ProMotion rate updates (valid or invalid noise).
                        let mut reported_dur = refresh_secs;
                        if tape.pick(6) == 0 {
                            match tape.pick(5) {
                                0 => {
                                    rate_hz = rates_hz[tape.pick(rates_hz.len() as u64) as usize];
                                    refresh_secs = 1.0 / f64::from(rate_hz);
                                    reported_dur = refresh_secs;
                                    rt.sometimes("hit_promotion_rate_change", true);
                                }
                                1 => reported_dur = f64::NAN,
                                2 => reported_dur = f64::INFINITY,
                                3 => reported_dur = -0.01,
                                _ => reported_dur = 0.0001, // Clamps to 360 Hz
                            }
                        }

                        let was_active = sync.dl_state == DisplayLinkState::Active;
                        let was_dirty = sync.dl_dirty;
                        let was_in_flight = needs_redraw && !sync.redraw_deferred;
                        let last_t_before = sync.dl_last_present_t;
                        let in_late_window = last_t_before
                            .is_some_and(|t| vsync_t <= t + DISPLAY_LINK_LATE_ARRIVAL_GUARD_SECS);

                        let (eff, next_needs) =
                            sync.on_vsync(vsync_t, reported_dur, true, animating, needs_redraw);
                        needs_redraw = next_needs;

                        if !was_active {
                            rt.sometimes("hit_stale_vsync_while_idle", true);
                            rt.always(
                                "stale_vsync_preserves_idle",
                                eff == SyncEffect::default()
                                    && sync.dl_state == DisplayLinkState::Idle
                                    && sync.dl_last_present_t == last_t_before,
                            );
                        } else if was_in_flight {
                            rt.sometimes("hit_in_flight_vsync", true);
                            rt.always(
                                "in_flight_vsync_never_clobbers_or_doubles",
                                eff == SyncEffect::default()
                                    && needs_redraw
                                    && !sync.redraw_deferred
                                    && sync.dl_state == DisplayLinkState::Active,
                            );
                        } else if !was_dirty && !animating {
                            rt.sometimes("hit_clean_idle_pause", true);
                            rt.always(
                                "clean_idle_pauses_to_zero_hz",
                                !eff.request_redraw
                                    && eff.display_link_paused == Some(true)
                                    && sync.dl_state == DisplayLinkState::Idle
                                    && sync.dl_last_present_t.is_none()
                                    && !needs_redraw,
                            );
                        } else if in_late_window {
                            rt.sometimes("hit_late_arrival_skip_d1", true);
                            if use_exact_boundary {
                                rt.sometimes("hit_exact_guard_boundary_skip", true);
                            }
                            rt.always(
                                "late_guard_never_draws_on_d1",
                                !eff.request_redraw
                                    && eff.display_link_paused.is_none()
                                    && sync.dl_state == DisplayLinkState::Active
                                    && sync.dl_dirty == was_dirty,
                            );
                        } else {
                            rt.sometimes("hit_d2_coalesced_draw", was_dirty);
                            rt.always(
                                "d2_draws_coalesced_damage",
                                eff.request_redraw
                                    && eff.display_link_paused.is_none()
                                    && needs_redraw
                                    && !sync.dl_dirty
                                    && !sync.redraw_deferred,
                            );
                            in_flight_draws += 1;
                            // A draw while a late Frame 0 is still queued for V_2 would push
                            // Metal FIFO depth to 2!
                            let fifo_depth =
                                in_flight_draws + u32::from(queued_scanout_until.is_some());
                            rt.always("fifo_depth_le_1", fifo_depth <= 1);
                        }

                        if !use_exact_boundary {
                            refresh_secs = sync.refresh_interval.as_secs_f64();
                            next_vsync = vsync_t + refresh_secs;
                        }
                    }
                    4 => {
                        // Start or stop animation.
                        if animating {
                            animating = false;
                        } else {
                            animating = true;
                            let already_in_flight = needs_redraw && !sync.redraw_deferred;
                            let (eff, set_needs) =
                                sync.on_mark_animating(now, media_now, already_in_flight);
                            if set_needs {
                                needs_redraw = true;
                            }
                            if eff.request_redraw {
                                in_flight_draws += 1;
                                queued_scanout_until = None;
                            }
                            rt.always("fifo_depth_le_1", in_flight_draws <= 1);
                        }
                    }
                    _ => {
                        // Burst commit shortly after present (< refresh) to exercise coalescing.
                        let dt = Duration::from_micros(tape.uint_span(50, 800));
                        now += dt;
                        media_now += dt.as_secs_f64();
                        let already_in_flight = needs_redraw && !sync.redraw_deferred;
                        let (sched, eff) = sync.on_mark_redraw(now, media_now, already_in_flight);
                        needs_redraw = true;
                        unpresented_damage = true;
                        if eff.request_redraw {
                            in_flight_draws += 1;
                            queued_scanout_until = None;
                        }
                        if sched == RedrawSchedule::DeferredDisplayLink
                            && eff.display_link_paused == Some(false)
                        {
                            rt.sometimes("hit_burst_unpause", true);
                        }
                        rt.always("fifo_depth_le_1", in_flight_draws <= 1);
                    }
                }
            }

            // Final quiescence drain: stop animation, advance VSyncs + present until settled.
            // Every pending burst MUST be drawn (no lost frame) and DisplayLink MUST pause to Idle!
            for _ in 0..8 {
                if needs_redraw && !sync.redraw_deferred {
                    let (_, next_needs) = sync.on_presented(now, media_now, false);
                    needs_redraw = next_needs;
                    unpresented_damage = false;
                    in_flight_draws = in_flight_draws.saturating_sub(1);
                }
                if sync.dl_state == DisplayLinkState::Idle && !unpresented_damage && !needs_redraw {
                    break;
                }
                refresh_secs = sync.refresh_interval.as_secs_f64();
                let step_t = sync
                    .dl_last_present_t
                    .map_or(media_now + refresh_secs, |t| {
                        (media_now + refresh_secs).max(t + refresh_secs)
                    });
                now += Duration::from_secs_f64((step_t - media_now).max(0.0));
                media_now = step_t;
                let (eff, next_needs) =
                    sync.on_vsync(media_now, refresh_secs, true, false, needs_redraw);
                needs_redraw = next_needs;
                if eff.request_redraw {
                    in_flight_draws += 1;
                }
            }
            rt.always(
                "d2_draws_coalesced_damage",
                !unpresented_damage && !sync.dl_dirty,
            );
            rt.always(
                "clean_idle_pauses_to_zero_hz",
                sync.dl_state == DisplayLinkState::Idle
                    && sync.is_display_link_paused()
                    && !needs_redraw
                    && !sync.redraw_deferred,
            );
        },
    );
    sim.verdict.assert_ok();
}

// =============================================================================
// Promise 3: TimerPaced slots advance drift-free without Zeno-stalling at
// 30–360 Hz and snap cleanly after long acquire blocks (> 0.25 * refresh).
// =============================================================================

/// Independent drift-free slot oracle matching the TimerPaced specification.
fn reference_next_slot(
    prev_slot: Option<Instant>,
    refresh: Duration,
    acquire_end: Instant,
    acquire_duration: Duration,
) -> Instant {
    let snap_threshold = refresh / 4;
    if acquire_duration > snap_threshold {
        return acquire_end + refresh;
    }
    match prev_slot {
        Some(prev) if prev <= acquire_end => {
            let candidate = prev + refresh;
            if candidate > acquire_end {
                candidate
            } else {
                acquire_end + refresh
            }
        }
        _ => acquire_end + refresh,
    }
}

/// Promise: `TimerPaced` slots advance strictly drift-free (`prev_slot + refresh`) across
/// 30–360 Hz without Zeno-stalling, snap to `acquire_end + refresh` strictly when
/// `acquire_duration > 0.25 * refresh` (or after a >1-frame stall / early acquire), and gate
/// and release deferred redraws cleanly without double-firing.
///
/// Method: deterministic `Tape` + `ReachTracker` differential property test comparing real
/// [`OutputSyncState`] against [`reference_next_slot`] across 30–360 Hz refresh rates, exact
/// `0.25 * refresh` boundary durations, wakeup jitter, multi-frame stalls, early unpaced
/// acquires, event bursts, and animation loops.
#[test]
fn timer_paced_slots_advance_drift_free_without_zeno_stalling_and_snap_after_long_acquire_blocks() {
    let mut tmpl = ReachTracker::new();
    tmpl.expect(ReachKind::Always, "matches_reference_slot_oracle");
    tmpl.expect(ReachKind::Always, "slot_strictly_ahead_of_acquire_end");
    tmpl.expect(ReachKind::Always, "slot_within_one_refresh_of_acquire_end");
    tmpl.expect(ReachKind::Always, "zero_drift_across_short_acquire_run");
    tmpl.expect(ReachKind::Always, "no_double_timer_release");
    tmpl.expect(ReachKind::Always, "non_timer_modes_never_set_slot");
    tmpl.expect(ReachKind::Sometimes, "hit_360hz_cadence");
    tmpl.expect(ReachKind::Sometimes, "hit_30hz_cadence");
    tmpl.expect(ReachKind::Sometimes, "hit_exact_quarter_threshold_no_snap");
    tmpl.expect(ReachKind::Sometimes, "hit_just_over_quarter_threshold_snap");
    tmpl.expect(ReachKind::Sometimes, "hit_multi_frame_stall_reanchor");
    tmpl.expect(
        ReachKind::Sometimes,
        "hit_early_unpaced_acquire_before_slot",
    );
    tmpl.expect(ReachKind::Sometimes, "hit_gated_event_and_due_release");
    tmpl.expect(ReachKind::Sometimes, "hit_in_flight_coalesce_skip");
    tmpl.expect(
        ReachKind::Sometimes,
        "hit_presented_animating_already_past_slot",
    );

    let sim = simulate(
        &TrialOptions {
            name: "timer_paced_drift_free_and_snap".to_owned(),
            seed: 0x51a6_e003,
            trials: 160,
            shrink_replays: 256,
            ..TrialOptions::default()
        },
        &tmpl,
        |tape, rt| {
            // Cover canonical refresh rates (including 30 Hz and 360 Hz extremes) plus arbitrary
            // intervals in [1/360 s, 1/30 s].
            let refresh = match tape.pick(10) {
                0 => Duration::from_nanos(2_777_778),  // 360 Hz
                1 => Duration::from_nanos(33_333_333), // 30 Hz
                2 => Duration::from_micros(16_667),    // 60 Hz
                3 => Duration::from_nanos(8_333_333),  // 120 Hz
                4 => Duration::from_nanos(6_944_444),  // 144 Hz
                5 => Duration::from_nanos(4_166_667),  // 240 Hz
                _ => Duration::from_micros(tape.uint_span(2_778, 33_333)),
            };
            if refresh <= Duration::from_micros(2_800) {
                rt.sometimes("hit_360hz_cadence", true);
            }
            if refresh >= Duration::from_micros(33_000) {
                rt.sometimes("hit_30hz_cadence", true);
            }

            let t0 = Instant::now();
            // Confirm non-TimerPaced modes always clear `next_slot = None`.
            for other_mode in [OutputSyncMode::WaylandFrame, OutputSyncMode::DisplayLink] {
                let mut other = OutputSyncState::new(other_mode, refresh);
                other.on_acquire_completed(t0, Duration::from_millis(20));
                rt.always(
                    "non_timer_modes_never_set_slot",
                    other.next_slot.is_none() && other.timer_deadline(true, true).is_none(),
                );
            }

            let mut sync = OutputSyncState::new(OutputSyncMode::TimerPaced, refresh);
            let mut oracle_slot: Option<Instant> = None;

            // Phase 1: sustained drift-free run of N consecutive frames with variable wakeup jitter
            // and short acquire durations (<= refresh / 4) — zero cumulative drift, zero Zeno stall!
            let run_frames = tape.uint_span(12, 40) as u32;
            let anchor = t0;
            let init_acq =
                Duration::from_nanos(tape.uint_span(1, (refresh / 4).as_nanos().max(1) as u64));
            sync.on_acquire_completed(anchor, init_acq);
            oracle_slot = Some(reference_next_slot(oracle_slot, refresh, anchor, init_acq));
            rt.always(
                "matches_reference_slot_oracle",
                sync.next_slot == oracle_slot,
            );

            let snap_threshold = refresh / 4;
            let max_short_ns = snap_threshold.as_nanos() as u64;
            let refresh_ns = refresh.as_nanos() as u64;

            for frame in 1..=run_frames {
                let cur_slot = oracle_slot.unwrap();
                // Wake up at `cur_slot + jitter` and acquire for `acq <= snap_threshold` such that
                // total `jitter + acq < refresh` (normal steady-state frame).
                let acq_ns = if frame == 1 && tape.bool() {
                    rt.sometimes("hit_exact_quarter_threshold_no_snap", true);
                    max_short_ns
                } else {
                    tape.uint_span(0, max_short_ns)
                };
                let max_jitter_ns = refresh_ns.saturating_sub(acq_ns).saturating_sub(2);
                let jitter_ns = if max_jitter_ns > 0 {
                    tape.uint_span(0, max_jitter_ns)
                } else {
                    0
                };
                let wake_at = cur_slot + Duration::from_nanos(jitter_ns);
                let acq_dur = Duration::from_nanos(acq_ns);
                let acq_end = wake_at + acq_dur;

                // Present previous frame while animating (before `cur_slot`), verify gating & single release.
                let present_early = cur_slot - Duration::from_nanos(1);
                let (post_eff, needs) = sync.on_presented(present_early, 0.0, true);
                let early_ok = needs
                    && sync.redraw_deferred
                    && post_eff.wait_until == Some(cur_slot)
                    && !post_eff.request_redraw
                    && sync.timer_deadline(true, needs) == Some(cur_slot)
                    && !sync.release_due_timer(present_early, needs);
                let released_once = sync.release_due_timer(wake_at, needs);
                let released_twice = sync.release_due_timer(wake_at, needs);
                rt.always(
                    "no_double_timer_release",
                    early_ok
                        && released_once
                        && !released_twice
                        && !sync.redraw_deferred
                        && sync.timer_deadline(true, needs).is_none(),
                );

                let prev_slot = sync.next_slot;
                sync.on_acquire_completed(acq_end, acq_dur);
                oracle_slot = Some(reference_next_slot(oracle_slot, refresh, acq_end, acq_dur));
                let exact_expected = anchor + refresh * (frame + 1);
                rt.always(
                    "matches_reference_slot_oracle",
                    sync.next_slot == oracle_slot,
                );
                rt.always(
                    "zero_drift_across_short_acquire_run",
                    sync.next_slot == Some(exact_expected)
                        && prev_slot.is_some_and(|p| sync.next_slot.unwrap() > p),
                );
                rt.always(
                    "slot_strictly_ahead_of_acquire_end",
                    sync.next_slot.is_some_and(|s| s > acq_end),
                );
                rt.always(
                    "slot_within_one_refresh_of_acquire_end",
                    sync.next_slot.is_some_and(|s| s <= acq_end + refresh),
                );
            }

            // Phase 2: adversarial timing events (exact >0.25*refresh snap, multi-frame stall,
            // early unpaced acquire before slot, gated events, in-flight Skip, late-present anim).
            let mut now = oracle_slot.unwrap();
            let mut needs_redraw = false;
            let extra_steps = tape.uint_span(10, 28) as usize;

            for _ in 0..extra_steps {
                if tape.draw_limit_hit() {
                    break;
                }
                match tape.pick(7) {
                    0 => {
                        // Exact boundary snap: `acquire_duration == refresh / 4 + 1 ns`.
                        let acq_dur = snap_threshold + Duration::from_nanos(1);
                        let acq_end = now + acq_dur;
                        now = acq_end;
                        sync.on_acquire_completed(acq_end, acq_dur);
                        oracle_slot =
                            Some(reference_next_slot(oracle_slot, refresh, acq_end, acq_dur));
                        rt.sometimes("hit_just_over_quarter_threshold_snap", true);
                        rt.always(
                            "matches_reference_slot_oracle",
                            sync.next_slot == oracle_slot
                                && sync.next_slot == Some(acq_end + refresh),
                        );
                    }
                    1 => {
                        // Long VSync acquire block (0.3 .. 2.0 * refresh) -> must snap cleanly.
                        let extra_ns = tape.uint_span(1, refresh_ns * 2);
                        let acq_dur = snap_threshold + Duration::from_nanos(extra_ns);
                        let acq_end = now + acq_dur;
                        now = acq_end;
                        sync.on_acquire_completed(acq_end, acq_dur);
                        oracle_slot =
                            Some(reference_next_slot(oracle_slot, refresh, acq_end, acq_dur));
                        rt.always(
                            "matches_reference_slot_oracle",
                            sync.next_slot == oracle_slot
                                && sync.next_slot == Some(acq_end + refresh),
                        );
                    }
                    2 => {
                        // Multi-frame stall (> 1 refresh past prev_slot) with short acquire:
                        // must jump cleanly to `acquire_end + refresh` (no Zeno catch-up storm!).
                        let prev = oracle_slot.unwrap_or(now);
                        let stall = refresh + Duration::from_micros(tape.uint_span(1, 50_000));
                        let acq_end = prev + stall;
                        let acq_dur = Duration::from_nanos(tape.uint_span(0, max_short_ns));
                        now = acq_end;
                        sync.on_acquire_completed(acq_end, acq_dur);
                        oracle_slot =
                            Some(reference_next_slot(oracle_slot, refresh, acq_end, acq_dur));
                        rt.sometimes("hit_multi_frame_stall_reanchor", true);
                        rt.always(
                            "matches_reference_slot_oracle",
                            sync.next_slot == oracle_slot
                                && sync.next_slot == Some(acq_end + refresh),
                        );
                    }
                    3 => {
                        // Early unpaced acquire BEFORE `next_slot` (`acquire_end < prev_slot`).
                        let slot = oracle_slot.unwrap_or(now + refresh);
                        if slot > now + Duration::from_nanos(10) {
                            let acq_end = now + Duration::from_nanos(5);
                            let acq_dur = Duration::from_nanos(1);
                            now = acq_end;
                            sync.on_acquire_completed(acq_end, acq_dur);
                            oracle_slot =
                                Some(reference_next_slot(oracle_slot, refresh, acq_end, acq_dur));
                            rt.sometimes("hit_early_unpaced_acquire_before_slot", true);
                            rt.always(
                                "matches_reference_slot_oracle",
                                sync.next_slot == oracle_slot,
                            );
                        }
                    }
                    4 => {
                        // Event damage before `next_slot` -> Gated, then release at exact `slot`.
                        if let Some(slot) = sync.next_slot {
                            if now < slot {
                                let already_in_flight = needs_redraw && !sync.redraw_deferred;
                                let gated_before = sync.gated_redraws;
                                let (sched, eff) = sync.on_mark_redraw(now, 0.0, already_in_flight);
                                needs_redraw = true;
                                if already_in_flight {
                                    rt.sometimes("hit_in_flight_coalesce_skip", true);
                                    rt.always(
                                        "no_double_timer_release",
                                        sched == RedrawSchedule::Skip
                                            && eff == SyncEffect::default()
                                            && sync.gated_redraws == gated_before
                                            && !sync.redraw_deferred,
                                    );
                                } else {
                                    let before_due = sync.release_due_timer(now, needs_redraw);
                                    now = slot;
                                    let at_due = sync.release_due_timer(now, needs_redraw);
                                    let repeat_due = sync.release_due_timer(now, needs_redraw);
                                    rt.sometimes("hit_gated_event_and_due_release", true);
                                    rt.always(
                                        "no_double_timer_release",
                                        sched == RedrawSchedule::Gated(slot)
                                            && eff.wait_until == Some(slot)
                                            && sync.gated_redraws == gated_before + 1
                                            && !before_due
                                            && at_due
                                            && !repeat_due
                                            && !sync.redraw_deferred,
                                    );
                                }
                            }
                        }
                    }
                    5 => {
                        // Present while animating when `now >= slot` -> immediate `request_redraw`!
                        if let Some(slot) = sync.next_slot {
                            if now < slot {
                                now = slot + Duration::from_micros(100);
                            }
                            let (eff, next_needs) = sync.on_presented(now, 0.0, true);
                            needs_redraw = next_needs;
                            rt.sometimes("hit_presented_animating_already_past_slot", true);
                            rt.always(
                                "no_double_timer_release",
                                eff.request_redraw
                                    && eff.wait_until.is_none()
                                    && next_needs
                                    && !sync.redraw_deferred,
                            );
                        }
                    }
                    _ => {
                        // Normal frame present without animation -> clears `redraw_deferred` and `needs_redraw`.
                        let (eff, next_needs) = sync.on_presented(now, 0.0, false);
                        needs_redraw = next_needs;
                        rt.always(
                            "no_double_timer_release",
                            eff == SyncEffect::default()
                                && !next_needs
                                && !sync.redraw_deferred
                                && sync.timer_deadline(true, next_needs).is_none(),
                        );
                    }
                }

                if let Some(slot) = sync.next_slot {
                    rt.always("slot_strictly_ahead_of_acquire_end", slot > t0);
                    if now < slot {
                        rt.always(
                            "slot_within_one_refresh_of_acquire_end",
                            slot.duration_since(now) <= refresh + Duration::from_nanos(1),
                        );
                    }
                }
            }
        },
    );
    sim.verdict.assert_ok();
}

// =============================================================================
// Promise 4: Occluded, zero-sized, or acquire-held outputs never spin and
// always recover cleanly to draw pending damage once renderable again.
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum HoldPhase {
    None,
    HeldOutdated,
    HeldOccluded,
    RetryOutdated,
    RetryOccluded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct RecoveryState {
    occluded: bool,
    zero_sized: bool,
    hold: HoldPhase,
    phase: TimePhase,
    dl_active: bool,
    dl_dirty: bool,
    redraw_deferred: bool,
    needs_redraw: bool,
    /// Tracks whether damage arrived since the last present (including while non-renderable/held,
    /// so we prove pending work is always drawn once the output becomes renderable again).
    unseen_damage: bool,
    /// Once `true`, external hide/resize/acquire faults stop injecting so Tarjan SCC fairness
    /// liveness proves every reachable broken/hidden/deferred state recovers cleanly.
    faults_quiesced: bool,
}

impl RecoveryState {
    const fn is_renderable(self) -> bool {
        !self.occluded
            && !self.zero_sized
            && !matches!(self.hold, HoldPhase::HeldOutdated | HoldPhase::HeldOccluded)
    }

    const fn in_flight(self) -> bool {
        self.needs_redraw && !self.redraw_deferred
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum RecoveryAct {
    Damage,
    Occlude,
    Unocclude,
    ShrinkZero,
    RestoreSize,
    LiveResize,
    AcquireFailOutdated,
    AcquireFailOccluded,
    StopFaults,
    UserActionRetry,
    OsRedrawRetry,
    ChangeRefreshRate,
    ClearRedraw,
    AdvanceTime,
    Vsync,
    ReleaseTimer,
    Present,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoveryPred {
    FaultsQuiesced,
    RenderableAndCaughtUp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoveryLaw {
    Unocclude,
    RestoreSize,
    UserActionRetry,
    AdvanceTime,
    Vsync,
    ReleaseTimer,
    Present,
}

#[derive(Clone, Copy)]
struct RecoveryModel {
    mode: OutputSyncMode,
}

impl RecoveryModel {
    fn pause_reset(s: &mut RecoveryState) {
        s.phase = TimePhase::Unanchored;
        s.dl_active = false;
        s.dl_dirty = false;
        s.redraw_deferred = false;
        s.needs_redraw = false;
    }

    fn apply_unpaced_if_renderable(s: &mut RecoveryState) {
        if !s.is_renderable() {
            Self::pause_reset(s);
        } else {
            s.redraw_deferred = false;
            s.dl_dirty = false;
            s.needs_redraw = true;
        }
    }
}

impl Model<RecoveryState, RecoveryAct> for RecoveryModel {
    fn init(&self, out: &mut Vec<RecoveryState>) {
        out.push(RecoveryState {
            occluded: false,
            zero_sized: false,
            hold: HoldPhase::None,
            phase: TimePhase::Unanchored,
            dl_active: false,
            dl_dirty: false,
            redraw_deferred: false,
            needs_redraw: false,
            unseen_damage: false,
            faults_quiesced: false,
        });
    }

    fn actions(&self, _s: &RecoveryState, out: &mut Vec<RecoveryAct>) {
        out.push(RecoveryAct::Damage);
        out.push(RecoveryAct::Occlude);
        out.push(RecoveryAct::Unocclude);
        out.push(RecoveryAct::ShrinkZero);
        out.push(RecoveryAct::RestoreSize);
        out.push(RecoveryAct::LiveResize);
        out.push(RecoveryAct::AcquireFailOutdated);
        out.push(RecoveryAct::AcquireFailOccluded);
        out.push(RecoveryAct::StopFaults);
        out.push(RecoveryAct::UserActionRetry);
        out.push(RecoveryAct::OsRedrawRetry);
        out.push(RecoveryAct::ChangeRefreshRate);
        out.push(RecoveryAct::ClearRedraw);
        out.push(RecoveryAct::AdvanceTime);
        if self.mode == OutputSyncMode::DisplayLink {
            out.push(RecoveryAct::Vsync);
        }
        if self.mode == OutputSyncMode::TimerPaced {
            out.push(RecoveryAct::ReleaseTimer);
        }
        out.push(RecoveryAct::Present);
    }

    fn step(&self, s: &RecoveryState, a: &RecoveryAct) -> Option<RecoveryState> {
        let mut next = *s;
        match *a {
            RecoveryAct::Damage => {
                next.unseen_damage = true;
                if !s.is_renderable() {
                    Self::pause_reset(&mut next);
                    return Some(next);
                }
                let in_flight = s.in_flight();
                match self.mode {
                    OutputSyncMode::WaylandFrame => {
                        next.redraw_deferred = false;
                        next.needs_redraw = true;
                    }
                    OutputSyncMode::DisplayLink => {
                        if !in_flight {
                            if !s.dl_active {
                                if matches!(s.phase, TimePhase::Unanchored | TimePhase::PastRefresh)
                                {
                                    next.dl_dirty = false;
                                    next.redraw_deferred = false;
                                } else {
                                    next.dl_dirty = true;
                                    next.dl_active = true;
                                    next.redraw_deferred = true;
                                }
                            } else {
                                next.dl_dirty = true;
                                next.redraw_deferred = true;
                            }
                        }
                        next.needs_redraw = true;
                    }
                    OutputSyncMode::TimerPaced => {
                        if s.phase == TimePhase::EarlyWindow {
                            if !in_flight {
                                next.redraw_deferred = true;
                            }
                        } else {
                            next.redraw_deferred = false;
                        }
                        next.needs_redraw = true;
                    }
                }
                Some(next)
            }
            RecoveryAct::Occlude => {
                if s.faults_quiesced || s.occluded {
                    return None;
                }
                next.occluded = true;
                Self::pause_reset(&mut next);
                next.hold = match s.hold {
                    HoldPhase::RetryOutdated => HoldPhase::HeldOutdated,
                    HoldPhase::RetryOccluded => HoldPhase::HeldOccluded,
                    other => other,
                };
                Some(next)
            }
            RecoveryAct::Unocclude => {
                if !s.occluded {
                    return None;
                }
                next.occluded = false;
                next.phase = TimePhase::Unanchored;
                match s.hold {
                    HoldPhase::HeldOutdated => {
                        if !next.zero_sized {
                            next.hold = HoldPhase::RetryOutdated;
                            Self::apply_unpaced_if_renderable(&mut next);
                        }
                    }
                    HoldPhase::HeldOccluded => {
                        if !next.zero_sized {
                            next.hold = HoldPhase::RetryOccluded;
                            Self::apply_unpaced_if_renderable(&mut next);
                        }
                    }
                    HoldPhase::None | HoldPhase::RetryOutdated | HoldPhase::RetryOccluded => {
                        Self::apply_unpaced_if_renderable(&mut next);
                    }
                }
                Some(next)
            }
            RecoveryAct::ShrinkZero => {
                if s.faults_quiesced || s.zero_sized {
                    return None;
                }
                next.zero_sized = true;
                Self::pause_reset(&mut next);
                next.hold = match s.hold {
                    HoldPhase::RetryOutdated => HoldPhase::HeldOutdated,
                    HoldPhase::RetryOccluded => HoldPhase::HeldOccluded,
                    other => other,
                };
                Some(next)
            }
            RecoveryAct::RestoreSize => {
                if !s.zero_sized {
                    return None;
                }
                next.zero_sized = false;
                next.phase = TimePhase::Unanchored;
                match s.hold {
                    HoldPhase::HeldOutdated => {
                        if !next.occluded {
                            next.hold = HoldPhase::RetryOutdated;
                            Self::apply_unpaced_if_renderable(&mut next);
                        }
                    }
                    HoldPhase::HeldOccluded => {
                        if !next.occluded {
                            next.hold = HoldPhase::RetryOccluded;
                            Self::apply_unpaced_if_renderable(&mut next);
                        }
                    }
                    HoldPhase::None | HoldPhase::RetryOutdated | HoldPhase::RetryOccluded => {
                        Self::apply_unpaced_if_renderable(&mut next);
                    }
                }
                Some(next)
            }
            RecoveryAct::LiveResize => {
                // Non-zero resize on an already visible renderable output while anchored,
                // deferred, or DisplayLink-dirty: must clear phase anchors (`next_slot`,
                // `dl_last_present_t`) and schedule an immediate unpaced redraw clearing
                // `redraw_deferred` and `dl_dirty`.
                if !s.is_renderable()
                    || (!s.dl_dirty && !s.redraw_deferred && s.phase == TimePhase::Unanchored)
                {
                    return None;
                }
                next.phase = TimePhase::Unanchored;
                Self::apply_unpaced_if_renderable(&mut next);
                Some(next)
            }
            RecoveryAct::AcquireFailOutdated => {
                if s.faults_quiesced || !s.is_renderable() || !s.in_flight() {
                    return None;
                }
                next.hold = HoldPhase::HeldOutdated;
                Self::pause_reset(&mut next);
                Some(next)
            }
            RecoveryAct::AcquireFailOccluded => {
                if s.faults_quiesced || !s.is_renderable() || !s.in_flight() {
                    return None;
                }
                next.hold = HoldPhase::HeldOccluded;
                Self::pause_reset(&mut next);
                Some(next)
            }
            RecoveryAct::StopFaults => {
                if s.faults_quiesced {
                    return None;
                }
                next.faults_quiesced = true;
                Some(next)
            }
            RecoveryAct::UserActionRetry => {
                if s.occluded || s.zero_sized {
                    return None;
                }
                next.hold = match s.hold {
                    HoldPhase::HeldOutdated => HoldPhase::RetryOutdated,
                    HoldPhase::HeldOccluded => HoldPhase::RetryOccluded,
                    _ => return None,
                };
                next.phase = TimePhase::Unanchored;
                Self::apply_unpaced_if_renderable(&mut next);
                Some(next)
            }
            RecoveryAct::OsRedrawRetry => {
                if s.occluded || s.zero_sized {
                    return None;
                }
                next.hold = match s.hold {
                    HoldPhase::HeldOutdated => HoldPhase::RetryOutdated,
                    HoldPhase::HeldOccluded => HoldPhase::RetryOccluded,
                    _ => return None,
                };
                next.phase = TimePhase::Unanchored;
                next.redraw_deferred = false;
                // OS-delivered RedrawRequested triggers immediate render_output; model an
                // immediate in-flight frame so `Present` (or acquire failure) follows.
                next.needs_redraw = true;
                Some(next)
            }
            RecoveryAct::ChangeRefreshRate => {
                if self.mode == OutputSyncMode::TimerPaced {
                    next.phase = TimePhase::Unanchored;
                }
                Some(next)
            }
            RecoveryAct::ClearRedraw => {
                if s.faults_quiesced || (!s.needs_redraw && !s.redraw_deferred && !s.dl_dirty) {
                    return None;
                }
                next.needs_redraw = false;
                next.redraw_deferred = false;
                next.dl_dirty = false;
                next.unseen_damage = false;
                if !next.is_renderable() {
                    Self::pause_reset(&mut next);
                }
                Some(next)
            }
            RecoveryAct::AdvanceTime => match self.mode {
                OutputSyncMode::WaylandFrame => None,
                OutputSyncMode::DisplayLink => match s.phase {
                    TimePhase::EarlyWindow => {
                        next.phase = TimePhase::DueOrBurstWindow;
                        Some(next)
                    }
                    TimePhase::DueOrBurstWindow => {
                        next.phase = TimePhase::PastRefresh;
                        Some(next)
                    }
                    TimePhase::Unanchored | TimePhase::PastRefresh => None,
                },
                OutputSyncMode::TimerPaced => match s.phase {
                    TimePhase::EarlyWindow => {
                        next.phase = TimePhase::DueOrBurstWindow;
                        Some(next)
                    }
                    TimePhase::Unanchored
                    | TimePhase::DueOrBurstWindow
                    | TimePhase::PastRefresh => None,
                },
            },
            RecoveryAct::Vsync => {
                if self.mode != OutputSyncMode::DisplayLink {
                    return None;
                }
                if !s.is_renderable() {
                    Self::pause_reset(&mut next);
                    return Some(next);
                }
                if !s.dl_active || s.in_flight() {
                    return Some(next);
                }
                if !s.dl_dirty {
                    next.dl_active = false;
                    next.dl_dirty = false;
                    next.redraw_deferred = false;
                    next.needs_redraw = false;
                    next.phase = TimePhase::Unanchored;
                    return Some(next);
                }
                if s.phase == TimePhase::EarlyWindow {
                    next.needs_redraw = s.dl_dirty;
                    return Some(next);
                }
                next.dl_dirty = false;
                next.redraw_deferred = false;
                next.needs_redraw = true;
                Some(next)
            }
            RecoveryAct::ReleaseTimer => {
                if self.mode != OutputSyncMode::TimerPaced
                    || !s.is_renderable()
                    || !s.needs_redraw
                    || !s.redraw_deferred
                    || s.phase == TimePhase::EarlyWindow
                {
                    return None;
                }
                next.redraw_deferred = false;
                Some(next)
            }
            RecoveryAct::Present => {
                if !s.is_renderable() || !s.in_flight() {
                    return None;
                }
                next.hold = HoldPhase::None;
                next.unseen_damage = false;
                next.dl_dirty = false;
                next.redraw_deferred = false;
                next.needs_redraw = false;
                match self.mode {
                    OutputSyncMode::WaylandFrame => {}
                    OutputSyncMode::DisplayLink | OutputSyncMode::TimerPaced => {
                        next.phase = TimePhase::EarlyWindow;
                    }
                }
                Some(next)
            }
        }
    }

    fn check(&self, s: &RecoveryState, out: &mut Vec<FailureId>) {
        // 1. Non-renderable (occluded, 0x0, or acquire-held) must NEVER hold pending redraws,
        //    active DisplayLink, deferred slots, or dirty bits (zero spin).
        if !s.is_renderable() && (s.needs_redraw || s.redraw_deferred || s.dl_active || s.dl_dirty)
        {
            out.push(FailureId::custom("recovery", "non_renderable_spin_state"));
        }
        // 2. Renderable output with unseen damage MUST have a live wakeup path (never stranded).
        if s.is_renderable() && s.unseen_damage {
            let has_wakeup = match self.mode {
                OutputSyncMode::WaylandFrame => s.in_flight(),
                OutputSyncMode::DisplayLink => {
                    s.in_flight() || (s.dl_active && s.dl_dirty && s.redraw_deferred)
                }
                OutputSyncMode::TimerPaced => {
                    s.in_flight() || (s.needs_redraw && s.redraw_deferred)
                }
            };
            if !has_wakeup {
                out.push(FailureId::custom(
                    "recovery",
                    "stranded_damage_after_restore",
                ));
            }
        }
        // 3. `Retry*` must never persist while occluded or 0x0 (mid-retry occlusion re-enters hold).
        if (s.occluded || s.zero_sized)
            && matches!(s.hold, HoldPhase::RetryOutdated | HoldPhase::RetryOccluded)
        {
            out.push(FailureId::custom("recovery", "retry_leaked_while_hidden"));
        }
    }
}

impl Named<RecoveryAct> for RecoveryModel {
    fn action_name(&self, a: &RecoveryAct) -> String {
        format!("{a:?}")
    }
}

impl Temporal<RecoveryState, RecoveryAct, RecoveryPred, RecoveryLaw> for RecoveryModel {
    fn holds(&self, p: &RecoveryPred, s: &RecoveryState) -> bool {
        match p {
            RecoveryPred::FaultsQuiesced => s.faults_quiesced,
            RecoveryPred::RenderableAndCaughtUp => s.is_renderable() && !s.unseen_damage,
        }
    }

    fn law(&self, a: &RecoveryAct) -> Option<RecoveryLaw> {
        match a {
            RecoveryAct::Unocclude => Some(RecoveryLaw::Unocclude),
            RecoveryAct::RestoreSize => Some(RecoveryLaw::RestoreSize),
            RecoveryAct::UserActionRetry => Some(RecoveryLaw::UserActionRetry),
            RecoveryAct::AdvanceTime => Some(RecoveryLaw::AdvanceTime),
            RecoveryAct::Vsync => Some(RecoveryLaw::Vsync),
            RecoveryAct::ReleaseTimer => Some(RecoveryLaw::ReleaseTimer),
            RecoveryAct::Present => Some(RecoveryLaw::Present),
            _ => None,
        }
    }

    fn law_bit(&self, l: &RecoveryLaw) -> u8 {
        match l {
            RecoveryLaw::Unocclude => 0,
            RecoveryLaw::RestoreSize => 1,
            RecoveryLaw::UserActionRetry => 2,
            RecoveryLaw::AdvanceTime => 3,
            RecoveryLaw::Vsync => 4,
            RecoveryLaw::ReleaseTimer => 5,
            RecoveryLaw::Present => 6,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DrawSnapKey {
    occluded: bool,
    zero_sized: bool,
    hold_code: u8,
    reconfigure_before_retry: bool,
    needs_redraw: bool,
    dl_id: u8,
    dl_dirty: bool,
    redraw_deferred: bool,
    dl_animating: bool,
    slot_rel: Option<(bool, u128)>,
    present_rel_us: Option<i64>,
    unseen_damage: bool,
    faults_quiesced: bool,
    alt_rate: bool,
}

#[derive(Clone, Debug)]
struct RealDrawSnap {
    draw: OutputDrawState,
    now: Instant,
    media_now: f64,
    unseen_damage: bool,
    faults_quiesced: bool,
    alt_rate: bool,
}

impl RealDrawSnap {
    fn canonical_key(&self) -> DrawSnapKey {
        let hold_code = match (self.draw.acquire_hold, self.draw.acquire_retry_once) {
            (Some(AcquireHoldCause::Outdated), _) => 1,
            (Some(AcquireHoldCause::Occluded), _) => 2,
            (Some(_), _) => 3,
            (None, true) => {
                if self.draw.reconfigure_before_retry {
                    4
                } else {
                    5
                }
            }
            (None, false) => 0,
        };
        let dl_id = u8::from(self.draw.sync.dl_state == DisplayLinkState::Active);
        let slot_rel = self.draw.sync.next_slot.map(|slot| {
            if slot > self.now {
                (true, slot.duration_since(self.now).as_nanos())
            } else {
                (false, self.now.duration_since(slot).as_nanos())
            }
        });
        let present_rel_us = self
            .draw
            .sync
            .dl_last_present_t
            .map(|t| ((self.media_now - t) * 1_000_000.0).round() as i64);
        DrawSnapKey {
            occluded: self.draw.occluded,
            zero_sized: self.draw.inner_size == (0, 0),
            hold_code,
            reconfigure_before_retry: self.draw.reconfigure_before_retry,
            needs_redraw: self.draw.needs_redraw,
            dl_id,
            dl_dirty: self.draw.sync.dl_dirty,
            redraw_deferred: self.draw.sync.redraw_deferred,
            dl_animating: self.draw.sync.dl_animating,
            slot_rel,
            present_rel_us,
            unseen_damage: self.unseen_damage,
            faults_quiesced: self.faults_quiesced,
            alt_rate: self.alt_rate,
        }
    }
}

impl PartialEq for RealDrawSnap {
    fn eq(&self, other: &Self) -> bool {
        self.canonical_key() == other.canonical_key()
    }
}

impl Eq for RealDrawSnap {}

impl Hash for RealDrawSnap {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.canonical_key().hash(state);
    }
}

struct RealDrawSut {
    mode: OutputSyncMode,
    base: Instant,
    draw: OutputDrawState,
    now: Instant,
    media_now: f64,
    unseen_damage: bool,
    faults_quiesced: bool,
    alt_rate: bool,
    prev_requests: u64,
    last_effect: SyncEffect,
}

impl RealDrawSut {
    fn new(mode: OutputSyncMode) -> Self {
        let base = Instant::now();
        let mut draw = OutputDrawState::new_with_sync((1280, 800), INTERVAL_60, mode);
        draw.needs_redraw = false;
        Self {
            mode,
            base,
            draw,
            now: base,
            media_now: 1.0,
            unseen_damage: false,
            faults_quiesced: false,
            alt_rate: false,
            prev_requests: 0,
            last_effect: SyncEffect::default(),
        }
    }

    fn observe_phase(&self) -> TimePhase {
        match self.draw.sync.mode {
            OutputSyncMode::WaylandFrame => TimePhase::Unanchored,
            OutputSyncMode::DisplayLink => match self.draw.sync.dl_last_present_t {
                None => TimePhase::Unanchored,
                Some(last_t) => {
                    if self.media_now <= last_t + DISPLAY_LINK_LATE_ARRIVAL_GUARD_SECS {
                        TimePhase::EarlyWindow
                    } else if (self.media_now - last_t)
                        < self.draw.sync.refresh_interval.as_secs_f64()
                    {
                        TimePhase::DueOrBurstWindow
                    } else {
                        TimePhase::PastRefresh
                    }
                }
            },
            OutputSyncMode::TimerPaced => match self.draw.sync.next_slot {
                None => TimePhase::Unanchored,
                Some(slot) if self.now < slot => TimePhase::EarlyWindow,
                Some(_) => TimePhase::DueOrBurstWindow,
            },
        }
    }

    fn verify_step_output(&self, prev: &RecoveryState, act: &RecoveryAct) -> bool {
        let req_delta = self.draw.redraw_requests.wrapping_sub(self.prev_requests);
        // Whenever the output is non-renderable BEFORE and AFTER, zero redraws or timers may fire.
        if !prev.is_renderable()
            && !self.draw.is_renderable()
            && (req_delta != 0
                || self.last_effect.request_redraw
                || self.last_effect.display_link_paused == Some(false)
                || self.last_effect.wait_until.is_some()
                || self.draw.deferred_redraw_deadline().is_some())
        {
            return false;
        }
        // Entering occlusion / 0x0 / hold from an active DisplayLink must pause it (0 Hz).
        if matches!(
            act,
            RecoveryAct::Occlude
                | RecoveryAct::ShrinkZero
                | RecoveryAct::AcquireFailOutdated
                | RecoveryAct::AcquireFailOccluded
        ) && (self.draw.needs_redraw
            || self.draw.sync.redraw_deferred
            || self.draw.sync.dl_dirty
            || self.draw.sync.dl_state == DisplayLinkState::Active
            || self.draw.deferred_redraw_deadline().is_some())
        {
            return false;
        }
        // `Occlude` / `ShrinkZero` on active DisplayLink must emit `display_link_paused: Some(true)`.
        if matches!(act, RecoveryAct::Occlude | RecoveryAct::ShrinkZero)
            && prev.dl_active
            && self.last_effect.display_link_paused != Some(true)
        {
            return false;
        }
        // Becoming renderable via Unocclude / RestoreSize / UserActionRetry, or a live non-zero
        // resize, must issue an immediate unpaced redraw without stale pacing anchors or dirty flags.
        let unpaced_recovery = (matches!(
            act,
            RecoveryAct::Unocclude | RecoveryAct::RestoreSize | RecoveryAct::UserActionRetry
        ) && !prev.is_renderable()
            && self.draw.is_renderable())
            || matches!(act, RecoveryAct::LiveResize);
        if unpaced_recovery
            && (req_delta != 1
                || !self.draw.needs_redraw
                || self.draw.sync.redraw_deferred
                || self.draw.sync.dl_dirty
                || self.draw.sync.next_slot.is_some()
                || self.draw.sync.dl_last_present_t.is_some())
        {
            return false;
        }
        // Verify `reconfigure_before_retry` follows `AcquireHoldCause::needs_reconfigure_before_retry`:
        // `Outdated` requires reconfigure, `Occluded` does not.
        match self.draw.acquire_hold {
            Some(AcquireHoldCause::Outdated) if !self.draw.reconfigure_before_retry => {
                return false;
            }
            Some(AcquireHoldCause::Occluded) if self.draw.reconfigure_before_retry => {
                return false;
            }
            _ => {}
        }
        true
    }
}

impl Sut<RecoveryState, RecoveryAct> for RealDrawSut {
    fn reset(&mut self) {
        self.draw = OutputDrawState::new_with_sync((1280, 800), INTERVAL_60, self.mode);
        self.draw.needs_redraw = false;
        self.now = self.base;
        self.media_now = 1.0;
        self.unseen_damage = false;
        self.faults_quiesced = false;
        self.alt_rate = false;
        self.prev_requests = 0;
        self.last_effect = SyncEffect::default();
    }

    fn apply(&mut self, a: &RecoveryAct) -> Result<(), Refused> {
        self.prev_requests = self.draw.redraw_requests;
        self.last_effect = SyncEffect::default();
        match *a {
            RecoveryAct::Damage => {
                self.unseen_damage = true;
                let (_, eff) = self.draw.mark_redraw_at(self.now, self.media_now);
                self.last_effect = eff;
                Ok(())
            }
            RecoveryAct::Occlude => {
                if self.faults_quiesced || self.draw.occluded {
                    return Err(Refused);
                }
                let (eff, _) = self.draw.set_occluded(true);
                self.last_effect = eff;
                Ok(())
            }
            RecoveryAct::Unocclude => {
                if !self.draw.occluded {
                    return Err(Refused);
                }
                let (eff, _) = self.draw.set_occluded(false);
                self.last_effect = eff;
                Ok(())
            }
            RecoveryAct::ShrinkZero => {
                if self.faults_quiesced || self.draw.inner_size == (0, 0) {
                    return Err(Refused);
                }
                let (eff, _) = self.draw.on_resized((0, 0), false, false);
                self.last_effect = eff;
                Ok(())
            }
            RecoveryAct::RestoreSize => {
                if self.draw.inner_size != (0, 0) {
                    return Err(Refused);
                }
                let (eff, _) = self.draw.on_resized((1280, 800), false, false);
                self.last_effect = eff;
                Ok(())
            }
            RecoveryAct::LiveResize => {
                let anchored = self.draw.sync.next_slot.is_some()
                    || self.draw.sync.dl_last_present_t.is_some();
                if !self.draw.is_renderable()
                    || (!self.draw.sync.dl_dirty && !self.draw.sync.redraw_deferred && !anchored)
                {
                    return Err(Refused);
                }
                let (eff, _) = self.draw.on_resized((1600, 900), false, false);
                self.last_effect = eff;
                Ok(())
            }
            RecoveryAct::AcquireFailOutdated => {
                let in_flight = self.draw.needs_redraw && !self.draw.sync.redraw_deferred;
                if self.faults_quiesced || !self.draw.is_renderable() || !in_flight {
                    return Err(Refused);
                }
                let _ = self.draw.enter_acquire_hold(AcquireHoldCause::Outdated);
                Ok(())
            }
            RecoveryAct::AcquireFailOccluded => {
                let in_flight = self.draw.needs_redraw && !self.draw.sync.redraw_deferred;
                if self.faults_quiesced || !self.draw.is_renderable() || !in_flight {
                    return Err(Refused);
                }
                let _ = self.draw.enter_acquire_hold(AcquireHoldCause::Occluded);
                Ok(())
            }
            RecoveryAct::StopFaults => {
                if self.faults_quiesced {
                    return Err(Refused);
                }
                self.faults_quiesced = true;
                Ok(())
            }
            RecoveryAct::UserActionRetry => {
                // Delegate hold & renderability refusal directly to `OutputDrawState`.
                let (redraw, ev) = self.draw.request_acquire_recovery_retry("input", false);
                if ev.is_none() {
                    return Err(Refused);
                }
                self.last_effect.request_redraw = redraw;
                Ok(())
            }
            RecoveryAct::OsRedrawRetry => {
                if self.draw.occluded || self.draw.inner_size == (0, 0) {
                    return Err(Refused);
                }
                // Delegate hold check directly to `arm_os_redraw_recovery_retry`.
                if self.draw.arm_os_redraw_recovery_retry().is_none() {
                    return Err(Refused);
                }
                self.draw.needs_redraw = true;
                Ok(())
            }
            RecoveryAct::ChangeRefreshRate => {
                self.alt_rate = !self.alt_rate;
                let next_interval = if self.alt_rate {
                    Duration::from_micros(8_333) // 120 Hz
                } else {
                    INTERVAL_60
                };
                self.draw.sync.set_refresh_interval(next_interval);
                Ok(())
            }
            RecoveryAct::ClearRedraw => {
                if self.faults_quiesced
                    || (!self.draw.needs_redraw
                        && !self.draw.sync.redraw_deferred
                        && !self.draw.sync.dl_dirty)
                {
                    return Err(Refused);
                }
                self.draw.clear_redraw();
                self.unseen_damage = false;
                Ok(())
            }
            RecoveryAct::AdvanceTime => match self.draw.sync.mode {
                OutputSyncMode::WaylandFrame => Err(Refused),
                OutputSyncMode::DisplayLink => {
                    let last_t = self.draw.sync.dl_last_present_t.ok_or(Refused)?;
                    let refresh_s = self.draw.sync.refresh_interval.as_secs_f64();
                    if self.media_now <= last_t + DISPLAY_LINK_LATE_ARRIVAL_GUARD_SECS {
                        let target = last_t + 0.004;
                        self.now += Duration::from_secs_f64((target - self.media_now).max(0.0));
                        self.media_now = target;
                        Ok(())
                    } else if (self.media_now - last_t) < refresh_s {
                        let target = last_t + 0.020;
                        self.now += Duration::from_secs_f64((target - self.media_now).max(0.0));
                        self.media_now = target;
                        Ok(())
                    } else {
                        Err(Refused)
                    }
                }
                OutputSyncMode::TimerPaced => {
                    let slot = self.draw.sync.next_slot.ok_or(Refused)?;
                    if self.now >= slot {
                        return Err(Refused);
                    }
                    let delta = slot.duration_since(self.now);
                    self.now = slot;
                    self.media_now += delta.as_secs_f64();
                    Ok(())
                }
            },
            RecoveryAct::Vsync => {
                let dur = self.draw.sync.refresh_interval.as_secs_f64();
                self.last_effect = self.draw.on_vsync(self.media_now, dur, false);
                Ok(())
            }
            RecoveryAct::ReleaseTimer => {
                // Delegate every renderability/deferred/deadline guard directly to `OutputDrawState`.
                if !self.draw.release_due_redraw_at(self.now) {
                    return Err(Refused);
                }
                self.last_effect.request_redraw = true;
                Ok(())
            }
            RecoveryAct::Present => {
                let in_flight = self.draw.needs_redraw && !self.draw.sync.redraw_deferred;
                if !self.draw.is_renderable() || !in_flight {
                    return Err(Refused);
                }
                self.draw
                    .note_acquire_completed_at(self.now, Duration::from_micros(200));
                let (eff, _) = self.draw.note_presented_at(self.now, self.media_now, false);
                self.unseen_damage = false;
                self.last_effect = eff;
                Ok(())
            }
        }
    }

    fn observe(&self) -> RecoveryState {
        let hold = match (self.draw.acquire_hold, self.draw.acquire_retry_once) {
            (Some(AcquireHoldCause::Outdated), _) => HoldPhase::HeldOutdated,
            (Some(AcquireHoldCause::Occluded), _) => HoldPhase::HeldOccluded,
            (Some(_), _) => HoldPhase::HeldOutdated,
            (None, true) => {
                if self.draw.reconfigure_before_retry {
                    HoldPhase::RetryOutdated
                } else {
                    HoldPhase::RetryOccluded
                }
            }
            (None, false) => HoldPhase::None,
        };
        RecoveryState {
            occluded: self.draw.occluded,
            zero_sized: self.draw.inner_size == (0, 0),
            hold,
            phase: self.observe_phase(),
            dl_active: self.draw.sync.dl_state == DisplayLinkState::Active,
            dl_dirty: self.draw.sync.dl_dirty,
            redraw_deferred: self.draw.sync.redraw_deferred,
            needs_redraw: self.draw.needs_redraw,
            unseen_damage: self.unseen_damage,
            faults_quiesced: self.faults_quiesced,
        }
    }
}

impl Snapshot<RealDrawSnap> for RealDrawSut {
    fn save(&self) -> RealDrawSnap {
        RealDrawSnap {
            draw: self.draw,
            now: self.now,
            media_now: self.media_now,
            unseen_damage: self.unseen_damage,
            faults_quiesced: self.faults_quiesced,
            alt_rate: self.alt_rate,
        }
    }

    fn restore(&mut self, snap: RealDrawSnap) {
        self.draw = snap.draw;
        self.now = snap.now;
        self.media_now = snap.media_now;
        self.unseen_damage = snap.unseen_damage;
        self.faults_quiesced = snap.faults_quiesced;
        self.alt_rate = snap.alt_rate;
        self.prev_requests = snap.draw.redraw_requests;
        self.last_effect = SyncEffect::default();
    }
}

/// Promise: occluded, zero-sized, or acquire-held outputs never spin (0 Hz, no redraws, no
/// active display link, no deferred timer deadline), and always recover cleanly to draw pending
/// damage once renderable again — even across refresh-rate changes and mode switches.
///
/// Method:
/// 1. Exhaustive BFS safety, iterative Tarjan SCC fairness liveness (`LeadsTo` under Weak +
///    Strong fairness), and exact `Snapshot` SUT refinement (`Spec::try_refine_out`) directly
///    driving real [`OutputDrawState`] / [`OutputSyncState`] across all three modes.
/// 2. Deterministic `Tape` + `ReachTracker` multi-mode torture covering all four
///    [`AcquireHoldCause`] variants (`Lost`, `Outdated`, `Validation`, `Occluded`), damage while
///    held vs user-action retry, refresh-rate changes while `redraw_deferred` / `dl_dirty`, and
///    mode switches without stranding pacing state.
#[test]
fn non_renderable_and_acquire_held_outputs_never_spin_and_recover_cleanly_on_restore() {
    for (mode, label) in [
        (OutputSyncMode::WaylandFrame, "wayland_frame"),
        (OutputSyncMode::DisplayLink, "display_link"),
        (OutputSyncMode::TimerPaced, "timer_paced"),
    ] {
        let model = RecoveryModel { mode };
        let sp = spec(model);

        let space = sp.explore(&ExploreOptions {
            name: format!("recovery_safety_{label}"),
            ..ExploreOptions::default()
        });
        assert!(
            space.states_len() >= 12,
            "{label}: recovery state space unexpectedly tiny ({})",
            space.states_len()
        );

        // Once external faults stop (`FaultsQuiesced`), fair restoration (`Unocclude`,
        // `RestoreSize`, `UserActionRetry`) + fair pacing (`AdvanceTime`, `Vsync`/`ReleaseTimer`,
        // `Present`) under Weak fairness guarantees every hidden, zero-sized, acquire-held, or
        // deferred output recovers cleanly and draws all pending damage (`RenderableAndCaughtUp`).
        let props = [Property::LeadsTo {
            trigger: RecoveryPred::FaultsQuiesced,
            response: RecoveryPred::RenderableAndCaughtUp,
        }];
        let mut fair = vec![
            Fairness::Weak {
                law: RecoveryLaw::Unocclude,
            },
            Fairness::Weak {
                law: RecoveryLaw::RestoreSize,
            },
            Fairness::Weak {
                law: RecoveryLaw::UserActionRetry,
            },
            Fairness::Weak {
                law: RecoveryLaw::Present,
            },
        ];
        match mode {
            OutputSyncMode::WaylandFrame => {}
            OutputSyncMode::DisplayLink => {
                fair.push(Fairness::Weak {
                    law: RecoveryLaw::AdvanceTime,
                });
                fair.push(Fairness::Weak {
                    law: RecoveryLaw::Vsync,
                });
            }
            OutputSyncMode::TimerPaced => {
                fair.push(Fairness::Weak {
                    law: RecoveryLaw::AdvanceTime,
                });
                fair.push(Fairness::Weak {
                    law: RecoveryLaw::ReleaseTimer,
                });
            }
        }
        sp.liveness_of(
            &space,
            &props,
            &fair,
            &LivenessOptions {
                name: format!("recovery_liveness_{label}"),
            },
        );

        let mut sut = RealDrawSut::new(mode);
        let verdict = sp.try_refine_out(
            &space,
            &mut sut,
            &RefineOptions {
                name: format!("recovery_refine_{label}"),
                ..RefineOptions::default()
            },
            |&obs| obs,
            |prev, act, s| s.verify_step_output(prev, act),
        );
        verdict.assert_proved();
    }

    // Part 2: Tape + ReachTracker across all four AcquireHoldCause variants, refresh-rate changes
    // while `redraw_deferred` / `dl_dirty`, and clean mode transitions.
    let mut tmpl = ReachTracker::new();
    tmpl.expect(ReachKind::Always, "held_never_spins");
    tmpl.expect(ReachKind::Always, "non_renderable_vsync_pauses_active_dl");
    tmpl.expect(ReachKind::Always, "rate_change_never_strands_deferred");
    tmpl.expect(ReachKind::Always, "rate_change_never_strands_dl_dirty");
    tmpl.expect(ReachKind::Always, "mode_switch_clean_after_pause");
    tmpl.expect(ReachKind::Sometimes, "hit_all_hold_causes_recovered");
    tmpl.expect(
        ReachKind::Sometimes,
        "hit_non_renderable_vsync_on_active_dl",
    );
    tmpl.expect(ReachKind::Sometimes, "hit_timer_rate_change_while_deferred");
    tmpl.expect(ReachKind::Sometimes, "hit_dl_rate_change_while_dirty");
    tmpl.expect(ReachKind::Sometimes, "hit_mode_switch");

    let sim = simulate(
        &TrialOptions {
            name: "recovery_causes_rate_and_mode_switches".to_owned(),
            seed: 0x51a6_e004,
            trials: 96,
            shrink_replays: 128,
            ..TrialOptions::default()
        },
        &tmpl,
        |tape, rt| {
            let modes = [
                OutputSyncMode::WaylandFrame,
                OutputSyncMode::DisplayLink,
                OutputSyncMode::TimerPaced,
            ];
            let causes = [
                AcquireHoldCause::Lost,
                AcquireHoldCause::Outdated,
                AcquireHoldCause::Validation,
                AcquireHoldCause::Occluded,
            ];
            let base = Instant::now();
            let mut now = base;
            let mut media_now = 1.0_f64;

            // 1. All four AcquireHoldCause variants: zero spin while held, single recovery retry.
            let mode = modes[tape.pick(3) as usize];
            let mut draw = OutputDrawState::new_with_sync((1280, 800), INTERVAL_60, mode);
            let _ = draw.note_presented_at(now, media_now, false);
            for &cause in &causes {
                let _ = draw.enter_acquire_hold(cause);
                let req_at_hold = draw.redraw_requests;
                // Damage, animation, VSync, and due-timer ticks while held must NEVER wake!
                let (sched, eff_d) =
                    draw.mark_redraw_at(now + Duration::from_millis(5), media_now + 0.005);
                let eff_a =
                    draw.mark_animating_at(now + Duration::from_millis(6), media_now + 0.006);
                let eff_v = draw.on_vsync(media_now + 0.020, REFRESH_60_SECS, true);
                let rel = draw.release_due_redraw_at(now + Duration::from_secs(1));
                rt.always(
                    "held_never_spins",
                    sched == RedrawSchedule::Skip
                        && eff_d == SyncEffect::default()
                        && eff_a == SyncEffect::default()
                        && eff_v == SyncEffect::default()
                        && !rel
                        && !draw.needs_redraw
                        && !draw.sync.redraw_deferred
                        && !draw.sync.dl_dirty
                        && draw.sync.dl_state == DisplayLinkState::Idle
                        && draw.redraw_requests == req_at_hold
                        && draw.deferred_redraw_deadline().is_none(),
                );
                // User-action recovery retry releases hold for one unpaced frame, then present clears it.
                let (retried, ev) = draw.request_acquire_recovery_retry("input", false);
                rt.always(
                    "held_never_spins",
                    retried
                        && ev.is_some()
                        && !draw.is_acquire_held()
                        && draw.acquire_retry_once
                        && draw.reconfigure_before_retry == cause.needs_reconfigure_before_retry()
                        && draw.needs_redraw
                        && !draw.sync.redraw_deferred,
                );
                now += Duration::from_millis(20);
                media_now += 0.020;
                draw.note_acquire_completed_at(now, Duration::from_micros(150));
                let _ = draw.note_presented_at(now, media_now, false);
            }
            rt.sometimes("hit_all_hold_causes_recovered", !draw.is_acquire_held());

            // 2. Refresh-rate change while TimerPaced has `redraw_deferred == true` must NOT
            //    strand the deferred redraw: `release_due_timer` releases it immediately!
            let mut tp = OutputSyncState::new(OutputSyncMode::TimerPaced, INTERVAL_60);
            tp.on_acquire_completed(now, Duration::from_micros(100));
            let t_early = now + Duration::from_millis(3);
            let (sched_g, _) = tp.on_mark_redraw(t_early, media_now + 0.003, false);
            let new_refresh = Duration::from_micros(tape.uint_span(2_778, 33_333));
            if new_refresh != INTERVAL_60 {
                tp.set_refresh_interval(new_refresh);
                let cleared_slot = tp.next_slot.is_none();
                let released = tp.release_due_timer(t_early, true);
                rt.sometimes("hit_timer_rate_change_while_deferred", true);
                rt.always(
                    "rate_change_never_strands_deferred",
                    matches!(sched_g, RedrawSchedule::Gated(_))
                        && cleared_slot
                        && released
                        && !tp.redraw_deferred,
                );
            }

            // 3. Refresh-rate change while DisplayLink has `dl_dirty == true` must preserve
            //    `dl_dirty` and draw cleanly on the next VSync past the late-arrival guard.
            let mut dl = OutputSyncState::new(OutputSyncMode::DisplayLink, INTERVAL_60);
            let _ = dl.on_mark_redraw(now, media_now, false);
            let _ = dl.on_presented(now, media_now, false);
            let burst_t = media_now + 0.003;
            let (sched_dl, eff_dl) =
                dl.on_mark_redraw(now + Duration::from_millis(3), burst_t, false);
            let promo_hz = [48u32, 60, 90, 120, 240][tape.pick(5) as usize];
            let promo_secs = 1.0 / f64::from(promo_hz);
            dl.set_refresh_interval(Duration::from_secs_f64(promo_secs));
            let vsync_t = media_now + 0.005;
            let (eff_draw, next_needs) = dl.on_vsync(vsync_t, promo_secs, true, false, true);
            rt.sometimes("hit_dl_rate_change_while_dirty", true);
            rt.always(
                "rate_change_never_strands_dl_dirty",
                sched_dl == RedrawSchedule::DeferredDisplayLink
                    && eff_dl.display_link_paused == Some(false)
                    && eff_draw.request_redraw
                    && next_needs
                    && !dl.dl_dirty
                    && !dl.redraw_deferred,
            );

            // 3b. Active DisplayLink observing `!renderable` directly in `on_vsync` (e.g.
            //     `sync_inner_size` observed a `0x0` window before `Resized` fired) must pause
            //     immediately, clear `dl_dirty`/`redraw_deferred`/`dl_last_present_t`, and return
            //     `next_needs_redraw == false` without requesting a draw.
            let mut active_hidden = OutputSyncState::new(OutputSyncMode::DisplayLink, INTERVAL_60);
            let _ = active_hidden.on_mark_redraw(now, media_now, false);
            let _ = active_hidden.on_presented(now, media_now, false);
            let _ = active_hidden.on_mark_redraw(
                now + Duration::from_millis(2),
                media_now + 0.002,
                false,
            );
            let anim_flag = tape.bool();
            let (eff_hidden, needs_hidden) =
                active_hidden.on_vsync(media_now + 0.020, REFRESH_60_SECS, false, anim_flag, true);
            rt.sometimes("hit_non_renderable_vsync_on_active_dl", true);
            rt.always(
                "non_renderable_vsync_pauses_active_dl",
                !eff_hidden.request_redraw
                    && eff_hidden.display_link_paused == Some(true)
                    && !needs_hidden
                    && active_hidden.dl_state == DisplayLinkState::Idle
                    && !active_hidden.dl_dirty
                    && !active_hidden.redraw_deferred
                    && active_hidden.dl_last_present_t.is_none(),
            );

            // 4. Mode switch after `pause_and_reset()` leaves zero stale slot/dirty/deferred flags.
            let mut switching = OutputSyncState::new(OutputSyncMode::DisplayLink, INTERVAL_60);
            let _ = switching.on_mark_redraw(now, media_now, false);
            let _ = switching.on_presented(now, media_now, false);
            let _ = switching.on_mark_redraw(now, media_now + 0.002, false);
            let pause_eff = switching.pause_and_reset();
            let target_mode = modes[tape.pick(3) as usize];
            switching = OutputSyncState::new(target_mode, INTERVAL_60);
            let (after_sched, after_eff) = switching.on_mark_redraw(now, media_now + 0.004, false);
            rt.sometimes("hit_mode_switch", true);
            rt.always(
                "mode_switch_clean_after_pause",
                pause_eff.display_link_paused == Some(true)
                    && after_sched == RedrawSchedule::Request
                    && after_eff.request_redraw
                    && !switching.redraw_deferred
                    && !switching.dl_dirty,
            );
        },
    );
    sim.verdict.assert_ok();
}

// =============================================================================
// Promise 5 (direct minimal witness for the real bug caught by Promise 1 & 2):
// A DisplayLink VSync arriving while a redraw is already in flight never
// clobbers `needs_redraw` or queues a second redraw (FIFO depth <= 1).
// =============================================================================

/// Promise: when a `DisplayLink` output already has an in-flight redraw (`needs_redraw &&
/// !redraw_deferred`), an intervening hardware VSync never clobbers `needs_redraw`, never
/// prematurely pauses the link or wipes `dl_last_present_t`, and never issues a duplicate
/// `request_redraw` (preserving Metal FIFO depth `<= 1`).
///
/// Method: minimal concrete witness directly driving real [`OutputSyncState`] for both idle-after
/// (`output_animating = false`) and animating (`output_animating = true`) in-flight VSync races.
#[test]
fn display_link_vsync_during_in_flight_redraw_preserves_in_flight_and_keeps_fifo_depth_le_one() {
    let t0 = Instant::now();

    // Case 1: `!output_animating` — D_1 requests redraw (in flight), D_2 arrives before present.
    let mut sync = OutputSyncState::new(OutputSyncMode::DisplayLink, INTERVAL_60);
    let _ = sync.on_mark_redraw(t0, 1.000, false);
    let _ = sync.on_presented(t0, 1.002, false);
    let (sched_burst, eff_burst) = sync.on_mark_redraw(t0, 1.005, false);
    assert_eq!(sched_burst, RedrawSchedule::DeferredDisplayLink);
    assert_eq!(eff_burst.display_link_paused, Some(false));
    assert!(sync.dl_dirty && sync.redraw_deferred);

    // D_1 consumes dl_dirty and puts a frame in flight (`needs_redraw = true, redraw_deferred = false`).
    let (eff_d1, needs) = sync.on_vsync(1.016_667, REFRESH_60_SECS, true, false, true);
    assert!(eff_d1.request_redraw);
    assert!(needs && !sync.redraw_deferred && !sync.dl_dirty);

    // D_2 arrives BEFORE D_1 presents: must stay Active, emit zero effects, and preserve
    // `needs_redraw = true` so `already_in_flight` stays intact and subsequent damage coalesces!
    let (eff_d2, needs_after_d2) = sync.on_vsync(1.033_333, REFRESH_60_SECS, true, false, needs);
    assert_eq!(
        eff_d2,
        SyncEffect::default(),
        "VSync while frame is in flight must not pause DisplayLink or emit a duplicate redraw"
    );
    assert!(
        needs_after_d2 && !sync.redraw_deferred,
        "VSync while frame is in flight must not clobber needs_redraw / already_in_flight"
    );
    assert_eq!(sync.dl_state, DisplayLinkState::Active);
    assert_eq!(sync.dl_last_present_t, Some(1.002));

    // Damage arriving before D_1 presents still coalesces (`Skip`) instead of firing a 2nd Frame 0.
    let (sched_coal, eff_coal) =
        sync.on_mark_redraw(t0, 1.034, needs_after_d2 && !sync.redraw_deferred);
    assert_eq!(sched_coal, RedrawSchedule::Skip);
    assert_eq!(eff_coal, SyncEffect::default());

    // Once D_1 presents, the next clean VSync D_3 pauses DisplayLink cleanly (0 Hz).
    let (_, needs_post) = sync.on_presented(t0, 1.035, false);
    assert!(!needs_post);
    let (eff_d3, needs_d3) = sync.on_vsync(1.050_000, REFRESH_60_SECS, true, false, needs_post);
    assert_eq!(eff_d3.display_link_paused, Some(true));
    assert!(!eff_d3.request_redraw);
    assert!(!needs_d3);
    assert_eq!(sync.dl_state, DisplayLinkState::Idle);

    // Case 2: `output_animating == true` — D_1 requests redraw (in flight), D_2 arrives before
    // present: must NOT emit a second `request_redraw` (keeps Metal FIFO depth <= 1).
    let mut anim_sync = OutputSyncState::new(OutputSyncMode::DisplayLink, INTERVAL_60);
    let _ = anim_sync.on_mark_redraw(t0, 2.000, false);
    let _ = anim_sync.on_presented(t0, 2.001, true);
    assert_eq!(anim_sync.dl_state, DisplayLinkState::Active);

    let (anim_d1, anim_needs) = anim_sync.on_vsync(2.016_667, REFRESH_60_SECS, true, true, false);
    assert!(anim_d1.request_redraw);
    assert!(anim_needs && !anim_sync.redraw_deferred);

    let (anim_d2, anim_needs2) =
        anim_sync.on_vsync(2.033_333, REFRESH_60_SECS, true, true, anim_needs);
    assert_eq!(
        anim_d2,
        SyncEffect::default(),
        "animating VSync while previous VSync frame is still in flight must not double-request redraw"
    );
    assert!(anim_needs2 && !anim_sync.redraw_deferred);
    assert_eq!(anim_sync.dl_state, DisplayLinkState::Active);
}

/// Promise: calling `OutputDrawState::clear_redraw()` on a still-renderable `DisplayLink` output
/// with a deferred burst mark clears `dl_dirty` as well as `needs_redraw` and `redraw_deferred`,
/// so a subsequent `mark_animating_at()` never manufactures a phantom in-flight state that wedges
/// future VSyncs.
///
/// Method: concrete regression test driving real [`OutputDrawState`] through
/// `note_presented_at -> mark_redraw_at -> clear_redraw -> mark_animating_at -> on_vsync`.
#[test]
fn clear_redraw_on_renderable_display_link_clears_dl_dirty_and_never_wedges_on_animating() {
    let t0 = Instant::now();
    let mut draw =
        OutputDrawState::new_with_sync((1280, 800), INTERVAL_60, OutputSyncMode::DisplayLink);
    draw.needs_redraw = false;

    // Frame 0 presented at 1.000 s, then a burst damage mark arrives at 1.005 s (Active + dirty).
    let _ = draw.note_presented_at(t0, 1.000, false);
    let (sched, eff) = draw.mark_redraw_at(t0, 1.005);
    assert_eq!(sched, RedrawSchedule::DeferredDisplayLink);
    assert_eq!(eff.display_link_paused, Some(false));
    assert!(draw.needs_redraw && draw.sync.redraw_deferred && draw.sync.dl_dirty);

    // Early return calls `clear_redraw()` while the output is still renderable.
    draw.clear_redraw();
    assert!(!draw.needs_redraw);
    assert!(!draw.sync.redraw_deferred);
    assert!(
        !draw.sync.dl_dirty,
        "clear_redraw must clear dl_dirty so mark_animating cannot create a phantom in-flight state"
    );

    // Marking animating on the active DisplayLink must NOT latch `needs_redraw` without a request.
    let anim_eff = draw.mark_animating_at(t0, 1.006);
    assert!(!anim_eff.request_redraw);
    assert!(!draw.needs_redraw);

    // Next hardware VSync cleanly requests the animation frame instead of wedging!
    let vsync_eff = draw.on_vsync(1.016_667, REFRESH_60_SECS, true);
    assert!(
        vsync_eff.request_redraw,
        "VSync after clear_redraw + mark_animating must request redraw instead of wedging"
    );
    assert!(draw.needs_redraw && !draw.sync.redraw_deferred);
}
