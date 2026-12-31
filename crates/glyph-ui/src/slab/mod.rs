//! Retained Structure-of-Arrays (SoA) 2D UI layout slab with `col_rev`/`row_rev` incremental
//! subtree memoization and zero-allocation warm re-solving.
//!
//! Adapted from `anomalyco/blood` (`pkg/ui/slab/`, MIT License — see `NOTICE`): stores UI tree
//! topology, layout constraints ([`crate::layout::Walk`], [`crate::layout::Flow`],
//! [`crate::layout::Align`], [`crate::layout::Edges`], `gap`, `intrinsic`), computed rectangles,
//! `col_rev`/`row_rev` revision stamps, and dirty flags in parallel flat columns backed by
//! reusable scratch buffers so warm layout passes perform zero heap allocations while maintaining
//! exact parity with [`crate::layout::solve_layout`].

mod layout;
mod memo;
mod storage;

#[cfg(test)]
mod tests;

pub use memo::{is_exact_64, SolveStats};
pub use storage::{DirtyFlags, NodeId, UiSlab};
