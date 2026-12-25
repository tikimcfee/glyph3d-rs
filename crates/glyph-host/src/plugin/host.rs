//! Main-thread [`UiPluginHost`] lifecycle, ABA-proof generational slot management, rollback
//! state machine, and UI chrome builder dispatch.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use glyph_plugin_abi::{
    AbiDigest, ByteSlicePlugin, ClaimOutcome, HotHandle, HotTable, UiPluginOp, UI_CHROME_ABI_DIGEST,
};
use glyph_ui::{
    build_minimap, build_palette, build_perf_hud, build_title_bar, MinimapInputRef, MinimapModel,
    PaletteInputRef, PaletteModel, PerfHudInputRef, PerfHudModel, ThemeTokens, TitleBarInputRef,
    TitleBarModel, UiDrawList,
};
use serde::Serialize;

use super::invoke::{call_plugin, smoke_test, LazyBuiltinFallback};
use super::types::{
    PluginConfig, PluginReloadOutcome, PluginRuntimeEvent, PluginStatusSnapshot,
    MAX_GENERATIONS_WARN,
};
#[cfg(unix)]
use super::unix_loader;

/// Label reported in rollback messages when no plugin remains active.
const BUILTIN_LABEL: &str = "built-in glyph-ui";

/// One installed plugin generation, backed by an ABA-proof [`HotHandle`] in [`PluginSlots::table`].
pub(super) struct InstalledPlugin {
    handle: HotHandle,
    abi_digest: AbiDigest,
    name: String,
    /// Source path (`cdylib`) or caller label (`load_backend`).
    source: String,
}

/// Active/previous plugin generation pair backed by an ABA-proof [`HotTable`].
pub(super) struct PluginSlots {
    pub(super) table: HotTable,
    active: Option<InstalledPlugin>,
    previous: Option<InstalledPlugin>,
}

impl PluginSlots {
    fn new() -> Self {
        Self {
            table: HotTable::with_capacity(64),
            active: None,
            previous: None,
        }
    }

    fn active(&self) -> Option<&InstalledPlugin> {
        self.active.as_ref()
    }

    fn retire(&self, installed: InstalledPlugin) {
        let _ = self
            .table
            .try_drop::<Arc<dyn ByteSlicePlugin>>(installed.handle, installed.abi_digest);
    }

    fn install(
        &mut self,
        backend: Arc<dyn ByteSlicePlugin>,
        name: String,
        abi_digest: AbiDigest,
        source: String,
    ) -> Result<(), String> {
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
            self.retire(old_prev);
        }
        if let Some(old_active) = self.active.take() {
            self.previous = Some(old_active);
        }
        self.active = Some(InstalledPlugin {
            handle,
            abi_digest,
            name,
            source,
        });
        Ok(())
    }

    fn retire_all(&mut self) {
        if let Some(old) = self.active.take() {
            self.retire(old);
        }
        if let Some(old) = self.previous.take() {
            self.retire(old);
        }
    }

    fn claim_active(&self) -> Option<ClaimOutcome<Arc<dyn ByteSlicePlugin>>> {
        let active = self.active.as_ref()?;
        Some(self.table.try_with::<Arc<dyn ByteSlicePlugin>, _>(
            active.handle,
            UI_CHROME_ABI_DIGEST,
            Arc::clone,
        ))
    }

    fn pop_active_to_previous(&mut self) -> Option<String> {
        let failed = self.active.take();
        let failed_name = failed.as_ref().map(|p| p.name.clone());
        if let Some(old) = failed {
            self.retire(old);
        }
        self.active = self.previous.take();
        failed_name
    }
}

/// Main-thread owner of the active Tier-2 UI chrome plugin and rollback history.
pub struct UiPluginHost {
    config: PluginConfig,
    pub(super) slots: PluginSlots,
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
            slots: PluginSlots::new(),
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
        self.slots.active().map(|p| p.handle)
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
        self.slots.active().map(|p| p.name.as_str())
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
        let active = self.slots.active();
        PluginStatusSnapshot {
            enabled: self.config.enabled,
            allow_dir: self
                .config
                .allow_dir
                .as_ref()
                .map(|p| p.display().to_string()),
            loaded: active.is_some(),
            name: active.map(|p| p.name.clone()),
            path: match active {
                Some(p) => Some(p.source.clone()),
                None => self.active_path().map(|p| p.display().to_string()),
            },
            abi_digest: active.map(|p| p.abi_digest.to_hex()),
            gen: self.gen,
            generations_loaded: self.generations_loaded,
            max_generations_warn: MAX_GENERATIONS_WARN,
            generation_warning: self.generations_loaded >= MAX_GENERATIONS_WARN,
            last_reload_ms: self.last_reload_ms,
            last_error: self.last_error.clone(),
            using_builtin_fallback: active.is_none(),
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
        self.slots
            .install(backend, name.clone(), abi_digest, source.clone())?;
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
        self.slots.retire_all();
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
        if self.slots.active().is_none() {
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
        let mut fallback = LazyBuiltinFallback::new(builtin);
        while let Some(claim) = self.slots.claim_active() {
            let backend = match claim {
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
                    if fallback.exceeds_caps() {
                        log::warn!(
                            "stage ui plugin: {} input exceeds draw-list validation/size caps ({e}); \
                             using built-in without rolling back plugin",
                            op.as_str()
                        );
                        return fallback.into_draw_list();
                    }
                    self.roll_back(op, &e);
                }
            }
        }
        fallback.into_draw_list()
    }

    fn roll_back(&mut self, op: UiPluginOp, err: &str) {
        let failed_name = self.slots.pop_active_to_previous();
        self.gen = self.gen.saturating_add(1);
        let now = self
            .slots
            .active()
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
