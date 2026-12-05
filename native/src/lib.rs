//! glyph3d-native library — core engine for glyph layout, text parsing, and GPU rendering.

pub mod agent_transcript;
pub mod cli;
pub mod launch_config;
#[cfg(feature = "launcher")]
pub mod launcher;
pub mod library;
pub mod wall;
#[cfg(feature = "windowed")]
pub mod windowed;

pub use agent_scene::{revision, spatial_scene};
pub use glyph_config as config;
#[cfg(feature = "wgpu")]
pub use glyph_engine::offscreen;
pub use glyph_engine::{
    build_scene, build_scene_from_staged, build_scene_from_staged_mode,
    build_scene_from_staged_probed, build_scene_probed, build_scene_with_options, build_text_scene,
    CachedAgentSession, PlacedText, Prefetch, SceneChoice, SceneCullOptions, SceneLoad,
};
pub use glyph_engine::{glyph_scene, layout_stack, relayout, repo, scene, text_scene};
#[cfg(feature = "wgpu")]
pub use glyph_gpu::gpu;
pub use glyph_gpu::{budget, OFFSCREEN_HEIGHT, OFFSCREEN_WIDTH};
pub use glyph_layout::{fixture, hyper_oracle, layout, layout_hyper};
pub use glyph_scene_data as scene_data;
pub use glyph_scene_data::{seam, views};
pub use glyph_text::{
    atlas, atlas_dir, default_emoji_sheet, default_trie, float_tables, fold, glyph_trie,
    repo_assets_dir, resolve_emoji_sheet, resolve_runtime_asset, resolve_runtime_asset_with,
};

pub mod text {
    pub use crate::text_scene::StagedText;
    pub use glyph_text::text::*;
}

pub use cli::{apply_op, Op};
pub use glyph_scene::{CameraMode, GlyphScene};
#[cfg(feature = "wgpu")]
pub use gpu::GpuContext;
pub use layout::{LayoutEngine, LayoutGlyphs, VerifyLayout};
#[cfg(feature = "wgpu")]
pub use scene::SceneRenderer;
pub use scene::{DemoScene, SceneLike};
pub use scene_data::parse_verb;

/// Display name set on `NSProcessInfo` before winit builds the macOS application menu.
pub const WALL_MACOS_APP_NAME: &str = "Glyph3D Wall";

/// Set macOS `NSProcessInfo.processName` so winit 0.30's default application menu
/// (`About …`, `Hide …`, `Quit …`) and standard About panel show `name` rather
/// than the binary filename (`glyph3d-native`). Must run before `EventLoop::build`.
#[cfg(all(feature = "windowed", target_os = "macos"))]
pub fn set_macos_process_name(name: &str) {
    let ns_name = objc2_foundation::NSString::from_str(name);
    // SAFETY: Foundation documents `setProcessName:` as unsynchronised against
    // concurrent readers of `processName`; callers run this once at startup
    // before spawning worker threads or creating winit's `EventLoop`.
    unsafe {
        objc2_foundation::NSProcessInfo::processInfo().setProcessName(&ns_name);
    }
}
