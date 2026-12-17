//! Live config, shaders and file watchers, and the rule that stage.json is saved over only
//! when it still holds what Stage last read from it.

use super::*;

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

pub(super) fn default_live_config_path() -> Option<PathBuf> {
    resolve_default_live_config_path(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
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
                    self.config_error = None;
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
        let dock_changed = next.dock != *self.dock.config();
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
        self.wm.apply_config(next.wm.clone());
        self.animator.set_config(next.anim.clone());
        self.screens
            .set_camera_lerp_rate(next.anim.camera_lerp_rate)?;
        self.dock.set_config(next.dock.clone());
        if dock_changed {
            self.sync_dock_layers_all();
        }
        if compose_3d_changed {
            self.clear_user_orbits();
        }
        if titlebar_height_changed {
            self.wm.force_reconfigure_all();
        }
        if let Some(comp) = self.compositor.as_mut() {
            comp.set_theme(next.theme.clone());
            comp.set_floor_grid(next.compose.floor_grid);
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
        for provider in self.providers.values_mut() {
            if let HostProvider::Terminal(term) = provider {
                term.set_config(next.terminal.clone());
            }
        }
        self.live_config = next;
        self.sync_macos_option_as_alt();
        self.config_gen = self.config_gen.saturating_add(1);
        if !self.live_config.anim.enabled {
            self.wm.snap_views();
            self.animator.snap_all(&self.wm);
        }
        let output_ids = self.screens.output_ids();
        for out_id in output_ids {
            self.sync_output_camera_target(out_id);
            if !self.live_config.anim.enabled {
                if let Some(screen) = self.screens.get_mut(out_id) {
                    screen.snap_camera();
                }
            }
        }
        if let Some(srv) = self.control_server.as_ref() {
            srv.broadcast_event(&WmEvent::ConfigReloaded {
                gen: self.config_gen,
            });
        }
        self.drain_wm_effects();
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
                self.config_error = skipped_keys_notice(&skipped);
                match &self.config_error {
                    Some(notice) => {
                        log::warn!("glyph-host: live config reloaded (gen={gen}); {notice}")
                    }
                    None => log::info!("glyph-host: live config reloaded (gen={gen})"),
                }
            }
            Err(err) => {
                log::warn!("glyph-host: watched config reload rejected: {err}");
                self.config_error = Some(err);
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

    /// Apply the current [`DockConfig`](crate::dock::DockConfig) live across all outputs and
    /// persist only the `"dock"` section into `stage.json` (when a config path is available and
    /// unchanged on disk).
    pub(super) fn commit_dock_config(&mut self) {
        self.sync_dock_layers_all();
        let Some(target) = self.config_path.clone() else {
            return;
        };
        let result = format_dock_patch_bytes(self.config_read.as_deref(), self.dock.config())
            .and_then(|payload| {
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

/// The notice for keys stage.json holds that Stage skipped, by full path.
fn skipped_keys_notice(skipped: &[String]) -> Option<String> {
    (!skipped.is_empty()).then(|| {
        let keys: Vec<String> = skipped.iter().map(|k| format!("`{k}`")).collect();
        format!("stage.json: skipped unknown key(s) {}", keys.join(", "))
    })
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
        assert!(app.config_error.is_none(), "{:?}", app.config_error);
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
            .config_error
            .clone()
            .expect("the skipped key is reported");
        assert!(notice.contains("`theme.bar_height`"), "{notice}");

        let next = edit(&app);
        app.apply_live_config_inner(next, true, false)
            .expect("saved");
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(
            saved.contains("\"font_px\": 15.0") && !saved.contains("\"bar_height\""),
            "{saved}"
        );
        assert_eq!(app.config_error, None);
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
        assert!(app.config_error.is_some());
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
}
