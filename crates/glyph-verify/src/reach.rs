//! Zero-ambient-state Antithesis-style reachability tracking (`always`, `always_or_unreachable`,
//! `sometimes`, `reachable`, `unreachable`), guidance watermarks (`maximize`, `minimize`), and
//! 64-bit Groce [`SwarmMask`].
//!
//! Adapted from `anomalyco/blood` (`pkg/verify/reach.blood`, MIT License — see `NOTICE`).
//!
//! Calling `always`, `sometimes`, `reachable`, `maximize`, or `minimize` on an already-registered
//! site performs **zero heap allocations**.

use std::collections::HashMap;

use crate::model::{FailureId, FailureKind};
use crate::tape::Tape;

/// Contract enforced by one named reachability site across a run or campaign.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReachKind {
    /// Fails immediately if ever false, AND fails at campaign end if never evaluated (prevents
    /// vacuous passes).
    Always,
    /// Fails immediately if ever false; passes when never evaluated.
    AlwaysOrUnreachable,
    /// Records hits across a campaign and fails at campaign end unless true at least once.
    Sometimes,
    /// Records hits across a campaign and fails at campaign end unless reached at least once.
    Reachable,
    /// Fails immediately if ever reached.
    Unreachable,
}

impl ReachKind {
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::AlwaysOrUnreachable => "always_or_unreachable",
            Self::Sometimes => "sometimes",
            Self::Reachable => "reachable",
            Self::Unreachable => "unreachable",
        }
    }
}

/// Accumulated observations for one named assertion site.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReachSite {
    pub name: String,
    pub kind: ReachKind,
    pub hits: u64,
    pub true_hits: u64,
}

impl ReachSite {
    #[inline]
    #[must_use]
    pub const fn false_hits(&self) -> u64 {
        self.hits.saturating_sub(self.true_hits)
    }
}

/// Direction of a guidance watermark.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WatermarkDir {
    Maximize,
    Minimize,
}

impl WatermarkDir {
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Maximize => "max",
            Self::Minimize => "min",
        }
    }
}

/// Accumulated extreme value for one guidance metric.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Watermark {
    pub name: String,
    pub dir: WatermarkDir,
    pub hits: u64,
    pub best: i64,
    pub last: i64,
}

/// Tracker configuration misuse when the same name is reused with conflicting kind/direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReachMismatch {
    SiteKind,
    WatermarkDir,
}

/// Whether a contract breach occurred immediately mid-trial or only at campaign end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReachBreach {
    Immediate,
    EndOfRun,
}

/// One violated reachability contract or tracker-configuration mismatch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReachFailure {
    Contract {
        name: String,
        kind: ReachKind,
        detail: String,
        breach: ReachBreach,
    },
    Mismatch {
        name: String,
        mismatch: ReachMismatch,
        detail: String,
    },
}

impl ReachFailure {
    #[must_use]
    pub fn detail(&self) -> &str {
        match self {
            Self::Contract { detail, .. } | Self::Mismatch { detail, .. } => detail,
        }
    }

    #[must_use]
    pub fn failure_kind(&self) -> FailureKind {
        match self {
            Self::Contract { name, kind, .. } => FailureKind::Reach {
                kind: *kind,
                name: name.clone(),
            },
            Self::Mismatch {
                name,
                mismatch: ReachMismatch::SiteKind,
                ..
            } => FailureKind::ReachSiteMismatch { name: name.clone() },
            Self::Mismatch {
                name,
                mismatch: ReachMismatch::WatermarkDir,
                ..
            } => FailureKind::ReachWatermarkMismatch { name: name.clone() },
        }
    }

    #[must_use]
    pub fn failure_id(&self, suite: &str) -> FailureId {
        FailureId::in_suite(suite, "reach", self.failure_kind())
    }

    fn same_key(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Contract {
                    name: na, kind: ka, ..
                },
                Self::Contract {
                    name: nb, kind: kb, ..
                },
            ) => na == nb && ka == kb,
            (
                Self::Mismatch {
                    name: na,
                    mismatch: ma,
                    ..
                },
                Self::Mismatch {
                    name: nb,
                    mismatch: mb,
                    ..
                },
            ) => na == nb && ma == mb,
            _ => false,
        }
    }
}

/// Zero-ambient-state tracker of reachability contracts and watermarks across trials/campaigns.
#[derive(Clone, Debug, Default)]
pub struct ReachTracker {
    sites: Vec<ReachSite>,
    site_ix: HashMap<String, usize>,
    marks: Vec<Watermark>,
    mark_ix: HashMap<String, usize>,
    first_failure: Option<ReachFailure>,
    mismatches: Vec<ReachFailure>,
}

impl ReachTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of registered reachability sites.
    #[inline]
    #[must_use]
    pub fn sites_len(&self) -> usize {
        self.sites.len()
    }

    fn note_immediate(&mut self, f: ReachFailure) {
        if self.first_failure.is_none() {
            self.first_failure = Some(f);
        }
    }

    fn note_mismatch(&mut self, mf: ReachFailure) {
        let dup = self.mismatches.iter().any(|m| m == &mf);
        if !dup {
            if self.first_failure.is_none() {
                self.first_failure = Some(mf.clone());
            }
            self.mismatches.push(mf);
        } else {
            self.note_immediate(mf);
        }
    }

    fn ensure_site(&mut self, name: &str, kind: ReachKind) -> Option<usize> {
        if let Some(&idx) = self.site_ix.get(name) {
            let prev = self.sites[idx].kind;
            if prev != kind {
                self.note_mismatch(ReachFailure::Mismatch {
                    name: name.to_owned(),
                    mismatch: ReachMismatch::SiteKind,
                    detail: format!(
                        "reach site '{name}' declared as {} then used as {}",
                        prev.slug(),
                        kind.slug()
                    ),
                });
                None
            } else {
                Some(idx)
            }
        } else {
            let idx = self.sites.len();
            self.site_ix.insert(name.to_owned(), idx);
            self.sites.push(ReachSite {
                name: name.to_owned(),
                kind,
                hits: 0,
                true_hits: 0,
            });
            Some(idx)
        }
    }

    /// Saturating count accumulation preserving `false_hits >= 1` whenever any false hit occurred.
    fn add_site_counts(&mut self, idx: usize, add_hits: u64, add_true: u64) -> (u64, u64) {
        let site = &mut self.sites[idx];
        let prev_false = site.hits.saturating_sub(site.true_hits);
        let add_false = add_hits.saturating_sub(add_true);
        let had_false = prev_false > 0 || add_false > 0;
        let new_hits = site.hits.saturating_add(add_hits);
        let raw_true = site.true_hits.saturating_add(add_true);
        let new_true = if had_false && raw_true >= new_hits && new_hits > 0 {
            new_hits - 1
        } else {
            raw_true.min(new_hits)
        };
        site.hits = new_hits;
        site.true_hits = new_true;
        (new_hits, new_true)
    }

    /// Pre-declare a required reachability contract so dead branches cannot pass vacuously.
    pub fn expect(&mut self, kind: ReachKind, name: &str) {
        let _ = self.ensure_site(name, kind);
    }

    /// Record an `Always` check: fails immediately on `false` and at end-of-run if never hit.
    /// Zero heap allocations when `name` is already registered and `cond == true`.
    pub fn always(&mut self, name: &str, cond: bool) -> bool {
        let Some(idx) = self.ensure_site(name, ReachKind::Always) else {
            return cond;
        };
        let (hits, true_hits) = self.add_site_counts(idx, 1, u64::from(cond));
        if !cond {
            let false_hits = hits.saturating_sub(true_hits);
            self.note_immediate(ReachFailure::Contract {
                name: name.to_owned(),
                kind: ReachKind::Always,
                detail: format!("always '{name}' failed (true={true_hits}, false={false_hits})"),
                breach: ReachBreach::Immediate,
            });
        }
        cond
    }

    /// Record an `AlwaysOrUnreachable` check: fails immediately on `false`, passes if never hit.
    pub fn always_or_unreachable(&mut self, name: &str, cond: bool) -> bool {
        let Some(idx) = self.ensure_site(name, ReachKind::AlwaysOrUnreachable) else {
            return cond;
        };
        let (hits, true_hits) = self.add_site_counts(idx, 1, u64::from(cond));
        if !cond {
            let false_hits = hits.saturating_sub(true_hits);
            self.note_immediate(ReachFailure::Contract {
                name: name.to_owned(),
                kind: ReachKind::AlwaysOrUnreachable,
                detail: format!(
                    "always_or_unreachable '{name}' failed (true={true_hits}, false={false_hits})"
                ),
                breach: ReachBreach::Immediate,
            });
        }
        cond
    }

    /// Record a `Sometimes` observation: must be `true` at least once across the campaign.
    /// Zero heap allocations when `name` is already registered.
    pub fn sometimes(&mut self, name: &str, cond: bool) -> bool {
        let Some(idx) = self.ensure_site(name, ReachKind::Sometimes) else {
            return cond;
        };
        let _ = self.add_site_counts(idx, 1, u64::from(cond));
        cond
    }

    /// Mark a `Reachable` checkpoint as hit. Zero heap allocations when already registered.
    pub fn reachable(&mut self, name: &str) {
        if let Some(idx) = self.ensure_site(name, ReachKind::Reachable) {
            let _ = self.add_site_counts(idx, 1, 1);
        }
    }

    /// Mark an `Unreachable` checkpoint: fails immediately.
    pub fn unreachable(&mut self, name: &str) {
        let Some(idx) = self.ensure_site(name, ReachKind::Unreachable) else {
            return;
        };
        let (hits, _) = self.add_site_counts(idx, 1, 0);
        self.note_immediate(ReachFailure::Contract {
            name: name.to_owned(),
            kind: ReachKind::Unreachable,
            detail: format!("unreachable '{name}' was reached ({hits} time(s))"),
            breach: ReachBreach::Immediate,
        });
    }

    fn record_watermark(&mut self, name: &str, dir: WatermarkDir, val: i64) -> bool {
        if let Some(&idx) = self.mark_ix.get(name) {
            let prev = self.marks[idx].dir;
            if prev != dir {
                self.note_mismatch(ReachFailure::Mismatch {
                    name: name.to_owned(),
                    mismatch: ReachMismatch::WatermarkDir,
                    detail: format!(
                        "watermark '{name}' declared as {} then used as {}",
                        prev.slug(),
                        dir.slug()
                    ),
                });
                return false;
            }
            let improved = match dir {
                WatermarkDir::Maximize => val > self.marks[idx].best,
                WatermarkDir::Minimize => val < self.marks[idx].best,
            };
            self.marks[idx].hits = self.marks[idx].hits.saturating_add(1);
            self.marks[idx].last = val;
            if improved {
                self.marks[idx].best = val;
            }
            improved
        } else {
            let idx = self.marks.len();
            self.mark_ix.insert(name.to_owned(), idx);
            self.marks.push(Watermark {
                name: name.to_owned(),
                dir,
                hits: 1,
                best: val,
                last: val,
            });
            true
        }
    }

    /// Track the maximum observed `val` for `name` (zero allocs once registered).
    pub fn maximize(&mut self, name: &str, val: i64) -> bool {
        self.record_watermark(name, WatermarkDir::Maximize, val)
    }

    /// Track the minimum observed `val` for `name` (zero allocs once registered).
    pub fn minimize(&mut self, name: &str, val: i64) -> bool {
        self.record_watermark(name, WatermarkDir::Minimize, val)
    }

    /// Whether an immediate failure has already fired.
    #[inline]
    #[must_use]
    pub const fn failed(&self) -> bool {
        self.first_failure.is_some()
    }

    /// First immediate failure recorded, if any.
    #[inline]
    #[must_use]
    pub fn immediate_failure(&self) -> Option<&ReachFailure> {
        self.first_failure.as_ref()
    }

    /// Look up accumulated site counts by name.
    #[inline]
    #[must_use]
    pub fn site(&self, name: &str) -> Option<&ReachSite> {
        self.site_ix.get(name).map(|&idx| &self.sites[idx])
    }

    /// Look up accumulated watermark stats by name.
    #[inline]
    #[must_use]
    pub fn watermark(&self, name: &str) -> Option<&Watermark> {
        self.mark_ix.get(name).map(|&idx| &self.marks[idx])
    }

    /// Merge all observations and watermarks from a single trial tracker `src` into `self`.
    pub fn merge(&mut self, src: &Self) {
        if self.first_failure.is_none() {
            if let Some(f) = &src.first_failure {
                self.first_failure = Some(f.clone());
            }
        }
        for m in &src.mismatches {
            self.note_mismatch(m.clone());
        }
        for s in &src.sites {
            if let Some(idx) = self.ensure_site(&s.name, s.kind) {
                let _ = self.add_site_counts(idx, s.hits, s.true_hits);
            }
        }
        for w in &src.marks {
            if w.hits == 0 {
                continue;
            }
            if let Some(&idx) = self.mark_ix.get(&w.name) {
                let prev = self.marks[idx].dir;
                if prev != w.dir {
                    self.note_mismatch(ReachFailure::Mismatch {
                        name: w.name.clone(),
                        mismatch: ReachMismatch::WatermarkDir,
                        detail: format!(
                            "watermark '{}' declared as {} then used as {}",
                            w.name,
                            prev.slug(),
                            w.dir.slug()
                        ),
                    });
                } else {
                    self.marks[idx].hits = self.marks[idx].hits.saturating_add(w.hits);
                    self.marks[idx].last = w.last;
                    let better = match prev {
                        WatermarkDir::Maximize => w.best > self.marks[idx].best,
                        WatermarkDir::Minimize => w.best < self.marks[idx].best,
                    };
                    if better {
                        self.marks[idx].best = w.best;
                    }
                }
            } else {
                let idx = self.marks.len();
                self.mark_ix.insert(w.name.clone(), idx);
                self.marks.push(w.clone());
            }
        }
    }

    /// Evaluate every site's contract across `self`, returning all violations in registration order.
    #[must_use]
    pub fn check_all(&self) -> Vec<ReachFailure> {
        let mut out = self.mismatches.clone();
        for s in &self.sites {
            match s.kind {
                ReachKind::Always => {
                    let f = s.false_hits();
                    if f > 0 {
                        out.push(ReachFailure::Contract {
                            name: s.name.clone(),
                            kind: ReachKind::Always,
                            detail: format!("always '{}' failed {f}/{} times", s.name, s.hits),
                            breach: ReachBreach::Immediate,
                        });
                    } else if s.hits == 0 {
                        out.push(ReachFailure::Contract {
                            name: s.name.clone(),
                            kind: ReachKind::Always,
                            detail: format!(
                                "always '{}' was never evaluated (vacuous pass prevented)",
                                s.name
                            ),
                            breach: ReachBreach::EndOfRun,
                        });
                    }
                }
                ReachKind::AlwaysOrUnreachable => {
                    let f = s.false_hits();
                    if f > 0 {
                        out.push(ReachFailure::Contract {
                            name: s.name.clone(),
                            kind: ReachKind::AlwaysOrUnreachable,
                            detail: format!(
                                "always_or_unreachable '{}' failed {f}/{} times",
                                s.name, s.hits
                            ),
                            breach: ReachBreach::Immediate,
                        });
                    }
                }
                ReachKind::Sometimes => {
                    if s.hits == 0 {
                        out.push(ReachFailure::Contract {
                            name: s.name.clone(),
                            kind: ReachKind::Sometimes,
                            detail: format!(
                                "sometimes '{}' was never evaluated across the campaign",
                                s.name
                            ),
                            breach: ReachBreach::EndOfRun,
                        });
                    } else if s.true_hits == 0 {
                        out.push(ReachFailure::Contract {
                            name: s.name.clone(),
                            kind: ReachKind::Sometimes,
                            detail: format!(
                                "sometimes '{}' was never true across {} evaluation(s)",
                                s.name, s.hits
                            ),
                            breach: ReachBreach::EndOfRun,
                        });
                    }
                }
                ReachKind::Reachable => {
                    if s.hits == 0 {
                        out.push(ReachFailure::Contract {
                            name: s.name.clone(),
                            kind: ReachKind::Reachable,
                            detail: format!(
                                "reachable '{}' was never reached across the campaign",
                                s.name
                            ),
                            breach: ReachBreach::EndOfRun,
                        });
                    }
                }
                ReachKind::Unreachable => {
                    if s.hits > 0 {
                        out.push(ReachFailure::Contract {
                            name: s.name.clone(),
                            kind: ReachKind::Unreachable,
                            detail: format!(
                                "unreachable '{}' was reached {} time(s)",
                                s.name, s.hits
                            ),
                            breach: ReachBreach::Immediate,
                        });
                    }
                }
            }
        }
        if let Some(first) = &self.first_failure {
            if !out.iter().any(|f| f.same_key(first)) {
                out.push(first.clone());
            }
        }
        out
    }

    /// Panic if any reachability site or configuration contract failed.
    pub fn assert_all(&self) {
        let fails = self.check_all();
        if !fails.is_empty() {
            let mut msg = String::from("reachability contract(s) failed:\n");
            for f in &fails {
                msg.push_str("  - ");
                msg.push_str(f.detail());
                msg.push('\n');
            }
            panic!("{msg}");
        }
    }

    /// Plain-text report of all tracked sites and watermarks.
    #[must_use]
    pub fn summary(&self) -> String {
        let mut out = String::new();
        for s in &self.sites {
            out.push_str(&format!(
                "{} {}: hits={} true={} false={}\n",
                s.kind.slug(),
                s.name,
                s.hits,
                s.true_hits,
                s.false_hits()
            ));
        }
        for w in &self.marks {
            out.push_str(&format!(
                "{} {}: best={} last={} hits={}\n",
                w.dir.slug(),
                w.name,
                w.best,
                w.last,
                w.hits
            ));
        }
        out
    }
}

/// Per-seed Groce swarm subset over up to 64 features, actions, or fault classes.
///
/// Encoding `0 = off` and `1 = on` lets ShortLex shrinking automatically strip unnecessary
/// features or faults from failing witnesses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SwarmMask {
    bits: u64,
    count: u8,
}

#[inline]
const fn mask_of_width(n: u8) -> u64 {
    if n == 0 {
        0
    } else if n >= 64 {
        u64::MAX
    } else {
        (1u64 << n) - 1
    }
}

impl SwarmMask {
    /// All `count` features (clamped to `0..=64`) enabled.
    #[inline]
    #[must_use]
    pub const fn all(count: u8) -> Self {
        let n = if count > 64 { 64 } else { count };
        Self {
            bits: mask_of_width(n),
            count: n,
        }
    }

    /// Construct from raw `bits`, masking off bits at or above `count` (clamped to `0..=64`).
    #[inline]
    #[must_use]
    pub const fn from_bits(bits: u64, count: u8) -> Self {
        let n = if count > 64 { 64 } else { count };
        Self {
            bits: bits & mask_of_width(n),
            count: n,
        }
    }

    /// Raw enabled bitmask.
    #[inline]
    #[must_use]
    pub const fn bits(self) -> u64 {
        self.bits
    }

    /// Total feature count (`<= 64`).
    #[inline]
    #[must_use]
    pub const fn count(self) -> u8 {
        self.count
    }

    /// Whether feature `idx` is enabled (returns `false` when `idx >= count`). Zero allocations.
    #[inline]
    #[must_use]
    pub const fn enabled(self, idx: u8) -> bool {
        idx < self.count && ((self.bits >> idx) & 1) != 0
    }

    /// Number of enabled features.
    #[inline]
    #[must_use]
    pub const fn active_count(self) -> u32 {
        self.bits.count_ones()
    }

    /// Pick an enabled feature index from `tape` (returns `None` when `active_count() == 0`).
    pub fn pick_enabled(self, tape: &mut Tape) -> Option<u8> {
        let active = self.active_count();
        if active == 0 {
            return None;
        }
        let target = tape.pick(u64::from(active)) as u32;
        let mut seen = 0u32;
        for i in 0..self.count {
            if self.enabled(i) {
                if seen == target {
                    return Some(i);
                }
                seen += 1;
            }
        }
        None
    }
}

/// Draw a non-empty Groce swarm feature mask over `count` features (`0 = off, 1 = on`).
/// If all bits draw `0` and `count > 0`, enables one chosen feature so an action mask is usable.
pub fn swarm_mask(tape: &mut Tape, count: u8) -> SwarmMask {
    let n = count.min(64);
    if n == 0 {
        return SwarmMask::all(0);
    }
    let mut bits = 0u64;
    for i in 0..n {
        if tape.bool() {
            bits |= 1u64 << i;
        }
    }
    if bits == 0 {
        let pick = tape.pick(u64::from(n)) as u8;
        bits |= 1u64 << pick;
    }
    SwarmMask::from_bits(bits, n)
}

/// Draw a Groce swarm fault mask over `count` fault classes (`0 = fault disabled`, may be all `0`
/// so fault-free runs are probed first and ShortLex shrinking strips unused faults).
pub fn swarm_fault_mask(tape: &mut Tape, count: u8) -> SwarmMask {
    let n = count.min(64);
    let mut bits = 0u64;
    for i in 0..n {
        if tape.bool() {
            bits |= 1u64 << i;
        }
    }
    SwarmMask::from_bits(bits, n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reach_tracker_enforces_all_contracts_and_prevents_vacuous_always() {
        let mut rt = ReachTracker::new();
        rt.expect(ReachKind::Always, "invariant_a");
        rt.expect(ReachKind::Sometimes, "rare_branch");
        rt.expect(ReachKind::Reachable, "recovery_done");
        assert!(!rt.failed());
        // Before any hit, all three expected contracts fail at end of run.
        let end_fails = rt.check_all();
        assert_eq!(end_fails.len(), 3);

        // Satisfy all three + watermarks.
        assert!(rt.always("invariant_a", true));
        assert!(rt.sometimes("rare_branch", true));
        rt.reachable("recovery_done");
        assert!(rt.maximize("depth", 5));
        assert!(!rt.maximize("depth", 3));
        assert!(rt.maximize("depth", 9));
        assert!(rt.minimize("slack", 4));
        assert!(rt.minimize("slack", 1));
        assert!(rt.check_all().is_empty());
        assert_eq!(rt.watermark("depth").unwrap().best, 9);
        assert_eq!(rt.watermark("slack").unwrap().best, 1);

        // Hitting Unreachable or false Always fires immediately.
        let mut rt2 = ReachTracker::new();
        rt2.unreachable("impossible");
        assert!(rt2.failed());
        assert!(matches!(
            rt2.immediate_failure(),
            Some(ReachFailure::Contract {
                kind: ReachKind::Unreachable,
                breach: ReachBreach::Immediate,
                ..
            })
        ));

        // Conflicting site kinds record a Mismatch.
        let mut rt3 = ReachTracker::new();
        rt3.expect(ReachKind::Always, "dup");
        rt3.sometimes("dup", true);
        assert!(rt3.failed());
        assert!(matches!(
            rt3.immediate_failure(),
            Some(ReachFailure::Mismatch {
                mismatch: ReachMismatch::SiteKind,
                ..
            })
        ));

        // Sometimes evaluated > 0 times but never true fails at check_all().
        let mut rt4 = ReachTracker::new();
        assert!(!rt4.sometimes("never_true", false));
        assert!(!rt4.sometimes("never_true", false));
        assert!(!rt4.failed(), "sometimes must not fail mid-trial");
        let fails4 = rt4.check_all();
        assert_eq!(fails4.len(), 1);
        assert!(matches!(
            fails4[0],
            ReachFailure::Contract {
                kind: ReachKind::Sometimes,
                breach: ReachBreach::EndOfRun,
                ..
            }
        ));

        // AlwaysOrUnreachable passes when unreached and fails immediately when false.
        let mut rt5 = ReachTracker::new();
        rt5.expect(ReachKind::AlwaysOrUnreachable, "opt_inv");
        assert_eq!(rt5.check_all().len(), 0);
        assert!(!rt5.always_or_unreachable("opt_inv", false));
        assert!(matches!(
            rt5.immediate_failure(),
            Some(ReachFailure::Contract {
                kind: ReachKind::AlwaysOrUnreachable,
                breach: ReachBreach::Immediate,
                ..
            })
        ));

        // Merge combines counts, watermarks, and detects WatermarkDir mismatches.
        let mut a = ReachTracker::new();
        a.maximize("depth", 3);
        let mut b = ReachTracker::new();
        b.minimize("depth", 1);
        a.merge(&b);
        assert!(matches!(
            a.immediate_failure(),
            Some(ReachFailure::Mismatch {
                mismatch: ReachMismatch::WatermarkDir,
                ..
            })
        ));
    }

    #[test]
    fn swarm_masks_respect_width_and_zeros_fault_mask() {
        let mut z = Tape::zeros();
        let faults = swarm_fault_mask(&mut z, 8);
        assert_eq!(faults.bits(), 0);
        assert_eq!(faults.active_count(), 0);

        let mut t = Tape::fresh(42);
        let m = swarm_mask(&mut t, 6);
        assert!(m.active_count() >= 1);
        assert!(m.bits() < (1 << 6));
        let picked = m.pick_enabled(&mut t).expect("non-empty mask picks one");
        assert!(m.enabled(picked));
    }
}
