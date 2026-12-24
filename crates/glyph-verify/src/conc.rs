//! Stateless concurrency verification: brute-force DFS reference ([`explore_dfs`]), Dynamic
//! Partial-Order Reduction with sleep sets ([`explore_dpor`]), wake-livelock detection
//! ([`RelayDetector`]), view-based operational weak memory ([`WeakMem`]), and preemption-first
//! schedule shrinking ([`shrink_choices`]).
//!
//! Adapted from `anomalyco/blood` (`pkg/verify/conc.blood`, MIT License — see `NOTICE`).

use std::fmt;
use std::sync::atomic::Ordering;

/// Shared object ID for sequentially consistent fences that should conflict with one another.
pub const SC_OBJ: u64 = 0x7FFF_FFFF_FFFF_FFFF;

const HARNESS_TAG: &str = "harness";
const SHRINK_REPLAYS: u64 = 512;

/// Memory/synchronization operation kind performed by one actor step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConcAccess {
    Read,
    Write,
    Rmw,
    Park,
    Wake,
    Fence,
    Fork,
    Join,
}

impl fmt::Display for ConcAccess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

/// One observable step of one actor (`obj == 0` is actor-private and commutes with everything).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ConcEvent {
    pub actor: u16,
    pub obj: u64,
    pub access: ConcAccess,
    pub site: u32,
    pub value: u64,
    pub progress: u64,
}

impl ConcEvent {
    /// Whether swapping two adjacent steps could alter behavior: distinct actors touching the same
    /// non-zero object where at least one is not a pure `Read`.
    #[inline]
    #[must_use]
    pub const fn conflicts(self, other: Self) -> bool {
        self.actor != other.actor
            && self.obj != 0
            && self.obj == other.obj
            && (!matches!(self.access, ConcAccess::Read)
                || !matches!(other.access, ConcAccess::Read))
    }
}

/// Search bounds for [`explore_dfs`] and [`explore_dpor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConcConfig {
    pub max_actors: u16,
    pub max_preemptions: u32,
    pub max_schedules: u64,
    pub max_steps: usize,
}

impl Default for ConcConfig {
    fn default() -> Self {
        Self {
            max_actors: 8,
            max_preemptions: 2,
            max_schedules: 10_000,
            max_steps: 256,
        }
    }
}

/// Outcome of one replayed schedule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConcRunEnd {
    Ok,
    Failed { tag: String, message: String },
    StepLimit,
}

/// Complete trace returned by one deterministic schedule replay: `choices[i]` ran at step `i`,
/// chosen from `enabled_at[i]`, and performed `events[i]`. `pending` holds blocked next steps
/// that shared state prevented from running before the run ended.
///
/// # Harness Contract (required for [`ConcVerdict::Proved`] soundness)
///
/// A harness breaking any of these obligations can cause [`explore_dpor`] to return a false
/// `Proved` skipping a failing schedule:
/// - **Prefix adherence & default schedule:** follow `prefix` while enabled, then finish using a
///   deterministic default schedule (preferring the actor that just ran so the default adds zero
///   preemptions).
/// - **Determinism:** equal prefixes must yield identical runs (`events`, `choices`, `enabled_at`,
///   `pending`, `end`).
/// - **Deadlock reporting:** a run whose remaining actors are all blocked is a deadlock and must
///   return [`ConcRunEnd::Failed`]; [`ConcRunEnd::Ok`] claims every actor finished cleanly.
/// - **Conflict completeness:** any step that can alter what another actor's next step does (or
///   whether that actor stays enabled) must conflict with it under [`ConcEvent::conflicts`]
///   (same non-zero `obj`, at least one non-`Read`). Forking or cancelling an actor uses the same
///   `obj` as the affected step.
/// - **Blocked/guarded actors & `pending`:** an actor that drops out of `enabled_at` after a step
///   of its own counts as finished unless its blocked next step is recorded in `pending` (or it
///   remains enabled to take a conflicting check-and-exit step). Because each `ConcEvent` names
///   one `obj`, an actor waiting on multiple guard objects needs one conflicting `Read` event in
///   `pending` per guard object.
/// - **Out-of-enabled prefix choices:** only [`shrink_choices`] sends prefixes whose choice may
///   not be enabled; replace such choices with the default choice (the explorers reject mismatches
///   as a harness contract failure).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConcRunResult {
    pub events: Vec<ConcEvent>,
    pub choices: Vec<u16>,
    pub enabled_at: Vec<Vec<u16>>,
    pub end: ConcRunEnd,
    pub pending: Vec<ConcEvent>,
}

/// A failing concurrent schedule with preemption count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConcFailure {
    pub tag: String,
    pub message: String,
    pub choices: Vec<u16>,
    pub events: Vec<ConcEvent>,
    pub preemptions: u32,
}

/// Overall decision of [`explore_dfs`] or [`explore_dpor`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConcVerdict {
    /// Exhaustively covered all equivalence classes within bounds (zero truncation).
    Proved { schedules: u64, steps: u64 },
    /// At least one branch hit `max_preemptions`, `max_steps`, or `max_schedules`.
    Bounded { schedules: u64, steps: u64 },
    /// Concrete failing schedule found.
    Failed { failure: ConcFailure },
}

#[inline]
fn preemption_at(choices: &[u16], enabled_at: &[Vec<u16>], at: usize, actor: u16) -> u32 {
    if at > 0 && actor != choices[at - 1] && enabled_at[at].contains(&choices[at - 1]) {
        1
    } else {
        0
    }
}

/// Count preemptive switches in `choices` (switches away from an actor still enabled at that step).
#[must_use]
pub fn count_preemptions(choices: &[u16], enabled_at: &[Vec<u16>]) -> u32 {
    let n = choices.len().min(enabled_at.len());
    let mut total = 0u32;
    for i in 0..n {
        total += preemption_at(choices, enabled_at, i, choices[i]);
    }
    total
}

fn branch(choices: &[u16], at: usize, actor: u16) -> Vec<u16> {
    let mut out = Vec::with_capacity(at + 1);
    out.extend_from_slice(&choices[..at]);
    out.push(actor);
    out
}

fn failure_of(tag: &str, message: &str, res: &ConcRunResult) -> ConcFailure {
    ConcFailure {
        tag: tag.to_owned(),
        message: message.to_owned(),
        choices: res.choices.clone(),
        events: res.events.clone(),
        preemptions: count_preemptions(&res.choices, &res.enabled_at),
    }
}

fn failure_in(res: &ConcRunResult) -> Option<ConcFailure> {
    match &res.end {
        ConcRunEnd::Failed { tag, message } => Some(failure_of(tag, message, res)),
        ConcRunEnd::Ok | ConcRunEnd::StepLimit => None,
    }
}

fn run_lengths_match(res: &ConcRunResult) -> bool {
    let n = res.choices.len();
    res.events.len() == n && res.enabled_at.len() == n
}

fn contract_breach(cfg: ConcConfig, prefix: &[u16], res: &ConcRunResult) -> Option<String> {
    let n = res.choices.len();
    if !run_lengths_match(res) {
        return Some(format!(
            "{n} choices came with {} events and {} enabled sets",
            res.events.len(),
            res.enabled_at.len()
        ));
    }
    if n < prefix.len() {
        return Some(format!(
            "the run stopped after {n} of {} prefix steps",
            prefix.len()
        ));
    }
    for i in 0..n {
        let c = res.choices[i];
        if i < prefix.len() && c != prefix[i] {
            return Some(format!(
                "step {i} ran actor {c}, but the prefix asked for {}",
                prefix[i]
            ));
        }
        if c >= cfg.max_actors {
            return Some(format!(
                "step {i} ran actor {c}, but max_actors is {}",
                cfg.max_actors
            ));
        }
        if res.events[i].actor != c {
            return Some(format!(
                "step {i} ran actor {c}, but its event names {}",
                res.events[i].actor
            ));
        }
        if !res.enabled_at[i].contains(&c) {
            return Some(format!("step {i} ran actor {c}, which was not enabled"));
        }
        for &actor in &res.enabled_at[i] {
            if actor >= cfg.max_actors {
                return Some(format!(
                    "step {i} could run actor {actor}, but max_actors is {}",
                    cfg.max_actors
                ));
            }
        }
    }
    for ev in &res.pending {
        if ev.actor >= cfg.max_actors {
            return Some(format!(
                "pending event names actor {}, but max_actors is {}",
                ev.actor, cfg.max_actors
            ));
        }
    }
    None
}

#[derive(Default)]
struct Tally {
    schedules: u64,
    steps: u64,
    truncated: bool,
}

fn steps_within(cfg: ConcConfig, res: &ConcRunResult) -> usize {
    let mut used = 0u32;
    for i in 0..res.choices.len() {
        used += preemption_at(&res.choices, &res.enabled_at, i, res.choices[i]);
        if i >= cfg.max_steps || used > cfg.max_preemptions {
            return i;
        }
    }
    res.choices.len()
}

impl Tally {
    fn admit(
        &mut self,
        cfg: ConcConfig,
        prefix: &[u16],
        res: &ConcRunResult,
    ) -> Option<ConcFailure> {
        self.schedules += 1;
        self.steps += res.choices.len() as u64;
        if let Some(why) = contract_breach(cfg, prefix, res) {
            return Some(failure_of(HARNESS_TAG, &why, res));
        }
        if res.end == ConcRunEnd::StepLimit || steps_within(cfg, res) < res.choices.len() {
            self.truncated = true;
            return None;
        }
        failure_in(res)
    }

    fn finished(&self) -> ConcVerdict {
        if self.truncated {
            self.stopped()
        } else {
            ConcVerdict::Proved {
                schedules: self.schedules,
                steps: self.steps,
            }
        }
    }

    fn stopped(&self) -> ConcVerdict {
        ConcVerdict::Bounded {
            schedules: self.schedules,
            steps: self.steps,
        }
    }
}

/// Brute-force DFS concurrency reference explorer (replays every schedule within `config`).
pub fn explore_dfs(
    config: ConcConfig,
    mut run: impl FnMut(&[u16]) -> ConcRunResult,
) -> ConcVerdict {
    let mut tally = Tally::default();
    let mut pending: Vec<Vec<u16>> = vec![Vec::new()];
    while tally.schedules < config.max_schedules {
        let Some(prefix) = pending.pop() else {
            return tally.finished();
        };
        let res = run(&prefix);
        if let Some(failure) = tally.admit(config, &prefix, &res) {
            return ConcVerdict::Failed { failure };
        }
        let fresh = prefix.len();
        let mut used = 0u32;
        for i in 0..res.choices.len().min(config.max_steps) {
            for &actor in &res.enabled_at[i] {
                if i >= fresh && actor != res.choices[i] {
                    if used + preemption_at(&res.choices, &res.enabled_at, i, actor)
                        > config.max_preemptions
                    {
                        tally.truncated = true;
                    } else {
                        pending.push(branch(&res.choices, i, actor));
                    }
                }
            }
            used += preemption_at(&res.choices, &res.enabled_at, i, res.choices[i]);
        }
    }
    if pending.is_empty() {
        tally.finished()
    } else {
        tally.stopped()
    }
}

// ── DPOR with sleep sets ───────────────────────────────────────────────────────────────────────

struct DporFrame {
    prefix: Vec<u16>,
    enabled: Vec<u16>,
    backtrack: Vec<u16>,
    sleep: Vec<ConcEvent>,
    open: Option<ConcEvent>,
    preemptions_used: u32,
    prev_actor: u16,
    has_prev: bool,
}

impl DporFrame {
    fn root(enabled: &[u16]) -> Self {
        Self {
            prefix: Vec::new(),
            enabled: enabled.to_vec(),
            backtrack: Vec::new(),
            sleep: Vec::new(),
            open: None,
            preemptions_used: 0,
            prev_actor: 0,
            has_prev: false,
        }
    }

    fn child(&self, step: ConcEvent, enabled: &[u16]) -> Self {
        let sleep: Vec<ConcEvent> = self
            .sleep
            .iter()
            .copied()
            .filter(|&e| e.actor != step.actor && enabled.contains(&e.actor) && !step.conflicts(e))
            .collect();
        Self {
            prefix: branch(&self.prefix, self.prefix.len(), step.actor),
            enabled: enabled.to_vec(),
            backtrack: Vec::new(),
            sleep,
            open: None,
            preemptions_used: self.preemptions_with(step.actor),
            prev_actor: step.actor,
            has_prev: true,
        }
    }

    fn preemptions_with(&self, actor: u16) -> u32 {
        let preempts =
            self.has_prev && actor != self.prev_actor && self.enabled.contains(&self.prev_actor);
        self.preemptions_used + u32::from(preempts)
    }

    fn asleep(&self, actor: u16) -> bool {
        self.sleep.iter().any(|e| e.actor == actor)
    }

    fn awake(&self) -> Vec<u16> {
        self.enabled
            .iter()
            .copied()
            .filter(|&a| !self.asleep(a))
            .collect()
    }

    fn request(&mut self, tally: &mut Tally, max_preemptions: u32, starts: &[u16]) {
        if starts.iter().any(|a| self.backtrack.contains(a)) {
            return;
        }
        let mut over = false;
        for &actor in starts {
            if self.asleep(actor) {
                continue;
            }
            if self.preemptions_with(actor) <= max_preemptions {
                self.backtrack.push(actor);
                return;
            }
            over = true;
        }
        if over {
            tally.truncated = true;
        }
        if !starts.is_empty() {
            return;
        }
        for actor in self.awake() {
            if self.backtrack.contains(&actor) {
                continue;
            }
            if self.preemptions_with(actor) <= max_preemptions {
                self.backtrack.push(actor);
            } else {
                tally.truncated = true;
            }
        }
    }

    fn advance(&mut self) -> Option<Vec<u16>> {
        if let Some(step) = self.open.take() {
            self.sleep.push(step);
        }
        for &actor in &self.backtrack {
            if !self.asleep(actor) {
                return Some(branch(&self.prefix, self.prefix.len(), actor));
            }
        }
        None
    }
}

fn descend(
    stack: &mut Vec<DporFrame>,
    tally: &mut Tally,
    cfg: ConcConfig,
    res: &ConcRunResult,
) -> usize {
    let fresh = stack.len();
    if fresh > 0 {
        stack[fresh - 1].open = Some(res.events[fresh - 1]);
    }
    let last = res.choices.len().min(cfg.max_steps);
    for i in fresh..last {
        let mut frame = if i == 0 {
            DporFrame::root(&res.enabled_at[0])
        } else {
            stack[i - 1].child(res.events[i - 1], &res.enabled_at[i])
        };
        if frame.asleep(res.choices[i])
            || frame.preemptions_with(res.choices[i]) > cfg.max_preemptions
        {
            let awake = frame.awake();
            frame.request(tally, cfg.max_preemptions, &awake);
            stack.push(frame);
            return i;
        }
        frame.backtrack.push(res.choices[i]);
        frame.open = Some(res.events[i]);
        stack.push(frame);
    }
    last
}

fn join_max(into: &mut [u32], other: &[u32]) {
    for (dst, &src) in into.iter_mut().zip(other.iter()) {
        if src > *dst {
            *dst = src;
        }
    }
}

fn last_step(choices: &[u16], actor: u16, upto: usize) -> Option<usize> {
    (0..upto).rev().find(|&k| choices[k] == actor)
}

fn clock_before(
    clocks: &[Vec<u32>],
    choices: &[u16],
    width: usize,
    actor: u16,
    i: usize,
) -> Vec<u32> {
    match last_step(choices, actor, i) {
        Some(j) => clocks[j].clone(),
        None => vec![0u32; width],
    }
}

fn clock_of(clocks: &[Vec<u32>], res: &ConcRunResult, width: usize, i: usize) -> Vec<u32> {
    let mut clock = clock_before(clocks, &res.choices, width, res.choices[i], i);
    for (j, clk) in clocks.iter().enumerate().take(i) {
        if res.events[j].conflicts(res.events[i]) {
            join_max(&mut clock, clk);
        }
    }
    clock[res.choices[i] as usize] += 1;
    clock
}

fn leads_to(choices: &[u16], clocks: &[Vec<u32>], a: usize, b: usize) -> bool {
    let who = choices[a] as usize;
    clocks[a][who] <= clocks[b][who]
}

fn reversal_starts(
    enabled: &[u16],
    choices: &[u16],
    clocks: &[Vec<u32>],
    j: usize,
    i: usize,
) -> Vec<u16> {
    let mut kept = Vec::new();
    let mut starts = Vec::new();
    for m in (j + 1)..=i {
        if m < i && leads_to(choices, clocks, j, m) {
            continue;
        }
        let is_first = !kept.iter().any(|&k| leads_to(choices, clocks, k, m));
        if is_first && enabled.contains(&choices[m]) {
            starts.push(choices[m]);
        }
        kept.push(m);
    }
    starts
}

fn request_reversals(
    stack: &mut [DporFrame],
    tally: &mut Tally,
    cfg: ConcConfig,
    res: &ConcRunResult,
    clocks: &[Vec<u32>],
    upto: usize,
    i: usize,
) {
    let mut seen = clock_before(clocks, &res.choices, clocks[i].len(), res.choices[i], i);
    let mut is_next = true;
    for j in (0..i).rev() {
        let rival = res.choices[j] as usize;
        if res.choices[j] == res.choices[i] {
            is_next = false;
        }
        if clocks[j][rival] <= seen[rival] || !res.events[j].conflicts(res.events[i]) {
            continue;
        }
        if j < upto {
            let starts = reversal_starts(&stack[j].enabled, &res.choices, clocks, j, i);
            stack[j].request(tally, cfg.max_preemptions, &starts);
        }
        let could_run = res.enabled_at[j].contains(&res.choices[i]);
        if is_next && could_run {
            join_max(&mut seen, &clocks[j]);
        }
    }
}

fn request_disabled(
    stack: &mut [DporFrame],
    tally: &mut Tally,
    cfg: ConcConfig,
    res: &ConcRunResult,
    fresh: usize,
    upto: usize,
) {
    for (j, frame) in stack.iter_mut().enumerate().take(upto).skip(fresh) {
        for &actor in &res.enabled_at[j] {
            let survives = j + 1 < res.enabled_at.len() && res.enabled_at[j + 1].contains(&actor);
            if actor != res.choices[j] && !survives {
                frame.request(tally, cfg.max_preemptions, &[actor]);
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal DPOR reversal scanner for blocked pending events"
)]
fn request_pending_reversal(
    stack: &mut [DporFrame],
    tally: &mut Tally,
    cfg: ConcConfig,
    res: &ConcRunResult,
    clocks: &[Vec<u32>],
    upto: usize,
    clock_len: usize,
    ev: ConcEvent,
) {
    if upto == 0 || clock_len == 0 {
        return;
    }
    let last_own = last_step(&res.choices, ev.actor, clock_len);
    let mut seen = clock_before(clocks, &res.choices, clocks[0].len(), ev.actor, clock_len);
    let mut is_next = true;
    for j in (0..clock_len).rev() {
        if res.choices[j] == ev.actor {
            is_next = false;
            continue;
        }
        let rival = res.choices[j] as usize;
        if clocks[j][rival] <= seen[rival] || !res.events[j].conflicts(ev) {
            continue;
        }
        let could_run = res.enabled_at[j].contains(&ev.actor);
        if j < upto {
            let starts = if let Some(own) = last_own.filter(|&own| j < own) {
                reversal_starts(&stack[j].enabled, &res.choices, clocks, j, own)
            } else if could_run {
                vec![ev.actor]
            } else {
                Vec::new()
            };
            stack[j].request(tally, cfg.max_preemptions, &starts);
        }
        if is_next && could_run {
            join_max(&mut seen, &clocks[j]);
        }
    }
}

fn plan_reversals(
    stack: &mut [DporFrame],
    tally: &mut Tally,
    cfg: ConcConfig,
    res: &ConcRunResult,
    fresh: usize,
    upto: usize,
) {
    let width = res
        .choices
        .iter()
        .copied()
        .map(|c| c as usize + 1)
        .max()
        .unwrap_or(0);
    let clock_len = steps_within(cfg, res);
    let mut clocks: Vec<Vec<u32>> = Vec::with_capacity(clock_len);
    for i in 0..clock_len {
        let clock = clock_of(&clocks, res, width, i);
        clocks.push(clock);
        if i >= fresh {
            request_reversals(stack, tally, cfg, res, &clocks, upto, i);
        }
    }
    if clock_len < res.choices.len() || res.end == ConcRunEnd::StepLimit {
        return;
    }
    for &ev in &res.pending {
        request_pending_reversal(stack, tally, cfg, res, &clocks, upto, clock_len, ev);
    }
}

fn next_prefix(stack: &mut Vec<DporFrame>) -> Option<Vec<u16>> {
    while let Some(top) = stack.last_mut() {
        if let Some(prefix) = top.advance() {
            return Some(prefix);
        }
        stack.pop();
    }
    None
}

/// Dynamic Partial-Order Reduction (DPOR) concurrency explorer with sleep sets.
///
/// Explores at least one schedule per Mazurkiewicz equivalence class (reversing every conflicting
/// happens-before race, disabled-actor race, and pending-event race).
pub fn explore_dpor(
    config: ConcConfig,
    mut run: impl FnMut(&[u16]) -> ConcRunResult,
) -> ConcVerdict {
    let mut tally = Tally::default();
    let mut stack: Vec<DporFrame> = Vec::new();
    let mut prefix: Vec<u16> = Vec::new();
    while tally.schedules < config.max_schedules {
        let res = run(&prefix);
        if let Some(failure) = tally.admit(config, &prefix, &res) {
            return ConcVerdict::Failed { failure };
        }
        let fresh = stack.len().saturating_sub(1);
        let upto = descend(&mut stack, &mut tally, config, &res);
        request_disabled(&mut stack, &mut tally, config, &res, fresh, upto);
        plan_reversals(&mut stack, &mut tally, config, &res, fresh, upto);
        let Some(next) = next_prefix(&mut stack) else {
            return tally.finished();
        };
        prefix = next;
    }
    tally.stopped()
}

// ── RelayDetector (wake-livelock detection) ────────────────────────────────────────────────────

/// Decision returned by [`RelayDetector::record_wake`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayStatus {
    Ok,
    Cycle {
        a: u16,
        b: u16,
        steps_without_progress: u64,
    },
    WakeStorm {
        wakes: u64,
    },
}

/// Detects wake-relay livelocks: actors repeatedly waking one another while `progress_hash` stays
/// unchanged.
///
/// [`Self::new`] performs no up-front heap allocation; call [`Self::with_capacity`] to pre-reserve
/// the edge list and reusable BFS scratch buffer for strictly zero-allocation steady-state
/// [`Self::record_wake`] calls. Equality compares only logical wake state (ignoring BFS scratch).
#[derive(Clone, Debug)]
pub struct RelayDetector {
    max_wakes: u64,
    wakes: u64,
    progress: u64,
    edges: Vec<(u16, u16)>,
    scratch: Vec<u16>,
}

impl PartialEq for RelayDetector {
    fn eq(&self, other: &Self) -> bool {
        self.max_wakes == other.max_wakes
            && self.wakes == other.wakes
            && self.progress == other.progress
            && self.edges == other.edges
    }
}

impl Eq for RelayDetector {}

impl RelayDetector {
    /// Construct an empty detector without eager heap allocation.
    #[must_use]
    pub fn new(max_wakes_without_progress: u64) -> Self {
        Self {
            max_wakes: max_wakes_without_progress,
            wakes: 0,
            progress: 0,
            edges: Vec::new(),
            scratch: Vec::new(),
        }
    }

    /// Construct with pre-reserved edge and BFS scratch capacity for zero-allocation steady-state
    /// wake tracking.
    #[must_use]
    pub fn with_capacity(max_wakes_without_progress: u64, capacity: usize) -> Self {
        Self {
            max_wakes: max_wakes_without_progress,
            wakes: 0,
            progress: 0,
            edges: Vec::with_capacity(capacity),
            scratch: Vec::with_capacity(capacity),
        }
    }

    /// Update the current progress hash, resetting recorded wake edges whenever it changes.
    /// Zero allocations.
    #[inline]
    pub fn record_progress(&mut self, progress_hash: u64) {
        if progress_hash == self.progress {
            return;
        }
        self.progress = progress_hash;
        self.wakes = 0;
        self.edges.clear();
    }

    /// Record that `waker` woke `wakee` at `progress_hash`, flagging a `WakeStorm` or `Cycle`
    /// when wakes loop without progress. Zero allocations once pre-reserved capacity suffices.
    pub fn record_wake(&mut self, waker: u16, wakee: u16, progress_hash: u64) -> RelayStatus {
        self.record_progress(progress_hash);
        self.wakes += 1;
        if self.wakes > self.max_wakes {
            return RelayStatus::WakeStorm { wakes: self.wakes };
        }
        let edge = (waker, wakee);
        if !self.edges.contains(&edge) {
            self.edges.push(edge);
        }
        if relay_reaches(&self.edges, wakee, waker, &mut self.scratch) {
            RelayStatus::Cycle {
                a: waker,
                b: wakee,
                steps_without_progress: self.wakes,
            }
        } else {
            RelayStatus::Ok
        }
    }
}

fn relay_reaches(edges: &[(u16, u16)], start: u16, goal: u16, reached: &mut Vec<u16>) -> bool {
    reached.clear();
    reached.push(start);
    let mut at = 0usize;
    while at < reached.len() {
        let cur = reached[at];
        if cur == goal {
            return true;
        }
        for &(waker, wakee) in edges {
            if waker == cur && !reached.contains(&wakee) {
                reached.push(wakee);
            }
        }
        at += 1;
    }
    false
}

// ── WeakMem (view-based operational weak memory model) ─────────────────────────────────────────

#[inline]
const fn ordering_acquires(ord: Ordering) -> bool {
    matches!(ord, Ordering::Acquire | Ordering::AcqRel | Ordering::SeqCst)
}

#[inline]
const fn ordering_releases(ord: Ordering) -> bool {
    matches!(ord, Ordering::Release | Ordering::AcqRel | Ordering::SeqCst)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct WeakWrite {
    value: u64,
    rel_view: Vec<u32>,
}

/// View-based operational weak memory model supporting Relaxed, Acquire/Release, and SeqCst
/// visibility and fences for small finite-state protocols (up to 8 actors × 8 addresses).
///
/// # Model Scope & Limitations
///
/// - Operational model sound for DRF-SC, store buffering (SB), and release/acquire message
///   passing (MP). Loads only see writes that already executed, so load buffering and
///   out-of-thin-air outcomes are outside this model.
/// - **Not C++11/RC11 or LLVM memory model:** all `SeqCst` operations synchronize through one
///   global `sc_view` (ordering accesses across distinct addresses more strongly than C++11), and
///   fences do not turn later relaxed stores into releases.
/// - [`Self::rmw_sc`] joins and publishes the global `sc_view` like a full [`Self::fence_sc`],
///   which is stronger than RC11/LLVM (where `exchange(SeqCst)` followed by `load(Relaxed)` in SB
///   may still observe `(0, 0)`).
/// - Histories are append-only and never shrink; keep models to a bounded number of writes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WeakMem {
    hist: Vec<Vec<WeakWrite>>,
    view: Vec<Vec<u32>>,
    sc_view: Vec<u32>,
}

impl WeakMem {
    /// Construct a zeroed memory of `num_addrs` addresses shared by `num_actors` actors (capped at
    /// `<= 8` each).
    #[must_use]
    pub fn new(num_actors: u16, num_addrs: u16) -> Self {
        assert!(
            num_actors <= 8 && num_addrs <= 8,
            "WeakMem supports at most 8 actors and 8 addrs"
        );
        let addrs = num_addrs as usize;
        let hist = (0..addrs)
            .map(|_| {
                vec![WeakWrite {
                    value: 0,
                    rel_view: Vec::new(),
                }]
            })
            .collect();
        let view = (0..num_actors as usize)
            .map(|_| vec![0u32; addrs])
            .collect();
        Self {
            hist,
            view,
            sc_view: vec![0u32; addrs],
        }
    }

    /// Append a write of `val` to `addr` by `actor` with memory ordering `ord`.
    pub fn write(&mut self, actor: u16, addr: u16, val: u64, ord: Ordering) {
        let who = actor as usize;
        let at = addr as usize;
        self.view[who][at] = self.hist[at].len() as u32;
        let rel_view = if ordering_releases(ord) {
            self.view[who].clone()
        } else {
            Vec::new()
        };
        self.hist[at].push(WeakWrite {
            value: val,
            rel_view,
        });
        if ord == Ordering::SeqCst {
            join_max(&mut self.sc_view, &self.view[who]);
        }
    }

    /// Execute a `SeqCst` fence for `actor` (acquires and publishes the global `sc_view`).
    pub fn fence_sc(&mut self, actor: u16) {
        let who = actor as usize;
        join_max(&mut self.view[who], &self.sc_view);
        join_max(&mut self.sc_view, &self.view[who]);
    }

    /// Return all write versions of `addr` visible to `actor` under `ord` (oldest first, nonempty).
    #[must_use]
    pub fn read_versions(&self, actor: u16, addr: u16, ord: Ordering) -> Vec<u32> {
        let at = addr as usize;
        let own = self.view[actor as usize][at];
        let oldest = if ord == Ordering::SeqCst {
            own.max(self.sc_view[at])
        } else {
            own
        };
        (oldest..self.hist[at].len() as u32).collect()
    }

    /// Read version `ver` (chosen from [`Self::read_versions`]) of `addr` as `actor`.
    pub fn apply_read(&mut self, actor: u16, addr: u16, ver: u32, ord: Ordering) -> u64 {
        let who = actor as usize;
        let at = addr as usize;
        let slot = ver as usize;
        if ord == Ordering::SeqCst {
            join_max(&mut self.view[who], &self.sc_view);
        }
        if ordering_acquires(ord) {
            let rv = self.hist[at][slot].rel_view.clone();
            join_max(&mut self.view[who], &rv);
        }
        self.view[who][at] = self.view[who][at].max(ver);
        self.hist[at][slot].value
    }

    /// Sequentially consistent read-modify-write replacing the latest value at `addr` with
    /// `new_val` and returning the previous value.
    pub fn rmw_sc(&mut self, actor: u16, addr: u16, new_val: u64) -> u64 {
        let latest = (self.hist[addr as usize].len() - 1) as u32;
        let old = self.apply_read(actor, addr, latest, Ordering::SeqCst);
        self.write(actor, addr, new_val, Ordering::SeqCst);
        old
    }
}

// ── Schedule shrinking & reporting ─────────────────────────────────────────────────────────────

fn rejoin(choices: &[u16], at: usize) -> Vec<u16> {
    let stay = choices[at - 1];
    let mut start = at;
    while start < choices.len() && choices[start] != stay {
        start += 1;
    }
    let mut stop = start;
    while stop < choices.len() && choices[stop] == stay {
        stop += 1;
    }
    let mut out = Vec::with_capacity(choices.len());
    out.extend_from_slice(&choices[..at]);
    out.extend_from_slice(&choices[start..stop]);
    out.extend_from_slice(&choices[at..start]);
    out.extend_from_slice(&choices[stop..]);
    out
}

/// Minimize a failing concurrent schedule: first fewest preemptions, then fewest steps, locked to
/// `failure.tag`.
#[must_use]
pub fn shrink_choices(
    failure: &ConcFailure,
    mut run: impl FnMut(&[u16]) -> ConcRunResult,
) -> ConcFailure {
    let first = run(&failure.choices);
    if !run_lengths_match(&first) {
        return failure.clone();
    }
    let Some(mut best) = failure_in(&first).filter(|f| f.tag == failure.tag) else {
        return failure.clone();
    };
    let mut enabled_at = first.enabled_at;
    let mut replays = 1u64;

    let mut attempt = |cand: &[u16],
                       best: &mut ConcFailure,
                       enabled_at: &mut Vec<Vec<u16>>,
                       replays: &mut u64|
     -> bool {
        if *replays >= SHRINK_REPLAYS {
            return false;
        }
        *replays += 1;
        let res = run(cand);
        if !run_lengths_match(&res) {
            return false;
        }
        let Some(found) = failure_in(&res) else {
            return false;
        };
        if found.tag != best.tag {
            return false;
        }
        let simpler = found.preemptions < best.preemptions
            || (found.preemptions == best.preemptions && found.choices.len() < best.choices.len());
        if simpler {
            *best = found;
            *enabled_at = res.enabled_at;
        }
        simpler
    };

    loop {
        let mut improved = false;
        // Pass 1: drop preemptions.
        for i in 1..best.choices.len() {
            if preemption_at(&best.choices, &enabled_at, i, best.choices[i]) == 0 {
                continue;
            }
            let prev = best.choices[i - 1];
            let trimmed = branch(&best.choices, i, prev);
            let mut replaced = branch(&best.choices, i, prev);
            replaced.extend_from_slice(&best.choices[i + 1..]);
            let joined = rejoin(&best.choices, i);
            if attempt(&replaced, &mut best, &mut enabled_at, &mut replays)
                || attempt(&trimmed, &mut best, &mut enabled_at, &mut replays)
                || attempt(&joined, &mut best, &mut enabled_at, &mut replays)
            {
                improved = true;
                break;
            }
        }
        if improved {
            continue;
        }
        // Pass 2: trim suffix to shortest prefix that still fails.
        for keep in 0..best.choices.len() {
            let kept = best.choices[..keep].to_vec();
            if attempt(&kept, &mut best, &mut enabled_at, &mut replays) {
                improved = true;
                break;
            }
        }
        if !improved {
            break;
        }
    }
    best
}

/// Format a [`ConcFailure`] as a human-readable header + step table.
#[must_use]
pub fn format_conc_failure(f: &ConcFailure) -> String {
    let mut out = format!(
        "FAIL {}: {} (preemptions={}, steps={})\n",
        f.tag,
        f.message,
        f.preemptions,
        f.events.len()
    );
    out.push_str(&format!(
        "{:>5}{:>7}{:>21}{:>8}{:>11}{:>21}\n",
        "step", "actor", "obj", "access", "site", "value"
    ));
    for (i, e) in f.events.iter().enumerate() {
        out.push_str(&format!(
            "{i:>5}{:>7}{:>21}{:>8}{:>11}{:>21}\n",
            e.actor,
            e.obj,
            format!("{}", e.access),
            e.site,
            e.value
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two-actor non-atomic increment harness: actor 0 and actor 1 each read `x` then write `x+1`.
    fn racy_counter_harness(prefix: &[u16], with_bug: bool) -> ConcRunResult {
        let mut pc = [0u8; 2];
        let mut reg = [0u64; 2];
        let mut shared_x = 0u64;
        let mut choices = Vec::new();
        let mut events = Vec::new();
        let mut enabled_at = Vec::new();
        let mut last_actor = 0u16;

        for step in 0..16usize {
            let mut en = Vec::new();
            for a in 0..2u16 {
                if pc[a as usize] < 2 {
                    en.push(a);
                }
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
            let ai = actor as usize;
            let ev = if pc[ai] == 0 {
                reg[ai] = shared_x;
                pc[ai] = 1;
                ConcEvent {
                    actor,
                    obj: 1,
                    access: ConcAccess::Read,
                    site: 1,
                    value: reg[ai],
                    progress: 0,
                }
            } else {
                shared_x = if with_bug { reg[ai] + 1 } else { shared_x + 1 };
                pc[ai] = 2;
                ConcEvent {
                    actor,
                    obj: 1,
                    access: ConcAccess::Write,
                    site: 2,
                    value: shared_x,
                    progress: shared_x,
                }
            };
            events.push(ev);
        }

        let end = if shared_x != 2 {
            ConcRunEnd::Failed {
                tag: "lost_update".to_owned(),
                message: format!("expected 2, got {shared_x}"),
            }
        } else {
            ConcRunEnd::Ok
        };
        ConcRunResult {
            events,
            choices,
            enabled_at,
            end,
            pending: Vec::new(),
        }
    }

    #[test]
    fn dpor_matches_dfs_and_reduces_independent_interleavings() {
        let cfg = ConcConfig {
            max_actors: 4,
            max_preemptions: 4,
            max_schedules: 500,
            max_steps: 32,
        };
        // Both DFS and DPOR find the lost-update race!
        let dfs_bug = explore_dfs(cfg, |p| racy_counter_harness(p, true));
        let dpor_bug = explore_dpor(cfg, |p| racy_counter_harness(p, true));
        assert!(matches!(dfs_bug, ConcVerdict::Failed { .. }));
        let ConcVerdict::Failed { failure } = dpor_bug else {
            panic!("DPOR must find lost update");
        };
        assert_eq!(failure.tag, "lost_update");
        let shrunk = shrink_choices(&failure, |p| racy_counter_harness(p, true));
        assert_eq!(shrunk.preemptions, 1);
        assert!(format_conc_failure(&shrunk).contains("lost_update"));

        // Safe atomic increment: both prove, and on independent actors DPOR runs strictly fewer
        // schedules than brute-force DFS!
        let dfs_ok = explore_dfs(cfg, |p| racy_counter_harness(p, false));
        let dpor_ok = explore_dpor(cfg, |p| racy_counter_harness(p, false));
        assert!(matches!(dfs_ok, ConcVerdict::Proved { .. }));
        assert!(matches!(dpor_ok, ConcVerdict::Proved { .. }));

        // 3 independent actors (distinct objects 1, 2, 3, 2 steps each): DFS visits 90 schedules,
        // DPOR proves in 1 schedule!
        let indep_run = |prefix: &[u16]| -> ConcRunResult {
            let mut pc = [0u8; 3];
            let mut choices = Vec::new();
            let mut events = Vec::new();
            let mut enabled_at = Vec::new();
            let mut last = 0u16;
            for step in 0..10usize {
                let en: Vec<u16> = (0..3u16).filter(|&a| pc[a as usize] < 2).collect();
                if en.is_empty() {
                    break;
                }
                let actor = prefix
                    .get(step)
                    .copied()
                    .filter(|a| en.contains(a))
                    .unwrap_or_else(|| if en.contains(&last) { last } else { en[0] });
                last = actor;
                enabled_at.push(en);
                choices.push(actor);
                pc[actor as usize] += 1;
                events.push(ConcEvent {
                    actor,
                    obj: u64::from(actor) + 1,
                    access: ConcAccess::Write,
                    site: u32::from(pc[actor as usize]),
                    value: 1,
                    progress: step as u64,
                });
            }
            ConcRunResult {
                events,
                choices,
                enabled_at,
                end: ConcRunEnd::Ok,
                pending: Vec::new(),
            }
        };
        let ConcVerdict::Proved {
            schedules: dfs_s, ..
        } = explore_dfs(cfg, indep_run)
        else {
            panic!("DFS should prove independent harness");
        };
        let ConcVerdict::Proved {
            schedules: dpor_s, ..
        } = explore_dpor(cfg, indep_run)
        else {
            panic!("DPOR should prove independent harness");
        };
        assert_eq!(dpor_s, 1);
        assert!(
            dpor_s < dfs_s,
            "DPOR ({dpor_s}) must reduce schedules below DFS ({dfs_s})"
        );
    }

    #[test]
    fn dpor_soundness_covers_indirect_reversals_sleep_wakeup_disabled_pending_and_bounds() {
        let unbounded = ConcConfig {
            max_actors: 4,
            max_preemptions: 8,
            max_schedules: 2000,
            max_steps: 32,
        };

        // 1. Preemption bound truncation MUST report Bounded (never Proved) when a race reversal
        //    requires more preemptions than allowed.
        let zero_preempt = ConcConfig {
            max_actors: 4,
            max_preemptions: 0,
            max_schedules: 500,
            max_steps: 32,
        };
        assert!(matches!(
            explore_dpor(zero_preempt, |p| racy_counter_harness(p, false)),
            ConcVerdict::Bounded { .. }
        ));

        // 2. True indirect 3-actor `reversal_starts` soundness test:
        //    Default trace (`enabled = [0, 2, 1]`):
        //      step 0 (j=0): Actor 0 writes X=1 (obj=1)
        //      step 1 (m=1): Actor 2 writes Y=1 (obj=2)
        //      step 2 (m=2): Actor 1 reads Y==1 (obj=2 -> establishes happens-before 1 -> 2)
        //      step 3 (i=3): Actor 1 reads X (obj=1 -> races with j=0, fails iff X==0)
        //    If Actor 1 runs BEFORE Actor 2 sets Y=1, Actor 1 performs an unrelated Read(obj=99)
        //    and exits with NO conflict against Actor 0 or Actor 2!
        //    Because Actor 1 IS enabled at step 0, a broken `reversal_starts` that only tries
        //    `choices[i]` (Actor 1) returns non-empty `[1]` (no fallback to all enabled actors),
        //    takes the harmless obj=99 branch, sees zero further races, and falsely returns Proved!
        //    Correct `reversal_starts` finds the minimal predecessor `m=1` (Actor 2) and hits
        //    `2 -> 1(Y==1) -> 1(X==0)` on schedule 2!
        let indirect_run = |prefix: &[u16]| -> ConcRunResult {
            let mut x = 0u64;
            let mut y = 0u64;
            let mut a0_done = false;
            let mut a2_done = false;
            let mut a1_pc = 0u8; // 0: start, 1: saw Y==1 ready to read X, 2: done
            let mut saw_zero = false;
            let mut choices = Vec::new();
            let mut events = Vec::new();
            let mut enabled_at = Vec::new();
            let mut last = 0u16;
            for step in 0..8usize {
                let mut en = Vec::new();
                if !a0_done {
                    en.push(0);
                }
                if !a2_done {
                    en.push(2);
                }
                if a1_pc < 2 {
                    en.push(1);
                }
                if en.is_empty() {
                    break;
                }
                let actor = prefix
                    .get(step)
                    .copied()
                    .filter(|a| en.contains(a))
                    .unwrap_or_else(|| if en.contains(&last) { last } else { en[0] });
                last = actor;
                enabled_at.push(en);
                choices.push(actor);
                let ev = match actor {
                    0 => {
                        a0_done = true;
                        x = 1;
                        ConcEvent {
                            actor: 0,
                            obj: 1,
                            access: ConcAccess::Write,
                            site: 1,
                            value: 1,
                            progress: 1,
                        }
                    }
                    2 => {
                        a2_done = true;
                        y = 1;
                        ConcEvent {
                            actor: 2,
                            obj: 2,
                            access: ConcAccess::Write,
                            site: 2,
                            value: 1,
                            progress: 2,
                        }
                    }
                    _ => {
                        if a1_pc == 0 {
                            if y == 1 {
                                a1_pc = 1;
                                ConcEvent {
                                    actor: 1,
                                    obj: 2,
                                    access: ConcAccess::Read,
                                    site: 3,
                                    value: 1,
                                    progress: 3,
                                }
                            } else {
                                // Independent obj=99 read when Y==0: does NOT conflict with 0 or 2!
                                a1_pc = 2;
                                ConcEvent {
                                    actor: 1,
                                    obj: 99,
                                    access: ConcAccess::Read,
                                    site: 4,
                                    value: 0,
                                    progress: 4,
                                }
                            }
                        } else {
                            a1_pc = 2;
                            if x == 0 {
                                saw_zero = true;
                            }
                            ConcEvent {
                                actor: 1,
                                obj: 1,
                                access: ConcAccess::Read,
                                site: 5,
                                value: x,
                                progress: 5,
                            }
                        }
                    }
                };
                events.push(ev);
            }
            ConcRunResult {
                events,
                choices,
                enabled_at,
                end: if saw_zero {
                    ConcRunEnd::Failed {
                        tag: "indirect_race".to_owned(),
                        message: "actor 1 saw x == 0 after actor 2 set y == 1".to_owned(),
                    }
                } else {
                    ConcRunEnd::Ok
                },
                pending: Vec::new(),
            }
        };
        assert!(matches!(
            explore_dpor(unbounded, indirect_run),
            ConcVerdict::Failed {
                failure: ConcFailure { ref tag, .. }
            } if tag == "indirect_race"
        ));

        // 2b. `request_disabled`: Actor 1 is enabled at step 0, Actor 0 runs step 0 (on obj=1) and
        //     cancels Actor 1 (Actor 1 never runs and supplies NO `pending` events!). If Actor 1
        //     runs before Actor 0 it fails — ONLY `request_disabled` finds this!
        let disabled_run = |prefix: &[u16]| -> ConcRunResult {
            let mut cancelled = false;
            let mut a0_done = false;
            let mut a1_ran = false;
            let mut choices = Vec::new();
            let mut events = Vec::new();
            let mut enabled_at = Vec::new();
            let mut last = 0u16;
            for step in 0..4usize {
                let mut en = Vec::new();
                if !a0_done {
                    en.push(0);
                }
                if !a1_ran && !cancelled {
                    en.push(1);
                }
                if en.is_empty() {
                    break;
                }
                let actor = prefix
                    .get(step)
                    .copied()
                    .filter(|a| en.contains(a))
                    .unwrap_or_else(|| if en.contains(&last) { last } else { en[0] });
                last = actor;
                enabled_at.push(en);
                choices.push(actor);
                if actor == 0 {
                    a0_done = true;
                    cancelled = true;
                    events.push(ConcEvent {
                        actor: 0,
                        obj: 1,
                        access: ConcAccess::Write,
                        site: 1,
                        value: 1,
                        progress: 1,
                    });
                } else {
                    a1_ran = true;
                    events.push(ConcEvent {
                        actor: 1,
                        obj: 1,
                        access: ConcAccess::Read,
                        site: 2,
                        value: 0,
                        progress: 2,
                    });
                }
            }
            ConcRunResult {
                events,
                choices,
                enabled_at,
                end: if a1_ran {
                    ConcRunEnd::Failed {
                        tag: "disabled_race".to_owned(),
                        message: "actor 1 ran before cancel".to_owned(),
                    }
                } else {
                    ConcRunEnd::Ok
                },
                pending: Vec::new(),
            }
        };
        assert!(matches!(
            explore_dpor(unbounded, disabled_run),
            ConcVerdict::Failed {
                failure: ConcFailure { ref tag, .. }
            } if tag == "disabled_race"
        ));

        // 3. Sleep-set wakeup after conflict:
        //    Actor 0: Write(X=1)
        //    Actor 1: Write(Y=1) then Write(X=2)
        //    Actor 2: Read(X) -> FAILS iff X==2 (requires 0 -> 1(Y) -> 1(X=2) -> 2, or 1 -> 2)!
        //    Notice when actor 2 is put to sleep at root (after 2 ran Read(X=0)), actor 1's
        //    Write(X=2) conflicts with sleeping 2:Read(X) and MUST wake actor 2!
        let sleep_wake_run = |prefix: &[u16]| -> ConcRunResult {
            let mut x = 0u64;
            let mut pc = [0u8; 3];
            let mut saw_two = false;
            let mut choices = Vec::new();
            let mut events = Vec::new();
            let mut enabled_at = Vec::new();
            let mut last = 2u16; // default starts with actor 2 so 2 goes to sleep at root!
            for step in 0..8usize {
                let mut en = Vec::new();
                if pc[0] < 1 {
                    en.push(0);
                }
                if pc[1] < 2 {
                    en.push(1);
                }
                if pc[2] < 1 {
                    en.push(2);
                }
                if en.is_empty() {
                    break;
                }
                let actor = prefix
                    .get(step)
                    .copied()
                    .filter(|a| en.contains(a))
                    .unwrap_or_else(|| if en.contains(&last) { last } else { en[0] });
                last = actor;
                enabled_at.push(en);
                choices.push(actor);
                let ev = match actor {
                    0 => {
                        pc[0] = 1;
                        x = 1;
                        ConcEvent {
                            actor: 0,
                            obj: 1,
                            access: ConcAccess::Write,
                            site: 1,
                            value: 1,
                            progress: 1,
                        }
                    }
                    1 if pc[1] == 0 => {
                        pc[1] = 1;
                        ConcEvent {
                            actor: 1,
                            obj: 2,
                            access: ConcAccess::Write,
                            site: 2,
                            value: 1,
                            progress: 2,
                        }
                    }
                    1 => {
                        pc[1] = 2;
                        x = 2;
                        ConcEvent {
                            actor: 1,
                            obj: 1,
                            access: ConcAccess::Write,
                            site: 3,
                            value: 2,
                            progress: 3,
                        }
                    }
                    _ => {
                        pc[2] = 1;
                        if x == 2 {
                            saw_two = true;
                        }
                        ConcEvent {
                            actor: 2,
                            obj: 1,
                            access: ConcAccess::Read,
                            site: 4,
                            value: x,
                            progress: 4,
                        }
                    }
                };
                events.push(ev);
            }
            ConcRunResult {
                events,
                choices,
                enabled_at,
                end: if saw_two {
                    ConcRunEnd::Failed {
                        tag: "sleep_wake_bug".to_owned(),
                        message: "actor 2 observed x == 2".to_owned(),
                    }
                } else {
                    ConcRunEnd::Ok
                },
                pending: Vec::new(),
            }
        };
        assert!(matches!(
            explore_dpor(unbounded, sleep_wake_run),
            ConcVerdict::Failed {
                failure: ConcFailure { ref tag, .. }
            } if tag == "sleep_wake_bug"
        ));

        // 4. Pure `pending`-event reversal (Actor 1 is NEVER in `enabled_at` during default run!):
        //    Default run: Actor 0 sets aborted=1 (obj=1), Actor 2 sets ready=1 (obj=2).
        //    Actor 1 is enabled iff `ready==1 && !aborted`, so in default run (0 -> 2), Actor 1
        //    NEVER appears in `enabled_at` — ONLY Actor 1's `pending` Read(obj=1) causes DPOR to
        //    reverse Actor 0, running 2 -> 1 -> 0 and hitting the bug!
        let pending_run = |prefix: &[u16]| -> ConcRunResult {
            let mut aborted = false;
            let mut ready = false;
            let mut done = [false; 3];
            let mut choices = Vec::new();
            let mut events = Vec::new();
            let mut enabled_at = Vec::new();
            let mut last = 0u16;
            for step in 0..8usize {
                let mut en = Vec::new();
                if !done[0] {
                    en.push(0);
                }
                if !done[1] && ready && !aborted {
                    en.push(1);
                }
                if !done[2] {
                    en.push(2);
                }
                if en.is_empty() {
                    break;
                }
                let actor = prefix
                    .get(step)
                    .copied()
                    .filter(|a| en.contains(a))
                    .unwrap_or_else(|| if en.contains(&last) { last } else { en[0] });
                last = actor;
                enabled_at.push(en);
                choices.push(actor);
                done[actor as usize] = true;
                match actor {
                    0 => {
                        aborted = true;
                        events.push(ConcEvent {
                            actor: 0,
                            obj: 1,
                            access: ConcAccess::Write,
                            site: 1,
                            value: 1,
                            progress: 1,
                        });
                    }
                    2 => {
                        ready = true;
                        events.push(ConcEvent {
                            actor: 2,
                            obj: 2,
                            access: ConcAccess::Write,
                            site: 2,
                            value: 1,
                            progress: 2,
                        });
                    }
                    _ => {
                        events.push(ConcEvent {
                            actor: 1,
                            obj: 1,
                            access: ConcAccess::Read,
                            site: 3,
                            value: 0,
                            progress: 3,
                        });
                    }
                }
            }
            let pending = if !done[1] {
                vec![ConcEvent {
                    actor: 1,
                    obj: 1,
                    access: ConcAccess::Read,
                    site: 3,
                    value: 0,
                    progress: 0,
                }]
            } else {
                Vec::new()
            };
            ConcRunResult {
                events,
                choices,
                enabled_at,
                end: if done[1] {
                    ConcRunEnd::Failed {
                        tag: "pending_window_hit".to_owned(),
                        message: "actor 1 ran before abort".to_owned(),
                    }
                } else {
                    ConcRunEnd::Ok
                },
                pending,
            }
        };
        assert!(matches!(
            explore_dpor(unbounded, pending_run),
            ConcVerdict::Failed {
                failure: ConcFailure { ref tag, .. }
            } if tag == "pending_window_hit"
        ));

        // 5. Differential DPOR vs DFS sweep over 40 deterministic 2-actor shared-memory programs.
        use crate::tape::Rng;
        let mut rng = Rng::seeded(0xdead_c0de);
        for case in 0..40u64 {
            // Each of 2 actors executes 2 steps over 2 objects (1..=2) with Read/Write.
            let mut ops = [[(1u64, false); 2]; 2];
            for actor_ops in &mut ops {
                for slot in actor_ops.iter_mut() {
                    *slot = (1 + rng.below(2), rng.below(2) == 0);
                }
            }
            let bad_sum = 1 + rng.below(4);
            let run_prog = |prefix: &[u16]| -> ConcRunResult {
                let mut pc = [0usize; 2];
                let mut mem = [0u64; 3];
                let mut reg = [0u64; 2];
                let mut choices = Vec::new();
                let mut events = Vec::new();
                let mut enabled_at = Vec::new();
                let mut last = 0u16;
                for step in 0..8usize {
                    let en: Vec<u16> = (0..2u16).filter(|&a| pc[a as usize] < 2).collect();
                    if en.is_empty() {
                        break;
                    }
                    let actor = prefix
                        .get(step)
                        .copied()
                        .filter(|a| en.contains(a))
                        .unwrap_or_else(|| if en.contains(&last) { last } else { en[0] });
                    last = actor;
                    enabled_at.push(en);
                    choices.push(actor);
                    let ai = actor as usize;
                    let (obj, is_write) = ops[ai][pc[ai]];
                    pc[ai] += 1;
                    let access = if is_write {
                        mem[obj as usize] += 1 + actor as u64;
                        ConcAccess::Write
                    } else {
                        reg[ai] += mem[obj as usize];
                        ConcAccess::Read
                    };
                    events.push(ConcEvent {
                        actor,
                        obj,
                        access,
                        site: pc[ai] as u32,
                        value: mem[obj as usize],
                        progress: step as u64,
                    });
                }
                let end = if reg[0] + reg[1] == bad_sum {
                    ConcRunEnd::Failed {
                        tag: "target_hit".to_owned(),
                        message: "hit target sum".to_owned(),
                    }
                } else {
                    ConcRunEnd::Ok
                };
                ConcRunResult {
                    events,
                    choices,
                    enabled_at,
                    end,
                    pending: Vec::new(),
                }
            };
            let d = explore_dfs(unbounded, run_prog);
            let p = explore_dpor(unbounded, run_prog);
            assert_eq!(
                matches!(d, ConcVerdict::Failed { .. }),
                matches!(p, ConcVerdict::Failed { .. }),
                "DPOR vs DFS verdict mismatch on case {case}: dfs={d:?}, dpor={p:?}"
            );
        }
    }

    #[test]
    fn weak_mem_store_buffering_allows_zero_zero_relaxed_and_forbids_with_seq_cst_fence() {
        // Store Buffering (SB): actor 0 writes addr 0 = 1 then reads addr 1;
        // actor 1 writes addr 1 = 1 then reads addr 0.
        let mut relaxed_zero_zero = false;
        {
            let mut m = WeakMem::new(2, 2);
            m.write(0, 0, 1, Ordering::Relaxed);
            m.write(1, 1, 1, Ordering::Relaxed);
            for v0 in m.read_versions(0, 1, Ordering::Relaxed) {
                for v1 in m.read_versions(1, 0, Ordering::Relaxed) {
                    let mut m2 = m.clone();
                    let r0 = m2.apply_read(0, 1, v0, Ordering::Relaxed);
                    let r1 = m2.apply_read(1, 0, v1, Ordering::Relaxed);
                    if r0 == 0 && r1 == 0 {
                        relaxed_zero_zero = true;
                    }
                }
            }
        }
        assert!(relaxed_zero_zero, "relaxed SB must allow (0, 0)");

        // Adding fence_sc after both writes forbids (0, 0)!
        let mut fenced_zero_zero = false;
        {
            let mut m = WeakMem::new(2, 2);
            m.write(0, 0, 1, Ordering::Relaxed);
            m.fence_sc(0);
            m.write(1, 1, 1, Ordering::Relaxed);
            m.fence_sc(1);
            for v0 in m.read_versions(0, 1, Ordering::Relaxed) {
                for v1 in m.read_versions(1, 0, Ordering::Relaxed) {
                    let mut m2 = m.clone();
                    let r0 = m2.apply_read(0, 1, v0, Ordering::Relaxed);
                    let r1 = m2.apply_read(1, 0, v1, Ordering::Relaxed);
                    if r0 == 0 && r1 == 0 {
                        fenced_zero_zero = true;
                    }
                }
            }
        }
        assert!(!fenced_zero_zero, "SeqCst fences must forbid SB (0, 0)");

        // Message Passing (MP) with Release/Acquire: once actor 1 acquires flag==1, data==0 is
        // no longer visible (release view joined into actor 1's view).
        let mut mp = WeakMem::new(2, 2);
        mp.write(0, 0, 42, Ordering::Relaxed);
        mp.write(0, 1, 1, Ordering::Release);
        let flag_v = *mp.read_versions(1, 1, Ordering::Acquire).last().unwrap();
        assert_eq!(mp.apply_read(1, 1, flag_v, Ordering::Acquire), 1);
        assert_eq!(
            mp.read_versions(1, 0, Ordering::Relaxed),
            vec![1],
            "acquire read must join release view and hide stale data version 0"
        );

        // SeqCst read must observe sc_view published by prior SeqCst write.
        let mut sc = WeakMem::new(2, 1);
        sc.write(0, 0, 99, Ordering::SeqCst);
        assert_eq!(
            sc.read_versions(1, 0, Ordering::SeqCst),
            vec![1],
            "SeqCst read must honor sc_view and never see stale version 0"
        );
    }

    #[test]
    fn shrink_choices_locks_to_original_failure_tag() {
        // Default schedule [0, 0, 1] fails "tag_b" (0 preemptions);
        // [0, 1, 0] fails "tag_a" (2 preemptions). Shrinking "tag_a" MUST NOT adopt "tag_b"!
        let run = |prefix: &[u16]| -> ConcRunResult {
            let mut pc = [0u8; 2];
            let mut choices = Vec::new();
            let mut events = Vec::new();
            let mut enabled_at = Vec::new();
            let mut last = 0u16;
            for step in 0..4usize {
                let mut en = Vec::new();
                if pc[0] < 2 {
                    en.push(0);
                }
                if pc[1] < 1 {
                    en.push(1);
                }
                if en.is_empty() {
                    break;
                }
                let actor = prefix
                    .get(step)
                    .copied()
                    .filter(|a| en.contains(a))
                    .unwrap_or_else(|| if en.contains(&last) { last } else { en[0] });
                last = actor;
                enabled_at.push(en);
                choices.push(actor);
                pc[actor as usize] += 1;
                events.push(ConcEvent {
                    actor,
                    obj: 1,
                    access: ConcAccess::Write,
                    site: 1,
                    value: 0,
                    progress: step as u64,
                });
            }
            let tag = if choices == [0, 1, 0] {
                "tag_a"
            } else {
                "tag_b"
            };
            ConcRunResult {
                events,
                choices,
                enabled_at,
                end: ConcRunEnd::Failed {
                    tag: tag.to_owned(),
                    message: tag.to_owned(),
                },
                pending: Vec::new(),
            }
        };
        let initial = failure_in(&run(&[0, 1, 0])).unwrap();
        assert_eq!(initial.tag, "tag_a");
        let shrunk = shrink_choices(&initial, run);
        assert_eq!(
            shrunk.tag, "tag_a",
            "shrink_choices must never drift to tag_b"
        );
        assert_eq!(shrunk.choices, vec![0, 1, 0]);
    }

    #[test]
    fn relay_detector_catches_wake_cycles_and_resets_on_progress() {
        let mut rd = RelayDetector::new(10);
        assert_eq!(rd.record_wake(0, 1, 100), RelayStatus::Ok);
        assert_eq!(rd.record_wake(1, 2, 100), RelayStatus::Ok);
        // Progress resets accumulated wake cycle cleanly.
        assert_eq!(rd.record_wake(2, 0, 101), RelayStatus::Ok);
        assert_eq!(rd.record_wake(0, 1, 101), RelayStatus::Ok);
        assert!(matches!(
            rd.record_wake(1, 2, 101),
            RelayStatus::Cycle { a: 1, b: 2, .. }
        ));

        // Logical equality must ignore internal BFS scratch state.
        let mut a = RelayDetector::new(10);
        let mut b = RelayDetector::with_capacity(10, 32);
        assert_eq!(a.record_wake(0, 1, 5), RelayStatus::Ok);
        assert_eq!(a.record_wake(1, 2, 5), RelayStatus::Ok);
        a.record_progress(6);
        b.record_progress(6);
        assert_eq!(a, b);
    }

    #[test]
    fn conc_boundary_guards_report_bounded_and_harness_breach() {
        let two_actor_race = |prefix: &[u16]| -> ConcRunResult {
            let mut pc = [0u8; 2];
            let mut choices = Vec::new();
            let mut events = Vec::new();
            let mut enabled_at = Vec::new();
            let mut last = 0u16;
            for step in 0..4usize {
                let mut en = Vec::new();
                if pc[0] < 2 {
                    en.push(0);
                }
                if pc[1] < 1 {
                    en.push(1);
                }
                if en.is_empty() {
                    break;
                }
                let actor = prefix
                    .get(step)
                    .copied()
                    .filter(|a| en.contains(a))
                    .unwrap_or_else(|| if en.contains(&last) { last } else { en[0] });
                last = actor;
                enabled_at.push(en);
                choices.push(actor);
                pc[actor as usize] += 1;
                events.push(ConcEvent {
                    actor,
                    obj: 1,
                    access: ConcAccess::Write,
                    site: 1,
                    value: step as u64,
                    progress: step as u64,
                });
            }
            ConcRunResult {
                events,
                choices,
                enabled_at,
                end: ConcRunEnd::Ok,
                pending: Vec::new(),
            }
        };

        // 1. `max_schedules` exhaustion MUST return Bounded (never Proved) in both DPOR & DFS.
        let cap_cfg = ConcConfig {
            max_actors: 2,
            max_preemptions: 4,
            max_schedules: 1,
            max_steps: 16,
        };
        assert!(matches!(
            explore_dpor(cap_cfg, two_actor_race),
            ConcVerdict::Bounded { schedules: 1, .. }
        ));
        assert!(matches!(
            explore_dfs(cap_cfg, two_actor_race),
            ConcVerdict::Bounded { schedules: 1, .. }
        ));

        // 2. DFS preemption cut MUST return Bounded (never Proved).
        let zero_preempt = ConcConfig {
            max_actors: 2,
            max_preemptions: 0,
            max_schedules: 64,
            max_steps: 16,
        };
        assert!(matches!(
            explore_dfs(zero_preempt, two_actor_race),
            ConcVerdict::Bounded { .. }
        ));

        // 3. `ConcRunEnd::StepLimit` MUST mark run truncated -> Bounded (never Proved).
        let step_limit_run = |_prefix: &[u16]| ConcRunResult {
            events: vec![ConcEvent {
                actor: 0,
                obj: 1,
                access: ConcAccess::Write,
                site: 1,
                value: 1,
                progress: 1,
            }],
            choices: vec![0],
            enabled_at: vec![vec![0]],
            end: ConcRunEnd::StepLimit,
            pending: Vec::new(),
        };
        assert!(matches!(
            explore_dpor(ConcConfig::default(), step_limit_run),
            ConcVerdict::Bounded { .. }
        ));
        assert!(matches!(
            explore_dfs(ConcConfig::default(), step_limit_run),
            ConcVerdict::Bounded { .. }
        ));

        // 4. Harness contract breach (mismatched events/choices lengths) MUST fail with HARNESS_TAG.
        let bad_harness = |_prefix: &[u16]| ConcRunResult {
            events: Vec::new(),
            choices: vec![0],
            enabled_at: vec![vec![0]],
            end: ConcRunEnd::Ok,
            pending: Vec::new(),
        };
        assert!(matches!(
            explore_dpor(ConcConfig::default(), bad_harness),
            ConcVerdict::Failed {
                failure: ConcFailure { ref tag, .. }
            } if tag == HARNESS_TAG
        ));
        assert!(matches!(
            explore_dfs(ConcConfig::default(), bad_harness),
            ConcVerdict::Failed {
                failure: ConcFailure { ref tag, .. }
            } if tag == HARNESS_TAG
        ));
    }
}
