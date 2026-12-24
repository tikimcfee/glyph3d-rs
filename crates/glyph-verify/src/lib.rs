//! `glyph-verify` — zero-dependency formal verification and deterministic testing suite.
//!
//! Adapted from `anomalyco/blood` (`pkg/verify` and `std/tape.blood`, MIT License — see `NOTICE`).
//!
//! ## Intent
//! `glyph-verify` exists so Stage's stateful protocols and pure state machines can prove they
//! stay correct under every event ordering, link fault, and crash boundary — handing back a
//! compact, deterministic `bt1_` token that replays any failure without sleeps or flakiness. It is
//! also the verification foundation that makes Wave 4's pure-Rust `glyph-vt` rewrite safe.
//!
//! When writing suites with this crate:
//! - Drive **real production code** (either pure sans-IO functions/state machines directly, or a
//!   thin real-vs-simulated I/O trait seam — never stand-in copies that drift from production).
//! - Keep **one promise per test, named for the promise**, putting the verification method in the
//!   test's doc comment.
//!
//! ## Engines included
//! - [`tape`]: deterministic recorded choice [`Tape`] + `bt1_` replay token codec.
//! - [`shrink`]: pull-based ShortLex + ddmin [`ShrinkCursor`].
//! - [`reach`]: zero-ambient-state Antithesis [`ReachTracker`] + 64-bit Groce [`SwarmMask`].
//! - [`pbt`]: property testing ([`property`]/[`check`]), differential comparison
//!   ([`compare`]/[`check_compare`]), and reachability simulations ([`simulate`]).
//! - [`break_gate`]: fail-first counterfactual mutation gate ([`breaks`]/[`assert_all_break`]).
//! - [`model`]: unified [`Model`], [`Symmetric`], [`Named`], [`Spec`], [`FailureId`], [`Witness`],
//!   and [`Proof`] vocabulary.
//! - [`space`]: exhaustive BFS exploration with shortest-path traces & certified symmetry folding.
//! - [`liveness`]: iterative Tarjan SCC temporal liveness under Weak/Strong fairness.
//! - [`conform`]: exact SUT conformance replay and snapshot-based refinement checking.
//! - [`linear`]: Wing–Gong linearizability with Lowe's memo, coupled key components, and
//!   Porcupine `:info` indeterminate calls.
//! - [`conc`]: stateless DFS & DPOR concurrency exploration with sleep sets, [`RelayDetector`],
//!   and view-based [`WeakMem`].
//! - [`mermaid`]: Mermaid `stateDiagram-v2` statechart export.
//! - `sim_bridge` (optional `sim` feature, off by default so `glyph-verify` stays zero-dependency):
//!   implements `glyph_sim::ChoiceSource` for [`Tape`] plus strict-replay converters so `SimFs` /
//!   `SimNet` fault runs shrink directly into `bt1_` tokens.

#![forbid(unsafe_code)]

pub mod break_gate;
pub mod conc;
pub mod conform;
pub mod linear;
pub mod liveness;
pub mod mermaid;
pub mod model;
pub mod pbt;
pub mod reach;
pub mod shrink;
#[cfg(feature = "sim")]
pub mod sim_bridge;
pub mod space;
pub mod tape;

pub use break_gate::{
    all_break, assert_all_break, breaks, BreakOptions, BreakVerdict, SurvivedKind,
};
pub use conc::{
    count_preemptions, explore_dfs, explore_dpor, format_conc_failure, shrink_choices, ConcAccess,
    ConcConfig, ConcEvent, ConcFailure, ConcRunEnd, ConcRunResult, ConcVerdict, RelayDetector,
    RelayStatus, WeakMem, SC_OBJ,
};
pub use conform::{ConformOptions, RefineOptions, Refused, Snapshot, Sut, SweepMode};
pub use linear::{Call, LinearOptions};
pub use liveness::{Fairness, LivenessOptions, Property, Temporal};
pub use mermaid::render_statechart;
pub use model::{
    spec, Exact, FailureId, FailureKind, Folded, Model, Named, Proof, ProofStats, Spec, StopReason,
    Symmetric, SymmetryMode, TapeWitness, UnknownReason, Witness,
};
pub use pbt::{
    check, check_compare, compare, property, replay_simulate, simulate, SimOutcome, TrialOptions,
};
pub use reach::{
    swarm_fault_mask, swarm_mask, ReachBreach, ReachFailure, ReachKind, ReachMismatch, ReachSite,
    ReachTracker, SwarmMask, Watermark, WatermarkDir,
};
pub use shrink::{shortlex_less, ShrinkCursor, ShrinkStats};
#[cfg(feature = "sim")]
pub use sim_bridge::{sim_tape_to_verify_tape, tape_to_sim_replay};
pub use space::{Arrival, ExploreOptions, Explored, Space, SpaceEdge, StateId, SYM_CONCRETE_LIMIT};
pub use tape::{
    decode_token, delete_span, encode_token, replace_slot, Drift, Note, ReplayToken, Rng, Span,
    Tape, TapeMode,
};
