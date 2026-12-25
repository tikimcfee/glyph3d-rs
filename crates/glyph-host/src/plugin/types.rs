//! Configuration, limit constants, and serializable status/event records for `plugin`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Soft warning threshold for retained `dlopen` generations within one dev session.
pub const MAX_GENERATIONS_WARN: u64 = 256;

/// Largest `cdylib` artifact the loader stages (`64 MiB`).
pub const MAX_PLUGIN_ARTIFACT_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum serialized `UiDrawList` output accepted from a UI chrome plugin op (`1 MiB`).
pub const MAX_CHROME_OUTPUT_BYTES: usize = 1024 * 1024;

/// Startup configuration for Tier-2 dev plugin hot-reload.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginConfig {
    /// Explicit opt-in (`--stage-dev-plugins`).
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
    /// 128-bit BLAKE3 ABI digest (32 lowercase hex chars) of the active plugin, if loaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abi_digest: Option<String>,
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
    /// 128-bit BLAKE3 ABI digest (32 lowercase hex chars) verified on load.
    #[serde(default)]
    pub abi_digest: String,
    pub reload_ms: f64,
    pub generations_loaded: u64,
}

/// Deferred host event emitted when a live plugin call fails and triggers automatic rollback.
///
/// `name` is the plugin that failed; `error` says what failed and what is now in effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginRuntimeEvent {
    pub gen: u64,
    pub ok: bool,
    pub name: Option<String>,
    pub error: Option<String>,
}
