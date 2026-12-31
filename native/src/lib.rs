//! glyph3d-native library — CLI, launch config, TUI launcher, windowed host,
//! and the documented facade linked by `experiments/`.

#![recursion_limit = "256"]

pub mod agent_transcript;
pub mod cli;
pub mod launch_config;
#[cfg(feature = "launcher")]
pub mod launcher;
#[cfg(feature = "windowed")]
pub mod windowed;

// ── External facade for `experiments/` (`fieldzed`, `gpu-direction/jit-text`) ──
// Both experiment binaries live outside the gated workspace and link
// `glyph3d-native` as their single renderer entry point. Everything inside
// this crate imports the underlying workspace crates directly; these
// re-exports exist solely to keep `experiments/`'s import surface intact.
pub use glyph_engine::glyph_scene;
#[cfg(feature = "wgpu")]
pub use glyph_engine::offscreen;
pub use glyph_engine::{build_scene_from_staged, Op, SceneChoice, SceneCullOptions};
#[cfg(feature = "wgpu")]
pub use glyph_gpu::gpu;
pub use glyph_layout::layout;
pub use glyph_scene_data::seam;
pub use glyph_text::{atlas, default_emoji_sheet, fold};

/// Repository loading surface re-exported for `experiments/fieldzed`.
pub mod repo {
    pub use glyph_engine::repo::load_items;
    pub use glyph_layout::repo::{RepoLayoutMode, RepoParams, Strategy, WalkResult};
    pub use glyph_scene_data::layout_types::RepoFile;
}
