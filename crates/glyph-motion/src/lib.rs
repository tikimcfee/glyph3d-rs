//! Zero-dependency closed-form analytical spring physics, easing curves with exact first
//! derivatives, and arc-length measured spline timelines.
//!
//! Algorithms and numerical formulations (rationalized overdamped roots, C2 quintic settle taper,
//! envelope upper-bound settle horizon, closed-form ease derivatives, and measured `Reach`/`Pulse`
//! timelines) are adapted from `anomalyco/blood` (`pkg/motion`, MIT License — see `NOTICE`).
//!
//! Every hot-path evaluation (`pose`, `sample`, `retarget_at`, `ease_eval`, `Reach::at`,
//! `Pulse::at`, `Pulse::when`) is allocation-free, sanitizes non-finite inputs cleanly, and is
//! frame-rate independent.

pub mod ease;
pub mod flow;
pub mod spring;
pub mod tokens;

pub use ease::{
    curve_window, ease_at, ease_eval, snap_window, whip_window, Ease, BACK_OVERSHOOT,
    EASE_SLOPE_MAX,
};
pub use flow::{FlowError, Knot, Mark, Pulse, Reach};
pub use spring::{
    advance, flat, moving, omega, pose, rest, retarget, retarget_at, sample, segment, settle_after,
    settle_within, settling, zeta, Form, Pose, Segment, Spring, Token, Value, MAX_SETTLE, TAU,
};
pub use tokens::{
    CAMERA, DRIFT, GLIDE, INSTANT, LEAD, MORPH, POP, REFLOW, SETTLE, SNAP, SWIFT, TRAIL,
};
