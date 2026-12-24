//! Live Stage: what Stage does when it runs as a Relax live session (`cargo glyph live`),
//! where source text handed to the running process becomes the running process.
//!
//! - [`abi_guard`]: 128-bit BLAKE3 state-ABI drift detection and ABA-proof generational handles.
//! - [`runtime`]: guest modules, each a sandboxed `std::relax::Module` (`stagectl live load`).
//! - [`store`]: the live directory, the guest sources a boot loads (`stagectl live keep`).
//! - [`tree`]: Stage's own source. Saved edits are patched in by Relax; Stage redraws, keeps
//!   the verdicts and restarts with its state when an edit cannot land in place.
//!
//! Everything that names `std::relax` sits behind `cfg(relax)`, which only Relax sets. A rustc
//! build compiles this module too and finds no live session.

pub mod abi_guard;
pub mod runtime;
pub mod store;
pub mod tree;
