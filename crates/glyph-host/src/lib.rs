//! `glyph-host` — thin cross-platform OS display host (`winit` + `wgpu`) wiring
//! `glyph-wm`, `glyph-port`, `glyph-ui`, and `glyph-compose` with live terminal
//! (`term-session` + `g3d-termd`) and 3D Repo (`glyph-engine`) surface providers,
//! a Unix-socket `ControlPort` server, and ray-plane input routing.

pub mod anim;
pub mod app;
pub mod clipboard;
pub mod control_server;
pub mod dock;
pub mod drag;
pub mod fleet_bridge;
pub mod input;
pub mod keybinds;
pub mod launcher;
pub mod live_config;
pub mod metrics;
pub mod palette;
pub mod plugin;
pub mod providers;
pub mod screens;
pub mod settings;
pub mod state_store;

use std::path::PathBuf;

/// Primary modifier chord for WM keybindings (`--stage-mod`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StageModKey {
    /// `Super` / `⌘` (default on macOS and bare/non-clashing Linux desktops).
    #[default]
    Super,
    /// `Ctrl+Alt` (avoids KDE/GNOME `Super+E`/`Super+P` host desktop interceptions).
    CtrlAlt,
}

impl StageModKey {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "super" | "meta" | "cmd" | "logo" => Ok(Self::Super),
            "ctrl-alt" | "ctrl+alt" | "ctrlalt" => Ok(Self::CtrlAlt),
            other => Err(format!(
                "invalid --stage-mod '{other}' (expected 'super' or 'ctrl-alt')"
            )),
        }
    }
}

/// Startup configuration for `glyph3d-native --stage`.
#[derive(Clone, Debug)]
pub struct StageOptions {
    /// `g3d-termd` namespace to attach live terminals from.
    pub termd_ns: String,
    /// Optional repository directory to open as a live 3D `glyph-engine` Repo window.
    pub repo_dir: Option<PathBuf>,
    /// Optional path for the Unix-socket `ControlPort` server.
    pub control_socket: Option<PathBuf>,
    /// Optional path for the Unix-socket out-of-process SHM `SurfacePort` (`FrameRing`) server.
    pub surface_socket: Option<PathBuf>,
    /// Optional nested Wayland socket name (`None` = auto on Linux, `Some("none")` = disabled).
    pub wayland_display: Option<String>,
    /// Optional app commands to launch into the nested Wayland compositor on boot.
    pub launch_apps: Vec<String>,
    /// Primary WM modifier (`super` or `ctrl-alt` to avoid KDE `Super` clashes).
    pub wm_mod: StageModKey,
    /// Optional path to save/restore WM workspace & terminal session layout (`--stage-state`).
    pub state_path: Option<PathBuf>,
    /// Optional directory containing live-reloaded Stage WGSL shaders (`--stage-shader-dir`).
    pub shader_dir: Option<PathBuf>,
    /// Optional JSON live-configuration file watched via `PathWatcher` (`--stage-config`).
    pub config_path: Option<PathBuf>,
    /// Explicitly opt in to dev-only Tier-2 `cdylib` hot-reload (`--stage-dev-plugins`).
    pub dev_plugins: bool,
    /// Allowlisted directory for Tier-2 dev `cdylib` artifacts (`--stage-plugin-dir`).
    pub plugin_dir: Option<PathBuf>,
    /// Optional initial/watched Tier-2 UI chrome `cdylib` path (`--stage-ui-plugin`).
    pub ui_plugin: Option<PathBuf>,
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
            surface_socket: None,
            wayland_display: None,
            launch_apps: Vec::new(),
            wm_mod: StageModKey::Super,
            state_path: None,
            shader_dir: None,
            config_path: None,
            dev_plugins: false,
            plugin_dir: None,
            ui_plugin: None,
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
