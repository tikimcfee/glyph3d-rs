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

use glyph_plugin_abi::{
    AbiDigest, ByteSlicePlugin, ClaimOutcome, HotHandle, HotTable, UiPluginOp, UI_CHROME_ABI_DIGEST,
};
use glyph_ui::{
    build_minimap, build_palette, build_perf_hud, build_title_bar, validate_draw_list,
    MinimapInputRef, MinimapModel, MinimapWindow, MinimapWorkspace, PaletteInputRef, PaletteModel,
    PerfHudInputRef, PerfHudModel, ThemeTokens, TitleBarInputRef, TitleBarModel, UiDrawList,
};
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

/// One installed plugin generation, backed by an ABA-proof [`HotHandle`] in [`UiPluginHost::table`].
struct InstalledPlugin {
    handle: HotHandle,
    abi_digest: AbiDigest,
    name: String,
    /// Source path (`cdylib`) or caller label (`load_backend`).
    source: String,
}

/// Main-thread owner of the active Tier-2 UI chrome plugin and rollback history.
pub struct UiPluginHost {
    config: PluginConfig,
    /// ABA-proof generational handle table owning installed plugin backends.
    table: HotTable,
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
            table: HotTable::with_capacity(64),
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

    /// Underlying ABA-proof generational handle of the active plugin (tests & diagnostics).
    #[cfg(test)]
    pub(crate) fn active_handle(&self) -> Option<HotHandle> {
        self.active.as_ref().map(|p| p.handle)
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
            abi_digest: self.active.as_ref().map(|p| p.abi_digest.to_hex()),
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
                match self.install(backend, source, started, false) {
                    Ok(outcome) => {
                        self.last_path = Some(target);
                        Ok(outcome)
                    }
                    Err(e) => {
                        log::warn!("stage ui plugin: install failed: {e}");
                        self.last_error = Some(e.clone());
                        Err(e)
                    }
                }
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
        let got_abi = backend.abi_digest();
        if got_abi != UI_CHROME_ABI_DIGEST {
            let msg = format!(
                "plugin {label} ABI digest mismatch: got {got_abi}, expected {UI_CHROME_ABI_DIGEST}"
            );
            log::warn!("stage ui plugin: {msg}");
            self.last_error = Some(msg.clone());
            return Err(msg);
        }
        match smoke_test(backend.as_ref()) {
            Ok(()) => self.install(backend, label.to_owned(), started, true),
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

    fn retire_installed(&self, installed: InstalledPlugin) {
        let _ = self
            .table
            .try_drop::<Arc<dyn ByteSlicePlugin>>(installed.handle, installed.abi_digest);
    }

    /// Install a smoke-tested candidate, keeping the old active plugin as the rollback target.
    fn install(
        &mut self,
        backend: Arc<dyn ByteSlicePlugin>,
        source: String,
        started: Instant,
        count_generation: bool,
    ) -> Result<PluginReloadOutcome, String> {
        let name = backend.name().to_owned();
        let abi_digest = backend.abi_digest();
        // Insert before mutating `active`/`previous` so an exhausted table leaves current state
        // intact. (Table capacity is 64 and at most 2 slots stay live at rest, so space is
        // guaranteed unless a single process retires all 64 * 1_048_575 slots.)
        let handle = match self.table.insert_pinned(backend, abi_digest) {
            Ok(h) => h,
            Err(_) => {
                return Err(
                    "stage ui plugin generational handle table exhausted; restart Stage".to_owned(),
                );
            }
        };
        if let Some(old_prev) = self.previous.take() {
            self.retire_installed(old_prev);
        }
        if let Some(old_active) = self.active.take() {
            self.previous = Some(old_active);
        }
        self.active = Some(InstalledPlugin {
            handle,
            abi_digest,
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
        let digest_hex = abi_digest.to_hex();
        log::info!(
            "stage ui plugin: gen {} active: {name} ({source}, abi={digest_hex})",
            self.gen
        );
        Ok(PluginReloadOutcome {
            gen: self.gen,
            name,
            path: source,
            abi_digest: digest_hex,
            reload_ms,
            generations_loaded: self.generations_loaded,
        })
    }

    /// Revert immediately to compiled-in `glyph-ui` builders without restarting Stage.
    pub fn reset_to_builtin(&mut self) -> u64 {
        if let Some(old) = self.active.take() {
            self.retire_installed(old);
        }
        if let Some(old) = self.previous.take() {
            self.retire_installed(old);
        }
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
            let backend = match self.table.try_with::<Arc<dyn ByteSlicePlugin>, _>(
                active.handle,
                UI_CHROME_ABI_DIGEST,
                Arc::clone,
            ) {
                ClaimOutcome::Claimed(b) => b,
                ClaimOutcome::Busy => {
                    self.roll_back(op, "active plugin handle is already borrowed (busy)");
                    continue;
                }
                ClaimOutcome::Invalid => {
                    self.roll_back(op, "active plugin handle is stale or ABI-mismatched");
                    continue;
                }
            };
            match call_plugin(backend.as_ref(), op, &bytes) {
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
        let failed_name = failed.as_ref().map(|p| p.name.clone());
        if let Some(old) = failed {
            self.retire_installed(old);
        }
        self.active = self.previous.take();
        self.gen = self.gen.saturating_add(1);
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

    /// Build a window titlebar via the active plugin (with automatic rollback) or built-in `glyph-ui`.
    pub fn build_title_bar(
        &mut self,
        model: &TitleBarModel,
        width: f32,
        theme: &ThemeTokens,
    ) -> UiDrawList {
        let input = TitleBarInputRef {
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
        let input = MinimapInputRef { model, size, theme };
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
        let input = PaletteInputRef { model, size, theme };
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
        let input = PerfHudInputRef {
            model,
            output_size,
            theme,
        };
        self.build_via(UiPluginOp::PerfHud, &input, || {
            build_perf_hud(model, output_size, theme)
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
    let title = TitleBarModel {
        window_id: 1,
        title: "smoke tab".into(),
        app_id: "smoke".into(),
        focused: true,
        urgent: false,
        tabs: vec![(1, "smoke tab".into(), true), (2, "other".into(), false)],
        status_badge: Some(("3".into(), [0.9, 0.5, 0.1, 1.0])),
        leading_inset: 0.0,
    };
    let minimap = MinimapModel {
        workspaces: vec![MinimapWorkspace {
            workspace_id: 1,
            name: "smoke".into(),
            active: true,
            view_offset: 0.0,
            view_width: 1280.0,
            windows: vec![MinimapWindow {
                window_id: 1,
                rect: [0.0, 0.0, 640.0, 480.0],
                focused: true,
                urgent: false,
            }],
        }],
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
            UiPluginOp::TitleBar,
            serde_json::to_vec(&TitleBarInputRef {
                model: &title,
                width: 640.0,
                theme: &theme,
            }),
        ),
        (
            UiPluginOp::Minimap,
            serde_json::to_vec(&MinimapInputRef {
                model: &minimap,
                size: (240.0, 96.0),
                theme: &theme,
            }),
        ),
        (
            UiPluginOp::PerfHud,
            serde_json::to_vec(&PerfHudInputRef {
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
mod unix_loader;

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use glyph_plugin_abi::{
        PluginCallError, PluginDescriptor, OP_UI_PALETTE, OP_UI_TITLE_BAR, PLUGIN_ABI_MAGIC,
        PLUGIN_ABI_VERSION, RC_PANIC, UI_CHROME_ABI_DIGEST,
    };
    use glyph_ui::{MinimapInput, PaletteInput, PerfHudInput, TitleBarInput};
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
            entries: vec![
                glyph_ui::PaletteEntry::Item {
                    index: 0,
                    label: "reload".into(),
                    category: "Apps & Stage".into(),
                    shortcut: "Reload".into(),
                },
                glyph_ui::PaletteEntry::Item {
                    index: 1,
                    label: "reset".into(),
                    category: "View & Workspaces".into(),
                    shortcut: "Reset".into(),
                },
            ],
            selected: 1,
            filtered_count: 2,
            total_count: 2,
            show_category_tags: true,
            ..PaletteModel::default()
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

    /// Build all four surfaces through `host` and compare each with the built-in builder.
    fn assert_all_four_match_builtin(host: &mut UiPluginHost) {
        let theme = ThemeTokens::default();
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
    }

    // ── In-process mock backends ──────────────────────────────────────────────

    /// Decode with the owned wire types and run the built-in builder (what `glyph-ui-live` does).
    fn faithful(op: u32, input: &[u8]) -> Result<Vec<u8>, PluginCallError> {
        let bad = |e: serde_json::Error| PluginCallError::new(2, e.to_string());
        let dl = match UiPluginOp::from_u32(op) {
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
        abi_version: u32,
        descriptor_size: u32,
        abi_digest: AbiDigest,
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
pub struct AbiDigest {{ lo: u64, hi: u64 }}
#[repr(C)]
pub struct PluginDescriptor {{
    magic: u32, abi_version: u32, kind: u32, descriptor_size: u32,
    abi_digest: AbiDigest, name_ptr: *const u8, name_len: usize,
}}
#[repr(transparent)]
struct SyncDesc(PluginDescriptor);
unsafe impl Sync for SyncDesc {{}}
type HostWriteFn = extern "C" fn(*mut c_void, *const u8, usize) -> i32;
static NAME: &[u8] = b"{name}";
static OUTPUT: &[u8] = br##"{output}"##;
static DESC: SyncDesc = SyncDesc(PluginDescriptor {{
    magic: {magic}, abi_version: {abi_version}, kind: 1, descriptor_size: {descriptor_size},
    abi_digest: AbiDigest {{ lo: {digest_lo}, hi: {digest_hi} }},
    name_ptr: NAME.as_ptr(), name_len: NAME.len(),
}});
#[no_mangle]
pub extern "C" fn glyph_plugin_descriptor() -> *const PluginDescriptor {{
    &DESC.0 as *const PluginDescriptor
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
            abi_version = spec.abi_version,
            descriptor_size = spec.descriptor_size,
            digest_lo = spec.abi_digest.lo,
            digest_hi = spec.abi_digest.hi,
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
            abi_version: PLUGIN_ABI_VERSION,
            descriptor_size: PluginDescriptor::EXPECTED_SIZE,
            abi_digest: UI_CHROME_ABI_DIGEST,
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
        assert_all_four_match_builtin(&mut host);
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
        let t = serde_json::to_vec(&TitleBarInputRef {
            model: &title_model(),
            width: 11.0,
            theme: &theme,
        })
        .unwrap();
        let t: TitleBarInput = serde_json::from_slice(&t).unwrap();
        assert_eq!(
            (t.model, t.width, t.theme),
            (title_model(), 11.0, theme.clone())
        );
        let m = serde_json::to_vec(&MinimapInputRef {
            model: &minimap_model(),
            size: (1.0, 2.0),
            theme: &theme,
        })
        .unwrap();
        let m: MinimapInput = serde_json::from_slice(&m).unwrap();
        assert_eq!((m.model, m.size), (minimap_model(), (1.0, 2.0)));
        let p = serde_json::to_vec(&PaletteInputRef {
            model: &palette_model(),
            size: (3.0, 4.0),
            theme: &theme,
        })
        .unwrap();
        let p: PaletteInput = serde_json::from_slice(&p).unwrap();
        assert_eq!((p.model, p.size), (palette_model(), (3.0, 4.0)));
        let h = serde_json::to_vec(&PerfHudInputRef {
            model: &perf_model(),
            output_size: (5.0, 6.0),
            theme: &theme,
        })
        .unwrap();
        let h: PerfHudInput = serde_json::from_slice(&h).unwrap();
        assert_eq!((h.model, h.output_size), (perf_model(), (5.0, 6.0)));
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
        assert_all_four_match_builtin(&mut host);
        assert!(host.take_runtime_events().is_empty());

        // Reload (bare: the last loaded path) is a fresh generation.
        let second = host.load_from_path(None).unwrap();
        assert_eq!((second.gen, second.generations_loaded), (2, 2));
        assert!(unix_loader::staged_entries().is_empty());
        assert_all_four_match_builtin(&mut host);

        let gen = host.reset_to_builtin();
        assert_eq!(gen, 3);
        let st = host.status();
        assert!(!st.loaded && st.using_builtin_fallback && st.name.is_none());
        assert_eq!(st.generations_loaded, 2);
        assert_all_four_match_builtin(&mut host);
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

        let mut huge = title_model();
        huge.tabs.clear();
        huge.title = "x".repeat(glyph_plugin_abi::MAX_PLUGIN_INPUT_BYTES + 1024);
        let dl = host.build_title_bar(&huge, 1280.0, &theme);
        assert_eq!(dl, build_title_bar(&huge, 1280.0, &theme));
        // Plugin was never invoked and never rolled back.
        assert_eq!(mock.calls(), calls_after_smoke);
        assert_eq!(host.active_name(), Some("steady"));
        assert!(host.take_runtime_events().is_empty());
    }

    #[test]
    fn plugin_bad_abi_digest_version_and_size_are_rejected_and_previous_kept() {
        let (dir, mut host, _) = host_with_baseline("abi_digest");
        assert_eq!(
            host.status().abi_digest.as_deref(),
            Some(UI_CHROME_ABI_DIGEST.to_hex().as_str())
        );
        let output = good_output();

        // Single-bit flip in low 64 bits of 128-bit BLAKE3 ABI digest.
        let bad_lo = build_cdylib(
            &dir,
            &CdylibSpec {
                abi_digest: AbiDigest::from_words(
                    UI_CHROME_ABI_DIGEST.lo ^ 1,
                    UI_CHROME_ABI_DIGEST.hi,
                ),
                ..good_spec("bad_abi_lo", &output)
            },
        );
        let err = host.load_from_path(Some(&bad_lo)).unwrap_err();
        assert_baseline_kept(&host, &err, "ABI digest mismatch");

        // Single-bit flip in high 64 bits of 128-bit BLAKE3 ABI digest.
        let bad_hi = build_cdylib(
            &dir,
            &CdylibSpec {
                abi_digest: AbiDigest::from_words(
                    UI_CHROME_ABI_DIGEST.lo,
                    UI_CHROME_ABI_DIGEST.hi ^ 1,
                ),
                ..good_spec("bad_abi_hi", &output)
            },
        );
        let err = host.load_from_path(Some(&bad_hi)).unwrap_err();
        assert_baseline_kept(&host, &err, "ABI digest mismatch");

        // Descriptor struct size drift rejected.
        let bad_size = build_cdylib(
            &dir,
            &CdylibSpec {
                descriptor_size: PluginDescriptor::EXPECTED_SIZE + 8,
                ..good_spec("bad_size", &output)
            },
        );
        let err = host.load_from_path(Some(&bad_size)).unwrap_err();
        assert_baseline_kept(&host, &err, "descriptor_size mismatch");

        // Stale v1 plugin returning an actual smaller 16-byte header-only struct rejected cleanly
        // without reading trailing bytes.
        let header_only_src = format!(
            r###"
use std::ffi::c_void;
#[repr(C)]
pub struct HeaderOnly {{ magic: u32, abi_version: u32, kind: u32, descriptor_size: u32 }}
static HDR: HeaderOnly = HeaderOnly {{ magic: {magic}, abi_version: 1, kind: 1, descriptor_size: 16 }};
#[no_mangle]
pub extern "C" fn glyph_plugin_descriptor() -> *const HeaderOnly {{ &HDR as *const HeaderOnly }}
#[no_mangle]
pub extern "C" fn glyph_plugin_invoke(_: u32, _: *const u8, _: usize, _: *mut c_void, _: extern "C" fn(*mut c_void, *const u8, usize) -> i32, _: *mut c_void, _: extern "C" fn(*mut c_void, *const u8, usize) -> i32) -> i32 {{ 0 }}
"###,
            magic = PLUGIN_ABI_MAGIC
        );
        let header_rs = dir.join("stale_v1_header.rs");
        fs::write(&header_rs, header_only_src).unwrap();
        let stale_v1 = dir.join(&format!("libstale_v1_header.{EXT}"));
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
        assert!(std::process::Command::new(&rustc)
            .args([
                "--edition",
                "2021",
                "--crate-type",
                "cdylib",
                "-A",
                "warnings",
                "--crate-name",
                "stale_v1_header",
            ])
            .arg("-o")
            .arg(&stale_v1)
            .arg(&header_rs)
            .status()
            .unwrap()
            .success());
        let err = host.load_from_path(Some(&stale_v1)).unwrap_err();
        assert_baseline_kept(&host, &err, "ABI version mismatch");

        // Null descriptor pointer rejected cleanly before any dereference.
        let null_src = r###"
use std::ffi::c_void;
#[no_mangle]
pub extern "C" fn glyph_plugin_descriptor() -> *const c_void { core::ptr::null() }
#[no_mangle]
pub extern "C" fn glyph_plugin_invoke(_: u32, _: *const u8, _: usize, _: *mut c_void, _: extern "C" fn(*mut c_void, *const u8, usize) -> i32, _: *mut c_void, _: extern "C" fn(*mut c_void, *const u8, usize) -> i32) -> i32 { 0 }
"###;
        let null_rs = dir.join("null_desc.rs");
        fs::write(&null_rs, null_src).unwrap();
        let null_lib = dir.join(&format!("libnull_desc.{EXT}"));
        assert!(std::process::Command::new(&rustc)
            .args([
                "--edition",
                "2021",
                "--crate-type",
                "cdylib",
                "-A",
                "warnings",
                "--crate-name",
                "null_desc",
            ])
            .arg("-o")
            .arg(&null_lib)
            .arg(&null_rs)
            .status()
            .unwrap()
            .success());
        let err = host.load_from_path(Some(&null_lib)).unwrap_err();
        assert_baseline_kept(&host, &err, "pointer is null");

        // In-process backend with wrong ABI digest is rejected at load time (not deferred to draw).
        struct WrongAbiBackend;
        impl ByteSlicePlugin for WrongAbiBackend {
            fn name(&self) -> &str {
                "wrong-abi-backend"
            }
            fn abi_digest(&self) -> AbiDigest {
                AbiDigest::from_words(UI_CHROME_ABI_DIGEST.lo ^ 1, UI_CHROME_ABI_DIGEST.hi)
            }
            fn invoke(&self, _op: u32, _input: &[u8]) -> Result<Vec<u8>, PluginCallError> {
                Ok(Vec::new())
            }
        }
        let err = host
            .load_backend(Arc::new(WrongAbiBackend), "wrong-abi")
            .unwrap_err();
        assert_baseline_kept(&host, &err, "ABI digest mismatch");
    }

    #[test]
    fn plugin_generational_handle_retires_across_reload_and_reset() {
        let (dir, mut host, _) = host_with_baseline("gen_handle");
        let h1 = host.active_handle().expect("active handle");
        assert_eq!(h1.slot_gen(), 1);

        let output = good_output();
        let gen2 = build_cdylib(&dir, &good_spec("gen2_plugin", &output));
        let out2 = host.load_from_path(Some(&gen2)).unwrap();
        assert_eq!(out2.abi_digest, UI_CHROME_ABI_DIGEST.to_hex());
        let h2 = host.active_handle().expect("gen2 handle");
        assert_ne!(h1, h2);

        // Third load evicts `h1` (was `previous`), retiring its slot generation.
        let gen3 = build_cdylib(&dir, &good_spec("gen3_plugin", &output));
        let _ = host.load_from_path(Some(&gen3)).unwrap();
        assert_eq!(
            host.table
                .try_with::<Arc<dyn ByteSlicePlugin>, _>(h1, UI_CHROME_ABI_DIGEST, |b| b
                    .name()
                    .to_owned()),
            ClaimOutcome::Invalid
        );

        // Reset retires both active and previous handles cleanly.
        let _ = host.reset_to_builtin();
        assert!(host.active_handle().is_none());
        assert_eq!(
            host.table
                .try_with::<Arc<dyn ByteSlicePlugin>, _>(h2, UI_CHROME_ABI_DIGEST, |b| b
                    .name()
                    .to_owned()),
            ClaimOutcome::Invalid
        );
    }

    #[test]
    fn plugin_panics_are_caught_and_rolled_back() {
        let (dir, mut host, baseline) = host_with_baseline("panic");
        let output = good_output();
        // Panicking in a smoke op: refused at load.
        let at_load = build_cdylib(
            &dir,
            &CdylibSpec {
                panic_op: OP_UI_TITLE_BAR,
                ..good_spec("panic_title", &output)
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
        assert_all_four_match_builtin(&mut host);

        host.load_backend(a.clone(), "mock:a").unwrap();
        assert_eq!(a.calls(), 3, "three smoke calls");
        let b = Mock::new("b", 3, Failure::Panic);
        let out = host.load_backend(b.clone(), "mock:b").unwrap();
        assert_eq!(
            (out.gen, out.generations_loaded, out.path.as_str()),
            (2, 2, "mock:b")
        );

        // 4th call on b fails -> rolled back to a, which answers the retry.
        let dl = host.build_title_bar(&title_model(), 1600.0, &theme);
        assert_eq!(dl, build_title_bar(&title_model(), 1600.0, &theme));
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
        assert_all_four_match_builtin(&mut host);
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
        let mut long_model = title_model();
        long_model.tabs.clear();
        long_model.title = "T".repeat(glyph_ui::plugin_wire::MAX_PLUGIN_TEXT_RUN_BYTES + 1024);
        let dl = host.build_title_bar(&long_model, 1280.0, &theme);
        assert_eq!(dl, build_title_bar(&long_model, 1280.0, &theme));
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
