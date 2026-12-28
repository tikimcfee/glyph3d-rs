//! Dock layer installation & width sync, dock action dispatch, resident Apps tab actions,
//! sidebar model building, and dock draw-list cache-key hashing.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Instant;

use glyph_live_api::HookKind;
use glyph_port::{validate_live_name, WmEvent};
use glyph_ui::DockTab;
use glyph_wm::{CameraProjection, OutputId, SurfaceId, WindowId, WmAction, WmState};
use winit::event_loop::ActiveEventLoop;

use super::OutputHudIds;
use crate::app::output::{DockCacheKey, OutputState};
use crate::app::terminals::local_terminal_badge_with_view;
use crate::app::{
    collect_dock_surfaces, dock_layer_layout, provider_kind_badge,
    sync_output_dock_and_minimap_layers, ArmedBy, ArmedKillTarget, DockAction, DockLiveAppEntry,
    DockLiveSummary, DockSidebarModel, KeyboardInteractivity, LayerAnchor, LayerZ, Rect2D,
    StageApp,
};
use crate::dock::{DockConfig, DockController};
use crate::input::HostKeyCommand;
use crate::metrics::NOTICE_ACTION_WARN_COLOR;
use crate::providers::HostProvider;

/// Read-only view over WM windows and host providers used to hash dock-visible state into a
/// [`DockCacheKey`] signature without heap allocations.
struct DockCacheHasher<'a> {
    wm: &'a WmState,
    providers: &'a HashMap<SurfaceId, HostProvider>,
}

impl<'a> DockCacheHasher<'a> {
    fn new(wm: &'a WmState, providers: &'a HashMap<SurfaceId, HostProvider>) -> Self {
        Self { wm, providers }
    }

    fn hash_window(&self, h: &mut DefaultHasher, wid: WindowId) {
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
                Some(HostProvider::AgentChat(_)) => 7u8.hash(h),
                None => 0u8.hash(h),
            }
        }
    }

    fn hash_primary_output(&self, h: &mut DefaultHasher, out: &glyph_wm::Output) {
        out.name.hash(h);
        out.active_workspace.0.hash(h);
        self.wm.windows.len().hash(h);
        out.workspaces.len().hash(h);
        for &ws_id in &out.workspaces {
            ws_id.0.hash(h);
            if let Some(ws) = self.wm.workspaces.get(&ws_id) {
                ws.name.hash(h);
                ws.layout
                    .for_each_window(&mut |wid| self.hash_window(h, wid));
                ws.floating.len().hash(h);
                for &wid in &ws.floating {
                    self.hash_window(h, wid);
                }
            }
        }
    }

    fn hash_other_outputs(&self, h: &mut DefaultHasher, output_id: OutputId) {
        if self.wm.outputs.len() <= 1 {
            return;
        }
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
                        .for_each_window(&mut |wid| self.hash_window(&mut oh, wid));
                    for &wid in &ws.floating {
                        self.hash_window(&mut oh, wid);
                    }
                }
            }
            let digest = oh.finish();
            other_xor ^= digest;
            other_sum = other_sum.wrapping_add(digest);
        }
        other_xor.hash(h);
        other_sum.hash(h);
    }
}

impl StageApp {
    pub(in crate::app) fn install_output_hud_layers(&mut self, output_id: OutputId) {
        let mut dock = DockController::new(self.live_config.dock.clone());
        dock.set_group_folds(self.default_dock_folds.clone());
        dock.set_collapsed_machines(self.default_dock_machine_folds.clone());
        self.install_output_hud_layers_with_dock(output_id, dock);
    }

    pub(in crate::app) fn install_output_hud_layers_with_dock(
        &mut self,
        output_id: OutputId,
        dock_ctrl: DockController,
    ) {
        let dock_surface = self.alloc_surface_id();
        let minimap_surface = self.alloc_surface_id();
        let viewport_w = self
            .wm
            .outputs
            .get(&output_id)
            .map_or(1600.0, |o| o.logical_size.0);
        let (dock_anchor, dock_size, dock_excl) = dock_layer_layout(dock_ctrl.config(), viewport_w);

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
            dock_ctrl.config(),
        );
        self.outputs
            .insert(output_id, OutputState::with_dock(ids, dock_ctrl));
    }

    /// Synchronize only `output_id`'s dock and minimap `LayerSurface`s from `output_id`'s own
    /// [`DockController`] (never mutating `self.live_config.dock` mid-drag/resize).
    pub(in crate::app) fn sync_dock_layer_for_output(&mut self, output_id: OutputId) {
        let Some((ids, cfg)) = self
            .outputs
            .get(&output_id)
            .map(|o| (o.hud, o.dock.config().clone()))
        else {
            return;
        };
        sync_output_dock_and_minimap_layers(&mut self.wm, ids.dock, ids.minimap, &cfg);
    }

    /// Synchronize every output's dock and minimap `LayerSurface`s from its own per-output
    /// [`DockController`].
    pub(in crate::app) fn sync_dock_layers_all(&mut self) {
        let entries: Vec<(OutputHudIds, DockConfig)> = self
            .outputs
            .values()
            .map(|o| (o.hud, o.dock.config().clone()))
            .collect();
        for (ids, cfg) in entries {
            sync_output_dock_and_minimap_layers(&mut self.wm, ids.dock, ids.minimap, &cfg);
        }
    }

    /// Update `output_id`'s dock `LayerSurface` geometry for an incoming `viewport_width` BEFORE
    /// `WmAction::ResizeOutput` runs so one OS resize emits at most one `ConfigureWindow` per
    /// surface even when `effective_dock_width` clamps.
    pub(in crate::app) fn sync_dock_layer_for_output_width(
        &mut self,
        output_id: OutputId,
        viewport_width: f32,
    ) {
        let Some((dock_id, cfg)) = self
            .outputs
            .get(&output_id)
            .map(|o| (o.hud.dock, o.dock.config().clone()))
        else {
            return;
        };
        let _ = crate::dock::sync_output_dock_layer_for_width(
            &mut self.wm,
            dock_id,
            &cfg,
            viewport_width,
        );
    }

    pub(in crate::app) fn apply_dock_actions(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        output_id: OutputId,
        actions: Vec<DockAction>,
        config_mutated: bool,
        config_committed: bool,
    ) {
        if config_committed {
            self.commit_dock_config_for(output_id);
        } else if config_mutated {
            self.sync_dock_layer_for_output(output_id);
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
                DockAction::FoldGroup(key) => self.toggle_group_fold(output_id, &key),
                DockAction::ToggleMachine(_) => {
                    if self.is_primary_output(output_id) {
                        if let Some(dock) = self.dock_for(output_id) {
                            self.default_dock_machine_folds = dock.collapsed_machines().clone();
                        }
                    }
                    self.mark_state_dirty();
                    self.screens.mark_redraw(output_id);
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
                DockAction::SetTab(_) => {
                    self.mark_state_dirty();
                    self.screens.mark_redraw(output_id);
                }
                DockAction::ToggleCollapse
                | DockAction::FlipSide
                | DockAction::SetSide(_)
                | DockAction::SetWidth(_)
                | DockAction::ToggleMinimap
                | DockAction::ToggleHiddenTerminals
                | DockAction::CycleGroupSort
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
    pub(in crate::app) fn spawn_mode_for_host(&self, host: &str) -> glyph_ui::SpawnMode {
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
    pub(in crate::app) fn apply_dock_live_action(&mut self, action: &DockAction) -> bool {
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

    fn dock_traffic_light_inset(&self, output_id: OutputId, dock_cfg: &DockConfig) -> f32 {
        if cfg!(target_os = "macos") && dock_cfg.side == glyph_ui::DockSide::Left {
            self.screens.traffic_light_inset_for(output_id)
        } else {
            0.0
        }
    }

    pub(super) fn compute_dock_cache_key(
        &self,
        out: &glyph_wm::Output,
        output_id: OutputId,
        dock_cfg: &DockConfig,
        rect: Rect2D,
    ) -> DockCacheKey {
        let mut h = DefaultHasher::new();
        let hasher = DockCacheHasher::new(&self.wm, &self.providers);
        hasher.hash_primary_output(&mut h, out);
        hasher.hash_other_outputs(&mut h, output_id);

        if let Some(dock) = self.dock_for(output_id) {
            dock.collapsed_machines().len().hash(&mut h);
            for host in dock.collapsed_machines() {
                host.hash(&mut h);
            }
            dock.group_folds().len().hash(&mut h);
            for (k, v) in dock.group_folds() {
                k.hash(&mut h);
                v.hash(&mut h);
            }
            dock.group_peeks().len().hash(&mut h);
            for k in dock.group_peeks() {
                k.hash(&mut h);
            }
        } else {
            self.default_dock_machine_folds.len().hash(&mut h);
            for host in &self.default_dock_machine_folds {
                host.hash(&mut h);
            }
            self.default_dock_folds.len().hash(&mut h);
            for (k, v) in &self.default_dock_folds {
                k.hash(&mut h);
                v.hash(&mut h);
            }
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

        let dock = self.dock_for(output_id);
        DockCacheKey {
            rect_bits: [rect.width.to_bits(), rect.height.to_bits()],
            collapsed: dock_cfg.collapsed,
            side: dock_cfg.side,
            minimap_visible: dock_cfg.minimap_visible,
            show_hidden_terminals: dock_cfg.show_hidden_terminals,
            group_sort: dock_cfg.group_sort,
            row_style: dock_cfg.row_style,
            hovered: dock.and_then(DockController::hovered).map(str::to_owned),
            active_tab: dock.map_or(DockTab::Workspace, DockController::active_tab),
            moving: dock.is_some_and(DockController::is_moving),
            resizing: dock.is_some_and(DockController::is_resizing),
            surface_scroll_bits: dock
                .map_or(0.0f32, DockController::surface_scroll_px)
                .to_bits(),
            hidden_scroll_bits: dock
                .map_or(0.0f32, DockController::hidden_scroll_px)
                .to_bits(),
            app_scroll_bits: dock.map_or(0.0f32, DockController::app_scroll_px).to_bits(),
            settings_open: self.settings_open_on(output_id),
            overview: out.overview,
            fit_all_overview: out.overview && out.overview_fit_all,
            projection: self.wm.projection,
            focused_window: self.wm.seat.keyboard_focus,
            terms_snapshot_ver: snap.version,
            fleet_gen: self.fleet.generation(),
            fleet_enabled: self.fleet.is_enabled(),
            config_gen: self.config_gen,
            plugin_gen: self.ui_plugins.plugin_gen(),
            traffic_light_inset_bits: self.dock_traffic_light_inset(output_id, dock_cfg).to_bits(),
            notice_sig,
            wm_and_dock_sig: h.finish(),
        }
    }

    #[cfg(test)]
    pub(super) fn dock_sidebar_model(
        &self,
        out: &glyph_wm::Output,
        output_id: OutputId,
        dock_cfg: &DockConfig,
    ) -> DockSidebarModel {
        let fleet_view = self.fleet.view();
        self.dock_sidebar_model_with_fleet(out, output_id, dock_cfg, &fleet_view)
    }

    pub(super) fn dock_sidebar_model_with_fleet(
        &self,
        out: &glyph_wm::Output,
        output_id: OutputId,
        dock_cfg: &DockConfig,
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

        let dock = self.dock_for(output_id);
        let active_tab = dock.map_or(DockTab::Workspace, DockController::active_tab);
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
                    .build_dock_group_entries_with_fleet(
                        Some(output_id),
                        now,
                        &terminal_windows,
                        dock_cfg,
                        fleet,
                    );
                (surfaces, hidden_terminals, hidden_terminal_count)
            } else {
                (Vec::new(), Vec::new(), 0)
            };

        let (live_summary, live_apps) = self.build_dock_live_section(active_tab);

        DockSidebarModel {
            side: dock_cfg.side,
            output_name: out.name.clone(),
            workspaces: workspaces_summary,
            focused_title,
            projection_label,
            overview: out.overview,
            fit_all_overview: out.overview && out.overview_fit_all,
            minimap_visible: dock_cfg.minimap_visible,
            settings_open: self.settings_open_on(output_id),
            window_count: self.wm.windows.len(),
            notice: self.status_bar_notice(),
            surfaces,
            surface_scroll_px: dock.map_or(0.0, DockController::surface_scroll_px),
            hidden_terminals,
            hidden_scroll_px: dock.map_or(0.0, DockController::hidden_scroll_px),
            show_hidden_terminals: dock_cfg.show_hidden_terminals,
            hidden_terminal_count,
            group_sort_label: dock_cfg.group_sort.label().to_owned(),
            row_style: dock_cfg.row_style,
            hovered: dock.and_then(DockController::hovered).map(str::to_owned),
            traffic_light_inset: self.dock_traffic_light_inset(output_id, dock_cfg),
            moving: dock.is_some_and(DockController::is_moving),
            resizing: dock.is_some_and(DockController::is_resizing),
            active_tab,
            live_summary,
            live_apps,
            live_app_scroll_px: dock.map_or(0.0, DockController::app_scroll_px),
            fleet_enabled: self.fleet.is_enabled(),
        }
    }

    fn build_dock_live_section(
        &self,
        active_tab: DockTab,
    ) -> (DockLiveSummary, Vec<DockLiveAppEntry>) {
        if active_tab == DockTab::Workspace && self.live.loaded_count() == 0 {
            return (
                DockLiveSummary {
                    live_runtime: crate::live::runtime::LiveRuntime::is_available(),
                    running_count: 0,
                    total_count: 0,
                    world_owner: None,
                    arrange_owner: None,
                    boot_errors: Vec::new(),
                },
                Vec::new(),
            );
        }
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
    }
}
