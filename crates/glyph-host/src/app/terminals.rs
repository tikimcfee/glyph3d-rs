//! Terminals and repo scenes: spawn, attach, hide and kill, plus the local agent badges
//! and the hidden-terminal list.

use super::*;

/// Compact dock/HUD notice pill label for a 3D Repo open error.
pub(super) fn repo_error_notice_label(err: &str) -> &'static str {
    let lower = err.to_ascii_lowercase();
    if lower.contains("home directory") {
        "REPO ERR: home dir"
    } else if lower.contains("filesystem root") {
        "REPO ERR: root dir"
    } else if lower.contains("preflight limit")
        || lower.contains("refused:")
        || lower.contains("budget")
    {
        "REPO ERR: too large"
    } else if lower.contains("not a directory") {
        "REPO ERR: bad path"
    } else if lower.contains("atlas") || lower.contains("emoji") {
        "REPO ERR: no atlas"
    } else {
        "REPO ERR"
    }
}

impl StageApp {
    /// `dest` is `<host>`, `<host>/<ns>` or `<host>/<ns>/<terminal_id>`, dialed through the
    /// local bus's `stream.sock`.
    pub(super) fn spawn_remote_tty_window(
        &mut self,
        dest: &str,
        command: Option<Vec<String>>,
        title: Option<String>,
    ) -> Result<(WindowId, SurfaceId), String> {
        let stream_sock = resolve_bus_stream_socket(self.fleet.stream_socket());
        let mut next_sid = self.next_surface_id;
        let provider = {
            let hub = self
                .terminal_hub
                .as_mut()
                .ok_or_else(|| "terminal hub not initialized".to_owned())?;
            spawn_remote_tty(
                hub,
                &mut || {
                    let id = SurfaceId(next_sid);
                    next_sid += 1;
                    id
                },
                dest,
                command,
                title,
                stream_sock,
            )?
        };
        self.next_surface_id = next_sid;
        self.register_provider_window(HostProvider::Terminal(Box::new(provider)), None)
            .ok_or_else(|| "no active workspace available to host remote tty".to_owned())
    }

    pub(super) fn register_provider_window(
        &mut self,
        provider: HostProvider,
        workspace: Option<WorkspaceId>,
    ) -> Option<(WindowId, SurfaceId)> {
        self.register_provider_window_split(provider, workspace, SplitPlacement::Default)
    }

    pub(super) fn register_provider_window_split(
        &mut self,
        provider: HostProvider,
        workspace: Option<WorkspaceId>,
        split: SplitPlacement,
    ) -> Option<(WindowId, SurfaceId)> {
        let meta = provider.as_provider().meta().clone();
        let sid = provider.as_provider().surface_id();
        let spec = WindowSpec {
            surface: sid,
            title: meta.title.clone(),
            app_id: meta.app_id,
            constraints: meta.constraints,
            initial_depth: meta.initial_depth,
            takes_key_focus: meta.takes_key_focus,
            workspace,
        };
        let win_id = self.wm.open_window_split(spec, split)?;
        self.providers.insert(sid, provider);
        self.mark_state_dirty();
        if let Some(ctrl) = &self.control_server {
            ctrl.broadcast_event(&WmEvent::WindowOpened {
                window: win_id,
                title: meta.title,
            });
        }
        Some((win_id, sid))
    }

    pub(super) fn focused_terminal_cwd(&self) -> Option<String> {
        let win_id = self.wm.seat.keyboard_focus?;
        let win = self.wm.windows.get(&win_id)?;
        match self.providers.get(&win.surface)? {
            HostProvider::Terminal(term) => {
                let live_pwd = term.pwd();
                let cached_cwd = term.termd_id().and_then(|id| {
                    self.cached_termd_list
                        .iter()
                        .find(|info| info.id == id)
                        .map(|info| info.cwd.as_str())
                });
                resolve_split_cwd_from_candidates(live_pwd, cached_cwd, None)
            }
            HostProvider::Scene3D(scene) => {
                resolve_split_cwd_from_candidates(None, None, Some(scene.repo_dir()))
            }
            HostProvider::Wayland(_)
            | HostProvider::ExternalRing(_)
            | HostProvider::RemoteStream(_) => None,
        }
    }

    pub(super) fn spawn_terminal(
        &mut self,
        title: Option<String>,
        command: Option<Vec<String>>,
    ) -> Result<(WindowId, SurfaceId), String> {
        self.spawn_terminal_with_placement(title, command, None, SplitPlacement::Default)
    }

    pub(super) fn spawn_terminal_with_placement(
        &mut self,
        title: Option<String>,
        command: Option<Vec<String>>,
        cwd: Option<String>,
        split: SplitPlacement,
    ) -> Result<(WindowId, SurfaceId), String> {
        let mut next_sid = self.next_surface_id;
        let provider = {
            let hub = self
                .terminal_hub
                .as_mut()
                .ok_or_else(|| "terminal hub not initialized".to_owned())?;
            hub.spawn_terminal_with_cwd(
                &mut || {
                    let id = SurfaceId(next_sid);
                    next_sid += 1;
                    id
                },
                title.clone(),
                command.clone(),
                cwd.clone(),
            )
        };
        let provider = match provider {
            Ok(p) => p,
            Err(err) => {
                tracing::error!(
                    target: "glyph_host::terminal",
                    error = %err,
                    "spawn terminal failed"
                );
                self.record_diagnostic_error(
                    "terminal",
                    "TERM ERR",
                    format!("spawn terminal failed: {err}"),
                );
                return Err(err);
            }
        };
        self.next_surface_id = next_sid;
        match self.register_provider_window_split(
            HostProvider::Terminal(Box::new(provider)),
            None,
            split,
        ) {
            Some((win_id, sid)) => {
                tracing::info!(
                    target: "glyph_host::terminal",
                    window_id = win_id.0,
                    surface_id = sid.0,
                    ?split,
                    cwd = ?cwd,
                    "spawned terminal window"
                );
                self.diagnostics.record(
                    "info",
                    "terminal",
                    format!("spawned terminal window {} (surface {})", win_id.0, sid.0),
                );
                self.dismiss_transient_notice_on_user_action();
                self.refresh_hidden_terminals();
                Ok((win_id, sid))
            }
            None => {
                let err = "no active workspace available to host terminal window".to_owned();
                tracing::error!(target: "glyph_host::terminal", error = %err, "spawn terminal failed");
                self.record_diagnostic_error("terminal", "TERM ERR", &err);
                Err(err)
            }
        }
    }

    pub(super) fn spawn_repo_scene(
        &mut self,
        dir: PathBuf,
        title: Option<String>,
    ) -> Result<(WindowId, SurfaceId), String> {
        let started = Instant::now();
        tracing::info!(
            target: "glyph_host::repo",
            dir = %dir.display(),
            "opening 3D repo scene"
        );
        let sid = self.alloc_surface_id();
        let tex_id = self.alloc_texture_id();
        let scale_factor = self
            .wm
            .seat
            .active_output
            .and_then(|o| self.screens.get(o))
            .map_or(1.0, |s| s.scale_factor);
        let opened = (|| {
            let gpu = self
                .gpu
                .as_ref()
                .ok_or_else(|| "GPU context not initialized".to_owned())?;
            let compositor = self
                .compositor
                .as_mut()
                .ok_or_else(|| "StageCompositor not initialized".to_owned())?;
            Scene3DProvider::open_repo(gpu, compositor, sid, tex_id, &dir, title, (800, 600))
        })();
        let mut provider = match opened {
            Ok(p) => p,
            Err(err) => {
                tracing::error!(
                    target: "glyph_host::repo",
                    dir = %dir.display(),
                    error = %err,
                    "failed opening 3D repo scene"
                );
                let label = repo_error_notice_label(&err);
                self.record_diagnostic_error(
                    "repo",
                    label,
                    format!("open 3D repo '{}': {err}", dir.display()),
                );
                return Err(err);
            }
        };
        provider.set_scale_factor(scale_factor);
        if let Some((win_id, sid)) =
            self.register_provider_window(HostProvider::Scene3D(Box::new(provider)), None)
        {
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            tracing::info!(
                target: "glyph_host::repo",
                dir = %dir.display(),
                window_id = win_id.0,
                surface_id = sid.0,
                elapsed_ms,
                "opened 3D repo scene"
            );
            self.diagnostics.record(
                "info",
                "repo",
                format!(
                    "opened 3D repo '{}' in {:.0} ms (window {})",
                    dir.display(),
                    elapsed_ms,
                    win_id.0
                ),
            );
            self.dismiss_transient_notice_on_user_action();
            Ok((win_id, sid))
        } else {
            if let Some(comp) = self.compositor.as_mut() {
                comp.unregister_texture(tex_id);
            }
            let err = "no active workspace available to host 3D Repo window".to_owned();
            tracing::error!(
                target: "glyph_host::repo",
                dir = %dir.display(),
                error = %err,
                "failed registering 3D repo window"
            );
            self.record_diagnostic_error("repo", "REPO ERR", &err);
            Err(err)
        }
    }

    /// Event-driven refresh of live terminals from `g3d-termd` (zero polling timers).
    /// Returns `true` when the cached list's visible metadata changed.
    pub(super) fn refresh_hidden_terminals(&mut self) -> bool {
        let Some(hub) = self.terminal_hub.as_ref() else {
            return false;
        };
        if !hub.is_connected() {
            return false;
        }
        let next = hub.list_terminals();
        let changed = next.len() != self.cached_termd_list.len()
            || next
                .iter()
                .zip(&self.cached_termd_list)
                .any(|(a, b)| a.id != b.id || a.title != b.title || a.cwd != b.cwd);
        self.cached_termd_list = next;
        if let Some(ArmedKillTarget::HiddenTerminal(armed_id)) =
            self.kill_arm.armed_target(Instant::now()).cloned()
        {
            if !self.cached_termd_list.iter().any(|t| t.id == armed_id) {
                let _ = self.kill_arm.cancel();
            }
        }
        changed
    }

    pub(super) fn open_local_termd_ids(&self) -> HashSet<String> {
        self.providers
            .values()
            .filter_map(|p| match p {
                HostProvider::Terminal(t) => t.termd_id().map(str::to_owned),
                _ => None,
            })
            .collect()
    }

    pub(super) fn build_hidden_terminal_entries(
        &self,
        now: Instant,
    ) -> Vec<DockHiddenTerminalEntry> {
        let open_ids = self.open_local_termd_ids();
        let home = std::env::var("HOME").ok();
        collect_hidden_terminal_entries(
            &self.cached_termd_list,
            &open_ids,
            &self.fleet,
            &self.kill_arm,
            now,
            home.as_deref(),
        )
    }

    pub(super) fn attach_hidden_terminal(&mut self, termd_id: &str) {
        let _ = self.kill_arm.cancel();
        // If already open on Stage, simply focus/raise the existing window.
        let existing_win = self.providers.iter().find_map(|(&sid, p)| match p {
            HostProvider::Terminal(t) if t.termd_id() == Some(termd_id) => {
                self.wm.surface_window.get(&sid).copied()
            }
            _ => None,
        });
        if let Some(win_id) = existing_win {
            self.dispatch_wm_action(WmAction::FocusWindow(win_id));
            if self.wm.is_floating_window(win_id) {
                self.dispatch_wm_action(WmAction::RaiseFloating(win_id));
            }
            self.screens.mark_redraw_all();
            return;
        }

        let mut next_sid = self.next_surface_id;
        let attached = {
            let Some(hub) = self.terminal_hub.as_mut() else {
                self.record_diagnostic_error(
                    "terminal",
                    "ATTACH ERR",
                    format!("cannot attach hidden terminal '{termd_id}': terminal hub offline"),
                );
                return;
            };
            hub.attach_existing(termd_id, &mut || {
                let id = SurfaceId(next_sid);
                next_sid += 1;
                id
            })
        };
        match attached {
            Ok(provider) => {
                self.next_surface_id = next_sid;
                if let Some((win_id, sid)) =
                    self.register_provider_window(HostProvider::Terminal(Box::new(provider)), None)
                {
                    tracing::info!(
                        target: "glyph_host::terminal",
                        termd_id = %termd_id,
                        window_id = win_id.0,
                        surface_id = sid.0,
                        "re-attached hidden terminal"
                    );
                    self.diagnostics.record(
                        "info",
                        "terminal",
                        format!(
                            "re-attached hidden terminal '{termd_id}' as window {}",
                            win_id.0
                        ),
                    );
                    self.refresh_hidden_terminals();
                    self.dismiss_transient_notice_on_user_action();
                    self.screens.mark_redraw_all();
                } else {
                    self.record_diagnostic_error(
                        "terminal",
                        "ATTACH ERR",
                        format!(
                            "no active workspace available to attach hidden terminal '{termd_id}'"
                        ),
                    );
                }
            }
            Err(err) => {
                tracing::warn!(
                    target: "glyph_host::terminal",
                    termd_id = %termd_id,
                    error = %err,
                    "failed re-attaching hidden terminal"
                );
                self.refresh_hidden_terminals();
                self.record_diagnostic_error(
                    "terminal",
                    "ATTACH ERR",
                    format!("attach hidden terminal '{termd_id}': {err}"),
                );
            }
        }
    }

    pub(super) fn trigger_kill_hidden_terminal(&mut self, termd_id: &str) {
        let now = Instant::now();
        match self
            .kill_arm
            .trigger(ArmedKillTarget::HiddenTerminal(termd_id.to_owned()), now)
        {
            KillArmOutcome::Armed(_) => {
                tracing::info!(
                    target: "glyph_host::terminal",
                    termd_id = %termd_id,
                    "armed permanent kill for hidden terminal (click again within 3s)"
                );
                self.screens.mark_redraw_all();
            }
            KillArmOutcome::Confirmed(_) => {
                let res = match self.terminal_hub.as_ref() {
                    Some(hub) => hub.kill_terminal(termd_id),
                    None => Err("terminal hub not initialized".to_owned()),
                };
                match res {
                    Ok(()) => {
                        self.cached_termd_list.retain(|t| t.id != termd_id);
                        tracing::info!(
                            target: "glyph_host::terminal",
                            termd_id = %termd_id,
                            "permanently killed hidden terminal in g3d-termd"
                        );
                        self.diagnostics.record(
                            "info",
                            "terminal",
                            format!("permanently killed hidden terminal '{termd_id}'"),
                        );
                        self.screens.mark_redraw_all();
                    }
                    Err(err) => {
                        tracing::warn!(
                            target: "glyph_host::terminal",
                            termd_id = %termd_id,
                            error = %err,
                            "permanent kill of hidden terminal failed"
                        );
                        self.record_diagnostic_error(
                            "terminal",
                            "KILL ERR",
                            format!("kill hidden terminal '{termd_id}': {err}"),
                        );
                    }
                }
            }
        }
    }

    pub(super) fn trigger_kill_focused_window(&mut self) {
        let Some(win_id) = self.wm.seat.keyboard_focus else {
            return;
        };
        let now = Instant::now();
        match self.kill_arm.trigger(ArmedKillTarget::Window(win_id), now) {
            KillArmOutcome::Armed(_) => {
                let shortcut = self.keybinds.display_for(KeybindAction::KillFocused);
                tracing::info!(
                    target: "glyph_host::action",
                    window_id = win_id.0,
                    shortcut = %shortcut,
                    "armed permanent kill for focused window (press again within 3s)"
                );
                self.screens.mark_redraw_all();
            }
            KillArmOutcome::Confirmed(_) => {
                self.permanently_kill_window(win_id);
            }
        }
    }

    pub(super) fn permanently_kill_window(&mut self, win_id: WindowId) {
        let Some(sid) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
            return;
        };
        enum KillTarget {
            LocalTerminal(String),
            WaylandClient(glyph_wayland::ClientId),
            SurfaceOnly(&'static str),
        }
        let target = match self.providers.get(&sid) {
            Some(HostProvider::Terminal(t)) => match t.termd_id() {
                Some(tid) => KillTarget::LocalTerminal(tid.to_owned()),
                None => KillTarget::SurfaceOnly("remote/offline terminal"),
            },
            Some(HostProvider::Wayland(w)) => KillTarget::WaylandClient(w.client_id()),
            Some(HostProvider::Scene3D(_)) => KillTarget::SurfaceOnly("3D repo scene"),
            Some(HostProvider::ExternalRing(_)) => KillTarget::SurfaceOnly("external frame ring"),
            Some(HostProvider::RemoteStream(_)) => KillTarget::SurfaceOnly("remote stream"),
            None => KillTarget::SurfaceOnly("window"),
        };

        match target {
            KillTarget::LocalTerminal(termd_id) => {
                let kill_res = match self.terminal_hub.as_ref() {
                    Some(hub) => hub.kill_terminal(&termd_id),
                    None => Err("terminal hub not initialized".to_owned()),
                };
                match kill_res {
                    Ok(()) => {
                        self.cached_termd_list.retain(|t| t.id != termd_id);
                        self.pending_kill_termd_ids.insert(termd_id.clone());
                        tracing::info!(
                            target: "glyph_host::terminal",
                            window_id = win_id.0,
                            termd_id = %termd_id,
                            "permanently killed focused terminal in g3d-termd"
                        );
                        self.diagnostics.record(
                            "info",
                            "terminal",
                            format!(
                                "permanently killed terminal '{termd_id}' (window {})",
                                win_id.0
                            ),
                        );
                        self.wm.dispatch(WmAction::CloseWindow(win_id));
                        self.mark_state_dirty();
                    }
                    Err(err) => {
                        tracing::warn!(
                            target: "glyph_host::terminal",
                            window_id = win_id.0,
                            termd_id = %termd_id,
                            error = %err,
                            "permanent kill of focused terminal failed"
                        );
                        self.record_diagnostic_error(
                            "terminal",
                            "KILL ERR",
                            format!("kill terminal '{termd_id}': {err}"),
                        );
                    }
                }
            }
            KillTarget::WaylandClient(client_id) => {
                let peer_pid = self.wayland.client_pid(client_id);
                let tracked_pid = peer_pid.and_then(|p| self.launcher.resolve_tracked_pid(p));
                if let Some(pid) = tracked_pid {
                    match self.launcher.kill_pid(pid) {
                        Ok(()) => {
                            tracing::info!(
                                target: "glyph_host::app",
                                window_id = win_id.0,
                                client = client_id.0,
                                peer_pid = ?peer_pid,
                                tracked_pid = pid,
                                "permanently killed tracked Wayland app"
                            );
                            self.diagnostics.record(
                                "info",
                                "app",
                                format!(
                                    "permanently killed tracked app pid {pid} (window {})",
                                    win_id.0
                                ),
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                target: "glyph_host::app",
                                window_id = win_id.0,
                                tracked_pid = pid,
                                error = %err,
                                "failed signaling tracked Wayland app"
                            );
                            self.record_diagnostic_error(
                                "app",
                                "KILL ERR",
                                format!("kill tracked app pid {pid}: {err}"),
                            );
                        }
                    }
                } else {
                    tracing::info!(
                        target: "glyph_host::wayland",
                        window_id = win_id.0,
                        client = client_id.0,
                        peer_pid = ?peer_pid,
                        "force-closing untracked Wayland surface (not owned by AppLauncher)"
                    );
                    self.diagnostics.record(
                        "info",
                        "wayland",
                        format!(
                            "closed untracked Wayland window {} (client {})",
                            win_id.0, client_id.0
                        ),
                    );
                }
                // Force-close WM window directly (sends CloseToplevel + drops surface immediately).
                self.wm.dispatch(WmAction::CloseWindow(win_id));
                self.mark_state_dirty();
            }
            KillTarget::SurfaceOnly(kind) => {
                tracing::info!(
                    target: "glyph_host::action",
                    window_id = win_id.0,
                    kind,
                    "closed focused surface via permanent kill"
                );
                self.diagnostics.record(
                    "info",
                    "action",
                    format!("closed {kind} window {}", win_id.0),
                );
                self.wm.dispatch(WmAction::CloseWindow(win_id));
                self.mark_state_dirty();
            }
        }
        self.screens.mark_redraw_all();
    }
}

/// Resolve a local agent badge for a window provider; remote terminals (`term.remote().is_some()`)
/// are never matched against local fleet agents by title.
pub(super) fn local_terminal_badge(
    fleet: &FleetBridge,
    provider: Option<&HostProvider>,
    title: &str,
) -> Option<(String, [f32; 4])> {
    match provider {
        Some(HostProvider::Terminal(t)) if t.remote().is_none() => {
            fleet.badge_for_terminal(t.termd_id(), title)
        }
        _ => None,
    }
}

/// Build palette jump commands for local terminal windows matching local fleet agents, skipping
/// remote terminals so a remote window titled like a local agent cannot shadow it.
pub(super) fn collect_local_agent_palette_jumps(
    wm: &WmState,
    providers: &HashMap<SurfaceId, HostProvider>,
    agents: &[crate::fleet_bridge::FleetAgent],
) -> Vec<PaletteCommand> {
    let mut agent_jumps: Vec<(String, PaletteCommand)> = Vec::new();
    let mut seen_agents: HashSet<(String, String)> = HashSet::new();
    for win in wm.windows.values() {
        let Some(HostProvider::Terminal(term)) = providers.get(&win.surface) else {
            continue;
        };
        if term.remote().is_some() {
            continue;
        }
        if let Some(agent) = match_terminal_to_agent(agents, term.termd_id(), &win.title) {
            if !seen_agents.insert((agent.host.clone(), agent.name.clone())) {
                continue;
            }
            let (pill, _) = status_pill(&agent.status);
            let safe_name = sanitize_badge_name(&agent.name);
            agent_jumps.push((
                safe_name.clone(),
                PaletteCommand {
                    label: format!("Agent: {safe_name} [{pill}]"),
                    shortcut: "jump".to_owned(),
                    command: HostKeyCommand::Wm(WmAction::FocusWindow(win.id)),
                },
            ));
        }
    }
    agent_jumps.sort_by(|a, b| a.0.cmp(&b.0));
    agent_jumps.into_iter().map(|(_, c)| c).collect()
}

pub(super) fn resolve_split_cwd_from_candidates(
    live_pwd: Option<&str>,
    cached_cwd: Option<&str>,
    repo_dir: Option<&Path>,
) -> Option<String> {
    for raw in [live_pwd, cached_cwd].into_iter().flatten() {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && Path::new(trimmed).is_dir() {
            return Some(trimmed.to_owned());
        }
    }
    if let Some(dir) = repo_dir.filter(|p| p.is_dir()) {
        if let Some(s) = dir.to_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(s.to_owned());
        }
    }
    None
}

pub(super) fn shorten_cwd_for_dock(cwd: &str, home: Option<&str>) -> String {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(h) = home
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty())
    {
        if trimmed == h {
            return "~".to_owned();
        }
        if let Some(rest) = trimmed.strip_prefix(h).and_then(|r| r.strip_prefix('/')) {
            return format!("~/{rest}");
        }
    }
    trimmed.to_owned()
}

pub(super) fn collect_hidden_terminal_entries(
    cached: &[TermInfo],
    open_termd_ids: &HashSet<String>,
    fleet: &FleetBridge,
    kill_arm: &ArmedKillState,
    now: Instant,
    home: Option<&str>,
) -> Vec<DockHiddenTerminalEntry> {
    let mut entries: Vec<DockHiddenTerminalEntry> = cached
        .iter()
        .filter(|info| !open_termd_ids.contains(&info.id))
        .map(|info| {
            let title = if info.title.trim().is_empty() {
                info.id.clone()
            } else {
                info.title.trim().to_owned()
            };
            let status_badge = fleet.badge_for_terminal(Some(&info.id), &title);
            DockHiddenTerminalEntry {
                termd_id: info.id.clone(),
                title,
                subtitle: shorten_cwd_for_dock(&info.cwd, home),
                status_badge,
                kill_armed_progress: kill_arm.hidden_progress(&info.id, now),
            }
        })
        .collect();
    entries.sort_by(|a, b| a.termd_id.cmp(&b.termd_id));
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::input::is_modifier_key_code;
    use crate::app::tests::ScratchDir;
    use crate::app::wayland::format_exited_app_detail;

    #[test]
    fn remote_terminal_with_matching_title_receives_no_local_agent_badge_or_palette_jump() {
        use crate::fleet_bridge::{AgentStatus, FleetAgent};
        use crate::providers::terminal::{parse_remote_tty_target, TerminalProvider};

        let local_agent = FleetAgent {
            name: "lead".to_owned(),
            host: "node-1".to_owned(),
            status: AgentStatus::Processing,
            session: "agent-lead".to_owned(),
            backend: "claude".to_owned(),
        };
        let fleet = FleetBridge::from_static(vec![local_agent.clone()]);

        let remote_surface = SurfaceId(900);
        let remote_target = parse_remote_tty_target("peer-box/agents/agent-lead").unwrap();
        let remote_term =
            TerminalProvider::offline_demo(remote_surface, "lead", "agents", 80, 24, (9.0, 18.0))
                .with_remote(remote_target);
        assert!(remote_term.remote().is_some());
        assert_eq!(remote_term.termd_id(), None);

        let local_surface = SurfaceId(901);
        let local_term =
            TerminalProvider::offline_demo(local_surface, "lead", "agents", 80, 24, (9.0, 18.0));

        let mut providers = HashMap::new();
        providers.insert(
            remote_surface,
            HostProvider::Terminal(Box::new(remote_term)),
        );
        providers.insert(local_surface, HostProvider::Terminal(Box::new(local_term)));

        // Remote window titled "lead" gets NO local badge; local window titled "lead" DOES.
        assert_eq!(
            local_terminal_badge(&fleet, providers.get(&remote_surface), "lead"),
            None
        );
        assert!(local_terminal_badge(&fleet, providers.get(&local_surface), "lead").is_some());

        // Palette jump must point to the local window, never the remote window (even if remote
        // appears first).
        let mut wm = WmState::new();
        let (_out, _ws) = wm.add_output("o", (1600.0, 1000.0), 1.0);
        let remote_win = wm
            .open_window(WindowSpec::new(remote_surface, "lead", "glyph.terminal"))
            .expect("open remote win");
        let local_win = wm
            .open_window(WindowSpec::new(local_surface, "lead", "glyph.terminal"))
            .expect("open local win");
        let jumps = collect_local_agent_palette_jumps(&wm, &providers, &[local_agent]);
        assert_eq!(jumps.len(), 1);
        assert_eq!(
            jumps[0].command,
            HostKeyCommand::Wm(WmAction::FocusWindow(local_win)),
            "palette jump must target local window {local_win:?}, not remote {remote_win:?}"
        );
    }

    #[test]
    fn repo_error_notice_label_classifies_common_failures() {
        assert_eq!(
            repo_error_notice_label("refusing to open home directory '/tmp/h' as a 3D repo"),
            "REPO ERR: home dir"
        );
        assert_eq!(
            repo_error_notice_label("refusing to open filesystem root '/' as a 3D repo"),
            "REPO ERR: root dir"
        );
        assert_eq!(
            repo_error_notice_label(
                "repo '/tmp/big' exceeds Stage preflight limit (>50000 source files)"
            ),
            "REPO ERR: too large"
        );
        assert_eq!(
            repo_error_notice_label("[hyper] Refused: host blocks need 157 GiB"),
            "REPO ERR: too large"
        );
        assert_eq!(
            repo_error_notice_label("repo scene path is not a directory: /nope"),
            "REPO ERR: bad path"
        );
        assert_eq!(
            repo_error_notice_label("missing or unreadable baked atlas asset curves.bin"),
            "REPO ERR: no atlas"
        );
        assert_eq!(repo_error_notice_label("unexpected failure"), "REPO ERR");
        assert!(is_modifier_key_code(Some(KeyCode::SuperLeft)));
        assert!(!is_modifier_key_code(Some(KeyCode::KeyB)));

        let exited = ExitedApp {
            pid: 9999,
            name: "vscodium".to_owned(),
            argv: vec!["vscodium-electron".to_owned()],
            exit_code: Some(1),
            signal: None,
            elapsed_ms: 420,
            terminated_by_host: false,
            stderr_tail: Some("line 1\nMissing X server or $DISPLAY\n".to_owned()),
            log_path: Some(PathBuf::from("/tmp/apps/vscodium.log")),
        };
        assert!(exited.is_unexpected_failure());
        let detail = format_exited_app_detail(&exited);
        assert!(detail.contains("pid=9999"), "{detail}");
        assert!(detail.contains("elapsed=420ms"), "{detail}");
        assert!(detail.contains("log=/tmp/apps/vscodium.log"), "{detail}");
        assert!(detail.contains("Missing X server or $DISPLAY"), "{detail}");
    }

    #[test]
    fn shorten_cwd_and_collect_hidden_terminal_entries_filter_open_and_carry_kill_arm() {
        assert_eq!(
            shorten_cwd_for_dock("/var/example-user", Some("/var/example-user")),
            "~"
        );
        assert_eq!(
            shorten_cwd_for_dock("/var/example-user/dev/glyph", Some("/var/example-user/")),
            "~/dev/glyph"
        );
        assert_eq!(
            shorten_cwd_for_dock("/var/example-user2/x", Some("/var/example-user")),
            "/var/example-user2/x"
        );
        assert_eq!(shorten_cwd_for_dock("  ", Some("/var/example-user")), "");

        let mk_info = |id: &str, title: &str, cwd: &str| TermInfo {
            id: id.to_owned(),
            handle: 0,
            pid: 123,
            argv: vec!["zsh".to_owned()],
            cwd: cwd.to_owned(),
            cols: 80,
            rows: 24,
            title: title.to_owned(),
            alt: false,
            seq: 0,
            created_at: 0,
            subscribers: Default::default(),
            owner: None,
        };
        let cached = vec![
            mk_info("t-open", "editor", "/var/example-user/dev"),
            mk_info("t-hid-b", "", "/var/example-user/dev/repo"),
            mk_info("t-hid-a", "worker", "/var/example-user"),
        ];
        let open: HashSet<String> = ["t-open".to_owned()].into_iter().collect();
        let fleet = FleetBridge::disabled();
        let mut arm = ArmedKillState::new();
        let t0 = Instant::now();
        arm.trigger(ArmedKillTarget::HiddenTerminal("t-hid-b".to_owned()), t0);

        let hidden = collect_hidden_terminal_entries(
            &cached,
            &open,
            &fleet,
            &arm,
            t0 + Duration::from_millis(750),
            Some("/var/example-user"),
        );
        assert_eq!(hidden.len(), 2);
        assert_eq!(hidden[0].termd_id, "t-hid-a");
        assert_eq!(hidden[0].title, "worker");
        assert_eq!(hidden[0].subtitle, "~");
        assert_eq!(hidden[0].kill_armed_progress, 0.0);

        assert_eq!(hidden[1].termd_id, "t-hid-b");
        assert_eq!(hidden[1].title, "t-hid-b");
        assert_eq!(hidden[1].subtitle, "~/dev/repo");
        assert!((hidden[1].kill_armed_progress - 0.75).abs() < 1e-3);
    }

    #[test]
    fn resolve_split_cwd_prefers_live_pwd_then_cached_then_repo_and_rejects_missing() {
        let dir_live = ScratchDir::new("split-cwd-live");
        let dir_cached = ScratchDir::new("split-cwd-cached");
        let dir_repo = ScratchDir::new("split-cwd-repo");
        let missing = dir_live.0.join("does-not-exist");

        // 1. Live OSC-7 pwd wins over cached TermInfo::cwd.
        let got = resolve_split_cwd_from_candidates(
            Some(dir_live.0.to_str().unwrap()),
            Some(dir_cached.0.to_str().unwrap()),
            Some(&dir_repo.0),
        );
        assert_eq!(got.as_deref(), dir_live.0.to_str());

        // 2. Missing/blank live pwd falls back cleanly to cached cwd.
        let got = resolve_split_cwd_from_candidates(
            Some(missing.to_str().unwrap()),
            Some(dir_cached.0.to_str().unwrap()),
            Some(&dir_repo.0),
        );
        assert_eq!(got.as_deref(), dir_cached.0.to_str());

        // 3. Repo directory works when focused surface is a 3D Repo.
        let got = resolve_split_cwd_from_candidates(Some("   "), None, Some(&dir_repo.0));
        assert_eq!(got.as_deref(), dir_repo.0.to_str());

        // 4. All missing -> None (g3d-termd uses default login shell CWD).
        let got = resolve_split_cwd_from_candidates(
            Some(missing.to_str().unwrap()),
            Some(missing.to_str().unwrap()),
            Some(&missing),
        );
        assert_eq!(got, None);
    }
}
