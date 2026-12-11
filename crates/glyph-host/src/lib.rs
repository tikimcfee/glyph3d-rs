//! `glyph-host` — thin cross-platform OS display host (`winit` + `wgpu`) wiring
//! `glyph-wm`, `glyph-port`, `glyph-ui`, and `glyph-compose` with live terminal
//! (`term-session` + `g3d-termd`) and 3D Repo (`glyph-engine`) surface providers,
//! a Unix-socket `ControlPort` server, and ray-plane input routing.

pub mod app;
pub mod control_server;
pub mod input;
pub mod providers;
pub mod screens;

use std::path::PathBuf;

/// Startup configuration for `glyph3d-native --stage`.
#[derive(Clone, Debug)]
pub struct StageOptions {
    /// `g3d-termd` namespace to attach live terminals from.
    pub termd_ns: String,
    /// Optional repository directory to open as a live 3D `glyph-engine` Repo window.
    pub repo_dir: Option<PathBuf>,
    /// Optional path for the Unix-socket `ControlPort` server.
    pub control_socket: Option<PathBuf>,
    /// Start in perspective 3D mode instead of orthographic WM mode.
    pub initial_perspective: bool,
    /// Initial logical window size.
    pub window_size: (u32, u32),
}

impl Default for StageOptions {
    fn default() -> Self {
        Self {
            termd_ns: "rs-stage".to_owned(),
            repo_dir: None,
            control_socket: None,
            initial_perspective: false,
            window_size: (1600, 1000),
        }
    }
}

/// Launch the `glyph-host` 3D window manager & compositor event loop.
pub fn run_stage(opts: StageOptions) -> Result<(), String> {
    log::info!(
        "glyph-host stage boot (termd_ns={}, repo={:?}, socket={:?})",
        opts.termd_ns,
        opts.repo_dir,
        opts.control_socket
    );
    app::run_stage_app(opts)
}
