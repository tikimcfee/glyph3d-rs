//! Parallel text layout engine (`HyperLayout`), layout dispatch, repo
//! walk/params/cull-block/rederive primitives, and the fixture / hyper-oracle
//! conformance tooling.
//!
//! Pure CPU/host crate — no `wgpu`, `winit`, `egui`, scene, library,
//! `layout_stack`, or agent dependencies.

pub mod fixture;
pub mod hyper_oracle;
pub mod layout;
pub mod layout_hyper;
pub mod repo;

// Internal aliases matching the paths moved modules used inside `native`.
use glyph_config as config;
use glyph_gpu::budget;
use glyph_scene_data as scene_data;
use glyph_text::{atlas, default_trie, fold, glyph_trie, text};
