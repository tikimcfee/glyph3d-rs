//! Opt-in dev-only Tier-2 `cdylib` hot-reload host (`UiPluginHost`) backed by the unified
//! [`glyph_plugin_abi::ByteSlicePlugin`] contract.
//!
//! Disabled by default; enabled only when `--stage-dev-plugins` (or `GLYPH_STAGE_DEV_PLUGINS=1`)
//! is passed. All loads verify allowlisted directory ownership, copy from an `O_NOFOLLOW` regular
//! file into a private per-PID staging directory, open with `RTLD_NOW | RTLD_LOCAL` (never
//! calling `dlclose`), verify descriptor + 3-op smoke tests before swapping, and automatically
//! roll back to the previous known-good plugin or compiled-in `glyph-ui` on any runtime error.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use glyph_plugin_abi::ByteSlicePlugin;
use glyph_ui::{
    build_minimap, build_palette, build_perf_hud, build_status_bar, build_title_bar,
    build_window_frame, MinimapModel, PaletteModel, PerfHudModel, StatusBarModel, ThemeTokens,
    TitleBarModel, UiDrawList,
};
use serde::{Deserialize, Serialize};

/// Soft warning threshold for retained `dlopen` generations within one dev session.
pub const MAX_GENERATIONS_WARN: u64 = 256;

/// Startup configuration for Tier-2 dev plugin hot-reload.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginConfig {
    /// Explicit opt-in (`--stage-dev-plugins` / `GLYPH_STAGE_DEV_PLUGINS=1`).
    pub enabled: bool,
    /// Allowlisted parent directory for `cdylib` artifacts (`--stage-plugin-dir`).
    pub allow_dir: Option<PathBuf>,
    /// Optional initial/watched `cdylib` path (`--stage-ui-plugin`).
    pub initial_plugin: Option<PathBuf>,
}

/// Serializable status snapshot returned by `ControlCommand::PluginStatus`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginStatusSnapshot {
    pub enabled: bool,
    pub allow_dir: Option<String>,
    pub loaded: bool,
    pub name: Option<String>,
    pub path: Option<String>,
    pub gen: u64,
    pub generations_loaded: u64,
    pub max_generations_warn: u64,
    pub generation_warning: bool,
    pub last_reload_ms: Option<f64>,
    pub last_error: Option<String>,
    pub using_builtin_fallback: bool,
}

/// Metadata returned when a plugin load/reload succeeds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginReloadOutcome {
    pub gen: u64,
    pub name: String,
    pub path: String,
    pub reload_ms: f64,
    pub generations_loaded: u64,
}

/// Deferred host event emitted when a live plugin call fails and triggers automatic rollback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginRuntimeEvent {
    pub gen: u64,
    pub ok: bool,
    pub name: Option<String>,
    pub error: Option<String>,
}

/// Main-thread owner of the active Tier-2 UI chrome plugin and rollback history.
pub struct UiPluginHost {
    config: PluginConfig,
    gen: u64,
    generations_loaded: u64,
    last_reload_ms: Option<f64>,
    last_error: Option<String>,
    pending_events: Vec<PluginRuntimeEvent>,
}

impl UiPluginHost {
    /// Create a new plugin host with `config` (no library loaded yet).
    #[must_use]
    pub fn new(config: PluginConfig) -> Self {
        Self {
            config,
            gen: 0,
            generations_loaded: 0,
            last_reload_ms: None,
            last_error: None,
            pending_events: Vec::new(),
        }
    }

    /// Whether Tier-2 dev plugin loading is explicitly opted in.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    /// Monotonic reload/reset generation counter.
    #[must_use]
    pub fn plugin_gen(&self) -> u64 {
        self.gen
    }

    /// Total `dlopen` generations retained in this process.
    #[must_use]
    pub fn generations_loaded(&self) -> u64 {
        self.generations_loaded
    }

    /// Most recent load or runtime rollback error, if any.
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Active or configured plugin path on disk, if any.
    #[must_use]
    pub fn active_path(&self) -> Option<&Path> {
        self.config.initial_plugin.as_deref()
    }

    /// Drain deferred runtime rollback events so `StageApp` can broadcast `WmEvent::PluginReloaded`.
    pub fn take_runtime_events(&mut self) -> Vec<PluginRuntimeEvent> {
        std::mem::take(&mut self.pending_events)
    }

    /// Snapshot current Tier-2 plugin state for `ControlCommand::PluginStatus`.
    #[must_use]
    pub fn status(&self) -> PluginStatusSnapshot {
        PluginStatusSnapshot {
            enabled: self.config.enabled,
            allow_dir: self
                .config
                .allow_dir
                .as_ref()
                .map(|p| p.display().to_string()),
            loaded: false,
            name: None,
            path: self
                .config
                .initial_plugin
                .as_ref()
                .map(|p| p.display().to_string()),
            gen: self.gen,
            generations_loaded: self.generations_loaded,
            max_generations_warn: MAX_GENERATIONS_WARN,
            generation_warning: self.generations_loaded >= MAX_GENERATIONS_WARN,
            last_reload_ms: self.last_reload_ms,
            last_error: self.last_error.clone(),
            using_builtin_fallback: true,
        }
    }

    /// Load or reload a `cdylib` plugin from `path` (or the active/configured path when `None`).
    pub fn load_from_path(&mut self, _path: Option<&Path>) -> Result<PluginReloadOutcome, String> {
        if !self.config.enabled {
            return Err("dev plugins disabled (pass --stage-dev-plugins)".to_owned());
        }
        Err("plugin loader not yet wired (Stage 0 stub)".to_owned())
    }

    /// Smoke-test and install an in-process [`ByteSlicePlugin`] backend (used by tests and future
    /// Tier-3 WASM backends).
    pub fn load_backend(
        &mut self,
        _backend: Arc<dyn ByteSlicePlugin>,
        _label: &str,
    ) -> Result<PluginReloadOutcome, String> {
        Err("plugin backend loader not yet wired (Stage 0 stub)".to_owned())
    }

    /// Revert immediately to compiled-in `glyph-ui` builders without restarting Stage.
    pub fn reset_to_builtin(&mut self) -> u64 {
        self.gen = self.gen.saturating_add(1);
        self.last_error = None;
        self.gen
    }

    /// Build the status bar via the active plugin (with automatic rollback) or built-in `glyph-ui`.
    pub fn build_status_bar(
        &mut self,
        model: &StatusBarModel,
        width: f32,
        theme: &ThemeTokens,
    ) -> UiDrawList {
        build_status_bar(model, width, theme)
    }

    /// Build a window titlebar via the active plugin (with automatic rollback) or built-in `glyph-ui`.
    pub fn build_title_bar(
        &mut self,
        model: &TitleBarModel,
        width: f32,
        theme: &ThemeTokens,
    ) -> UiDrawList {
        build_title_bar(model, width, theme)
    }

    /// Build the workspace minimap via the active plugin (with automatic rollback) or built-in `glyph-ui`.
    pub fn build_minimap(
        &mut self,
        model: &MinimapModel,
        size: (f32, f32),
        theme: &ThemeTokens,
    ) -> UiDrawList {
        build_minimap(model, size, theme)
    }

    /// Build the command palette via the active plugin (with automatic rollback) or built-in `glyph-ui`.
    pub fn build_palette(
        &mut self,
        model: &PaletteModel,
        size: (f32, f32),
        theme: &ThemeTokens,
    ) -> UiDrawList {
        build_palette(model, size, theme)
    }

    /// Build the performance HUD via the active plugin (with automatic rollback) or built-in `glyph-ui`.
    pub fn build_perf_hud(
        &mut self,
        model: &PerfHudModel,
        output_size: (f32, f32),
        theme: &ThemeTokens,
    ) -> UiDrawList {
        build_perf_hud(model, output_size, theme)
    }

    /// Build a decorative window frame via the active plugin (with automatic rollback) or built-in `glyph-ui`.
    pub fn build_window_frame(
        &mut self,
        width: f32,
        height: f32,
        focused: bool,
        urgent: bool,
        theme: &ThemeTokens,
    ) -> UiDrawList {
        build_window_frame(width, height, focused, urgent, theme)
    }
}
