//! Opt-in dev-only Tier-2 `cdylib` hot-reload host (`UiPluginHost`) backed by the unified
//! [`glyph_plugin_abi::ByteSlicePlugin`] contract.
//!
//! Disabled by default; enabled only when `--stage-dev-plugins`
//! is passed. Every load (Unix only):
//!
//! 1. validates the allowlisted directory (`--stage-plugin-dir`, else the parent of
//!    `--stage-ui-plugin`): canonical, owned by `geteuid()`, not world-writable, every ancestor
//!    owned by root or `geteuid()` and not world-writable unless a root-owned sticky directory;
//! 2. opens the artifact once with `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` inside that
//!    directory and checks the open descriptor (`fstat`: regular file, owned by `geteuid()`, not
//!    world-writable, `1..=64 MiB`);
//! 3. streams the bytes from that same descriptor into a fresh `O_CREAT | O_EXCL | O_NOFOLLOW`
//!    `0700` file in a private per-PID staging directory and renames it to a unique
//!    `ui-gen<N>.{so,dylib}` (ad-hoc `codesign`ed on macOS), so later edits to the source path
//!    can't race the load and the dynamic loader never sees a cached path;
//! 4. validates the staged ELF64/Mach-O 64 image bounds (plus a post-copy `fstat` race check)
//!    before `dlopen`ing it with `RTLD_NOW | RTLD_LOCAL` and unlinks the staged file at once
//!    (the mapping keeps the inode alive; the staged file is gone immediately even on `SIGKILL`,
//!    while the empty `<APP_NAME>-plugins-<pid>` directory in `$TMPDIR` is removed on clean Drop);
//! 5. validates the descriptor and runs three smoke invocations whose draw lists must pass
//!    [`glyph_ui::validate_draw_list`] before the candidate replaces the active plugin.
//!
//! **`dlclose` is never called.** Rust `cdylib`s on Linux glibc routinely carry
//! `STB_GNU_UNIQUE` symbols (which make glibc refuse to unload them) and register thread-local
//! destructors through `__cxa_thread_atexit_impl`; unloading such a library while any thread
//! still holds TLS from it runs destructors from unmapped code and crashes with `SIGSEGV`.
//! Every generation stays mapped until process exit, and [`MAX_GENERATIONS_WARN`] bounds how
//! many a dev session should accumulate.
//!
//! With no plugin active, every `build_*` call goes straight to the compiled-in `glyph-ui`
//! builder with zero serialization. With one active, a failed call (error code, caught panic,
//! undecodable or invalid draw list) rolls back to the previous known-good plugin, else to the
//! built-in builders, records a [`PluginRuntimeEvent`], and retries, so a frame never fails.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use glyph_plugin_abi::{ByteSlicePlugin, UiPluginOp};
use glyph_ui::{
    build_minimap, build_palette, build_perf_hud, build_title_bar, validate_draw_list,
    MinimapModel, PaletteModel, PerfHudModel, StatusBarModel, ThemeTokens, TitleBarModel,
    UiDrawList,
};
#[cfg(test)]
use glyph_ui::{build_status_bar, build_window_frame};
use serde::{Deserialize, Serialize};
use term_session::fs_watch::PathWatcher;

/// Soft warning threshold for retained `dlopen` generations within one dev session.
pub const MAX_GENERATIONS_WARN: u64 = 256;

/// Largest `cdylib` artifact the loader stages (`64 MiB`).
pub const MAX_PLUGIN_ARTIFACT_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum serialized `UiDrawList` output accepted from a UI chrome plugin op (`1 MiB`).
pub const MAX_CHROME_OUTPUT_BYTES: usize = 1024 * 1024;

/// Label reported in rollback messages when no plugin remains active.
const BUILTIN_LABEL: &str = "built-in glyph-ui";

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
///
/// `name` is the plugin that failed; `error` says what failed and what is now in effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginRuntimeEvent {
    pub gen: u64,
    pub ok: bool,
    pub name: Option<String>,
    pub error: Option<String>,
}

/// One installed plugin generation.
struct InstalledPlugin {
    backend: Arc<dyn ByteSlicePlugin>,
    name: String,
    /// Source path (`cdylib`) or caller label (`load_backend`).
    source: String,
}

/// Main-thread owner of the active Tier-2 UI chrome plugin and rollback history.
pub struct UiPluginHost {
    config: PluginConfig,
    active: Option<InstalledPlugin>,
    previous: Option<InstalledPlugin>,
    /// Last path a `cdylib` loaded successfully from (the default for a bare reload).
    last_path: Option<PathBuf>,
    gen: u64,
    generations_loaded: u64,
    last_reload_ms: Option<f64>,
    last_error: Option<String>,
    pending_events: Vec<PluginRuntimeEvent>,
    /// Whether this host ever created the per-PID staging directory (removed on drop).
    staged: bool,
}

impl UiPluginHost {
    /// Create a new plugin host with `config` (no library loaded yet).
    #[must_use]
    pub fn new(config: PluginConfig) -> Self {
        Self {
            config,
            active: None,
            previous: None,
            last_path: None,
            gen: 0,
            generations_loaded: 0,
            last_reload_ms: None,
            last_error: None,
            pending_events: Vec::new(),
            staged: false,
        }
    }

    /// Whether Tier-2 dev plugin loading is explicitly opted in.
    #[cfg(test)]
    pub(crate) fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    /// Monotonic reload/reset/rollback generation counter.
    #[must_use]
    pub fn plugin_gen(&self) -> u64 {
        self.gen
    }

    /// Total plugin generations installed in this process (each `cdylib` one stays mapped).
    #[must_use]
    pub fn generations_loaded(&self) -> u64 {
        self.generations_loaded
    }

    /// Most recent load or runtime rollback error, if any.
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Name of the active plugin, or `None` when the built-in builders are in use.
    #[must_use]
    pub fn active_name(&self) -> Option<&str> {
        self.active.as_ref().map(|p| p.name.as_str())
    }

    /// Path a bare reload would load: the last successfully loaded path, else the configured
    /// `--stage-ui-plugin`.
    #[must_use]
    pub fn active_path(&self) -> Option<&Path> {
        self.last_path
            .as_deref()
            .or(self.config.initial_plugin.as_deref())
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
            loaded: self.active.is_some(),
            name: self.active.as_ref().map(|p| p.name.clone()),
            path: match &self.active {
                Some(p) => Some(p.source.clone()),
                None => self.active_path().map(|p| p.display().to_string()),
            },
            gen: self.gen,
            generations_loaded: self.generations_loaded,
            max_generations_warn: MAX_GENERATIONS_WARN,
            generation_warning: self.generations_loaded >= MAX_GENERATIONS_WARN,
            last_reload_ms: self.last_reload_ms,
            last_error: self.last_error.clone(),
            using_builtin_fallback: self.active.is_none(),
        }
    }

    /// Load or reload a `cdylib` plugin from `path` (or the active/configured path when `None`).
    ///
    /// On any failure the active plugin is left untouched, the error is recorded in
    /// [`Self::last_error`], and `Err` is returned.
    pub fn load_from_path(&mut self, path: Option<&Path>) -> Result<PluginReloadOutcome, String> {
        if !self.config.enabled {
            return Err("dev plugins disabled (pass --stage-dev-plugins)".to_owned());
        }
        let started = Instant::now();
        match self.load_cdylib(path) {
            Ok((backend, target)) => {
                let source = target.display().to_string();
                self.last_path = Some(target);
                Ok(self.install(backend, source, started, false))
            }
            Err(e) => {
                log::warn!("stage ui plugin: load failed: {e}");
                self.last_error = Some(e.clone());
                Err(e)
            }
        }
    }

    #[cfg(unix)]
    fn load_cdylib(
        &mut self,
        path: Option<&Path>,
    ) -> Result<(Arc<dyn ByteSlicePlugin>, PathBuf), String> {
        let target = path
            .map(Path::to_path_buf)
            .or_else(|| self.active_path().map(Path::to_path_buf))
            .ok_or_else(|| "no plugin path given and no --stage-ui-plugin configured".to_owned())?;
        let allow_dir =
            match (&self.config.allow_dir, &self.config.initial_plugin) {
                (Some(dir), _) => dir.clone(),
                (None, Some(initial)) => match initial.parent() {
                    Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
                    _ => PathBuf::from("."),
                },
                (None, None) => return Err(
                    "no plugin allowlist directory: pass --stage-plugin-dir or --stage-ui-plugin"
                        .to_owned(),
                ),
            };
        self.staged = true;
        let mut did_dlopen = false;
        let loaded = unix_loader::load(&target, &allow_dir, &mut did_dlopen);
        if did_dlopen {
            // Every successful `dlopen` remains mapped forever (no `dlclose`), even if descriptor
            // validation or smoke checks reject it below — count it toward the generation budget.
            self.record_mapped_generation();
        }
        let plugin = loaded?;
        let backend: Arc<dyn ByteSlicePlugin> = Arc::new(plugin);
        smoke_test(backend.as_ref())?;
        Ok((backend, target))
    }

    #[cfg(not(unix))]
    fn load_cdylib(
        &mut self,
        _path: Option<&Path>,
    ) -> Result<(Arc<dyn ByteSlicePlugin>, PathBuf), String> {
        Err("dev cdylib plugins require Unix".to_owned())
    }

    /// Smoke-test and install an in-process [`ByteSlicePlugin`] backend (used by tests and future
    /// Tier-3 WASM backends). `label` is reported as the plugin's path.
    #[cfg(test)]
    pub(crate) fn load_backend(
        &mut self,
        backend: Arc<dyn ByteSlicePlugin>,
        label: &str,
    ) -> Result<PluginReloadOutcome, String> {
        let started = Instant::now();
        match smoke_test(backend.as_ref()) {
            Ok(()) => Ok(self.install(backend, label.to_owned(), started, true)),
            Err(e) => {
                let msg = format!("plugin {label} failed smoke test: {e}");
                log::warn!("stage ui plugin: {msg}");
                self.last_error = Some(msg.clone());
                Err(msg)
            }
        }
    }

    fn record_mapped_generation(&mut self) {
        self.generations_loaded = self.generations_loaded.saturating_add(1);
        if self.generations_loaded == MAX_GENERATIONS_WARN {
            log::warn!(
                "stage ui plugin: {MAX_GENERATIONS_WARN} generations loaded; every cdylib stays \
                 mapped until exit, restart Stage to reclaim them"
            );
        }
    }

    /// Install a smoke-tested candidate, keeping the old active plugin as the rollback target.
    fn install(
        &mut self,
        backend: Arc<dyn ByteSlicePlugin>,
        source: String,
        started: Instant,
        count_generation: bool,
    ) -> PluginReloadOutcome {
        let name = backend.name().to_owned();
        if let Some(old) = self.active.take() {
            self.previous = Some(old);
        }
        self.active = Some(InstalledPlugin {
            backend,
            name: name.clone(),
            source: source.clone(),
        });
        self.gen = self.gen.saturating_add(1);
        if count_generation {
            self.record_mapped_generation();
        }
        let reload_ms = started.elapsed().as_secs_f64() * 1000.0;
        self.last_reload_ms = Some(reload_ms);
        self.last_error = None;
        log::info!(
            "stage ui plugin: gen {} active: {name} ({source})",
            self.gen
        );
        PluginReloadOutcome {
            gen: self.gen,
            name,
            path: source,
            reload_ms,
            generations_loaded: self.generations_loaded,
        }
    }

    /// Revert immediately to compiled-in `glyph-ui` builders without restarting Stage.
    pub fn reset_to_builtin(&mut self) -> u64 {
        self.active = None;
        self.previous = None;
        self.gen = self.gen.saturating_add(1);
        self.last_error = None;
        self.gen
    }

    /// Run `op` on the active plugin with rollback, falling back to `builtin`.
    fn build_via<T: Serialize>(
        &mut self,
        op: UiPluginOp,
        input: &T,
        builtin: impl FnOnce() -> UiDrawList,
    ) -> UiDrawList {
        if self.active.is_none() {
            return builtin();
        }
        let bytes = match serde_json::to_vec(input) {
            Ok(bytes) => bytes,
            Err(e) => {
                // A host-side encoding failure is not the plugin's fault: no rollback.
                log::warn!("stage ui plugin: encoding {} input: {e}", op.as_str());
                return builtin();
            }
        };
        if bytes.len() > glyph_plugin_abi::MAX_PLUGIN_INPUT_BYTES {
            // Host-side oversize model payload is not a plugin fault: use built-in without rollback.
            log::warn!(
                "stage ui plugin: {} input ({} bytes) exceeds {}; using built-in",
                op.as_str(),
                bytes.len(),
                glyph_plugin_abi::MAX_PLUGIN_INPUT_BYTES
            );
            return builtin();
        }
        // Each failure pops one generation (active <- previous), so this ends in at most two
        // attempts: the active plugin, then its predecessor, then the built-in builders.
        // If a plugin output fails draw-list validation on host-supplied extreme data (e.g. a
        // >4 KiB OSC 2 title) where the compiled-in builder would also exceed the same caps,
        // fall back to built-in WITHOUT rolling back a faithful plugin.
        let mut builtin_fn = Some(builtin);
        let mut cached_fallback: Option<UiDrawList> = None;
        while let Some(active) = self.active.as_ref() {
            match call_plugin(active.backend.as_ref(), op, &bytes) {
                Ok(dl) => return dl,
                Err(e) => {
                    let fallback = cached_fallback.get_or_insert_with(|| {
                        builtin_fn.take().expect("builtin called at most once")()
                    });
                    let builtin_exceeds_caps = validate_draw_list(fallback).is_err()
                        || serde_json::to_vec(fallback)
                            .is_ok_and(|b| b.len() > MAX_CHROME_OUTPUT_BYTES);
                    if builtin_exceeds_caps {
                        log::warn!(
                            "stage ui plugin: {} input exceeds draw-list validation/size caps ({e}); \
                             using built-in without rolling back plugin",
                            op.as_str()
                        );
                        return cached_fallback.take().expect("fallback cached");
                    }
                    self.roll_back(op, &e);
                }
            }
        }
        if let Some(fb) = cached_fallback {
            fb
        } else {
            builtin_fn.take().expect("builtin available")()
        }
    }

    fn roll_back(&mut self, op: UiPluginOp, err: &str) {
        let failed = self.active.take();
        self.active = self.previous.take();
        self.gen = self.gen.saturating_add(1);
        let failed_name = failed.as_ref().map(|p| p.name.clone());
        let now = self
            .active
            .as_ref()
            .map_or(BUILTIN_LABEL, |p| p.name.as_str());
        let msg = format!(
            "plugin {} failed {}: {err}; rolled back to {now}",
            failed_name.as_deref().unwrap_or("?"),
            op.as_str()
        );
        log::warn!("stage ui plugin: gen {}: {msg}", self.gen);
        self.last_error = Some(msg.clone());
        self.pending_events.push(PluginRuntimeEvent {
            gen: self.gen,
            ok: false,
            name: failed_name,
            error: Some(msg),
        });
    }

    /// Build the status bar via the active plugin (with automatic rollback) or built-in `glyph-ui`.
    #[cfg(test)]
    pub(crate) fn build_status_bar(
        &mut self,
        model: &StatusBarModel,
        width: f32,
        theme: &ThemeTokens,
    ) -> UiDrawList {
        let input = wire::StatusBar {
            model,
            width,
            theme,
        };
        self.build_via(UiPluginOp::StatusBar, &input, || {
            build_status_bar(model, width, theme)
        })
    }

    /// Build a window titlebar via the active plugin (with automatic rollback) or built-in `glyph-ui`.
    pub fn build_title_bar(
        &mut self,
        model: &TitleBarModel,
        width: f32,
        theme: &ThemeTokens,
    ) -> UiDrawList {
        let input = wire::TitleBar {
            model,
            width,
            theme,
        };
        self.build_via(UiPluginOp::TitleBar, &input, || {
            build_title_bar(model, width, theme)
        })
    }

    /// Build the workspace minimap via the active plugin (with automatic rollback) or built-in `glyph-ui`.
    pub fn build_minimap(
        &mut self,
        model: &MinimapModel,
        size: (f32, f32),
        theme: &ThemeTokens,
    ) -> UiDrawList {
        let input = wire::Minimap { model, size, theme };
        self.build_via(UiPluginOp::Minimap, &input, || {
            build_minimap(model, size, theme)
        })
    }

    /// Build the command palette via the active plugin (with automatic rollback) or built-in `glyph-ui`.
    pub fn build_palette(
        &mut self,
        model: &PaletteModel,
        size: (f32, f32),
        theme: &ThemeTokens,
    ) -> UiDrawList {
        let input = wire::Palette { model, size, theme };
        self.build_via(UiPluginOp::Palette, &input, || {
            build_palette(model, size, theme)
        })
    }

    /// Build the performance HUD via the active plugin (with automatic rollback) or built-in `glyph-ui`.
    pub fn build_perf_hud(
        &mut self,
        model: &PerfHudModel,
        output_size: (f32, f32),
        theme: &ThemeTokens,
    ) -> UiDrawList {
        let input = wire::PerfHud {
            model,
            output_size,
            theme,
        };
        self.build_via(UiPluginOp::PerfHud, &input, || {
            build_perf_hud(model, output_size, theme)
        })
    }

    /// Build a decorative window frame via the active plugin (with automatic rollback) or built-in `glyph-ui`.
    #[cfg(test)]
    pub(crate) fn build_window_frame(
        &mut self,
        width: f32,
        height: f32,
        focused: bool,
        urgent: bool,
        theme: &ThemeTokens,
    ) -> UiDrawList {
        let input = wire::WindowFrame {
            width,
            height,
            focused,
            urgent,
            theme,
        };
        self.build_via(UiPluginOp::WindowFrame, &input, || {
            build_window_frame(width, height, focused, urgent, theme)
        })
    }
}

impl Drop for UiPluginHost {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.staged {
            unix_loader::remove_staging_dir();
        }
    }
}

/// Borrowing serializers matching `glyph_ui::plugin_wire::*Input` field for field, so the plugin
/// path encodes without cloning models (tests assert they decode as the owned wire types).
mod wire {
    use super::{
        MinimapModel, PaletteModel, PerfHudModel, StatusBarModel, ThemeTokens, TitleBarModel,
    };
    use serde::Serialize;

    #[derive(Serialize)]
    pub(super) struct StatusBar<'a> {
        pub model: &'a StatusBarModel,
        pub width: f32,
        pub theme: &'a ThemeTokens,
    }

    #[derive(Serialize)]
    pub(super) struct TitleBar<'a> {
        pub model: &'a TitleBarModel,
        pub width: f32,
        pub theme: &'a ThemeTokens,
    }

    #[derive(Serialize)]
    pub(super) struct Minimap<'a> {
        pub model: &'a MinimapModel,
        pub size: (f32, f32),
        pub theme: &'a ThemeTokens,
    }

    #[derive(Serialize)]
    pub(super) struct Palette<'a> {
        pub model: &'a PaletteModel,
        pub size: (f32, f32),
        pub theme: &'a ThemeTokens,
    }

    #[derive(Serialize)]
    pub(super) struct PerfHud<'a> {
        pub model: &'a PerfHudModel,
        pub output_size: (f32, f32),
        pub theme: &'a ThemeTokens,
    }

    #[cfg(test)]
    #[derive(Serialize)]
    pub(super) struct WindowFrame<'a> {
        pub width: f32,
        pub height: f32,
        pub focused: bool,
        pub urgent: bool,
        pub theme: &'a ThemeTokens,
    }
}

/// Invoke `op`, decode the returned `UiDrawList`, and validate it.
fn call_plugin(
    backend: &dyn ByteSlicePlugin,
    op: UiPluginOp,
    input: &[u8],
) -> Result<UiDrawList, String> {
    let bytes = backend
        .invoke(op.as_u32(), input)
        .map_err(|e| e.to_string())?;
    if bytes.len() > MAX_CHROME_OUTPUT_BYTES {
        return Err(format!(
            "{} output length {} exceeds cap {MAX_CHROME_OUTPUT_BYTES}",
            op.as_str(),
            bytes.len()
        ));
    }
    let dl: UiDrawList = serde_json::from_slice(&bytes)
        .map_err(|e| format!("{} output is not a UiDrawList: {e}", op.as_str()))?;
    validate_draw_list(&dl).map_err(|e| format!("{} output rejected: {e}", op.as_str()))?;
    Ok(dl)
}

/// Run the three canned smoke invocations a candidate must pass before it is installed.
fn smoke_test(backend: &dyn ByteSlicePlugin) -> Result<(), String> {
    let theme = ThemeTokens::default();
    let status = StatusBarModel {
        output_name: "smoke-output".into(),
        workspaces: vec![(1, "one".into(), true), (2, "two".into(), false)],
        focused_title: "smoke window".into(),
        projection_label: "ortho".into(),
        overview: false,
        window_count: 2,
        notice: Some(("smoke notice".into(), [0.3, 0.8, 0.4, 1.0])),
    };
    let title = TitleBarModel {
        window_id: 1,
        title: "smoke tab".into(),
        app_id: "smoke".into(),
        focused: true,
        urgent: false,
        tabs: vec![(1, "smoke tab".into(), true), (2, "other".into(), false)],
        status_badge: Some(("3".into(), [0.9, 0.5, 0.1, 1.0])),
    };
    let perf = PerfHudModel {
        fps: 60.0,
        frame_max_ms: 16.0,
        wake_hz: 60.0,
        phase_ms: vec![("layout".into(), 0.5)],
        gpu_passes_ms: vec![("cells".into(), 1.0)],
        rss_mib: 128.0,
        window_count: 2,
        ..PerfHudModel::default()
    };
    let cases: [(UiPluginOp, serde_json::Result<Vec<u8>>); 3] = [
        (
            UiPluginOp::StatusBar,
            serde_json::to_vec(&wire::StatusBar {
                model: &status,
                width: 1280.0,
                theme: &theme,
            }),
        ),
        (
            UiPluginOp::TitleBar,
            serde_json::to_vec(&wire::TitleBar {
                model: &title,
                width: 640.0,
                theme: &theme,
            }),
        ),
        (
            UiPluginOp::PerfHud,
            serde_json::to_vec(&wire::PerfHud {
                model: &perf,
                output_size: (1280.0, 800.0),
                theme: &theme,
            }),
        ),
    ];
    for (op, input) in cases {
        let input = input.map_err(|e| format!("encoding smoke {} input: {e}", op.as_str()))?;
        let dl = call_plugin(backend, op, &input).map_err(|e| format!("smoke {e}"))?;
        if dl.size.0 > 0.0 && dl.size.1 > 0.0 && dl.rects.is_empty() {
            return Err(format!(
                "smoke {} drew no rects on a {}x{} canvas",
                op.as_str(),
                dl.size.0,
                dl.size.1
            ));
        }
    }
    Ok(())
}

/// Event-driven watcher over the `--stage-ui-plugin` artifact (no timers, no sleeps).
///
/// The OS watch runs on [`PathWatcher`]'s thread; on Unix it signals only when the file's
/// `(dev, ino)` identity changes (atomic rename / hardlink publication, matching Cargo's artifact
/// uplift) so in-place partial writes never trigger mid-write reloads.
pub struct PluginFileWatcher {
    changed: Arc<AtomicBool>,
    _watcher: PathWatcher,
}

#[cfg(unix)]
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::metadata(path).ok()?;
    meta.is_file().then_some((meta.dev(), meta.ino()))
}

/// Pure identity-transition filter for [`PluginFileWatcher`]: returns `true` only when `next`
/// names a live file whose `(dev, ino)` differs from the previously observed identity (resetting
/// to `None` when the file disappears so remove + hardlink uplift still fires).
#[cfg(unix)]
fn identity_changed(prev: &mut Option<(u64, u64)>, next: Option<(u64, u64)>) -> bool {
    if next.is_some() && next != *prev {
        *prev = next;
        true
    } else {
        if next.is_none() {
            *prev = None;
        }
        false
    }
}

impl PluginFileWatcher {
    /// Watch `path` (when given), calling `wake` on atomic publication (inode change on Unix).
    /// Returns `None` when `path` is `None` or the OS watcher could not start.
    pub fn start(path: Option<&Path>, wake: impl Fn() + Send + Sync + 'static) -> Option<Self> {
        let path = path?.to_path_buf();
        let changed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&changed);
        #[cfg(unix)]
        let cb: Arc<dyn Fn() + Send + Sync> = {
            let watched_path = path.clone();
            let last_id = std::sync::Mutex::new(file_identity(&watched_path));
            Arc::new(move || {
                let next = file_identity(&watched_path);
                let fire = {
                    let mut guard = last_id
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    identity_changed(&mut guard, next)
                };
                if fire {
                    flag.store(true, Ordering::Release);
                    wake();
                }
            })
        };
        #[cfg(not(unix))]
        let cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            flag.store(true, Ordering::Release);
            wake();
        });
        let watcher = PathWatcher::start("stage-ui-plugin-watch", vec![path], cb)?;
        Some(Self {
            changed,
            _watcher: watcher,
        })
    }

    /// Whether the artifact changed since the last call (clears the flag).
    pub fn take_changed(&self) -> bool {
        self.changed.swap(false, Ordering::AcqRel)
    }
}

#[cfg(unix)]
mod unix_loader {
    //! Path validation, staging, and `dlopen` for Tier-2 `cdylib`s.

    use std::ffi::{c_void, CStr, CString};
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Read as _, Seek as _, SeekFrom};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    use std::path::{Component, Path, PathBuf};
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, PoisonError};

    use glyph_plugin_abi::{
        validate_descriptor_fields, ByteSlicePlugin, PluginCallError, PluginDescriptorFn,
        PluginInvokeFn, MAX_PLUGIN_ERROR_BYTES, MAX_PLUGIN_INPUT_BYTES, PLUGIN_KIND_UI_CHROME,
        RC_DECODE_ERR, RC_OK, RC_WRITE_ERR, SYMBOL_DESCRIPTOR, SYMBOL_INVOKE,
        UI_CHROME_SCHEMA_HASH,
    };

    use super::{MAX_CHROME_OUTPUT_BYTES, MAX_PLUGIN_ARTIFACT_BYTES};

    /// Serializes `dlopen`/`dlsym`/`dlerror` (`dlerror` state is not safe to interleave) and
    /// the staging directory's create/stage/unlink/remove sequence, so the directory is always
    /// empty whenever this lock is free.
    static DL_LOCK: Mutex<()> = Mutex::new(());

    /// Process-wide staged-copy counter: every copy gets a never-reused file name, so neither
    /// glibc nor dyld can hand back an already-loaded image for a new generation.
    static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

    #[cfg(target_os = "macos")]
    const DYLIB_EXT: &str = "dylib";
    #[cfg(not(target_os = "macos"))]
    const DYLIB_EXT: &str = "so";

    /// A loaded `cdylib` generation. Its library handle is deliberately not kept: it is never
    /// passed to `dlclose` (see the module header), so the mapping lives until exit.
    pub(super) struct CdylibPlugin {
        name: String,
        invoke: PluginInvokeFn,
    }

    impl ByteSlicePlugin for CdylibPlugin {
        fn name(&self) -> &str {
            &self.name
        }

        fn invoke(&self, op: u32, input: &[u8]) -> Result<Vec<u8>, PluginCallError> {
            if input.len() > MAX_PLUGIN_INPUT_BYTES {
                return Err(PluginCallError::new(
                    RC_DECODE_ERR,
                    format!(
                        "plugin input length {} exceeds limit {MAX_PLUGIN_INPUT_BYTES}",
                        input.len()
                    ),
                ));
            }
            let mut out = HostSink::new(MAX_CHROME_OUTPUT_BYTES);
            let mut err = HostSink::new(MAX_PLUGIN_ERROR_BYTES);
            // Never hand the plugin a null pointer, even for an empty input.
            let in_ptr = if input.is_empty() {
                NonNull::<u8>::dangling().as_ptr().cast_const()
            } else {
                input.as_ptr()
            };
            let rc = (self.invoke)(
                op,
                in_ptr,
                input.len(),
                (&raw mut out).cast::<c_void>(),
                host_write_sink,
                (&raw mut err).cast::<c_void>(),
                host_write_sink,
            );
            if rc != RC_OK {
                let mut message = String::from_utf8_lossy(&err.buf).into_owned();
                if message.is_empty() {
                    message = format!("plugin {} returned rc={rc}", self.name);
                }
                return Err(PluginCallError::new(rc, message));
            }
            if out.overflowed {
                return Err(PluginCallError::new(
                    RC_WRITE_ERR,
                    format!("plugin output exceeded {MAX_CHROME_OUTPUT_BYTES} bytes"),
                ));
            }
            Ok(out.buf)
        }
    }

    /// Host-owned bounded buffer behind [`host_write_sink`].
    struct HostSink {
        buf: Vec<u8>,
        cap: usize,
        overflowed: bool,
    }

    impl HostSink {
        fn new(cap: usize) -> Self {
            Self {
                buf: Vec::new(),
                cap,
                overflowed: false,
            }
        }
    }

    /// [`glyph_plugin_abi::HostWriteFn`] appending into a [`HostSink`], refusing (non-zero)
    /// anything past the sink's cap. Panic-free by construction: no indexing, no unchecked
    /// arithmetic, and allocation goes through `try_reserve` so `extend_from_slice` never
    /// reallocates.
    extern "C" fn host_write_sink(ctx: *mut c_void, ptr: *const u8, len: usize) -> i32 {
        if ctx.is_null() || (ptr.is_null() && len > 0) {
            return RC_WRITE_ERR;
        }
        // SAFETY: `ctx` is the `&mut HostSink` that `CdylibPlugin::invoke` passed for this
        // call; it outlives the call and nothing else touches it while the plugin runs.
        let sink = unsafe { &mut *ctx.cast::<HostSink>() };
        if len > sink.cap.saturating_sub(sink.buf.len()) {
            sink.overflowed = true;
            return RC_WRITE_ERR;
        }
        if len == 0 {
            return RC_OK;
        }
        if sink.buf.try_reserve(len).is_err() {
            sink.overflowed = true;
            return RC_WRITE_ERR;
        }
        // SAFETY: the ABI contract makes `ptr[..len]` readable for the duration of this
        // callback; `ptr` is non-null (checked above) and `len > 0`.
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
        sink.buf.extend_from_slice(bytes);
        RC_OK
    }

    fn staging_dir() -> PathBuf {
        std::env::temp_dir().join(format!(
            "{}-plugins-{}",
            crate::APP_NAME,
            std::process::id()
        ))
    }

    /// Entries in the staging directory, read while no load is in flight.
    #[cfg(test)]
    pub(super) fn staged_entries() -> Vec<PathBuf> {
        let _guard = DL_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        fs::read_dir(staging_dir())
            .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).collect())
            .unwrap_or_default()
    }

    /// Remove the per-PID staging directory (empty whenever [`DL_LOCK`] is free).
    pub(super) fn remove_staging_dir() {
        let _guard = DL_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        match fs::remove_dir(staging_dir()) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => log::warn!("stage ui plugin: removing staging dir: {e}"),
        }
    }

    /// Validate `target` under `allow_dir`, stage a private copy, bounds-check the binary image,
    /// `dlopen` it, and check its descriptor. Sets `*did_dlopen = true` as soon as `dlopen`
    /// succeeds (since the mapping stays alive even if descriptor validation subsequently fails).
    pub(super) fn load(
        target: &Path,
        allow_dir: &Path,
        did_dlopen: &mut bool,
    ) -> Result<CdylibPlugin, String> {
        let euid = local_sock::current_euid();
        let canon_allow = validate_allow_dir(allow_dir, euid)?;
        let (file, meta) = open_artifact(target, &canon_allow, euid)?;

        let staging = staging_dir();
        let (descriptor, invoke) = {
            // Hold `DL_LOCK` across the entire stage -> validate -> codesign -> dlopen -> unlink
            // lifecycle so `staging_dir()` is strictly empty whenever `DL_LOCK` is free (including
            // under multi-threaded `cargo test`).
            let _guard = DL_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
            local_sock::ensure_socket_dir(&staging, euid)
                .map_err(|e| format!("plugin staging dir {}: {e}", staging.display()))?;
            let staged = stage_copy(&file, &meta, &staging)?;
            drop(file);

            // Validate binary headers/segments/tables before `dlopen` (prevents SIGBUS/SIGSEGV on
            // truncated or zero-filled images). Note: in-place writes during `stagectl plugin
            // reload` are unsupported; publish plugins atomically (rename/hardlink).
            if let Err(e) = validate_staged_binary(&staged, meta.len()) {
                let _ = fs::remove_file(&staged);
                return Err(e);
            }

            #[cfg(target_os = "macos")]
            if let Err(e) = codesign(&staged) {
                let _ = fs::remove_file(&staged);
                return Err(e);
            }

            let opened = dlopen_now_local(&staged);
            // The mapping (if any) keeps the inode alive; the name must not outlive this lock.
            if let Err(e) = fs::remove_file(&staged) {
                log::warn!("stage ui plugin: unlinking {}: {e}", staged.display());
            }
            let handle = opened?;
            *did_dlopen = true;
            let descriptor = dlsym_checked(handle, SYMBOL_DESCRIPTOR)?;
            let invoke = dlsym_checked(handle, SYMBOL_INVOKE)?;
            (descriptor, invoke)
        };

        // SAFETY: the symbol named `glyph_plugin_descriptor` is, by the ABI contract, an
        // `extern "C" fn() -> PluginDescriptor`; function and data pointers share a
        // representation on every Unix target this builds for.
        let descriptor: PluginDescriptorFn =
            unsafe { std::mem::transmute::<*mut c_void, PluginDescriptorFn>(descriptor) };
        // SAFETY: as above, `glyph_plugin_invoke` has the `PluginInvokeFn` signature.
        let invoke: PluginInvokeFn =
            unsafe { std::mem::transmute::<*mut c_void, PluginInvokeFn>(invoke) };

        let desc = descriptor();
        validate_descriptor_fields(&desc, PLUGIN_KIND_UI_CHROME, UI_CHROME_SCHEMA_HASH)?;
        // SAFETY: `validate_descriptor_fields` checked `name_ptr` is non-null and `name_len` is
        // within `1..=MAX_PLUGIN_NAME_BYTES`; the bytes live in the plugin image, which is never
        // unmapped, and are copied out immediately.
        let name_bytes = unsafe { std::slice::from_raw_parts(desc.name_ptr, desc.name_len) };
        let name = std::str::from_utf8(name_bytes)
            .map_err(|e| format!("plugin descriptor name is not UTF-8: {e}"))?
            .to_owned();
        Ok(CdylibPlugin { name, invoke })
    }

    /// Return `true` only when `gid` is a user-private group belonging exclusively to `euid`
    /// (allowing `0775`/`0664` UPG Cargo targets without trusting shared groups like `users`/`staff`).
    ///
    /// Note: on Linux this checks local `/etc/passwd` entries (thread-safe, avoiding global
    /// `getpwent` state); NSS/LDAP-only primary-gid collisions are outside local-dev scope.
    pub(super) fn is_private_group(gid: u32, euid: u32) -> bool {
        // SAFETY: `getegid` is thread-safe and has no preconditions.
        let egid = unsafe { libc::getegid() };
        if gid != egid {
            return false;
        }
        #[cfg(target_os = "macos")]
        {
            // macOS shared `wheel` (0) and `staff` (20) are never private groups.
            if gid < 500 {
                return false;
            }
        }
        let Some(username) = lookup_username(euid) else {
            return false;
        };
        if !group_has_only_user(gid, &username) {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            // Also verify no other local user in `/etc/passwd` has `gid` as primary gid.
            if let Ok(passwd) = fs::read_to_string("/etc/passwd") {
                for line in passwd.lines() {
                    let mut fields = line.split(':');
                    let Some(_name) = fields.next() else { continue };
                    let Some(_pw) = fields.next() else { continue };
                    let Some(uid_s) = fields.next() else { continue };
                    let Some(gid_s) = fields.next() else { continue };
                    if let (Ok(u), Ok(g)) = (uid_s.parse::<u32>(), gid_s.parse::<u32>()) {
                        if g == gid && u != euid {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    fn lookup_username(uid: u32) -> Option<String> {
        let mut buf = vec![0u8; 4096];
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut res: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `pwd`, `buf`, and `res` are valid writable buffers passed to reentrant `getpwuid_r`.
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut res,
            )
        };
        if rc != 0 || res.is_null() {
            return None;
        }
        // SAFETY: `rc == 0 && !res.is_null()` guarantees `pwd` is initialized and `pw_name` points
        // into `buf` as a NUL-terminated C string.
        let pwd = unsafe { pwd.assume_init() };
        if pwd.pw_name.is_null() {
            return None;
        }
        // SAFETY: `pw_name` is a non-null NUL-terminated string inside `buf`.
        let name = unsafe { CStr::from_ptr(pwd.pw_name) };
        name.to_str().ok().map(str::to_owned)
    }

    fn group_has_only_user(gid: u32, username: &str) -> bool {
        let mut buf = vec![0u8; 8192];
        let mut grp = std::mem::MaybeUninit::<libc::group>::uninit();
        let mut res: *mut libc::group = std::ptr::null_mut();
        // SAFETY: `grp`, `buf`, and `res` are valid writable buffers passed to reentrant `getgrgid_r`.
        let rc = unsafe {
            libc::getgrgid_r(
                gid,
                grp.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut res,
            )
        };
        if rc != 0 || res.is_null() {
            return false;
        }
        // SAFETY: `rc == 0 && !res.is_null()` guarantees `grp` is initialized.
        let grp = unsafe { grp.assume_init() };
        if grp.gr_mem.is_null() {
            return true;
        }
        let mut cur = grp.gr_mem;
        loop {
            // SAFETY: `gr_mem` is a NULL-terminated array of `char*` pointers inside `buf`.
            let member = unsafe { *cur };
            if member.is_null() {
                break;
            }
            // SAFETY: non-null entry in `gr_mem` is a valid NUL-terminated C string.
            let m = unsafe { CStr::from_ptr(member) };
            if m.to_str() != Ok(username) {
                return false;
            }
            // SAFETY: advancing within the NULL-terminated `gr_mem` array.
            cur = unsafe { cur.add(1) };
        }
        true
    }

    fn group_write_trusted(meta: &fs::Metadata, euid: u32) -> bool {
        meta.mode() & 0o020 == 0 || (meta.uid() == euid && is_private_group(meta.gid(), euid))
    }

    /// Check one directory's metadata: real directory, owner/mode per policy.
    fn check_dir(
        path: &Path,
        meta: &fs::Metadata,
        euid: u32,
        leaf: bool,
        label: &str,
    ) -> Result<(), String> {
        if !meta.is_dir() {
            return Err(format!("{label} {} is not a directory", path.display()));
        }
        let mode = meta.mode();
        let world_writable = mode & 0o002 != 0;
        let ok = if leaf {
            meta.uid() == euid && !world_writable && group_write_trusted(meta, euid)
        } else if meta.uid() == 0 {
            let root_sticky = mode & 0o1000 != 0;
            (mode & 0o022 == 0) || root_sticky
        } else if meta.uid() == euid {
            !world_writable && group_write_trusted(meta, euid)
        } else {
            false
        };
        if ok {
            Ok(())
        } else {
            Err(format!(
                "{label} {} has untrusted owner/mode (uid {}, gid {}, mode {:04o}; need uid {euid}{})",
                path.display(),
                meta.uid(),
                meta.gid(),
                mode & 0o7777,
                if leaf {
                    ", not group/world-writable (except private group)"
                } else {
                    " or root, not group/world-writable unless private group or root sticky"
                }
            ))
        }
    }

    /// Pure ownership predicate for pre-canonicalization symlinks along `allow_dir`.
    pub(super) const fn symlink_owner_trusted(uid: u32, euid: u32) -> bool {
        uid == 0 || uid == euid
    }

    /// Validate pre-canonicalization path components so a symlink planted by another user in a
    /// shared ancestor cannot redirect `allow_dir` before `fs::canonicalize`. Rejects `..`
    /// components so lexical traversal never diverges from kernel symlink resolution.
    pub(super) fn validate_raw_path_components(dir: &Path, euid: u32) -> Result<(), String> {
        if dir.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(format!(
                "plugin allow dir {} must not contain '..' components",
                dir.display()
            ));
        }
        let abs = if dir.is_absolute() {
            dir.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|e| format!("plugin allow dir {}: cwd: {e}", dir.display()))?
                .join(dir)
        };
        let mut prefix = PathBuf::new();
        for comp in abs.components() {
            match comp {
                Component::RootDir => prefix.push(comp),
                Component::CurDir => continue,
                Component::ParentDir => {
                    return Err(format!(
                        "plugin allow dir {} must not contain '..' components",
                        dir.display()
                    ));
                }
                Component::Normal(seg) => {
                    prefix.push(seg);
                    let meta = fs::symlink_metadata(&prefix).map_err(|e| {
                        format!("plugin allow dir component {}: {e}", prefix.display())
                    })?;
                    if meta.file_type().is_symlink() {
                        if !symlink_owner_trusted(meta.uid(), euid) {
                            return Err(format!(
                                "plugin allow dir symlink {} is owned by uid {} (need root or {euid})",
                                prefix.display(),
                                meta.uid()
                            ));
                        }
                    } else if meta.is_dir() {
                        check_dir(&prefix, &meta, euid, false, "plugin allow dir component")?;
                    }
                }
                Component::Prefix(_) => prefix.push(comp),
            }
        }
        Ok(())
    }

    /// Canonicalize `dir` and require it, and each of its ancestors, to be trusted.
    fn validate_allow_dir(dir: &Path, euid: u32) -> Result<PathBuf, String> {
        validate_raw_path_components(dir, euid)?;
        let canon = fs::canonicalize(dir)
            .map_err(|e| format!("plugin allow dir {}: {e}", dir.display()))?;
        // Leaf: checked through a descriptor opened without following symlinks.
        let leaf = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&canon)
            .map_err(|e| format!("plugin allow dir {}: {e}", canon.display()))?;
        let meta = leaf
            .metadata()
            .map_err(|e| format!("plugin allow dir {}: {e}", canon.display()))?;
        check_dir(&canon, &meta, euid, true, "plugin allow dir")?;
        for ancestor in canon.ancestors().skip(1) {
            let meta = fs::symlink_metadata(ancestor)
                .map_err(|e| format!("plugin allow dir ancestor {}: {e}", ancestor.display()))?;
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "plugin allow dir ancestor {} became a symlink",
                    ancestor.display()
                ));
            }
            check_dir(ancestor, &meta, euid, false, "plugin allow dir ancestor")?;
        }
        Ok(canon)
    }

    /// Open `target` (which must live under `canon_allow`) without following a leaf symlink and
    /// validate the open descriptor. Returns the file and its validated metadata.
    fn open_artifact(
        target: &Path,
        canon_allow: &Path,
        euid: u32,
    ) -> Result<(File, fs::Metadata), String> {
        let shown = target.display();
        let file_name = match target.components().next_back() {
            Some(Component::Normal(name)) => name,
            _ => return Err(format!("plugin path {shown} does not name a file")),
        };
        let parent = match target.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let canon_parent = fs::canonicalize(parent)
            .map_err(|e| format!("plugin path {shown}: parent dir: {e}"))?;
        let rel = canon_parent.strip_prefix(canon_allow).map_err(|_| {
            format!(
                "plugin path {shown} is outside the allowlisted dir {}",
                canon_allow.display()
            )
        })?;
        // Subdirectories between the allowlisted dir and the artifact are held to the leaf rule.
        let mut sub = canon_allow.to_path_buf();
        for comp in rel.components() {
            sub.push(comp);
            let meta = fs::symlink_metadata(&sub)
                .map_err(|e| format!("plugin subdir {}: {e}", sub.display()))?;
            check_dir(&sub, &meta, euid, true, "plugin subdir")?;
        }
        let full = canon_parent.join(file_name);
        // `O_NOFOLLOW` refuses a leaf symlink; `O_NONBLOCK` keeps a FIFO from blocking the open
        // (the descriptor check below then refuses it).
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&full)
            .map_err(|e| format!("plugin path {}: {e}", full.display()))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("plugin path {}: fstat: {e}", full.display()))?;
        if !meta.file_type().is_file() {
            return Err(format!(
                "plugin path {} is not a regular file",
                full.display()
            ));
        }
        if meta.uid() != euid {
            return Err(format!(
                "plugin path {} is owned by uid {} (need {euid})",
                full.display(),
                meta.uid()
            ));
        }
        if meta.mode() & 0o002 != 0 {
            return Err(format!(
                "plugin path {} is world-writable (mode {:04o})",
                full.display(),
                meta.mode() & 0o7777
            ));
        }
        if !group_write_trusted(&meta, euid) {
            return Err(format!(
                "plugin path {} is group-writable for non-private gid {} (mode {:04o})",
                full.display(),
                meta.gid(),
                meta.mode() & 0o7777
            ));
        }
        let size = meta.len();
        if size == 0 || size > MAX_PLUGIN_ARTIFACT_BYTES {
            return Err(format!(
                "plugin path {} size {size} outside 1..={MAX_PLUGIN_ARTIFACT_BYTES}",
                full.display()
            ));
        }
        Ok((file, meta))
    }

    /// Copy the validated descriptor's bytes into a fresh staged file, re-check `fstat` for
    /// mid-copy mutations, and return the staged path.
    fn stage_copy(
        file: &File,
        initial_meta: &fs::Metadata,
        staging: &Path,
    ) -> Result<PathBuf, String> {
        let size = initial_meta.len();
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = staging.join(format!("ui-gen{seq}.tmp.{DYLIB_EXT}"));
        let fin = staging.join(format!("ui-gen{seq}.{DYLIB_EXT}"));
        let result = (|| -> Result<(), String> {
            let mut out = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o700)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&tmp)
                .map_err(|e| format!("staging {}: {e}", tmp.display()))?;
            let mut src = file.take(MAX_PLUGIN_ARTIFACT_BYTES + 1);
            let copied = io::copy(&mut src, &mut out)
                .map_err(|e| format!("staging {}: copy: {e}", tmp.display()))?;
            if copied != size {
                return Err(format!(
                    "plugin artifact changed while staging ({copied} of {size} bytes); retry"
                ));
            }
            let after = file
                .metadata()
                .map_err(|e| format!("staging {}: post-copy fstat: {e}", tmp.display()))?;
            if (
                after.dev(),
                after.ino(),
                after.len(),
                after.mtime(),
                after.mtime_nsec(),
            ) != (
                initial_meta.dev(),
                initial_meta.ino(),
                initial_meta.len(),
                initial_meta.mtime(),
                initial_meta.mtime_nsec(),
            ) {
                return Err(
                    "plugin artifact was modified while reading; retry after build finishes"
                        .to_owned(),
                );
            }
            out.sync_all()
                .map_err(|e| format!("staging {}: sync: {e}", tmp.display()))?;
            drop(out);
            fs::rename(&tmp, &fin).map_err(|e| format!("staging {}: rename: {e}", fin.display()))
        })();
        match result {
            Ok(()) => Ok(fin),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                Err(e)
            }
        }
    }

    /// Pre-`dlopen` structural bounds validation of the staged dynamic library image.
    ///
    /// Rejects truncated, corrupted, or zero-filled shared objects BEFORE `dlopen` can map past
    /// EOF and trigger uncatchable `SIGBUS`/`SIGSEGV` in the dynamic linker.
    #[cfg(not(target_os = "macos"))]
    pub(super) fn validate_staged_binary(path: &Path, size: u64) -> Result<(), String> {
        let mut f =
            File::open(path).map_err(|e| format!("validating ELF {}: {e}", path.display()))?;
        if size < 64 {
            return Err(format!(
                "plugin ELF image too small ({size} bytes; truncated artifact?)"
            ));
        }
        let mut ehdr = [0u8; 64];
        f.read_exact(&mut ehdr)
            .map_err(|e| format!("reading ELF header: {e}"))?;
        if &ehdr[0..4] != b"\x7fELF" {
            return Err("plugin artifact is not an ELF shared object (bad magic)".to_owned());
        }
        if ehdr[4] != 2 {
            return Err(format!(
                "plugin ELF class {} unsupported (expected 64-bit ELF)",
                ehdr[4]
            ));
        }
        let expected_data = if cfg!(target_endian = "little") {
            1u8
        } else {
            2u8
        };
        if ehdr[5] != expected_data {
            return Err("plugin ELF endianness does not match host".to_owned());
        }
        let u16_at =
            |buf: &[u8], off: usize| -> u16 { u16::from_ne_bytes([buf[off], buf[off + 1]]) };
        let u32_at = |buf: &[u8], off: usize| -> u32 {
            u32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
        };
        let u64_at = |buf: &[u8], off: usize| -> u64 {
            u64::from_ne_bytes([
                buf[off],
                buf[off + 1],
                buf[off + 2],
                buf[off + 3],
                buf[off + 4],
                buf[off + 5],
                buf[off + 6],
                buf[off + 7],
            ])
        };

        let e_type = u16_at(&ehdr, 16);
        if e_type != 3 {
            return Err(format!(
                "plugin ELF type {e_type} is not ET_DYN (shared object)"
            ));
        }
        let e_phoff = u64_at(&ehdr, 32);
        let e_shoff = u64_at(&ehdr, 40);
        let e_phentsize = u64::from(u16_at(&ehdr, 54));
        let e_phnum = u64::from(u16_at(&ehdr, 56));
        let e_shentsize = u64::from(u16_at(&ehdr, 58));
        let e_shnum = u64::from(u16_at(&ehdr, 60));
        let e_shstrndx = u64::from(u16_at(&ehdr, 62));

        if e_phnum == 0 || e_phnum > 512 || !(56..=256).contains(&e_phentsize) {
            return Err(format!(
                "plugin ELF has invalid program header table (phnum={e_phnum}, phentsize={e_phentsize})"
            ));
        }
        let ph_bytes = e_phnum
            .checked_mul(e_phentsize)
            .ok_or_else(|| "plugin ELF program header table size overflow".to_owned())?;
        let ph_end = e_phoff
            .checked_add(ph_bytes)
            .ok_or_else(|| "plugin ELF program header table offset overflow".to_owned())?;
        if ph_end > size {
            return Err(format!(
                "plugin ELF truncated: program header table ends at {ph_end} > file size {size}"
            ));
        }

        let mut ph_buf = vec![0u8; ph_bytes as usize];
        f.seek(SeekFrom::Start(e_phoff))
            .and_then(|_| f.read_exact(&mut ph_buf))
            .map_err(|e| format!("reading ELF program headers: {e}"))?;

        let mut dynamic_range: Option<(u64, u64)> = None;
        let mut load_count = 0u32;
        for i in 0..e_phnum as usize {
            let entry = &ph_buf[i * e_phentsize as usize..(i + 1) * e_phentsize as usize];
            let p_type = u32_at(entry, 0);
            let p_offset = u64_at(entry, 8);
            let p_filesz = u64_at(entry, 32);
            let end = p_offset
                .checked_add(p_filesz)
                .ok_or_else(|| format!("plugin ELF program header {i} offset+filesz overflow"))?;
            if end > size {
                return Err(format!(
                    "plugin ELF truncated: segment {i} (type={p_type}) ends at {end} > file size {size}"
                ));
            }
            if p_type == 1 {
                load_count += 1;
            } else if p_type == 2 {
                dynamic_range = Some((p_offset, p_filesz));
            }
        }
        if load_count == 0 {
            return Err("plugin ELF has no PT_LOAD segments".to_owned());
        }
        let (dyn_off, dyn_sz) =
            dynamic_range.ok_or_else(|| "plugin ELF is missing PT_DYNAMIC segment".to_owned())?;
        if !(16..=1024 * 1024).contains(&dyn_sz) {
            return Err(format!(
                "plugin ELF PT_DYNAMIC size {dyn_sz} out of valid bounds"
            ));
        }
        let mut dyn_buf = vec![0u8; dyn_sz as usize];
        f.seek(SeekFrom::Start(dyn_off))
            .and_then(|_| f.read_exact(&mut dyn_buf))
            .map_err(|e| format!("reading ELF PT_DYNAMIC: {e}"))?;
        let mut saw_null = false;
        let mut saw_strtab = false;
        let mut saw_symtab = false;
        for chunk in dyn_buf.as_chunks::<16>().0 {
            let tag = u64_at(chunk, 0);
            let val = u64_at(chunk, 8);
            match tag {
                0 => {
                    saw_null = true;
                    break;
                }
                5 if val != 0 => saw_strtab = true,
                6 if val != 0 => saw_symtab = true,
                _ => {}
            }
        }
        if !saw_null || !saw_strtab || !saw_symtab {
            return Err(
                "plugin ELF PT_DYNAMIC is incomplete or zero-filled (missing DT_STRTAB/DT_SYMTAB/DT_NULL)"
                    .to_owned(),
            );
        }

        if e_shoff != 0 || e_shnum != 0 {
            if e_shnum == 0 || e_shnum > 4096 || !(64..=256).contains(&e_shentsize) {
                return Err(format!(
                    "plugin ELF has invalid section header table (shnum={e_shnum}, shentsize={e_shentsize})"
                ));
            }
            let sh_bytes = e_shnum
                .checked_mul(e_shentsize)
                .ok_or_else(|| "plugin ELF section header table size overflow".to_owned())?;
            let sh_end = e_shoff
                .checked_add(sh_bytes)
                .ok_or_else(|| "plugin ELF section header table offset overflow".to_owned())?;
            if sh_end > size {
                return Err(format!(
                    "plugin ELF truncated: section header table ends at {sh_end} > file size {size}"
                ));
            }
            let mut sh_buf = vec![0u8; sh_bytes as usize];
            f.seek(SeekFrom::Start(e_shoff))
                .and_then(|_| f.read_exact(&mut sh_buf))
                .map_err(|e| format!("reading ELF section headers: {e}"))?;
            let mut non_null_sections = 0u32;
            for i in 0..e_shnum as usize {
                let entry = &sh_buf[i * e_shentsize as usize..(i + 1) * e_shentsize as usize];
                let sh_type = u32_at(entry, 4);
                let sh_offset = u64_at(entry, 24);
                let sh_size = u64_at(entry, 32);
                if sh_type != 0 {
                    non_null_sections += 1;
                }
                // SHT_NOBITS (8) occupies no file bytes.
                if sh_type != 8 && sh_type != 0 {
                    let end = sh_offset
                        .checked_add(sh_size)
                        .ok_or_else(|| format!("plugin ELF section {i} offset+size overflow"))?;
                    if end > size {
                        return Err(format!(
                            "plugin ELF truncated: section {i} ends at {end} > file size {size}"
                        ));
                    }
                }
                if e_shstrndx > 0 && i == e_shstrndx as usize && (sh_type != 3 || sh_size == 0) {
                    return Err(
                        "plugin ELF section string table is corrupted or zero-filled".to_owned(),
                    );
                }
            }
            if non_null_sections == 0 {
                return Err("plugin ELF section header table is zero-filled".to_owned());
            }
        }
        Ok(())
    }

    /// Pre-`dlopen` Mach-O 64-bit structural bounds validation on macOS.
    #[cfg(target_os = "macos")]
    pub(super) fn validate_staged_binary(path: &Path, size: u64) -> Result<(), String> {
        let mut f =
            File::open(path).map_err(|e| format!("validating Mach-O {}: {e}", path.display()))?;
        if size < 32 {
            return Err(format!(
                "plugin Mach-O image too small ({size} bytes; truncated artifact?)"
            ));
        }
        let mut hdr = [0u8; 32];
        f.read_exact(&mut hdr)
            .map_err(|e| format!("reading Mach-O header: {e}"))?;
        let u32_at = |buf: &[u8], off: usize| -> u32 {
            u32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
        };
        let u64_at = |buf: &[u8], off: usize| -> u64 {
            u64::from_ne_bytes([
                buf[off],
                buf[off + 1],
                buf[off + 2],
                buf[off + 3],
                buf[off + 4],
                buf[off + 5],
                buf[off + 6],
                buf[off + 7],
            ])
        };
        let magic = u32_at(&hdr, 0);
        if magic != 0xfeed_facf {
            return Err(format!(
                "plugin artifact is not a single-arch 64-bit Mach-O dylib (magic 0x{magic:08x}; \
                 universal/fat archives are unsupported)"
            ));
        }
        let filetype = u32_at(&hdr, 12);
        // MH_DYLIB (6) or MH_BUNDLE (8)
        if filetype != 6 && filetype != 8 {
            return Err(format!(
                "plugin Mach-O filetype {filetype} is not MH_DYLIB/MH_BUNDLE"
            ));
        }
        let ncmds = u32_at(&hdr, 16) as usize;
        let sizeofcmds = u64::from(u32_at(&hdr, 20));
        if ncmds == 0 || ncmds > 4096 || sizeofcmds > 16 * 1024 * 1024 {
            return Err(format!(
                "plugin Mach-O load commands out of bounds (ncmds={ncmds}, sizeofcmds={sizeofcmds})"
            ));
        }
        let cmd_end = 32u64
            .checked_add(sizeofcmds)
            .ok_or_else(|| "plugin Mach-O sizeofcmds overflow".to_owned())?;
        if cmd_end > size {
            return Err(format!(
                "plugin Mach-O truncated: load commands end at {cmd_end} > file size {size}"
            ));
        }
        let mut cmds = vec![0u8; sizeofcmds as usize];
        f.read_exact(&mut cmds)
            .map_err(|e| format!("reading Mach-O load commands: {e}"))?;
        let mut pos = 0usize;
        let mut seg_count = 0u32;
        let mut symtab: Option<(u64, u64, u64, u64)> = None;
        for i in 0..ncmds {
            if pos + 8 > cmds.len() {
                return Err(format!("plugin Mach-O truncated at load command {i}"));
            }
            let cmd = u32_at(&cmds, pos);
            let cmdsize = u32_at(&cmds, pos + 4) as usize;
            if cmdsize < 8 || pos + cmdsize > cmds.len() {
                return Err(format!(
                    "plugin Mach-O load command {i} has invalid cmdsize {cmdsize}"
                ));
            }
            match cmd {
                // LC_SEGMENT_64 = 0x19
                0x19 => {
                    if cmdsize < 72 {
                        return Err(format!(
                            "plugin Mach-O LC_SEGMENT_64 command {i} too small ({cmdsize})"
                        ));
                    }
                    let fileoff = u64_at(&cmds, pos + 40);
                    let filesize = u64_at(&cmds, pos + 48);
                    let end = fileoff.checked_add(filesize).ok_or_else(|| {
                        format!("plugin Mach-O segment {i} fileoff+filesize overflow")
                    })?;
                    if end > size {
                        return Err(format!(
                            "plugin Mach-O truncated: segment {i} ends at {end} > file size {size}"
                        ));
                    }
                    let nsects = u32_at(&cmds, pos + 64) as usize;
                    let expected = 72usize.saturating_add(nsects.saturating_mul(80));
                    if expected > cmdsize {
                        return Err(format!(
                            "plugin Mach-O segment {i} section table exceeds cmdsize"
                        ));
                    }
                    for s in 0..nsects {
                        let soff = pos + 72 + s * 80;
                        let sect_size = u64_at(&cmds, soff + 40);
                        let sect_off = u64::from(u32_at(&cmds, soff + 48));
                        let flags = u32_at(&cmds, soff + 64) & 0xff;
                        // S_ZEROFILL (1) / S_GB_ZEROFILL (12) / S_THREAD_LOCAL_ZEROFILL (18)
                        if !matches!(flags, 1 | 12 | 18) && sect_size > 0 {
                            let send = sect_off.checked_add(sect_size).ok_or_else(|| {
                                format!("plugin Mach-O section {s} offset+size overflow")
                            })?;
                            if send > size {
                                return Err(format!(
                                    "plugin Mach-O truncated: section {s} ends at {send} > file size {size}"
                                ));
                            }
                        }
                    }
                    seg_count += 1;
                }
                // LC_SYMTAB = 0x2
                0x2 => {
                    if cmdsize < 24 {
                        return Err(format!(
                            "plugin Mach-O LC_SYMTAB command {i} too small ({cmdsize})"
                        ));
                    }
                    let symoff = u64::from(u32_at(&cmds, pos + 8));
                    let nsyms = u64::from(u32_at(&cmds, pos + 12));
                    let stroff = u64::from(u32_at(&cmds, pos + 16));
                    let strsize = u64::from(u32_at(&cmds, pos + 20));
                    symtab = Some((symoff, nsyms, stroff, strsize));
                }
                // LC_DYLD_EXPORTS_TRIE = 0x8000_0033 (linkedit_data_command)
                0x8000_0033 if cmdsize >= 16 => {
                    let dataoff = u64::from(u32_at(&cmds, pos + 8));
                    let datasize = u64::from(u32_at(&cmds, pos + 12));
                    let end = dataoff
                        .checked_add(datasize)
                        .ok_or_else(|| "plugin Mach-O exports trie overflow".to_owned())?;
                    if end > size {
                        return Err(format!(
                            "plugin Mach-O truncated: exports trie ends at {end} > file size {size}"
                        ));
                    }
                }
                // LC_DYLD_INFO_ONLY = 0x8000_0022
                0x8000_0022 if cmdsize >= 48 => {
                    let export_off = u64::from(u32_at(&cmds, pos + 40));
                    let export_size = u64::from(u32_at(&cmds, pos + 44));
                    let end = export_off
                        .checked_add(export_size)
                        .ok_or_else(|| "plugin Mach-O dyld export overflow".to_owned())?;
                    if end > size {
                        return Err(format!(
                            "plugin Mach-O truncated: dyld export ends at {end} > file size {size}"
                        ));
                    }
                }
                _ => {}
            }
            pos += cmdsize;
        }
        if seg_count == 0 {
            return Err("plugin Mach-O has no LC_SEGMENT_64 segments".to_owned());
        }
        let (symoff, nsyms, stroff, strsize) =
            symtab.ok_or_else(|| "plugin Mach-O is missing LC_SYMTAB".to_owned())?;
        if nsyms == 0 || strsize == 0 {
            return Err("plugin Mach-O symbol/string table is incomplete or empty".to_owned());
        }
        let sym_end = symoff
            .checked_add(nsyms.saturating_mul(16))
            .ok_or_else(|| "plugin Mach-O symtab overflow".to_owned())?;
        let str_end = stroff
            .checked_add(strsize)
            .ok_or_else(|| "plugin Mach-O strtab overflow".to_owned())?;
        if sym_end > size || str_end > size {
            return Err(format!(
                "plugin Mach-O truncated: symtab/strtab ends past file size {size}"
            ));
        }
        for (label, off, len) in [
            ("symbol table", symoff, nsyms.saturating_mul(16)),
            ("string table", stroff, strsize),
        ] {
            let sample_len = (len.min(4096)) as usize;
            let mut buf = vec![0u8; sample_len];
            f.seek(SeekFrom::Start(off))
                .and_then(|_| f.read_exact(&mut buf))
                .map_err(|e| format!("reading Mach-O {label}: {e}"))?;
            if buf.iter().all(|&b| b == 0) {
                return Err(format!("plugin Mach-O {label} is zero-filled or corrupted"));
            }
        }
        Ok(())
    }

    /// Ad-hoc sign `path` via `/usr/bin/codesign` with a bounded 5 s `kqueue` (`EVFILT_PROC` /
    /// `NOTE_EXIT`) wait on the calling thread — zero background threads, zero PID-reuse race.
    #[cfg(target_os = "macos")]
    fn codesign(path: &Path) -> Result<(), String> {
        use std::os::fd::{FromRawFd as _, OwnedFd};
        use std::time::{Duration, Instant};

        let mut child = std::process::Command::new("/usr/bin/codesign")
            .args(["-s", "-", "--force", "--"])
            .arg(path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("running /usr/bin/codesign: {e}"))?;

        let deadline = Instant::now() + Duration::from_secs(5);
        // SAFETY: `kqueue()` takes no arguments and returns a new fd or -1.
        let kq_raw = unsafe { libc::kqueue() };
        if kq_raw < 0 {
            let err = io::Error::last_os_error();
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("kqueue for /usr/bin/codesign: {err}"));
        }
        // SAFETY: `kq_raw >= 0` is a freshly created kqueue descriptor owned solely here.
        let kq = unsafe { OwnedFd::from_raw_fd(kq_raw) };
        let change = libc::kevent {
            ident: child.id() as usize,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        let mut out_ev = libc::kevent {
            ident: 0,
            filter: 0,
            flags: 0,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        let mut registered = false;
        let exited = loop {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break false;
            };
            let ts = libc::timespec {
                tv_sec: rem.as_secs() as libc::time_t,
                tv_nsec: rem.subsec_nanos() as libc::c_long,
            };
            let (ch_ptr, n_ch) = if registered {
                (std::ptr::null(), 0)
            } else {
                registered = true;
                (&change as *const libc::kevent, 1)
            };
            // SAFETY: valid `kq_raw`, optional single `change` entry, writable `out_ev`, valid `ts`.
            let n = unsafe { libc::kevent(kq_raw, ch_ptr, n_ch, &mut out_ev, 1, &ts) };
            if n > 0 {
                if (out_ev.flags & libc::EV_ERROR) != 0 {
                    if out_ev.data == libc::ESRCH as isize {
                        break true;
                    }
                    let ev_err = io::Error::from_raw_os_error(out_ev.data as i32);
                    drop(kq);
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "kevent EV_ERROR waiting on /usr/bin/codesign: {ev_err}"
                    ));
                }
                break true;
            }
            if n == 0 {
                break false;
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            if err.raw_os_error() == Some(libc::ESRCH) {
                // Child already exited before registration; `child.wait()` will reap it immediately.
                break true;
            }
            drop(kq);
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("kevent waiting on /usr/bin/codesign: {err}"));
        };
        drop(kq);
        if !exited {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "/usr/bin/codesign -s - {} timed out after 5s",
                path.display()
            ));
        }
        let status = child
            .wait()
            .map_err(|e| format!("waiting on /usr/bin/codesign: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!(
                "/usr/bin/codesign -s - {} failed: {status}",
                path.display()
            ))
        }
    }

    /// Take the pending `dlerror()` message. Caller holds [`DL_LOCK`].
    fn take_dlerror() -> Option<String> {
        // SAFETY: `dlerror` returns null or a NUL-terminated string valid until the next dl*
        // call on this thread; it is copied out before any other dl* call (under DL_LOCK).
        let msg = unsafe { libc::dlerror() };
        if msg.is_null() {
            None
        } else {
            // SAFETY: non-null `dlerror` results are valid C strings (see above).
            Some(
                unsafe { CStr::from_ptr(msg) }
                    .to_string_lossy()
                    .into_owned(),
            )
        }
    }

    /// `dlopen(path, RTLD_NOW | RTLD_LOCAL)`. Caller holds [`DL_LOCK`].
    fn dlopen_now_local(path: &Path) -> Result<*mut c_void, String> {
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| format!("staged path {} contains NUL", path.display()))?;
        let _ = take_dlerror();
        // SAFETY: `c_path` is a valid NUL-terminated path. `dlopen` runs the library's
        // initializers; the artifact passed every ownership check above and is a dev plugin
        // the user opted into.
        let handle = unsafe { libc::dlopen(c_path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return Err(format!(
                "dlopen {}: {}",
                path.display(),
                take_dlerror().unwrap_or_else(|| "unknown error".to_owned())
            ));
        }
        Ok(handle)
    }

    /// `dlsym(handle, symbol)`, refusing a null result. Caller holds [`DL_LOCK`].
    fn dlsym_checked(handle: *mut c_void, symbol: &[u8]) -> Result<*mut c_void, String> {
        let c_symbol = CStr::from_bytes_with_nul(symbol)
            .map_err(|_| "plugin symbol name is not NUL-terminated".to_owned())?;
        let _ = take_dlerror();
        // SAFETY: `handle` is a live `dlopen` handle (never closed) and `c_symbol` is a valid C
        // string.
        let sym = unsafe { libc::dlsym(handle, c_symbol.as_ptr()) };
        if sym.is_null() {
            return Err(format!(
                "plugin is missing symbol {}: {}",
                c_symbol.to_string_lossy(),
                take_dlerror().unwrap_or_else(|| "null address".to_owned())
            ));
        }
        Ok(sym)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use glyph_plugin_abi::{
        PluginCallError, OP_UI_PALETTE, OP_UI_STATUS_BAR, PLUGIN_ABI_MAGIC, RC_PANIC,
        UI_CHROME_SCHEMA_HASH,
    };
    use glyph_ui::{
        MinimapInput, MinimapWindow, MinimapWorkspace, PaletteInput, PerfHudInput, StatusBarInput,
        TitleBarInput, WindowFrameInput,
    };
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::time::Duration;

    #[cfg(target_os = "macos")]
    const EXT: &str = "dylib";
    #[cfg(not(target_os = "macos"))]
    const EXT: &str = "so";

    /// A private `0700` scratch directory under the temp dir, removed on drop.
    struct TestDir(PathBuf);

    impl TestDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "glyph-plugin-test-{}-{}-{tag}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn enabled(dir: &TestDir) -> PluginConfig {
        PluginConfig {
            enabled: true,
            allow_dir: Some(dir.0.clone()),
            initial_plugin: None,
        }
    }

    // ── Canned models ──────────────────────────────────────────────────────────

    fn status_model() -> StatusBarModel {
        StatusBarModel {
            output_name: "out-1".into(),
            workspaces: vec![(1, "main".into(), true), (2, "logs".into(), false)],
            focused_title: "editor".into(),
            projection_label: "ortho".into(),
            window_count: 2,
            notice: Some(("hi".into(), [0.2, 0.8, 0.3, 1.0])),
            ..StatusBarModel::default()
        }
    }

    fn title_model() -> TitleBarModel {
        TitleBarModel {
            window_id: 7,
            title: "build".into(),
            app_id: "term".into(),
            focused: true,
            tabs: vec![(7, "build".into(), true), (8, "test".into(), false)],
            status_badge: Some(("2".into(), [0.9, 0.4, 0.1, 1.0])),
            ..TitleBarModel::default()
        }
    }

    fn minimap_model() -> MinimapModel {
        MinimapModel {
            workspaces: vec![MinimapWorkspace {
                workspace_id: 1,
                name: "main".into(),
                active: true,
                view_offset: 0.0,
                view_width: 1600.0,
                windows: vec![MinimapWindow {
                    window_id: 7,
                    rect: [0.0, 0.0, 800.0, 600.0],
                    focused: true,
                    urgent: false,
                }],
            }],
        }
    }

    fn palette_model() -> PaletteModel {
        PaletteModel {
            query: "re".into(),
            items: vec![
                ("reload".into(), "Reload".into()),
                ("reset".into(), "Reset".into()),
            ],
            selected: 1,
        }
    }

    fn perf_model() -> PerfHudModel {
        PerfHudModel {
            fps: 120.0,
            frame_max_ms: 9.5,
            wake_hz: 60.0,
            phase_ms: vec![("layout".into(), 0.4)],
            gpu_passes_ms: vec![("cells".into(), 0.7)],
            rss_mib: 210.0,
            window_count: 3,
            ..PerfHudModel::default()
        }
    }

    /// Build all six surfaces through `host` and compare each with the built-in builder.
    fn assert_all_six_match_builtin(host: &mut UiPluginHost) {
        let theme = ThemeTokens::default();
        assert_eq!(
            host.build_status_bar(&status_model(), 1600.0, &theme),
            build_status_bar(&status_model(), 1600.0, &theme)
        );
        assert_eq!(
            host.build_title_bar(&title_model(), 800.0, &theme),
            build_title_bar(&title_model(), 800.0, &theme)
        );
        assert_eq!(
            host.build_minimap(&minimap_model(), (240.0, 120.0), &theme),
            build_minimap(&minimap_model(), (240.0, 120.0), &theme)
        );
        assert_eq!(
            host.build_palette(&palette_model(), (600.0, 400.0), &theme),
            build_palette(&palette_model(), (600.0, 400.0), &theme)
        );
        assert_eq!(
            host.build_perf_hud(&perf_model(), (1600.0, 1000.0), &theme),
            build_perf_hud(&perf_model(), (1600.0, 1000.0), &theme)
        );
        assert_eq!(
            host.build_window_frame(800.0, 600.0, true, false, &theme),
            build_window_frame(800.0, 600.0, true, false, &theme)
        );
    }

    // ── In-process mock backends ──────────────────────────────────────────────

    /// Decode with the owned wire types and run the built-in builder (what `glyph-ui-live` does).
    fn faithful(op: u32, input: &[u8]) -> Result<Vec<u8>, PluginCallError> {
        let bad = |e: serde_json::Error| PluginCallError::new(2, e.to_string());
        let dl = match UiPluginOp::from_u32(op) {
            Some(UiPluginOp::StatusBar) => {
                let r: StatusBarInput = serde_json::from_slice(input).map_err(bad)?;
                build_status_bar(&r.model, r.width, &r.theme)
            }
            Some(UiPluginOp::TitleBar) => {
                let r: TitleBarInput = serde_json::from_slice(input).map_err(bad)?;
                build_title_bar(&r.model, r.width, &r.theme)
            }
            Some(UiPluginOp::Minimap) => {
                let r: MinimapInput = serde_json::from_slice(input).map_err(bad)?;
                build_minimap(&r.model, r.size, &r.theme)
            }
            Some(UiPluginOp::Palette) => {
                let r: PaletteInput = serde_json::from_slice(input).map_err(bad)?;
                build_palette(&r.model, r.size, &r.theme)
            }
            Some(UiPluginOp::PerfHud) => {
                let r: PerfHudInput = serde_json::from_slice(input).map_err(bad)?;
                build_perf_hud(&r.model, r.output_size, &r.theme)
            }
            Some(UiPluginOp::WindowFrame) => {
                let r: WindowFrameInput = serde_json::from_slice(input).map_err(bad)?;
                build_window_frame(r.width, r.height, r.focused, r.urgent, &r.theme)
            }
            None => return Err(PluginCallError::new(1, "bad op")),
        };
        Ok(serde_json::to_vec(&dl).unwrap())
    }

    #[derive(Clone, Copy)]
    enum Failure {
        Panic,
        NegativeGeometry,
        NanAsNull,
    }

    /// Faithful for the first `ok_calls` invocations, then fails as `failure`.
    struct Mock {
        name: &'static str,
        ok_calls: usize,
        failure: Failure,
        calls: AtomicUsize,
    }

    impl Mock {
        fn new(name: &'static str, ok_calls: usize, failure: Failure) -> Arc<Self> {
            Arc::new(Self {
                name,
                ok_calls,
                failure,
                calls: AtomicUsize::new(0),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl ByteSlicePlugin for Mock {
        fn name(&self) -> &str {
            self.name
        }

        fn invoke(&self, op: u32, input: &[u8]) -> Result<Vec<u8>, PluginCallError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n < self.ok_calls {
                return faithful(op, input);
            }
            match self.failure {
                Failure::Panic => Err(PluginCallError::new(RC_PANIC, "panic caught in mock")),
                Failure::NegativeGeometry => {
                    let mut v: serde_json::Value =
                        serde_json::from_slice(&faithful(op, input)?).unwrap();
                    v["rects"][0]["rect"][2] = serde_json::json!(-1.0);
                    Ok(serde_json::to_vec(&v).unwrap())
                }
                Failure::NanAsNull => {
                    let mut dl: UiDrawList = serde_json::from_slice(&faithful(op, input)?).unwrap();
                    dl.rects[0].rect[0] = f32::NAN;
                    // serde_json writes NaN as `null`, which no f32 decodes from.
                    Ok(serde_json::to_vec(&dl).unwrap())
                }
            }
        }
    }

    // ── Adversarial cdylibs built with rustc ───────────────────────────────────

    struct CdylibSpec<'a> {
        name: &'a str,
        magic: u32,
        schema_hash: u64,
        /// Op whose invocation panics (caught inside the plugin); 0 for none.
        panic_op: u32,
        /// `UiDrawList` JSON returned for every other op.
        output: &'a str,
    }

    /// Compile `spec` into `dir/lib<name>.<ext>` with the toolchain's `rustc`.
    fn build_cdylib(dir: &TestDir, spec: &CdylibSpec<'_>) -> PathBuf {
        assert!(
            !spec.output.contains("\"##"),
            "output would end the raw string"
        );
        let src = format!(
            r###"
use std::ffi::c_void;
#[repr(C)]
pub struct PluginDescriptor {{
    magic: u32, abi_version: u32, kind: u32, reserved: u32,
    schema_hash: u64, name_ptr: *const u8, name_len: usize,
}}
type HostWriteFn = extern "C" fn(*mut c_void, *const u8, usize) -> i32;
static NAME: &[u8] = b"{name}";
static OUTPUT: &[u8] = br##"{output}"##;
#[no_mangle]
pub extern "C" fn glyph_plugin_descriptor() -> PluginDescriptor {{
    PluginDescriptor {{
        magic: {magic}, abi_version: 1, kind: 1, reserved: 0,
        schema_hash: {schema_hash}, name_ptr: NAME.as_ptr(), name_len: NAME.len(),
    }}
}}
#[no_mangle]
pub extern "C" fn glyph_plugin_invoke(
    op: u32, _in_ptr: *const u8, _in_len: usize,
    out_ctx: *mut c_void, out_cb: HostWriteFn, err_ctx: *mut c_void, err_cb: HostWriteFn,
) -> i32 {{
    let caught = std::panic::catch_unwind(|| {{
        if op == {panic_op} {{ panic!("adversarial plugin panic"); }}
    }});
    match caught {{
        Ok(()) => out_cb(out_ctx, OUTPUT.as_ptr(), OUTPUT.len()),
        Err(_) => {{
            let msg = b"adversarial panic caught";
            let _ = err_cb(err_ctx, msg.as_ptr(), msg.len());
            -2
        }}
    }}
}}
"###,
            name = spec.name,
            output = spec.output,
            magic = spec.magic,
            schema_hash = spec.schema_hash,
            panic_op = spec.panic_op,
        );
        let src_path = dir.join(&format!("{}.rs", spec.name));
        fs::write(&src_path, src).unwrap();
        let out = dir.join(&format!("lib{}.{EXT}", spec.name));
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
        let status = std::process::Command::new(rustc)
            .args([
                "--edition",
                "2021",
                "--crate-type",
                "cdylib",
                "-A",
                "warnings",
            ])
            .arg("--crate-name")
            .arg(spec.name)
            .arg("-o")
            .arg(&out)
            .arg(&src_path)
            .status()
            .expect("running rustc");
        assert!(status.success(), "rustc failed for {}", spec.name);
        out
    }

    /// A small valid draw list with one rect.
    fn good_output() -> String {
        let mut dl = UiDrawList::new(320.0, 24.0);
        dl.rects.push(glyph_ui::UiRect {
            rect: [0.0, 0.0, 320.0, 24.0],
            fill: [0.1, 0.1, 0.1, 1.0],
            border: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            corners: 0,
            z: 0.0,
        });
        serde_json::to_string(&dl).unwrap()
    }

    fn good_spec<'a>(name: &'a str, output: &'a str) -> CdylibSpec<'a> {
        CdylibSpec {
            name,
            magic: PLUGIN_ABI_MAGIC,
            schema_hash: UI_CHROME_SCHEMA_HASH,
            panic_op: 0,
            output,
        }
    }

    /// `dir` holding a loaded known-good adversarial baseline plugin, plus the host.
    fn host_with_baseline(tag: &str) -> (TestDir, UiPluginHost, UiDrawList) {
        let dir = TestDir::new(tag);
        let output = good_output();
        let good = build_cdylib(&dir, &good_spec("good_plugin", &output));
        let mut host = UiPluginHost::new(enabled(&dir));
        let outcome = host.load_from_path(Some(&good)).unwrap();
        assert_eq!(outcome.name, "good_plugin");
        assert_eq!(host.plugin_gen(), 1);
        (dir, host, serde_json::from_str(&output).unwrap())
    }

    fn assert_baseline_kept(host: &UiPluginHost, err: &str, needle: &str) {
        assert!(err.contains(needle), "{err}");
        let st = host.status();
        assert!(st.loaded);
        assert_eq!(st.name.as_deref(), Some("good_plugin"));
        assert_eq!(st.gen, 1);
        assert_eq!(st.last_error.as_deref(), Some(err));
    }

    // ── Tests ──────────────────────────────────────────────────────────────────

    #[test]
    fn plugin_disabled_by_default_refuses_to_load() {
        let dir = TestDir::new("disabled");
        let lib = dir.join("libx.so");
        fs::write(&lib, b"x").unwrap();
        let mut host = UiPluginHost::new(PluginConfig::default());
        assert!(!host.is_enabled());
        let err = host.load_from_path(Some(&lib)).unwrap_err();
        assert_eq!(err, "dev plugins disabled (pass --stage-dev-plugins)");
        let st = host.status();
        assert!(!st.loaded && st.using_builtin_fallback);
        assert_eq!(st.gen, 0);
        assert_all_six_match_builtin(&mut host);
    }

    #[test]
    fn plugin_load_requires_a_path_and_an_allowlist() {
        let mut host = UiPluginHost::new(PluginConfig {
            enabled: true,
            ..PluginConfig::default()
        });
        assert!(host
            .load_from_path(None)
            .unwrap_err()
            .contains("no plugin path"));
        let err = host.load_from_path(Some(Path::new("libx.so"))).unwrap_err();
        assert!(err.contains("no plugin allowlist directory"), "{err}");
        assert_eq!(host.last_error(), Some(err.as_str()));
    }

    #[test]
    fn plugin_path_outside_allow_dir_is_rejected() {
        let allow = TestDir::new("allow");
        let other = TestDir::new("other");
        let lib = other.join("libx.so");
        fs::write(&lib, b"x").unwrap();
        let mut host = UiPluginHost::new(enabled(&allow));
        let err = host.load_from_path(Some(&lib)).unwrap_err();
        assert!(err.contains("outside the allowlisted dir"), "{err}");
        // `..` escapes are resolved before the containment check.
        let sneaky = allow
            .0
            .join("..")
            .join(other.0.file_name().unwrap())
            .join("libx.so");
        let err = host.load_from_path(Some(&sneaky)).unwrap_err();
        assert!(err.contains("outside the allowlisted dir"), "{err}");
    }

    #[test]
    fn plugin_leaf_symlink_is_rejected() {
        let dir = TestDir::new("symlink");
        let real = dir.join("libreal.so");
        fs::write(&real, b"x").unwrap();
        let link = dir.join("liblink.so");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut host = UiPluginHost::new(enabled(&dir));
        let err = host.load_from_path(Some(&link)).unwrap_err();
        // O_NOFOLLOW: ELOOP (Linux, macOS).
        let eloop = std::io::Error::from_raw_os_error(libc::ELOOP).to_string();
        assert!(err.contains(&eloop), "{err}");
    }

    #[test]
    fn plugin_world_writable_or_empty_or_non_regular_file_is_rejected() {
        let dir = TestDir::new("modes");
        let lib = dir.join("libx.so");
        fs::write(&lib, b"x").unwrap();
        fs::set_permissions(&lib, fs::Permissions::from_mode(0o666)).unwrap();
        let mut host = UiPluginHost::new(enabled(&dir));
        let err = host.load_from_path(Some(&lib)).unwrap_err();
        assert!(err.contains("world-writable"), "{err}");

        let empty = dir.join("libempty.so");
        fs::write(&empty, b"").unwrap();
        let err = host.load_from_path(Some(&empty)).unwrap_err();
        assert!(err.contains("size 0 outside"), "{err}");

        let sub = dir.join("libdir.so");
        fs::DirBuilder::new().mode(0o700).create(&sub).unwrap();
        let err = host.load_from_path(Some(&sub)).unwrap_err();
        assert!(err.contains("not a regular file"), "{err}");
    }

    #[test]
    fn plugin_untrusted_allow_dirs_are_rejected() {
        let lib = Path::new("/tmp/libx.so");
        // `/tmp` itself: root-owned sticky, so not ours.
        let mut host = UiPluginHost::new(PluginConfig {
            enabled: true,
            allow_dir: Some(PathBuf::from("/tmp")),
            initial_plugin: None,
        });
        let err = host.load_from_path(Some(lib)).unwrap_err();
        assert!(
            err.contains("plugin allow dir") && err.contains("untrusted"),
            "{err}"
        );

        // Missing.
        let gone = TestDir::new("gone");
        let missing = gone.0.clone();
        drop(gone);
        let mut host = UiPluginHost::new(PluginConfig {
            enabled: true,
            allow_dir: Some(missing.clone()),
            initial_plugin: None,
        });
        let err = host
            .load_from_path(Some(&missing.join("libx.so")))
            .unwrap_err();
        assert!(err.starts_with("plugin allow dir"), "{err}");

        // World-writable, ours.
        let open = TestDir::new("open");
        fs::write(open.join("libx.so"), b"x").unwrap();
        fs::set_permissions(&open.0, fs::Permissions::from_mode(0o777)).unwrap();
        let mut host = UiPluginHost::new(enabled(&open));
        let err = host
            .load_from_path(Some(&open.join("libx.so")))
            .unwrap_err();
        assert!(err.contains("untrusted owner/mode"), "{err}");

        // Allowlist falls back to `--stage-ui-plugin`'s parent: `/tmp` again.
        let mut host = UiPluginHost::new(PluginConfig {
            enabled: true,
            allow_dir: None,
            initial_plugin: Some(lib.to_path_buf()),
        });
        let err = host.load_from_path(None).unwrap_err();
        assert!(err.contains("untrusted"), "{err}");
    }

    #[test]
    fn plugin_wire_structs_decode_as_glyph_ui_inputs() {
        let theme = ThemeTokens::default();
        let s = serde_json::to_vec(&wire::StatusBar {
            model: &status_model(),
            width: 10.0,
            theme: &theme,
        })
        .unwrap();
        let s: StatusBarInput = serde_json::from_slice(&s).unwrap();
        assert_eq!(
            (s.model, s.width, s.theme),
            (status_model(), 10.0, theme.clone())
        );
        let t = serde_json::to_vec(&wire::TitleBar {
            model: &title_model(),
            width: 11.0,
            theme: &theme,
        })
        .unwrap();
        let t: TitleBarInput = serde_json::from_slice(&t).unwrap();
        assert_eq!((t.model, t.width), (title_model(), 11.0));
        let m = serde_json::to_vec(&wire::Minimap {
            model: &minimap_model(),
            size: (1.0, 2.0),
            theme: &theme,
        })
        .unwrap();
        let m: MinimapInput = serde_json::from_slice(&m).unwrap();
        assert_eq!((m.model, m.size), (minimap_model(), (1.0, 2.0)));
        let p = serde_json::to_vec(&wire::Palette {
            model: &palette_model(),
            size: (3.0, 4.0),
            theme: &theme,
        })
        .unwrap();
        let p: PaletteInput = serde_json::from_slice(&p).unwrap();
        assert_eq!((p.model, p.size), (palette_model(), (3.0, 4.0)));
        let h = serde_json::to_vec(&wire::PerfHud {
            model: &perf_model(),
            output_size: (5.0, 6.0),
            theme: &theme,
        })
        .unwrap();
        let h: PerfHudInput = serde_json::from_slice(&h).unwrap();
        assert_eq!((h.model, h.output_size), (perf_model(), (5.0, 6.0)));
        let f = serde_json::to_vec(&wire::WindowFrame {
            width: 7.0,
            height: 8.0,
            focused: true,
            urgent: false,
            theme: &theme,
        })
        .unwrap();
        let f: WindowFrameInput = serde_json::from_slice(&f).unwrap();
        assert_eq!(
            (f.width, f.height, f.focused, f.urgent),
            (7.0, 8.0, true, false)
        );
    }

    /// Locate `libglyph_ui_live.{so,dylib}` next to the test binary, building it fresh when
    /// missing or older than the plugin/UI/ABI sources so this e2e test never silently skips
    /// or validates a stale artifact.
    fn ensure_fresh_glyph_ui_live() -> PathBuf {
        let exe = std::env::current_exe().expect("current_exe");
        let profile_dir = exe
            .parent()
            .and_then(Path::parent)
            .expect("target/<profile> dir");
        let built = profile_dir.join(format!("libglyph_ui_live.{EXT}"));
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let workspace_root = manifest_dir
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let crate_roots = [
            workspace_root.join("crates/glyph-ui-live"),
            workspace_root.join("crates/glyph-ui"),
            workspace_root.join("crates/glyph-plugin-abi"),
        ];
        fn newest_source_mtime(dir: &Path) -> Option<std::time::SystemTime> {
            let mut newest: Option<std::time::SystemTime> = None;
            let mut stack = vec![dir.to_path_buf()];
            while let Some(cur) = stack.pop() {
                let Ok(rd) = fs::read_dir(&cur) else {
                    continue;
                };
                for entry in rd.flatten() {
                    let path = entry.path();
                    let Ok(meta) = entry.metadata() else {
                        continue;
                    };
                    if meta.is_dir() {
                        if path.file_name().and_then(|s| s.to_str()) != Some("target") {
                            stack.push(path);
                        }
                    } else if path.extension().and_then(|s| s.to_str()) == Some("rs")
                        || path.file_name().and_then(|s| s.to_str()) == Some("Cargo.toml")
                    {
                        if let Ok(m) = meta.modified() {
                            newest = Some(newest.map_or(m, |prev| prev.max(m)));
                        }
                    }
                }
            }
            newest
        }
        let fresh = fs::metadata(&built)
            .and_then(|m| m.modified())
            .ok()
            .is_some_and(|so_mtime| {
                crate_roots
                    .iter()
                    .all(|root| newest_source_mtime(root).is_some_and(|src_m| so_mtime >= src_m))
            });
        if !fresh {
            let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
            let mut cmd = std::process::Command::new(&cargo);
            cmd.current_dir(workspace_root)
                .args(["build", "-p", "glyph-ui-live"]);
            if !cfg!(debug_assertions) {
                cmd.arg("--release");
            }
            let out = cmd
                .output()
                .expect("failed running cargo build -p glyph-ui-live");
            assert!(
                out.status.success(),
                "cargo build -p glyph-ui-live failed:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        assert!(
            built.is_file(),
            "expected freshly built {} to exist",
            built.display()
        );
        built
    }

    #[test]
    fn plugin_dlopen_glyph_ui_live_end_to_end() {
        if std::env::var_os("GLYPH_SKIP_DLOPEN_E2E").is_some_and(|v| v == "1") {
            return;
        }
        let built = ensure_fresh_glyph_ui_live();
        let dir = TestDir::new("live");
        let lib = dir.join(&format!("libglyph_ui_live.{EXT}"));
        fs::copy(&built, &lib).unwrap();
        let mut host = UiPluginHost::new(PluginConfig {
            enabled: true,
            allow_dir: Some(dir.0.clone()),
            initial_plugin: Some(lib.clone()),
        });

        let first = host.load_from_path(None).unwrap();
        assert_eq!(first.name, "glyph-ui-live");
        assert_eq!((first.gen, first.generations_loaded), (1, 1));
        assert_eq!(first.path, lib.display().to_string());
        assert!(unix_loader::staged_entries().is_empty());
        let st = host.status();
        assert!(st.loaded && !st.using_builtin_fallback);
        assert_eq!(st.name.as_deref(), Some("glyph-ui-live"));
        assert_all_six_match_builtin(&mut host);
        assert!(host.take_runtime_events().is_empty());

        // Reload (bare: the last loaded path) is a fresh generation.
        let second = host.load_from_path(None).unwrap();
        assert_eq!((second.gen, second.generations_loaded), (2, 2));
        assert!(unix_loader::staged_entries().is_empty());
        assert_all_six_match_builtin(&mut host);

        let gen = host.reset_to_builtin();
        assert_eq!(gen, 3);
        let st = host.status();
        assert!(!st.loaded && st.using_builtin_fallback && st.name.is_none());
        assert_eq!(st.generations_loaded, 2);
        assert_all_six_match_builtin(&mut host);
        assert!(host.take_runtime_events().is_empty());
    }

    #[test]
    fn plugin_bad_abi_magic_is_rejected_and_previous_kept() {
        let (dir, mut host, _) = host_with_baseline("magic");
        let output = good_output();
        let bad = build_cdylib(
            &dir,
            &CdylibSpec {
                magic: 0xDEAD_BEEF,
                ..good_spec("bad_magic", &output)
            },
        );
        let err = host.load_from_path(Some(&bad)).unwrap_err();
        assert_baseline_kept(&host, &err, "ABI magic mismatch");
        // The rejected `dlopen` still remains mapped forever, so `generations_loaded` counts it.
        assert_eq!(host.generations_loaded(), 2);
        assert!(unix_loader::staged_entries().is_empty());
    }

    #[test]
    fn plugin_truncated_and_zero_filled_artifacts_are_rejected_without_crashing() {
        let (dir, mut host, _) = host_with_baseline("corrupt");
        let output = good_output();
        let good = build_cdylib(&dir, &good_spec("valid_src", &output));
        let bytes = fs::read(&good).unwrap();
        assert!(bytes.len() > 8192);

        // 50% truncated image
        let half = dir.join(&format!("half.{EXT}"));
        fs::write(&half, &bytes[..bytes.len() / 2]).unwrap();
        let err = host.load_from_path(Some(&half)).unwrap_err();
        assert_baseline_kept(&host, &err, "truncated");
        assert_eq!(
            host.generations_loaded(),
            1,
            "rejected before dlopen: no generation mapped"
        );

        // Truncated by 4 KiB
        let short4k = dir.join(&format!("short4k.{EXT}"));
        fs::write(&short4k, &bytes[..bytes.len() - 4096]).unwrap();
        let err = host.load_from_path(Some(&short4k)).unwrap_err();
        assert_baseline_kept(&host, &err, "truncated");
        assert_eq!(host.generations_loaded(), 1);

        // Full size with second half zero-filled (preallocating writer)
        let mut zero_tail = bytes.clone();
        let mid = zero_tail.len() / 2;
        zero_tail[mid..].fill(0);
        let zfile = dir.join(&format!("zero_tail.{EXT}"));
        fs::write(&zfile, &zero_tail).unwrap();
        let err = host.load_from_path(Some(&zfile)).unwrap_err();
        assert!(
            err.contains("zero-filled") || err.contains("incomplete") || err.contains("corrupted"),
            "unexpected error: {err}"
        );
        assert_eq!(host.active_name(), Some("good_plugin"));
        assert_eq!(host.generations_loaded(), 1);
        assert!(unix_loader::staged_entries().is_empty());
    }

    #[test]
    fn plugin_oversize_host_input_uses_builtin_without_rollback() {
        let mut host = UiPluginHost::new(PluginConfig::default());
        let theme = ThemeTokens::default();
        let mock = Mock::new("steady", usize::MAX, Failure::Panic);
        host.load_backend(mock.clone(), "mock:steady").unwrap();
        let calls_after_smoke = mock.calls();

        let mut huge = status_model();
        huge.focused_title = "x".repeat(glyph_plugin_abi::MAX_PLUGIN_INPUT_BYTES + 1024);
        let dl = host.build_status_bar(&huge, 1280.0, &theme);
        assert_eq!(dl, build_status_bar(&huge, 1280.0, &theme));
        // Plugin was never invoked and never rolled back.
        assert_eq!(mock.calls(), calls_after_smoke);
        assert_eq!(host.active_name(), Some("steady"));
        assert!(host.take_runtime_events().is_empty());
    }

    #[test]
    fn plugin_bad_schema_hash_is_rejected_and_previous_kept() {
        let (dir, mut host, _) = host_with_baseline("schema");
        let output = good_output();
        let bad = build_cdylib(
            &dir,
            &CdylibSpec {
                schema_hash: UI_CHROME_SCHEMA_HASH ^ 1,
                ..good_spec("bad_schema", &output)
            },
        );
        let err = host.load_from_path(Some(&bad)).unwrap_err();
        assert_baseline_kept(&host, &err, "schema hash mismatch");
    }

    #[test]
    fn plugin_panics_are_caught_and_rolled_back() {
        let (dir, mut host, baseline) = host_with_baseline("panic");
        let output = good_output();
        // Panicking in a smoke op: refused at load.
        let at_load = build_cdylib(
            &dir,
            &CdylibSpec {
                panic_op: OP_UI_STATUS_BAR,
                ..good_spec("panic_status", &output)
            },
        );
        let err = host.load_from_path(Some(&at_load)).unwrap_err();
        assert_baseline_kept(&host, &err, &format!("rc={RC_PANIC}"));

        // Panicking only in the palette: passes smoke, then rolls back at runtime.
        let at_runtime = build_cdylib(
            &dir,
            &CdylibSpec {
                panic_op: OP_UI_PALETTE,
                ..good_spec("panic_palette", &output)
            },
        );
        let loaded = host.load_from_path(Some(&at_runtime)).unwrap();
        assert_eq!((loaded.name.as_str(), loaded.gen), ("panic_palette", 2));
        let theme = ThemeTokens::default();
        let dl = host.build_palette(&palette_model(), (600.0, 400.0), &theme);
        // The previous plugin (the baseline) answered the retry.
        assert_eq!(dl, baseline);
        assert_eq!(host.active_name(), Some("good_plugin"));
        assert_eq!(host.plugin_gen(), 3);
        let events = host.take_runtime_events();
        assert_eq!(events.len(), 1);
        let ev = &events[0];
        assert_eq!(
            (ev.gen, ev.ok, ev.name.as_deref()),
            (3, false, Some("panic_palette"))
        );
        let msg = ev.error.as_deref().unwrap();
        assert!(msg.contains("adversarial panic caught"), "{msg}");
        assert!(msg.contains("rolled back to good_plugin"), "{msg}");
        assert_eq!(host.last_error(), Some(msg));
    }

    #[test]
    fn plugin_invalid_geometry_fails_the_smoke_check() {
        let (dir, mut host, _) = host_with_baseline("geometry");
        let mut v: serde_json::Value = serde_json::from_str(&good_output()).unwrap();
        v["rects"][0]["rect"][2] = serde_json::json!(-5.0);
        let negative = v.to_string();
        let neg = build_cdylib(&dir, &good_spec("negative_geometry", &negative));
        let err = host.load_from_path(Some(&neg)).unwrap_err();
        assert_baseline_kept(&host, &err, "rect[0] has invalid geometry");

        // NaN cannot be written as a JSON number; serde_json writes `null`, which fails decoding.
        v["rects"][0]["rect"][2] = serde_json::Value::Null;
        let nan = v.to_string();
        let nan = build_cdylib(&dir, &good_spec("nan_geometry", &nan));
        let err = host.load_from_path(Some(&nan)).unwrap_err();
        assert_baseline_kept(&host, &err, "is not a UiDrawList");

        // A non-empty canvas with no rects is refused too.
        let blank = serde_json::to_string(&UiDrawList::new(320.0, 24.0)).unwrap();
        let blank = build_cdylib(&dir, &good_spec("blank", &blank));
        let err = host.load_from_path(Some(&blank)).unwrap_err();
        assert_baseline_kept(&host, &err, "drew no rects");
    }

    #[test]
    fn plugin_runtime_failure_rolls_back_to_previous_then_builtin() {
        let mut host = UiPluginHost::new(PluginConfig::default());
        let theme = ThemeTokens::default();

        // Fast path: nothing active, nothing invoked.
        let a = Mock::new("a", usize::MAX, Failure::Panic);
        assert_all_six_match_builtin(&mut host);

        host.load_backend(a.clone(), "mock:a").unwrap();
        assert_eq!(a.calls(), 3, "three smoke calls");
        let b = Mock::new("b", 3, Failure::Panic);
        let out = host.load_backend(b.clone(), "mock:b").unwrap();
        assert_eq!(
            (out.gen, out.generations_loaded, out.path.as_str()),
            (2, 2, "mock:b")
        );

        // 4th call on b fails -> rolled back to a, which answers the retry.
        let dl = host.build_status_bar(&status_model(), 1600.0, &theme);
        assert_eq!(dl, build_status_bar(&status_model(), 1600.0, &theme));
        assert_eq!((b.calls(), a.calls()), (4, 4));
        assert_eq!(host.active_name(), Some("a"));
        let ev = host.take_runtime_events();
        assert_eq!(ev.len(), 1);
        assert_eq!(
            (ev[0].gen, ev[0].ok, ev[0].name.as_deref()),
            (3, false, Some("b"))
        );
        assert!(ev[0].error.as_deref().unwrap().contains("rolled back to a"));

        // a keeps serving; b is gone for good.
        assert_all_six_match_builtin(&mut host);
        assert_eq!(b.calls(), 4);

        // Previous fails too: active (c) and previous (d) both fail -> built-in, two events.
        let d = Mock::new("d", 3, Failure::NegativeGeometry);
        let c = Mock::new("c", 3, Failure::NanAsNull);
        host.reset_to_builtin();
        host.load_backend(d.clone(), "mock:d").unwrap();
        host.load_backend(c.clone(), "mock:c").unwrap();
        let gen_before = host.plugin_gen();
        let dl = host.build_title_bar(&title_model(), 800.0, &theme);
        assert_eq!(dl, build_title_bar(&title_model(), 800.0, &theme));
        assert_eq!(host.active_name(), None);
        assert_eq!(host.plugin_gen(), gen_before + 2);
        let ev = host.take_runtime_events();
        assert_eq!(ev.len(), 2);
        assert_eq!(ev[0].name.as_deref(), Some("c"));
        assert!(ev[0]
            .error
            .as_deref()
            .unwrap()
            .contains("is not a UiDrawList"));
        assert_eq!(ev[1].name.as_deref(), Some("d"));
        let last = ev[1].error.as_deref().unwrap();
        assert!(
            last.contains("invalid geometry") && last.contains("built-in glyph-ui"),
            "{last}"
        );
        assert!(host.status().using_builtin_fallback);

        // A failing candidate never replaces the active plugin.
        let e = Mock::new("e", 1, Failure::Panic);
        let err = host.load_backend(e, "mock:e").unwrap_err();
        assert!(err.contains("failed smoke test"), "{err}");
        assert_eq!(host.active_name(), None);
    }

    #[test]
    fn plugin_long_host_title_falls_back_without_rolling_back_faithful_plugin() {
        if std::env::var_os("GLYPH_SKIP_DLOPEN_E2E").is_some_and(|v| v == "1") {
            return;
        }
        let built = ensure_fresh_glyph_ui_live();
        let dir = TestDir::new("longtitle");
        let lib = dir.join(&format!("libglyph_ui_live.{EXT}"));
        fs::copy(&built, &lib).unwrap();
        let mut host = UiPluginHost::new(PluginConfig {
            enabled: true,
            allow_dir: Some(dir.0.clone()),
            initial_plugin: Some(lib),
        });
        host.load_from_path(None).unwrap();
        let theme = ThemeTokens::default();
        // A 5 KiB window title exceeds MAX_PLUGIN_TEXT_RUN_BYTES (4 KiB) in both the plugin and
        // the built-in builder: host must fall back cleanly WITHOUT rolling back `glyph-ui-live`.
        let mut long_model = status_model();
        long_model.focused_title =
            "T".repeat(glyph_ui::plugin_wire::MAX_PLUGIN_TEXT_RUN_BYTES + 1024);
        let dl = host.build_status_bar(&long_model, 1280.0, &theme);
        assert_eq!(dl, build_status_bar(&long_model, 1280.0, &theme));
        assert_eq!(host.active_name(), Some("glyph-ui-live"));
        assert!(host.take_runtime_events().is_empty());
        assert_eq!(host.last_error(), None);
    }

    #[test]
    fn plugin_trust_private_group_raw_symlink_and_parent_dir_checks() {
        let euid = local_sock::current_euid();
        // SAFETY: `getegid` is always safe and thread-safe.
        let egid = unsafe { libc::getegid() };
        assert!(!unix_loader::is_private_group(egid.wrapping_add(1), euid));
        assert!(unix_loader::symlink_owner_trusted(0, euid));
        assert!(unix_loader::symlink_owner_trusted(euid, euid));
        assert!(!unix_loader::symlink_owner_trusted(
            euid.wrapping_add(1).max(1),
            euid
        ));

        // Raw `..` in allow_dir is rejected before canonicalization.
        let dir = TestDir::new("rawcheck");
        fs::create_dir(dir.0.join("sub")).unwrap();
        let with_dotdot = dir.0.join("sub").join("..");
        let err = unix_loader::validate_raw_path_components(&with_dotdot, euid).unwrap_err();
        assert!(err.contains("'..'"), "{err}");

        // Group-writable dir/file behavior matches `is_private_group(egid, euid)`.
        let gdir = dir.join("gwritable");
        fs::create_dir(&gdir).unwrap();
        fs::set_permissions(&gdir, fs::Permissions::from_mode(0o775)).unwrap();
        let output = good_output();
        let art = build_cdylib(&dir, &good_spec("grp_check", &output));
        let art_in_gdir = gdir.join(format!("grp_check.{EXT}"));
        fs::copy(&art, &art_in_gdir).unwrap();
        fs::set_permissions(&art_in_gdir, fs::Permissions::from_mode(0o664)).unwrap();

        let mut host = UiPluginHost::new(PluginConfig {
            enabled: true,
            allow_dir: Some(gdir.clone()),
            initial_plugin: Some(art_in_gdir.clone()),
        });
        if unix_loader::is_private_group(egid, euid) {
            host.load_from_path(None)
                .expect("0o775/0o664 under a private group must be accepted");
        } else {
            let err = host.load_from_path(None).unwrap_err();
            assert!(
                err.contains("untrusted") || err.contains("non-private"),
                "{err}"
            );
        }

        // If the user belongs to any supplementary group != egid, `chown` a 0o664 artifact to it
        // and verify it is rejected as a non-private group.
        let mut groups = [0 as libc::gid_t; 64];
        // SAFETY: `groups` is writable for 64 `gid_t` entries.
        let n = unsafe { libc::getgroups(groups.len() as libc::c_int, groups.as_mut_ptr()) };
        if n > 0 {
            if let Some(&other_gid) = groups[..n as usize].iter().find(|&&g| g != egid) {
                let sdir = TestDir::new("suppgid");
                let sart = sdir.join(&format!("supp.{EXT}"));
                fs::copy(&art, &sart).unwrap();
                fs::set_permissions(&sart, fs::Permissions::from_mode(0o664)).unwrap();
                let c_path = std::ffi::CString::new(sart.as_os_str().as_encoded_bytes()).unwrap();
                // SAFETY: valid NUL-terminated path, current user owns the file and belongs to `other_gid`.
                let rc = unsafe { libc::chown(c_path.as_ptr(), u32::MAX, other_gid) };
                if rc == 0 {
                    let mut shost = UiPluginHost::new(enabled(&sdir));
                    let err = shost.load_from_path(Some(&sart)).unwrap_err();
                    assert!(err.contains("non-private gid"), "{err}");
                }
            }
        }
    }

    #[test]
    fn plugin_identity_filter_transitions_deterministically() {
        let mut prev = Some((1, 100));
        // Same inode (in-place write) -> ignore.
        assert!(!identity_changed(&mut prev, Some((1, 100))));
        assert_eq!(prev, Some((1, 100)));
        // Missing (removed before hardlink uplift) -> reset to None without firing.
        assert!(!identity_changed(&mut prev, None));
        assert_eq!(prev, None);
        // Recreated (even with same or new inode) -> fire!
        assert!(identity_changed(&mut prev, Some((1, 200))));
        assert_eq!(prev, Some((1, 200)));
        // Duplicate notification on new inode -> ignore.
        assert!(!identity_changed(&mut prev, Some((1, 200))));
    }

    #[test]
    fn plugin_file_watcher_wakes_on_rename_not_on_sibling_or_inplace_churn() {
        use std::os::unix::fs::MetadataExt as _;

        assert!(PluginFileWatcher::start(None, || {}).is_none());
        let dir = TestDir::new("watch");
        let lib = dir.join(&format!("libui.{EXT}"));
        // Over the watcher's 1 MiB content cap, like a real plugin build.
        let big = vec![0x11_u8; 2 * 1024 * 1024];
        fs::write(&lib, &big).unwrap();
        let old_ino = fs::metadata(&lib).unwrap().ino();
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let lib_cb = lib.clone();
        let (tx, rx) = mpsc::channel::<u64>();
        let tx = std::sync::Mutex::new(tx);
        let watcher = PluginFileWatcher::start(Some(&lib), move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
            let ino = fs::metadata(&lib_cb).map(|m| m.ino()).unwrap_or(0);
            let _ = tx.lock().unwrap().send(ino);
        })
        .unwrap();
        assert!(!watcher.take_changed());

        // Sibling churn and same-inode in-place writes must NOT wake the plugin watcher.
        // Recording the target inode inside the wake callback guarantees that if the filter is
        // reverted, the first wake observes `old_ino != new_ino` and fails deterministically.
        let sibling = dir.join("libother.so");
        fs::write(&sibling, b"noise").unwrap();
        fs::remove_file(&sibling).unwrap();
        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new().append(true).open(&lib).unwrap();
            f.write_all(b"partial-write").unwrap();
        }

        let staged = dir.join(".libui.new");
        let mut next = big;
        next[0] = 0x22;
        fs::write(&staged, &next).unwrap();
        let new_ino = fs::metadata(&staged).unwrap().ino();
        assert_ne!(old_ino, new_ino);
        fs::rename(&staged, &lib).unwrap();
        let first_wake_ino = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("atomic rename must wake the plugin watcher");
        assert_eq!(
            first_wake_ino, new_ino,
            "first wake must observe renamed inode (in-place/sibling churn would report old_ino)"
        );
        assert!(watcher.take_changed());
        assert!(!watcher.take_changed());
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            1,
            "sibling churn and in-place write must emit zero wakes before the atomic rename"
        );
    }
}
