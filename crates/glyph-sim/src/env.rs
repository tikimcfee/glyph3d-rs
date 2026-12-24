//! Deterministic simulation primitives: [`ChoiceSource`] seam, [`SimTape`], [`SimClock`],
//! and [`SimEnv`].
//!
//! Adapted from `anomalyco/blood` (`std/sim/env.blood`, MIT).
//!
//! Every fault decision in `glyph-sim` draws from a [`ChoiceSource`] where **choice `0` is always
//! the healthy / no-fault path**. This makes every simulated crash cut, subsector tear, short
//! socket write, delay, and reset automatically shrinkable toward clean execution when driven by
//! a ShortLex choice-tape shrinker (such as `glyph-verify::Tape`).

use std::collections::BTreeMap;

/// Golden-ratio SplitMix64 mixing increment.
pub const SPLITMIX_GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;

/// Deterministic 64-bit SplitMix64 bijection (zero external deps, identical across platforms).
#[inline]
#[must_use]
pub const fn mix64(mut x: u64) -> u64 {
    x = x.wrapping_add(SPLITMIX_GAMMA);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Unified choice stream seam driving deterministic simulation faults, crash cuts, and PRNG draws.
///
/// **Contract:**
/// - `pick(bound)` returns a value in `0..bound` (when `bound == 0`, clamps to `1` and returns `0`).
/// - **Choice `0` always selects the healthy / minimal / no-fault outcome** so ShortLex shrinking
///   eliminates irrelevant faults automatically.
/// - External verification crates (e.g. a ShortLex tape shrinker) implement this trait in 3 lines
///   to drive and shrink `SimFs` + `SimNet` runs directly.
pub trait ChoiceSource {
    /// Draw one uniform-or-replayed choice in `0..bound` (`bound == 0` returns `0`).
    fn pick(&mut self, bound: u64) -> u64;

    /// Draw an inclusive `u64` in `lo..=hi` (`hi < lo` clamps to `lo`). Choice `0` maps to `lo`.
    fn uint_span(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            return lo;
        }
        let span = hi - lo;
        if span == u64::MAX {
            // Full 64-bit range: combine two 32-bit draws so choice `(0, 0)` still yields `0`.
            let hi32 = self.pick(1u64 << 32);
            let lo32 = self.pick(1u64 << 32);
            (hi32 << 32) | lo32
        } else {
            lo.wrapping_add(self.pick(span + 1))
        }
    }

    /// Draw a boolean where choice `0` is `false` (healthy) and choice `1` is `true` (fault).
    fn bool_choice(&mut self) -> bool {
        self.pick(2) == 1
    }

    /// Evaluate a 1-in-`one_in` fault trigger:
    /// - `0`: never fires (consumes no draw)
    /// - `1`: always fires (consumes one `pick(1)` draw for tape parity)
    /// - `>= 2`: choice `0` stays healthy, choice `1` fires (`pick(one_in) == 1`)
    fn roll_one_in(&mut self, one_in: u64) -> bool {
        if one_in == 0 {
            false
        } else if one_in == 1 {
            let _ = self.pick(1);
            true
        } else {
            self.pick(one_in) == 1
        }
    }
}

/// Execution mode of a [`SimTape`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapeMode {
    /// Explore from a SplitMix64 seed while recording every draw.
    Explore,
    /// Clamping replay: reads recorded draws, returning `0` past EOF and clamping `>= bound` to `0`.
    ReplayClamp,
    /// Strict replay: flags EOF or out-of-range mismatches and trailing unread draws via
    /// [`SimTape::check_exact`].
    ReplayStrict,
}

/// Built-in zero-dependency deterministic choice tape implementing [`ChoiceSource`].
///
/// Supports seeded exploration (recording every draw), clamping replay (for shrunk prefixes), and
/// strict exact replay (detecting non-determinism or schedule drift).
#[derive(Clone, Debug)]
pub struct SimTape {
    mode: TapeMode,
    seed: u64,
    rng_state: u64,
    draws: Vec<u64>,
    recorded_bounds: Vec<u64>,
    expected_bounds: Option<Vec<u64>>,
    cursor: usize,
    strict_drift: Option<String>,
}

impl SimTape {
    /// Create a fresh exploration tape seeded with `seed`.
    #[must_use]
    pub fn fresh(seed: u64) -> Self {
        Self {
            mode: TapeMode::Explore,
            seed,
            rng_state: seed,
            draws: Vec::new(),
            recorded_bounds: Vec::new(),
            expected_bounds: None,
            cursor: 0,
            strict_drift: None,
        }
    }

    /// Create a clamping replay tape over `draws` (values `>= bound` or past EOF become `0`).
    #[must_use]
    pub fn replaying(draws: Vec<u64>) -> Self {
        Self {
            mode: TapeMode::ReplayClamp,
            seed: 0,
            rng_state: 0,
            draws,
            recorded_bounds: Vec::new(),
            expected_bounds: None,
            cursor: 0,
            strict_drift: None,
        }
    }

    /// Create a strict replay tape over `draws` that records the first drift in
    /// [`Self::check_exact`].
    #[must_use]
    pub fn replaying_strict(draws: Vec<u64>) -> Self {
        Self {
            mode: TapeMode::ReplayStrict,
            seed: 0,
            rng_state: 0,
            draws,
            recorded_bounds: Vec::new(),
            expected_bounds: None,
            cursor: 0,
            strict_drift: None,
        }
    }

    /// Create a strict replay tape over `(draws, bounds)` that also flags any caller whose
    /// `pick(bound)` argument differs from the recorded bound at the same draw index.
    #[must_use]
    pub fn replaying_strict_with_bounds(draws: Vec<u64>, bounds: Vec<u64>) -> Self {
        let len_mismatch = (draws.len() != bounds.len()).then(|| {
            format!(
                "strict tape bounds length {} does not match draws length {}",
                bounds.len(),
                draws.len()
            )
        });
        Self {
            mode: TapeMode::ReplayStrict,
            seed: 0,
            rng_state: 0,
            draws,
            recorded_bounds: Vec::new(),
            expected_bounds: Some(bounds),
            cursor: 0,
            strict_drift: len_mismatch,
        }
    }

    /// Reset this tape to a fresh exploration stream seeded with `seed`.
    pub fn reset_seed(&mut self, seed: u64) {
        self.mode = TapeMode::Explore;
        self.seed = seed;
        self.rng_state = seed;
        self.draws.clear();
        self.recorded_bounds.clear();
        self.expected_bounds = None;
        self.cursor = 0;
        self.strict_drift = None;
    }

    /// Replace this tape with a clamping replay stream.
    pub fn load(&mut self, draws: Vec<u64>) {
        self.mode = TapeMode::ReplayClamp;
        self.seed = 0;
        self.rng_state = 0;
        self.draws = draws;
        self.recorded_bounds.clear();
        self.expected_bounds = None;
        self.cursor = 0;
        self.strict_drift = None;
    }

    /// Replace this tape with a strict replay stream.
    pub fn load_strict(&mut self, draws: Vec<u64>) {
        self.mode = TapeMode::ReplayStrict;
        self.seed = 0;
        self.rng_state = 0;
        self.draws = draws;
        self.recorded_bounds.clear();
        self.expected_bounds = None;
        self.cursor = 0;
        self.strict_drift = None;
    }

    /// Replace this tape with a strict replay stream checking both draw values and draw bounds.
    pub fn load_strict_with_bounds(&mut self, draws: Vec<u64>, bounds: Vec<u64>) {
        *self = Self::replaying_strict_with_bounds(draws, bounds);
    }

    /// Current operating mode.
    #[must_use]
    pub const fn mode(&self) -> TapeMode {
        self.mode
    }

    /// Exploration seed (`0` for replay tapes).
    #[must_use]
    pub const fn seed(&self) -> u64 {
        self.seed
    }

    /// Recorded or loaded draw sequence.
    #[must_use]
    pub fn draws(&self) -> &[u64] {
        &self.draws
    }

    /// Bounds passed to each `pick` call during exploration (normalized with `0 -> 1`).
    #[must_use]
    pub fn bounds(&self) -> &[u64] {
        &self.recorded_bounds
    }

    /// Number of draws consumed so far.
    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    /// Strict replay diagnostic: returns `None` when every draw matched and none remain unread;
    /// returns `Some(msg)` describing the first drift or trailing unread draw count.
    #[must_use]
    pub fn check_exact(&self) -> Option<String> {
        if self.mode != TapeMode::ReplayStrict {
            return None;
        }
        if let Some(err) = &self.strict_drift {
            return Some(err.clone());
        }
        if self.cursor != self.draws.len() {
            return Some(format!(
                "strict tape replay left {} unread draw(s) (consumed {} of {})",
                self.draws.len().saturating_sub(self.cursor),
                self.cursor,
                self.draws.len()
            ));
        }
        None
    }

    /// Next raw 64-bit SplitMix64 word (exploration mode only).
    fn next_u64(&mut self) -> u64 {
        self.rng_state = self.rng_state.wrapping_add(SPLITMIX_GAMMA);
        mix64(self.rng_state)
    }

    /// Unbiased rejection-free-bounded draw in `0..bound` (Lemire multiply-high for speed + exact
    /// uniform distribution when `bound > 1`).
    fn next_bounded(&mut self, bound: u64) -> u64 {
        if bound <= 1 {
            return 0;
        }
        let threshold = bound.wrapping_neg() % bound;
        loop {
            let x = self.next_u64();
            let wide = u128::from(x) * u128::from(bound);
            let lo = wide as u64;
            if lo >= threshold {
                return (wide >> 64) as u64;
            }
        }
    }
}

impl ChoiceSource for SimTape {
    fn pick(&mut self, bound: u64) -> u64 {
        let b = if bound == 0 { 1 } else { bound };
        match self.mode {
            TapeMode::Explore => {
                let v = self.next_bounded(b);
                self.draws.push(v);
                self.recorded_bounds.push(b);
                self.cursor = self.draws.len();
                v
            }
            TapeMode::ReplayClamp => {
                if self.cursor < self.draws.len() {
                    let raw = self.draws[self.cursor];
                    self.cursor += 1;
                    if raw < b {
                        raw
                    } else {
                        0
                    }
                } else {
                    0
                }
            }
            TapeMode::ReplayStrict => {
                let idx = self.cursor;
                if idx >= self.draws.len() {
                    if self.strict_drift.is_none() {
                        self.strict_drift = Some(format!(
                            "strict tape replay exhausted at draw #{idx} (bound={b}, len={})",
                            self.draws.len()
                        ));
                    }
                    self.cursor += 1;
                    return 0;
                }
                let raw = self.draws[idx];
                self.cursor += 1;
                if let Some(exp_bounds) = &self.expected_bounds {
                    if let Some(&exp_b) = exp_bounds.get(idx) {
                        if exp_b != b && self.strict_drift.is_none() {
                            self.strict_drift = Some(format!(
                                "strict tape replay bound drift at draw #{idx}: expected bound {exp_b}, got {b}"
                            ));
                        }
                    }
                }
                if raw >= b {
                    if self.strict_drift.is_none() {
                        self.strict_drift = Some(format!(
                            "strict tape replay out-of-range draw #{idx}: got {raw} for bound {b}"
                        ));
                    }
                    0
                } else {
                    raw
                }
            }
        }
    }
}

/// Deterministic virtual monotonic clock measured in nanoseconds (zero OS wall-clock calls).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SimClock {
    now_ns: u64,
}

impl SimClock {
    /// Create a clock starting at `0 ns`.
    #[must_use]
    pub const fn new() -> Self {
        Self { now_ns: 0 }
    }

    /// Create a clock starting at `start_ns`.
    #[must_use]
    pub const fn at_ns(start_ns: u64) -> Self {
        Self { now_ns: start_ns }
    }

    /// Current virtual monotonic time in nanoseconds.
    #[must_use]
    pub const fn now_ns(&self) -> u64 {
        self.now_ns
    }

    /// Current virtual monotonic time in whole milliseconds.
    #[must_use]
    pub const fn now_ms(&self) -> u64 {
        self.now_ns / 1_000_000
    }

    /// Advance the clock by `delta_ns` (saturating at `u64::MAX`) and return the new time.
    pub fn advance_ns(&mut self, delta_ns: u64) -> u64 {
        self.now_ns = self.now_ns.saturating_add(delta_ns);
        self.now_ns
    }

    /// Advance the clock by `delta_ms` milliseconds (saturating) and return the new time in ns.
    pub fn advance_ms(&mut self, delta_ms: u64) -> u64 {
        self.advance_ns(delta_ms.saturating_mul(1_000_000))
    }

    /// Advance the clock forward to `target_ns` (never moves backward) and return the new time.
    pub fn advance_to_ns(&mut self, target_ns: u64) -> u64 {
        if target_ns > self.now_ns {
            self.now_ns = target_ns;
        }
        self.now_ns
    }

    /// Reset virtual time to `0 ns`.
    pub fn reset(&mut self) {
        self.now_ns = 0;
    }
}

/// Deterministic in-memory environment variables and working directory (never touches host env).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimEnv {
    vars: BTreeMap<String, String>,
    cwd: String,
    args: Vec<String>,
}

impl Default for SimEnv {
    fn default() -> Self {
        Self::new()
    }
}

impl SimEnv {
    /// Create an empty virtual environment with `cwd = "/"`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            vars: BTreeMap::new(),
            cwd: "/".to_owned(),
            args: Vec::new(),
        }
    }

    /// Read an environment variable.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.vars.get(key).map(String::as_str)
    }

    /// Set an environment variable.
    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.vars.insert(key.into(), value.into());
    }

    /// Remove an environment variable.
    pub fn remove(&mut self, key: &str) -> Option<String> {
        self.vars.remove(key)
    }

    /// Sorted `(key, value)` snapshot of all environment variables.
    #[must_use]
    pub fn vars(&self) -> &BTreeMap<String, String> {
        &self.vars
    }

    /// Current virtual working directory.
    #[must_use]
    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    /// Set virtual working directory.
    pub fn set_cwd(&mut self, cwd: impl Into<String>) {
        self.cwd = cwd.into();
    }

    /// Simulated process command-line arguments.
    #[must_use]
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// Replace simulated command-line arguments.
    pub fn set_args(&mut self, args: Vec<String>) {
        self.args = args;
    }

    /// Reset variables, arguments, and working directory to defaults.
    pub fn reset(&mut self) {
        self.vars.clear();
        self.cwd = "/".to_owned();
        self.args.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sim_tape_explore_and_strict_replay_match_bit_for_bit() {
        let mut explore = SimTape::fresh(0xDEAD_BEEF);
        let bounds = [0, 1, 2, 7, 13, 256, 1_000_000, u64::MAX];
        let mut got = Vec::new();
        for &b in &bounds {
            got.push(explore.pick(b));
        }
        got.push(explore.uint_span(10, 20));
        got.push(explore.uint_span(0, u64::MAX));
        got.push(explore.uint_span(50, 10)); // hi < lo clamps to lo
        assert_eq!(*got.last().unwrap(), 50);

        let recorded = explore.draws().to_vec();
        let mut strict = SimTape::replaying_strict(recorded);
        let mut replayed = Vec::new();
        for &b in &bounds {
            replayed.push(strict.pick(b));
        }
        replayed.push(strict.uint_span(10, 20));
        replayed.push(strict.uint_span(0, u64::MAX));
        replayed.push(strict.uint_span(50, 10));

        assert_eq!(got, replayed);
        assert_eq!(strict.check_exact(), None);
    }

    #[test]
    fn sim_tape_strict_detects_eof_oob_and_unread_draws() {
        // Out of range draw
        let mut t = SimTape::replaying_strict(vec![5]);
        assert_eq!(t.pick(3), 0);
        assert!(t.check_exact().unwrap().contains("out-of-range"));

        // Exhausted draw
        let mut t = SimTape::replaying_strict(vec![1]);
        assert_eq!(t.pick(2), 1);
        assert_eq!(t.pick(2), 0);
        assert!(t.check_exact().unwrap().contains("exhausted"));

        // Unread trailing draw
        let mut t = SimTape::replaying_strict(vec![0, 1]);
        assert_eq!(t.pick(2), 0);
        assert!(t.check_exact().unwrap().contains("unread"));

        // Bound drift caught by strict_with_bounds (D10)
        let mut explore = SimTape::fresh(42);
        let v = explore.pick(10);
        assert!(v < 10);
        let mut bound_strict = SimTape::replaying_strict_with_bounds(
            explore.draws().to_vec(),
            explore.bounds().to_vec(),
        );
        assert_eq!(bound_strict.pick(u64::MAX), v);
        assert!(bound_strict.check_exact().unwrap().contains("bound drift"));

        // Matching bounds pass strict_with_bounds cleanly
        let mut ok_strict = SimTape::replaying_strict_with_bounds(
            explore.draws().to_vec(),
            explore.bounds().to_vec(),
        );
        assert_eq!(ok_strict.pick(10), v);
        assert_eq!(ok_strict.check_exact(), None);
    }

    #[test]
    fn uint_span_covers_inclusive_bounds_and_extremes() {
        let mut t = SimTape::replaying(vec![0, 5]);
        assert_eq!(t.uint_span(10, 15), 10);
        assert_eq!(t.uint_span(10, 15), 15);

        let mut extreme = SimTape::replaying(vec![0, 1, (1u64 << 32) - 1, (1u64 << 32) - 1]);
        assert_eq!(extreme.uint_span(u64::MAX - 1, u64::MAX), u64::MAX - 1);
        assert_eq!(extreme.uint_span(u64::MAX - 1, u64::MAX), u64::MAX);
        assert_eq!(extreme.uint_span(0, u64::MAX), u64::MAX);
    }

    #[test]
    fn choice_zero_is_always_healthy_for_roll_and_clamp() {
        let mut clamp = SimTape::replaying(vec![0, 0, 99, 0]);
        assert!(!clamp.roll_one_in(0));
        assert!(clamp.roll_one_in(1)); // consumes 1 draw (0) and fires
        assert!(!clamp.roll_one_in(2)); // choice 0 => healthy
        assert!(!clamp.roll_one_in(4)); // 99 >= 4 clamps to 0 => healthy
        assert!(!clamp.bool_choice()); // choice 0 => false
        assert_eq!(clamp.pick(10), 0); // past EOF => 0
    }

    #[test]
    fn sim_clock_is_monotonic_and_saturates() {
        let mut clk = SimClock::new();
        assert_eq!(clk.now_ns(), 0);
        assert_eq!(clk.advance_ms(5), 5_000_000);
        assert_eq!(clk.now_ms(), 5);
        assert_eq!(clk.advance_to_ns(1_000_000), 5_000_000); // never goes backward
        assert_eq!(clk.advance_to_ns(9_000_000), 9_000_000);
        assert_eq!(clk.advance_ns(u64::MAX), u64::MAX);
    }
}
