//! layout_hyper.rs — Ultra-fast parallel pure-Rust layout engine.
//!
//! Direct-to-arena streaming layout with Rayon parallelism:
//! - Zero SoA 52 B/byte intermediate heap allocations
//! - Zero intermediate GlyphRecord wire materialization
//! - Cache-resident register evaluation of positions, wrap, and pagination
//! - Parallel execution across files

mod types;
pub use types::{ChunkPrepass, ItemPrepass, Pass2DeviceOutput, SendPtr};

pub(crate) mod char_resolve;
pub(crate) mod chunk;
pub(crate) mod tab_stop;

mod emit;
mod engine;
mod page;
mod pass1;
mod pass1_aggregate;
mod pass1_atlas;
mod pass2_device;
mod pass2_host;
mod rederive;

#[cfg(test)]
mod tests;

pub(crate) use engine::device_pass2_derived_on_host;
pub use engine::{
    derived_lane_overflow, layout_hyper_with_font, prefetch_hyper, prefetch_hyper_with_trie,
    HyperLayout,
};
pub use pass1::{PrefetchedHyperData, PrepassAggregate};
pub use pass1_atlas::Pass1MissStats;
pub use pass2_host::layout_pass2_host;
pub use rederive::{rederive_item_records, resolve_spans_to_slot_colors};
