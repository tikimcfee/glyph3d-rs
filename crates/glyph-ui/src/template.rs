//! Zero-dependency declarative [`UiTemplate`] HUD cards and step-bounded [`ProbeExpr`] /
//! [`ProbeRule`] live telemetry alert engine (Stage Tier 3a).
//!
//! Designed for sub-millisecond live authoring over `ControlPort` / `stagectl` without invoking
//! a compiler: all expressions and templates are strictly bounded in length, nesting depth, node
//! count, and evaluation steps so malformed input can never panic or stall a 120 Hz render loop.

mod expr_eval;
mod expr_parse;
mod probe;
mod render;
mod schema;

#[cfg(test)]
mod tests;

pub use expr_eval::{ProbeExpr, ProbeValue};
pub use probe::{
    interpolate_template_str, validate_template_str, CompiledProbe, ProbeEval, ProbeRule,
    ProbeSeverity, ProbeStatus,
};
pub use schema::{
    validate_hit_id, validate_identifier, ColorRef, ColorSpec, TemplateAnchor, TemplateNode,
    UiTemplate, MAX_EXPR_DEPTH, MAX_EXPR_LEN, MAX_EXPR_STEPS, MAX_EXPR_STRING_BYTES,
    MAX_HIT_ID_LEN, MAX_INTERP_OUTPUT_BYTES, MAX_INTERP_SEGMENTS, MAX_TEMPLATE_DEPTH,
    MAX_TEMPLATE_ID_LEN, MAX_TEMPLATE_NODES, MAX_TEMPLATE_STR_BYTES,
};
