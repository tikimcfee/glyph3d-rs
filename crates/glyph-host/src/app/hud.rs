//! Dock, HUD, palette and settings layers, and the notices they show.
//!
//! Cohesive submodules split the subsystem by concern:
//! - `dock`: dock layer layout/sync, dock action dispatch, sidebar model,
//!   and dock cache-key hashing.
//! - `layers`: per-output HUD draw-list assembly, empty-viewport cue, minimap model/cache, and
//!   top-of-stack overlay composition.

mod dock;
mod layers;
mod minimap;
#[cfg(test)]
mod tests_dock;

use super::*;
use crate::metrics::{NOTICE_ACTION_ERROR_COLOR, NOTICE_ACTION_WARN_COLOR};

#[derive(Clone, Copy, Debug)]
pub(super) struct OutputHudIds {
    pub(super) dock: LayerSurfaceId,
    pub(super) minimap: LayerSurfaceId,
}

impl StageApp {
    pub(super) fn hydrate_palette_dynamic(&mut self) {
        self.palette_live_dirty = false;
        let mut dynamic: Vec<(PaletteCommand, Option<String>)> = Vec::new();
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
        let active_output = self.active_overlay_output();
        let home = std::env::var("HOME").ok();

        // 1. Every open terminal and content pane across workspaces (agents, shells, remote
        //    terminals, agent chats, 3D repos, Wayland apps, streams, tabs, floats).
        dynamic.extend(collect_open_pane_palette_jumps(
            &self.wm,
            &self.providers,
            &agents,
            active_output,
            home.as_deref(),
        ));

        // 2. Detached / hidden live `g3d-termd` terminals (local & remote) not currently open.
        let terms_snapshot = self.terms.snapshot();
        dynamic.extend(collect_hidden_terminal_palette_jumps(
            terms_snapshot,
            |target, id| self.terminal_surface(target, id).is_some(),
            &agents,
            home.as_deref(),
        ));

        // 3. Workspaces on the active output (`#workspaces` scope).
        dynamic.extend(collect_workspace_palette_jumps(&self.wm, active_output));

        if self.fleet.is_enabled() {
            let hosts = self.fleet.hosts();
            let first_remote = hosts
                .iter()
                .find(|h| !h.is_local && h.up)
                .map(|h| h.name.clone());
            dynamic.push((
                PaletteCommand {
                    label: "Spawn Agent…".to_owned(),
                    shortcut: "fleet".to_owned(),
                    command: HostKeyCommand::OpenSpawnModal {
                        mode: Some(glyph_ui::SpawnMode::Agent),
                        host: None,
                    },
                },
                None,
            ));
            dynamic.push((
                PaletteCommand {
                    label: "Spawn Remote Shell…".to_owned(),
                    shortcut: "fleet".to_owned(),
                    command: HostKeyCommand::OpenSpawnModal {
                        mode: Some(glyph_ui::SpawnMode::Shell),
                        host: first_remote,
                    },
                },
                None,
            ));
            for h in hosts.iter().filter(|h| !h.is_local && h.up) {
                dynamic.push((
                    PaletteCommand {
                        label: format!("Spawn Agent on {}…", h.name),
                        shortcut: "remote".to_owned(),
                        command: HostKeyCommand::OpenSpawnModal {
                            mode: Some(glyph_ui::SpawnMode::Agent),
                            host: Some(h.name.clone()),
                        },
                    },
                    None,
                ));
                dynamic.push((
                    PaletteCommand {
                        label: format!("Open Shell on {}…", h.name),
                        shortcut: "remote".to_owned(),
                        command: HostKeyCommand::OpenSpawnModal {
                            mode: Some(glyph_ui::SpawnMode::Shell),
                            host: Some(h.name.clone()),
                        },
                    },
                    None,
                ));
                dynamic.push((
                    PaletteCommand {
                        label: format!("Stream Desktop from {}", h.name),
                        shortcut: "desk".to_owned(),
                        command: HostKeyCommand::ConnectRemoteStream(format!("desk://{}", h.name)),
                    },
                    None,
                ));
                dynamic.push((
                    PaletteCommand {
                        label: format!("Stream Virtual Monitor from {}", h.name),
                        shortcut: "virt".to_owned(),
                        command: HostKeyCommand::ConnectRemoteStream(format!(
                            "desk://{}/virtual",
                            h.name
                        )),
                    },
                    None,
                ));
            }
        }
        if !self.desk_audio.is_empty() {
            let label = if self.desk_audio_muted {
                "Unmute Remote Desktop Audio".to_owned()
            } else {
                "Mute Remote Desktop Audio".to_owned()
            };
            dynamic.push((
                PaletteCommand {
                    label,
                    shortcut: "audio".to_owned(),
                    command: HostKeyCommand::ToggleRemoteAudioMute,
                },
                None,
            ));
        }
        for info in self.launcher.list_running() {
            dynamic.push((running_app_command(&info), None));
        }
        // Stopping a group is two-step: choose it twice within 3 s.
        for (target, state) in &terms_snapshot.namespaces {
            if let term_session::NsState::Live(terms) = state {
                let key = terminals::group_key(target);
                let unit = if terms.len() == 1 {
                    "terminal"
                } else {
                    "terminals"
                };
                dynamic.push((
                    PaletteCommand {
                        label: format!("Stop group: {key} ({} {unit})", terms.len()),
                        shortcut: "stop".to_owned(),
                        command: HostKeyCommand::StopGroup(key),
                    },
                    None,
                ));
            }
        }
        self.palette.set_dynamic_entries(dynamic);
    }

    pub(super) fn hydrate_palette(&mut self) {
        let apps = self.launcher.ensure_loaded().to_vec();
        self.palette.set_launcher_apps(&apps);
        self.hydrate_palette_dynamic();
        self.fleet.request_refresh();
        self.refresh_groups();
    }

    /// Act on a palette outcome; returns `true` when the event was the palette's.
    pub(super) fn apply_palette_outcome(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        output_id: OutputId,
        outcome: PaletteOutcome,
    ) {
        if !self.palette.is_open() {
            self.modal_outputs.palette = None;
        }
        match outcome {
            PaletteOutcome::Execute(cmd) => {
                self.mark_state_dirty();
                self.dismiss_transient_notice_on_user_action();
                self.dispatch_host_key_command(event_loop, output_id, cmd);
            }
            PaletteOutcome::Closed => {
                self.modal_outputs.palette = None;
                self.dismiss_transient_notice_on_user_action();
                self.screens.mark_redraw_all();
            }
            PaletteOutcome::Updated => {
                self.screens.mark_redraw(output_id);
            }
            PaletteOutcome::Rename { key, label } => {
                self.modal_outputs.palette = None;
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
            SettingsOutcome::Redraw => {
                self.screens.mark_redraw_all();
            }
            SettingsOutcome::Closed => {
                self.modal_outputs.settings = None;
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

    pub(super) fn open_palette_with_prefix(&mut self, output_id: OutputId, prefix: Option<&str>) {
        self.prepare_palette_open(output_id);
        match prefix {
            Some(p) => self.palette.open_prefilled(p),
            None => self.palette.open(),
        }
        self.modal_outputs.palette = Some(output_id);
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
        let (dock_was_active, dock_committed) = self
            .dock_for_mut(output_id)
            .map_or((false, false), DockController::clear_interaction);
        if dock_was_active {
            self.set_output_cursor(output_id, CursorIcon::Default);
        }
        if dock_committed {
            self.commit_dock_config_for(output_id);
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
