//! `glyph-host`: Stage, the window host (`glyph3d-stage`). A `winit` + `wgpu` app that wires
//! `glyph-wm`, `glyph-port`, `glyph-ui` and `glyph-compose` to its window providers (terminals
//! through `term-session`, 3D repos, nested Wayland apps, pixel streams), serves the
//! `ControlPort` socket and routes input. `app/` is the app, one file per subject;
//! `docs/stage.md` is the guide.

mod anim;
mod app;
mod camera_framing;
mod clipboard;
mod closing_ghost;
mod context_menu;
mod control_server;
mod cursor_trail;
mod dock;
mod drag;
#[cfg(test)]
mod examples_tests;
mod fleet_bridge;
mod fleet_spawn;
mod fuzzy;
mod guide;
mod input;
mod keybinds;
mod kill_arm;
mod launcher;
mod links;
pub mod live;
mod live_config;
mod logging;
#[cfg(target_os = "macos")]
mod macos_display_link;
mod macos_traffic_lights;
pub mod media;
mod output_sync;

#[doc(hidden)]
pub use guide::docs::{
    escape_md_cell, render_stage_keybinds_table, render_stage_settings_table, sync_guide_block,
};
pub use logging::init_stage_logging;
mod metrics;
mod palette;
mod plugin;
mod providers;
pub mod remote_scene;
mod screens;
mod settings;
mod signals;
mod spawn_modal;
mod state_store;
mod terminal_plan;
mod viewer;

use std::path::PathBuf;

/// Stage's name on disk: its folder under the state, cache and runtime directories and the
/// prefix of its per-process files. Renaming Stage starts here and at [`TERMD_CLIENT_NAME`].
pub const APP_NAME: &str = "glyph-stage";

/// The client name Stage gives g3d-termd; `agent stage` (rmuxai `display_clients`) looks for it.
pub const TERMD_CLIENT_NAME: &str = "glyph-host-stage";

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Primary modifier chord for WM keybindings (`--stage-mod`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum StageModKey {
    /// `Super` / `Cmd` (default on macOS and Linux).
    #[default]
    Super,
    /// `Ctrl+Alt` (avoids stock KDE/GNOME `Super+*` host desktop interceptions).
    CtrlAlt,
}

impl StageModKey {
    /// Canonical lowercase serialization token (`"super"` or `"ctrl-alt"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Super => "super",
            Self::CtrlAlt => "ctrl-alt",
        }
    }

    /// Platform-appropriate ASCII display label (`"Cmd"` on macOS, `"Super"` elsewhere,
    /// or `"Ctrl+Alt"`).
    #[must_use]
    pub const fn display_label_for(self, is_macos: bool) -> &'static str {
        match self {
            Self::Super => {
                if is_macos {
                    "Cmd"
                } else {
                    "Super"
                }
            }
            Self::CtrlAlt => "Ctrl+Alt",
        }
    }

    /// Display label for the current target OS (`"Cmd"` on macOS, `"Super"` elsewhere,
    /// or `"Ctrl+Alt"`).
    #[must_use]
    pub const fn display_label(self) -> &'static str {
        self.display_label_for(cfg!(target_os = "macos"))
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "super" | "meta" | "cmd" | "command" | "logo" | "win" => Ok(Self::Super),
            "ctrl-alt" | "ctrl+alt" | "ctrlalt" => Ok(Self::CtrlAlt),
            other => Err(format!(
                "invalid --stage-mod '{other}' (expected 'super' or 'ctrl-alt')"
            )),
        }
    }
}

impl Serialize for StageModKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for StageModKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Startup configuration for [`run_stage`] (the `glyph3d-stage` binary fills it from its flags).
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
    /// Whether `--stage-mod` was explicitly passed on the CLI (takes precedence over `stage.json`
    /// at boot until changed live in Settings or via `PatchConfig`).
    pub wm_mod_explicit: bool,
    /// Optional path to save/restore WM workspace & terminal session layout (`--stage-state`).
    pub state_path: Option<PathBuf>,
    /// Optional directory containing live-reloaded Stage WGSL shaders (`--stage-shader-dir`).
    pub shader_dir: Option<PathBuf>,
    /// Optional JSON live-configuration file watched via `PathWatcher` (`--stage-config`).
    pub config_path: Option<PathBuf>,
    /// Isolate config and kept live programs under `<config_dir>/instances/<ns>/`
    /// (`--stage-isolated`); seeds `stage.json` once from the base config when absent.
    pub isolated: bool,
    /// Optional explicit directory for kept live resident programs & `state.json`
    /// (`--stage-live-dir` / `GLYPH_STAGE_LIVE_DIR`).
    pub live_dir: Option<PathBuf>,
    /// Active persistent Stage session log file path (`--stage-log` / `GLYPH_STAGE_LOG`), if enabled.
    pub log_path: Option<PathBuf>,
    /// Explicitly opt in to dev-only Tier-2 `cdylib` hot-reload (`--stage-dev-plugins`).
    pub dev_plugins: bool,
    /// Allowlisted directory for Tier-2 dev `cdylib` artifacts (`--stage-plugin-dir`).
    pub plugin_dir: Option<PathBuf>,
    /// Optional initial/watched Tier-2 UI chrome `cdylib` path (`--stage-ui-plugin`).
    pub ui_plugin: Option<PathBuf>,
    /// Start in perspective 3D mode instead of orthographic WM mode.
    pub initial_perspective: bool,
    /// Take synthetic input over the control socket (`--stage-allow-input-injection`). Off, an
    /// `input` command is refused: a synthetic key reaches the focused terminal as a typed one.
    pub allow_input_injection: bool,
    /// Initial logical window size.
    pub window_size: (u32, u32),
}

impl Default for StageOptions {
    fn default() -> Self {
        Self {
            termd_ns: "default".to_owned(),
            repo_dir: None,
            control_socket: None,
            surface_socket: None,
            wayland_display: None,
            launch_apps: Vec::new(),
            wm_mod: StageModKey::Super,
            wm_mod_explicit: false,
            state_path: None,
            shader_dir: None,
            config_path: None,
            isolated: false,
            live_dir: None,
            log_path: None,
            dev_plugins: false,
            plugin_dir: None,
            ui_plugin: None,
            initial_perspective: false,
            allow_input_injection: false,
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
    app::run_stage_app(opts)?;
    // A live edit that could not land in place: the event loop has left through its normal
    // exit (layout saved), so this replaces the process. Returns when no restart is due.
    live::tree::restart_if_due();
    Ok(())
}
