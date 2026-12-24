//! Core verification vocabulary: [`Model`], [`Symmetric`], [`Named`], [`Spec`], [`FailureId`],
//! [`Witness`], and [`Proof`].
//!
//! Adapted from `anomalyco/blood` (`pkg/verify/model.blood`, MIT License — see `NOTICE`).

use std::fmt;
use std::marker::PhantomData;

use crate::reach::ReachKind;

/// Finite-state specification shared across BFS exploration, temporal liveness, SUT conformance/
/// refinement, and linearizability checking.
///
/// `actions` and `check` append into caller-owned buffers so walks reuse storage without
/// allocating per state. `check` defaults to a no-op for models checked purely for deadlocks or
/// liveness.
pub trait Model<S, A> {
    /// Push all initial states into `out`.
    fn init(&self, out: &mut Vec<S>);
    /// Push all candidate actions enabled (or offered for illegal-action testing) from `state`.
    fn actions(&self, state: &S, out: &mut Vec<A>);
    /// Execute `action` from `state`, returning `None` if the action is disabled/illegal.
    fn step(&self, state: &S, action: &A) -> Option<S>;
    /// Push any safety invariant violations holding in `state` into `out` (default: none).
    fn check(&self, _state: &S, _out: &mut Vec<FailureId>) {}
}

/// Optional symmetry canonicalizer (`Spec::fold`) collapsing isomorphic states to one canonical
/// representative while certifying soundness up to `SYM_CONCRETE_LIMIT`.
pub trait Symmetric<S> {
    fn canonical(&self, state: &S) -> S;
}

/// Stable action label used in [`FailureId`] and traces so failure identity does not shift while
/// payloads shrink.
pub trait Named<A> {
    fn action_name(&self, action: &A) -> String;
}

/// Marker for exact (unfolded) state-space verification.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Exact;

/// Marker for symmetry-folded state-space verification.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Folded;

/// Type-level symmetry mode parameter on [`Spec`] and [`crate::space::Space`].
pub trait SymmetryMode<M, S>: Copy {
    const FOLDS: bool;
    fn canonical_key(model: &M, state: &S) -> Option<S>;
}

impl<M, S> SymmetryMode<M, S> for Exact {
    const FOLDS: bool = false;
    #[inline]
    fn canonical_key(_model: &M, _state: &S) -> Option<S> {
        None
    }
}

impl<M: Symmetric<S>, S> SymmetryMode<M, S> for Folded {
    const FOLDS: bool = true;
    #[inline]
    fn canonical_key(model: &M, state: &S) -> Option<S> {
        Some(model.canonical(state))
    }
}

/// Specification binding a model `M`, state `S`, action `A`, and symmetry mode `C` once so every
/// driver can be invoked cleanly as a method.
#[derive(Clone, Copy, Debug)]
pub struct Spec<M, S, A, C = Exact> {
    pub model: M,
    _marker: PhantomData<fn(S, A, C)>,
}

/// Bind `model` into an exact [`Spec`].
#[must_use]
pub fn spec<M, S, A>(model: M) -> Spec<M, S, A, Exact>
where
    M: Model<S, A>,
{
    Spec {
        model,
        _marker: PhantomData,
    }
}

impl<M, S, A> Spec<M, S, A, Exact>
where
    M: Model<S, A> + Symmetric<S>,
{
    /// Switch this specification into certified symmetry-folded mode.
    #[must_use]
    pub fn fold(self) -> Spec<M, S, A, Folded> {
        Spec {
            model: self.model,
            _marker: PhantomData,
        }
    }
}

/// Typed failure classification so callers and [`crate::break_gate::breaks`] can pin exact failure
/// kinds without fragile string matching.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FailureKind {
    Property,
    DiffDiverge,
    ConformReset,
    ConformRefused,
    ConformAccepted,
    ConformDrift,
    ConformOutput,
    ConformRestore,
    HistoryMalformed,
    Linearizability,
    InitNone,
    StepNone,
    Deadlock,
    Liveness,
    DuplicateLawBit,
    SymmetryNonIdempotent,
    SymmetrySafetyDrift,
    SymmetryDeadlockDrift,
    SymmetryTransitionDrift,
    Reach { kind: ReachKind, name: String },
    ReachSiteMismatch { name: String },
    ReachWatermarkMismatch { name: String },
    Custom(String),
}

impl FailureKind {
    /// Canonical stable string representation (`custom:` prefix prevents user-label collisions).
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::Property => "property".to_owned(),
            Self::DiffDiverge => "diff_diverge".to_owned(),
            Self::ConformReset => "conform_reset".to_owned(),
            Self::ConformRefused => "conform_refused".to_owned(),
            Self::ConformAccepted => "conform_accepted".to_owned(),
            Self::ConformDrift => "conform_drift".to_owned(),
            Self::ConformOutput => "conform_output".to_owned(),
            Self::ConformRestore => "conform_restore".to_owned(),
            Self::HistoryMalformed => "history_malformed".to_owned(),
            Self::Linearizability => "linearizability".to_owned(),
            Self::InitNone => "init_none".to_owned(),
            Self::StepNone => "step_none".to_owned(),
            Self::Deadlock => "deadlock".to_owned(),
            Self::Liveness => "liveness".to_owned(),
            Self::DuplicateLawBit => "duplicate_law_bit".to_owned(),
            Self::SymmetryNonIdempotent => "symmetry_non_idempotent".to_owned(),
            Self::SymmetrySafetyDrift => "symmetry_safety_drift".to_owned(),
            Self::SymmetryDeadlockDrift => "symmetry_deadlock_drift".to_owned(),
            Self::SymmetryTransitionDrift => "symmetry_transition_drift".to_owned(),
            Self::Reach { kind, name } => format!("reach:{}:{name}", kind.slug()),
            Self::ReachSiteMismatch { name } => format!("reach_site_mismatch:{name}"),
            Self::ReachWatermarkMismatch { name } => format!("reach_watermark_mismatch:{name}"),
            Self::Custom(label) => format!("custom:{label}"),
        }
    }
}

/// Stable failure identity `(suite, op, kind)` locked across shrinking and mutation gates.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FailureId {
    pub suite: String,
    pub op: String,
    pub kind: FailureKind,
}

impl FailureId {
    /// Construct a failure id without a suite prefix (stamped by the enclosing driver).
    #[must_use]
    pub fn new(op: impl Into<String>, kind: FailureKind) -> Self {
        Self {
            suite: String::new(),
            op: op.into(),
            kind,
        }
    }

    /// Construct a failure id tagged with `suite`.
    #[must_use]
    pub fn in_suite(suite: impl Into<String>, op: impl Into<String>, kind: FailureKind) -> Self {
        Self {
            suite: suite.into(),
            op: op.into(),
            kind,
        }
    }

    /// Convenience constructor for a custom safety invariant violation inside [`Model::check`].
    #[must_use]
    pub fn custom(op: impl Into<String>, label: impl Into<String>) -> Self {
        Self::new(op, FailureKind::Custom(label.into()))
    }

    /// Stamp `suite` onto this id if `self.suite` is empty.
    #[must_use]
    pub fn stamped(mut self, suite: &str) -> Self {
        if self.suite.is_empty() {
            self.suite = suite.to_owned();
        }
        self
    }

    /// Compact human-readable identifier (`suite::op/kind`).
    #[must_use]
    pub fn text(&self) -> String {
        if self.suite.is_empty() {
            format!("{}/{}", self.op, self.kind.text())
        } else {
            format!("{}::{}/{}", self.suite, self.op, self.kind.text())
        }
    }
}

/// Why an exhaustive exploration stopped before covering the full graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    MaxStates,
    MaxDepth,
}

impl StopReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MaxStates => "max_states",
            Self::MaxDepth => "max_depth",
        }
    }
}

/// Why a driver could not render a proof or violation (always fails closed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnknownReason {
    NoTrials,
    AllRejected,
    EmptyProperties,
    IncompleteSpace,
    BudgetExceeded,
    DriftedReplay,
    FoldedLiveness,
    InvalidSpec,
    Internal,
}

impl UnknownReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoTrials => "no_trials",
            Self::AllRejected => "all_rejected",
            Self::EmptyProperties => "empty_properties",
            Self::IncompleteSpace => "incomplete_space",
            Self::BudgetExceeded => "budget_exceeded",
            Self::DriftedReplay => "drifted_replay",
            Self::FoldedLiveness => "folded_liveness",
            Self::InvalidSpec => "invalid_spec",
            Self::Internal => "internal",
        }
    }
}

/// Coverage metrics attached to a [`Proof::Proved`] verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProofStats {
    Graph {
        states: u64,
        edges: u64,
        depth: u32,
        folded: u64,
        sccs: u64,
        fair: u64,
    },
    Linear {
        calls: u64,
        configs: u64,
        keys: u64,
    },
}

/// Replay/shrink metadata attached to a [`Witness::Tape`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TapeWitness {
    pub attempt: u64,
    pub seed: u64,
    pub draws: Vec<u64>,
    pub token: String,
    pub shrink_steps: u64,
    pub shrink_accepted: u64,
    pub shrink_exhausted: bool,
    pub notes: Vec<(String, String)>,
}

/// Counterexample trace attached to a [`Proof::Violated`] verdict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Witness<A> {
    /// Shortest action path from an initial state to a violated safety/deadlock/symmetry state.
    Trace { steps: Vec<A>, root: Option<usize> },
    /// Infinite fair counterexample: finite `stem` followed by repeating `cycle`.
    Lasso {
        stem: Vec<A>,
        cycle: Vec<A>,
        root: Option<usize>,
    },
    /// Conformance/refinement failure trace (with optional accepted stutter step indices).
    Edge {
        steps: Vec<A>,
        stutters: Vec<usize>,
        root: Option<usize>,
    },
    /// Shrunk choice-tape witness with `bt1_` replay token.
    Tape(TapeWitness),
}

impl<A> Witness<A> {
    /// Extract the `bt1_` replay token when this witness is tape-backed.
    #[must_use]
    pub fn token(&self) -> Option<&str> {
        match self {
            Self::Tape(tw) if !tw.token.is_empty() => Some(&tw.token),
            _ => None,
        }
    }
}

/// Unified verdict returned by every `glyph-verify` engine (except stateless `conc`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Proof<A> {
    /// Exhaustively proved with zero skipped states or branches.
    Proved { stats: ProofStats },
    /// Stopped early at `max_states` or `max_depth` — evidence, never a proof.
    Bounded {
        states: u64,
        edges: u64,
        depth: u32,
        reason: StopReason,
    },
    /// Randomized trials passed — evidence, never an exhaustive proof.
    Sampled { accepted: u64, rejected: u64 },
    /// Concrete counterexample found.
    Violated {
        id: FailureId,
        detail: String,
        witness: Witness<A>,
        secondary: Vec<FailureId>,
    },
    /// Inconclusive due to invalid spec, budget exhaustion, drift, or vacuous trials.
    Unknown {
        reason: UnknownReason,
        detail: String,
    },
}

impl<A: fmt::Debug> Proof<A> {
    /// Returns `true` for [`Self::Proved`].
    #[must_use]
    pub const fn is_proved(&self) -> bool {
        matches!(self, Self::Proved { .. })
    }

    /// Returns `true` for [`Self::Violated`].
    #[must_use]
    pub const fn is_violated(&self) -> bool {
        matches!(self, Self::Violated { .. })
    }

    /// Panic unless `self` is [`Self::Proved`].
    pub fn assert_proved(&self) {
        if !self.is_proved() {
            panic!(
                "verification expected Proved, got: {}",
                self.format_summary()
            );
        }
    }

    /// Panic unless `self` is [`Self::Proved`] or [`Self::Sampled`].
    pub fn assert_ok(&self) {
        if !matches!(self, Self::Proved { .. } | Self::Sampled { .. }) {
            panic!(
                "verification expected Proved/Sampled, got: {}",
                self.format_summary()
            );
        }
    }

    /// Panic unless `self` is [`Self::Violated`].
    pub fn assert_violated(&self) {
        if !self.is_violated() {
            panic!(
                "verification expected Violated, got: {}",
                self.format_summary()
            );
        }
    }

    /// Render a single compact human-readable diagnostic summary.
    #[must_use]
    pub fn format_summary(&self) -> String {
        match self {
            Self::Proved { stats } => format!("Proved({stats:?})"),
            Self::Bounded {
                states,
                edges,
                depth,
                reason,
            } => format!(
                "Bounded(states={states}, edges={edges}, depth={depth}, reason={})",
                reason.as_str()
            ),
            Self::Sampled { accepted, rejected } => {
                format!("Sampled(accepted={accepted}, rejected={rejected})")
            }
            Self::Violated {
                id,
                detail,
                witness,
                secondary,
            } => {
                let mut out = format!("Violated [{}]: {detail}", id.text());
                if let Some(tok) = witness.token() {
                    out.push_str(&format!("\n  replay token: {tok}"));
                }
                if !secondary.is_empty() {
                    out.push_str(&format!("\n  secondary failures: {}", secondary.len()));
                }
                out
            }
            Self::Unknown { reason, detail } => {
                format!("Unknown({}): {detail}", reason.as_str())
            }
        }
    }
}

/// Resolve an optional suite name with a non-empty fallback.
#[inline]
#[must_use]
pub(crate) fn resolve_suite<'a>(name: &'a str, fallback: &'a str) -> &'a str {
    if name.is_empty() {
        fallback
    } else {
        name
    }
}
