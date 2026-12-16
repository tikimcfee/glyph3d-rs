//! ControlPort commands: `drain_control_requests` answers every queued request through
//! `handle_control_request`, one match with one short method per command. The template,
//! probe and plugin commands are answered in `templates.rs` and `plugins.rs`.

use std::path::PathBuf;

use glyph_port::{
    ControlCommand, ControlRequest, ControlResponse, DebugOverlayFlags, ShaderSource,
    StageShaderKind,
};
use glyph_wm::{OutputId, SurfaceId, WindowId, WmAction};
use serde::Serialize;

use super::StageApp;
use crate::control_server::handle_wm_control;
use crate::live_config::StageConfigPatch;
use crate::palette::expand_tilde_path;
use crate::providers::repo_scene::resolve_default_repo_dir;
use crate::providers::HostProvider;
use crate::settings::SettingsTab;

/// Whether `command` can change Stage state, so a successful reply needs a redraw.
fn command_mutates(command: &ControlCommand) -> bool {
    !matches!(
        command,
        ControlCommand::ListPorts
            | ControlCommand::Inspect
            | ControlCommand::ListApps
            | ControlCommand::QueryAdapter { .. }
            | ControlCommand::SampleFrames { .. }
            | ControlCommand::SurfaceTree
            | ControlCommand::DumpScene { .. }
            | ControlCommand::CaptureOutput { .. }
            | ControlCommand::GetConfig
            | ControlCommand::PluginStatus
            | ControlCommand::ListTemplates
            | ControlCommand::ListProbes
    )
}

/// The reply to a command that opened a window.
fn window_reply(id: u64, opened: Result<(WindowId, SurfaceId), String>) -> ControlResponse {
    match opened {
        Ok((win_id, sid)) => ControlResponse::ok(
            id,
            serde_json::json!({
                "window_id": win_id.0,
                "surface_id": sid.0,
            }),
        ),
        Err(e) => ControlResponse::err(id, e),
    }
}

/// `value` as the reply, or an error naming `what` failed to serialize.
pub(super) fn json_reply(id: u64, what: &str, value: impl Serialize) -> ControlResponse {
    match serde_json::to_value(value) {
        Ok(val) => ControlResponse::ok(id, val),
        Err(e) => ControlResponse::err(id, format!("{what} serialize failed: {e}")),
    }
}

impl StageApp {
    /// Drain pending control requests, returning `(handled_any, mutated_any)`.
    pub(super) fn drain_control_requests(&mut self) -> (bool, bool) {
        let pending = match self.control_server.as_ref() {
            Some(server) => server.drain_requests(),
            None => return (false, false),
        };
        if pending.is_empty() {
            return (false, false);
        }
        let mut mutated = false;
        for item in pending {
            let (resp, changed) = self.handle_control_request(&item.request);
            mutated |= changed;
            item.respond(resp);
        }
        if mutated {
            self.drain_wm_effects();
            self.screens.mark_redraw_all();
        }
        (true, mutated)
    }

    /// Answer one request. The flag is `true` when it changed state that needs a redraw.
    pub(super) fn handle_control_request(
        &mut self,
        request: &ControlRequest,
    ) -> (ControlResponse, bool) {
        let id = request.id;
        if let ControlCommand::Dispatch { action } = &request.command {
            if let Some(resp) = self.request_graceful_close(id, action) {
                return (resp, true);
            }
        }
        if let Some(resp) = handle_wm_control(&mut self.wm, request) {
            let dispatched = matches!(request.command, ControlCommand::Dispatch { .. });
            if dispatched {
                self.mark_state_dirty();
            }
            return (resp, dispatched);
        }
        let (resp, redraw) = match request.command.clone() {
            ControlCommand::SpawnTerminal { title, command } => {
                (window_reply(id, self.spawn_terminal(title, command)), false)
            }
            ControlCommand::SpawnRepoScene { path, title } => {
                (self.spawn_repo_scene_reply(id, &path, title), false)
            }
            ControlCommand::ListPorts => (ControlResponse::ok(id, self.list_ports()), false),
            ControlCommand::SpawnApp { argv, title } => {
                (self.spawn_app_reply(id, argv, title), false)
            }
            ControlCommand::SpawnRemoteTty {
                host,
                command,
                title,
            } => (
                window_reply(id, self.spawn_remote_tty_window(&host, command, title)),
                false,
            ),
            ControlCommand::ConnectRemoteStream { addr, title } => (
                window_reply(id, self.connect_remote_stream(&addr, title)),
                false,
            ),
            ControlCommand::Inspect => self.inspect_reply(id),
            ControlCommand::SampleFrames { reset, include_raw } => (
                json_reply(
                    id,
                    "sample_frames",
                    self.metrics.sample_frames(reset, include_raw),
                ),
                false,
            ),
            ControlCommand::SurfaceTree => {
                let _ = self.refresh_hidden_terminals();
                (ControlResponse::ok(id, self.build_surface_tree()), false)
            }
            ControlCommand::DumpScene { output_id } => {
                (self.dump_scene_reply(id, output_id), false)
            }
            ControlCommand::CaptureOutput { output_id, path } => {
                let resp = match self.capture_output_png(output_id, &path) {
                    Ok(val) => ControlResponse::ok(id, val),
                    Err(e) => ControlResponse::err(id, e),
                };
                (resp, false)
            }
            ControlCommand::SetDebugOverlay { flags } => {
                (self.set_debug_overlay_reply(id, flags), false)
            }
            ControlCommand::ReloadShader { shader, source } => {
                self.reload_shader_reply(id, shader, source)
            }
            ControlCommand::GetConfig => (self.get_config_reply(id), false),
            ControlCommand::PatchConfig { patch, persist } => {
                (self.patch_config_reply(id, patch, persist), false)
            }
            ControlCommand::ListApps => (
                json_reply(id, "list_apps", self.launcher.list_apps_payload()),
                false,
            ),
            ControlCommand::KillApp { pid } => {
                let resp = match self.launcher.kill_pid(pid) {
                    Ok(()) => ControlResponse::ok(id, serde_json::json!({ "killed": pid })),
                    Err(e) => ControlResponse::err(id, e),
                };
                (resp, false)
            }
            ControlCommand::OpenTerminal { ns, id: term } => {
                let key = format!("{ns}/{term}");
                let resp = if self.terms.terminal_key(&key).is_some() {
                    self.attach_hidden_terminal(&key);
                    ControlResponse::ok(id, serde_json::json!({ "ns": ns, "id": term }))
                } else {
                    ControlResponse::err(id, format!("Stage has no terminal group {ns}"))
                };
                (resp, true)
            }
            ControlCommand::StopGroup { group } => {
                let resp = match self.trigger_stop_group(&group) {
                    Ok(armed) => ControlResponse::ok(
                        id,
                        serde_json::json!({ "group": group, "stopping": !armed }),
                    ),
                    Err(e) => ControlResponse::err(id, e),
                };
                (resp, false)
            }
            ControlCommand::RefreshAppCache => (self.refresh_app_cache_reply(id), false),
            ControlCommand::QueryAdapter { name } => (self.query_adapter_reply(id, &name), false),
            ControlCommand::PluginStatus => (self.plugin_status_reply(id), false),
            ControlCommand::ReloadPlugin { path } => (self.reload_plugin_reply(id, path), false),
            ControlCommand::ResetPlugin => (self.reset_plugin_reply(id), false),
            ControlCommand::UpsertTemplate { template } => {
                (self.upsert_template(id, template), false)
            }
            ControlCommand::RemoveTemplate { id: tpl_id } => {
                (self.remove_template(id, tpl_id), false)
            }
            ControlCommand::ListTemplates => (self.list_templates(id), false),
            ControlCommand::UpsertProbe { probe } => (self.upsert_probe(id, probe), false),
            ControlCommand::RemoveProbe { id: probe_id } => {
                (self.remove_probe(id, probe_id), false)
            }
            ControlCommand::ListProbes => self.list_probes(id),
            ControlCommand::SetSettingsWindow { open, tab } => {
                (self.set_settings_window_reply(id, open, tab), false)
            }
            _ => (
                ControlResponse::err(id, "unsupported control command"),
                false,
            ),
        };
        let mutated = redraw || (command_mutates(&request.command) && resp.ok);
        (resp, mutated)
    }

    /// A user close of a live Wayland window asks the client to close instead of dropping the
    /// window, so a client can still show its "Save changes?" prompt.
    fn request_graceful_close(&mut self, id: u64, action: &WmAction) -> Option<ControlResponse> {
        let win_id = match action {
            WmAction::CloseFocused => self.wm.seat.keyboard_focus,
            WmAction::CloseWindow(w) => Some(*w),
            _ => None,
        }?;
        let sid = self.wm.windows.get(&win_id).map(|w| w.surface)?;
        let Some(HostProvider::Wayland(w)) = self.providers.get_mut(&sid) else {
            return None;
        };
        if w.is_closed() {
            return None;
        }
        w.request_graceful_close();
        self.flush_provider_outboxes();
        Some(ControlResponse::ok(
            id,
            serde_json::json!({ "close_requested": win_id.0 }),
        ))
    }

    fn spawn_repo_scene_reply(
        &mut self,
        id: u64,
        path: &str,
        title: Option<String>,
    ) -> ControlResponse {
        let resolved = if path.trim().is_empty() {
            let cwd = std::env::current_dir().ok();
            let home = std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from);
            resolve_default_repo_dir(
                self.opts.repo_dir.as_deref(),
                cwd.as_deref(),
                home.as_deref(),
            )
        } else {
            Some(expand_tilde_path(path.trim()))
        };
        match resolved {
            Some(dir) => window_reply(id, self.spawn_repo_scene(dir, title)),
            None => {
                let err = "no --stage-repo configured and no git repository found below $HOME; pass an explicit path".to_owned();
                tracing::warn!(target: "glyph_host::repo", error = %err, "SpawnRepoScene rejected");
                self.record_diagnostic_error("repo", "NO REPO", &err);
                ControlResponse::err(id, err)
            }
        }
    }

    fn spawn_app_reply(
        &mut self,
        id: u64,
        argv: Vec<String>,
        title: Option<String>,
    ) -> ControlResponse {
        // Wayland clients name their own toplevels; `title` has no channel to them.
        if let Some(t) = title {
            log::debug!("glyph-host: SpawnApp title {t:?} not applied (client-owned)");
        }
        match self.launch_wayland_app(&argv) {
            Ok(info) => {
                let msg = match &info.log_path {
                    Some(path) => format!(
                        "launched {} (pid {}, log={})",
                        info.name,
                        info.pid,
                        path.display()
                    ),
                    None => format!("launched {} (pid {})", info.name, info.pid),
                };
                self.diagnostics.record("info", "app", msg);
                self.dismiss_transient_notice_on_user_action();
                ControlResponse::ok(
                    id,
                    serde_json::json!({
                        "pid": info.pid,
                        "wayland_display": self.wayland.display(),
                        "log_path": info.log_path,
                    }),
                )
            }
            Err(e) => {
                tracing::warn!(
                    target: "glyph_host::app",
                    ?argv,
                    error = %e,
                    "ControlCommand::SpawnApp failed"
                );
                self.record_diagnostic_error("app", "APP ERR", format!("launch {argv:?}: {e}"));
                ControlResponse::err(id, e)
            }
        }
    }

    /// `Inspect` also re-evaluates probes; the flag is whether any of them changed.
    fn inspect_reply(&mut self, id: u64) -> (ControlResponse, bool) {
        let _ = self.refresh_hidden_terminals();
        let probes_changed = self.evaluate_probes();
        let inputs = self.build_inspect_inputs();
        let telemetry = self.build_inspect_telemetry();
        let snapshot = self.metrics.snapshot_with_telemetry(inputs, telemetry);
        (json_reply(id, "inspect", snapshot), probes_changed)
    }

    fn dump_scene_reply(&self, id: u64, output_id: Option<OutputId>) -> ControlResponse {
        let target = output_id
            .or(self.wm.seat.active_output)
            .or_else(|| self.screens.output_ids().first().copied());
        let dump = target
            .and_then(|o| self.outputs.get(&o)?.scene_dump.clone())
            .or_else(|| {
                self.compositor
                    .as_ref()
                    .and_then(glyph_compose::StageCompositor::inspect_last_plan)
            });
        match dump {
            Some(d) => json_reply(id, "dump_scene", d),
            None => ControlResponse::err(id, "no rendered scene available yet"),
        }
    }

    fn set_debug_overlay_reply(&mut self, id: u64, flags: DebugOverlayFlags) -> ControlResponse {
        self.set_debug_overlay(flags);
        ControlResponse::ok(id, serde_json::json!({ "flags": self.debug_overlay }))
    }

    /// A failed reload still redraws, so the status bar and PerfHud show the error.
    fn reload_shader_reply(
        &mut self,
        id: u64,
        shader: StageShaderKind,
        source: ShaderSource,
    ) -> (ControlResponse, bool) {
        match self.reload_shader_source(shader, source) {
            Ok(val) => (ControlResponse::ok(id, val), false),
            Err(e) => (ControlResponse::err(id, e), true),
        }
    }

    fn get_config_reply(&self, id: u64) -> ControlResponse {
        ControlResponse::ok(
            id,
            serde_json::json!({
                "gen": self.config_gen,
                "config": self.live_config,
                "error": self.config_error,
            }),
        )
    }

    fn patch_config_reply(
        &mut self,
        id: u64,
        patch: serde_json::Value,
        persist: bool,
    ) -> ControlResponse {
        let applied = StageConfigPatch::from_json_value(patch).and_then(|p| {
            let clear_cli_wm_mod = p.overrides_wm_mod();
            let next = p.apply_to(&self.live_config)?;
            self.apply_live_config_inner(next, persist, clear_cli_wm_mod)
        });
        match applied {
            Ok(gen) => ControlResponse::ok(
                id,
                serde_json::json!({
                    "gen": gen,
                    "persisted": persist,
                    "config": self.live_config,
                }),
            ),
            Err(e) => ControlResponse::err(id, e),
        }
    }

    fn refresh_app_cache_reply(&mut self, id: u64) -> ControlResponse {
        let apps = self.launcher.refresh(true).to_vec();
        let count = apps.len();
        self.palette.set_launcher_apps(&apps);
        ControlResponse::ok(
            id,
            serde_json::json!({
                "refreshed": true,
                "app_count": count,
                "cache_path": self.launcher.cache_path(),
            }),
        )
    }

    fn query_adapter_reply(&self, id: u64, name: &str) -> ControlResponse {
        match name.trim().to_ascii_lowercase().as_str() {
            "fleet" => ControlResponse::ok(id, self.fleet.query_json()),
            other => ControlResponse::err(id, format!("unknown adapter '{other}'")),
        }
    }

    fn set_settings_window_reply(
        &mut self,
        id: u64,
        open: bool,
        tab: Option<String>,
    ) -> ControlResponse {
        if !open {
            self.settings.close();
            return ControlResponse::ok(id, serde_json::json!({ "open": false }));
        }
        let Some(tab_name) = tab else {
            self.palette.close();
            self.settings.open();
            return ControlResponse::ok(
                id,
                serde_json::json!({
                    "open": true,
                    "tab": self.settings.active_tab().id(),
                }),
            );
        };
        match SettingsTab::parse(&tab_name) {
            Some(parsed) => {
                self.palette.close();
                self.settings.open_tab(parsed);
                ControlResponse::ok(
                    id,
                    serde_json::json!({
                        "open": true,
                        "tab": parsed.id(),
                    }),
                )
            }
            None => ControlResponse::err(
                id,
                format!(
                    "unknown settings tab '{tab_name}' (expected keybindings, colors, geometry, or behavior)"
                ),
            ),
        }
    }
}

#[cfg(test)]
pub(super) mod tests;
