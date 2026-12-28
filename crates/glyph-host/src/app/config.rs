//! Live config, shaders and file watchers, and the rule that stage.json is saved over only
//! when it still holds what Stage last read from it.

use super::*;
use crate::live::store::LIVE_DIR_NAME;
use crate::state_store::sanitize_namespace;

/// Resolved config, optional one-time seed source, and kept live-program directory for one Stage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ResolvedStagePaths {
    pub config_path: Option<PathBuf>,
    /// Base `stage.json` copied once on first boot when `--stage-isolated` is active and the
    /// instance's own `stage.json` does not exist yet.
    pub config_seed_from: Option<PathBuf>,
    pub live_dir: Option<PathBuf>,
}

pub(super) fn resolve_default_live_config_path(
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(xdg) = xdg_config_home.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("glyph3d").join("stage.json"));
    }
    if let Some(home) = home.filter(|v| !v.is_empty()) {
        let base = PathBuf::from(home);
        if cfg!(target_os = "macos") {
            return Some(
                base.join("Library")
                    .join("Application Support")
                    .join("glyph3d")
                    .join("stage.json"),
            );
        }
        return Some(base.join(".config").join("glyph3d").join("stage.json"));
    }
    None
}

/// Directory `<config_dir>/instances/<safe_ns>` for an isolated Stage instance derived from the
/// base `<config_dir>/stage.json` path.
pub(super) fn resolve_isolated_instance_dir(
    base_config_path: &Path,
    namespace: &str,
) -> Option<PathBuf> {
    let parent = base_config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())?;
    Some(parent.join("instances").join(sanitize_namespace(namespace)))
}

/// Pure resolver for `config_path`, one-time isolated seed path, and `live/` directory.
///
/// - `isolated == false` (default Stage): uses explicit `--stage-config` or `<config_dir>/stage.json`,
///   and `--stage-live-dir` or `<config_parent>/live` (100% unchanged).
/// - `isolated == true` (`--stage-isolated`):
///   - `config_path`: explicit `--stage-config`, else `<config_dir>/instances/<safe_ns>/stage.json`
///     (with `config_seed_from = Some(base_stage_json)` so first boot inherits tuned settings once
///     without sharing writes or file watches).
///   - `live_dir`: explicit `--stage-live-dir`, else `<config_dir>/instances/<safe_ns>/live`
///     (falling back to `<config_parent>/live` only if no base config directory exists).
pub(super) fn resolve_stage_config_and_live_paths(
    explicit_config: Option<&Path>,
    explicit_live_dir: Option<&Path>,
    isolated: bool,
    namespace: &str,
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> ResolvedStagePaths {
    let base_config = resolve_default_live_config_path(xdg_config_home, home);
    if !isolated {
        let config_path = explicit_config.map(Path::to_path_buf).or(base_config);
        let live_dir = explicit_live_dir.map(Path::to_path_buf).or_else(|| {
            config_path
                .as_deref()
                .and_then(|p| p.parent().filter(|d| !d.as_os_str().is_empty()))
                .map(|d| d.join(LIVE_DIR_NAME))
        });
        return ResolvedStagePaths {
            config_path,
            config_seed_from: None,
            live_dir,
        };
    }

    let instance_dir = base_config
        .as_deref()
        .and_then(|base| resolve_isolated_instance_dir(base, namespace));
    let (config_path, config_seed_from) = match explicit_config {
        Some(explicit) => (Some(explicit.to_path_buf()), None),
        None => {
            let iso_cfg = instance_dir.as_ref().map(|d| d.join("stage.json"));
            let seed = iso_cfg.as_ref().and_then(|_| base_config.clone());
            (iso_cfg, seed)
        }
    };
    let live_dir = explicit_live_dir
        .map(Path::to_path_buf)
        .or_else(|| instance_dir.map(|d| d.join(LIVE_DIR_NAME)))
        .or_else(|| {
            config_path
                .as_deref()
                .and_then(|p| p.parent().filter(|d| !d.as_os_str().is_empty()))
                .map(|d| d.join(LIVE_DIR_NAME))
        });
    ResolvedStagePaths {
        config_path,
        config_seed_from,
        live_dir,
    }
}

pub(super) fn resolve_stage_paths_from_env(opts: &StageOptions) -> ResolvedStagePaths {
    resolve_stage_config_and_live_paths(
        opts.config_path.as_deref(),
        opts.live_dir.as_deref(),
        opts.isolated,
        &opts.termd_ns,
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// One-time first-boot seed for `--stage-isolated`: if `isolated_path` does not exist yet and
/// `base_path` exists as a bounded regular file, atomically copies `base_path` into
/// `isolated_path` (`0o700` parent directory, `0o600` file). Never overwrites an existing file.
/// Returns `Ok(true)` if seeded, `Ok(false)` if skipped (already exists or base absent).
pub(super) fn seed_isolated_config_if_missing(
    base_path: &Path,
    isolated_path: &Path,
) -> Result<bool, String> {
    if base_path == isolated_path || isolated_path.symlink_metadata().is_ok() {
        return Ok(false);
    }
    let bytes = match read_bounded_regular_file(base_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(format!(
                "reading base stage config {} for isolated seed: {e}",
                base_path.display()
            ));
        }
    };
    write_private_config_bytes(isolated_path, &bytes)?;
    Ok(true)
}

impl StageApp {
    pub(super) fn apply_live_config_inner(
        &mut self,
        next: StageLiveConfig,
        persist: bool,
        clear_cli_wm_mod: bool,
    ) -> Result<u64, String> {
        next.validate()?;
        // Persist FIRST before mutating any in-memory subsystem so a failed `--persist` leaves
        // live WM/animator/compositor state and `GetConfig` 100% consistent. A save refused
        // because the file on disk isn't what Stage read still applies live, then reports it.
        let mut save_refused = None;
        if persist {
            let target = self.config_path.clone().ok_or_else(|| {
                "cannot persist live config: no config path configured (pass --stage-config or set XDG_CONFIG_HOME/HOME)".to_owned()
            })?;
            match save_config_if_unchanged(&target, &next, self.config_read.as_deref())? {
                ConfigSave::Saved(bytes) => {
                    self.config_status = ConfigStatus::Clean;
                    if let Some(watch) =
                        self.watchers.config.as_mut().filter(|w| w.path() == target)
                    {
                        watch.record_written(bytes.clone());
                    }
                    self.config_read = Some(bytes);
                }
                ConfigSave::Refused(why) => save_refused = Some(why),
            }
        }
        let dock_changed = next.dock != self.live_config.dock;
        let titlebar_height_changed =
            (next.theme.titlebar_height - self.live_config.theme.titlebar_height).abs() > 1e-3;
        let compose_3d_changed = (next.compose.perspective_yaw_deg
            - self.live_config.compose.perspective_yaw_deg)
            .abs()
            > 1e-4
            || (next.compose.perspective_pitch_deg
                - self.live_config.compose.perspective_pitch_deg)
                .abs()
                > 1e-4
            || (next.compose.perspective_rows - self.live_config.compose.perspective_rows).abs()
                > 1e-4;
        // Update `live_config` BEFORE draining WM effects so `configure_window` subtracts the
        // new `theme.titlebar_height`, and stage terminal `cell_size` / `SizeConstraints`
        // BEFORE `wm` relayouts so editing layout (`wm`/`dock`/`titlebar_height`) AND
        // `terminal.cell_height` together sends 1 resize instead of 2!
        let font_aspect = self.compositor_font_aspect();
        let mut cell_resized_terminals: Vec<SurfaceId> = Vec::new();
        let mut updated_constraints: Vec<(WindowId, glyph_wm::SizeConstraints)> = Vec::new();
        for (&sid, provider) in &mut self.providers {
            if let HostProvider::Terminal(term) = provider {
                let aspect_changed = term.set_font_aspect_deferred_resize(font_aspect);
                let cfg_changed = term.set_config_deferred_resize(next.terminal.clone());
                if aspect_changed || cfg_changed {
                    cell_resized_terminals.push(sid);
                }
                let fresh_constraints =
                    glyph_port::SurfaceProvider::meta(term.as_ref()).constraints;
                if let Some(&win_id) = self.wm.surface_window.get(&sid) {
                    updated_constraints.push((win_id, fresh_constraints));
                }
            }
        }
        self.live_config = next.clone();
        // A theme read from a file measures text with the default family's advance: keep the
        // advance of the font the compositor draws with (`sync_ui_char_aspect`).
        self.live_config.theme.char_aspect = font_aspect;
        // Sync WM titlebar height BEFORE constraints & relayout so floating terminals snap
        // content height (`outer_h - titlebar_height`) to exact multiples of `step_y`.
        let wm_tb_changed = (self.wm.titlebar_height() - next.theme.titlebar_height).abs() > 1e-4;
        self.wm.set_titlebar_height(next.theme.titlebar_height);
        for (win_id, fresh_constraints) in updated_constraints {
            self.wm.set_window_constraints(win_id, fresh_constraints);
        }
        self.wm.apply_config(next.wm.clone());
        self.animator.set_config(next.anim.clone());
        self.screens
            .set_camera_lerp_rate(next.anim.camera_lerp_rate)?;
        let _ = self
            .screens
            .set_frame_latency(self.gpu.as_ref(), next.compose.frame_latency);
        if dock_changed {
            let sole_output = self.wm.outputs.len() <= 1;
            let mut updated_outputs = Vec::new();
            for (&out_id, out_state) in &mut self.outputs {
                if sole_output || !out_state.dock_customized {
                    out_state.dock.set_config(next.dock.clone());
                    if !self.booted {
                        let _ = out_state.dock.snap_all_animations();
                    }
                    if sole_output {
                        out_state.dock_customized = false;
                    }
                    updated_outputs.push(out_id);
                }
            }
            for out_id in updated_outputs {
                self.sync_dock_layer_for_output(out_id);
            }
        }
        if compose_3d_changed {
            self.clear_user_orbits();
        }
        if titlebar_height_changed && !wm_tb_changed {
            self.wm.force_reconfigure_all();
        }
        if let Some(comp) = self.compositor.as_mut() {
            comp.set_theme(next.theme.clone());
            comp.set_floor_grid(next.compose.floor_grid);
            comp.set_floor_grid_color(next.compose.floor_grid_color);
            comp.set_unfocused_dim(next.compose.unfocused_dim);
            comp.set_unfocused_blur(next.compose.unfocused_blur);
            comp.set_unfocused_desaturate(next.compose.unfocused_desaturate);
            comp.set_floating_shadow(next.compose.floating_shadow);
        }
        if clear_cli_wm_mod {
            self.wm_mod_cli_override = None;
        }
        let effective_wm_mod =
            KeybindRegistry::resolve_wm_mod(self.wm_mod_cli_override, next.keybinds.wm_mod);
        self.keybinds
            .set_wm_mod_and_config(effective_wm_mod, next.keybinds.clone());
        self.palette.refresh_shortcuts(&self.keybinds);
        if !next.links.remote_oauth_ssh_forward {
            self.loopback_bridge.cleanup();
        }
        self.viewer.set_default_text_scale(next.viewer.text_scale);
        self.guide.set_default_text_scale(next.viewer.text_scale);
        self.sync_macos_option_as_alt();
        self.screens.set_traffic_light_layout(
            crate::macos_traffic_lights::TrafficLightLayout::for_chrome(
                next.wm.pad,
                next.theme.titlebar_height,
            ),
        );
        self.config_gen = self.config_gen.saturating_add(1);
        if !self.live_config.anim.enabled {
            self.wm.snap_views();
            self.animator.snap_all(&self.wm);
            for out in self.outputs.values_mut() {
                let _ = out.dock.snap_all_animations();
                out.cursor_trail.clear();
            }
        } else if self.live_config.compose.cursor_trail == crate::live_config::CursorTrailMode::Off
        {
            for out in self.outputs.values_mut() {
                out.cursor_trail.clear();
            }
        }
        if !self.live_config.anim.enabled
            || self.live_config.anim.pane_transition == crate::anim::PaneTransitionMode::Off
        {
            let expired_ghosts = self.closing_ghosts.clear_all();
            if let Some(comp) = self.compositor.as_mut() {
                for gid in expired_ghosts {
                    comp.forget_window(gid);
                }
            }
        }
        self.sync_cameras_all();
        let _ = self.sync_agent_chat_preferences();
        if self.live_config.fleet.auto_attach_chat {
            let _ = self.sync_auto_attach_agent_chats();
        }
        if let Some(srv) = self.control_server.as_ref() {
            srv.broadcast_event(&WmEvent::ConfigReloaded {
                gen: self.config_gen,
            });
        }
        // Drain WM layout effects FIRST (updating `last_configure_size` and sending 1 exact resize
        // at the new `cell_size` for any reconfigured terminal), then flush only terminals whose
        // cell size changed without a layout configure.
        self.drain_wm_effects();
        for sid in cell_resized_terminals {
            if let Some(HostProvider::Terminal(term)) = self.providers.get_mut(&sid) {
                term.flush_deferred_config_resize();
            }
        }
        self.screens.mark_redraw_all();
        match save_refused {
            Some(why) => Err(why),
            None => Ok(self.config_gen),
        }
    }

    /// Load stage.json's bytes. Every section—including `dock`—reloads live.
    pub(super) fn apply_watched_config_text(&mut self, raw: &[u8], from_initial_boot: bool) {
        match StageLiveConfig::from_json_bytes(raw).and_then(|(cfg, skipped)| {
            let clear_cli_wm_mod =
                !from_initial_boot && cfg.keybinds.wm_mod != self.live_config.keybinds.wm_mod;
            let gen = self.apply_live_config_inner(cfg, false, clear_cli_wm_mod)?;
            Ok((gen, skipped))
        }) {
            Ok((gen, skipped)) => {
                self.config_read = Some(raw.to_vec());
                self.config_status = ConfigStatus::from_skipped(skipped);
                match self.config_status.inspect_error() {
                    Some(notice) => {
                        log::warn!("glyph-host: live config reloaded (gen={gen}); {notice}")
                    }
                    None => log::info!("glyph-host: live config reloaded (gen={gen})"),
                }
            }
            Err(err) => {
                log::warn!("glyph-host: watched config reload rejected: {err}");
                self.config_status = ConfigStatus::Error(err);
            }
        }
        self.screens.mark_redraw_all();
    }

    pub(super) fn reload_shader_source(
        &mut self,
        shader: StageShaderKind,
        source: ShaderSource,
    ) -> Result<serde_json::Value, String> {
        let gpu = self
            .gpu
            .as_ref()
            .ok_or_else(|| "GPU context not initialized".to_owned())?;
        let comp = self
            .compositor
            .as_mut()
            .ok_or_else(|| "StageCompositor not initialized".to_owned())?;
        let res = match source {
            ShaderSource::Inline(src) => comp.reload_shader(&gpu.device, shader, &src),
            ShaderSource::Path(path_str) => {
                let path = Path::new(&path_str);
                read_bounded_regular_file(path)
                    .map_err(|e| format!("failed reading shader {}: {e}", path.display()))
                    .and_then(|bytes| {
                        String::from_utf8(bytes).map_err(|e| {
                            format!("shader {} is not valid UTF-8: {e}", path.display())
                        })
                    })
                    .and_then(|src| comp.reload_shader(&gpu.device, shader, &src))
            }
            ShaderSource::ResetBuiltin => comp.reset_shader(&gpu.device, shader),
        };
        match res {
            Ok(report) => {
                self.shader_errors.remove(&shader);
                self.shader_gen = self.shader_gen.saturating_add(1);
                comp.save_pipeline_cache();
                if let Some(srv) = self.control_server.as_ref() {
                    srv.broadcast_event(&WmEvent::ShaderReloaded {
                        shader,
                        gen: self.shader_gen,
                        ok: true,
                        error: None,
                    });
                }
                self.screens.mark_redraw_all();
                Ok(serde_json::json!({
                    "shader": report.shader,
                    "gen": self.shader_gen,
                    "compile_ms": report.compile_ms,
                    "formats_rebuilt": report.formats_rebuilt,
                }))
            }
            Err(err) => {
                self.shader_errors.insert(shader, err.clone());
                if let Some(srv) = self.control_server.as_ref() {
                    srv.broadcast_event(&WmEvent::ShaderReloaded {
                        shader,
                        gen: self.shader_gen,
                        ok: false,
                        error: Some(err.clone()),
                    });
                }
                self.screens.mark_redraw_all();
                Err(err)
            }
        }
    }

    pub(super) fn set_debug_overlay(&mut self, mut flags: DebugOverlayFlags) {
        if let Some(gpu) = self.gpu.as_mut() {
            if flags.gpu_timestamps {
                if !gpu.enable_profiler() {
                    log::warn!("glyph-host: GPU timestamp profiler unavailable on this adapter");
                    flags.gpu_timestamps = false;
                }
            } else if !self.env_profile_enabled {
                gpu.disable_profiler();
            }
        }
        self.debug_overlay = flags;
        if !flags.perf_hud {
            for out in self.outputs.values_mut() {
                out.perf_hud = None;
            }
            self.perf_hud_pointer_captured = false;
        }
        if let Some(comp) = self.compositor.as_mut() {
            comp.set_debug_overlay(flags);
        }
        if let Some(srv) = self.control_server.as_ref() {
            srv.broadcast_event(&WmEvent::DebugOverlayChanged { flags });
        }
        self.screens.mark_redraw_all();
    }

    /// Apply `output_id`'s [`DockConfig`](crate::dock::DockConfig) live onto `output_id` alone:
    /// - Primary output (`is_primary_output(output_id)`): updates `live_config.dock`, clears any
    ///   promoted `dock_customized` flag on itself, and patches only `"dock"` in `stage.json`
    ///   (never dirtying `state.json` and never marking untouched secondary outputs customized).
    /// - Secondary output: marks `dock_customized = true`, never mutates `live_config.dock` or
    ///   writes `stage.json`, and marks state dirty so its per-output
    ///   [`SavedOutputState`](crate::state_store::SavedOutputState) persists in `state-<ns>.json`.
    pub(super) fn commit_dock_config_for(&mut self, output_id: OutputId) {
        self.sync_dock_layer_for_output(output_id);
        let cfg = self.dock_config_for(output_id).clone();
        if !self.is_primary_output(output_id) {
            if let Some(out) = self.outputs.get_mut(&output_id) {
                out.dock_customized = true;
            }
            self.mark_state_dirty();
            return;
        }
        if let Some(out) = self.outputs.get_mut(&output_id) {
            out.dock_customized = false;
        }
        self.live_config.dock = cfg.clone();
        // Propagate the new default live to untouched secondary outputs so what is shown matches
        // what persists (`dock: None` -> follows `stage.json` on restart/reload).
        let synced_outputs: Vec<OutputId> = self
            .outputs
            .iter()
            .filter(|&(&id, out)| id != output_id && !out.dock_customized)
            .map(|(&id, _)| id)
            .collect();
        for other_id in synced_outputs {
            if let Some(out) = self.outputs.get_mut(&other_id) {
                out.dock.set_config(cfg.clone());
            }
            self.sync_dock_layer_for_output(other_id);
            self.screens.mark_redraw(other_id);
        }
        let Some(target) = self.config_path.clone() else {
            return;
        };
        let result =
            format_dock_patch_bytes(self.config_read.as_deref(), &cfg).and_then(|payload| {
                save_config_bytes_if_unchanged(&target, &payload, self.config_read.as_deref())
            });
        match result {
            Ok(ConfigSave::Saved(bytes)) => {
                if let Some(watch) = self.watchers.config.as_mut().filter(|w| w.path() == target) {
                    watch.record_written(bytes.clone());
                }
                self.config_read = Some(bytes);
            }
            Ok(ConfigSave::Refused(why)) => {
                log::warn!("glyph-host: dock config not persisted: {why}");
                self.record_diagnostic_error("config", "CFG ERR", why);
            }
            Err(err) => {
                log::warn!("glyph-host: failed persisting dock config: {err}");
                self.record_diagnostic_error("config", "CFG ERR", err);
            }
        }
    }

    pub(super) fn drain_watchers(&mut self) -> bool {
        let mut changed = false;
        let shader_edits = self.watchers.take_changed_shaders();
        for (kind, change) in shader_edits {
            changed = true;
            let source = match change {
                ShaderFileChange::Updated(src) => ShaderSource::Inline(src),
                ShaderFileChange::Removed => ShaderSource::ResetBuiltin,
            };
            if let Err(err) = self.reload_shader_source(kind, source) {
                log::warn!("glyph-host: live shader {:?} reload failed: {err}", kind);
            }
        }
        if let Some(raw_cfg) = self.watchers.take_changed_config() {
            changed = true;
            self.apply_watched_config_text(&raw_cfg, false);
        }
        changed |= self.poll_plugin_watcher();
        changed
    }
}

/// Maximum displayed character count for a skipped-unknown-key HUD notice pill before ellipsis
/// truncation, keeping the single-line dock notice legible without dropping the key name.
const MAX_SKIPPED_KEY_NOTICE_CHARS: usize = 48;

/// Outcome of the last `stage.json` read or save.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum ConfigStatus {
    /// Loaded cleanly (or no file loaded yet).
    #[default]
    Clean,
    /// Loaded and applied, but one or more unknown keys were skipped (soft warning; saving stays
    /// enabled).
    SkippedKeys {
        keys: Vec<String>,
        /// Full diagnostic text exposed by `Inspect` and `GetConfig` (and logged on reload).
        message: String,
    },
    /// Failed to read, parse, validate, or apply (hard error; saving is blocked until fixed).
    Error(String),
}

impl ConfigStatus {
    pub(super) fn from_skipped(keys: Vec<String>) -> Self {
        match skipped_keys_notice(&keys) {
            Some(message) => Self::SkippedKeys { keys, message },
            None => Self::Clean,
        }
    }

    /// Diagnostic text for `ControlCommand::Inspect`, `GetConfig`, and reload logs.
    pub(super) fn inspect_error(&self) -> Option<&str> {
        match self {
            Self::Clean => None,
            Self::SkippedKeys { message, .. } => Some(message.as_str()),
            Self::Error(err) => Some(err.as_str()),
        }
    }

    /// Whether the last config load failed with a hard parse, validation, or apply error.
    pub(super) fn is_hard_error(&self) -> bool {
        matches!(self, Self::Error(_))
    }

    /// Concise single-line HUD notice label when the only issue is skipped unknown keys.
    pub(super) fn skipped_keys_hud_notice(&self) -> Option<String> {
        match self {
            Self::SkippedKeys { keys, .. } => format_skipped_keys_hud_notice(keys),
            Self::Clean | Self::Error(_) => None,
        }
    }
}

/// The notice for keys stage.json holds that Stage skipped, by full path.
fn skipped_keys_notice(skipped: &[String]) -> Option<String> {
    (!skipped.is_empty()).then(|| {
        let keys: Vec<String> = skipped.iter().map(|k| format!("`{k}`")).collect();
        format!("stage.json: skipped unknown key(s) {}", keys.join(", "))
    })
}

fn sanitize_notice_key(key: &str) -> String {
    if key.is_empty() {
        return "\"\"".to_owned();
    }
    key.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

fn truncate_cols_with_ellipsis(text: &str, max_cols: usize) -> String {
    glyph_ui::truncate_with_ellipsis(text, max_cols).into_owned()
}

/// Concise single-line HUD label naming skipped unknown keys from `stage.json`, cleanly truncated
/// on extended grapheme cluster boundaries to [`MAX_SKIPPED_KEY_NOTICE_CHARS`] display columns.
fn format_skipped_keys_hud_notice(keys: &[String]) -> Option<String> {
    let cleaned: Vec<String> = keys.iter().map(|k| sanitize_notice_key(k)).collect();
    match cleaned.as_slice() {
        [] => None,
        [only] => Some(truncate_cols_with_ellipsis(
            &format!("CFG: unknown {only}"),
            MAX_SKIPPED_KEY_NOTICE_CHARS,
        )),
        many => {
            let prefix = format!("CFG: {} unknown keys (", many.len());
            let full = format!("{prefix}{})", many.join(", "));
            if glyph_ui::display_width(&full) <= MAX_SKIPPED_KEY_NOTICE_CHARS {
                return Some(full);
            }
            let prefix_cols = glyph_ui::display_width(&prefix);
            // Reserve 4 display columns for `", …)"` when listing one or more complete key paths.
            let list_budget = MAX_SKIPPED_KEY_NOTICE_CHARS.saturating_sub(prefix_cols + 4);
            let mut shown = String::new();
            let mut shown_cols = 0usize;
            let mut shown_count = 0usize;
            for (idx, key) in many.iter().enumerate() {
                let key_cols = glyph_ui::display_width(key);
                let sep_cols = if idx == 0 { 0 } else { 2 };
                // Leave at least one omitted key since `full` already exceeded the cap.
                if idx + 1 < many.len() && shown_cols + sep_cols + key_cols <= list_budget {
                    if idx > 0 {
                        shown.push_str(", ");
                    }
                    shown.push_str(key);
                    shown_cols += sep_cols + key_cols;
                    shown_count += 1;
                } else {
                    break;
                }
            }
            if shown_count > 0 {
                return Some(format!("{prefix}{shown}, …)"));
            }
            // Even the first key alone exceeds `list_budget`: show a truncated prefix of the first
            // key (reserving 2 cols for `"…)"`), ensuring at least one column is elided so `"…)"`
            // never looks attached to a complete key without a comma.
            let first_budget = MAX_SKIPPED_KEY_NOTICE_CHARS.saturating_sub(prefix_cols + 2);
            let head_budget = first_budget.min(glyph_ui::display_width(&many[0]).saturating_sub(1));
            let head = glyph_ui::truncate_to_cols(&many[0], head_budget);
            if glyph_ui::display_width(head) >= 4 {
                Some(format!("{prefix}{head}…)"))
            } else {
                Some(truncate_cols_with_ellipsis(
                    &format!("CFG: {} unknown keys", many.len()),
                    MAX_SKIPPED_KEY_NOTICE_CHARS,
                ))
            }
        }
    }
}

/// Outcome of [`save_config_if_unchanged`].
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ConfigSave {
    /// Written; the bytes now in the file.
    Saved(Vec<u8>),
    /// Not written; the message names the file and why.
    Refused(String),
}

/// Write `payload` to the config file at `path` only when the file is missing or still holds
/// `last_read`, the bytes Stage last loaded from it or wrote. Anything else (edited since, never
/// loaded, rejected, unreadable, too large) holds settings Stage doesn't have, which a save
/// would replace.
pub(super) fn save_config_bytes_if_unchanged(
    path: &Path,
    payload: &[u8],
    last_read: Option<&[u8]>,
) -> Result<ConfigSave, String> {
    let why = match read_bounded_regular_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Ok(now) if last_read == Some(now.as_slice()) => None,
        Ok(_) => Some("holds settings Stage has not loaded".to_owned()),
        Err(e) => Some(format!("can't be read ({e})")),
    };
    match why {
        Some(why) => Ok(ConfigSave::Refused(format!(
            "applied live, not saved: {} {why}; fix or remove it to save again",
            path.display()
        ))),
        None => {
            write_private_config_bytes(path, payload)?;
            Ok(ConfigSave::Saved(payload.to_vec()))
        }
    }
}

/// Validate `cfg` and write it to `path` via [`save_config_bytes_if_unchanged`].
pub(super) fn save_config_if_unchanged(
    path: &Path,
    cfg: &StageLiveConfig,
    last_read: Option<&[u8]>,
) -> Result<ConfigSave, String> {
    cfg.validate()?;
    let payload = format_live_config_bytes(cfg)?;
    save_config_bytes_if_unchanged(path, &payload, last_read)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::sync::{mpsc, Mutex};
    use std::time::{Duration, Instant};

    use super::*;
    use crate::app::control::tests::{private_dir, test_app_waking};

    /// With no stage.json yet at the default path, Stage still watches it: after a first Save,
    /// an edit to the file loads, and the next Save is not refused.
    #[test]
    fn a_default_config_created_after_boot_is_watched() {
        let dir = private_dir("cfg-first-save");
        let (tx, rx) = mpsc::channel::<()>();
        let tx = Mutex::new(tx);
        let mut app = test_app_waking(
            &dir.0,
            Arc::new(move || {
                let _ = tx.lock().map(|t| t.send(()));
            }),
        );
        app.opts.config_path = None;
        let path = dir.0.join("stage.json");
        assert_eq!(app.config_path.as_deref(), Some(path.as_path()));
        app.start_watchers();
        assert!(
            app.watchers.config.is_some(),
            "a missing default path is watched"
        );

        let mut cfg = app.live_config.clone();
        cfg.wm.gap = 15.0;
        app.apply_live_config_inner(cfg, true, false)
            .expect("first save");
        assert!(path.is_file());

        let edited = std::fs::read_to_string(&path)
            .expect("saved")
            .replace("15.0", "17.0");
        std::fs::write(&path, edited).expect("edit");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !(app.drain_watchers() && app.live_config.wm.gap == 17.0) {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "the edit never loaded");
            let _ = rx.recv_timeout(left);
        }

        let mut cfg = app.live_config.clone();
        cfg.wm.gap = 19.0;
        app.apply_live_config_inner(cfg, true, false)
            .expect("second save");
        assert_eq!(app.config_status, ConfigStatus::Clean);
        let saved = std::fs::read_to_string(&path).expect("saved");
        assert!(saved.contains("19.0"), "the second save wrote: {saved}");
    }

    #[test]
    fn default_live_config_path_uses_xdg_or_home_and_never_falls_back_to_tmp() {
        assert_eq!(
            resolve_default_live_config_path(
                Some(OsStr::new("/xdg")),
                Some(OsStr::new("/var/empty/stage-home"))
            ),
            Some(PathBuf::from("/xdg/glyph3d/stage.json"))
        );
        let from_home =
            resolve_default_live_config_path(None, Some(OsStr::new("/var/empty/stage-home")))
                .expect("home");
        assert!(from_home.ends_with("glyph3d/stage.json"));
        assert_eq!(resolve_default_live_config_path(None, None), None);
    }

    #[test]
    fn isolated_path_resolution_preserves_default_and_isolates_instances() {
        let xdg = Some(OsStr::new("/cfg"));

        // 1. Non-isolated default Stage stays 100% unchanged.
        let def = resolve_stage_config_and_live_paths(None, None, false, "default", xdg, None);
        assert_eq!(
            def.config_path,
            Some(PathBuf::from("/cfg/glyph3d/stage.json"))
        );
        assert_eq!(def.config_seed_from, None);
        assert_eq!(def.live_dir, Some(PathBuf::from("/cfg/glyph3d/live")));

        // 2. Non-isolated with explicit `--stage-live-dir` overrides only `live_dir`.
        let custom_live = resolve_stage_config_and_live_paths(
            None,
            Some(Path::new("/tmp/custom-live")),
            false,
            "default",
            xdg,
            None,
        );
        assert_eq!(
            custom_live.config_path,
            Some(PathBuf::from("/cfg/glyph3d/stage.json"))
        );
        assert_eq!(
            custom_live.live_dir,
            Some(PathBuf::from("/tmp/custom-live"))
        );

        // 3. `--stage-isolated` places both `stage.json` and `live/` under `instances/<safe_ns>/`,
        //    remembering base `stage.json` for first-boot one-time seeding.
        let iso = resolve_stage_config_and_live_paths(None, None, true, "live-play", xdg, None);
        assert_eq!(
            iso.config_path,
            Some(PathBuf::from("/cfg/glyph3d/instances/live-play/stage.json"))
        );
        assert_eq!(
            iso.config_seed_from,
            Some(PathBuf::from("/cfg/glyph3d/stage.json"))
        );
        assert_eq!(
            iso.live_dir,
            Some(PathBuf::from("/cfg/glyph3d/instances/live-play/live"))
        );

        // 4. Traversal-like namespaces are sanitized cleanly.
        let evil = resolve_stage_config_and_live_paths(None, None, true, "../escape/ns", xdg, None);
        let iso_cfg = evil.config_path.expect("sanitized isolated config");
        assert!(
            iso_cfg.starts_with("/cfg/glyph3d/instances/"),
            "{}",
            iso_cfg.display()
        );
        assert!(
            !iso_cfg
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir)),
            "{}",
            iso_cfg.display()
        );

        // 5. `--stage-isolated` + explicit `--stage-config` keeps explicit config (no seed),
        //    while still isolating `live/` unless `--stage-live-dir` is explicit.
        let explicit_cfg = resolve_stage_config_and_live_paths(
            Some(Path::new("/custom/stage.json")),
            None,
            true,
            "play",
            xdg,
            None,
        );
        assert_eq!(
            explicit_cfg.config_path,
            Some(PathBuf::from("/custom/stage.json"))
        );
        assert_eq!(explicit_cfg.config_seed_from, None);
        assert_eq!(
            explicit_cfg.live_dir,
            Some(PathBuf::from("/cfg/glyph3d/instances/play/live"))
        );
    }

    #[test]
    fn seed_isolated_config_copies_once_with_private_permissions_and_never_overwrites() {
        let dir = private_dir("iso-seed");
        let base_dir = dir.0.join("glyph3d");
        std::fs::create_dir_all(&base_dir).unwrap();
        let base = base_dir.join("stage.json");
        let iso = base_dir
            .join("instances")
            .join("live-play")
            .join("stage.json");

        // Missing base -> no-op, does not create isolated file.
        assert!(!seed_isolated_config_if_missing(&base, &iso).expect("missing base ok"));
        assert!(!iso.exists());

        // Present base -> copies once atomically (`0600` inside `0700` dir).
        let base_bytes = br#"{"theme":{"font_px":17.5},"dock":{"collapsed":false}}"#;
        std::fs::write(&base, base_bytes).unwrap();
        assert!(seed_isolated_config_if_missing(&base, &iso).expect("seed succeeds"));
        assert_eq!(std::fs::read(&iso).unwrap(), base_bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let file_mode = std::fs::metadata(&iso).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
            let parent_mode = std::fs::metadata(iso.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(parent_mode, 0o700);
        }

        // Subsequent edits to base NEVER overwrite existing isolated stage.json on reboot.
        std::fs::write(&iso, br#"{"dock":{"collapsed":true}}"#).unwrap();
        std::fs::write(&base, br#"{"theme":{"font_px":22.0}}"#).unwrap();
        assert!(!seed_isolated_config_if_missing(&base, &iso).expect("skip existing"));
        assert_eq!(
            std::fs::read(&iso).unwrap(),
            br#"{"dock":{"collapsed":true}}"#
        );
    }

    /// Two concurrent Stages (`default` + `live-play --stage-isolated`) have ZERO cross-bleed on:
    /// - `Super+B` dock toggle / `commit_dock_config` / `PatchConfig --persist`
    /// - `live/` kept resident programs & `live/state.json`
    /// - foreign-namespace terminal ownership & isolated `SpawnTerminal` target boundary
    /// - `Inspect`, `ListPorts`, and `live list` metadata.
    #[test]
    fn concurrent_default_and_isolated_stage_have_zero_cross_bleed() {
        let dir = private_dir("two-stage-isolation");
        let cfg_root = dir.0.join("glyph3d");
        std::fs::create_dir_all(&cfg_root).unwrap();
        let base_cfg = cfg_root.join("stage.json");
        let base_live = cfg_root.join("live");
        let iso_dir = cfg_root.join("instances").join("live-play");
        let iso_cfg = iso_dir.join("stage.json");
        let iso_live = iso_dir.join("live");

        // Pre-tuned base config for `default`.
        let initial = br#"{"theme":{"font_px":16.5},"dock":{"collapsed":false}}"#;
        std::fs::write(&base_cfg, initial).unwrap();

        let mk_app =
            |ns: &str, isolated: bool, cfg: PathBuf, seed: Option<PathBuf>, live: PathBuf| {
                let (tx, rx) = mpsc::channel::<()>();
                let tx = Mutex::new(tx);
                let opts = StageOptions {
                    termd_ns: ns.to_owned(),
                    state_path: Some(dir.0.join(format!("state-{ns}.json"))),
                    config_path: Some(cfg),
                    isolated,
                    live_dir: Some(live),
                    ..StageOptions::default()
                };
                let launcher = crate::launcher::AppLauncher::with_dirs(
                    dir.0.join(format!("apps-{ns}.json")),
                    Vec::<PathBuf>::new(),
                );
                let mut app = StageApp::new(
                    opts,
                    Arc::new(move || {
                        let _ = tx.lock().map(|t| t.send(()));
                    }),
                    launcher,
                );
                app.isolated_config_seed = seed;
                app.terms.local = term_session::Target::namespace(ns);
                let (out_id, _) = app.wm.add_output("out-1", (1440.0, 900.0), 1.0);
                app.install_output_hud_layers(out_id);
                app.booted = true;
                (app, rx)
            };

        let (mut def_app, _def_rx) =
            mk_app("default", false, base_cfg.clone(), None, base_live.clone());
        let (mut iso_app, _iso_rx) = mk_app(
            "live-play",
            true,
            iso_cfg.clone(),
            Some(base_cfg.clone()),
            iso_live.clone(),
        );
        let out_id = OutputId(1);

        // Start both watchers: `live-play` seeds once from `default`'s base config!
        def_app.start_watchers();
        iso_app.start_watchers();
        assert!(iso_cfg.is_file(), "isolated stage.json must be seeded once");
        assert_eq!(def_app.live_config.theme.font_px, 16.5);
        assert_eq!(
            iso_app.live_config.theme.font_px, 16.5,
            "isolated Stage inherits base tuned font_px on first boot"
        );
        assert!(!def_app.dock_config_for(out_id).collapsed);
        assert!(!iso_app.dock_config_for(out_id).collapsed);

        // 1. Toggle dock (`Super+B`) in `live-play`: writes ONLY to `instances/live-play/stage.json`.
        iso_app.dock_for_mut(out_id).unwrap().toggle_collapsed();
        iso_app.commit_dock_config_for(out_id);
        assert!(iso_app.dock_config_for(out_id).collapsed);
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            !def_app.drain_watchers(),
            "default Stage watcher must NOT fire when isolated live-play toggles dock"
        );
        assert!(
            !def_app.dock_config_for(out_id).collapsed,
            "default Stage sidebar must stay untouched when live-play presses Super+B"
        );

        // 2. Patch & persist `wm.gap` + toggle dock in `default`: `live-play` stays untouched!
        let mut def_next = def_app.live_config.clone();
        def_next.wm.gap = 18.0;
        def_next.dock.collapsed = true;
        def_app
            .apply_live_config_inner(def_next, true, false)
            .expect("default save");
        // Now un-collapse `live-play` and confirm `default`'s edit never leaked into `live-play`.
        iso_app.dock_for_mut(out_id).unwrap().toggle_collapsed();
        iso_app.commit_dock_config_for(out_id);
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            !iso_app.drain_watchers(),
            "isolated Stage watcher must NOT fire on default stage.json edits"
        );
        assert_eq!(
            iso_app.live_config.wm.gap,
            StageLiveConfig::default().wm.gap
        );
        assert!(!iso_app.dock_config_for(out_id).collapsed);
        assert!(def_app.dock_config_for(out_id).collapsed);

        // 3. Kept live resident programs + `live/state.json` are completely separate!
        let iso_store = iso_app.live_store.as_ref().expect("isolated live store");
        let def_store = def_app.live_store.as_ref().expect("default live store");
        assert_eq!(iso_store.dir(), iso_live.as_path());
        assert_eq!(def_store.dir(), base_live.as_path());
        iso_store
            .keep("probe_mod", "pub fn hud() {}")
            .expect("keep in isolated store");
        iso_store
            .set_program_state(
                "probe_mod",
                crate::live::store::ProgramStateOverride {
                    enabled: false,
                    muted_hooks: vec!["hud".to_owned()],
                    priority: 5,
                },
            )
            .expect("state in isolated store");
        assert_eq!(iso_store.names().unwrap(), vec!["probe_mod"]);
        assert!(
            def_store.names().unwrap().is_empty(),
            "default Stage must never see isolated live-play kept programs"
        );
        assert!(
            def_store.load_state().unwrap().programs.is_empty(),
            "default Stage must never see isolated live/state.json overrides"
        );

        // 4. Inspect, ListPorts, and `live list` surface `isolated`, `config_path`, and `live_dir`.
        let def_inspect = def_app.build_inspect_json(false);
        let iso_inspect = iso_app.build_inspect_json(false);
        assert_eq!(def_inspect["isolated"], serde_json::json!(false));
        assert_eq!(iso_inspect["isolated"], serde_json::json!(true));
        assert_eq!(
            iso_inspect["config_path"].as_str(),
            Some(iso_cfg.to_string_lossy().as_ref())
        );
        assert_eq!(
            iso_inspect["live_dir"].as_str(),
            Some(iso_live.to_string_lossy().as_ref())
        );
        let (iso_live_resp, _) = iso_app.live_reply(1, glyph_port::LiveCommand::List);
        let iso_live_json = iso_live_resp.result.expect("live list json");
        assert_eq!(iso_live_json["isolated"], serde_json::json!(true));
        assert_eq!(
            iso_live_json["config_path"].as_str(),
            Some(iso_cfg.to_string_lossy().as_ref())
        );
        assert_eq!(
            iso_live_json["live_dir"].as_str(),
            Some(iso_live.to_string_lossy().as_ref())
        );
        assert_eq!(iso_app.list_ports()["isolated"], serde_json::json!(true));

        // 5. Terminal namespace ownership & isolated `SpawnTerminal` isolation:
        //    - Opening a foreign `default/t1` terminal in `live-play` marks `is_home_namespace == false`
        //      and `is_isolated == true` (vacant-only durable ownership, never stealing `Role::Own`).
        //    - `LiveEffect::SpawnTerminal` targeting foreign `"default"` is refused in isolated mode.
        let (_, foreign_sid) = iso_app
            .open_terminal_window(
                term_session::Target::namespace("default"),
                "t1".into(),
                None,
                "attaching",
                SplitPlacement::Default,
                false,
            )
            .expect("open foreign window");
        let (_, home_sid) = iso_app
            .open_terminal_window(
                term_session::Target::namespace("live-play"),
                "t2".into(),
                None,
                "attaching",
                SplitPlacement::Default,
                true,
            )
            .expect("open home window");
        match iso_app.providers.get(&foreign_sid) {
            Some(HostProvider::Terminal(t)) => {
                assert!(
                    !t.is_home_namespace(),
                    "foreign default terminal must NOT be treated as home namespace"
                );
                assert!(
                    t.is_isolated(),
                    "isolated Stage terminal must record isolated=true"
                );
            }
            other => panic!("expected terminal provider, got {:?}", other.is_some()),
        }
        match iso_app.providers.get(&home_sid) {
            Some(HostProvider::Terminal(t)) => {
                assert!(
                    t.is_home_namespace(),
                    "live-play home terminal must be marked home_namespace"
                );
                assert!(t.is_isolated());
            }
            other => panic!("expected terminal provider, got {:?}", other.is_some()),
        }

        // Known foreign group `default` in isolated Stage's snapshot -> `SpawnTerminal` refused!
        iso_app.terms.set_snapshot_for_test(term_session::Snapshot {
            version: 1,
            namespaces: [(
                term_session::Target::namespace("default"),
                term_session::NsState::Live(Vec::new()),
            )]
            .into_iter()
            .collect(),
        });
        let wins_before = iso_app.wm.windows.len();
        let _ = iso_app.apply_live_effects(vec![glyph_live_api::LiveEffect::SpawnTerminal {
            title: Some("Cross-NS Leak".to_owned()),
            cwd: None,
            group: Some("default".to_owned()),
        }]);
        assert_eq!(
            iso_app.wm.windows.len(),
            wins_before,
            "isolated Stage must refuse spawning a terminal into another Stage's namespace"
        );
    }
}

#[cfg(test)]
mod config_save_tests {
    use super::*;
    use crate::app::control::tests::{private_dir, test_app};

    fn edit(app: &StageApp) -> StageLiveConfig {
        let mut next = app.live_config.clone();
        next.theme.font_px = 15.0;
        next
    }

    /// An unknown key (a removed setting) is skipped and named by its path; the rest of the
    /// file loads and saving works.
    #[test]
    fn an_unknown_key_is_skipped_by_path_and_the_rest_loads_and_saves() {
        let dir = private_dir("cfg-unknown-key");
        let path = dir.0.join("stage.json");
        let raw = br#"{"theme": {"font_px": 17.0, "bar_height": 28.0}, "wm": {"gap": 7.0}}"#;
        std::fs::write(&path, raw).unwrap();
        let mut app = test_app(&dir.0);
        app.apply_watched_config_text(raw, true);
        assert_eq!(app.live_config.theme.font_px, 17.0);
        assert_eq!(app.live_config.wm.gap, 7.0);
        let notice = app
            .config_status
            .inspect_error()
            .expect("the skipped key is reported")
            .to_owned();
        assert!(notice.contains("`theme.bar_height`"), "{notice}");
        assert!(!app.config_status.is_hard_error());
        assert_eq!(
            app.config_status.skipped_keys_hud_notice().as_deref(),
            Some("CFG: unknown theme.bar_height")
        );

        let next = edit(&app);
        app.apply_live_config_inner(next, true, false)
            .expect("saved");
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(
            saved.contains("\"font_px\": 15.0") && !saved.contains("\"bar_height\""),
            "{saved}"
        );
        assert_eq!(app.config_status, ConfigStatus::Clean);
        assert_eq!(app.config_status.inspect_error(), None);
        assert_eq!(app.config_status.skipped_keys_hud_notice(), None);
    }

    /// A file that is not what Stage last read is never saved over: written by hand after
    /// Stage started (or while the watcher was down), unreadable, too large, rejected. A
    /// missing file is created.
    #[test]
    fn stage_json_is_saved_over_only_when_it_holds_what_stage_read() {
        let dir = private_dir("cfg-save-guard");
        let path = dir.0.join("stage.json");
        let refused = |app: &mut StageApp, on_disk: &[u8]| {
            let next = edit(app);
            let err = app
                .apply_live_config_inner(next, true, false)
                .expect_err("refused");
            assert!(err.contains("not saved"), "{err}");
            assert_eq!(std::fs::read(&path).unwrap(), on_disk);
            assert_eq!(app.live_config.theme.font_px, 15.0, "still applied live");
        };

        let by_hand = br#"{"wm": {"gap": 9.0}}"#.to_vec();
        std::fs::write(&path, &by_hand).unwrap();
        refused(&mut test_app(&dir.0), &by_hand);

        let mut app = test_app(&dir.0);
        app.apply_watched_config_text(&by_hand, true);
        let later = br#"{"wm": {"gap": 11.0}}"#.to_vec();
        std::fs::write(&path, &later).unwrap();
        refused(&mut app, &later);

        let rejected = br#"{"wm": {"gap": "wide"}}"#.to_vec();
        std::fs::write(&path, &rejected).unwrap();
        app.apply_watched_config_text(&rejected, false);
        assert!(app.config_status.is_hard_error());
        assert!(app.config_status.inspect_error().is_some());
        assert_eq!(app.config_status.skipped_keys_hud_notice(), None);
        refused(&mut app, &rejected);

        let mut large = br#"{"wm": {"gap": 9.0}}"#.to_vec();
        large.resize(2 * 1024 * 1024, b' ');
        std::fs::write(&path, &large).unwrap();
        let mut app = test_app(&dir.0);
        app.apply_watched_config_text(&large, true);
        refused(&mut app, &large);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::write(&path, &by_hand).unwrap();
            let mut app = test_app(&dir.0);
            app.apply_watched_config_text(&by_hand, true);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::fs::read(&path).is_err() {
                let next = edit(&app);
                assert!(app.apply_live_config_inner(next, true, false).is_err());
            }
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), by_hand);
        }

        std::fs::remove_file(&path).unwrap();
        let mut app = test_app(&dir.0);
        let next = edit(&app);
        app.apply_live_config_inner(next, true, false)
            .expect("a missing file is created");
        let next = edit(&app);
        app.apply_live_config_inner(next, true, false)
            .expect("and saved again");
    }

    #[test]
    fn format_skipped_keys_hud_notice_covers_single_multi_truncation_and_utf8() {
        let fmt = |keys: &[&str]| {
            let owned: Vec<String> = keys.iter().map(|k| (*k).to_owned()).collect();
            format_skipped_keys_hud_notice(&owned)
        };

        assert_eq!(fmt(&[]), None);
        assert_eq!(
            fmt(&["theme.bar_height"]).as_deref(),
            Some("CFG: unknown theme.bar_height")
        );

        let long_single = fmt(&["theme.this_is_a_very_long_removed_setting_name_from_v1"])
            .expect("long single key");
        assert!(long_single.starts_with("CFG: unknown "), "{long_single}");
        assert!(long_single.ends_with('…'), "{long_single}");
        assert_eq!(long_single.chars().count(), MAX_SKIPPED_KEY_NOTICE_CHARS);

        let utf8_single =
            fmt(&["theme.日本語のとても長い設定キー名前テスト項目で上限を超える文字列"])
                .expect("utf8 single key");
        assert!(utf8_single.ends_with('…'), "{utf8_single}");
        let utf8_cols = glyph_ui::display_width(&utf8_single);
        assert!(
            (MAX_SKIPPED_KEY_NOTICE_CHARS - 1..=MAX_SKIPPED_KEY_NOTICE_CHARS).contains(&utf8_cols),
            "wide CJK HUD notice must fit within display-column budget: {utf8_single:?} ({utf8_cols} cols)"
        );

        assert_eq!(
            fmt(&["theme.bar_height", "wm.old"]).as_deref(),
            Some("CFG: 2 unknown keys (theme.bar_height, wm.old)")
        );
        assert_eq!(
            fmt(&["theme.bar_height", "wm.legacy_spacing"]).as_deref(),
            Some("CFG: 2 unknown keys (theme.bar_height, …)")
        );
        assert_eq!(
            fmt(&["theme.bar_height", "wm.a", "wm.b", "dock.extra"]).as_deref(),
            Some("CFG: 4 unknown keys (theme.bar_height, wm.a, …)")
        );

        // First key right past `list_budget` (24 chars vs 23-char budget): must elide at least
        // one character of the first key so `…)` never attaches directly to an intact key name.
        let boundary_key = "theme.abc_def_ghi_jkl_mn";
        assert_eq!(boundary_key.chars().count(), 24);
        let boundary = fmt(&[boundary_key, "wm.b"]).expect("boundary multi");
        assert!(boundary.ends_with("…)"), "{boundary}");
        assert!(
            !boundary.contains(&format!("{boundary_key}…)")),
            "should elide at least one char before …): {boundary}"
        );
        assert!(
            boundary.chars().count() <= MAX_SKIPPED_KEY_NOTICE_CHARS,
            "{boundary}"
        );

        let huge_first = fmt(&[
            "theme.extremely_long_removed_setting_name_exceeding_budget",
            "wm.old",
        ])
        .expect("huge first key");
        assert!(
            huge_first.starts_with("CFG: 2 unknown keys ("),
            "{huge_first}"
        );
        assert!(huge_first.ends_with("…)"), "{huge_first}");
        assert_eq!(huge_first.chars().count(), MAX_SKIPPED_KEY_NOTICE_CHARS);

        assert_eq!(
            fmt(&["theme.bad\nkey\tname"]).as_deref(),
            Some("CFG: unknown theme.bad key name")
        );
        assert_eq!(fmt(&[""]).as_deref(), Some("CFG: unknown \"\""));
    }

    #[test]
    fn watched_config_transitions_between_skipped_keys_hard_error_and_clean() {
        let dir = private_dir("cfg-status-transitions");
        let path = dir.0.join("stage.json");
        let mut app = test_app(&dir.0);
        assert_eq!(app.config_status, ConfigStatus::Clean);
        assert_eq!(app.status_bar_notice(), None);

        // 1. Soft skipped-unknown-key notice (never overwrites disk on boot).
        let with_unknown = br#"{"theme": {"bar_height": 28.0}, "wm": {"gap": 5.0}}"#;
        std::fs::write(&path, with_unknown).unwrap();
        app.apply_watched_config_text(with_unknown, true);
        assert_eq!(std::fs::read(&path).unwrap(), with_unknown);
        assert!(!app.config_status.is_hard_error());
        assert_eq!(
            app.status_bar_notice(),
            Some((
                "CFG: unknown theme.bar_height".to_owned(),
                crate::metrics::NOTICE_ACTION_WARN_COLOR
            ))
        );
        let inspect = app.build_inspect_json(false);
        assert!(
            inspect["config_error"]
                .as_str()
                .is_some_and(|s| s.contains("`theme.bar_height`")),
            "{}",
            inspect["config_error"]
        );

        // 2. Both an unknown key and an out-of-range value -> hard CFG ERR (blocks saving).
        let unknown_and_invalid = br#"{"theme": {"bar_height": 28.0}, "wm": {"gap": -1.0}}"#;
        std::fs::write(&path, unknown_and_invalid).unwrap();
        app.apply_watched_config_text(unknown_and_invalid, false);
        assert!(app.config_status.is_hard_error());
        assert_eq!(
            app.status_bar_notice(),
            Some((
                "CFG ERR".to_owned(),
                crate::metrics::NOTICE_ACTION_ERROR_COLOR
            ))
        );
        assert!(
            app.apply_live_config_inner(edit(&app), true, false)
                .is_err(),
            "hard config error must continue blocking save"
        );

        // 3. Invalid JSON syntax -> hard CFG ERR.
        let bad_json = b"{not json";
        std::fs::write(&path, bad_json).unwrap();
        app.apply_watched_config_text(bad_json, false);
        assert!(app.config_status.is_hard_error());
        assert_eq!(
            app.status_bar_notice(),
            Some((
                "CFG ERR".to_owned(),
                crate::metrics::NOTICE_ACTION_ERROR_COLOR
            ))
        );

        // 4. Clean reload clears both HUD notice and inspect `config_error`.
        let clean = br#"{"wm": {"gap": 6.0}}"#;
        std::fs::write(&path, clean).unwrap();
        app.apply_watched_config_text(clean, false);
        assert_eq!(app.config_status, ConfigStatus::Clean);
        assert_eq!(app.live_config.wm.gap, 6.0);
        assert_eq!(app.status_bar_notice(), None);
        assert!(app.build_inspect_json(false)["config_error"].is_null());
    }

    #[test]
    fn initial_boot_and_live_reload_sync_pane_display_polish_settings() {
        let dir = private_dir("cfg-pane-polish");
        let path = dir.0.join("stage.json");
        let mut app = test_app(&dir.0);

        let initial = br#"{"theme":{"focus_border_width":3.5,"focus_glow_width":5.0,"focus_glow_alpha":0.4},"compose":{"unfocused_dim":0.2,"floating_shadow":false}}"#;
        std::fs::write(&path, initial).unwrap();
        app.apply_watched_config_text(initial, true);
        assert_eq!(app.config_status, ConfigStatus::Clean);
        assert!((app.live_config.theme.focus_border_width - 3.5).abs() < 1e-4);
        assert!((app.live_config.theme.focus_glow_width - 5.0).abs() < 1e-4);
        assert!((app.live_config.theme.focus_glow_alpha - 0.4).abs() < 1e-4);
        assert!((app.live_config.compose.unfocused_dim - 0.2).abs() < 1e-4);
        assert!(!app.live_config.compose.floating_shadow);

        let mut next = app.live_config.clone();
        next.compose.unfocused_dim = 0.35;
        next.compose.floating_shadow = true;
        next.theme.focus_border_width = 5.0;
        app.apply_live_config_inner(next, true, false)
            .expect("live reload and persist");
        assert!((app.live_config.compose.unfocused_dim - 0.35).abs() < 1e-4);
        assert!(app.live_config.compose.floating_shadow);
        assert!((app.live_config.theme.focus_border_width - 5.0).abs() < 1e-4);

        let mut invalid = app.live_config.clone();
        invalid.compose.unfocused_dim = 1.2;
        assert!(app.apply_live_config_inner(invalid, false, false).is_err());
        assert!((app.live_config.compose.unfocused_dim - 0.35).abs() < 1e-4);
    }
}
