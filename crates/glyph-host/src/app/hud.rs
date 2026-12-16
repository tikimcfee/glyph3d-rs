//! Dock, HUD, palette and settings layers, and the notices they show.

use super::*;

/// Command palette card size (logical px) and its top offset as a fraction of output height.
pub(super) const PALETTE_SIZE: (f32, f32) = (560.0, 360.0);
pub(super) const PALETTE_TOP_FRACTION: f32 = 0.18;

/// Centered rect of the command palette overlay on an output of `viewport` logical size.
#[must_use]
pub fn palette_rect(viewport: (f32, f32)) -> Rect2D {
    let w = PALETTE_SIZE.0.min((viewport.0 - 40.0).max(1.0));
    let h = PALETTE_SIZE.1.min((viewport.1 - 80.0).max(1.0));
    let x = ((viewport.0 - w) * 0.5).max(0.0);
    let y = (viewport.1 * PALETTE_TOP_FRACTION).min((viewport.1 - h).max(0.0));
    Rect2D::new(x, y, w, h)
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
        for info in self.launcher.list_running() {
            dynamic.push(running_app_command(&info));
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

        let before = self.wm.layers.len();
        self.wm.dispatch(WmAction::AddLayerSurface {
            output: output_id,
            surface: dock_surface,
            layer: LayerZ::Top,
            anchor: dock_anchor,
            size: dock_size,
            margin: [0.0; 4],
            exclusive_zone: dock_excl,
            keyboard: KeyboardInteractivity::None,
        });
        self.wm.dispatch(WmAction::AddLayerSurface {
            output: output_id,
            surface: minimap_surface,
            layer: LayerZ::Overlay,
            anchor: LayerAnchor {
                top: false,
                bottom: true,
                left: false,
                right: true,
            },
            size: (240.0, 128.0),
            margin: [0.0, 12.0, 12.0, 0.0],
            exclusive_zone: 0.0,
            keyboard: KeyboardInteractivity::None,
        });

        // Locate layer IDs created by `WmState::dispatch`, or register directly on Stage 0 where
        // `WmAction::AddLayerSurface` is still a stub.
        let mut dock_id = self
            .wm
            .layers
            .values()
            .find(|l| l.output == output_id && l.surface == dock_surface)
            .map(|l| l.id);
        let mut minimap_id = self
            .wm
            .layers
            .values()
            .find(|l| l.output == output_id && l.surface == minimap_surface)
            .map(|l| l.id);

        if self.wm.layers.len() == before || dock_id.is_none() || minimap_id.is_none() {
            let d_id = dock_id.unwrap_or_else(|| self.alloc_layer_id());
            let map_id = minimap_id.unwrap_or_else(|| self.alloc_layer_id());
            self.wm.layers.insert(
                d_id,
                LayerSurface {
                    id: d_id,
                    surface: dock_surface,
                    output: output_id,
                    layer: LayerZ::Top,
                    anchor: dock_anchor,
                    size: dock_size,
                    margin: [0.0; 4],
                    exclusive_zone: dock_excl,
                    keyboard: KeyboardInteractivity::None,
                    visible: true,
                },
            );
            self.wm.layers.insert(
                map_id,
                LayerSurface {
                    id: map_id,
                    surface: minimap_surface,
                    output: output_id,
                    layer: LayerZ::Overlay,
                    anchor: LayerAnchor {
                        top: false,
                        bottom: true,
                        left: false,
                        right: true,
                    },
                    size: (240.0, 128.0),
                    margin: [0.0, 12.0, 12.0, 0.0],
                    exclusive_zone: 0.0,
                    keyboard: KeyboardInteractivity::None,
                    visible: self.dock.config().minimap_visible,
                },
            );
            self.wm.relayout_all();
            dock_id = Some(d_id);
            minimap_id = Some(map_id);
        }

        let ids = OutputHudIds {
            dock: dock_id.expect("dock layer id"),
            minimap: minimap_id.expect("minimap layer id"),
        };
        sync_output_dock_and_minimap_layers(
            &mut self.wm,
            ids.dock,
            ids.minimap,
            self.dock.config(),
        );
        self.output_huds.insert(output_id, ids);
    }

    pub(super) fn sync_dock_layers_all(&mut self) {
        let cfg = self.dock.config().clone();
        self.live_config.dock = cfg.clone();
        let hud_ids: Vec<OutputHudIds> = self.output_huds.values().copied().collect();
        for ids in hud_ids {
            sync_output_dock_and_minimap_layers(&mut self.wm, ids.dock, ids.minimap, &cfg);
        }
    }

    pub(super) fn dock_hit_region_for(&self, output_id: OutputId) -> Option<(Rect2D, UiDrawList)> {
        let ids = self.output_huds.get(&output_id)?;
        let regions = self.hud_hit_regions.get(&output_id)?;
        regions
            .iter()
            .find(|r| r.layer_id == ids.dock)
            .map(|r| (r.rect, r.draw_list.clone()))
    }

    pub(super) fn apply_dock_actions(
        &mut self,
        event_loop: &ActiveEventLoop,
        output_id: OutputId,
        actions: Vec<DockAction>,
        config_mutated: bool,
    ) {
        if config_mutated {
            self.sync_dock_layers_all();
            self.mark_state_dirty();
        }
        for action in actions {
            if !matches!(action, DockAction::KillHidden(_))
                && matches!(
                    self.kill_arm.armed_target(Instant::now()),
                    Some(ArmedKillTarget::HiddenTerminal(_))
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
                DockAction::FocusSurface(win_id) => {
                    self.dispatch_wm_action(WmAction::FocusWindow(win_id));
                    if self.wm.is_floating_window(win_id) {
                        self.dispatch_wm_action(WmAction::RaiseFloating(win_id));
                    }
                }
                DockAction::CloseSurface(win_id) => {
                    self.dispatch_wm_action(WmAction::CloseWindow(win_id));
                }
                DockAction::AttachHidden(termd_id) => {
                    self.attach_hidden_terminal(&termd_id);
                }
                DockAction::KillHidden(termd_id) => {
                    self.trigger_kill_hidden_terminal(&termd_id);
                }
                DockAction::ToggleCollapse
                | DockAction::FlipSide
                | DockAction::SetSide(_)
                | DockAction::SetWidth(_)
                | DockAction::ToggleMinimap => {}
                DockAction::ToggleFitAllOverview => {
                    self.dispatch_wm_action(WmAction::ToggleFitAllOverview);
                }
                DockAction::ToggleSettings => {
                    self.dispatch_host_key_command(
                        event_loop,
                        output_id,
                        HostKeyCommand::ToggleSettings,
                    );
                }
                DockAction::SpawnTerminal => {
                    self.dispatch_host_key_command(
                        event_loop,
                        output_id,
                        HostKeyCommand::SpawnTerminal,
                    );
                }
                DockAction::SpawnRepoScene => {
                    self.dispatch_host_key_command(
                        event_loop,
                        output_id,
                        HostKeyCommand::SpawnRepoScene,
                    );
                }
                DockAction::TogglePalette => {
                    self.dispatch_host_key_command(
                        event_loop,
                        output_id,
                        HostKeyCommand::TogglePalette,
                    );
                }
            }
        }
    }

    pub(super) fn open_palette_with_prefix(&mut self, output_id: OutputId, prefix: Option<&str>) {
        let _ = self.kill_arm.cancel();
        if self.drag.is_active() {
            self.drag.cancel();
            self.set_output_cursor(output_id, CursorIcon::Default);
        }
        if self.dock.clear_interaction() {
            self.set_output_cursor(output_id, CursorIcon::Default);
        }
        self.settings.on_blur();
        self.hydrate_palette();
        match prefix {
            Some(p) => self.palette.open_prefilled(p),
            None => self.palette.open(),
        }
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
    ) -> Vec<(LayerSurfaceId, Rect2D, UiDrawList)> {
        let Some(out) = self.wm.outputs.get(&output_id) else {
            return Vec::new();
        };
        let (_working_area, placed_layers) = self.wm.layers_for_output(output_id);
        let hud_ids = self.output_huds.get(&output_id).copied();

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
                let urgent = ws
                    .layout
                    .windows()
                    .into_iter()
                    .chain(ws.floating.iter().copied())
                    .any(|wid| self.wm.windows.get(&wid).is_some_and(|w| w.flags.urgent));
                Some((
                    ws.id.0,
                    ws.name.clone(),
                    *ws_id == out.active_workspace,
                    urgent,
                ))
            })
            .collect();

        let now = Instant::now();
        let mut surfaces = collect_dock_surfaces(&self.wm, output_id, |win| {
            let provider = self.providers.get(&win.surface);
            let kind = provider_kind_badge(provider, &win.app_id);
            let badge = local_terminal_badge(&self.fleet, provider, &win.title);
            (kind, badge)
        });
        for entry in &mut surfaces {
            entry.kill_armed_progress = self
                .kill_arm
                .window_progress(WindowId(entry.window_id), now);
        }
        let total_surfaces = surfaces.len();
        let hidden_terminals = self.build_hidden_terminal_entries(now);
        let total_hidden = hidden_terminals.len();

        let dock_cfg = self.dock.config().clone();
        let dock_model = DockSidebarModel {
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
            surface_scroll: self.dock.surface_scroll(),
            hidden_terminals,
            hidden_scroll: self.dock.hidden_scroll(),
            moving: self.dock.is_moving(),
            resizing: self.dock.is_resizing(),
        };

        let minimap_workspaces: Vec<MinimapWorkspace> = out
            .workspaces
            .iter()
            .filter_map(|ws_id| {
                let ws = self.wm.workspaces.get(ws_id)?;
                let windows = ws
                    .layout
                    .windows()
                    .into_iter()
                    .chain(ws.floating.iter().copied())
                    .filter_map(|wid| {
                        let w = self.wm.windows.get(&wid)?;
                        Some(MinimapWindow {
                            window_id: wid.0,
                            rect: [
                                w.local_rect.x,
                                w.local_rect.y,
                                w.local_rect.width,
                                w.local_rect.height,
                            ],
                            focused: w.flags.focused,
                            urgent: w.flags.urgent,
                        })
                    })
                    .collect();
                Some(MinimapWorkspace {
                    workspace_id: ws.id.0,
                    name: ws.name.clone(),
                    active: *ws_id == out.active_workspace,
                    view_offset: ws.view_offset,
                    view_width: out.logical_size.0,
                    windows,
                })
            })
            .collect();
        let minimap_model = MinimapModel {
            workspaces: minimap_workspaces,
        };

        let mut built = Vec::with_capacity(placed_layers.len());
        for placed in placed_layers {
            if !matches!(placed.layer, LayerZ::Top | LayerZ::Overlay) {
                continue;
            }
            let dl = if hud_ids.is_some_and(|ids| ids.dock == placed.id) {
                if dock_cfg.collapsed {
                    self.dock_surface_bounds
                        .insert(output_id, (total_surfaces, 0));
                    self.dock_hidden_bounds.insert(output_id, (total_hidden, 0));
                    build_dock_collapsed_tab(
                        dock_cfg.side,
                        dock_model.notice.is_some(),
                        (placed.rect.width, placed.rect.height),
                        &self.theme,
                    )
                } else {
                    let (dl, caps) = build_dock_sidebar_with_capacities(
                        &dock_model,
                        (placed.rect.width, placed.rect.height),
                        &self.theme,
                    );
                    self.dock_surface_bounds
                        .insert(output_id, (total_surfaces, caps.open_surfaces));
                    self.dock_hidden_bounds
                        .insert(output_id, (total_hidden, caps.hidden_terminals));
                    self.dock.clamp_scroll(total_surfaces, caps.open_surfaces);
                    self.dock
                        .clamp_hidden_scroll(total_hidden, caps.hidden_terminals);
                    dl
                }
            } else if hud_ids.is_some_and(|ids| ids.minimap == placed.id) {
                self.ui_plugins.build_minimap(
                    &minimap_model,
                    (placed.rect.width, placed.rect.height),
                    &self.theme,
                )
            } else {
                UiDrawList::new(placed.rect.width, placed.rect.height)
            };
            built.push((placed.id, placed.rect, dl));
        }

        // Top-of-stack overlays on the active output:
        // PerfHud -> live UiTemplates -> floating Settings window -> Command Palette (topmost).
        let active_output = self.active_overlay_output();

        // Native `glyph-ui` PerfHud card (`Mod+F1` / `SetDebugOverlay { perf_hud: true }`).
        if self.debug_overlay.perf_hud && active_output == Some(output_id) {
            let inputs = self.build_inspect_inputs_readonly();
            let telemetry = self.build_inspect_telemetry();
            let perf_model = self.metrics.build_perf_hud_model(&inputs, &telemetry);
            let dl = self
                .ui_plugins
                .build_perf_hud(&perf_model, out.logical_size, &self.theme);
            self.perf_hud_draws.insert(output_id, dl.clone());
            built.push((
                self.perf_hud_layer,
                Rect2D::new(0.0, 0.0, out.logical_size.0, out.logical_size.1),
                dl,
            ));
        } else {
            self.perf_hud_draws.remove(&output_id);
        }

        // Live declarative `UiTemplate` overlay cards (Tier 3a).
        if !self.templates.is_empty() && active_output == Some(output_id) {
            let output_size = out.logical_size;
            let inspect_json = self.build_inspect_json(true);
            let mut rendered = Vec::with_capacity(self.templates.len());
            for (id, (layer_id, tpl)) in &self.templates {
                match tpl.render(&inspect_json, output_size, &self.theme) {
                    Ok(Some((rect, dl))) => {
                        let r = Rect2D::new(rect[0], rect[1], rect[2], rect[3]);
                        built.push((*layer_id, r, dl.clone()));
                        rendered.push(RenderedTemplate {
                            id: id.clone(),
                            layer_id: *layer_id,
                            rect: r,
                            draw_list: dl,
                        });
                    }
                    Ok(None) => {}
                    Err(err) => {
                        log::warn!("glyph-host: template '{id}' render failed: {err}");
                    }
                }
            }
            if rendered.is_empty() {
                self.template_draws.remove(&output_id);
            } else {
                self.template_draws.insert(output_id, rendered);
            }
        } else {
            self.template_draws.remove(&output_id);
        }

        // Native floating two-pane Stage Settings window (`Mod+,`).
        if self.settings.is_open() && active_output == Some(output_id) {
            let (rect, dl) = self.settings.build_draw_list(
                out.logical_size,
                &self.live_config,
                &self.keybinds,
                &self.theme,
                self.config_path.as_deref(),
            );
            built.push((self.settings_layer, rect, dl));
        }

        // Command palette: topmost modal overlay, centered on the active output.
        if self.palette.is_open() && active_output == Some(output_id) {
            let rect = palette_rect(out.logical_size);
            let dl = self.ui_plugins.build_palette(
                &self.palette.model(),
                (rect.width, rect.height),
                &self.theme,
            );
            built.push((self.palette_layer, rect, dl));
        }
        self.flush_plugin_runtime_events();
        built
    }

    pub(super) fn active_overlay_output(&self) -> Option<OutputId> {
        self.wm
            .seat
            .active_output
            .or_else(|| self.screens.output_ids().first().copied())
    }

    pub(super) fn status_bar_notice(&self) -> Option<(String, [f32; 4])> {
        let now = Instant::now();
        if let Some(target) = self.kill_arm.armed_target(now) {
            let secs = self.kill_arm.remaining_secs_ceil(now).unwrap_or(1);
            let label = match target {
                ArmedKillTarget::Window(_) => {
                    let shortcut = self.keybinds.display_for(KeybindAction::KillFocused);
                    format!("KILL: {shortcut} ({secs}s)")
                }
                ArmedKillTarget::HiddenTerminal(_) => format!("KILL HIDDEN: × ({secs}s)"),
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
        if self.config_error.is_some() {
            return Some(("CFG ERR".to_owned(), [0.96, 0.68, 0.24, 1.0]));
        }
        if let Some(transient) = self.diagnostics.notice() {
            return Some(transient);
        }
        let best_probe = self
            .probes
            .values()
            .filter(|p| p.active && !p.label.trim().is_empty())
            .max_by_key(|p| match p.compiled.rule().severity {
                ProbeSeverity::Error => 3u8,
                ProbeSeverity::Warn => 2u8,
                ProbeSeverity::Info => 1u8,
            });
        if let Some(p) = best_probe {
            let mut text = p.label.trim().to_owned();
            if text.chars().count() > 24 {
                text = text.chars().take(23).collect::<String>() + "…";
            }
            return Some((text, p.color));
        }
        None
    }
}
