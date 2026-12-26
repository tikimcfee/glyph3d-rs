//! ControlPort commands: `drain_control_requests` answers every queued request through
//! `handle_control_request`, one match with one short method per command. The template,
//! probe and plugin commands are answered in `templates.rs` and `plugins.rs`.

use std::path::PathBuf;

use glyph_port::{
    ContentZoomOp, ContentZoomTarget, ControlCommand, ControlRequest, ControlResponse,
    DebugOverlayFlags, DebugOverlayPatch, ShaderSource, SplitDir, StageShaderKind,
};
use glyph_wm::{OutputId, SplitPlacement, SurfaceId, WindowId};
use serde::Serialize;
use winit::event_loop::ActiveEventLoop;

use super::input::{ZoomAction, ZoomResult, ZoomTargetKind};
use super::terminals::{group_key, term_zoom_key};
use super::StageApp;
use crate::control_server::handle_wm_control;
use crate::kill_arm::ArmedBy;
use crate::live_config::StageConfigPatch;
use crate::palette::expand_tilde_path;
use crate::providers::repo_scene::resolve_default_repo_dir;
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
            | ControlCommand::ListElements { .. }
            | ControlCommand::ZoomContent {
                op: ContentZoomOp::Get,
                ..
            }
            // A `live` command says itself whether the guests on screen changed.
            | ControlCommand::Live { .. }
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
    pub(super) fn drain_control_requests(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
    ) -> (bool, bool) {
        let pending = match self.control_server.as_ref() {
            Some(server) => server.drain_requests(),
            None => return (false, false),
        };
        if pending.is_empty() {
            return (false, false);
        }
        let mut mutated = false;
        for item in pending {
            let (resp, changed) = self.handle_control_request_on(event_loop, &item.request);
            mutated |= changed;
            item.respond(resp);
        }
        if mutated {
            self.drain_wm_effects();
            self.screens.mark_redraw_all();
        }
        (true, mutated)
    }

    /// [`Self::handle_control_request_on`] without winit's event loop, as a headless test
    /// calls it.
    #[cfg(test)]
    pub(super) fn handle_control_request(
        &mut self,
        request: &ControlRequest,
    ) -> (ControlResponse, bool) {
        self.handle_control_request_on(None, request)
    }

    /// Answer one request. The flag is `true` when it changed state that needs a redraw.
    /// `event_loop` is what synthetic input is delivered with: a real window event arrives
    /// with it, and a command it reaches may open a window.
    pub(super) fn handle_control_request_on(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        request: &ControlRequest,
    ) -> (ControlResponse, bool) {
        let id = request.id;
        if let ControlCommand::Dispatch { action } = &request.command {
            if let Some(win_id) = self.request_graceful_close(action) {
                let asked = serde_json::json!({ "close_requested": win_id.0 });
                return (ControlResponse::ok(id, asked), true);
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
            ControlCommand::SpawnTerminal {
                title,
                command,
                split,
                cwd,
            } => (
                self.spawn_terminal_control_reply(id, title, command, split, cwd),
                false,
            ),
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
            ControlCommand::SampleFrames { reset, include_raw } => {
                let gated = self.screens.take_gated_redraws();
                if gated > 0 {
                    self.metrics.record_gated_redraws(gated);
                }
                (
                    json_reply(
                        id,
                        "sample_frames",
                        self.metrics.sample_frames(reset, include_raw),
                    ),
                    false,
                )
            }
            ControlCommand::SurfaceTree => {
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
            ControlCommand::PatchDebugOverlay { patch } => {
                (self.patch_debug_overlay_reply(id, patch), false)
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
            ControlCommand::StopGroup { group } => {
                let resp = match self.trigger_stop_group(&group, ArmedBy::Control) {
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
            ControlCommand::SetDockTab { tab } => (self.set_dock_tab_reply(id, &tab), false),
            ControlCommand::AttachTerminal {
                group,
                host,
                id: term_id,
            } => (self.attach_terminal_reply(id, group, host, &term_id), false),
            ControlCommand::RenameTerminal {
                label,
                window,
                target,
            } => (
                self.rename_terminal_reply(id, &label, window, target.as_deref()),
                false,
            ),
            ControlCommand::ResetCamera => (self.reset_camera_reply(id), false),
            ControlCommand::SaveState => (self.save_state_reply(id), false),
            ControlCommand::TogglePalette { prefix } => {
                (self.toggle_palette_reply(id, prefix), false)
            }
            ControlCommand::SetGuideWindow { open, section } => {
                (self.set_guide_window_reply(id, open, section), false)
            }
            ControlCommand::SetFileViewer { open, path, line } => {
                (self.set_file_viewer_reply(id, open, path, line), false)
            }
            ControlCommand::SetSpawnModal { open, mode, host } => {
                (self.set_spawn_modal_reply(id, open, mode, host), false)
            }
            ControlCommand::ZoomContent { op, target } => {
                (self.zoom_content_reply(id, op, target), false)
            }
            ControlCommand::Live { command } => self.live_reply(id, command),
            ControlCommand::Input { event, output_id } => {
                let resp = match self.inject_input(event_loop, &event, output_id) {
                    Ok(val) => ControlResponse::ok(id, val),
                    Err(e) => ControlResponse::err(id, e),
                };
                (resp, false)
            }
            ControlCommand::ListElements { output_id } => {
                let resp = match self.elements_reply(output_id) {
                    Ok(val) => ControlResponse::ok(id, val),
                    Err(e) => ControlResponse::err(id, e),
                };
                (resp, false)
            }
            _ => (
                ControlResponse::err(id, "unsupported control command"),
                false,
            ),
        };
        let mutated = redraw || (command_mutates(&request.command) && resp.ok);
        (resp, mutated)
    }

    fn spawn_terminal_control_reply(
        &mut self,
        id: u64,
        title: Option<String>,
        command: Option<Vec<String>>,
        split: Option<SplitDir>,
        cwd: Option<String>,
    ) -> ControlResponse {
        let placement = match split {
            None => SplitPlacement::Default,
            Some(SplitDir::Vertical) => SplitPlacement::Vertical,
            Some(SplitDir::Horizontal) => SplitPlacement::Horizontal,
        };
        let explicit_cwd = cwd.and_then(|raw| {
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then(|| expand_tilde_path(trimmed).to_string_lossy().into_owned())
        });
        let resolved_cwd = explicit_cwd.or_else(|| {
            if split.is_some() {
                self.focused_terminal_cwd()
            } else {
                None
            }
        });
        window_reply(
            id,
            self.spawn_terminal_with_placement(title, command, resolved_cwd, placement),
        )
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
        let gated = self.screens.take_gated_redraws();
        if gated > 0 {
            self.metrics.record_gated_redraws(gated);
        }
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

    fn patch_debug_overlay_reply(&mut self, id: u64, patch: DebugOverlayPatch) -> ControlResponse {
        let next = patch.apply_to(self.debug_overlay);
        self.set_debug_overlay(next);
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
                "error": self.config_status.inspect_error(),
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

    fn set_dock_tab_reply(&mut self, id: u64, tab: &str) -> ControlResponse {
        let Some(output_id) = self.active_control_output() else {
            return ControlResponse::err(id, "no active output available for dock tab");
        };
        match glyph_ui::DockTab::parse(tab) {
            Some(parsed) => {
                if let Some(dock) = self.dock_for_mut(output_id) {
                    dock.set_active_tab(parsed);
                }
                self.mark_state_dirty();
                let collapsed = self.dock_config_for(output_id).collapsed;
                ControlResponse::ok(
                    id,
                    serde_json::json!({
                        "tab": parsed.as_str(),
                        "collapsed": collapsed,
                    }),
                )
            }
            None => ControlResponse::err(
                id,
                format!("unknown dock tab '{tab}' (expected workspace or apps)"),
            ),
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
            self.modal_outputs.settings = None;
            return ControlResponse::ok(id, serde_json::json!({ "open": false }));
        }
        let anchor = self.active_control_output();
        let Some(tab_name) = tab else {
            self.close_palette();
            self.settings.open();
            self.modal_outputs.settings = anchor;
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
                self.close_palette();
                self.settings.open_tab(parsed);
                self.modal_outputs.settings = anchor;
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
                    "unknown settings tab '{tab_name}' (expected keybindings, colors, fonts, geometry, or behavior)"
                ),
            ),
        }
    }

    /// `stagectl rename`: the terminal of `window`, or `target` (`<group>/<id>`, or an id in
    /// Stage's own group), or the focused one. The reply names the terminal and the label sent;
    /// termd's `labeled` event updates the title bar and dock when it lands.
    fn rename_terminal_reply(
        &mut self,
        req_id: u64,
        label: &str,
        window: Option<WindowId>,
        target: Option<&str>,
    ) -> ControlResponse {
        let terminal = match (window, target.map(str::trim)) {
            (Some(_), Some(_)) => Err("give --window or --target, not both".to_owned()),
            (Some(win), None) => self
                .window_terminal(win)
                .ok_or_else(|| format!("window {} is not a terminal window", win.0)),
            (None, Some(key)) => {
                let resolved = match key.split_once('/') {
                    Some(_) => self.terms.terminal_key(key),
                    None => Some((self.terms.local.clone(), key.to_owned())),
                };
                resolved
                    .filter(|(group, id)| {
                        self.terminal_surface(group, id).is_some()
                            || self.terms.terminals_of(group).iter().any(|t| t.id == *id)
                    })
                    .ok_or_else(|| format!("no terminal {key:?} (expected <group>/<id>)"))
            }
            (None, None) => self
                .wm
                .seat
                .keyboard_focus
                .and_then(|win| self.window_terminal(win))
                .ok_or_else(|| "no focused terminal (pass --window or --target)".to_owned()),
        };
        let (group, id) = match terminal {
            Ok(t) => t,
            Err(err) => return ControlResponse::err(req_id, err),
        };
        match self.rename_terminal(&group, &id, label) {
            Ok(sent) => ControlResponse::ok(
                req_id,
                serde_json::json!({
                    "terminal": format!("{}/{id}", group_key(&group)),
                    "label": sent,
                }),
            ),
            Err(err) => ControlResponse::err(req_id, err),
        }
    }

    fn attach_terminal_reply(
        &mut self,
        req_id: u64,
        group: Option<String>,
        host: Option<String>,
        raw_id: &str,
    ) -> ControlResponse {
        let raw_id = raw_id.trim();
        if raw_id.is_empty() {
            return ControlResponse::err(req_id, "terminal id must not be empty");
        }
        let group = group.and_then(|g| {
            let t = g.trim();
            (!t.is_empty()).then(|| t.to_owned())
        });
        let host = host.and_then(|h| {
            let t = h.trim();
            (!t.is_empty()).then(|| t.to_owned())
        });

        let (resolved_group, term_id) = match (group, host) {
            (Some(g), Some(h)) => {
                let gkey = if g.contains('@') {
                    g
                } else {
                    format!("{g}@{h}")
                };
                (gkey, raw_id.to_owned())
            }
            (Some(g), None) => (g, raw_id.to_owned()),
            (None, Some(h)) => (format!("{}@{h}", self.opts.termd_ns), raw_id.to_owned()),
            (None, None) => {
                if let Some((g, tid)) = raw_id.split_once('/') {
                    let g = g.trim();
                    let tid = tid.trim();
                    if g.is_empty() || tid.is_empty() {
                        return ControlResponse::err(
                            req_id,
                            format!("invalid terminal key '{raw_id}' (expected <group>/<id>)"),
                        );
                    }
                    (g.to_owned(), tid.to_owned())
                } else {
                    let local_target = self.terms.local.clone();
                    let in_local = self.terminal_surface(&local_target, raw_id).is_some()
                        || self
                            .terms
                            .terminals_of(&local_target)
                            .iter()
                            .any(|t| t.id == raw_id);
                    if in_local {
                        (group_key(&local_target), raw_id.to_owned())
                    } else {
                        let matches: Vec<String> = self
                            .terms
                            .snapshot()
                            .namespaces
                            .keys()
                            .filter(|t| {
                                self.terminal_surface(t, raw_id).is_some()
                                    || self
                                        .terms
                                        .terminals_of(t)
                                        .iter()
                                        .any(|info| info.id == raw_id)
                            })
                            .map(group_key)
                            .collect();
                        match matches.as_slice() {
                            [only] => (only.clone(), raw_id.to_owned()),
                            [] => (group_key(&local_target), raw_id.to_owned()),
                            many => {
                                return ControlResponse::err(
                                    req_id,
                                    format!(
                                        "terminal '{raw_id}' matches multiple groups ({}); pass --group",
                                        many.join(", ")
                                    ),
                                );
                            }
                        }
                    }
                }
            }
        };

        let Some(target) = self.terms.group_target(&resolved_group) else {
            return ControlResponse::err(
                req_id,
                format!("unknown terminal group '{resolved_group}'"),
            );
        };
        let _ = self.kill_arm.cancel();
        if let Some(sid) = self.terminal_surface(&target, &term_id) {
            if let Some(&win_id) = self.wm.surface_window.get(&sid) {
                self.focus_and_raise(win_id);
                return ControlResponse::ok(
                    req_id,
                    serde_json::json!({
                        "window_id": win_id.0,
                        "surface_id": sid.0,
                        "group": resolved_group,
                        "id": term_id,
                        "already_open": true,
                    }),
                );
            }
        }
        if !self
            .terms
            .terminals_of(&target)
            .iter()
            .any(|info| info.id == term_id)
        {
            return ControlResponse::err(
                req_id,
                format!("terminal '{term_id}' not found in group '{resolved_group}'"),
            );
        }
        match self.open_listed_terminal(&target, &term_id, true) {
            Some((win_id, sid)) => {
                self.dismiss_transient_notice_on_user_action();
                ControlResponse::ok(
                    req_id,
                    serde_json::json!({
                        "window_id": win_id.0,
                        "surface_id": sid.0,
                        "group": resolved_group,
                        "id": term_id,
                        "already_open": false,
                    }),
                )
            }
            None => ControlResponse::err(
                req_id,
                format!("no active workspace available to attach terminal '{term_id}'"),
            ),
        }
    }

    pub(super) fn active_control_output(&self) -> Option<OutputId> {
        self.wm
            .seat
            .active_output
            .or_else(|| self.screens.output_ids().first().copied())
            .or_else(|| self.wm.outputs.keys().next().copied())
    }

    fn reset_camera_reply(&mut self, id: u64) -> ControlResponse {
        let Some(output_id) = self.active_control_output() else {
            return ControlResponse::err(id, "no output available to reset camera");
        };
        if let Some(out) = self.outputs.get_mut(&output_id) {
            out.user_orbited_3d = false;
        }
        if let Some(screen) = self.screens.get_mut(output_id) {
            screen.reset_camera();
        }
        self.sync_output_camera_target(output_id);
        self.screens.mark_redraw(output_id);
        ControlResponse::ok(
            id,
            serde_json::json!({
                "reset": true,
                "output_id": output_id.0,
            }),
        )
    }

    fn save_state_reply(&mut self, id: u64) -> ControlResponse {
        if self.shutting_down || self.wm.outputs.is_empty() {
            return ControlResponse::err(id, "no active output available to save state");
        }
        if self.write_stage_state() {
            self.persist_disabled = false;
            ControlResponse::ok(
                id,
                serde_json::json!({
                    "saved": true,
                    "path": self.state_path.display().to_string(),
                }),
            )
        } else {
            ControlResponse::err(
                id,
                format!("failed saving stage state to {}", self.state_path.display()),
            )
        }
    }

    fn toggle_palette_reply(&mut self, id: u64, prefix: Option<String>) -> ControlResponse {
        let Some(output_id) = self.active_control_output() else {
            return ControlResponse::err(id, "no active output available for command palette");
        };
        match prefix {
            Some(p) => {
                self.settings.close();
                self.modal_outputs.settings = None;
                self.open_palette_with_prefix(output_id, Some(&p));
            }
            None => {
                if self.palette_open_on(output_id) {
                    self.close_palette();
                } else {
                    self.open_palette_with_prefix(output_id, None);
                }
            }
        }
        ControlResponse::ok(
            id,
            serde_json::json!({
                "open": self.palette.is_open(),
                "query": self.palette.model().query,
            }),
        )
    }

    fn set_guide_window_reply(
        &mut self,
        id: u64,
        open: bool,
        section: Option<String>,
    ) -> ControlResponse {
        if !open {
            let _ = self.guide.set_open(false, None);
            self.modal_outputs.guide = None;
            return ControlResponse::ok(id, serde_json::json!({ "open": false }));
        }
        let anchor = self.active_control_output();
        match self.guide.set_open(true, section.as_deref()) {
            Ok(active_section) => {
                self.close_palette();
                let _ = self.settings.yield_to_overlay();
                self.modal_outputs.guide = anchor;
                ControlResponse::ok(
                    id,
                    serde_json::json!({
                        "open": true,
                        "section": active_section,
                    }),
                )
            }
            Err(err) => ControlResponse::err(id, err),
        }
    }

    fn set_file_viewer_reply(
        &mut self,
        id: u64,
        open: bool,
        path: Option<String>,
        line: Option<u32>,
    ) -> ControlResponse {
        if !open {
            self.viewer.close();
            self.modal_outputs.viewer = None;
            return ControlResponse::ok(id, serde_json::json!({ "open": false }));
        }
        let Some(raw_path) = path.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            return ControlResponse::err(id, "viewer open requires a non-empty file path");
        };
        if let Some(0) = line {
            return ControlResponse::err(id, "viewer line number must be >= 1");
        }
        let resolved = expand_tilde_path(raw_path);
        match self.viewer.open_local_file(&resolved, line, false) {
            Ok(loaded) => {
                let anchor = self.active_control_output();
                self.prepare_viewer_open(anchor);
                ControlResponse::ok(
                    id,
                    serde_json::json!({
                        "open": true,
                        "path": loaded.path.display().to_string(),
                        "mode": self.viewer.active_mode_str().unwrap_or("plain_text"),
                        "line": self.viewer.focus_line(),
                    }),
                )
            }
            Err(err) => ControlResponse::err(id, err),
        }
    }

    fn set_spawn_modal_reply(
        &mut self,
        id: u64,
        open: bool,
        mode: Option<String>,
        host: Option<String>,
    ) -> ControlResponse {
        if !open {
            self.spawn_modal.close();
            self.modal_outputs.spawn_modal = None;
            self.spawn_modal_pointer_captured = false;
            self.sync_macos_option_as_alt();
            self.screens.mark_redraw_all();
            return ControlResponse::ok(id, serde_json::json!({ "open": false }));
        }
        let parsed_mode = match mode.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => match glyph_ui::SpawnMode::parse(raw) {
                Some(m) => m,
                None => {
                    return ControlResponse::err(
                        id,
                        format!("invalid spawn modal mode {raw:?}: expected 'agent' or 'shell'"),
                    );
                }
            },
            None => glyph_ui::SpawnMode::Agent,
        };
        let anchor = self.active_control_output();
        self.open_spawn_modal(anchor, parsed_mode, host.as_deref());
        ControlResponse::ok(
            id,
            serde_json::json!({
                "open": true,
                "mode": self.spawn_modal.mode().as_str(),
                "host": self.spawn_modal.selected_host_name().unwrap_or(""),
            }),
        )
    }

    fn zoom_content_reply(
        &mut self,
        req_id: u64,
        op: ContentZoomOp,
        target: ContentZoomTarget,
    ) -> ControlResponse {
        let action = match op {
            ContentZoomOp::Get => ZoomAction::Get,
            ContentZoomOp::In => ZoomAction::In { repeat: false },
            ContentZoomOp::Out => ZoomAction::Out { repeat: false },
            ContentZoomOp::Reset => ZoomAction::Reset,
            ContentZoomOp::Set { px } => {
                if !px.is_finite() || px <= 0.0 {
                    return ControlResponse::err(
                        req_id,
                        format!("invalid zoom size {px}: expected a finite positive number"),
                    );
                }
                ZoomAction::Set(px)
            }
        };
        let emit_notice = !matches!(action, ZoomAction::Get);

        let result: Result<ZoomResult, String> = match target {
            ContentZoomTarget::Viewer => Ok(self.apply_content_zoom_to_viewer(action, emit_notice)),
            ContentZoomTarget::Guide => Ok(self.apply_content_zoom_to_guide(action, emit_notice)),
            ContentZoomTarget::Window { window } => match self.wm.windows.get(&window) {
                Some(win) => {
                    let sid = win.surface;
                    self.apply_content_zoom_to_surface(window, sid, action, emit_notice)
                        .ok_or_else(|| {
                            format!("window {} does not support Stage content zoom", window.0)
                        })
                }
                None => Err(format!("no window {}", window.0)),
            },
            ContentZoomTarget::Terminal { target: raw_key } => {
                let key = raw_key.trim();
                if key.is_empty() {
                    Err("terminal target must not be empty (expected <group>/<id>)".to_owned())
                } else {
                    let resolved = match key.split_once('/') {
                        Some(_) => self.terms.terminal_key(key),
                        None => Some((self.terms.local.clone(), key.to_owned())),
                    };
                    match resolved {
                        Some((group, tid)) => {
                            if let Some(sid) = self.terminal_surface(&group, &tid) {
                                if let Some(&win_id) = self.wm.surface_window.get(&sid) {
                                    self.apply_content_zoom_to_surface(
                                        win_id,
                                        sid,
                                        action,
                                        emit_notice,
                                    )
                                    .ok_or_else(|| {
                                        format!("terminal '{key}' does not support content zoom")
                                    })
                                } else {
                                    Err(format!("terminal '{key}' has no open window"))
                                }
                            } else if self.terms.terminals_of(&group).iter().any(|t| t.id == tid) {
                                Ok(
                                    self.apply_content_zoom_to_hidden_terminal(
                                        &group, &tid, action,
                                    ),
                                )
                            } else {
                                Err(format!(
                                    "no terminal {key:?} (expected <group>/<id> or live local id)"
                                ))
                            }
                        }
                        None => Err(format!("no terminal {key:?} (expected <group>/<id>)")),
                    }
                }
            }
            ContentZoomTarget::Focused => {
                let active_out = self.active_control_output();
                let blocked = active_out.map_or_else(
                    || self.zoom_blocked_by_chrome(),
                    |o| self.zoom_blocked_by_chrome_on(o),
                );
                let viewer_active =
                    active_out.map_or_else(|| self.viewer.is_open(), |o| self.viewer_open_on(o));
                let guide_active =
                    active_out.map_or_else(|| self.guide.is_open(), |o| self.guide_open_on(o));
                let in_overview = active_out.is_some_and(|o| self.output_in_overview(o));
                if blocked {
                    Err(
                        "content zoom blocked while a Stage modal is open (pass --window, --target, --viewer, or --guide)"
                            .to_owned(),
                    )
                } else if viewer_active {
                    Ok(self.apply_content_zoom_to_viewer(action, emit_notice))
                } else if guide_active {
                    Ok(self.apply_content_zoom_to_guide(action, emit_notice))
                } else if in_overview {
                    Err(
                        "content zoom disabled in Overview (pass --window, --target, --viewer, or --guide)"
                            .to_owned(),
                    )
                } else if let Some(win_id) = self.wm.seat.keyboard_focus {
                    match self.wm.windows.get(&win_id).map(|w| w.surface) {
                        Some(sid) => self
                            .apply_content_zoom_to_surface(win_id, sid, action, emit_notice)
                            .ok_or_else(|| {
                                format!(
                                    "focused window {} does not support Stage content zoom (pass --window, --target, --viewer, or --guide)",
                                    win_id.0
                                )
                            }),
                        None => Err("no focused window".to_owned()),
                    }
                } else {
                    Err(
                        "no zoomable focused pane (pass --window, --target, --viewer, or --guide)"
                            .to_owned(),
                    )
                }
            }
        };

        match result {
            Ok(res) => ControlResponse::ok(
                req_id,
                serde_json::json!({
                    "kind": res.kind.as_str(),
                    "target": res.target,
                    "window_id": res.window_id.map(|w| w.0),
                    "font_px": res.font_px,
                    "default_font_px": res.default_font_px,
                    "override_font_px": res.override_font_px,
                    "scale": res.scale,
                    "cell_size": res.cell_size.map(|(w, h)| [w, h]),
                    "cols": res.cols,
                    "rows": res.rows,
                    "changed": res.changed,
                }),
            ),
            Err(err) => ControlResponse::err(req_id, err),
        }
    }

    fn apply_content_zoom_to_hidden_terminal(
        &mut self,
        group: &term_session::Target,
        tid: &str,
        action: ZoomAction,
    ) -> ZoomResult {
        use crate::providers::terminal::{
            derive_terminal_cell_size, MAX_TERMINAL_CELL_HEIGHT, MIN_TERMINAL_CELL_HEIGHT,
            TERMINAL_ZOOM_STEP_PX,
        };
        let key = term_zoom_key(group, tid);
        let default_font_px = self
            .live_config
            .terminal
            .cell_height
            .clamp(MIN_TERMINAL_CELL_HEIGHT, MAX_TERMINAL_CELL_HEIGHT)
            .round();
        let current = self
            .pane_font_sizes
            .get(&key)
            .copied()
            .unwrap_or(default_font_px);
        let next_override = match action {
            ZoomAction::Get => self.pane_font_sizes.get(&key).copied(),
            ZoomAction::In { .. } => Some(
                (current + TERMINAL_ZOOM_STEP_PX)
                    .clamp(MIN_TERMINAL_CELL_HEIGHT, MAX_TERMINAL_CELL_HEIGHT)
                    .round(),
            )
            .filter(|&v| (v - default_font_px).abs() >= 0.01),
            ZoomAction::Out { .. } => Some(
                (current - TERMINAL_ZOOM_STEP_PX)
                    .clamp(MIN_TERMINAL_CELL_HEIGHT, MAX_TERMINAL_CELL_HEIGHT)
                    .round(),
            )
            .filter(|&v| (v - default_font_px).abs() >= 0.01),
            ZoomAction::Reset => None,
            ZoomAction::Set(px) => Some(
                px.clamp(MIN_TERMINAL_CELL_HEIGHT, MAX_TERMINAL_CELL_HEIGHT)
                    .round(),
            )
            .filter(|&v| (v - default_font_px).abs() >= 0.01),
        };
        let map_changed = if matches!(action, ZoomAction::Get) {
            false
        } else {
            match next_override {
                Some(ov) => self
                    .pane_font_sizes
                    .insert(key.clone(), ov)
                    .is_none_or(|prev| (prev - ov).abs() > 1e-3),
                None => self.pane_font_sizes.remove(&key).is_some(),
            }
        };
        if map_changed {
            self.mark_state_dirty();
        }
        let font_px = next_override.unwrap_or(default_font_px);
        let cell_size = derive_terminal_cell_size(font_px, self.compositor_font_aspect());
        ZoomResult {
            kind: ZoomTargetKind::Terminal,
            target: key,
            window_id: None,
            font_px,
            default_font_px,
            override_font_px: next_override,
            scale: font_px / default_font_px.max(1.0),
            cell_size: Some(cell_size),
            cols: None,
            rows: None,
            changed: map_changed,
        }
    }
}

#[cfg(test)]
pub(super) mod tests;
