//! Dock, HUD, palette and settings layers, and the notices they show.

use super::output::{
    CachedDockDraw, CachedMinimapDraw, DockCacheKey, MinimapCacheKey, OutputState,
};
use super::render::PreparedWindow;
use super::terminals::local_terminal_badge_with_view;
use super::*;
use crate::fleet_spawn::{
    build_spawn_request_for_stage, validate_local_cwd as validate_safe_cwd,
    validate_spawn_agent_args, AgentModelSelection, AgentSpawnRequest, PendingAgentSpawn,
};
use crate::metrics::{NOTICE_ACTION_ERROR_COLOR, NOTICE_ACTION_WARN_COLOR};
use glyph_live_api::{
    FleetAgentSummary, HookKind, HostSnapshot, LiveEffect, TerminalSummary, Text128, Text64,
    WindowPoseInfo, EVENT_HIT, EVENT_IPC,
};
use glyph_port::validate_live_name;
use term_session::{NsState, Target};

/// Maximum micro-drain passes in Phase 2 (`reconcile_live_effects`) to prevent IPC cycles.
pub(super) const MAX_LIVE_RECONCILE_PASSES: usize = 3;
/// Maximum total effects reconciled in one Phase 2 micro-drain turn (anti-amplification guard).
pub(super) const MAX_LIVE_RECONCILE_EFFECTS: usize = 128;
/// Maximum `LiveEffect::SpawnTerminal` syscalls processed in one Phase 2 reconcile turn.
pub(super) const MAX_SPAWN_TERMINALS_PER_RECONCILE: usize = 4;
/// Maximum `LiveEffect::SpawnAgent` syscalls processed in one Phase 2 reconcile turn.
pub(super) const MAX_SPAWN_AGENTS_PER_RECONCILE: usize = 2;

/// Outcome of one Phase 2 immediate reconciliation pass (`reconcile_live_effects`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ReconcileSummary {
    pub applied_effects: usize,
    pub ipc_delivered: usize,
    pub passes: usize,
    pub capped: bool,
    pub need_redraw: bool,
    pub last_reply: Option<String>,
}

fn validate_termd_id(raw: &str) -> Result<String, String> {
    let tid = raw.trim();
    if tid.is_empty() || tid.len() > 64 {
        return Err(format!("invalid terminal id {raw:?}"));
    }
    if tid.contains('/') || tid.chars().any(char::is_control) {
        return Err(format!(
            "invalid terminal id {raw:?}: must not contain '/' or control characters"
        ));
    }
    Ok(tid.to_owned())
}

#[derive(Clone, Copy, Debug)]
pub(super) struct OutputHudIds {
    pub(super) dock: LayerSurfaceId,
    pub(super) minimap: LayerSurfaceId,
}

impl StageApp {
    pub(super) fn hydrate_palette_dynamic(&mut self) {
        let mut dynamic: Vec<PaletteCommand> = Vec::new();
        let local_host = self.fleet.local_host();
        let agents: Vec<_> = self
            .fleet
            .live_agents()
            .into_iter()
            .filter(|a| match local_host.as_deref() {
                Some(local) if !local.is_empty() => a.host.is_empty() || a.host == local,
                _ => true,
            })
            .collect();
        if !agents.is_empty() {
            dynamic.extend(collect_local_agent_palette_jumps(
                &self.wm,
                &self.providers,
                &agents,
            ));
        }
        if self.fleet.is_enabled() {
            let hosts = self.fleet.hosts();
            let first_remote = hosts
                .iter()
                .find(|h| !h.is_local && h.up)
                .map(|h| h.name.clone());
            dynamic.push(PaletteCommand {
                label: "Spawn Agent…".to_owned(),
                shortcut: "fleet".to_owned(),
                command: HostKeyCommand::OpenSpawnModal {
                    mode: Some(glyph_ui::SpawnMode::Agent),
                    host: None,
                },
            });
            dynamic.push(PaletteCommand {
                label: "Spawn Remote Shell…".to_owned(),
                shortcut: "fleet".to_owned(),
                command: HostKeyCommand::OpenSpawnModal {
                    mode: Some(glyph_ui::SpawnMode::Shell),
                    host: first_remote,
                },
            });
            for h in hosts.iter().filter(|h| !h.is_local && h.up) {
                dynamic.push(PaletteCommand {
                    label: format!("Spawn Agent on {}…", h.name),
                    shortcut: "remote".to_owned(),
                    command: HostKeyCommand::OpenSpawnModal {
                        mode: Some(glyph_ui::SpawnMode::Agent),
                        host: Some(h.name.clone()),
                    },
                });
                dynamic.push(PaletteCommand {
                    label: format!("Open Shell on {}…", h.name),
                    shortcut: "remote".to_owned(),
                    command: HostKeyCommand::OpenSpawnModal {
                        mode: Some(glyph_ui::SpawnMode::Shell),
                        host: Some(h.name.clone()),
                    },
                });
                dynamic.push(PaletteCommand {
                    label: format!("Stream Desktop from {}", h.name),
                    shortcut: "desk".to_owned(),
                    command: HostKeyCommand::ConnectRemoteStream(format!("desk://{}", h.name)),
                });
                dynamic.push(PaletteCommand {
                    label: format!("Stream Virtual Monitor from {}", h.name),
                    shortcut: "virt".to_owned(),
                    command: HostKeyCommand::ConnectRemoteStream(format!(
                        "desk://{}/virtual",
                        h.name
                    )),
                });
            }
        }
        if !self.desk_audio.is_empty() {
            let label = if self.desk_audio_muted {
                "Unmute Remote Desktop Audio".to_owned()
            } else {
                "Mute Remote Desktop Audio".to_owned()
            };
            dynamic.push(PaletteCommand {
                label,
                shortcut: "audio".to_owned(),
                command: HostKeyCommand::ToggleRemoteAudioMute,
            });
        }
        for info in self.launcher.list_running() {
            dynamic.push(running_app_command(&info));
        }
        // Stopping a group is two-step: choose it twice within 3 s.
        for (target, state) in &self.terms.snapshot().namespaces {
            if let term_session::NsState::Live(terms) = state {
                let key = terminals::group_key(target);
                let unit = if terms.len() == 1 {
                    "terminal"
                } else {
                    "terminals"
                };
                dynamic.push(PaletteCommand {
                    label: format!("Stop group: {key} ({} {unit})", terms.len()),
                    shortcut: "stop".to_owned(),
                    command: HostKeyCommand::StopGroup(key),
                });
            }
        }
        self.palette.set_dynamic_commands(dynamic);
    }

    pub(super) fn hydrate_palette(&mut self) {
        let apps = self.launcher.ensure_loaded().to_vec();
        self.palette.set_launcher_apps(&apps);
        self.hydrate_palette_dynamic();
        self.fleet.request_refresh();
    }

    /// Act on a palette outcome; returns `true` when the event was the palette's.
    pub(super) fn apply_palette_outcome(
        &mut self,
        event_loop: &ActiveEventLoop,
        output_id: OutputId,
        outcome: PaletteOutcome,
    ) {
        match outcome {
            PaletteOutcome::Execute(cmd) => {
                self.mark_state_dirty();
                self.dismiss_transient_notice_on_user_action();
                self.dispatch_host_key_command(event_loop, output_id, cmd);
            }
            PaletteOutcome::Closed => {
                self.dismiss_transient_notice_on_user_action();
                self.screens.mark_redraw_all();
            }
            PaletteOutcome::Updated => {
                self.screens.mark_redraw_all();
            }
            PaletteOutcome::Rename { key, label } => {
                self.dismiss_transient_notice_on_user_action();
                self.rename_terminal_key(&key, &label);
                self.screens.mark_redraw_all();
            }
            PaletteOutcome::Ignored => {}
        }
    }

    pub(super) fn apply_settings_outcome(&mut self, outcome: SettingsOutcome) {
        match outcome {
            SettingsOutcome::Ignored => {}
            SettingsOutcome::Redraw | SettingsOutcome::Closed => {
                self.screens.mark_redraw_all();
            }
            SettingsOutcome::ApplyConfig {
                next,
                persist,
                clear_cli_wm_mod,
            } => {
                let res = self.apply_live_config_inner(*next, persist, clear_cli_wm_mod);
                if persist {
                    self.settings
                        .on_save_result(res, self.config_path.as_deref());
                } else if let Err(err) = res {
                    log::warn!("glyph-host: live settings apply failed: {err}");
                    self.settings
                        .on_save_result(Err(err), self.config_path.as_deref());
                }
                self.screens.mark_redraw_all();
            }
        }
    }

    pub(super) fn install_output_hud_layers(&mut self, output_id: OutputId) {
        let dock_surface = self.alloc_surface_id();
        let minimap_surface = self.alloc_surface_id();
        let viewport_w = self
            .wm
            .outputs
            .get(&output_id)
            .map_or(1600.0, |o| o.logical_size.0);
        let (dock_anchor, dock_size, dock_excl) = dock_layer_layout(self.dock.config(), viewport_w);

        let dock = self.wm.add_layer_surface(
            output_id,
            dock_surface,
            LayerZ::Top,
            dock_anchor,
            dock_size,
            [0.0; 4],
            dock_excl,
            KeyboardInteractivity::None,
        );
        let minimap = self.wm.add_layer_surface(
            output_id,
            minimap_surface,
            LayerZ::Overlay,
            LayerAnchor {
                top: false,
                bottom: true,
                left: false,
                right: true,
            },
            (240.0, 128.0),
            [0.0, 12.0, 12.0, 0.0],
            0.0,
            KeyboardInteractivity::None,
        );
        let (Some(dock), Some(minimap)) = (dock, minimap) else {
            tracing::error!(
                ?output_id,
                "no dock for an output the window manager doesn't have"
            );
            return;
        };
        let ids = OutputHudIds { dock, minimap };
        sync_output_dock_and_minimap_layers(
            &mut self.wm,
            ids.dock,
            ids.minimap,
            self.dock.config(),
        );
        self.outputs.insert(output_id, OutputState::new(ids));
    }

    pub(super) fn sync_dock_layers_all(&mut self) {
        let cfg = self.dock.config().clone();
        self.live_config.dock = cfg.clone();
        let hud_ids: Vec<OutputHudIds> = self.outputs.values().map(|o| o.hud).collect();
        for ids in hud_ids {
            sync_output_dock_and_minimap_layers(&mut self.wm, ids.dock, ids.minimap, &cfg);
        }
    }

    /// Update `output_id`'s dock `LayerSurface` geometry for an incoming `viewport_width` BEFORE
    /// `WmAction::ResizeOutput` runs so one OS resize emits at most one `ConfigureWindow` per
    /// surface even when `effective_dock_width` clamps.
    pub(super) fn sync_dock_layer_for_output_width(
        &mut self,
        output_id: OutputId,
        viewport_width: f32,
    ) {
        let Some(dock_id) = self.outputs.get(&output_id).map(|o| o.hud.dock) else {
            return;
        };
        let cfg = self.dock.config().clone();
        self.live_config.dock = cfg.clone();
        let _ = crate::dock::sync_output_dock_layer_for_width(
            &mut self.wm,
            dock_id,
            &cfg,
            viewport_width,
        );
    }

    pub(super) fn apply_dock_actions(
        &mut self,
        event_loop: &ActiveEventLoop,
        output_id: OutputId,
        actions: Vec<DockAction>,
        config_mutated: bool,
        config_committed: bool,
    ) {
        if config_committed {
            self.commit_dock_config();
        } else if config_mutated {
            self.sync_dock_layers_all();
        }
        for action in actions {
            if !matches!(action, DockAction::KillHidden(_) | DockAction::StopGroup(_))
                && matches!(
                    self.kill_arm.armed_target(Instant::now()),
                    Some(ArmedKillTarget::Terminal(..) | ArmedKillTarget::Group { .. })
                )
            {
                let _ = self.kill_arm.cancel();
            }
            tracing::info!(
                target: "glyph_host::dock",
                output_id = output_id.0,
                action = ?action,
                "dock action"
            );
            match action {
                DockAction::Wm(wm_action) => {
                    self.dispatch_wm_action(wm_action);
                }
                DockAction::Host(cmd) => {
                    self.dispatch_host_key_command(event_loop, output_id, cmd);
                }
                DockAction::FocusSurface(win_id) => self.focus_and_raise(win_id),
                DockAction::CloseSurface(win_id) => {
                    self.dispatch_wm_action(WmAction::CloseWindow(win_id));
                }
                DockAction::AttachHidden(termd_id) => {
                    self.attach_hidden_terminal(&termd_id);
                }
                DockAction::KillHidden(termd_id) => {
                    self.trigger_kill_hidden_terminal(&termd_id);
                }
                DockAction::FoldGroup(key) => self.toggle_group_fold(&key),
                DockAction::ToggleMachine(_) => {
                    self.mark_state_dirty();
                    self.screens.mark_redraw_all();
                }
                DockAction::SpawnOnHost(host) => {
                    let mode = self.spawn_mode_for_host(&host);
                    self.dispatch_host_key_command(
                        event_loop,
                        output_id,
                        HostKeyCommand::OpenSpawnModal {
                            mode: Some(mode),
                            host: Some(host),
                        },
                    );
                }
                DockAction::StopGroup(key) => {
                    let _ = self.trigger_stop_group(&key, ArmedBy::Ui);
                }
                DockAction::ToggleCollapse
                | DockAction::FlipSide
                | DockAction::SetSide(_)
                | DockAction::SetWidth(_)
                | DockAction::ToggleMinimap
                | DockAction::ToggleHiddenTerminals
                | DockAction::CycleGroupSort
                | DockAction::SetTab(_)
                | DockAction::ContextMenu(_) => {}
                DockAction::ToggleLiveApp(_)
                | DockAction::ToggleKeepLiveApp(_)
                | DockAction::UnloadLiveApp(_) => {
                    let _ = self.apply_dock_live_action(&action);
                }
            }
        }
    }

    /// Choose the initial Spawn Modal mode when clicking `+` on a Machine section header:
    /// `Agent` when `host` is the local machine or has usable/configured roster entries; `Shell`
    /// otherwise.
    pub(super) fn spawn_mode_for_host(&self, host: &str) -> glyph_ui::SpawnMode {
        let local_label = self.local_host_name().unwrap_or_else(|| "local".to_owned());
        let is_local = self.is_this_machine_host(host)
            || host.eq_ignore_ascii_case(&local_label)
            || self
                .fleet
                .hosts()
                .iter()
                .any(|h| h.is_local && h.name.eq_ignore_ascii_case(host));
        let has_roster = !self.fleet.roster().entries_for_host(host).is_empty();
        if is_local || has_roster {
            glyph_ui::SpawnMode::Agent
        } else {
            glyph_ui::SpawnMode::Shell
        }
    }

    /// Apply a resident-app button action from the dock sidebar's `Apps` tab:
    /// pause/resume (with 0-frame teardown & `Inst` preserved), keep/drop, or unload.
    pub(super) fn apply_dock_live_action(&mut self, action: &DockAction) -> bool {
        match action {
            DockAction::ToggleLiveApp(name) => {
                if validate_live_name(name).is_err() {
                    return false;
                }
                let Some(current) = self.live.list().into_iter().find(|m| m.name == *name) else {
                    return false;
                };
                let next_enabled = !current.enabled;
                match self.live.set_enabled(name, next_enabled) {
                    Ok(info) => {
                        self.persist_live_program_state(name);
                        if !self.live.has_active_hook(HookKind::World) {
                            self.world_field.clear_active();
                        }
                        if let Some(srv) = self.control_server.as_ref() {
                            srv.broadcast_event(&WmEvent::LiveChanged {
                                name: info.name,
                                what: if info.enabled { "enabled" } else { "disabled" }.to_owned(),
                                gen: info.gen,
                                error: None,
                            });
                        }
                        self.screens.mark_redraw_all();
                        true
                    }
                    Err(why) => {
                        log::debug!(
                            "glyph-host dock: toggle live app '{name}' -> {next_enabled} failed: {why}"
                        );
                        false
                    }
                }
            }
            DockAction::ToggleKeepLiveApp(name) => {
                if validate_live_name(name).is_err() {
                    return false;
                }
                let Some(store) = self.live_store.clone() else {
                    self.record_diagnostic_notice(
                        "warn",
                        "live",
                        "NO LIVE DIR",
                        "this Stage has no config directory, so nothing can be kept",
                        NOTICE_ACTION_WARN_COLOR,
                    );
                    return false;
                };
                let generation = self
                    .live
                    .list()
                    .into_iter()
                    .find(|m| m.name == *name)
                    .map_or(0, |m| m.gen);
                if store.is_kept(name) {
                    match store.drop_kept(name) {
                        Ok(removed) => {
                            if removed {
                                if let Some(srv) = self.control_server.as_ref() {
                                    srv.broadcast_event(&WmEvent::LiveChanged {
                                        name: name.clone(),
                                        what: "dropped".to_owned(),
                                        gen: generation,
                                        error: None,
                                    });
                                }
                            }
                            self.screens.mark_redraw_all();
                            true
                        }
                        Err(why) => {
                            self.record_diagnostic_error("live", "DROP ERR", why);
                            false
                        }
                    }
                } else {
                    let Some(source) = self.live.source_of(name).map(str::to_owned) else {
                        return false;
                    };
                    match store.keep(name, &source) {
                        Ok(_) => {
                            self.persist_live_program_state(name);
                            if let Some(srv) = self.control_server.as_ref() {
                                srv.broadcast_event(&WmEvent::LiveChanged {
                                    name: name.clone(),
                                    what: "kept".to_owned(),
                                    gen: generation,
                                    error: None,
                                });
                            }
                            self.screens.mark_redraw_all();
                            true
                        }
                        Err(why) => {
                            self.record_diagnostic_error("live", "KEEP ERR", why);
                            false
                        }
                    }
                }
            }
            DockAction::UnloadLiveApp(name) => {
                if validate_live_name(name).is_err() {
                    return false;
                }
                if self.live.unload(name) {
                    if !self.live.has_active_hook(HookKind::World) {
                        self.world_field.clear_active();
                    }
                    if let Some(srv) = self.control_server.as_ref() {
                        srv.broadcast_event(&WmEvent::LiveChanged {
                            name: name.clone(),
                            what: "unloaded".to_owned(),
                            gen: 0,
                            error: None,
                        });
                    }
                    self.screens.mark_redraw_all();
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    pub(super) fn open_palette_with_prefix(&mut self, output_id: OutputId, prefix: Option<&str>) {
        self.prepare_palette_open(output_id);
        match prefix {
            Some(p) => self.palette.open_prefilled(p),
            None => self.palette.open(),
        }
        let cur_pt = self
            .screens
            .get(output_id)
            .and_then(|s| self.cursor_pos.get(&s.window.id()).copied());
        self.palette.seed_pointer(cur_pt);
        if let Some(viewport) = self.screens.get(output_id).map(|s| s.logical_size) {
            self.palette.sync_layout(
                viewport,
                (
                    self.live_config.palette.width,
                    self.live_config.palette.height,
                ),
                &self.live_config.theme,
            );
        }
    }

    /// What opening the palette (or the rename prompt) ends first: arms, drags, the context
    /// menu, other overlays' focus.
    pub(super) fn prepare_palette_open(&mut self, output_id: OutputId) {
        let _ = self.context_menu.close();
        // The modal palette consumes any in-flight release; don't leave a stale capture behind.
        self.context_capture = None;
        // A group stop is confirmed from the palette itself, so opening it keeps that arm.
        if !matches!(
            self.kill_arm.armed_target(Instant::now()),
            Some(ArmedKillTarget::Group { .. })
        ) {
            let _ = self.kill_arm.cancel();
        }
        if self.cancel_window_drag() {
            self.set_output_cursor(output_id, CursorIcon::Default);
        }
        let (dock_was_active, dock_committed) = self.dock.clear_interaction();
        if dock_was_active {
            self.set_output_cursor(output_id, CursorIcon::Default);
        }
        if dock_committed {
            self.commit_dock_config();
            self.drain_wm_effects();
        }
        self.settings.on_blur();
        self.guide.on_blur();
        self.viewer.on_blur();
        self.clear_hovered_terminal_link();
        self.hydrate_palette();
    }

    pub(super) fn dismiss_transient_notice_on_user_action(&mut self) {
        if self.diagnostics.clear_notice() {
            self.screens.mark_redraw_all();
        }
    }

    /// Record a diagnostic error event, display a transient HUD notice pill, and request a redraw
    /// so errors arriving from idle `ControlCommand`s or background provider exits appear immediately.
    pub(crate) fn record_diagnostic_error(
        &mut self,
        category: &str,
        notice_label: impl Into<String>,
        message: impl Into<String>,
    ) {
        self.diagnostics
            .record_action_error(category, notice_label, message);
        self.screens.mark_redraw_all();
    }

    /// Record a diagnostic event with a custom transient HUD notice pill and request a redraw.
    pub(crate) fn record_diagnostic_notice(
        &mut self,
        level: &str,
        category: &str,
        notice_label: impl Into<String>,
        message: impl Into<String>,
        color: [f32; 4],
    ) {
        self.diagnostics
            .record_action_notice(level, category, notice_label, message, color);
        self.screens.mark_redraw_all();
    }

    pub(super) fn build_hud_for_output(
        &mut self,
        output_id: OutputId,
        frame_snapshot: Option<Arc<HostSnapshot>>,
    ) -> Vec<(LayerSurfaceId, Rect2D, Arc<UiDrawList>)> {
        let (
            working_area,
            placed_stack,
            placed_len,
            placed_overflow,
            logical_size,
            active_empty_cue,
        ) = {
            let Some(out) = self.wm.outputs.get(&output_id) else {
                return Vec::new();
            };
            let (working_area, placed_slice) = self.wm.layers_for_output_cached(output_id);
            let dummy = glyph_wm::PlacedLayer {
                id: LayerSurfaceId(0),
                surface: SurfaceId(0),
                layer: LayerZ::Top,
                rect: Rect2D::new(0.0, 0.0, 0.0, 0.0),
            };
            let mut placed_stack = [dummy; 8];
            let (placed_len, placed_overflow) = if placed_slice.len() <= placed_stack.len() {
                placed_stack[..placed_slice.len()].copy_from_slice(placed_slice);
                (placed_slice.len(), Vec::new())
            } else {
                (0, placed_slice.to_vec())
            };
            let logical_size = out.logical_size;
            let active_empty_cue = (!out.overview
                && !self.world_field.is_active()
                && working_area.width >= 120.0
                && working_area.height >= 96.0
                && self
                    .wm
                    .workspaces
                    .get(&out.active_workspace)
                    .is_some_and(glyph_wm::Workspace::is_empty))
            .then(|| {
                let (grid_r, grid_c) = self.wm.active_grid_pos(output_id).unwrap_or((0, 0));
                let mod_label = self
                    .keybinds
                    .wm_mod()
                    .display_label_for(cfg!(target_os = "macos"));
                let cue_opacity = if !self.live_config.anim.enabled {
                    1.0
                } else {
                    self.outputs
                        .get(&output_id)
                        .filter(|o| o.empty_cue_workspace == Some(out.active_workspace))
                        .map_or(0.0, |o| o.empty_cue_opacity)
                };
                let cue_model = EmptyViewportCueModel {
                    grid_row: grid_r + 1,
                    grid_col: grid_c + 1,
                    spawn_shortcut: self.keybinds.display_for(KeybindAction::SpawnTerminal),
                    nav_hint: format!("{mod_label}+Arrows / H J L to navigate"),
                    pad: self.wm.pad,
                    opacity: cue_opacity,
                    fleet_enabled: self.fleet.is_enabled(),
                };
                Arc::new(build_empty_viewport_cue(
                    &cue_model,
                    (working_area.width, working_area.height),
                    &self.live_config.theme,
                ))
            });
            (
                working_area,
                placed_stack,
                placed_len,
                placed_overflow,
                logical_size,
                active_empty_cue,
            )
        };
        let placed_layers: &[glyph_wm::PlacedLayer] = if placed_overflow.is_empty() {
            &placed_stack[..placed_len]
        } else {
            &placed_overflow
        };
        let hud_ids = self.outputs.get(&output_id).map(|o| o.hud);

        let mut built = Vec::with_capacity(placed_layers.len() + 1);
        if let Some(cue_dl) = active_empty_cue {
            if let Some(out_state) = self.outputs.get_mut(&output_id) {
                out_state.empty_viewport_cue = Some((working_area, Arc::clone(&cue_dl)));
            }
            built.push((self.empty_viewport_layer, working_area, cue_dl));
        } else if let Some(out_state) = self.outputs.get_mut(&output_id) {
            out_state.empty_viewport_cue = None;
        }

        let now = Instant::now();
        let dock_cfg = self.dock.config().clone();
        let dock_cache_allowed = !self.kill_arm.is_active(now)
            && self.dock.active_tab() != DockTab::Apps
            && self.live.loaded_count() == 0;

        for placed in placed_layers {
            if !matches!(placed.layer, LayerZ::Top | LayerZ::Overlay) {
                continue;
            }
            let dl = if hud_ids.is_some_and(|ids| ids.dock == placed.id) {
                let dock_key =
                    self.wm.outputs.get(&output_id).map(|out| {
                        self.compute_dock_cache_key(out, output_id, &dock_cfg, placed.rect)
                    });
                let cached_hit = dock_cache_allowed.then_some(()).and_then(|()| {
                    let key = dock_key.as_ref()?;
                    let cached = self.outputs.get(&output_id)?.cached_dock.as_ref()?;
                    (cached.key == *key)
                        .then(|| (Arc::clone(&cached.draw_list), cached.scroll_bounds))
                });
                if let Some((cached_dl, scroll_bounds)) = cached_hit {
                    if let Some(out_state) = self.outputs.get_mut(&output_id) {
                        out_state.dock_scroll_bounds = scroll_bounds;
                    }
                    cached_dl
                } else {
                    let Some(out) = self.wm.outputs.get(&output_id) else {
                        continue;
                    };
                    let fleet_view = self.fleet.view();
                    let dock_model =
                        self.dock_sidebar_model_with_fleet(out, output_id, &dock_cfg, &fleet_view);
                    let (dl, scroll_bounds) = if dock_cfg.collapsed {
                        let dl = Arc::new(build_dock_collapsed_tab(
                            dock_cfg.side,
                            dock_model.notice.is_some(),
                            (placed.rect.width, placed.rect.height),
                            &self.live_config.theme,
                        ));
                        (dl, glyph_ui::DockListScrollBounds::default())
                    } else {
                        let (dl, bounds) = build_dock_sidebar_with_bounds(
                            &dock_model,
                            (placed.rect.width, placed.rect.height),
                            &self.live_config.theme,
                        );
                        self.dock.sync_scroll_bounds(bounds);
                        (Arc::new(dl), bounds)
                    };
                    if let Some(out_state) = self.outputs.get_mut(&output_id) {
                        out_state.dock_scroll_bounds = scroll_bounds;
                        out_state.cached_dock = if dock_cache_allowed {
                            dock_key.map(|mut key| {
                                // Stamp post-clamp scroll offsets so shrinking a list does not
                                // cause a redundant cache miss on the next frame.
                                key.surface_scroll_bits = self.dock.surface_scroll_px().to_bits();
                                key.hidden_scroll_bits = self.dock.hidden_scroll_px().to_bits();
                                key.app_scroll_bits = self.dock.app_scroll_px().to_bits();
                                CachedDockDraw {
                                    key,
                                    draw_list: Arc::clone(&dl),
                                    scroll_bounds,
                                }
                            })
                        } else {
                            None
                        };
                    }
                    dl
                }
            } else if hud_ids.is_some_and(|ids| ids.minimap == placed.id) {
                let Some(out) = self.wm.outputs.get(&output_id) else {
                    continue;
                };
                let minimap_key = self.compute_minimap_cache_key(out, placed.rect);
                let cached_hit = self
                    .outputs
                    .get(&output_id)
                    .and_then(|o| o.cached_minimap.as_ref())
                    .filter(|c| c.key == minimap_key)
                    .map(|c| Arc::clone(&c.draw_list));
                if let Some(cached_dl) = cached_hit {
                    cached_dl
                } else {
                    let minimap_model = self.minimap_model(out);
                    let dl = Arc::new(self.ui_plugins.build_minimap(
                        &minimap_model,
                        (placed.rect.width, placed.rect.height),
                        &self.live_config.theme,
                    ));
                    if let Some(out_state) = self.outputs.get_mut(&output_id) {
                        out_state.cached_minimap = Some(CachedMinimapDraw {
                            key: minimap_key,
                            draw_list: Arc::clone(&dl),
                        });
                    }
                    dl
                }
            } else {
                Arc::new(UiDrawList::new(placed.rect.width, placed.rect.height))
            };
            built.push((placed.id, placed.rect, dl));
        }

        self.push_overlays(output_id, logical_size, frame_snapshot, &mut built);
        built
    }

    fn compute_dock_cache_key(
        &self,
        out: &glyph_wm::Output,
        output_id: OutputId,
        dock_cfg: &crate::dock::DockConfig,
        rect: Rect2D,
    ) -> DockCacheKey {
        use std::hash::{DefaultHasher, Hash, Hasher};

        let mut h = DefaultHasher::new();
        out.name.hash(&mut h);
        out.active_workspace.0.hash(&mut h);
        self.wm.windows.len().hash(&mut h);

        let hash_window = |h: &mut DefaultHasher, wid: WindowId| {
            wid.0.hash(h);
            if let Some(w) = self.wm.windows.get(&wid) {
                w.surface.0.hash(h);
                w.title.hash(h);
                w.app_id.hash(h);
                w.flags.focused.hash(h);
                w.flags.urgent.hash(h);
                w.flags.fullscreen.hash(h);
                w.visible.hash(h);
                match self.providers.get(&w.surface) {
                    Some(HostProvider::Terminal(t)) => {
                        1u8.hash(h);
                        t.is_remote().hash(h);
                        t.id().hash(h);
                        t.target().hash(h);
                    }
                    Some(HostProvider::Scene3D(_)) => 2u8.hash(h),
                    Some(HostProvider::Wayland(_)) => 3u8.hash(h),
                    Some(HostProvider::ExternalRing(_)) => 4u8.hash(h),
                    Some(HostProvider::RemoteStream(_)) => 5u8.hash(h),
                    Some(HostProvider::RemoteMedia(_)) => 6u8.hash(h),
                    None => 0u8.hash(h),
                }
            }
        };

        out.workspaces.len().hash(&mut h);
        for &ws_id in &out.workspaces {
            ws_id.0.hash(&mut h);
            if let Some(ws) = self.wm.workspaces.get(&ws_id) {
                ws.name.hash(&mut h);
                ws.layout
                    .for_each_window(&mut |wid| hash_window(&mut h, wid));
                ws.floating.len().hash(&mut h);
                for &wid in &ws.floating {
                    hash_window(&mut h, wid);
                }
            }
        }
        if self.wm.outputs.len() > 1 {
            let mut other_xor = 0u64;
            let mut other_sum = 0u64;
            for (&other_id, other_out) in &self.wm.outputs {
                if other_id == output_id {
                    continue;
                }
                let mut oh = DefaultHasher::new();
                other_id.0.hash(&mut oh);
                for &ws_id in &other_out.workspaces {
                    ws_id.0.hash(&mut oh);
                    if let Some(ws) = self.wm.workspaces.get(&ws_id) {
                        ws.name.hash(&mut oh);
                        ws.layout
                            .for_each_window(&mut |wid| hash_window(&mut oh, wid));
                        for &wid in &ws.floating {
                            hash_window(&mut oh, wid);
                        }
                    }
                }
                let digest = oh.finish();
                other_xor ^= digest;
                other_sum = other_sum.wrapping_add(digest);
            }
            other_xor.hash(&mut h);
            other_sum.hash(&mut h);
        }

        self.dock.collapsed_machines().len().hash(&mut h);
        for host in self.dock.collapsed_machines() {
            host.hash(&mut h);
        }
        self.terms.hash_dock_state(&mut h);
        let snap = self.terms.snapshot();
        (snap as *const term_session::Snapshot as usize).hash(&mut h);
        snap.namespaces.len().hash(&mut h);

        let notice_sig = self.status_bar_notice().map(|(label, color)| {
            (
                label,
                [
                    color[0].to_bits(),
                    color[1].to_bits(),
                    color[2].to_bits(),
                    color[3].to_bits(),
                ],
            )
        });

        DockCacheKey {
            rect_bits: [rect.width.to_bits(), rect.height.to_bits()],
            collapsed: dock_cfg.collapsed,
            side: dock_cfg.side,
            minimap_visible: dock_cfg.minimap_visible,
            show_hidden_terminals: dock_cfg.show_hidden_terminals,
            group_sort: dock_cfg.group_sort,
            active_tab: self.dock.active_tab(),
            moving: self.dock.is_moving(),
            resizing: self.dock.is_resizing(),
            surface_scroll_bits: self.dock.surface_scroll_px().to_bits(),
            hidden_scroll_bits: self.dock.hidden_scroll_px().to_bits(),
            app_scroll_bits: self.dock.app_scroll_px().to_bits(),
            settings_open: self.settings.is_open(),
            overview: out.overview,
            fit_all_overview: out.overview && out.overview_fit_all,
            projection: self.wm.projection,
            focused_window: self.wm.seat.keyboard_focus,
            terms_snapshot_ver: snap.version,
            fleet_gen: self.fleet.generation(),
            fleet_enabled: self.fleet.is_enabled(),
            config_gen: self.config_gen,
            plugin_gen: self.ui_plugins.plugin_gen(),
            notice_sig,
            wm_and_dock_sig: h.finish(),
        }
    }

    fn compute_minimap_cache_key(&self, out: &glyph_wm::Output, rect: Rect2D) -> MinimapCacheKey {
        use std::hash::{DefaultHasher, Hash, Hasher};

        let view_width = self.wm.layout_area(out.id).width.max(1.0);
        let mut h = DefaultHasher::new();
        out.workspaces.len().hash(&mut h);
        for &ws_id in &out.workspaces {
            ws_id.0.hash(&mut h);
            if let Some(ws) = self.wm.workspaces.get(&ws_id) {
                ws.name.hash(&mut h);
                (ws_id == out.active_workspace).hash(&mut h);
                ws.view_offset.to_bits().hash(&mut h);
                let hash_win = |h: &mut DefaultHasher, wid: WindowId| {
                    wid.0.hash(h);
                    if let Some(w) = self.wm.windows.get(&wid) {
                        w.local_rect.x.to_bits().hash(h);
                        w.local_rect.y.to_bits().hash(h);
                        w.local_rect.width.to_bits().hash(h);
                        w.local_rect.height.to_bits().hash(h);
                        w.flags.focused.hash(h);
                        w.flags.urgent.hash(h);
                    }
                };
                ws.layout.for_each_window(&mut |wid| hash_win(&mut h, wid));
                ws.floating.len().hash(&mut h);
                for &wid in &ws.floating {
                    hash_win(&mut h, wid);
                }
            }
        }
        MinimapCacheKey {
            rect_bits: [rect.width.to_bits(), rect.height.to_bits()],
            view_width_bits: view_width.to_bits(),
            config_gen: self.config_gen,
            plugin_gen: self.ui_plugins.plugin_gen(),
            wm_sig: h.finish(),
        }
    }

    #[cfg(test)]
    fn dock_sidebar_model(
        &self,
        out: &glyph_wm::Output,
        output_id: OutputId,
        dock_cfg: &crate::dock::DockConfig,
    ) -> DockSidebarModel {
        let fleet_view = self.fleet.view();
        self.dock_sidebar_model_with_fleet(out, output_id, dock_cfg, &fleet_view)
    }

    fn dock_sidebar_model_with_fleet(
        &self,
        out: &glyph_wm::Output,
        output_id: OutputId,
        dock_cfg: &crate::dock::DockConfig,
        fleet: &crate::fleet_bridge::FleetView,
    ) -> DockSidebarModel {
        let focused_title = self
            .wm
            .seat
            .keyboard_focus
            .and_then(|wid| self.wm.windows.get(&wid))
            .map_or_else(|| "No window".to_owned(), |w| w.title.clone());
        let projection_label = match self.wm.projection {
            CameraProjection::Ortho => "Ortho 2D".to_owned(),
            CameraProjection::Perspective => "3D Stage".to_owned(),
        };
        let workspaces_summary: Vec<(u64, String, bool, bool)> = out
            .workspaces
            .iter()
            .filter_map(|ws_id| {
                let ws = self.wm.workspaces.get(ws_id)?;
                let mut urgent = false;
                ws.layout.for_each_window(&mut |wid| {
                    if !urgent && self.wm.windows.get(&wid).is_some_and(|w| w.flags.urgent) {
                        urgent = true;
                    }
                });
                if !urgent {
                    urgent = ws
                        .floating
                        .iter()
                        .any(|wid| self.wm.windows.get(wid).is_some_and(|w| w.flags.urgent));
                }
                Some((
                    ws.id.0,
                    ws.name.clone(),
                    *ws_id == out.active_workspace,
                    urgent,
                ))
            })
            .collect();

        let active_tab = self.dock.active_tab();
        let (surfaces, hidden_terminals, hidden_terminal_count) =
            if active_tab == DockTab::Workspace {
                let now = Instant::now();
                let describe_window = |win: &glyph_wm::Window| {
                    let provider = self.providers.get(&win.surface);
                    let kind = provider_kind_badge(provider, &win.app_id);
                    let badge = local_terminal_badge_with_view(fleet, provider, &win.title);
                    (kind, badge)
                };
                let surfaces = collect_dock_surfaces(&self.wm, output_id, describe_window);
                // Terminals are listed, open or not, in their group below, with their windows.
                let (mut terminal_windows, mut surfaces): (Vec<_>, Vec<_>) = surfaces
                    .into_iter()
                    .partition(|e| matches!(e.kind_badge.as_str(), "TERM" | "RMT"));
                // `GROUPS` spans all outputs, so include open terminal windows hosted on other
                // outputs too; otherwise their row on this dock would fall back to the
                // hidden-terminal kill `×`.
                for &other_out in self.wm.outputs.keys() {
                    if other_out == output_id {
                        continue;
                    }
                    for entry in collect_dock_surfaces(&self.wm, other_out, describe_window) {
                        if matches!(entry.kind_badge.as_str(), "TERM" | "RMT") {
                            terminal_windows.push(entry);
                        }
                    }
                }
                for entry in &mut surfaces {
                    entry.kill_armed_progress = self
                        .kill_arm
                        .window_progress(WindowId(entry.window_id), now);
                }
                let (hidden_terminals, hidden_terminal_count) = self
                    .build_dock_group_entries_with_fleet(now, &terminal_windows, dock_cfg, fleet);
                (surfaces, hidden_terminals, hidden_terminal_count)
            } else {
                (Vec::new(), Vec::new(), 0)
            };

        let (live_summary, live_apps) =
            if active_tab == DockTab::Workspace && self.live.loaded_count() == 0 {
                (
                    DockLiveSummary {
                        live_runtime: crate::live::runtime::LiveRuntime::is_available(),
                        running_count: 0,
                        total_count: 0,
                        world_owner: None,
                        arrange_owner: None,
                        boot_errors: Vec::new(),
                    },
                    Vec::new(),
                )
            } else {
                let live_infos = self.live.list();
                let running_count = live_infos
                    .iter()
                    .filter(|m| m.enabled && !m.faulted)
                    .count();
                let live_summary = DockLiveSummary {
                    live_runtime: crate::live::runtime::LiveRuntime::is_available(),
                    running_count,
                    total_count: live_infos.len(),
                    world_owner: self.live.owner_of(HookKind::World),
                    arrange_owner: self.live.owner_of(HookKind::Arrange),
                    boot_errors: if active_tab == DockTab::Apps {
                        self.live.boot_errors()
                    } else {
                        Vec::new()
                    },
                };
                let live_apps = if active_tab == DockTab::Apps {
                    let store = self.live_store.as_ref();
                    live_infos
                        .into_iter()
                        .map(|info| {
                            let kept = store.is_some_and(|s| s.is_kept(&info.name));
                            let kept_current = kept
                                && store.and_then(|s| s.read(&info.name).ok()).as_deref()
                                    == self.live.source_of(&info.name);
                            DockLiveAppEntry {
                                name: info.name,
                                enabled: info.enabled,
                                faulted: info.faulted,
                                kept,
                                kept_current,
                                hooks: info.hooks,
                                muted_hooks: info.muted_hooks,
                                world_owner: info.world_owner,
                                arrange_owner: info.arrange_owner,
                                fuel: info.last_fuel,
                                alloc_bytes: info.last_alloc_bytes,
                                last_error: info.last_error,
                            }
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                (live_summary, live_apps)
            };

        DockSidebarModel {
            side: dock_cfg.side,
            output_name: out.name.clone(),
            workspaces: workspaces_summary,
            focused_title,
            projection_label,
            overview: out.overview,
            fit_all_overview: out.overview && out.overview_fit_all,
            minimap_visible: dock_cfg.minimap_visible,
            settings_open: self.settings.is_open(),
            window_count: self.wm.windows.len(),
            notice: self.status_bar_notice(),
            surfaces,
            surface_scroll_px: self.dock.surface_scroll_px(),
            hidden_terminals,
            hidden_scroll_px: self.dock.hidden_scroll_px(),
            show_hidden_terminals: dock_cfg.show_hidden_terminals,
            hidden_terminal_count,
            group_sort_label: dock_cfg.group_sort.label().to_owned(),
            traffic_light_inset: if cfg!(target_os = "macos")
                && dock_cfg.side == glyph_ui::DockSide::Left
            {
                MACOS_TRAFFIC_LIGHT_INSET_PX
            } else {
                0.0
            },
            moving: self.dock.is_moving(),
            resizing: self.dock.is_resizing(),
            active_tab,
            live_summary,
            live_apps,
            live_app_scroll_px: self.dock.app_scroll_px(),
            fleet_enabled: self.fleet.is_enabled(),
        }
    }

    pub(super) fn minimap_model(&self, out: &glyph_wm::Output) -> MinimapModel {
        let view_width = self.wm.layout_area(out.id).width.max(1.0);
        let workspaces: Vec<MinimapWorkspace> = out
            .workspaces
            .iter()
            .filter_map(|ws_id| {
                let ws = self.wm.workspaces.get(ws_id)?;
                let mut windows = Vec::new();
                let mut push_win = |wid: WindowId| {
                    if let Some(w) = self.wm.windows.get(&wid) {
                        windows.push(MinimapWindow {
                            window_id: wid.0,
                            rect: [
                                w.local_rect.x,
                                w.local_rect.y,
                                w.local_rect.width,
                                w.local_rect.height,
                            ],
                            focused: w.flags.focused,
                            urgent: w.flags.urgent,
                        });
                    }
                };
                ws.layout.for_each_window(&mut push_win);
                for &wid in &ws.floating {
                    push_win(wid);
                }
                Some(MinimapWorkspace {
                    workspace_id: ws.id.0,
                    name: ws.name.clone(),
                    active: *ws_id == out.active_workspace,
                    view_offset: ws.view_offset,
                    view_width,
                    windows,
                })
            })
            .collect();
        MinimapModel { workspaces }
    }

    /// Top-of-stack overlays on the active output:
    /// PerfHud -> live UiTemplates -> floating Settings -> floating Guide -> floating File Viewer
    /// -> Command Palette -> context menu (topmost).
    fn push_overlays(
        &mut self,
        output_id: OutputId,
        logical_size: (f32, f32),
        frame_snapshot: Option<Arc<HostSnapshot>>,
        built: &mut Vec<(LayerSurfaceId, Rect2D, Arc<UiDrawList>)>,
    ) {
        let active_output = self.active_overlay_output();

        // Native `glyph-ui` PerfHud card (`Mod+F1` / `SetDebugOverlay { perf_hud: true }`).
        if self.debug_overlay.perf_hud && active_output == Some(output_id) {
            let inputs = self.build_inspect_inputs_readonly();
            let telemetry = self.build_inspect_telemetry();
            let perf_model = self.metrics.build_perf_hud_model(&inputs, &telemetry);
            let dl = Arc::new(self.ui_plugins.build_perf_hud(
                &perf_model,
                logical_size,
                &self.live_config.theme,
            ));
            if let Some(out) = self.outputs.get_mut(&output_id) {
                out.perf_hud = Some(Arc::clone(&dl));
            }
            built.push((
                self.perf_hud_layer,
                Rect2D::new(0.0, 0.0, logical_size.0, logical_size.1),
                dl,
            ));
        } else {
            if let Some(out) = self.outputs.get_mut(&output_id) {
                out.perf_hud = None;
            }
        }

        // Live declarative `UiTemplate` overlay cards (Tier 3a).
        let cards = self.render_live_templates(logical_size, active_output == Some(output_id));
        built.extend(
            cards
                .iter()
                .map(|c| (c.layer_id, c.rect, Arc::clone(&c.draw_list))),
        );
        if let Some(out) = self.outputs.get_mut(&output_id) {
            out.template_cards = cards;
        }

        // Sandboxed Relax live resident HUD cards (`glyph-live-api`, Phase 3c).
        let live_cards =
            self.render_live_hud_cards(active_output == Some(output_id), frame_snapshot);
        built.extend(
            live_cards
                .iter()
                .map(|c| (c.layer_id, c.rect, Arc::clone(&c.draw_list))),
        );
        if let Some(out) = self.outputs.get_mut(&output_id) {
            out.live_hud_cards = live_cards;
        }

        // Native floating two-pane Stage Settings window (`Mod+,`).
        if self.settings.is_open() && active_output == Some(output_id) {
            let (rect, dl) = self.settings.build_draw_list(
                logical_size,
                &self.live_config,
                &self.keybinds,
                &self.live_config.theme,
                self.config_path.as_deref(),
            );
            built.push((self.settings_layer, rect, Arc::new(dl)));
        }

        let font_aspect = self
            .compositor
            .as_ref()
            .and_then(|c| c.font())
            .map(|f| f.aspect);

        // Native floating Stage User Guide window (Command Palette: "Open User Guide").
        if self.guide.is_open() && active_output == Some(output_id) {
            if let Some(aspect) = font_aspect {
                self.guide.set_char_aspect(aspect);
            }
            let (rect, dl) = self
                .guide
                .build_draw_list(logical_size, &self.live_config.theme);
            built.push((self.guide_layer, rect, Arc::new(dl)));
        }

        // Native floating File / Markdown Viewer modal (`Ctrl`/`Cmd+Click` or `stagectl viewer`).
        if self.viewer.is_open() && active_output == Some(output_id) {
            if let Some(aspect) = font_aspect {
                self.viewer.set_char_aspect(aspect);
            }
            let (rect, dl) = self
                .viewer
                .build_draw_list(logical_size, &self.live_config.theme);
            built.push((self.viewer_layer, rect, Arc::new(dl)));
        }

        // Native Fleet Spawn Modal (`+Agent` / Command Palette: "Spawn Agent…").
        if self.spawn_modal.is_open() && active_output == Some(output_id) {
            let roster = self.fleet.roster();
            let (rect, dl) =
                self.spawn_modal
                    .build_draw_list(logical_size, &self.live_config.theme, &roster);
            built.push((self.spawn_modal_layer, rect, Arc::new(dl)));
        }

        // Command palette: topmost full-viewport modal overlay (soft scrim + top-anchored card).
        if self.palette.is_open() && active_output == Some(output_id) {
            let card_size = (
                self.live_config.palette.width,
                self.live_config.palette.height,
            );
            self.palette
                .sync_layout(logical_size, card_size, &self.live_config.theme);
            let model = self.palette.model();
            let dl = self
                .ui_plugins
                .build_palette(&model, logical_size, &self.live_config.theme);
            built.push((
                self.palette_layer,
                Rect2D::new(0.0, 0.0, logical_size.0, logical_size.1),
                Arc::new(dl),
            ));
        }

        // The right-click menu: at the pointer, on the output it was opened on.
        if let Some((lid, rect, dl)) = self.context_menu_overlay(output_id, logical_size) {
            built.push((lid, rect, Arc::new(dl)));
        }
    }

    pub(super) fn active_overlay_output(&self) -> Option<OutputId> {
        self.wm
            .seat
            .active_output
            .or_else(|| self.screens.output_ids().first().copied())
    }

    /// High-tag base (`"LIVE"`) keeping guest HUD layers disjoint from WM & modal IDs.
    pub(super) const LIVE_HUD_LAYER_BASE: u64 = 0x4C49_5645_0000_0000;

    /// Whether `layer_id` belongs to a sandboxed live guest HUD card (excluded from WM hit
    /// regions so guest hit IDs cannot reach `parse_hud_hit_action`).
    pub(super) const fn is_live_hud_layer(layer_id: LayerSurfaceId) -> bool {
        (layer_id.0 & 0xFFFF_FFFF_0000_0000) == Self::LIVE_HUD_LAYER_BASE
    }

    /// Build an immutable [`HostSnapshot`] capturing Stage WM state, the resident process table,
    /// `g3d-termd` groups & terminals, `fleet` agents, and 3D world telemetry.
    pub(super) fn build_live_snapshot(
        &self,
        output_id: Option<OutputId>,
        dt_s: f32,
    ) -> Arc<HostSnapshot> {
        let target_out = output_id
            .or_else(|| self.active_overlay_output())
            .or_else(|| self.wm.outputs.keys().next().copied());
        let windows = target_out
            .map(|out_id| self.collect_window_pose_infos(out_id))
            .unwrap_or_default();
        self.build_live_snapshot_inner(target_out, dt_s, windows)
    }

    /// Build a Phase 3 [`HostSnapshot`] directly from the output's prepared baseline windows so
    /// `arrange`, `world`, and `hud` all share one coherent post-effect snapshot.
    pub(super) fn build_live_snapshot_for_frame(
        &self,
        output_id: OutputId,
        dt_s: f32,
        prepared: &[PreparedWindow],
    ) -> Arc<HostSnapshot> {
        let windows = prepared
            .iter()
            .map(|pw| {
                let app_id = self
                    .wm
                    .windows
                    .get(&pw.id)
                    .map_or("", |w| w.app_id.as_str());
                WindowPoseInfo {
                    window_id: pw.id.0,
                    translation: pw.transform.translation.to_array(),
                    size: [pw.bounds.width, pw.bounds.height],
                    depth: pw.bounds.depth,
                    focused: pw.focused,
                    urgent: pw.urgent,
                    title: Text64::from_str_trunc(&pw.label),
                    app_id: Text64::from_str_trunc(app_id),
                }
            })
            .collect();
        self.build_live_snapshot_inner(Some(output_id), dt_s, windows)
    }

    fn collect_window_pose_infos(&self, output_id: OutputId) -> Vec<WindowPoseInfo> {
        let Some(out) = self.wm.outputs.get(&output_id) else {
            return Vec::new();
        };
        let single = [out.active_workspace];
        let ws_slice: &[WorkspaceId] =
            if out.overview || self.wm.projection == CameraProjection::Perspective {
                out.workspaces.as_slice()
            } else {
                &single
            };
        let mut windows = Vec::new();
        let mut push_win = |win_id: WindowId| {
            let Some(win) = self.wm.windows.get(&win_id) else {
                return;
            };
            if !win.visible {
                return;
            }
            let anim = self.animator.visual_window(win);
            windows.push(WindowPoseInfo {
                window_id: win.id.0,
                translation: anim.transform.translation.to_array(),
                size: [anim.bounds.width, anim.bounds.height],
                depth: anim.bounds.depth,
                focused: win.flags.focused,
                urgent: win.flags.urgent,
                title: Text64::from_str_trunc(&win.title),
                app_id: Text64::from_str_trunc(&win.app_id),
            });
        };
        for &ws_id in ws_slice {
            let Some(ws) = self.wm.workspaces.get(&ws_id) else {
                continue;
            };
            ws.layout.for_each_window(&mut push_win);
            for &win_id in &ws.floating {
                push_win(win_id);
            }
        }
        windows
    }

    fn build_live_snapshot_inner(
        &self,
        output_id: Option<OutputId>,
        dt_s: f32,
        windows: Vec<WindowPoseInfo>,
    ) -> Arc<HostSnapshot> {
        let now = Instant::now();
        let viewport = output_id
            .and_then(|id| self.wm.outputs.get(&id))
            .map_or([1600.0, 1000.0], |o| [o.logical_size.0, o.logical_size.1]);
        let focused_window = self.wm.seat.keyboard_focus.map_or(0, |w| w.0);

        // Host-OS `termd` capability snapshot (live namespaces + immediately opened unborn windows).
        let local_group_str = terminals::group_key(&self.terms.local);
        let mut group_set = std::collections::BTreeSet::new();
        group_set.insert(local_group_str.clone());
        let mut open_terms: HashMap<(String, String), (u64, String, bool)> = HashMap::new();
        for (&sid, provider) in &self.providers {
            if let HostProvider::Terminal(term) = provider {
                let gkey = terminals::group_key(term.target());
                group_set.insert(gkey.clone());
                let win_id = self.wm.surface_window.get(&sid).map_or(0, |w| w.0);
                let title = self
                    .wm
                    .surface_window
                    .get(&sid)
                    .and_then(|w| self.wm.windows.get(w))
                    .map_or_else(|| term.id().to_owned(), |w| w.title.clone());
                let is_focused = win_id != 0 && win_id == focused_window;
                open_terms.insert((gkey, term.id().to_owned()), (win_id, title, is_focused));
            }
        }

        let mut terminals_out: Vec<TerminalSummary> = Vec::new();
        let mut seen_terms: HashSet<(String, String)> = HashSet::new();
        for (target, ns_state) in &self.terms.snapshot().namespaces {
            let gkey = terminals::group_key(target);
            group_set.insert(gkey.clone());
            let is_local = *target == self.terms.local;
            if let NsState::Live(infos) = ns_state {
                for info in infos {
                    let key = (gkey.clone(), info.id.clone());
                    seen_terms.insert(key.clone());
                    let (window_id, open, focused) = match open_terms.get(&key) {
                        Some(&(wid, _, foc)) => (wid, wid != 0, foc),
                        None => (0, false, false),
                    };
                    terminals_out.push(TerminalSummary {
                        group: Text64::from_str_trunc(&gkey),
                        termd_id: Text64::from_str_trunc(&info.id),
                        label: Text64::from_str_trunc(&info.label),
                        title: Text64::from_str_trunc(&info.title),
                        cwd: Text128::from_str_trunc(&info.cwd),
                        window_id,
                        open,
                        focused,
                        local: is_local,
                    });
                }
            }
        }
        // Include newly spawned open terminals immediately (0-frame visibility before termd lists).
        for ((gkey, tid), (window_id, title, focused)) in open_terms {
            if seen_terms.contains(&(gkey.clone(), tid.clone())) {
                continue;
            }
            let is_local = gkey == local_group_str;
            terminals_out.push(TerminalSummary {
                group: Text64::from_str_trunc(&gkey),
                termd_id: Text64::from_str_trunc(&tid),
                label: Text64::EMPTY,
                title: Text64::from_str_trunc(&title),
                cwd: Text128::EMPTY,
                window_id,
                open: window_id != 0,
                focused,
                local: is_local,
            });
        }
        terminals_out.sort_by(|a, b| {
            b.local
                .cmp(&a.local)
                .then_with(|| a.group.as_str().cmp(b.group.as_str()))
                .then_with(|| a.termd_id.as_str().cmp(b.termd_id.as_str()))
        });
        let terminal_groups: Vec<Text64> = group_set
            .into_iter()
            .map(|g| Text64::from_str_trunc(&g))
            .collect();

        // Host-OS `fleet` capability snapshot (single lock acquisition via FleetView).
        let fleet_enabled = self.fleet.is_enabled();
        let fleet_view = self.fleet.view();
        let fleet_connected = fleet_enabled && fleet_view.is_connected();
        let local_host_opt = fleet_view.local_host();
        let fleet_agents: Vec<FleetAgentSummary> = fleet_view
            .agents()
            .iter()
            .map(|a| {
                let is_local = local_host_opt
                    .filter(|h| !h.is_empty())
                    .is_none_or(|lh| a.host.is_empty() || a.host == lh);
                FleetAgentSummary {
                    name: Text64::from_str_trunc(&a.name),
                    host: Text64::from_str_trunc(&a.host),
                    status: Text64::from_str_trunc(a.status.as_str()),
                    backend: Text64::from_str_trunc(&a.backend),
                    session: Text64::from_str_trunc(&a.session),
                    local: is_local,
                }
            })
            .collect();

        let plugin_count = u32::try_from(self.live.loaded_count()).unwrap_or(u32::MAX);
        let plugin_rev = self.live.guest_code_revision();

        Arc::new(HostSnapshot {
            viewport,
            time_s: self.start_time.elapsed().as_secs_f32(),
            dt_s,
            fps: self.metrics.fps_at(now) as f32,
            frame_ms: self.metrics.render_stats().p50_ms as f32,
            perspective: self.wm.projection == CameraProjection::Perspective,
            dock_collapsed: self.dock.config().collapsed,
            focused_window,
            windows,
            programs: self.live.program_summaries(),
            local_terminal_group: Text64::from_str_trunc(&local_group_str),
            terminal_groups,
            terminals: terminals_out,
            fleet_enabled,
            fleet_connected,
            fleet_local_host: local_host_opt.map_or(Text64::EMPTY, Text64::from_str_trunc),
            fleet_agents,
            world_stats: self.world_field.stats_snapshot(plugin_count, plugin_rev),
            world_input: self.world_field.peek_frame_input(),
        })
    }

    /// Queue any rare effects emitted during Phase 3 (`arrange`/`world`/`hud`) for safe Phase 2
    /// reconciliation on the next tick and schedule a redraw.
    pub(super) fn push_deferred_live_effects(&mut self, batch: Vec<(String, Vec<LiveEffect>)>) {
        if batch.is_empty() {
            return;
        }
        let existing: usize = self
            .deferred_live_effects
            .iter()
            .map(|(_, fx)| fx.len())
            .sum();
        let mut budget = MAX_LIVE_RECONCILE_EFFECTS.saturating_sub(existing);
        let mut added = false;
        for (sender, mut effects) in batch {
            if budget == 0 {
                break;
            }
            if effects.len() > budget {
                effects.truncate(budget);
            }
            if !effects.is_empty() {
                budget = budget.saturating_sub(effects.len());
                self.deferred_live_effects.push((sender, effects));
                added = true;
            }
        }
        if added {
            self.screens.mark_redraw_all();
        }
    }

    /// Phase 3c: render all enabled, hud-unmuted resident HUD cards for the active output.
    fn render_live_hud_cards(
        &mut self,
        on_active_output: bool,
        frame_snapshot: Option<Arc<HostSnapshot>>,
    ) -> Vec<output::RenderedLiveHudCard> {
        if !cfg!(relax) || !on_active_output || !self.live.has_renderable_hud() {
            self.live_hud_wants_tick = false;
            return Vec::new();
        }
        let Some(frame_snapshot) = frame_snapshot else {
            self.live_hud_wants_tick = false;
            return Vec::new();
        };
        let pass = self.live.run_huds(frame_snapshot);
        self.push_deferred_live_effects(pass.deferred_effects);
        self.live_hud_wants_tick = pass.wants_tick;
        pass.cards
            .into_iter()
            .enumerate()
            .filter_map(|(idx, card)| {
                let (w, h) = card.draw_list.size;
                let has_content = !card.draw_list.rects.is_empty()
                    || !card.draw_list.texts.is_empty()
                    || !card.draw_list.hit_boxes.is_empty();
                if !has_content || w <= 0.0 || h <= 0.0 {
                    return None;
                }
                Some(output::RenderedLiveHudCard {
                    name: card.name,
                    layer_id: LayerSurfaceId(Self::LIVE_HUD_LAYER_BASE | (idx as u64 + 1)),
                    rect: Rect2D::new(card.origin[0], card.origin[1], w, h),
                    draw_list: Arc::new(card.draw_list),
                })
            })
            .collect()
    }

    /// Topmost live guest HUD card under `pt` on `output_id`: `(module_name, hit_id)` (where
    /// `hit_id` is empty when clicking the card body outside a named button).
    pub(super) fn live_hud_hit(&self, output_id: OutputId, pt: Vec2) -> Option<(String, String)> {
        self.outputs
            .get(&output_id)?
            .live_hud_cards
            .iter()
            .rev()
            .find_map(|card| {
                let lx = pt.x - card.rect.x;
                let ly = pt.y - card.rect.y;
                if lx < 0.0 || ly < 0.0 || lx > card.rect.width || ly > card.rect.height {
                    return None;
                }
                let hit_id = card.draw_list.hit_test(lx, ly).unwrap_or_default();
                Some((card.name.clone(), hit_id.to_owned()))
            })
    }

    /// Handle a left-press on a live resident HUD card: Phase 1 `on_event(EVENT_HIT)` ->
    /// Phase 2 immediate `reconcile_live_effects` (0-frame intra-frame latency!).
    pub(super) fn press_live_hud(&mut self, mod_name: &str, hit_id: &str) {
        self.live_pointer_captured = true;
        if hit_id.is_empty() {
            return;
        }
        let snap = self.build_live_snapshot(None, 0.0);
        match self
            .live
            .dispatch_event(mod_name, EVENT_HIT, "host", "hit", hit_id, snap)
        {
            Ok((effects, _reply)) => {
                self.reconcile_live_effects(vec![(mod_name.to_owned(), effects)]);
                self.screens.mark_redraw_all();
            }
            Err(err) => {
                let _ = self.flush_live_fault_events();
                log::warn!("glyph-host: live program '{mod_name}' hit '{hit_id}' failed: {err}");
            }
        }
    }

    /// Test convenience: apply a flat list of [`LiveEffect`]s through Phase 2 reconciliation.
    #[cfg(test)]
    pub(super) fn apply_live_effects(&mut self, effects: Vec<LiveEffect>) -> ReconcileSummary {
        self.reconcile_live_effects(vec![("host".to_owned(), effects)])
    }

    /// Phase 2: Immediate bounded micro-drain reconciler (cap = [`MAX_LIVE_RECONCILE_PASSES`]).
    ///
    /// Applies WM, process-table, `termd`, and `fleet` syscalls immediately and delivers
    /// 0-frame in-memory `SendMessage` IPC to peer resident programs within the exact same
    /// tick/frame, re-snapshotting once before each IPC delivery pass so recipients see
    /// post-effect truth immediately.
    pub(super) fn reconcile_live_effects(
        &mut self,
        initial: Vec<(String, Vec<LiveEffect>)>,
    ) -> ReconcileSummary {
        let mut summary = ReconcileSummary::default();
        let mut spawned_terminals = 0usize;
        let mut spawned_agents = 0usize;
        let mut batch: Vec<(String, Vec<LiveEffect>)> = initial
            .into_iter()
            .filter(|(_, fx)| !fx.is_empty())
            .collect();

        while !batch.is_empty() {
            summary.passes += 1;
            let mut pending_ipc: Vec<(String, String, String, String)> = Vec::new();
            let mut projection_changed = false;

            for (sender, effects) in batch.drain(..) {
                for effect in effects {
                    if summary.applied_effects >= MAX_LIVE_RECONCILE_EFFECTS {
                        summary.capped = true;
                        break;
                    }
                    summary.applied_effects += 1;
                    match effect {
                        LiveEffect::Notice { label, color } => {
                            self.record_diagnostic_notice(
                                "info",
                                "live",
                                &label,
                                label.clone(),
                                color,
                            );
                            summary.need_redraw = true;
                        }
                        LiveEffect::Reply(text) => {
                            summary.last_reply = Some(text);
                        }
                        LiveEffect::Redraw => {
                            summary.need_redraw = true;
                        }
                        LiveEffect::TogglePerspective => {
                            self.wm.dispatch(WmAction::ToggleProjection);
                            self.drain_wm_effects();
                            projection_changed = true;
                            summary.need_redraw = true;
                        }
                        LiveEffect::FocusWindow(id) => {
                            if self.wm.windows.contains_key(&WindowId(id)) {
                                self.world_field.set_focused(false);
                                self.wm.dispatch(WmAction::FocusWindow(WindowId(id)));
                                self.drain_wm_effects();
                                summary.need_redraw = true;
                            }
                        }
                        LiveEffect::FocusWorld(focused) => {
                            self.world_field.set_focused(focused);
                            summary.need_redraw = true;
                        }
                        LiveEffect::ToggleDock => {
                            self.dock.toggle_collapsed();
                            self.commit_dock_config();
                            self.drain_wm_effects();
                            summary.need_redraw = true;
                        }
                        LiveEffect::SetProgramEnabled { name, enabled } => {
                            if validate_live_name(&name).is_ok() {
                                match self.live.set_enabled(&name, enabled) {
                                    Ok(info) => {
                                        self.persist_live_program_state(&name);
                                        if !self.live.has_active_hook(HookKind::World) {
                                            self.world_field.clear_active();
                                        }
                                        if let Some(srv) = self.control_server.as_ref() {
                                            srv.broadcast_event(&WmEvent::LiveChanged {
                                                name: info.name,
                                                what: if enabled { "enabled" } else { "disabled" }
                                                    .to_owned(),
                                                gen: info.gen,
                                                error: None,
                                            });
                                        }
                                        summary.need_redraw = true;
                                    }
                                    Err(err) => {
                                        log::debug!(
                                            "glyph-host live: SetProgramEnabled({name}, {enabled}) ignored: {err}"
                                        );
                                    }
                                }
                            }
                        }
                        LiveEffect::SetHookMuted { name, hook, muted } => {
                            if validate_live_name(&name).is_ok() {
                                match self.live.set_hook_muted(&name, hook, muted) {
                                    Ok(info) => {
                                        self.persist_live_program_state(&name);
                                        if !self.live.has_active_hook(HookKind::World) {
                                            self.world_field.clear_active();
                                        }
                                        if let Some(srv) = self.control_server.as_ref() {
                                            srv.broadcast_event(&WmEvent::LiveChanged {
                                                name: info.name,
                                                what: if muted {
                                                    "hook_muted"
                                                } else {
                                                    "hook_unmuted"
                                                }
                                                .to_owned(),
                                                gen: info.gen,
                                                error: None,
                                            });
                                        }
                                        summary.need_redraw = true;
                                    }
                                    Err(err) => {
                                        log::debug!(
                                            "glyph-host live: SetHookMuted({name}, {:?}, {muted}) ignored: {err}",
                                            hook
                                        );
                                    }
                                }
                            }
                        }
                        LiveEffect::SendMessage {
                            target,
                            topic,
                            payload,
                        } => {
                            if validate_live_name(&target).is_ok() {
                                pending_ipc.push((sender.clone(), target, topic, payload));
                            }
                        }
                        LiveEffect::SpawnTerminal { title, cwd, group } => {
                            if spawned_terminals >= MAX_SPAWN_TERMINALS_PER_RECONCILE {
                                let msg = format!(
                                    "spawn_terminal cap ({MAX_SPAWN_TERMINALS_PER_RECONCILE}) reached"
                                );
                                self.record_diagnostic_notice(
                                    "warn",
                                    "live",
                                    &msg,
                                    msg.clone(),
                                    NOTICE_ACTION_WARN_COLOR,
                                );
                            } else {
                                spawned_terminals += 1;
                                self.apply_live_spawn_terminal(title, cwd, group);
                                self.drain_wm_effects();
                            }
                            summary.need_redraw = true;
                        }
                        LiveEffect::SetTerminalLabel {
                            group,
                            termd_id,
                            label,
                        } => {
                            self.apply_live_set_terminal_label(&group, &termd_id, &label);
                            summary.need_redraw = true;
                        }
                        LiveEffect::FocusTerminal { group, termd_id } => {
                            self.apply_live_focus_terminal(&group, &termd_id);
                            self.drain_wm_effects();
                            summary.need_redraw = true;
                        }
                        LiveEffect::SpawnAgent {
                            name,
                            backend,
                            model,
                            cwd,
                        } => {
                            if spawned_agents >= MAX_SPAWN_AGENTS_PER_RECONCILE {
                                let msg = format!(
                                    "spawn_agent cap ({MAX_SPAWN_AGENTS_PER_RECONCILE}) reached"
                                );
                                self.record_diagnostic_notice(
                                    "warn",
                                    "live",
                                    &msg,
                                    msg.clone(),
                                    NOTICE_ACTION_WARN_COLOR,
                                );
                            } else {
                                spawned_agents += 1;
                                self.apply_live_spawn_agent(
                                    &name,
                                    backend.as_deref(),
                                    model.as_deref(),
                                    cwd.as_deref(),
                                );
                            }
                            summary.need_redraw = true;
                        }
                    }
                }
                if summary.capped {
                    break;
                }
            }

            if projection_changed {
                self.sync_cameras_all();
            }

            if pending_ipc.is_empty() || summary.capped {
                break;
            }

            if summary.passes >= MAX_LIVE_RECONCILE_PASSES {
                summary.capped = true;
                log::warn!(
                    "glyph-host live: Phase 2 IPC micro-drain hit cap of {MAX_LIVE_RECONCILE_PASSES} passes; dropping {} remaining message(s)",
                    pending_ipc.len()
                );
                break;
            }

            // Re-snapshot ONCE before delivering this pass's IPC messages so every recipient
            // immediately observes post-effect truth within the same frame!
            let ipc_snap = self.build_live_snapshot(None, 0.0);
            let mut next_batch: Vec<(String, Vec<LiveEffect>)> = Vec::new();
            for (sender, target, topic, payload) in pending_ipc {
                match self.live.dispatch_event(
                    &target,
                    EVENT_IPC,
                    &sender,
                    &topic,
                    &payload,
                    Arc::clone(&ipc_snap),
                ) {
                    Ok((target_effects, target_reply)) => {
                        summary.ipc_delivered += 1;
                        summary.need_redraw = true;
                        if let Some(r) = target_reply {
                            summary.last_reply = Some(r);
                        }
                        if !target_effects.is_empty() {
                            next_batch.push((target, target_effects));
                        }
                    }
                    Err(err) => {
                        log::debug!(
                            "glyph-host live: IPC {sender} -> {target} ({topic}) not delivered: {err}"
                        );
                    }
                }
            }
            batch = next_batch;
        }

        let _ = self.flush_live_fault_events();
        if summary.need_redraw {
            self.screens.mark_redraw_all();
        }
        summary
    }

    /// Resolves an already-known terminal group (`self.terms.local` or present in `terms.snapshot`).
    /// Never invents arbitrary `Target::Namespace(...)` daemons.
    fn resolve_existing_terminal_target(&self, group: &str) -> Result<Target, String> {
        let trimmed = group.trim();
        if trimmed.is_empty() || trimmed == terminals::group_key(&self.terms.local) {
            return Ok(self.terms.local.clone());
        }
        self.terms
            .group_target(trimmed)
            .ok_or_else(|| format!("unknown terminal group {trimmed:?}"))
    }

    /// Resolves a terminal group permitted for `LiveEffect::SpawnTerminal`: ONLY `self.terms.local`
    /// or an already-known *local* namespace (refuses remote SSH `BusStream` `ns@host` targets,
    /// foreign socket paths, and invented namespaces). Under `--stage-isolated`, restricts spawns
    /// strictly to `self.terms.local` so an isolated Stage never injects popup windows into
    /// another Stage's home namespace.
    fn resolve_spawn_terminal_target(&self, group: &str) -> Result<Target, String> {
        let target = self.resolve_existing_terminal_target(group)?;
        if target == self.terms.local {
            return Ok(target);
        }
        if self.opts.isolated {
            return Err(format!(
                "isolated Stage only spawns terminals in its own namespace '{}' (refused '{}')",
                terminals::group_key(&self.terms.local),
                terminals::group_key(&target)
            ));
        }
        if matches!(target, Target::Namespace(_) | Target::NamespaceIn { .. }) {
            Ok(target)
        } else {
            Err(format!(
                "remote or non-local terminal group '{}' is not permitted for spawn",
                terminals::group_key(&target)
            ))
        }
    }

    fn apply_live_spawn_terminal(
        &mut self,
        title: Option<String>,
        cwd: Option<String>,
        group: Option<String>,
    ) {
        let clean_title = title.and_then(|t| {
            let s: String = t.chars().filter(|c| !c.is_control()).take(128).collect();
            let s = s.trim().to_owned();
            (!s.is_empty()).then_some(s)
        });
        let resolved_cwd = match cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => match validate_safe_cwd(raw) {
                Ok(p) => Some(p.to_string_lossy().into_owned()),
                Err(err) => {
                    self.record_diagnostic_notice(
                        "warn",
                        "live",
                        format!("spawn cwd rejected: {err}"),
                        err,
                        NOTICE_ACTION_WARN_COLOR,
                    );
                    return;
                }
            },
            None => None,
        };
        let target = match group.as_deref() {
            Some(g) if !g.trim().is_empty() => match self.resolve_spawn_terminal_target(g) {
                Ok(t) => t,
                Err(err) => {
                    self.record_diagnostic_notice(
                        "warn",
                        "live",
                        format!("spawn group rejected: {err}"),
                        err,
                        NOTICE_ACTION_WARN_COLOR,
                    );
                    return;
                }
            },
            _ => self.terms.local.clone(),
        };
        match self.spawn_terminal_with_placement_in(
            clean_title.clone(),
            None,
            resolved_cwd,
            SplitPlacement::Default,
            target,
        ) {
            Ok((_win_id, sid)) => {
                if let Some(label) = clean_title {
                    let clean = term_session::sanitize_label(&label);
                    if !clean.is_empty() {
                        self.terms.pending_spawn_labels.insert(sid, clean);
                    }
                }
            }
            Err(err) => {
                log::warn!("glyph-host live: SpawnTerminal failed: {err}");
            }
        }
    }

    fn apply_live_set_terminal_label(&mut self, group: &str, termd_id: &str, label: &str) {
        let resolved = if termd_id.trim().is_empty() {
            self.wm
                .seat
                .keyboard_focus
                .and_then(|w| self.window_terminal(w))
                .ok_or_else(|| "no focused terminal to label".to_owned())
        } else {
            validate_termd_id(termd_id).and_then(|tid| {
                let target = self.resolve_existing_terminal_target(group)?;
                let exists = self.terminal_surface(&target, &tid).is_some()
                    || self.terms.terminals_of(&target).iter().any(|t| t.id == tid);
                if !exists {
                    return Err(format!(
                        "terminal '{tid}' not found in group '{}'",
                        terminals::group_key(&target)
                    ));
                }
                Ok((target, tid))
            })
        };
        let (target, id) = match resolved {
            Ok(pair) => pair,
            Err(err) => {
                self.record_diagnostic_notice(
                    "warn",
                    "live",
                    format!("label rejected: {err}"),
                    err,
                    NOTICE_ACTION_WARN_COLOR,
                );
                return;
            }
        };
        // If this terminal is still spawning in-flight, queue the label until `attach` completes
        // so `SetLabel` never races ahead of `Spawn` on a separate job thread.
        if let Some(sid) = self.terminal_surface(&target, &id) {
            let is_spawning = matches!(
                self.providers.get(&sid),
                Some(HostProvider::Terminal(t)) if !t.is_live() && t.spawn_options().is_some()
            );
            if is_spawning {
                let clean = term_session::sanitize_label(label);
                self.terms.pending_spawn_labels.insert(sid, clean.clone());
                if let Some(HostProvider::Terminal(t)) = self.providers.get_mut(&sid) {
                    if let Some(new_title) = t.set_label(&clean) {
                        if let Some(win) = self
                            .wm
                            .surface_window
                            .get(&sid)
                            .and_then(|w| self.wm.windows.get_mut(w))
                        {
                            win.title = new_title;
                        }
                    }
                }
                return;
            }
        }
        if let Err(err) = self.rename_terminal(&target, &id, label) {
            self.record_diagnostic_notice(
                "warn",
                "live",
                format!("label failed: {err}"),
                err,
                NOTICE_ACTION_WARN_COLOR,
            );
        }
    }

    fn apply_live_focus_terminal(&mut self, group: &str, termd_id: &str) {
        let tid = match validate_termd_id(termd_id) {
            Ok(t) => t,
            Err(err) => {
                self.record_diagnostic_notice(
                    "warn",
                    "live",
                    format!("focus terminal rejected: {err}"),
                    err,
                    NOTICE_ACTION_WARN_COLOR,
                );
                return;
            }
        };
        let target = match self.resolve_existing_terminal_target(group) {
            Ok(t) => t,
            Err(err) => {
                self.record_diagnostic_notice(
                    "warn",
                    "live",
                    format!("focus terminal rejected: {err}"),
                    err,
                    NOTICE_ACTION_WARN_COLOR,
                );
                return;
            }
        };
        if let Some(&win_id) = self
            .terminal_surface(&target, &tid)
            .and_then(|sid| self.wm.surface_window.get(&sid))
        {
            self.world_field.set_focused(false);
            self.focus_and_raise(win_id);
            return;
        }
        if !self.terms.terminals_of(&target).iter().any(|t| t.id == tid) {
            let err = format!(
                "terminal '{tid}' not found in group '{}'",
                terminals::group_key(&target)
            );
            self.record_diagnostic_notice(
                "warn",
                "live",
                format!("focus terminal rejected: {err}"),
                err,
                NOTICE_ACTION_WARN_COLOR,
            );
            return;
        }
        let key = format!("{}/{tid}", terminals::group_key(&target));
        self.attach_hidden_terminal(&key);
    }

    fn apply_live_spawn_agent(
        &mut self,
        name: &str,
        backend: Option<&str>,
        model: Option<&str>,
        cwd: Option<&str>,
    ) {
        let validated = match validate_spawn_agent_args(name, backend, model, cwd) {
            Ok(v) => v,
            Err(err) => {
                self.record_diagnostic_notice(
                    "warn",
                    "live",
                    format!("spawn_agent rejected: {err}"),
                    err,
                    NOTICE_ACTION_WARN_COLOR,
                );
                return;
            }
        };
        const MAX_IN_FLIGHT_LIVE_SPAWNS: usize = 2;
        let in_flight_guest = self
            .pending_agent_spawns
            .values()
            .filter(|p| p.is_live_guest)
            .count();
        if in_flight_guest >= MAX_IN_FLIGHT_LIVE_SPAWNS {
            let err = format!(
                "too many agent spawns in flight (cap {MAX_IN_FLIGHT_LIVE_SPAWNS}): skipped '{}'",
                validated.name
            );
            self.record_diagnostic_notice(
                "warn",
                "live",
                "spawn_agent in-flight cap",
                err,
                NOTICE_ACTION_WARN_COLOR,
            );
            return;
        }
        if !self.fleet.is_enabled() {
            let err = format!("fleet disabled: skipped spawn '{}'", validated.name);
            self.record_diagnostic_notice(
                "warn",
                "live",
                format!("fleet off: {}", validated.name),
                err,
                NOTICE_ACTION_WARN_COLOR,
            );
            return;
        }
        let roster = self.fleet.roster();
        let local_host = self.fleet.local_host();
        let selection = match validated.backend {
            Some(ref b) => AgentModelSelection::Explicit {
                backend: b.clone(),
                model: validated.model.clone(),
                effort: None,
            },
            None => {
                let Some(host_key) = local_host.as_deref().filter(|s| !s.trim().is_empty()) else {
                    let err = format!(
                        "spawn_agent '{}': local host roster not loaded yet",
                        validated.name
                    );
                    self.record_diagnostic_notice(
                        "warn",
                        "live",
                        "spawn_agent: no roster",
                        err,
                        NOTICE_ACTION_WARN_COLOR,
                    );
                    return;
                };
                let Some((backend, model, effort)) =
                    roster.resolve_guest_default(host_key, validated.model.as_deref())
                else {
                    let err = format!(
                        "spawn_agent '{}': no default harness in local roster for '{host_key}'",
                        validated.name
                    );
                    self.record_diagnostic_notice(
                        "warn",
                        "live",
                        "spawn_agent: no roster",
                        err,
                        NOTICE_ACTION_WARN_COLOR,
                    );
                    return;
                };
                AgentModelSelection::Explicit {
                    backend,
                    model,
                    effort,
                }
            }
        };
        let prepared = match build_spawn_request_for_stage(
            &AgentSpawnRequest {
                name: validated.name.clone(),
                host: local_host,
                is_local: true,
                selection,
                cwd: validated.cwd.as_ref().map(|p| p.display().to_string()),
                trust_workspace: false,
                skip_permissions: false,
            },
            &roster,
        ) {
            Ok(p) => p,
            Err(err) => {
                self.record_diagnostic_notice(
                    "warn",
                    "live",
                    format!("spawn_agent rejected: {err}"),
                    err,
                    NOTICE_ACTION_WARN_COLOR,
                );
                return;
            }
        };
        let agent_name = prepared.request.name.clone();
        match self.fleet.spawn_agent(&prepared.request) {
            Ok(ticket) => {
                self.pending_agent_spawns.insert(
                    ticket,
                    PendingAgentSpawn {
                        surface_id: None,
                        target: None,
                        term_id: format!("agent-{agent_name}"),
                        name: agent_name.clone(),
                        host_label: prepared.host_label,
                        is_live_guest: true,
                    },
                );
                let spawn_label = format!("spawning agent '{agent_name}'...");
                self.record_diagnostic_notice(
                    "info",
                    "live",
                    &spawn_label,
                    spawn_label.clone(),
                    [0.24, 0.78, 0.96, 1.0],
                );
            }
            Err(err) => {
                let label = if err.contains("fleet disabled") {
                    format!("fleet off: {agent_name}")
                } else {
                    err.clone()
                };
                self.record_diagnostic_notice("warn", "live", label, err, NOTICE_ACTION_WARN_COLOR);
            }
        }
    }

    pub(super) fn status_bar_notice(&self) -> Option<(String, [f32; 4])> {
        let now = Instant::now();
        if let Some(target) = self.kill_arm.armed_target(now) {
            let secs = self.kill_arm.remaining_secs_ceil(now).unwrap_or(1);
            let label = match target {
                ArmedKillTarget::Window(_) | ArmedKillTarget::Terminal(..) => {
                    // The key confirms what the focused window arms; the dock's × the rest.
                    let focused = self.wm.seat.keyboard_focus;
                    let by_key = focused.is_some_and(|w| self.window_kill_target(w) == *target);
                    let how = if by_key {
                        self.keybinds.display_for(KeybindAction::KillFocused)
                    } else {
                        "×".to_owned()
                    };
                    format!("KILL: {how} ({secs}s)")
                }
                ArmedKillTarget::Group { target, .. } => {
                    let count = self.terms.terminals_of(target).len();
                    let unit = if count == 1 { "terminal" } else { "terminals" };
                    format!(
                        "STOP {}: {count} {unit} ({secs}s)",
                        terminals::group_key(target)
                    )
                }
            };
            return Some((label, [0.98, 0.42, 0.14, 1.0]));
        }
        if !self.shader_errors.is_empty() {
            let label = if self.shader_errors.len() == 1 {
                "SHD ERR".to_owned()
            } else {
                format!("SHD ERR ({})", self.shader_errors.len())
            };
            return Some((label, [0.96, 0.34, 0.28, 1.0]));
        }
        if self.ui_plugins.last_error().is_some() {
            return Some(("PLG ERR".to_owned(), [0.96, 0.34, 0.28, 1.0]));
        }
        if self.config_status.is_hard_error() {
            return Some(("CFG ERR".to_owned(), NOTICE_ACTION_ERROR_COLOR));
        }
        if let Some(transient) = self.diagnostics.notice() {
            return Some(transient);
        }
        if let Some(hovered) = self.hovered_link.as_ref() {
            return Some((
                hovered.link.preview_label(),
                self.live_config.theme.accent.0,
            ));
        }
        if let Some(skipped) = self.config_status.skipped_keys_hud_notice() {
            return Some((skipped, NOTICE_ACTION_WARN_COLOR));
        }
        self.probe_notice()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::control::tests::{private_dir, test_app};
    use crate::dock::DockConfig;
    use term_session::{NsState, Snapshot, Target, TermInfo};

    fn fake_term(id: &str) -> TermInfo {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "handle": 1,
            "pid": 2,
            "argv": ["sh"],
            "cwd": "/",
            "cols": 80,
            "rows": 24,
            "title": id,
            "alt": false,
            "seq": 0,
            "created_at": 0,
            "subscribers": { "own": 0, "attach": 0, "watch": 0 }
        }))
        .expect("term info")
    }

    #[test]
    fn multi_output_dock_carries_open_terminal_window_across_outputs() {
        let dir = private_dir("dock-multi-out");
        let mut app = test_app(&dir.0);
        let group = app.terms.local.clone();
        let (win1, _) = app
            .open_terminal_window(
                group.clone(),
                "t1".into(),
                Some("output-one-shell".into()),
                "waiting",
                SplitPlacement::Default,
                true,
            )
            .expect("win1");
        let (out2, _) = app.wm.add_output("DP-2", (1440.0, 900.0), 1.0);
        let out2_ref = app.wm.outputs[&out2].clone();
        let model = app.dock_sidebar_model(&out2_ref, out2, &DockConfig::default());
        let row = model
            .hidden_terminals
            .iter()
            .find(|e| e.termd_id == format!("{}/t1", terminals::group_key(&group)))
            .expect("terminal listed on output 2 dock");
        assert!(row.open);
        assert_eq!(row.title, "output-one-shell");
        let win = row
            .window
            .as_ref()
            .expect("output 2 dock still gets the open window so × hides instead of kills");
        assert_eq!(win.window_id, win1.0);
    }

    #[test]
    fn stop_group_notice_uses_singular_and_plural_concisely() {
        let dir = private_dir("stop-notice");
        let mut app = test_app(&dir.0);
        let target = Target::namespace("sidecar");
        let arm = ArmedKillTarget::Group {
            target: target.clone(),
            live_since: 1,
            by: ArmedBy::Ui,
        };
        app.terms.set_snapshot_for_test(Snapshot {
            version: 1,
            namespaces: [(target.clone(), NsState::Live(vec![fake_term("a")]))]
                .into_iter()
                .collect(),
        });
        let _ = app.kill_arm.trigger(arm.clone(), Instant::now());
        let (one, _) = app.status_bar_notice().expect("armed notice");
        assert!(one.starts_with("STOP sidecar: 1 terminal ("), "{one}");

        app.terms.set_snapshot_for_test(Snapshot {
            version: 2,
            namespaces: [(target, NsState::Live(vec![fake_term("a"), fake_term("b")]))]
                .into_iter()
                .collect(),
        });
        let (two, _) = app.status_bar_notice().expect("armed notice");
        assert!(two.starts_with("STOP sidecar: 2 terminals ("), "{two}");
    }

    #[test]
    fn status_bar_notice_distinguishes_skipped_unknown_keys_from_hard_config_errors() {
        let dir = private_dir("hud-cfg-notice");
        let mut app = test_app(&dir.0);
        assert_eq!(app.status_bar_notice(), None);

        // Single skipped unknown key -> informative warning, not opaque CFG ERR.
        app.apply_watched_config_text(br#"{"theme": {"bar_height": 28.0}}"#, true);
        assert_eq!(
            app.status_bar_notice(),
            Some((
                "CFG: unknown theme.bar_height".to_owned(),
                NOTICE_ACTION_WARN_COLOR,
            ))
        );

        // Multiple skipped unknown keys -> count + truncated key list.
        app.apply_watched_config_text(
            br#"{"theme": {"bar_height": 28.0}, "wm": {"legacy_spacing": 4.0}}"#,
            false,
        );
        assert_eq!(
            app.status_bar_notice(),
            Some((
                "CFG: 2 unknown keys (theme.bar_height, …)".to_owned(),
                NOTICE_ACTION_WARN_COLOR,
            ))
        );

        // Transient action errors (e.g. a refused dock save) surface above soft skipped-key
        // warnings, and dismissing them reveals the skipped-key notice again.
        app.record_diagnostic_error("config", "CFG ERR", "refused save");
        assert_eq!(
            app.status_bar_notice(),
            Some(("CFG ERR".to_owned(), NOTICE_ACTION_ERROR_COLOR))
        );
        app.dismiss_transient_notice_on_user_action();
        assert_eq!(
            app.status_bar_notice(),
            Some((
                "CFG: 2 unknown keys (theme.bar_height, …)".to_owned(),
                NOTICE_ACTION_WARN_COLOR,
            ))
        );

        // Hard parse/validation errors stay CFG ERR and outrank transient diagnostics.
        app.apply_watched_config_text(br#"{"wm": {"gap": "wide"}}"#, false);
        app.record_diagnostic_notice(
            "warn",
            "links",
            "LINK WARN",
            "minor warning",
            NOTICE_ACTION_WARN_COLOR,
        );
        assert_eq!(
            app.status_bar_notice(),
            Some(("CFG ERR".to_owned(), NOTICE_ACTION_ERROR_COLOR))
        );

        // Clean reload clears the hard error and allows transient/clean state to show.
        app.dismiss_transient_notice_on_user_action();
        app.apply_watched_config_text(br#"{"wm": {"gap": 4.0}}"#, false);
        assert_eq!(app.status_bar_notice(), None);
    }

    #[test]
    fn live_hud_hit_resolves_card_local_hit_boxes_and_applies_effects() {
        let dir = private_dir("live-hud-hit");
        let mut app = test_app(&dir.0);
        let out_id = *app
            .wm
            .outputs
            .keys()
            .next()
            .expect("test_app has one output");
        let mut dl = UiDrawList::new(240.0, 100.0);
        dl.hit_boxes.push(glyph_ui::UiHitBox {
            id: "widen".to_owned(),
            rect: [10.0, 50.0, 100.0, 30.0],
        });
        let hud_ids = OutputHudIds {
            dock: LayerSurfaceId(1),
            minimap: LayerSurfaceId(2),
        };
        let mut out_state = OutputState::new(hud_ids);
        out_state.live_hud_cards.push(output::RenderedLiveHudCard {
            name: "arc_stage".to_owned(),
            layer_id: LayerSurfaceId(0x4C49_5645_0000_0001),
            rect: Rect2D::new(100.0, 20.0, 240.0, 100.0),
            draw_list: Arc::new(dl),
        });
        app.outputs.insert(out_id, out_state);

        // Inside button -> returns (module_name, hit_id).
        assert_eq!(
            app.live_hud_hit(out_id, Vec2::new(140.0, 85.0)),
            Some(("arc_stage".to_owned(), "widen".to_owned()))
        );
        // Inside card body outside buttons -> empty hit_id (still captures click over world).
        assert_eq!(
            app.live_hud_hit(out_id, Vec2::new(105.0, 25.0)),
            Some(("arc_stage".to_owned(), String::new()))
        );
        // Outside card -> None.
        assert_eq!(app.live_hud_hit(out_id, Vec2::new(50.0, 50.0)), None);

        // Applying bounded LiveEffects mutates notice, dock & projection cleanly.
        let before_proj = app.wm.projection;
        let before_dock = app.dock.config().collapsed;
        let summary = app.apply_live_effects(vec![
            glyph_live_api::LiveEffect::Notice {
                label: "arc widened".to_owned(),
                color: [0.3, 0.8, 0.9, 1.0],
            },
            glyph_live_api::LiveEffect::TogglePerspective,
            glyph_live_api::LiveEffect::ToggleDock,
        ]);
        assert_eq!(summary.applied_effects, 3);
        assert_eq!(summary.passes, 1);
        assert!(!summary.capped);
        assert_eq!(
            app.status_bar_notice(),
            Some(("arc widened".to_owned(), [0.3, 0.8, 0.9, 1.0]))
        );
        assert_ne!(app.wm.projection, before_proj);
        assert_ne!(app.dock.config().collapsed, before_dock);

        // Live guest HUD layer IDs are tagged so render_output excludes them from WM hit regions
        // (preventing guest hit IDs such as `close:7` from reaching `parse_hud_hit_action`).
        assert!(StageApp::is_live_hud_layer(LayerSurfaceId(
            StageApp::LIVE_HUD_LAYER_BASE | 1
        )));
        assert!(!StageApp::is_live_hud_layer(LayerSurfaceId(1)));
        assert!(!StageApp::is_live_hud_layer(LayerSurfaceId(u64::MAX - 1)));
    }

    #[test]
    fn spawn_agent_validation_enforces_strict_identifier_and_path_rules() {
        let dir = private_dir("spawn-agent-val");
        let dir_str = dir.0.to_string_lossy().into_owned();

        // Valid name + optional fields (cwd is canonicalized).
        let canonical_dir = std::fs::canonicalize(&dir.0).expect("canonical dir");
        let ok =
            validate_spawn_agent_args("worker-1", Some("agy"), Some("gemini-2.5"), Some(&dir_str))
                .expect("valid agent args");
        assert_eq!(ok.name, "worker-1");
        assert_eq!(ok.backend.as_deref(), Some("agy"));
        assert_eq!(ok.model.as_deref(), Some("gemini-2.5"));
        assert_eq!(ok.cwd.as_deref(), Some(canonical_dir.as_path()));

        // Reject shell metacharacters, uppercase, spaces, leading dashes, oversize names.
        for bad in [
            "",
            "-evil",
            "--flag",
            "BadUpper",
            "foo;rm -rf /",
            "foo$(id)",
            "foo`id`",
            "foo|bar",
            "foo&bar",
            "foo/bar",
            "foo bar",
            &"a".repeat(49),
        ] {
            assert!(
                validate_spawn_agent_args(bad, None, None, None).is_err(),
                "must reject agent name {bad:?}"
            );
        }

        // Reject bad backend, model, or nonexistent cwd.
        assert!(validate_spawn_agent_args("ok-1", Some("--evil"), None, None).is_err());
        assert!(validate_spawn_agent_args("ok-1", Some("agy;sh"), None, None).is_err());
        assert!(validate_spawn_agent_args("ok-1", None, Some("-flag"), None).is_err());
        assert!(validate_spawn_agent_args("ok-1", None, Some("m;sh"), None).is_err());
        assert!(
            validate_spawn_agent_args("ok-1", None, None, Some("/nonexistent/dir/xyz")).is_err()
        );
        assert!(validate_spawn_agent_args("ok-1", None, None, Some("/tmp\0evil")).is_err());
    }

    #[test]
    fn live_snapshot_exposes_termd_terminals_and_fleet_agents() {
        let dir = private_dir("live-snap-os");
        let mut app = test_app(&dir.0);
        let local = app.terms.local.clone();
        app.terms.set_snapshot_for_test(Snapshot {
            version: 1,
            namespaces: [(local.clone(), NsState::Live(vec![fake_term("term-a")]))]
                .into_iter()
                .collect(),
        });
        let snap = app.build_live_snapshot(None, 0.016);
        assert_eq!(
            snap.local_terminal_group.as_str(),
            terminals::group_key(&local)
        );
        assert_eq!(snap.terminals.len(), 1);
        assert_eq!(snap.terminals[0].termd_id.as_str(), "term-a");
        assert!(snap.terminals[0].local);
        assert!(!snap.terminals[0].open);

        // SpawnTerminal effect opens a window immediately in WM (0-frame visibility in snapshot!).
        let before_wins = app.wm.windows.len();
        let sum = app.apply_live_effects(vec![LiveEffect::SpawnTerminal {
            title: Some("Studio Term".to_owned()),
            cwd: None,
            group: None,
        }]);
        assert_eq!(sum.applied_effects, 1);
        assert_eq!(app.wm.windows.len(), before_wins + 1);
        let post_snap = app.build_live_snapshot(None, 0.016);
        assert_eq!(post_snap.windows.len(), before_wins + 1);
        assert!(
            post_snap
                .terminals
                .iter()
                .any(|t| t.open && t.title.as_str() == "Studio Term"),
            "spawned terminal must be visible immediately in post-effect HostSnapshot"
        );
    }

    #[cfg(relax)]
    #[test]
    fn phase2_micro_drain_delivers_zero_frame_ipc_and_caps_ping_pong_cycles() {
        let _guard = crate::live::runtime::lock_relax_test();
        let dir = private_dir("phase2-ipc");
        let mut app = test_app(&dir.0);
        let _ = app.live.warm_up();

        // Program A sends IPC to Program B and toggles dock in the same event.
        let prog_a = r#"
use glyph_live_api::{self as live, Host, LiveCtx, EVENT_IPC};
pub fn on_event(h: Host<LiveCtx>) {
    if live::event_kind(h) == EVENT_IPC {
        let top = live::event_topic(h);
        if top.as_str() == "bounce" {
            live::send_message(h, "prog_b", "bounce", "from_a");
        }
        return;
    }
    live::toggle_dock(h);
    live::send_message(h, "prog_b", "greet", "from_a_same_frame");
}
"#;
        // Program B receives IPC, observes post-effect dock_collapsed immediately, stores message!
        let prog_b = r#"
use glyph_live_api::{self as live, Host, LiveCtx, EVENT_IPC};
pub struct State { pub seen: String, pub saw_dock_collapsed: bool, pub bounces: u32 }
pub fn init() -> Box<State> {
    Box::new(State { seen: String::new(), saw_dock_collapsed: false, bounces: 0 })
}
pub fn on_event(st: &mut State, h: Host<LiveCtx>) {
    if live::event_kind(h) != EVENT_IPC { return; }
    let top = live::event_topic(h);
    let pay = live::event_payload(h);
    let snd = live::event_sender(h);
    if top.as_str() == "bounce" {
        st.bounces += 1;
        live::send_message(h, "prog_a", "bounce", "from_b");
        return;
    }
    st.seen = format!("{}:{}:{}", snd.as_str(), top.as_str(), pay.as_str());
    st.saw_dock_collapsed = live::dock_collapsed(h);
    live::reply(h, &format!("{}|dock={}", st.seen, st.saw_dock_collapsed));
}
pub fn hud(st: &State, h: Host<LiveCtx>) {
    live::canvas_card(h, 10.0, 10.0, 220.0, 48.0);
    live::canvas_text(h, 8.0, 10.0, &format!("{}|b={}", st.seen, st.bounces), 13.0, [1.0; 4]);
}
"#;
        assert!(app.live.load_or_replace("prog_a", prog_a).ok);
        assert!(app.live.load_or_replace("prog_b", prog_b).ok);
        assert!(!app.dock.config().collapsed);

        // Trigger prog_a -> Phase 2 toggles dock AND delivers IPC to prog_b in the SAME frame!
        let snap = app.build_live_snapshot(None, 0.0);
        let (fx, _) = app
            .live
            .dispatch_event("prog_a", EVENT_HIT, "host", "hit", "go", snap)
            .expect("prog_a hit");
        let sum = app.reconcile_live_effects(vec![("prog_a".to_owned(), fx)]);
        assert!(!sum.capped);
        assert_eq!(sum.ipc_delivered, 1);
        assert!(app.dock.config().collapsed);
        assert_eq!(
            sum.last_reply.as_deref(),
            Some("prog_a:greet:from_a_same_frame|dock=true"),
            "IPC recipient must observe post-effect dock state in the exact same reconcile!"
        );

        // Immediately check Phase 3 HUD output — 0-frame latency!
        let post_hud = app.live.run_huds(app.build_live_snapshot(None, 0.0));
        assert_eq!(
            post_hud.cards[0].draw_list.texts[0].text,
            "prog_a:greet:from_a_same_frame|b=0"
        );

        // Ping-pong cycle (A <-> B) MUST terminate cleanly at MAX_LIVE_RECONCILE_PASSES!
        let cycle_sum = app.reconcile_live_effects(vec![(
            "test".to_owned(),
            vec![LiveEffect::SendMessage {
                target: "prog_b".to_owned(),
                topic: "bounce".to_owned(),
                payload: "start".to_owned(),
            }],
        )]);
        assert!(
            cycle_sum.capped,
            "ping-pong IPC must hit the bounded pass cap"
        );
        assert_eq!(cycle_sum.passes, MAX_LIVE_RECONCILE_PASSES);
        assert!(cycle_sum.ipc_delivered <= MAX_LIVE_RECONCILE_PASSES);

        // SetProgramEnabled(false) withdraws prog_b's HUD immediately (automatic teardown),
        // and SetProgramEnabled(true) brings it back with preserved Inst state!
        let off = app.apply_live_effects(vec![LiveEffect::SetProgramEnabled {
            name: "prog_b".to_owned(),
            enabled: false,
        }]);
        assert!(off.need_redraw);
        assert!(app
            .live
            .run_huds(app.build_live_snapshot(None, 0.0))
            .cards
            .is_empty());

        let on = app.apply_live_effects(vec![LiveEffect::SetProgramEnabled {
            name: "prog_b".to_owned(),
            enabled: true,
        }]);
        assert!(on.need_redraw);
        let resumed = app.live.run_huds(app.build_live_snapshot(None, 0.0));
        assert_eq!(resumed.cards.len(), 1);
        assert!(
            resumed.cards[0].draw_list.texts[0]
                .text
                .starts_with("prog_a:greet:from_a_same_frame|b="),
            "Inst memory must survive disable/enable cycle: {}",
            resumed.cards[0].draw_list.texts[0].text
        );
    }

    #[cfg(relax)]
    #[test]
    fn phase3_render_effects_defer_safely_and_reconcile_on_next_tick() {
        let _guard = crate::live::runtime::lock_relax_test();
        let dir = private_dir("phase3-defer");
        let mut app = test_app(&dir.0);
        let _ = app.live.warm_up();
        let out_id = *app.wm.outputs.keys().next().expect("output");

        let defer_hud = r#"
use glyph_live_api::{self as live, Host, LiveCtx};
pub fn hud(h: Host<LiveCtx>) {
    live::canvas_card(h, 10.0, 10.0, 160.0, 40.0);
    live::canvas_text(h, 8.0, 10.0, "DEFERRER", 13.0, [1.0; 4]);
    live::notice(h, "from-hud", [0.4, 0.9, 0.5, 1.0]);
}
"#;
        assert!(app.live.load_or_replace("defer_hud", defer_hud).ok);
        assert!(app.status_bar_notice().is_none());

        // Phase 3 presentation forward pass runs hud -> effect is queued, NOT applied mid-render!
        let _ = app.run_presentation_forward_pass(out_id);
        assert!(
            app.status_bar_notice().is_none(),
            "render-phase effect must defer instead of mutating mid-render"
        );
        assert!(
            !app.deferred_live_effects.is_empty(),
            "render-phase effect must be queued in deferred_live_effects"
        );
        assert!(app.live_wants_tick());

        // Next tick's Phase 2 drains and reconciles it cleanly!
        let batch = std::mem::take(&mut app.deferred_live_effects);
        let sum = app.reconcile_live_effects(batch);
        assert_eq!(sum.applied_effects, 1);
        assert_eq!(
            app.status_bar_notice(),
            Some(("from-hud".to_owned(), [0.4, 0.9, 0.5, 1.0]))
        );
    }

    #[test]
    fn spawn_agent_degrades_when_fleet_disabled_and_enforces_caps() {
        let dir = private_dir("spawn-agent-caps");
        let mut app = test_app(&dir.0);
        assert!(!app.fleet.is_enabled());

        // With `FleetBridge::disabled()`, `SpawnAgent` degrades cleanly to a notice without
        // invoking the host `agent` binary, even when `GLYPH_NO_FLEET` is unset.
        let sum = app.apply_live_effects(vec![LiveEffect::SpawnAgent {
            name: "helper-one".to_owned(),
            backend: Some("agy".to_owned()),
            model: None,
            cwd: None,
        }]);
        assert_eq!(sum.applied_effects, 1);
        let (notice, _) = app.status_bar_notice().expect("fleet disabled notice");
        assert!(
            notice.contains("fleet off") && notice.contains("helper-one"),
            "unexpected notice: {notice}"
        );

        // Per-reconcile flood cap: submitting 4 `SpawnAgent` effects caps at 2.
        let burst = app.apply_live_effects(
            (0..4)
                .map(|i| LiveEffect::SpawnAgent {
                    name: format!("burst-{i}"),
                    backend: None,
                    model: None,
                    cwd: None,
                })
                .collect(),
        );
        assert_eq!(burst.applied_effects, 4);
        let (cap_notice, _) = app.status_bar_notice().expect("cap notice");
        assert!(
            cap_notice.contains("spawn_agent cap"),
            "expected spawn_agent cap notice, got: {cap_notice}"
        );

        // Per-app guest cap ignores user modal spawns and refuses a third concurrent guest spawn.
        app.pending_agent_spawns.insert(
            99,
            PendingAgentSpawn {
                surface_id: None,
                target: None,
                term_id: "agent-user-modal".into(),
                name: "user-modal".into(),
                host_label: "local".into(),
                is_live_guest: false,
            },
        );
        for ticket in 1..=2u64 {
            app.pending_agent_spawns.insert(
                ticket,
                PendingAgentSpawn {
                    surface_id: None,
                    target: None,
                    term_id: format!("agent-busy-{ticket}"),
                    name: format!("busy-{ticket}"),
                    host_label: "local".into(),
                    is_live_guest: true,
                },
            );
        }
        app.apply_live_spawn_agent("third-worker", Some("claude"), None, None);
        let (inflight_notice, _) = app.status_bar_notice().expect("in-flight cap notice");
        assert!(
            inflight_notice.contains("spawn_agent in-flight cap"),
            "expected in-flight cap notice, got: {inflight_notice}"
        );
        app.pending_agent_spawns.clear();
    }

    #[test]
    fn terminal_syscalls_enforce_group_existence_local_only_cwd_parentdir_and_caps() {
        let dir = private_dir("term-syscall-hardening");
        let sub = dir.0.join("nested");
        std::fs::create_dir_all(&sub).expect("create nested dir");

        // `validate_safe_cwd` rejects `..` traversal even when it resolves to an existing dir.
        let traversal = format!("{}/..", sub.display());
        assert!(
            validate_safe_cwd(&traversal).is_err(),
            "must reject '..' parent-dir traversal"
        );
        assert_eq!(
            validate_safe_cwd(&sub.to_string_lossy()).expect("valid cwd"),
            std::fs::canonicalize(&sub).expect("canonical sub")
        );

        let mut app = test_app(&dir.0);
        let local = app.terms.local.clone();
        let sidecar = Target::namespace("sidecar");
        let remote = Target::bus_stream(dir.0.join("stream.sock"), "peer-box", "agents");
        app.terms.set_snapshot_for_test(Snapshot {
            version: 1,
            namespaces: [
                (local.clone(), NsState::Live(vec![fake_term("real-1")])),
                (sidecar, NsState::Live(vec![fake_term("side-1")])),
                (remote, NsState::Live(vec![fake_term("rem-1")])),
            ]
            .into_iter()
            .collect(),
        });

        let baseline_wins = app.wm.windows.len();

        // FocusTerminal refuses bogus IDs, `/` injection, control chars, and unknown groups
        // WITHOUT creating orphan `"attaching"` windows!
        for (group, tid) in [
            ("", "nonexistent-id"),
            ("", "a/b"),
            ("", "bad\nid"),
            ("ghost-ns", "real-1"),
        ] {
            let _ = app.apply_live_effects(vec![LiveEffect::FocusTerminal {
                group: group.to_owned(),
                termd_id: tid.to_owned(),
            }]);
            assert_eq!(
                app.wm.windows.len(),
                baseline_wins,
                "FocusTerminal({group:?}, {tid:?}) must not open an orphan window"
            );
            let (msg, _) = app.status_bar_notice().expect("rejection notice");
            assert!(
                msg.starts_with("focus terminal rejected:"),
                "unexpected focus notice for ({group:?}, {tid:?}): {msg}"
            );
        }

        // FocusTerminal succeeds for an actually-listed hidden terminal.
        let _ = app.apply_live_effects(vec![LiveEffect::FocusTerminal {
            group: String::new(),
            termd_id: "real-1".to_owned(),
        }]);
        assert_eq!(app.wm.windows.len(), baseline_wins + 1);

        // SetTerminalLabel refuses bogus IDs, `/` injection, control chars, and unknown groups.
        for (group, tid) in [
            ("", "bogus-id"),
            ("", "grp/id"),
            ("", "id\0bad"),
            ("ghost-ns", "real-1"),
        ] {
            let _ = app.apply_live_effects(vec![LiveEffect::SetTerminalLabel {
                group: group.to_owned(),
                termd_id: tid.to_owned(),
                label: "Renamed".to_owned(),
            }]);
            let (msg, _) = app.status_bar_notice().expect("label rejection notice");
            assert!(
                msg.starts_with("label rejected:"),
                "unexpected label notice for ({group:?}, {tid:?}): {msg}"
            );
        }

        // SpawnTerminal refuses invented namespaces, remote `ns@host` groups, and `..` cwds.
        let before_spawn_refusals = app.wm.windows.len();
        for effect in [
            LiveEffect::SpawnTerminal {
                title: Some("Ghost".to_owned()),
                cwd: None,
                group: Some("ghost-ns".to_owned()),
            },
            LiveEffect::SpawnTerminal {
                title: Some("Remote".to_owned()),
                cwd: None,
                group: Some("agents@peer-box".to_owned()),
            },
            LiveEffect::SpawnTerminal {
                title: Some("Traversal".to_owned()),
                cwd: Some(traversal),
                group: None,
            },
        ] {
            let _ = app.apply_live_effects(vec![effect]);
            assert_eq!(
                app.wm.windows.len(),
                before_spawn_refusals,
                "disallowed SpawnTerminal must not open a window"
            );
        }

        // SpawnTerminal into an already-known local namespace + empty termd_id SetTerminalLabel
        // (the `os_launcher` idiom) still works seamlessly.
        let _ = app.apply_live_effects(vec![
            LiveEffect::SpawnTerminal {
                title: None,
                cwd: Some(sub.to_string_lossy().into_owned()),
                group: Some("sidecar".to_owned()),
            },
            LiveEffect::SetTerminalLabel {
                group: String::new(),
                termd_id: String::new(),
                label: "Sidecar Shell".to_owned(),
            },
        ]);
        assert_eq!(app.wm.windows.len(), before_spawn_refusals + 1);
        let focused = app.wm.seat.keyboard_focus.expect("focused spawned window");
        assert!(
            app.wm.windows[&focused].title.contains("Sidecar Shell"),
            "focused terminal title was {:?}",
            app.wm.windows[&focused].title
        );

        // Per-reconcile SpawnTerminal flood cap: 6 spawns in one reconcile open at most 4 windows!
        let before_burst = app.wm.windows.len();
        let _ = app.apply_live_effects(
            (0..6)
                .map(|i| LiveEffect::SpawnTerminal {
                    title: Some(format!("Burst {i}")),
                    cwd: None,
                    group: None,
                })
                .collect(),
        );
        assert_eq!(
            app.wm.windows.len(),
            before_burst + MAX_SPAWN_TERMINALS_PER_RECONCILE,
            "SpawnTerminal must be capped at {MAX_SPAWN_TERMINALS_PER_RECONCILE} per reconcile"
        );
        let (cap_msg, _) = app.status_bar_notice().expect("spawn cap notice");
        assert!(
            cap_msg.contains("spawn_terminal cap"),
            "expected spawn_terminal cap notice, got: {cap_msg}"
        );
    }

    #[cfg(relax)]
    #[test]
    fn suspended_programs_skip_phase3_snapshot_and_teardown_cleanly() {
        let _guard = crate::live::runtime::lock_relax_test();
        let dir = private_dir("zero-cost-suspend");
        let mut app = test_app(&dir.0);
        let _ = app.live.warm_up();
        let out_id = *app.wm.outputs.keys().next().expect("output");

        let prog = r#"
use glyph_live_api::{self as live, Host, LiveCtx};
pub fn arrange(h: Host<LiveCtx>) {
    live::request_tick(h);
}
pub fn hud(h: Host<LiveCtx>) {
    live::canvas_card(h, 12.0, 12.0, 180.0, 44.0);
    live::canvas_text(h, 8.0, 12.0, "ACTIVE", 13.0, [1.0; 4]);
    live::request_tick(h);
}
"#;
        let loaded = app.live.load_or_replace("suspend_me", prog);
        assert!(loaded.ok, "suspend_me load failed: {:?}", loaded.error);
        assert!(app.has_live_render_work());

        let (_, world_active, huds_active) = app.run_presentation_forward_pass(out_id);
        assert!(!world_active);
        assert!(
            huds_active
                .iter()
                .any(|(id, _, _)| StageApp::is_live_hud_layer(*id)),
            "enabled program must emit a live HUD layer"
        );
        assert!(app.live_wants_tick());

        // Disable the program: `has_live_render_work()` becomes false (Phase 3 skips snapshot),
        // and automatic teardown clears HUD layers & tick requests cleanly in O(1).
        let _ = app.apply_live_effects(vec![LiveEffect::SetProgramEnabled {
            name: "suspend_me".to_owned(),
            enabled: false,
        }]);
        assert!(
            !app.has_live_render_work(),
            "disabled program must not trigger Phase 3 snapshot"
        );
        let (_, _, huds_disabled) = app.run_presentation_forward_pass(out_id);
        assert!(
            !huds_disabled
                .iter()
                .any(|(id, _, _)| StageApp::is_live_hud_layer(*id)),
            "disabled program HUD must be torn down automatically"
        );
        assert!(!app.live_wants_tick());

        // Re-enable, then mute both render hooks (`arrange` + `hud`): still 0-cost suspended!
        let _ = app.apply_live_effects(vec![
            LiveEffect::SetProgramEnabled {
                name: "suspend_me".to_owned(),
                enabled: true,
            },
            LiveEffect::SetHookMuted {
                name: "suspend_me".to_owned(),
                hook: HookKind::Arrange,
                muted: true,
            },
            LiveEffect::SetHookMuted {
                name: "suspend_me".to_owned(),
                hook: HookKind::Hud,
                muted: true,
            },
        ]);
        assert!(
            !app.has_live_render_work(),
            "all render hooks muted must also skip Phase 3 snapshot"
        );
        let (_, _, huds_muted) = app.run_presentation_forward_pass(out_id);
        assert!(!huds_muted
            .iter()
            .any(|(id, _, _)| StageApp::is_live_hud_layer(*id)));
        assert!(!app.live_wants_tick());
    }

    #[test]
    fn dock_apps_tab_control_port_switches_tab_and_emits_apps_hit_boxes() {
        use glyph_port::{ControlCommand, ControlRequest};

        let dir = private_dir("dock-apps-tab-ctl");
        let mut app = test_app(&dir.0);
        let out_id = *app.wm.outputs.keys().next().expect("output");
        app.install_output_hud_layers(out_id);
        assert_eq!(app.dock.active_tab(), DockTab::Workspace);

        // Switch to `apps` via ControlPort.
        let (resp, mutated) = app.handle_control_request(&ControlRequest {
            id: 1,
            command: ControlCommand::SetDockTab {
                tab: "apps".to_owned(),
            },
        });
        assert!(resp.ok && mutated);
        assert_eq!(resp.result.as_ref().unwrap()["tab"], "apps");
        assert_eq!(app.dock.active_tab(), DockTab::Apps);

        // Built dock layer reflects `Apps` tab with `dock:app_list` and tab hit boxes.
        let huds = app.build_hud_for_output(out_id, None);
        let dock_id = app.outputs[&out_id].hud.dock;
        let (_, dock_rect, dock_dl) = huds
            .iter()
            .find(|(id, _, _)| *id == dock_id)
            .expect("dock HUD layer");
        assert!(dock_dl
            .hit_boxes
            .iter()
            .any(|h| h.id == "dock:tab:workspace"));
        assert!(dock_dl.hit_boxes.iter().any(|h| h.id == "dock:tab:apps"));
        assert!(dock_dl.hit_boxes.iter().any(|h| h.id == "dock:app_list"));
        if !crate::live::runtime::LiveRuntime::is_available() {
            assert!(dock_dl
                .texts
                .iter()
                .any(|t| t.text == "Launch with cargo glyph live for live apps"));
        }

        // SurfaceTree includes `active_tab: "apps"` on the dock layer.
        if let Some(out) = app.outputs.get_mut(&out_id) {
            out.hit_regions = vec![crate::input::HudHitRegion {
                layer_id: dock_id,
                rect: *dock_rect,
                draw_list: dock_dl.clone(),
            }];
        }
        let tree = app.build_surface_tree();
        let dock_json = tree["outputs"][0]["hud_layers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["kind"] == "dock")
            .expect("dock layer in SurfaceTree");
        assert_eq!(dock_json["active_tab"], "apps");

        // Invalid tab returns an error without mutating active_tab.
        let (bad, bad_mut) = app.handle_control_request(&ControlRequest {
            id: 2,
            command: ControlCommand::SetDockTab {
                tab: "bogus".to_owned(),
            },
        });
        assert!(!bad.ok && !bad_mut);
        assert_eq!(app.dock.active_tab(), DockTab::Apps);

        // Switch back to `workspace`.
        let (back, back_mut) = app.handle_control_request(&ControlRequest {
            id: 3,
            command: ControlCommand::SetDockTab {
                tab: "workspace".to_owned(),
            },
        });
        assert!(back.ok && back_mut);
        assert_eq!(app.dock.active_tab(), DockTab::Workspace);
    }

    #[cfg(relax)]
    #[test]
    fn dock_apps_tab_toggle_keep_and_unload_manage_stateful_resident_program() {
        use glyph_port::{LiveCommand, MouseButton};

        let _guard = crate::live::runtime::lock_relax_test();

        let dir = private_dir("dock-apps-tab-live");
        let mut app = test_app(&dir.0);
        let _ = app.live.warm_up();
        let out_id = *app.wm.outputs.keys().next().expect("output");
        app.install_output_hud_layers(out_id);

        // Load a stateful resident app with `arrange`, `hud`, and `on_command`.
        let src = r#"
use glyph_live_api::{self as live, Host, LiveCtx};

pub struct State {
    pub count: u64,
}

pub fn init() -> Box<State> {
    Box::new(State { count: 41 })
}

pub fn on_command(s: &mut State, h: Host<LiveCtx>) {
    s.count += 1;
    let msg = format!("count={}", s.count);
    live::reply(h, &msg);
}

pub fn arrange(_s: &mut State, _h: Host<LiveCtx>) {}

pub fn hud(s: &mut State, h: Host<LiveCtx>) {
    live::canvas_card(h, 24.0, 24.0, 160.0, 42.0);
    let label = format!("CNT {}", s.count);
    live::canvas_text(h, 8.0, 12.0, &label, 13.0, [1.0; 4]);
}
"#;
        let loaded = app.live.load_or_replace("dock_prog", src);
        assert!(loaded.ok, "dock_prog load failed: {:?}", loaded.error);
        // Bump stateful Inst counter once (41 -> 42).
        let (call_resp, _) = app.live_reply(
            1,
            LiveCommand::Call {
                name: "dock_prog".to_owned(),
                payload: "bump".to_owned(),
            },
        );
        assert_eq!(call_resp.result.as_ref().unwrap()["reply"], "count=42");

        // Helper to click a dock hit box by id on the freshly rendered dock layer.
        let click_dock = |app: &mut StageApp, hit_id: &str| {
            let huds = app.build_hud_for_output(out_id, None);
            let dock_id = app.outputs[&out_id].hud.dock;
            let (_, dock_rect, dock_dl) = huds
                .into_iter()
                .find(|(id, _, _)| *id == dock_id)
                .expect("dock layer");
            let hb = dock_dl
                .hit_boxes
                .iter()
                .find(|h| h.id == hit_id)
                .unwrap_or_else(|| panic!("missing dock hit box '{hit_id}'"));
            let pt = Vec2::new(
                dock_rect.x + hb.rect[0] + hb.rect[2] * 0.5,
                dock_rect.y + hb.rect[1] + hb.rect[3] * 0.5,
            );
            let ev = app.dock.on_mouse_press(
                out_id,
                pt,
                (1440.0, 900.0),
                Some(dock_rect),
                Some(&dock_dl),
                MouseButton::Left,
            );
            let _ = app.dock.on_mouse_release(MouseButton::Left);
            assert!(ev.consumed, "click on '{hit_id}' must be consumed");
            assert!(
                !ev.config_committed,
                "apps tab actions must not rewrite stage.json"
            );
            for act in &ev.actions {
                let _ = app.apply_dock_live_action(act);
            }
            (ev, dock_dl)
        };

        // 1. Click `dock:tab:apps` to switch to the Apps tab.
        let (tab_ev, _) = click_dock(&mut app, "dock:tab:apps");
        assert_eq!(tab_ev.actions, vec![DockAction::SetTab(DockTab::Apps)]);
        assert_eq!(app.dock.active_tab(), DockTab::Apps);

        // Confirm program is RUNNING and emitting its HUD card before pausing.
        let (_, _, huds_before) = app.run_presentation_forward_pass(out_id);
        assert!(huds_before
            .iter()
            .any(|(id, _, _)| StageApp::is_live_hud_layer(*id)));

        // 2. Click `dock:app:toggle:dock_prog` -> PAUSED + 0-frame teardown!
        let (pause_ev, apps_dl) = click_dock(&mut app, "dock:app:toggle:dock_prog");
        assert_eq!(
            pause_ev.actions,
            vec![DockAction::ToggleLiveApp("dock_prog".to_owned())]
        );
        assert!(apps_dl.texts.iter().any(|t| t.text == "RUNNING"));
        assert!(!app.has_live_render_work());
        let (_, _, huds_paused) = app.run_presentation_forward_pass(out_id);
        assert!(!huds_paused
            .iter()
            .any(|(id, _, _)| StageApp::is_live_hud_layer(*id)));

        // Re-built Apps tab shows PAUSED.
        let paused_huds = app.build_hud_for_output(out_id, None);
        let dock_id = app.outputs[&out_id].hud.dock;
        let (_, _, paused_dock_dl) = paused_huds
            .iter()
            .find(|(id, _, _)| *id == dock_id)
            .unwrap();
        assert!(paused_dock_dl.texts.iter().any(|t| t.text == "PAUSED"));

        // 3. Click `dock:app:toggle:dock_prog` again -> RUNNING with preserved Inst state (42 -> 43)!
        let _ = click_dock(&mut app, "dock:app:toggle:dock_prog");
        assert!(app.has_live_render_work());
        let (call2, _) = app.live_reply(
            2,
            LiveCommand::Call {
                name: "dock_prog".to_owned(),
                payload: "bump".to_owned(),
            },
        );
        assert_eq!(
            call2.result.as_ref().unwrap()["reply"],
            "count=43",
            "Inst memory must survive Pause/Resume from dock Apps tab"
        );

        // 4. Click `dock:app:keep:dock_prog` -> persisted to live/dock_prog.rs, then click again -> dropped.
        let store = app.live_store.clone().expect("test_app has live_store");
        assert!(!store.is_kept("dock_prog"));
        let _ = click_dock(&mut app, "dock:app:keep:dock_prog");
        assert!(store.is_kept("dock_prog"));
        let kept_huds = app.build_hud_for_output(out_id, None);
        let (_, _, kept_dl) = kept_huds.iter().find(|(id, _, _)| *id == dock_id).unwrap();
        assert!(kept_dl.texts.iter().any(|t| t.text == "Kept"));

        let _ = click_dock(&mut app, "dock:app:keep:dock_prog");
        assert!(!store.is_kept("dock_prog"));

        // 5. Click `dock:app:unload:dock_prog` -> unloaded & immediate teardown.
        let _ = click_dock(&mut app, "dock:app:unload:dock_prog");
        assert!(app.live.list().is_empty());
        assert!(!app.has_live_render_work());
        let (_, _, huds_unloaded) = app.run_presentation_forward_pass(out_id);
        assert!(!huds_unloaded
            .iter()
            .any(|(id, _, _)| StageApp::is_live_hud_layer(*id)));
    }

    #[test]
    fn dock_and_minimap_caches_reuse_arc_when_unchanged_and_invalidate_on_mutation() {
        let dir = private_dir("hud-cache");
        let mut app = test_app(&dir.0);
        let out_id = *app.wm.outputs.keys().next().expect("output");
        app.install_output_hud_layers(out_id);
        let mut cfg = app.dock.config().clone();
        cfg.minimap_visible = true;
        app.dock.set_config(cfg);
        app.sync_dock_layers_all();

        let group = app.terms.local.clone();
        let (win1, _) = app
            .open_terminal_window(
                group,
                "t-cache".into(),
                Some("shell-one".into()),
                "waiting",
                SplitPlacement::Default,
                true,
            )
            .expect("win1");
        let ids = app.outputs[&out_id].hud;

        let find_layer = |built: &[(LayerSurfaceId, Rect2D, Arc<UiDrawList>)],
                          target: LayerSurfaceId| {
            built
                .iter()
                .find(|(id, _, _)| *id == target)
                .map(|(_, _, dl)| Arc::clone(dl))
                .expect("layer present")
        };

        let b1 = app.build_hud_for_output(out_id, None);
        let b2 = app.build_hud_for_output(out_id, None);
        let d1 = find_layer(&b1, ids.dock);
        let d2 = find_layer(&b2, ids.dock);
        let m1 = find_layer(&b1, ids.minimap);
        let m2 = find_layer(&b2, ids.minimap);
        assert!(
            Arc::ptr_eq(&d1, &d2),
            "unchanged Dock build must reuse cached Arc<UiDrawList>"
        );
        assert!(
            Arc::ptr_eq(&m1, &m2),
            "unchanged Minimap build must reuse cached Arc<UiDrawList>"
        );

        // Mutating a window title invalidates the Dock cache (not Minimap).
        app.wm.windows.get_mut(&win1).unwrap().title = "renamed-shell".to_owned();
        let b3 = app.build_hud_for_output(out_id, None);
        let d3 = find_layer(&b3, ids.dock);
        let m3 = find_layer(&b3, ids.minimap);
        assert!(
            !Arc::ptr_eq(&d2, &d3),
            "window title change must invalidate Dock cache"
        );
        assert!(
            Arc::ptr_eq(&m2, &m3),
            "window title change should not invalidate Minimap cache"
        );
        let b4 = app.build_hud_for_output(out_id, None);
        assert!(
            Arc::ptr_eq(&d3, &find_layer(&b4, ids.dock)),
            "subsequent unchanged Dock build must hit cache again"
        );

        // Toggling projection invalidates Dock cache cleanly.
        app.wm.dispatch(WmAction::ToggleProjection);
        let b5 = app.build_hud_for_output(out_id, None);
        assert!(!Arc::ptr_eq(&d3, &find_layer(&b5, ids.dock)));

        // Shifting active workspace view_offset invalidates Minimap cache.
        let active_ws = app.wm.outputs[&out_id].active_workspace;
        app.wm.workspaces.get_mut(&active_ws).unwrap().view_offset += 120.0;
        let b6 = app.build_hud_for_output(out_id, None);
        assert!(!Arc::ptr_eq(&m3, &find_layer(&b6, ids.minimap)));
    }
}
