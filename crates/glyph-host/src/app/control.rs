//! ControlPort commands: `drain_control_requests` answers every queued request.

use super::*;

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
            if let ControlCommand::Dispatch { action } = &item.request.command {
                let close_target = match action {
                    WmAction::CloseFocused => self.wm.seat.keyboard_focus,
                    WmAction::CloseWindow(w) => Some(*w),
                    _ => None,
                };
                if let Some(win_id) = close_target {
                    if let Some(sid) = self.wm.windows.get(&win_id).map(|w| w.surface) {
                        if let Some(HostProvider::Wayland(w)) = self.providers.get_mut(&sid) {
                            if !w.is_closed() {
                                w.request_graceful_close();
                                self.flush_provider_outboxes();
                                mutated = true;
                                let req_id = item.request.id;
                                item.respond(ControlResponse::ok(
                                    req_id,
                                    serde_json::json!({ "close_requested": win_id.0 }),
                                ));
                                continue;
                            }
                        }
                    }
                }
            }
            if let Some(resp) = handle_wm_control(&mut self.wm, &item.request) {
                if matches!(item.request.command, ControlCommand::Dispatch { .. }) {
                    self.mark_state_dirty();
                    mutated = true;
                }
                item.respond(resp);
                continue;
            }
            let req_id = item.request.id;
            let is_mutating = !matches!(
                item.request.command,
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
            );
            let resp = match item.request.command.clone() {
                ControlCommand::SpawnTerminal { title, command } => {
                    match self.spawn_terminal(title, command) {
                        Ok((win_id, sid)) => ControlResponse::ok(
                            req_id,
                            serde_json::json!({
                                "window_id": win_id.0,
                                "surface_id": sid.0,
                            }),
                        ),
                        Err(e) => ControlResponse::err(req_id, e),
                    }
                }
                ControlCommand::SpawnRepoScene { path, title } => {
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
                        Some(dir) => match self.spawn_repo_scene(dir, title) {
                            Ok((win_id, sid)) => ControlResponse::ok(
                                req_id,
                                serde_json::json!({
                                    "window_id": win_id.0,
                                    "surface_id": sid.0,
                                }),
                            ),
                            Err(e) => ControlResponse::err(req_id, e),
                        },
                        None => {
                            let err = "no --stage-repo configured and no git repository found below $HOME; pass an explicit path".to_owned();
                            tracing::warn!(target: "glyph_host::repo", error = %err, "SpawnRepoScene rejected");
                            self.record_diagnostic_error("repo", "NO REPO", &err);
                            ControlResponse::err(req_id, err)
                        }
                    }
                }
                ControlCommand::ListPorts => ControlResponse::ok(req_id, self.list_ports()),
                ControlCommand::SpawnApp { argv, title } => {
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
                                req_id,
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
                            self.record_diagnostic_error(
                                "app",
                                "APP ERR",
                                format!("launch {argv:?}: {e}"),
                            );
                            ControlResponse::err(req_id, e)
                        }
                    }
                }
                ControlCommand::SpawnRemoteTty {
                    host,
                    command,
                    title,
                } => match self.spawn_remote_tty_window(&host, command, title) {
                    Ok((win_id, sid)) => ControlResponse::ok(
                        req_id,
                        serde_json::json!({
                            "window_id": win_id.0,
                            "surface_id": sid.0,
                        }),
                    ),
                    Err(e) => ControlResponse::err(req_id, e),
                },
                ControlCommand::ConnectRemoteStream { addr, title } => {
                    match self.connect_remote_stream(&addr, title) {
                        Ok((win_id, sid)) => ControlResponse::ok(
                            req_id,
                            serde_json::json!({
                                "window_id": win_id.0,
                                "surface_id": sid.0,
                            }),
                        ),
                        Err(e) => ControlResponse::err(req_id, e),
                    }
                }
                ControlCommand::Inspect => {
                    let _ = self.refresh_hidden_terminals();
                    if self.evaluate_probes() {
                        mutated = true;
                    }
                    let inputs = self.build_inspect_inputs();
                    let telemetry = self.build_inspect_telemetry();
                    match serde_json::to_value(
                        self.metrics.snapshot_with_telemetry(inputs, telemetry),
                    ) {
                        Ok(val) => ControlResponse::ok(req_id, val),
                        Err(e) => {
                            ControlResponse::err(req_id, format!("inspect serialize failed: {e}"))
                        }
                    }
                }
                ControlCommand::SampleFrames { reset, include_raw } => {
                    let payload = self.metrics.sample_frames(reset, include_raw);
                    match serde_json::to_value(payload) {
                        Ok(val) => ControlResponse::ok(req_id, val),
                        Err(e) => ControlResponse::err(
                            req_id,
                            format!("sample_frames serialize failed: {e}"),
                        ),
                    }
                }
                ControlCommand::SurfaceTree => {
                    let _ = self.refresh_hidden_terminals();
                    ControlResponse::ok(req_id, self.build_surface_tree())
                }
                ControlCommand::DumpScene { output_id } => {
                    let target = output_id
                        .or(self.wm.seat.active_output)
                        .or_else(|| self.screens.output_ids().first().copied());
                    let dump = target
                        .and_then(|o| self.last_scene_dumps.get(&o).cloned())
                        .or_else(|| {
                            self.compositor
                                .as_ref()
                                .and_then(StageCompositor::inspect_last_plan)
                        });
                    match dump {
                        Some(d) => match serde_json::to_value(d) {
                            Ok(val) => ControlResponse::ok(req_id, val),
                            Err(e) => ControlResponse::err(
                                req_id,
                                format!("dump_scene serialize failed: {e}"),
                            ),
                        },
                        None => ControlResponse::err(req_id, "no rendered scene available yet"),
                    }
                }
                ControlCommand::CaptureOutput { output_id, path } => {
                    match self.capture_output_png(output_id, &path) {
                        Ok(val) => ControlResponse::ok(req_id, val),
                        Err(e) => ControlResponse::err(req_id, e),
                    }
                }
                ControlCommand::SetDebugOverlay { flags } => {
                    self.set_debug_overlay(flags);
                    ControlResponse::ok(req_id, serde_json::json!({ "flags": self.debug_overlay }))
                }
                ControlCommand::ReloadShader { shader, source } => {
                    match self.reload_shader_source(shader, source) {
                        Ok(val) => ControlResponse::ok(req_id, val),
                        Err(e) => {
                            // Even on reload error, redraw so status bar / PerfHud notice updates.
                            mutated = true;
                            ControlResponse::err(req_id, e)
                        }
                    }
                }
                ControlCommand::GetConfig => ControlResponse::ok(
                    req_id,
                    serde_json::json!({
                        "gen": self.config_gen,
                        "config": self.live_config,
                        "error": self.config_error,
                    }),
                ),
                ControlCommand::PatchConfig { patch, persist } => {
                    match StageConfigPatch::from_json_value(patch).and_then(|p| {
                        let clear_cli_wm_mod = p
                            .keybinds
                            .as_ref()
                            .is_some_and(crate::keybinds::KeybindConfigPatch::overrides_wm_mod);
                        let next = p.apply_to(&self.live_config)?;
                        self.apply_live_config_inner(next, persist, clear_cli_wm_mod)
                    }) {
                        Ok(gen) => ControlResponse::ok(
                            req_id,
                            serde_json::json!({
                                "gen": gen,
                                "persisted": persist,
                                "config": self.live_config,
                            }),
                        ),
                        Err(e) => ControlResponse::err(req_id, e),
                    }
                }
                ControlCommand::ListApps => {
                    let payload = self.launcher.list_apps_payload();
                    match serde_json::to_value(payload) {
                        Ok(val) => ControlResponse::ok(req_id, val),
                        Err(e) => {
                            ControlResponse::err(req_id, format!("list_apps serialize failed: {e}"))
                        }
                    }
                }
                ControlCommand::KillApp { pid } => match self.launcher.kill_pid(pid) {
                    Ok(()) => ControlResponse::ok(req_id, serde_json::json!({ "killed": pid })),
                    Err(e) => ControlResponse::err(req_id, e),
                },
                ControlCommand::RefreshAppCache => {
                    let apps = self.launcher.refresh(true).to_vec();
                    let count = apps.len();
                    self.palette.set_launcher_apps(&apps);
                    ControlResponse::ok(
                        req_id,
                        serde_json::json!({
                            "refreshed": true,
                            "app_count": count,
                            "cache_path": self.launcher.cache_path(),
                        }),
                    )
                }
                ControlCommand::QueryAdapter { name } => {
                    match name.trim().to_ascii_lowercase().as_str() {
                        "fleet" => ControlResponse::ok(req_id, self.fleet.query_json()),
                        other => ControlResponse::err(req_id, format!("unknown adapter '{other}'")),
                    }
                }
                ControlCommand::PluginStatus => {
                    match serde_json::to_value(self.ui_plugins.status()) {
                        Ok(val) => ControlResponse::ok(req_id, val),
                        Err(e) => ControlResponse::err(
                            req_id,
                            format!("plugin_status serialize failed: {e}"),
                        ),
                    }
                }
                ControlCommand::ReloadPlugin { path } => {
                    match self.reload_ui_plugin(path.as_deref().map(Path::new)) {
                        Ok(outcome) => match serde_json::to_value(outcome) {
                            Ok(val) => ControlResponse::ok(req_id, val),
                            Err(e) => ControlResponse::err(
                                req_id,
                                format!("reload_plugin serialize failed: {e}"),
                            ),
                        },
                        Err(e) => ControlResponse::err(req_id, e),
                    }
                }
                ControlCommand::ResetPlugin => {
                    let gen = self.ui_plugins.reset_to_builtin();
                    // Stop auto-watching until the next explicit reload so editing an old file
                    // does not silently re-enable a plugin the user reset to built-in.
                    self.plugin_watcher = None;
                    if let Some(srv) = self.control_server.as_ref() {
                        srv.broadcast_event(&WmEvent::PluginReloaded {
                            gen,
                            ok: true,
                            name: None,
                            error: None,
                        });
                    }
                    ControlResponse::ok(
                        req_id,
                        serde_json::json!({
                            "gen": gen,
                            "using_builtin_fallback": true,
                        }),
                    )
                }
                ControlCommand::UpsertTemplate { template } => {
                    match serde_json::from_value::<UiTemplate>(template) {
                        Ok(tpl) => match tpl.validate() {
                            Ok(()) => {
                                let id = tpl.id.clone();
                                if !self.templates.contains_key(&id)
                                    && self.templates.len() >= MAX_LIVE_TEMPLATES
                                {
                                    ControlResponse::err(
                                        req_id,
                                        format!(
                                            "template limit reached ({MAX_LIVE_TEMPLATES}); remove one before adding '{id}'"
                                        ),
                                    )
                                } else {
                                    let layer_id = self
                                        .templates
                                        .get(&id)
                                        .map(|(lid, _)| *lid)
                                        .unwrap_or_else(|| self.alloc_layer_id());
                                    let inspect_json = self.build_inspect_json(true);
                                    let visible = tpl.is_visible(&inspect_json);
                                    self.templates.insert(id.clone(), (layer_id, tpl));
                                    if let Some(srv) = self.control_server.as_ref() {
                                        srv.broadcast_event(&WmEvent::TemplateUpdated {
                                            id: id.clone(),
                                            active: visible,
                                        });
                                    }
                                    ControlResponse::ok(
                                        req_id,
                                        serde_json::json!({
                                            "id": id,
                                            "visible": visible,
                                            "active": visible,
                                            "count": self.templates.len(),
                                        }),
                                    )
                                }
                            }
                            Err(e) => {
                                ControlResponse::err(req_id, format!("invalid template: {e}"))
                            }
                        },
                        Err(e) => {
                            ControlResponse::err(req_id, format!("invalid template JSON: {e}"))
                        }
                    }
                }
                ControlCommand::RemoveTemplate { id } => {
                    let removed = self.remove_template_by_id(&id);
                    if self.templates.is_empty() {
                        self.template_pointer_captured = false;
                    }
                    ControlResponse::ok(
                        req_id,
                        serde_json::json!({
                            "id": id,
                            "removed": removed,
                            "count": self.templates.len(),
                        }),
                    )
                }
                ControlCommand::ListTemplates => {
                    let inspect_json = if self.templates.is_empty() {
                        serde_json::Value::Null
                    } else {
                        self.build_inspect_json(true)
                    };
                    let items: Vec<serde_json::Value> = self
                        .templates
                        .values()
                        .map(|(_, tpl)| {
                            let visible = tpl.is_visible(&inspect_json);
                            serde_json::json!({
                                "id": tpl.id,
                                "title": tpl.title,
                                "anchor": tpl.anchor,
                                "visible": visible,
                                "active": visible,
                            })
                        })
                        .collect();
                    ControlResponse::ok(req_id, serde_json::json!({ "templates": items }))
                }
                ControlCommand::UpsertProbe { probe } => {
                    match serde_json::from_value::<ProbeRule>(probe) {
                        Ok(rule) => match rule.compile() {
                            Ok(compiled) => {
                                let id = compiled.rule().id.clone();
                                if !self.probes.contains_key(&id)
                                    && self.probes.len() >= MAX_LIVE_PROBES
                                {
                                    ControlResponse::err(
                                        req_id,
                                        format!(
                                            "probe limit reached ({MAX_LIVE_PROBES}); remove one before adding '{id}'"
                                        ),
                                    )
                                } else {
                                    let inspect_json = self.build_inspect_json(false);
                                    let eval = compiled.evaluate(&inspect_json, &self.theme);
                                    let prev = self.probes.get(&id);
                                    let was_active = prev.is_some_and(|p| p.active);
                                    let mut trigger_count = prev.map_or(0, |p| p.trigger_count);
                                    if eval.active && !was_active {
                                        trigger_count = trigger_count.saturating_add(1);
                                    }
                                    let severity = compiled.rule().severity;
                                    let active = eval.active;
                                    let label = eval.label.clone();
                                    let entry = RegisteredProbe {
                                        compiled,
                                        active,
                                        label: eval.label,
                                        color: eval.color,
                                        trigger_count,
                                        last_error: eval.error,
                                    };
                                    self.probes.insert(id.clone(), entry);
                                    if active != was_active {
                                        if let Some(srv) = self.control_server.as_ref() {
                                            srv.broadcast_event(&WmEvent::ProbeTriggered {
                                                id: id.clone(),
                                                active,
                                                label: label.clone(),
                                                severity: severity.as_str().to_owned(),
                                            });
                                        }
                                    }
                                    ControlResponse::ok(
                                        req_id,
                                        serde_json::json!({
                                            "id": id,
                                            "active": active,
                                            "label": label,
                                            "severity": severity,
                                            "trigger_count": trigger_count,
                                            "count": self.probes.len(),
                                        }),
                                    )
                                }
                            }
                            Err(e) => ControlResponse::err(req_id, format!("invalid probe: {e}")),
                        },
                        Err(e) => ControlResponse::err(req_id, format!("invalid probe JSON: {e}")),
                    }
                }
                ControlCommand::RemoveProbe { id } => {
                    let removed_entry = self.probes.remove(&id);
                    let removed = removed_entry.is_some();
                    if let Some(entry) = removed_entry {
                        if entry.active {
                            if let Some(srv) = self.control_server.as_ref() {
                                srv.broadcast_event(&WmEvent::ProbeTriggered {
                                    id: id.clone(),
                                    active: false,
                                    label: entry.label,
                                    severity: entry.compiled.rule().severity.as_str().to_owned(),
                                });
                            }
                        }
                    }
                    ControlResponse::ok(
                        req_id,
                        serde_json::json!({
                            "id": id,
                            "removed": removed,
                            "count": self.probes.len(),
                        }),
                    )
                }
                ControlCommand::ListProbes => {
                    if self.evaluate_probes() {
                        mutated = true;
                    }
                    let items: Vec<ProbeStatus> =
                        self.probes.values().map(RegisteredProbe::status).collect();
                    ControlResponse::ok(req_id, serde_json::json!({ "probes": items }))
                }
                ControlCommand::SetSettingsWindow { open, tab } => {
                    if open {
                        match tab {
                            Some(ref tab_name) => match SettingsTab::parse(tab_name) {
                                Some(parsed) => {
                                    self.palette.close();
                                    self.settings.open_tab(parsed);
                                    ControlResponse::ok(
                                        req_id,
                                        serde_json::json!({
                                            "open": true,
                                            "tab": parsed.id(),
                                        }),
                                    )
                                }
                                None => ControlResponse::err(
                                    req_id,
                                    format!(
                                        "unknown settings tab '{tab_name}' (expected keybindings, colors, geometry, or behavior)"
                                    ),
                                ),
                            },
                            None => {
                                self.palette.close();
                                self.settings.open();
                                ControlResponse::ok(
                                    req_id,
                                    serde_json::json!({
                                        "open": true,
                                        "tab": self.settings.active_tab().id(),
                                    }),
                                )
                            }
                        }
                    } else {
                        self.settings.close();
                        ControlResponse::ok(req_id, serde_json::json!({ "open": false }))
                    }
                }
                _ => ControlResponse::err(req_id, "unsupported control command"),
            };
            if is_mutating && resp.ok {
                mutated = true;
            }
            item.respond(resp);
        }
        if mutated {
            self.drain_wm_effects();
            self.screens.mark_redraw_all();
        }
        (true, mutated)
    }
}
