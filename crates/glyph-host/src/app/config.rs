//! Live config, shaders and file watchers, and the rule that a rejected stage.json is
//! never saved over.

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

pub(super) fn read_bounded_shader_file(path: &Path) -> Result<String, String> {
    let bytes = read_bounded_regular_file(path)
        .map_err(|e| format!("failed reading shader {}: {e}", path.display()))?;
    String::from_utf8(bytes)
        .map_err(|e| format!("shader {} is not valid UTF-8: {e}", path.display()))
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
        // because the file on disk was rejected still applies live, then reports the refusal.
        let mut save_refused = None;
        if persist {
            let target = self.config_path.clone().ok_or_else(|| {
                "cannot persist live config: no config path configured (pass --stage-config or set XDG_CONFIG_HOME/HOME)".to_owned()
            })?;
            match save_config_unless_rejected(&target, &next, self.config_file_rejected.as_deref())?
            {
                ConfigSave::Saved => {
                    self.config_file_rejected = None;
                    if let Some(watch) = self.watchers.config.as_mut() {
                        if watch.path() == target {
                            watch.record_written_config(&next);
                        }
                    }
                }
                ConfigSave::Refused(why) => save_refused = Some(why),
            }
        }
        let titlebar_height_changed =
            (next.theme.titlebar_height - self.theme.titlebar_height).abs() > 1e-3;
        let dock_changed = next.dock != self.live_config.dock;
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
        self.theme = next.theme.clone();
        self.dock.set_config(next.dock.clone());
        self.sync_dock_layers_all();
        if dock_changed {
            self.mark_state_dirty();
        }
        if compose_3d_changed {
            self.user_orbited_3d.clear();
        }
        if titlebar_height_changed {
            self.wm.force_reconfigure_all();
        }
        if let Some(comp) = self.compositor.as_mut() {
            comp.set_theme(self.theme.clone());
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
        self.live_config = next;
        self.config_error = self.config_file_rejected.clone();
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

    pub(super) fn apply_watched_config_text(&mut self, raw: &[u8], from_initial_boot: bool) {
        match StageLiveConfig::from_json_bytes(raw).and_then(|cfg| {
            let clear_cli_wm_mod =
                !from_initial_boot && cfg.keybinds.wm_mod != self.live_config.keybinds.wm_mod;
            self.config_file_rejected = None;
            self.apply_live_config_inner(cfg, false, clear_cli_wm_mod)
        }) {
            Ok(gen) => {
                log::info!("glyph-host: live config reloaded (gen={gen})");
            }
            Err(err) => {
                log::warn!("glyph-host: watched config reload rejected: {err}");
                self.config_file_rejected = Some(err.clone());
                self.config_error = Some(err);
                self.screens.mark_redraw_all();
            }
        }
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
            ShaderSource::Path(path_str) => match read_bounded_shader_file(Path::new(&path_str)) {
                Ok(src) => comp.reload_shader(&gpu.device, shader, &src),
                Err(err) => Err(err),
            },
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
            self.perf_hud_draws.clear();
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
        if self
            .plugin_watcher
            .as_ref()
            .is_some_and(PluginFileWatcher::take_changed)
        {
            changed = true;
            if let Err(err) = self.reload_ui_plugin(None) {
                log::warn!("glyph-host: watched UI plugin reload failed: {err}");
            }
        }
        changed
    }
}

/// Launch the `glyph-host` multi-output winit + wgpu event loop.
/// Outcome of [`save_config_unless_rejected`].
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ConfigSave {
    Saved,
    /// Not written; the message names the file and why it was rejected.
    Refused(String),
}

/// Write `cfg` to the config file at `path`, unless that file exists and was rejected when it was
/// last loaded (`rejected` holds why): Stage holds only part of what such a file says, so a save
/// would replace the user's settings with defaults. A missing file is created as usual.
pub(super) fn save_config_unless_rejected(
    path: &Path,
    cfg: &StageLiveConfig,
    rejected: Option<&str>,
) -> Result<ConfigSave, String> {
    if let Some(why) = rejected {
        if std::fs::symlink_metadata(path).is_ok() {
            return Ok(ConfigSave::Refused(format!(
                "applied live, not saved: {} was rejected when loaded ({why}); fix the file to save again",
                path.display()
            )));
        }
    }
    save_live_config(path, cfg)?;
    Ok(ConfigSave::Saved)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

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

    /// A stage.json Stage rejected (here: one unknown key beside a custom setting) is never
    /// overwritten by a persisted edit; once the file loads cleanly, saving works again, and a
    /// missing file is created.
    #[test]
    fn a_rejected_config_file_is_never_saved_over() {
        let dir = std::env::temp_dir().join(format!("glyph-cfgsave-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");
        }
        let path = dir.join("stage.json");
        let bad = r#"{"theme": {"font_px": 17.0, "no_such_token": 1.0}}"#;
        std::fs::write(&path, bad).expect("write rejected config");
        let rejected = StageLiveConfig::from_json_str(bad).expect_err("unknown key is rejected");
        assert!(rejected.contains("no_such_token"), "{rejected}");

        let mut edit = StageLiveConfig::default();
        edit.theme.font_px = 15.0;
        match save_config_unless_rejected(&path, &edit, Some(&rejected)).expect("no I/O error") {
            ConfigSave::Refused(why) => {
                assert!(why.contains(&path.display().to_string()), "{why}");
                assert!(why.contains("no_such_token"), "{why}");
            }
            ConfigSave::Saved => panic!("saved over a rejected config file"),
        }
        assert_eq!(std::fs::read_to_string(&path).expect("read"), bad);

        let fixed = r#"{"theme": {"font_px": 17.0}}"#;
        std::fs::write(&path, fixed).expect("fix config");
        let rejected = StageLiveConfig::from_json_str(fixed).err();
        assert_eq!(rejected, None);
        assert_eq!(
            save_config_unless_rejected(&path, &edit, rejected.as_deref()),
            Ok(ConfigSave::Saved)
        );
        let saved = StageLiveConfig::from_json_str(&std::fs::read_to_string(&path).expect("read"))
            .expect("saved config loads");
        assert_eq!(saved.theme.font_px, 15.0);

        std::fs::remove_file(&path).expect("remove config");
        assert_eq!(
            save_config_unless_rejected(&path, &edit, Some("stale reason")),
            Ok(ConfigSave::Saved)
        );
        assert!(path.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
