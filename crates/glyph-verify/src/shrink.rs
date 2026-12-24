//! Pull-based ShortLex + ddmin [`ShrinkCursor`] for minimizing failing [`Tape`] witnesses.
//!
//! Adapted from `anomalyco/blood` (`pkg/verify/shrink.blood`, MIT License — see `NOTICE`).
//!
//! Candidates strictly descend in ShortLex order (shorter draw length first, then lexicographically
//! smaller draw values) across phased passes:
//! 1. `Seed` (one replay capturing marked element/step spans)
//! 2. `Spans` (delete whole recorded element/step spans in one try)
//! 3. `Ddmin` (delta-debugging chunk deletion, halving chunk sizes)
//! 4. `Zero` (try setting each non-zero slot directly to `0`)
//! 5. `Halve` (binary-search each slot down toward `0`)
//! 6. `Swap` (swap adjacent inverted draw pairs to canonicalize order)
//! 7. `Scan` (decrement slots by 1 up to `SCAN_LIMIT = 64`)
//!
//! Cycling repeats until a full cycle accepts nothing or the replay budget is spent.

use crate::tape::{delete_span, replace_slot, Span, Tape};

/// Maximum number of draw slots scanned in the final 1-by-1 boundary pass.
const SCAN_LIMIT: usize = 64;

/// Summary of work spent by [`ShrinkCursor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShrinkStats {
    pub steps: u64,
    pub accepted: u64,
    /// `true` iff the replay budget ran out before the heuristic passes reached a fixpoint.
    pub exhausted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShrinkPhase {
    Seed,
    Spans,
    Ddmin,
    Zero,
    Halve,
    Swap,
    Scan,
    Done,
}

/// Strictly compares `a < b` in ShortLex order (shorter first, then lexicographically smaller).
#[must_use]
pub fn shortlex_less(a: &[u64], b: &[u64]) -> bool {
    if a.len() != b.len() {
        return a.len() < b.len();
    }
    for (&x, &y) in a.iter().zip(b.iter()) {
        if x != y {
            return x < y;
        }
    }
    false
}

/// Pull-based ShortLex shrinker over a failing [`Tape`].
///
/// Drive in a loop: call [`Self::next_candidate`], replay the returned tape against the failing
/// predicate (enforcing identical failure identity & no rejection/drift), and report the outcome
/// via [`Self::record_tape`] (passing the consumed failing replay tape) or [`Self::record_reject`].
#[derive(Clone, Debug)]
pub struct ShrinkCursor {
    best_draws: Vec<u64>,
    best_spans: Vec<Span>,
    phase: ShrinkPhase,
    left: u64,
    steps: u64,
    accepted: u64,
    stopped: bool,
    moved: bool,
    idx: usize,
    chunk: usize,
    slot: usize,
    lo: u64,
    hi: u64,
    mid: u64,
}

impl ShrinkCursor {
    /// Start shrinking `failing_tape` with at most `max_steps` replay attempts.
    #[must_use]
    pub fn new(failing_tape: &Tape, max_steps: u64) -> Self {
        Self {
            best_draws: failing_tape.used_draws(),
            best_spans: failing_tape.spans().to_vec(),
            phase: ShrinkPhase::Seed,
            left: max_steps,
            steps: 0,
            accepted: 0,
            stopped: false,
            moved: false,
            idx: 0,
            chunk: 0,
            slot: 0,
            lo: 0,
            hi: 0,
            mid: 0,
        }
    }

    /// Smallest failing draw sequence accepted so far.
    #[inline]
    #[must_use]
    pub fn best_draws(&self) -> &[u64] {
        &self.best_draws
    }

    /// Statistics recorded so far.
    #[inline]
    #[must_use]
    pub const fn stats(&self) -> ShrinkStats {
        ShrinkStats {
            steps: self.steps,
            accepted: self.accepted,
            exhausted: self.stopped,
        }
    }

    fn offer(&mut self, draws: Vec<u64>) -> Option<Tape> {
        if self.left == 0 {
            self.stopped = true;
            self.phase = ShrinkPhase::Done;
            return None;
        }
        self.left -= 1;
        self.steps += 1;
        let limit = self.best_draws.len().max(1);
        let mut t = Tape::replaying_strict(draws);
        t.set_draw_limit(limit);
        Some(t)
    }

    fn span_ok(&self, sp: Span) -> bool {
        sp.start < sp.end
            && sp.end <= self.best_draws.len()
            && sp.len_slot < self.best_draws.len()
            && self.best_draws[sp.len_slot] > 0
            && (sp.len_slot < sp.start || sp.len_slot >= sp.end)
    }

    /// Return the next strictly simpler candidate [`Tape`] (or the initial `Seed` replay once to
    /// capture marked spans), or `None` when shrunk to a fixpoint or budget-exhausted.
    pub fn next_candidate(&mut self) -> Option<Tape> {
        loop {
            match self.phase {
                ShrinkPhase::Done => return None,
                ShrinkPhase::Seed => {
                    let draws = self.best_draws.clone();
                    return self.offer(draws);
                }
                ShrinkPhase::Spans => {
                    if self.idx >= self.best_spans.len() {
                        self.phase = ShrinkPhase::Ddmin;
                        self.chunk = self.best_draws.len() / 2;
                        self.idx = 0;
                        continue;
                    }
                    let sp = self.best_spans[self.idx];
                    let dup = self.best_spans[..self.idx].contains(&sp);
                    if dup || !self.span_ok(sp) {
                        self.idx += 1;
                        continue;
                    }
                    let cand = delete_span(&self.best_draws, sp);
                    if !shortlex_less(&cand, &self.best_draws) {
                        self.idx += 1;
                        continue;
                    }
                    return self.offer(cand);
                }
                ShrinkPhase::Ddmin => {
                    let n = self.best_draws.len();
                    if self.chunk == 0 || n <= 1 {
                        self.phase = ShrinkPhase::Zero;
                        self.slot = 0;
                        continue;
                    }
                    if self.idx + self.chunk > n {
                        self.chunk /= 2;
                        self.idx = 0;
                        continue;
                    }
                    let mut cand = Vec::with_capacity(n - self.chunk);
                    cand.extend_from_slice(&self.best_draws[..self.idx]);
                    cand.extend_from_slice(&self.best_draws[(self.idx + self.chunk)..]);
                    return self.offer(cand);
                }
                ShrinkPhase::Zero => {
                    while self.slot < self.best_draws.len() && self.best_draws[self.slot] == 0 {
                        self.slot += 1;
                    }
                    if self.slot >= self.best_draws.len() {
                        self.phase = ShrinkPhase::Halve;
                        self.slot = 0;
                        self.lo = 0;
                        self.hi = 0;
                        continue;
                    }
                    let cand = replace_slot(&self.best_draws, self.slot, 0);
                    return self.offer(cand);
                }
                ShrinkPhase::Halve => {
                    if self.hi == 0 {
                        while self.slot < self.best_draws.len() && self.best_draws[self.slot] <= 1 {
                            self.slot += 1;
                        }
                        if self.slot >= self.best_draws.len() {
                            self.phase = ShrinkPhase::Swap;
                            self.slot = 0;
                            continue;
                        }
                        self.lo = 0;
                        self.hi = self.best_draws[self.slot];
                    }
                    if self.lo + 1 >= self.hi {
                        self.slot += 1;
                        self.hi = 0;
                        continue;
                    }
                    self.mid = self.lo + (self.hi - self.lo) / 2;
                    let cand = replace_slot(&self.best_draws, self.slot, self.mid);
                    return self.offer(cand);
                }
                ShrinkPhase::Swap => {
                    let n = self.best_draws.len();
                    while self.slot + 1 < n
                        && self.best_draws[self.slot] <= self.best_draws[self.slot + 1]
                    {
                        self.slot += 1;
                    }
                    if self.slot + 1 >= n {
                        self.phase = ShrinkPhase::Scan;
                        self.slot = 0;
                        continue;
                    }
                    let mut cand = self.best_draws.clone();
                    cand.swap(self.slot, self.slot + 1);
                    return self.offer(cand);
                }
                ShrinkPhase::Scan => {
                    let cap = self.best_draws.len().min(SCAN_LIMIT);
                    while self.slot < cap && self.best_draws[self.slot] == 0 {
                        self.slot += 1;
                    }
                    if self.slot >= cap {
                        if self.moved {
                            self.moved = false;
                            self.phase = ShrinkPhase::Spans;
                            self.idx = 0;
                            continue;
                        }
                        self.phase = ShrinkPhase::Done;
                        return None;
                    }
                    let val = self.best_draws[self.slot] - 1;
                    let cand = replace_slot(&self.best_draws, self.slot, val);
                    return self.offer(cand);
                }
            }
        }
    }

    /// Record that the candidate replayed in `tape` still fails the exact same bug with no drift
    /// or rejection.
    pub fn record_tape(&mut self, tape: &Tape) {
        if tape.is_rejected() || tape.drift().is_some() || tape.draw_limit_triggered() {
            self.record_reject();
            return;
        }
        let used = tape.used_draws();
        if self.phase == ShrinkPhase::Seed {
            self.best_spans = tape.spans().to_vec();
            if shortlex_less(&used, &self.best_draws) {
                self.best_draws = used;
            }
            self.phase = ShrinkPhase::Spans;
            self.idx = 0;
            return;
        }
        if !shortlex_less(&used, &self.best_draws) {
            self.record_reject();
            return;
        }
        self.best_draws = used;
        self.best_spans = tape.spans().to_vec();
        self.accepted += 1;
        self.moved = true;

        match self.phase {
            ShrinkPhase::Spans => {
                // Re-scan spans from index 0 after shrinking length.
                self.idx = 0;
            }
            ShrinkPhase::Ddmin => {
                self.chunk = self.chunk.min(self.best_draws.len() / 2);
                if self.idx >= self.best_draws.len() {
                    self.idx = 0;
                }
            }
            ShrinkPhase::Zero => {
                self.slot += 1;
            }
            ShrinkPhase::Halve => {
                if self.slot < self.best_draws.len() {
                    self.hi = self.best_draws[self.slot];
                    if self.lo >= self.hi {
                        self.lo = 0;
                    }
                } else {
                    self.hi = 0;
                }
            }
            ShrinkPhase::Swap => {
                self.slot = self.slot.saturating_sub(1);
            }
            ShrinkPhase::Scan => {
                // Keep scanning the same slot while it shrinks further.
            }
            ShrinkPhase::Seed | ShrinkPhase::Done => {}
        }
    }

    /// Record that the last candidate passed, was rejected, drifted, or tripped a different bug.
    pub fn record_reject(&mut self) {
        match self.phase {
            ShrinkPhase::Seed => {
                self.phase = ShrinkPhase::Spans;
                self.idx = 0;
            }
            ShrinkPhase::Spans => {
                self.idx += 1;
            }
            ShrinkPhase::Ddmin => {
                self.idx += self.chunk.max(1);
            }
            ShrinkPhase::Zero | ShrinkPhase::Swap | ShrinkPhase::Scan => {
                self.slot += 1;
            }
            ShrinkPhase::Halve => {
                self.lo = self.mid;
            }
            ShrinkPhase::Done => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortlex_cursor_shrinks_pagination_and_vec_bug_to_minimal_witness() {
        // Classic pagination bug: `rows / 25 * 25 < rows` for any `rows % 25 != 0`.
        // Seed draw is 535 -> should shrink to 1.
        let mut seed_tape = Tape::replaying(vec![535]);
        let rows = seed_tape.pick(1000);
        assert!(rows / 25 * 25 < rows);

        let mut cur = ShrinkCursor::new(&seed_tape, 256);
        while let Some(mut cand) = cur.next_candidate() {
            let r = cand.pick(1000);
            if cand.drift().is_none() && (r / 25) * 25 < r {
                cur.record_tape(&cand);
            } else {
                cur.record_reject();
            }
        }
        assert_eq!(cur.best_draws(), &[1]);
        assert!(!cur.stats().exhausted);

        // Vector span deletion: fails iff vec contains any value >= 7 -> shrinks to `[7]`.
        let mut init_fail = None;
        for seed in 0..200u64 {
            let mut t = Tape::fresh(seed);
            let xs = t.vec(12, |t| t.uint_span(0, 20));
            if xs.iter().any(|&x| x >= 7) && xs.len() >= 5 {
                init_fail = Some(t);
                break;
            }
        }
        let fail_t = init_fail.expect("found multi-element failing vec");
        let mut cur = ShrinkCursor::new(&fail_t, 512);
        while let Some(mut cand) = cur.next_candidate() {
            let xs = cand.vec(12, |t| t.uint_span(0, 20));
            if cand.drift().is_none() && xs.iter().any(|&x| x >= 7) {
                cur.record_tape(&cand);
            } else {
                cur.record_reject();
            }
        }
        let mut final_t = Tape::replaying_strict(cur.best_draws().to_vec());
        let shrunk = final_t.vec(12, |t| t.uint_span(0, 20));
        assert_eq!(shrunk, vec![7]);
    }

    #[test]
    fn shrink_cursor_exercises_ddmin_swap_and_rejects_non_descending_or_drifted_tapes() {
        // 1. Ddmin chunk deletion on an unspanned tape: fails iff len >= 2 and draws contains 9.
        let mut unspanned = Tape::replaying(vec![1, 2, 3, 9, 4, 5, 6, 7]);
        for _ in 0..8 {
            let _ = unspanned.pick(20);
        }
        let mut cur = ShrinkCursor::new(&unspanned, 256);
        while let Some(mut cand) = cur.next_candidate() {
            let mut vals = Vec::new();
            while cand.cursor() < cand.draws().len() {
                vals.push(cand.pick(20));
            }
            if cand.drift().is_none() && vals.len() >= 2 && vals.contains(&9) {
                cur.record_tape(&cand);
            } else {
                cur.record_reject();
            }
        }
        assert_eq!(cur.best_draws(), &[0, 9]);

        // 2. Swap phase: fails iff a != b && a + b == 5 (cannot zero, halve, or single-slot scan
        //    while keeping sum == 5, so ONLY Swap can shrink [4, 1] -> [1, 4]!).
        let mut swap_seed = Tape::replaying(vec![4, 1]);
        let _ = (swap_seed.pick(10), swap_seed.pick(10));
        let mut cur = ShrinkCursor::new(&swap_seed, 256);
        while let Some(mut cand) = cur.next_candidate() {
            let a = cand.pick(10);
            let b = cand.pick(10);
            if cand.drift().is_none() && a != b && a + b == 5 {
                cur.record_tape(&cand);
            } else {
                cur.record_reject();
            }
        }
        assert_eq!(cur.best_draws(), &[1, 4]);

        // 3. Guard: passing a non-descending tape to record_tape is rejected and never worsens best.
        let mut seed = Tape::replaying(vec![3]);
        let _ = seed.pick(10);
        let mut cur = ShrinkCursor::new(&seed, 32);
        let _seed_cand = cur.next_candidate().unwrap();
        cur.record_tape(&seed);
        let _next = cur.next_candidate().unwrap();
        let mut worse = Tape::replaying(vec![9, 9]);
        let _ = (worse.pick(10), worse.pick(10));
        cur.record_tape(&worse);
        assert_eq!(cur.best_draws(), &[3]);
    }
}
