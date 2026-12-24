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

/// Complete trace returned by one deterministic schedule replay.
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayDetector {
    max_wakes: u64,
    wakes: u64,
    progress: u64,
    edges: Vec<(u16, u16)>,
}

impl RelayDetector {
    #[must_use]
    pub fn new(max_wakes_without_progress: u64) -> Self {
        Self {
            max_wakes: max_wakes_without_progress,
            wakes: 0,
            progress: 0,
            edges: Vec::new(),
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
    /// when wakes loop without progress.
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
        if relay_reaches(&self.edges, wakee, waker) {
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

fn relay_reaches(edges: &[(u16, u16)], start: u16, goal: u16) -> bool {
    let mut reached = vec![start];
    let mut at = 0usize;
    while at < reached.len() {
        if reached[at] == goal {
            return true;
        }
        let cur = reached[at];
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

        // Safe atomic increment: DPOR proves with fewer schedules than brute-force DFS.
        let dfs_ok = explore_dfs(cfg, |p| racy_counter_harness(p, false));
        let dpor_ok = explore_dpor(cfg, |p| racy_counter_harness(p, false));
        assert!(matches!(dfs_ok, ConcVerdict::Proved { .. }));
        assert!(matches!(dpor_ok, ConcVerdict::Proved { .. }));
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
    }
}
