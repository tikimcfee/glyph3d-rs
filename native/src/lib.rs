//! glyph3d-native library — CLI, launch config, TUI launcher, windowed host,
//! and the documented facade linked by `experiments/`.

pub mod agent_transcript;
pub mod cli;
pub mod launch_config;
#[cfg(feature = "launcher")]
pub mod launcher;
pub mod wall;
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
