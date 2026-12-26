//! Fleet Spawn Modal lifecycle and bus-native `OP_SPAWN` agent spawning into Stage viewports.

use std::path::{Path, PathBuf};

use glyph_wm::{OutputId, SplitPlacement};
use term_session::Target;

use super::{group_key, TERM_ERR};
use crate::app::StageApp;
use crate::fleet_bridge::FleetHostInfo;
use crate::fleet_spawn::{
    discover_local_repo_chips, suggest_unique_agent_name, PendingAgentSpawn, PreparedAgentSpawn,
};
use crate::metrics::NOTICE_ACTION_WARN_COLOR;
use crate::providers::terminal::resolve_bus_stream_socket;
use crate::providers::HostProvider;
use crate::spawn_modal::{ShellSpawnSubmit, SpawnModalOutcome};

impl StageApp {
    /// Open Stage's native Fleet Spawn Modal pre-populated with live fleet hosts, cached roster,
    /// focused terminal CWD + quick repo chips, and a non-colliding agent name suggestion.
    pub(in crate::app) fn open_spawn_modal(
        &mut self,
        output_id: Option<OutputId>,
        mode: glyph_ui::SpawnMode,
        initial_host: Option<&str>,
    ) {
        self.close_palette();
        self.close_context_menu();
        self.settings.on_blur();
        self.guide.on_blur();
        self.viewer.on_blur();
        self.dismiss_grabbing_popups_except(None);
        self.leave_hover();
        self.fleet.request_refresh();
        self.modal_outputs.spawn_modal = output_id.or_else(|| self.active_control_output());

        let home_dir = std::env::var_os("HOME").map(PathBuf::from);
        let focused_cwd = self.focused_terminal_cwd();
        let open_cwds = self.collect_open_local_cwds(focused_cwd.as_deref());
        let cwd_chips = discover_local_repo_chips(&open_cwds, home_dir.as_deref());
        let local_default_cwd = focused_cwd
            .as_deref()
            .map(|p| crate::fleet_spawn::abbreviate_home_path(Path::new(p), home_dir.as_deref()))
            .or_else(|| {
                home_dir
                    .as_deref()
                    .filter(|h| h.join("dev").is_dir())
                    .map(|_| "~/dev".to_owned())
            })
            .unwrap_or_else(|| "~".to_owned());

        let stem = focused_cwd.as_deref().and_then(|p| {
            Path::new(p)
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.is_empty())
        });
        let mut taken: Vec<String> = self
            .fleet
            .live_agents()
            .into_iter()
            .map(|a| a.name)
            .collect();
        for p in self.providers.values() {
            if let HostProvider::Terminal(t) = p {
                taken.push(t.id().to_owned());
            }
        }
        let placeholder = suggest_unique_agent_name(stem, &taken);
        let hosts = self.collect_spawn_modal_hosts();
        let local_default_ns = group_key(&self.terms.local);

        let roster = self.fleet.roster();
        self.spawn_modal.open(
            mode,
            initial_host,
            hosts,
            &roster,
            self.fleet.roster_loading(),
            self.fleet.roster_error(),
            local_default_cwd,
            cwd_chips,
            local_default_ns,
            placeholder,
        );
        self.sync_macos_option_as_alt();
        self.screens.mark_redraw_all();
    }

    fn collect_open_local_cwds(&self, focused_first: Option<&str>) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(f) = focused_first {
            out.push(f.to_owned());
        }
        for p in self.providers.values() {
            if let HostProvider::Terminal(t) = p {
                if !matches!(t.target(), Target::BusStream { .. }) {
                    if let Some(pwd) = t.pwd() {
                        out.push(pwd.to_owned());
                    }
                }
            }
        }
        out
    }

    fn collect_spawn_modal_hosts(&self) -> Vec<FleetHostInfo> {
        let mut hosts = self.fleet.hosts();
        let local_ns_list: Vec<String> = std::iter::once(&self.terms.local)
            .chain(self.terms.snapshot().namespaces.keys())
            .filter_map(|t| match t {
                Target::Namespace(ns) | Target::NamespaceIn { ns, .. } => Some(ns.clone()),
                _ => None,
            })
            .collect();
        if let Some(local) = hosts.iter_mut().find(|h| h.is_local) {
            for ns in local_ns_list {
                if !local.termd_namespaces.contains(&ns) {
                    local.termd_namespaces.push(ns);
                }
            }
        } else {
            let local_name = self
                .local_host_name()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "local".to_owned());
            hosts.insert(
                0,
                FleetHostInfo {
                    name: local_name,
                    is_local: true,
                    up: true,
                    termd_namespaces: local_ns_list,
                },
            );
        }
        hosts
    }

    /// Push fresh live fleet hosts & roster results into the open Spawn Modal.
    pub(in crate::app) fn sync_spawn_modal_live_data(&mut self) {
        if !self.spawn_modal.is_open() {
            return;
        }
        let hosts = self.collect_spawn_modal_hosts();
        let roster = self.fleet.roster();
        self.spawn_modal.sync_live_data(
            hosts,
            &roster,
            self.fleet.roster_loading(),
            self.fleet.roster_error(),
        );
        self.screens.mark_redraw_all();
    }

    /// Apply one [`SpawnModalOutcome`] produced by keyboard or pointer interaction.
    pub(in crate::app) fn apply_spawn_modal_outcome(&mut self, outcome: SpawnModalOutcome) {
        match outcome {
            SpawnModalOutcome::Ignored => {}
            SpawnModalOutcome::Redraw => {
                self.screens.mark_redraw_all();
            }
            SpawnModalOutcome::Closed => {
                self.modal_outputs.spawn_modal = None;
                self.spawn_modal_pointer_captured = false;
                self.sync_macos_option_as_alt();
                self.screens.mark_redraw_all();
            }
            SpawnModalOutcome::RefreshRoster => {
                self.fleet.request_refresh();
                self.sync_spawn_modal_live_data();
            }
            SpawnModalOutcome::SubmitAgent(prepared) => {
                self.modal_outputs.spawn_modal = None;
                self.spawn_modal_pointer_captured = false;
                self.sync_macos_option_as_alt();
                self.mark_state_dirty();
                self.spawn_fleet_agent_into_viewport(prepared);
                self.drain_wm_effects();
                self.screens.mark_redraw_all();
            }
            SpawnModalOutcome::SubmitShell(shell) => {
                self.modal_outputs.spawn_modal = None;
                self.spawn_modal_pointer_captured = false;
                self.sync_macos_option_as_alt();
                self.apply_shell_spawn_submit(shell);
                self.drain_wm_effects();
                self.screens.mark_redraw_all();
            }
        }
    }

    fn apply_shell_spawn_submit(&mut self, shell: ShellSpawnSubmit) {
        let res = if shell.is_local {
            let target = Target::namespace(&shell.namespace);
            self.spawn_terminal_with_placement_in(
                None,
                shell.command,
                shell.cwd,
                SplitPlacement::Default,
                target,
            )
        } else {
            let dest = format!("{}/{}", shell.host, shell.namespace);
            self.spawn_remote_tty_window_with_cwd(&dest, shell.command, shell.cwd, None)
        };
        if let Err(err) = res {
            self.record_diagnostic_error("terminal", TERM_ERR, err);
        }
    }

    /// Spawn a fleet agent (`OP_SPAWN` over `control.sock`) directly into a focused waiting pane
    /// in the active viewport, seamlessly attaching `agent-<name>` once `g3d-termd` creates it.
    pub(in crate::app) fn spawn_fleet_agent_into_viewport(&mut self, prepared: PreparedAgentSpawn) {
        let target = if prepared.is_local {
            Target::namespace("agents")
        } else {
            let Some(sock) = resolve_bus_stream_socket(self.fleet.stream_socket()) else {
                self.record_diagnostic_error(
                    "fleet",
                    "SPAWN ERR",
                    "no local bus stream.sock found for remote agent spawn",
                );
                return;
            };
            Target::bus_stream(sock, &prepared.host_label, "agents")
        };
        let agent_name = prepared.request.name.clone();
        let term_id = format!("agent-{agent_name}");

        // Deduplicate if an open pane for `(target, agent-<name>)` already exists.
        if let Some(existing_sid) = self.terminal_surface(&target, &term_id) {
            if let Some(&win_id) = self.wm.surface_window.get(&existing_sid) {
                self.focus_and_raise(win_id);
            }
            self.record_diagnostic_notice(
                "warn",
                "fleet",
                format!("{agent_name} already open"),
                format!("agent '{agent_name}' already has an open pane"),
                NOTICE_ACTION_WARN_COLOR,
            );
            return;
        }

        let title = if prepared.is_local {
            agent_name.clone()
        } else {
            format!("{agent_name}@{}", prepared.host_label)
        };
        let why = format!("Spawning {agent_name} on {}...", prepared.host_label);
        let Some((_, sid)) = self.open_terminal_window(
            target.clone(),
            term_id.clone(),
            Some(title),
            &why,
            SplitPlacement::Default,
            true,
        ) else {
            self.record_diagnostic_error(
                "fleet",
                "SPAWN ERR",
                "no active workspace available to host spawned agent",
            );
            return;
        };
        self.terms.pending_agent_spawns.insert(sid);
        let label = format!("spawning {agent_name}@{}...", prepared.host_label);
        self.record_diagnostic_notice(
            "info",
            "fleet",
            &label,
            label.clone(),
            [0.24, 0.78, 0.96, 1.0],
        );

        match self.fleet.spawn_agent(&prepared.request) {
            Ok(ticket) => {
                self.pending_agent_spawns.insert(
                    ticket,
                    PendingAgentSpawn {
                        surface_id: Some(sid),
                        target: Some(target),
                        term_id,
                        name: agent_name,
                        host_label: prepared.host_label,
                        is_live_guest: false,
                    },
                );
            }
            Err(err) => {
                self.terms.pending_agent_spawns.remove(&sid);
                self.terms.failed_agent_spawns.insert(sid);
                if let Some(term) = self.terminal_mut(sid) {
                    term.wait(&format!("Spawn failed: {err}"));
                }
                self.record_diagnostic_error("fleet", "SPAWN ERR", err);
            }
        }
    }

    /// Handle one completed `OP_SPAWN` RPC reply received through `FleetBridge::take_replies`.
    pub(in crate::app) fn handle_agent_spawn_reply(
        &mut self,
        pending: PendingAgentSpawn,
        reply: &fleet_client::Reply,
    ) {
        let PendingAgentSpawn {
            surface_id,
            target,
            term_id,
            name,
            host_label,
            is_live_guest: _,
        } = pending;
        if let Some(sid) = surface_id {
            self.terms.pending_agent_spawns.remove(&sid);
        }
        match fleet_client::decode_spawn_reply(reply) {
            Ok(resp) => {
                let needs_prompt = resp.status.as_deref().is_some_and(|st| {
                    let s = st.trim();
                    s.eq_ignore_ascii_case("waiting")
                        || s.eq_ignore_ascii_case("auth")
                        || s.eq_ignore_ascii_case("login")
                });
                if let (Some(sid), Some(target)) = (surface_id, target) {
                    if self.providers.contains_key(&sid) {
                        if let Some(term) = self.terminal_mut(sid) {
                            term.wait(if needs_prompt {
                                "attaching (sign-in / prompt required)"
                            } else {
                                "attaching"
                            });
                        }
                        let pace_hz = Some(self.pace_hz_for_surface(sid));
                        let ticket = self.terms.dir.attach_with_pace(&target, &term_id, pace_hz);
                        self.terms.requests.insert(ticket, sid);
                    }
                }
                self.terms.dir.refresh();
                self.fleet.request_refresh();
                if needs_prompt {
                    self.record_diagnostic_notice(
                        "warn",
                        "fleet",
                        format!("{name}: prompt needed"),
                        format!("spawned {name}@{host_label} (waiting for sign-in / prompt)"),
                        NOTICE_ACTION_WARN_COLOR,
                    );
                } else {
                    self.dismiss_transient_notice_on_user_action();
                }
            }
            Err(err) => {
                let attachable = err.contains("Select login method")
                    || err.contains("sign-in")
                    || err.contains("agent attach");
                if attachable {
                    if let (Some(sid), Some(target)) = (surface_id, target) {
                        if self.providers.contains_key(&sid) {
                            if let Some(term) = self.terminal_mut(sid) {
                                term.wait("attaching (sign-in required)");
                            }
                            let pace_hz = Some(self.pace_hz_for_surface(sid));
                            let ticket =
                                self.terms.dir.attach_with_pace(&target, &term_id, pace_hz);
                            self.terms.requests.insert(ticket, sid);
                        }
                    }
                    self.terms.dir.refresh();
                    self.fleet.request_refresh();
                    self.record_diagnostic_notice(
                        "warn",
                        "fleet",
                        format!("{name}: sign-in needed"),
                        format!("spawned {name}@{host_label} (sign-in needed): {err}"),
                        NOTICE_ACTION_WARN_COLOR,
                    );
                } else {
                    if let Some(sid) = surface_id {
                        if self.providers.contains_key(&sid) {
                            self.terms.failed_agent_spawns.insert(sid);
                            if let Some(term) = self.terminal_mut(sid) {
                                term.wait(&format!("Spawn failed: {err}"));
                            }
                        }
                    }
                    self.record_diagnostic_error(
                        "fleet",
                        "SPAWN ERR",
                        format!("spawn {name}@{host_label} failed: {err}"),
                    );
                }
            }
        }
        self.screens.mark_redraw_all();
    }
}
