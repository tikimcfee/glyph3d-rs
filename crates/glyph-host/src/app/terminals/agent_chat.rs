//! Live Agent Chat companion lifecycle, fleet matching (local and remote), lazy & auto-attach
//! Z-stack mounting, status synchronization, inline composer reply routing, and Z-stack label
//! formatting.

use std::path::PathBuf;

use glyph_ui::links::{scan_links, FileRefTarget, LinkKind};
use glyph_ui::{TitleBarZLayer, TitleBarZPopout};
use glyph_wm::{SurfaceId, WindowId, WindowSpec, WmAction};
use term_session::Target;

use super::StageApp;
use crate::fleet_bridge::{
    match_terminal_to_agent_for_host, status_pill, AgentStatus, FleetAgent, FleetView,
};
use crate::links::LinkOrigin;
use crate::providers::agent_chat::{AgentChatBinding, AgentChatCommand, AgentChatProvider};
use crate::providers::HostProvider;

/// Maximum number of persisted Agent Chat panes automatically restored on boot.
pub(in crate::app) const MAX_RESTORED_AGENT_CHATS: usize = 16;

/// Short uppercase kind tag for a window inside a Z-stack pill or linked-companion badge.
pub(in crate::app) fn z_layer_base_label(
    provider: Option<&HostProvider>,
    app_id: &str,
) -> &'static str {
    match provider {
        Some(HostProvider::Terminal(_)) => "TERM",
        Some(HostProvider::AgentChat(_)) => "CHAT",
        Some(HostProvider::Scene3D(_)) => "REPO",
        Some(HostProvider::RemoteMedia(m)) => {
            if m.label().contains("/stage.desk.virtual/") {
                "VIRT"
            } else if m.app_id() == "glyph.desk" || m.label().contains("/stage.desk.") {
                "DESK"
            } else {
                "MEDIA"
            }
        }
        Some(HostProvider::RemoteStream(_)) => "RMT",
        Some(HostProvider::Wayland(_) | HostProvider::ExternalRing(_)) => "APP",
        None => {
            if app_id.eq_ignore_ascii_case("chat") {
                "CHAT"
            } else if app_id.contains("term") {
                "TERM"
            } else if app_id.contains("repo") {
                "REPO"
            } else {
                "PANE"
            }
        }
    }
}

/// Parse a clicked Agent Chat link string into Stage's [`LinkKind`], preserving `:line[:col]`,
/// `#L...`, and `file://<host>/...` metadata via [`scan_links`].
pub(in crate::app) fn parse_chat_link_kind(raw: &str) -> LinkKind {
    let trimmed = raw.trim();
    if let Some(detected) = scan_links(trimmed).into_iter().next() {
        return detected.kind;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        LinkKind::WebUrl(trimmed.to_owned())
    } else if lower.starts_with("mailto:") {
        LinkKind::Mailto(trimmed.to_owned())
    } else {
        LinkKind::FileRef(FileRefTarget {
            path: trimmed.to_owned(),
            line: None,
            col: None,
            end_line: None,
            host: None,
        })
    }
}

impl StageApp {
    /// Resolve the local host name used for fleet-agent matching (preferring the live fleet bus
    /// `local_host`, falling back to OS hostname or empty string).
    pub(in crate::app) fn fleet_match_local_host(&self, fleet: &FleetView) -> String {
        fleet
            .local_host()
            .filter(|h| !h.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| self.local_host_name())
            .unwrap_or_default()
    }

    /// Match a local or remote terminal surface against live [`FleetAgent`] entries.
    pub(in crate::app) fn match_fleet_agent_for_surface(
        &self,
        fleet: &FleetView,
        surface: SurfaceId,
        title: &str,
    ) -> Option<FleetAgent> {
        if !fleet.is_connected() {
            return None;
        }
        let HostProvider::Terminal(term) = self.providers.get(&surface)? else {
            return None;
        };
        let terminal_host = match term.target() {
            Target::BusStream { host, .. } => Some(host.as_str()),
            _ => None,
        };
        // Use `term.id()` (not `term.termd_id()`, which intentionally returns `None` for remote
        // terminals) because `match_terminal_to_agent_for_host` explicitly scopes by `terminal_host`.
        let term_id = (!term.id().trim().is_empty()).then_some(term.id());
        let local_host = self.fleet_match_local_host(fleet);
        match_terminal_to_agent_for_host(fleet.agents(), &local_host, terminal_host, term_id, title)
            .cloned()
    }

    /// Match a window (if it hosts a local or remote terminal) against live [`FleetAgent`]s.
    pub(in crate::app) fn match_fleet_agent_for_window(
        &self,
        fleet: &FleetView,
        win_id: WindowId,
    ) -> Option<FleetAgent> {
        let win = self.wm.windows.get(&win_id)?;
        self.match_fleet_agent_for_surface(fleet, win.surface, &win.title)
    }

    /// Build an [`AgentChatBinding`] for a matched [`FleetAgent`].
    pub(in crate::app) fn binding_for_fleet_agent(&self, agent: &FleetAgent) -> AgentChatBinding {
        let remote_host = (!agent.host.trim().is_empty()
            && !self.is_this_machine_host(&agent.host))
        .then(|| agent.host.trim().to_owned());
        AgentChatBinding {
            agent_name: agent.name.clone(),
            host: remote_host,
            harness: agent.backend.clone(),
            session_id: agent.session_id.clone(),
        }
    }

    /// Find an existing live `AgentChat` window attached to `parent_win` (either inside its
    /// Z-stack or currently popped out / tracked in `chat_companions`).
    pub(in crate::app) fn find_agent_chat_for_window(
        &self,
        parent_win: WindowId,
    ) -> Option<WindowId> {
        for sib in self.wm.z_stack_siblings(parent_win) {
            if sib == parent_win {
                continue;
            }
            if self
                .wm
                .windows
                .get(&sib)
                .and_then(|w| self.providers.get(&w.surface))
                .is_some_and(|p| matches!(p, HostProvider::AgentChat(_)))
            {
                return Some(sib);
            }
        }
        if let Some(&chat_win) = self.chat_companions.iter().find_map(|(chat_win, &owner)| {
            (owner == parent_win
                && *chat_win != parent_win
                && self.wm.windows.contains_key(chat_win))
            .then_some(chat_win)
        }) {
            return Some(chat_win);
        }
        if self.chat_companions.is_empty()
            && !self
                .providers
                .values()
                .any(|p| matches!(p, HostProvider::AgentChat(_)))
        {
            return None;
        }
        self.wm.windows.iter().find_map(|(&wid, win)| {
            (wid != parent_win
                && win.z_stack_home == Some(parent_win)
                && matches!(
                    self.providers.get(&win.surface),
                    Some(HostProvider::AgentChat(_))
                ))
            .then_some(wid)
        })
    }

    /// Reconstruct `chat_companions` after restoring a saved WM snapshot so restored `AgentChat`
    /// panes keep cascade-close and dismissal semantics with their companion terminals.
    pub(in crate::app) fn rebuild_chat_companions_from_wm(&mut self) {
        self.chat_companions.clear();
        let chat_wins: Vec<WindowId> = self
            .wm
            .windows
            .iter()
            .filter_map(|(&wid, win)| {
                matches!(
                    self.providers.get(&win.surface),
                    Some(HostProvider::AgentChat(_))
                )
                .then_some(wid)
            })
            .collect();
        for chat_win in chat_wins {
            if let Some(parent) = self.find_companion_terminal_for_chat(chat_win) {
                self.chat_companions.insert(chat_win, parent);
            }
        }
    }

    /// Find the companion terminal (or parent pane) for an `AgentChat` window: first any
    /// non-chat sibling in its Z-stack (preferring `Terminal`), else its live `z_stack_home`.
    pub(in crate::app) fn find_companion_terminal_for_chat(
        &self,
        chat_win: WindowId,
    ) -> Option<WindowId> {
        let siblings = self.wm.z_stack_siblings(chat_win);
        let mut fallback = None;
        for sib in siblings {
            if sib == chat_win {
                continue;
            }
            if let Some(w) = self.wm.windows.get(&sib) {
                if matches!(
                    self.providers.get(&w.surface),
                    Some(HostProvider::Terminal(_))
                ) {
                    return Some(sib);
                }
                if fallback.is_none()
                    && !matches!(
                        self.providers.get(&w.surface),
                        Some(HostProvider::AgentChat(_))
                    )
                {
                    fallback = Some(sib);
                }
            }
        }
        fallback.or_else(|| {
            self.wm
                .windows
                .get(&chat_win)
                .and_then(|w| w.z_stack_home)
                .filter(|home| self.wm.windows.contains_key(home))
        })
    }

    /// Create and register an [`AgentChatProvider`] in `self.providers`, returning its
    /// [`SurfaceId`] and [`WindowSpec`] ready to open in `WmState`.
    pub(in crate::app) fn spawn_agent_chat_provider(
        &mut self,
        binding: AgentChatBinding,
    ) -> (SurfaceId, WindowSpec) {
        let surface_id = self.alloc_surface_id();
        let wake = self.make_wake_fn();
        let mut provider = AgentChatProvider::new(
            surface_id,
            binding,
            self.fleet.stream_socket(),
            self.fleet.control_socket(),
            wake,
        );
        let fleet = self.fleet.view();
        Self::apply_fleet_status_to_chat(&fleet, self.local_host_name().as_deref(), &mut provider);
        provider.set_chat_preferences(
            self.live_config.fleet.chat_enter_to_send,
            self.live_config.terminal.copy_on_select,
            self.live_config.anim.enabled,
        );
        provider.sync_theme(&self.live_config.theme);
        let meta = glyph_port::SurfaceProvider::meta(&provider).clone();
        let spec = WindowSpec::new(surface_id, meta.title, meta.app_id);
        self.providers
            .insert(surface_id, HostProvider::AgentChat(Box::new(provider)));
        (surface_id, spec)
    }

    /// Open a live `AgentChat` layer inside `parent_win`'s Z-stack (or flip to/focus an existing
    /// attached or popped-out companion chat). Returns the chat [`WindowId`] if open/mounted.
    pub(in crate::app) fn open_or_flip_agent_chat_for_window(
        &mut self,
        parent_win: WindowId,
        promote: bool,
    ) -> Option<WindowId> {
        if !self.wm.windows.contains_key(&parent_win) {
            return None;
        }
        self.dismissed_auto_attach_chats.remove(&parent_win);
        if let Some(existing) = self.find_agent_chat_for_window(parent_win) {
            self.chat_companions.insert(existing, parent_win);
            if promote {
                let in_same_stack = self.wm.z_stack_siblings(parent_win).contains(&existing);
                if in_same_stack {
                    self.dispatch_wm_action(WmAction::PromoteZStackLayer(existing));
                } else {
                    self.focus_and_raise(existing);
                }
                self.drain_wm_effects();
                self.screens.mark_redraw_all();
            }
            return Some(existing);
        }
        // Floating windows cannot host a tiled Z-stack; bail BEFORE spawning a follower thread.
        if self.wm.is_floating_window(parent_win) {
            return None;
        }

        let fleet = self.fleet.view();
        let agent = self.match_fleet_agent_for_window(&fleet, parent_win)?;
        let binding = self.binding_for_fleet_agent(&agent);
        let (sid, spec) = self.spawn_agent_chat_provider(binding);
        match self.wm.open_window_in_z_stack(parent_win, spec, promote) {
            Some(chat_win) => {
                self.chat_companions.insert(chat_win, parent_win);
                if promote {
                    self.focus_and_raise(chat_win);
                }
                self.mark_state_dirty();
                self.drain_wm_effects();
                self.screens.mark_redraw_all();
                Some(chat_win)
            }
            None => {
                log::warn!("glyph-host: failed opening AgentChat Z-layer behind {parent_win:?}");
                self.providers.remove(&sid);
                None
            }
        }
    }

    /// When `fleet.auto_attach_chat` is enabled, ensure every live tiled fleet-matched terminal
    /// (whose chat has not been explicitly dismissed by the user) has an `AgentChat` companion
    /// mounted behind it.
    pub(in crate::app) fn sync_auto_attach_agent_chats(&mut self) -> bool {
        if !self.live_config.fleet.auto_attach_chat {
            return false;
        }
        let fleet = self.fleet.view();
        if !fleet.is_connected() {
            return false;
        }
        let candidates: Vec<(WindowId, AgentChatBinding)> = self
            .wm
            .windows
            .keys()
            .copied()
            .filter(|&wid| {
                !self.wm.is_floating_window(wid)
                    && !self.dismissed_auto_attach_chats.contains(&wid)
                    && self.find_agent_chat_for_window(wid).is_none()
            })
            .filter_map(|wid| {
                let agent = self.match_fleet_agent_for_window(&fleet, wid)?;
                Some((wid, self.binding_for_fleet_agent(&agent)))
            })
            .collect();
        if candidates.is_empty() {
            return false;
        }
        let mut attached = false;
        for (parent_win, binding) in candidates {
            if self.wm.is_floating_window(parent_win)
                || self.dismissed_auto_attach_chats.contains(&parent_win)
                || self.find_agent_chat_for_window(parent_win).is_some()
            {
                continue;
            }
            let (sid, spec) = self.spawn_agent_chat_provider(binding);
            match self.wm.open_window_in_z_stack(parent_win, spec, false) {
                Some(chat_win) => {
                    self.chat_companions.insert(chat_win, parent_win);
                    attached = true;
                }
                None => {
                    log::debug!("glyph-host: auto-attach AgentChat skipped for {parent_win:?}");
                    self.providers.remove(&sid);
                }
            }
        }
        if attached {
            self.mark_state_dirty();
            self.drain_wm_effects();
            self.screens.mark_redraw_all();
        }
        attached
    }

    /// Find the live [`FleetAgent`] matching `binding` under resolved `local` host name.
    fn find_fleet_agent_for_binding<'a>(
        fleet: &'a FleetView,
        binding: &AgentChatBinding,
        local: &str,
    ) -> Option<&'a FleetAgent> {
        let target_host = binding
            .host
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        fleet.agents().iter().find(|a| {
            let host_ok = match target_host {
                Some(remote) => !a.host.is_empty() && a.host.eq_ignore_ascii_case(remote),
                None => a.host.is_empty() || local.is_empty() || a.host.eq_ignore_ascii_case(local),
            };
            if !host_ok {
                return false;
            }
            (!binding.agent_name.is_empty() && a.name == binding.agent_name)
                || (!binding.session_id.is_empty() && a.session_id == binding.session_id)
        })
    }

    /// Push the latest fleet status/waiting/harness projection into a single `AgentChatProvider`,
    /// clearing stale `Waiting` banners when the fleet disconnects or the agent disappears.
    fn apply_fleet_status_to_chat(
        fleet: &FleetView,
        local_host: Option<&str>,
        chat: &mut AgentChatProvider,
    ) {
        if !fleet.is_connected() {
            chat.update_agent_status("OFFLINE", [0.52, 0.54, 0.58, 1.0], false, "");
            return;
        }
        let local = fleet
            .local_host()
            .filter(|s| !s.trim().is_empty())
            .or(local_host)
            .unwrap_or("");
        if let Some(agent) = Self::find_fleet_agent_for_binding(fleet, chat.binding(), local) {
            let (label, color) = status_pill(&agent.status);
            let waiting = matches!(agent.status, AgentStatus::Waiting);
            chat.update_agent_status(&label, color, waiting, &agent.backend);
        } else {
            let (label, color) = status_pill(&AgentStatus::Ended);
            chat.update_agent_status(&label, color, false, "");
        }
    }

    /// Synchronize live chat preferences (`fleet.chat_enter_to_send`, `terminal.copy_on_select`,
    /// `anim.enabled`) across all open `AgentChatProvider`s.
    pub(in crate::app) fn sync_agent_chat_preferences(&mut self) -> bool {
        let enter_to_send = self.live_config.fleet.chat_enter_to_send;
        let copy_on_select = self.live_config.terminal.copy_on_select;
        let anim_enabled = self.live_config.anim.enabled;
        let mut any_dirty = false;
        for provider in self.providers.values_mut() {
            if let HostProvider::AgentChat(chat) = provider {
                chat.set_chat_preferences(enter_to_send, copy_on_select, anim_enabled);
                any_dirty |= chat.is_dirty();
            }
        }
        any_dirty
    }

    /// Synchronize live fleet status badges/waiting cues across all open `AgentChatProvider`s.
    pub(in crate::app) fn sync_agent_chat_statuses(&mut self) -> bool {
        let fleet = self.fleet.view();
        let local_host = self.local_host_name();
        let mut any_dirty = false;
        for provider in self.providers.values_mut() {
            if let HostProvider::AgentChat(chat) = provider {
                Self::apply_fleet_status_to_chat(&fleet, local_host.as_deref(), chat);
                any_dirty |= chat.is_dirty();
            }
        }
        any_dirty
    }

    /// Drain host-side commands emitted by live `AgentChatProvider`s (`SendMessage`,
    /// `JumpToTerminal`, `OpenLink`).
    pub(in crate::app) fn drain_agent_chat_commands(&mut self) -> bool {
        let mut collected: Vec<(SurfaceId, AgentChatBinding, AgentChatCommand)> = Vec::new();
        for (&sid, provider) in &mut self.providers {
            if let HostProvider::AgentChat(chat) = provider {
                let cmds = chat.take_host_commands();
                if !cmds.is_empty() {
                    let binding = chat.binding().clone();
                    for cmd in cmds {
                        collected.push((sid, binding.clone(), cmd));
                    }
                }
            }
        }
        if collected.is_empty() {
            return false;
        }

        for (sid, binding, cmd) in collected {
            let win_id = self.wm.surface_window.get(&sid).copied();
            let output_id = win_id.and_then(|wid| self.output_of_window(wid));
            match cmd {
                AgentChatCommand::SendMessage { agent, host, text } => {
                    match self
                        .fleet
                        .send_agent_message(&agent, host.as_deref(), &text)
                    {
                        Ok(ticket) => {
                            if self.pending_chat_sends.len() >= 64 {
                                self.pending_chat_sends.clear();
                            }
                            self.pending_chat_sends.insert(ticket, (sid, text));
                        }
                        Err(err) => {
                            if let Some(HostProvider::AgentChat(chat)) =
                                self.providers.get_mut(&sid)
                            {
                                chat.restore_failed_send(err, &text);
                            }
                        }
                    }
                }
                AgentChatCommand::JumpToTerminal => {
                    if let Some(chat_win) = win_id {
                        if let Some(comp) = self.find_companion_terminal_for_chat(chat_win) {
                            if self.wm.z_stack_siblings(chat_win).contains(&comp) {
                                self.dispatch_wm_action(WmAction::PromoteZStackLayer(comp));
                            } else {
                                self.focus_and_raise(comp);
                            }
                            self.drain_wm_effects();
                        }
                    }
                }
                AgentChatCommand::OpenLink(raw) => {
                    let origin = match binding
                        .host
                        .as_deref()
                        .map(str::trim)
                        .filter(|h| !h.is_empty() && !self.is_this_machine_host(h))
                    {
                        Some(host) => LinkOrigin::Remote {
                            host: host.to_owned(),
                        },
                        None => LinkOrigin::Local,
                    };
                    let base_dir = self.chat_link_base_dir(win_id, &binding);
                    let kind = parse_chat_link_kind(&raw);
                    self.activate_link(
                        output_id,
                        kind,
                        &raw,
                        None,
                        origin,
                        base_dir.as_deref(),
                        false,
                    );
                }
                AgentChatCommand::CopyText(text) => {
                    self.write_stage_clipboard(text);
                }
                AgentChatCommand::CopyPrimary(text) => {
                    #[cfg(target_os = "linux")]
                    {
                        if let Some(cb) = self.clipboard.as_mut() {
                            cb.set_primary_text(text);
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        self.write_stage_clipboard(text);
                    }
                }
                AgentChatCommand::RequestPaste => {
                    self.queue_clipboard_paste(
                        crate::app::PasteTarget::Surface(sid),
                        crate::clipboard::ClipboardTarget::Clipboard,
                    );
                }
            }
        }
        self.screens.mark_redraw_all();
        true
    }

    fn chat_link_base_dir(
        &self,
        chat_win: Option<WindowId>,
        binding: &AgentChatBinding,
    ) -> Option<PathBuf> {
        let fleet = self.fleet.view();
        if fleet.is_connected() {
            let local = self.fleet_match_local_host(&fleet);
            if let Some(agent) = Self::find_fleet_agent_for_binding(&fleet, binding, &local) {
                let cwd = agent.cwd.trim();
                if !cwd.is_empty() {
                    return Some(PathBuf::from(cwd));
                }
            }
        }
        let comp_win = chat_win.and_then(|w| self.find_companion_terminal_for_chat(w))?;
        let comp_sid = self.wm.windows.get(&comp_win)?.surface;
        let HostProvider::Terminal(term) = self.providers.get(&comp_sid)? else {
            return None;
        };
        term.pwd()
            .filter(|p| !p.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| self.terminal_fallback_cwd(term).map(PathBuf::from))
    }

    /// Handle `Mod+Z` / `Mod+Shift+Z`: cycle the focused pane's Z-stack if stacked, else lazily
    /// mount & flip to an `AgentChat` layer on a fleet-matched terminal (or jump to its
    /// popped-out companion / home).
    pub(in crate::app) fn handle_cycle_z_stack_command(&mut self, forward: bool) {
        let Some(focused) = self.wm.seat.keyboard_focus else {
            return;
        };
        if self.wm.z_stack_siblings(focused).len() >= 2 {
            self.dispatch_wm_action(WmAction::CycleZStack { forward });
            return;
        }
        if self
            .wm
            .windows
            .get(&focused)
            .and_then(|w| self.providers.get(&w.surface))
            .is_some_and(|p| matches!(p, HostProvider::Terminal(_)))
        {
            let _ = self.open_or_flip_agent_chat_for_window(focused, true);
            return;
        }
        if let Some(home) = self
            .wm
            .windows
            .get(&focused)
            .and_then(|w| w.z_stack_home)
            .filter(|h| self.wm.windows.contains_key(h))
        {
            self.focus_and_raise(home);
        }
    }

    /// Compute titlebar Z-stack layer pills, lazy `CHAT` action chip, and pop-out/linked-home
    /// state for `win_id`.
    pub(in crate::app) fn build_titlebar_z_stack_state(
        &self,
        win_id: WindowId,
        win_surface: SurfaceId,
        win_title: &str,
        fleet: &FleetView,
    ) -> (Vec<TitleBarZLayer>, Option<String>, TitleBarZPopout) {
        let siblings = self.wm.z_stack_siblings(win_id);
        if siblings.len() >= 2 {
            let base_labels: Vec<&'static str> = siblings
                .iter()
                .map(|&sid| {
                    let w = self.wm.windows.get(&sid);
                    let prov = w.and_then(|w| self.providers.get(&w.surface));
                    let app_id = w.map_or("", |w| w.app_id.as_str());
                    z_layer_base_label(prov, app_id)
                })
                .collect();
            let mut z_layers = Vec::with_capacity(siblings.len());
            for (idx, &sid) in siblings.iter().enumerate() {
                let base = base_labels[idx];
                let dup_total = base_labels.iter().filter(|&&l| l == base).count();
                let label = if dup_total > 1 {
                    let nth = base_labels[..=idx].iter().filter(|&&l| l == base).count();
                    format!("{base} {nth}")
                } else {
                    base.to_owned()
                };
                let urgent = self.wm.windows.get(&sid).is_some_and(|w| w.flags.urgent);
                z_layers.push(TitleBarZLayer {
                    window_id: sid.0,
                    label,
                    active: sid == win_id,
                    urgent,
                });
            }
            return (z_layers, None, TitleBarZPopout::CanPopOut);
        }

        let z_popout = self
            .wm
            .windows
            .get(&win_id)
            .and_then(|w| w.z_stack_home)
            .and_then(|home_id| self.wm.windows.get(&home_id))
            .map_or(TitleBarZPopout::None, |home_win| {
                let home_label =
                    z_layer_base_label(self.providers.get(&home_win.surface), &home_win.app_id)
                        .to_owned();
                TitleBarZPopout::PoppedOut { home_label }
            });

        let has_popped_out_chat = self.find_agent_chat_for_window(win_id).is_some();
        let z_chat_action = if !self.wm.is_floating_window(win_id)
            && !has_popped_out_chat
            && self
                .match_fleet_agent_for_surface(fleet, win_surface, win_title)
                .is_some()
        {
            Some("CHAT".to_owned())
        } else {
            None
        };

        (Vec::new(), z_chat_action, z_popout)
    }

    /// Short display label for a window used in context menu rows (e.g. `"TERM"`, `"CHAT"`).
    pub(in crate::app) fn z_stack_short_label(&self, win_id: WindowId) -> String {
        let Some(win) = self.wm.windows.get(&win_id) else {
            return "Pane".to_owned();
        };
        z_layer_base_label(self.providers.get(&win.surface), &win.app_id).to_owned()
    }
}

#[cfg(test)]
mod tests {
    use glam::{Vec2, Vec3};
    use glyph_compose::WindowContent;
    use glyph_port::{Modifiers, MouseButton, SurfaceInput};
    use glyph_ui::{
        CHAT_JUMP_TERMINAL_HIT_ID, TITLEBAR_ZCHAT_HIT_PREFIX, TITLEBAR_ZLAYER_HIT_PREFIX,
        TITLEBAR_ZPOP_HIT_PREFIX, TITLEBAR_ZRESTACK_HIT_PREFIX,
    };
    use glyph_wm::{CameraProjection, OutputId, SplitPlacement, WindowId, WmAction};
    use term_session::Target;

    use super::*;
    use crate::app::control::tests::{private_dir, test_app};
    use crate::context_menu::{MenuAction, MenuTarget};
    use crate::fleet_bridge::{AgentStatus, FleetAgent, FleetBridge, FleetHostInfo};
    use crate::input::HostKeyCommand;
    use crate::state_store::WindowBindingKind;

    fn project_px(cam: &glyph_compose::StageCamera, world: Vec3, vp: (f32, f32)) -> Vec2 {
        let ndc = cam.view_proj(vp).project_point3(world);
        Vec2::new((ndc.x + 1.0) * 0.5 * vp.0, (1.0 - ndc.y) * 0.5 * vp.1)
    }

    fn setup_stage_with_fleet(
        tag: &str,
        agents: Vec<FleetAgent>,
    ) -> (crate::app::tests::ScratchDir, StageApp, OutputId) {
        let dir = private_dir(tag);
        let mut app = test_app(&dir.0);
        let out = *app.wm.outputs.keys().next().expect("primary output");
        let vp = app.wm.outputs[&out].logical_size;
        app.screens.register_test_camera(out, vp);
        app.install_output_hud_layers(out);
        app.live_config.anim.enabled = false;
        app.terms.local = Target::namespace("agents");
        app.fleet = FleetBridge::with_fixed_hosts(
            Some("workstation-1".to_owned()),
            vec![FleetHostInfo {
                name: "workstation-1".to_owned(),
                is_local: true,
                up: true,
                ..FleetHostInfo::default()
            }],
            agents,
        );
        (dir, app, out)
    }

    fn open_local_terminal(app: &mut StageApp, id: &str) -> (WindowId, SurfaceId) {
        let local = app.terms.local.clone();
        app.open_terminal_window(
            local,
            id.to_owned(),
            None,
            "ready",
            SplitPlacement::Default,
            true,
        )
        .expect("open local terminal")
    }

    fn local_worker_agent(status: AgentStatus) -> FleetAgent {
        FleetAgent {
            name: "worker".to_owned(),
            host: "workstation-1".to_owned(),
            status,
            session: "agent-worker".to_owned(),
            backend: "claude".to_owned(),
            namespace: "agents".to_owned(),
            session_id: "sess-worker".to_owned(),
            cwd: "/tmp".to_owned(),
            ..FleetAgent::default()
        }
    }

    #[test]
    fn lazy_mod_z_opens_agent_chat_renders_ui_cycles_and_pops_out_and_restacks() {
        let (_dir, mut app, out) = setup_stage_with_fleet(
            "zstk-lazy-cycle",
            vec![local_worker_agent(AgentStatus::Idle)],
        );
        let (term_win, _) = open_local_terminal(&mut app, "agent-worker");
        app.drain_wm_effects();

        // Before Mod+Z: fleet-matched terminal shows lazy `zchat:<term>` chip and no `zlayer:` pills.
        let prepared = app.prepare_base_windows(out);
        let term_tb = &prepared
            .iter()
            .find(|p| p.id == term_win)
            .expect("term prepared")
            .title_bar;
        assert!(
            term_tb
                .hit_boxes
                .iter()
                .any(|h| h.id == format!("{TITLEBAR_ZCHAT_HIT_PREFIX}{}", term_win.0)),
            "expected lazy CHAT chip on fleet-matched terminal"
        );
        assert!(
            !term_tb
                .hit_boxes
                .iter()
                .any(|h| h.id.starts_with(TITLEBAR_ZLAYER_HIT_PREFIX)),
            "single-layer pane must not render Z-stack pills yet"
        );

        // Press Mod+Z -> lazily opens AgentChat in Z-stack and focuses it.
        app.dispatch_host_key_command(None, out, HostKeyCommand::CycleZStack { forward: true });
        let chat_win = app
            .wm
            .seat
            .keyboard_focus
            .expect("AgentChat focused after lazy Mod+Z");
        assert_ne!(chat_win, term_win);
        let chat_sid = app.wm.windows[&chat_win].surface;
        assert!(matches!(
            app.providers.get(&chat_sid),
            Some(HostProvider::AgentChat(_))
        ));
        assert_eq!(app.wm.z_stack_siblings(term_win).len(), 2);

        // `prepare_base_windows` + `build_window_draws` emit `WindowContent::Ui` for AgentChat,
        // and titlebar now displays Z-stack pills + pop-out chip without redundant `zchat:`.
        let prepared = app.prepare_base_windows(out);
        let chat_pw = prepared
            .iter()
            .find(|p| p.id == chat_win)
            .expect("chat prepared");
        assert!(chat_pw.ui_draw_list.is_some());
        assert!(chat_pw
            .title_bar
            .hit_boxes
            .iter()
            .any(|h| h.id == format!("{TITLEBAR_ZLAYER_HIT_PREFIX}{}", chat_win.0)));
        assert!(chat_pw
            .title_bar
            .hit_boxes
            .iter()
            .any(|h| h.id == format!("{TITLEBAR_ZLAYER_HIT_PREFIX}{}", term_win.0)));
        assert!(chat_pw
            .title_bar
            .hit_boxes
            .iter()
            .any(|h| h.id == format!("{TITLEBAR_ZPOP_HIT_PREFIX}{}", chat_win.0)));
        assert!(!chat_pw
            .title_bar
            .hit_boxes
            .iter()
            .any(|h| h.id.starts_with(TITLEBAR_ZCHAT_HIT_PREFIX)));
        let draws = StageApp::build_window_draws(&prepared, &[], [0.1, 0.1, 0.1, 1.0], true);
        let chat_draw = draws.iter().find(|d| d.id == chat_win).expect("chat draw");
        assert!(matches!(chat_draw.content, WindowContent::Ui(_)));

        // Second Mod+Z flips back to the terminal.
        app.dispatch_host_key_command(None, out, HostKeyCommand::CycleZStack { forward: true });
        assert_eq!(app.wm.seat.keyboard_focus, Some(term_win));

        // Mod+Alt+Z pops AgentChat out side-by-side right of term, keeping `z_stack_home = term`.
        app.dispatch_host_key_command(None, out, HostKeyCommand::ToggleZStackPopOut);
        assert_eq!(app.wm.z_stack_siblings(term_win).len(), 1);
        assert_eq!(app.wm.windows[&chat_win].z_stack_home, Some(term_win));
        assert!(
            app.wm.windows[&term_win].local_rect.x < app.wm.windows[&chat_win].local_rect.x,
            "parent terminal must stay anchored on the left when companion pops out"
        );
        let prepared_pop = app.prepare_base_windows(out);
        let popped_tb = &prepared_pop
            .iter()
            .find(|p| p.id == chat_win)
            .expect("popped chat prepared")
            .title_bar;
        assert!(popped_tb
            .hit_boxes
            .iter()
            .any(|h| h.id == format!("{TITLEBAR_ZRESTACK_HIT_PREFIX}{}", chat_win.0)));

        // Mod+Alt+Z again on the popped-out companion tucks it right back into term's Z-stack.
        app.focus_and_raise(chat_win);
        app.drain_wm_effects();
        app.dispatch_host_key_command(None, out, HostKeyCommand::ToggleZStackPopOut);
        assert_eq!(app.wm.z_stack_siblings(term_win).len(), 2);
    }

    #[test]
    fn perspective_3d_prepares_z_stack_back_to_front_and_minimap_filters_back_layers() {
        let (_dir, mut app, out) = setup_stage_with_fleet(
            "zstk-3d-order-minimap",
            vec![local_worker_agent(AgentStatus::Processing)],
        );
        let (term_win, _) = open_local_terminal(&mut app, "agent-worker");
        let chat_win = app
            .open_or_flip_agent_chat_for_window(term_win, false)
            .expect("mount chat behind term");
        app.dispatch_wm_action(WmAction::SetProjection(CameraProjection::Perspective));
        app.drain_wm_effects();

        // Both layers are visible in 3D, with back layer (`chat_win`) strictly behind `term_win`
        // AND emitted BEFORE `term_win` in `prepare_base_windows` for back-to-front compositing.
        let prepared = app.prepare_base_windows(out);
        let chat_idx = prepared
            .iter()
            .position(|p| p.id == chat_win)
            .expect("back chat visible in 3D");
        let term_idx = prepared
            .iter()
            .position(|p| p.id == term_win)
            .expect("front term visible in 3D");
        assert!(
            chat_idx < term_idx,
            "back layer (idx {chat_idx}) must draw before front layer (idx {term_idx})"
        );
        assert!(
            prepared[chat_idx].transform.translation.z < prepared[term_idx].transform.translation.z,
            "back layer must recede along -Z"
        );

        // Minimap filters out tiled back layers (`z_stack_depth > 0`) even when visible in 3D.
        let out_snap = app.wm.outputs[&out].clone();
        let mm = app.build_minimap_model_for(&out_snap, None);
        let active_ws = mm
            .workspaces
            .iter()
            .find(|w| w.active)
            .expect("active workspace in minimap");
        assert!(active_ws.windows.iter().any(|w| w.window_id == term_win.0));
        assert!(
            active_ws.windows.iter().all(|w| w.window_id != chat_win.0),
            "3D-visible back layer must not duplicate on 2D minimap"
        );
    }

    #[test]
    fn auto_attach_chat_mounts_once_without_duplicates_including_across_pop_out() {
        let (_dir, mut app, out) = setup_stage_with_fleet(
            "zstk-auto-attach",
            vec![local_worker_agent(AgentStatus::Idle)],
        );
        let (term_win, _) = open_local_terminal(&mut app, "agent-worker");
        app.drain_wm_effects();

        let mut next = app.live_config.clone();
        next.fleet.auto_attach_chat = true;
        app.apply_live_config_inner(next, false, false)
            .expect("apply auto_attach_chat");

        assert_eq!(app.wm.seat.keyboard_focus, Some(term_win));
        assert_eq!(app.wm.z_stack_siblings(term_win).len(), 2);
        let chat_count = |app: &StageApp| {
            app.providers
                .values()
                .filter(|p| matches!(p, HostProvider::AgentChat(_)))
                .count()
        };
        assert_eq!(chat_count(&app), 1);

        // Re-running sync is idempotent.
        assert!(!app.sync_auto_attach_agent_chats());
        assert_eq!(chat_count(&app), 1);

        // Popping chat out side-by-side keeps `z_stack_home = Some(term_win)` so auto-attach
        // never spawns a second duplicate AgentChat behind `term_win`.
        app.dispatch_host_key_command(None, out, HostKeyCommand::ToggleZStackPopOut);
        assert_eq!(app.wm.z_stack_siblings(term_win).len(), 1);
        assert!(!app.sync_auto_attach_agent_chats());
        assert_eq!(chat_count(&app), 1);
    }

    #[test]
    fn remote_terminal_matches_remote_fleet_agent_by_termd_id() {
        let remote_agent = FleetAgent {
            name: "peer-lead".to_owned(),
            host: "Peer-Laptop-2".to_owned(),
            status: AgentStatus::Processing,
            session: "agent-peer-lead".to_owned(),
            backend: "claude".to_owned(),
            session_id: "sess-peer".to_owned(),
            ..FleetAgent::default()
        };
        let (_dir, mut app, _out) = setup_stage_with_fleet("zstk-remote-match", vec![remote_agent]);
        let (remote_win, _) = app
            .open_terminal_window(
                Target::bus_stream("/run/bus/stream.sock", "Peer-Laptop-2", "agents"),
                "agent-peer-lead".to_owned(),
                Some("zsh".to_owned()),
                "ready",
                SplitPlacement::Default,
                true,
            )
            .expect("open remote terminal");
        app.drain_wm_effects();

        let chat_win = app
            .open_or_flip_agent_chat_for_window(remote_win, true)
            .expect("remote terminal matches remote fleet agent by id");
        let chat_sid = app.wm.windows[&chat_win].surface;
        let Some(HostProvider::AgentChat(chat)) = app.providers.get(&chat_sid) else {
            panic!("expected AgentChatProvider");
        };
        assert_eq!(chat.binding().agent_name, "peer-lead");
        assert_eq!(chat.binding().host.as_deref(), Some("Peer-Laptop-2"));
    }

    #[test]
    fn titlebar_zchat_zlayer_and_zpop_clicks_work_end_to_end() {
        let (_dir, mut app, out) = setup_stage_with_fleet(
            "zstk-titlebar-clicks",
            vec![local_worker_agent(AgentStatus::Idle)],
        );
        let (term_win, _) = open_local_terminal(&mut app, "agent-worker");
        app.drain_wm_effects();
        app.sync_and_snap_camera(out);

        let click_tb_hit = |app: &mut StageApp, win_id: WindowId, hit_id: &str| {
            let (prepared, built_huds) = app.run_presentation_forward_pass(out);
            app.store_frame_tables(out, &prepared, &built_huds);
            let tb = app.window_titlebars[&win_id].clone();
            let hb = tb
                .hit_boxes
                .iter()
                .find(|h| h.id == hit_id)
                .unwrap_or_else(|| panic!("missing titlebar hit box {hit_id}"));
            let win = &app.wm.windows[&win_id];
            let world = win.pose.transform_point(Vec3::new(
                hb.rect[0] + hb.rect[2] * 0.5,
                -(hb.rect[1] + hb.rect[3] * 0.5),
                0.0,
            ));
            let (vp, cam) = app.output_view(out).expect("output view");
            let px = project_px(&cam, world, vp);
            assert!(
                !app.drag_press(out, px, MouseButton::Left),
                "Z-stack titlebar chip {hit_id} must not be swallowed by DragController"
            );
            app.router_button(out, px, true, MouseButton::Left);
            app.router_button(out, px, false, MouseButton::Left);
        };

        // Click `zchat:<term>` -> mounts and flips to AgentChat.
        click_tb_hit(
            &mut app,
            term_win,
            &format!("{TITLEBAR_ZCHAT_HIT_PREFIX}{}", term_win.0),
        );
        let chat_win = app.wm.seat.keyboard_focus.expect("chat focused");
        assert_ne!(chat_win, term_win);

        // Click `zlayer:<term>` on chat's titlebar -> flips back to terminal.
        click_tb_hit(
            &mut app,
            chat_win,
            &format!("{TITLEBAR_ZLAYER_HIT_PREFIX}{}", term_win.0),
        );
        assert_eq!(app.wm.seat.keyboard_focus, Some(term_win));

        // Click `zpop:<term>` -> pops chat out side-by-side.
        click_tb_hit(
            &mut app,
            term_win,
            &format!("{TITLEBAR_ZPOP_HIT_PREFIX}{}", term_win.0),
        );
        assert_eq!(app.wm.z_stack_siblings(term_win).len(), 1);
        assert_eq!(app.wm.windows[&chat_win].z_stack_home, Some(term_win));
    }

    #[test]
    fn waiting_jump_and_state_file_roundtrip_preserve_z_stack_and_home() {
        let (_dir, mut app, out) = setup_stage_with_fleet(
            "zstk-waiting-persist",
            vec![local_worker_agent(AgentStatus::Waiting)],
        );
        let (term_win, _) = open_local_terminal(&mut app, "agent-worker");
        let chat_win = app
            .open_or_flip_agent_chat_for_window(term_win, true)
            .expect("open chat");
        let chat_sid = app.wm.windows[&chat_win].surface;
        let _ = app.prepare_base_windows(out);

        // Waiting status renders `chat:jump_terminal`; clicking it jumps back to companion terminal!
        let jump_pt = {
            let Some(HostProvider::AgentChat(chat)) = app.providers.get(&chat_sid) else {
                panic!("expected chat provider");
            };
            let dl = chat.ui_draw_list().expect("chat draw list");
            let hb = dl
                .hit_boxes
                .iter()
                .find(|h| h.id == CHAT_JUMP_TERMINAL_HIT_ID)
                .expect("waiting banner jump_terminal hit box");
            (hb.rect[0] + hb.rect[2] * 0.5, hb.rect[1] + hb.rect[3] * 0.5)
        };
        app.route_surface_events(vec![(
            chat_sid,
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: jump_pt.0,
                y: jump_pt.1,
                mods: Modifiers::default(),
            },
        )]);
        app.drain_wm_effects();
        assert_eq!(
            app.wm.seat.keyboard_focus,
            Some(term_win),
            "clicking Waiting banner must flip back to companion terminal"
        );

        // Persist StageStateFile through real JSON serde round-trip and reload into a brand-new
        // StageApp with the same live terminal.
        let saved = app.build_stage_state();
        assert!(saved.bindings.iter().any(|b| matches!(
            &b.kind,
            WindowBindingKind::AgentChat { agent_name, .. } if agent_name == "worker"
        )));
        let json = serde_json::to_string(&saved).expect("serialize StageStateFile with AgentChat");
        let decoded: crate::state_store::StageStateFile =
            serde_json::from_str(&json).expect("deserialize StageStateFile with AgentChat");

        let (_dir2, mut restored_app, restored_out) = setup_stage_with_fleet(
            "zstk-waiting-persist-2",
            vec![local_worker_agent(AgentStatus::Idle)],
        );
        let (live_term, _) = open_local_terminal(&mut restored_app, "agent-worker");
        restored_app.apply_persisted_state(restored_out, decoded);
        assert_eq!(
            restored_app.wm.z_stack_siblings(live_term).len(),
            2,
            "persisted AgentChat must restore right back into its saved Z-stack after JSON round-trip"
        );
        // Restored companion also participates in H1 cascade-close when its terminal closes.
        restored_app.dispatch_wm_action(WmAction::CloseWindow(live_term));
        restored_app.drain_wm_effects();
        assert!(
            restored_app
                .providers
                .values()
                .all(|p| !matches!(p, HostProvider::AgentChat(_))),
            "closing a restored terminal must also close its companion AgentChat"
        );
    }

    #[test]
    fn closing_terminal_closes_stacked_and_popped_out_chat_and_prevents_duplicates() {
        let (_dir, mut app, out) = setup_stage_with_fleet(
            "zstk-close-cascade",
            vec![local_worker_agent(AgentStatus::Idle)],
        );
        // Case 1: stacked chat closes with its terminal.
        let (term_win, _) = open_local_terminal(&mut app, "agent-worker");
        let chat_win = app
            .open_or_flip_agent_chat_for_window(term_win, true)
            .expect("open chat");
        app.dispatch_wm_action(WmAction::CloseWindow(term_win));
        app.drain_wm_effects();
        assert!(!app.wm.windows.contains_key(&chat_win));
        assert!(app
            .providers
            .values()
            .all(|p| !matches!(p, HostProvider::AgentChat(_))));

        // Case 2: popped-out chat also closes with its terminal; re-opening mounts exactly 1 chat.
        let (term2, _) = open_local_terminal(&mut app, "agent-worker");
        let chat2 = app
            .open_or_flip_agent_chat_for_window(term2, true)
            .expect("open chat 2");
        app.dispatch_host_key_command(None, out, HostKeyCommand::ToggleZStackPopOut);
        assert_eq!(app.wm.z_stack_siblings(term2).len(), 1);
        app.dispatch_wm_action(WmAction::CloseWindow(term2));
        app.drain_wm_effects();
        assert!(!app.wm.windows.contains_key(&chat2));
        assert!(app
            .providers
            .values()
            .all(|p| !matches!(p, HostProvider::AgentChat(_))));

        let (term3, _) = open_local_terminal(&mut app, "agent-worker");
        let _ = app
            .open_or_flip_agent_chat_for_window(term3, true)
            .expect("open chat 3");
        let chat_count = app
            .providers
            .values()
            .filter(|p| matches!(p, HostProvider::AgentChat(_)))
            .count();
        assert_eq!(chat_count, 1);
    }

    #[test]
    fn closing_auto_attached_chat_suppresses_remount_and_floating_term_hides_chat_chip() {
        let (_dir, mut app, out) = setup_stage_with_fleet(
            "zstk-dismiss-float-stale",
            vec![local_worker_agent(AgentStatus::Waiting)],
        );
        let (term_win, _) = open_local_terminal(&mut app, "agent-worker");
        app.drain_wm_effects();

        // Enable auto-attach: mounts chat behind term.
        let mut next = app.live_config.clone();
        next.fleet.auto_attach_chat = true;
        app.apply_live_config_inner(next, false, false)
            .expect("apply auto_attach_chat");
        let chat_win = app
            .find_agent_chat_for_window(term_win)
            .expect("auto-attached chat");

        // M5: Waiting cue clears cleanly when agent leaves fleet or bus disconnects.
        app.dispatch_wm_action(WmAction::PromoteZStackLayer(chat_win));
        app.drain_wm_effects();
        let chat_sid = app.wm.windows[&chat_win].surface;
        let _ = app.prepare_base_windows(out);
        assert!(app.providers[&chat_sid]
            .ui_draw_list()
            .unwrap()
            .hit_boxes
            .iter()
            .any(|h| h.id == CHAT_JUMP_TERMINAL_HIT_ID));
        app.fleet = FleetBridge::with_fixed_hosts(Some("workstation-1".to_owned()), vec![], vec![]);
        assert!(app.sync_agent_chat_statuses());
        let _ = app.prepare_base_windows(out);
        assert!(
            !app.providers[&chat_sid]
                .ui_draw_list()
                .unwrap()
                .hit_boxes
                .iter()
                .any(|h| h.id == CHAT_JUMP_TERMINAL_HIT_ID),
            "Waiting cue must clear when agent leaves the fleet"
        );

        // M9: Failed OP_SEND restores the user's draft into the composer alongside the error.
        app.route_surface_events(vec![
            (
                chat_sid,
                SurfaceInput::Key {
                    key: "i".to_owned(),
                    code: Some("KeyI".to_owned()),
                    text: Some("i".to_owned()),
                    pressed: true,
                    repeat: false,
                    mods: Modifiers::default(),
                },
            ),
            (chat_sid, SurfaceInput::Paste("keep my draft".to_owned())),
            (
                chat_sid,
                SurfaceInput::Key {
                    key: "Enter".to_owned(),
                    code: Some("Enter".to_owned()),
                    text: None,
                    pressed: true,
                    repeat: false,
                    mods: Modifiers {
                        ctrl: true,
                        ..Modifiers::default()
                    },
                },
            ),
        ]);
        let _ = app.prepare_base_windows(out);
        let dl = app.providers[&chat_sid].ui_draw_list().unwrap();
        let all_texts = dl
            .texts
            .iter()
            .chain(dl.clips.iter().flat_map(|c| c.texts.iter()));
        assert!(
            all_texts.clone().any(|t| t.text.contains("keep my draft")),
            "failed send must restore the typed draft into the composer"
        );

        // M3: Closing the chat explicitly suppresses auto-attach re-mounting.
        app.fleet = FleetBridge::with_fixed_hosts(
            Some("workstation-1".to_owned()),
            vec![],
            vec![local_worker_agent(AgentStatus::Idle)],
        );
        app.dispatch_wm_action(WmAction::CloseWindow(chat_win));
        app.drain_wm_effects();
        assert!(!app.sync_auto_attach_agent_chats());
        assert!(app.find_agent_chat_for_window(term_win).is_none());

        // M4: Floating fleet terminal emits no `zchat:` chip and refuses open/auto-attach.
        app.dismissed_auto_attach_chats.remove(&term_win);
        app.focus_and_raise(term_win);
        app.dispatch_wm_action(WmAction::ToggleFloating);
        app.drain_wm_effects();
        assert!(app.wm.is_floating_window(term_win));
        let prepared = app.prepare_base_windows(out);
        let tb = &prepared
            .iter()
            .find(|p| p.id == term_win)
            .expect("floating term prepared")
            .title_bar;
        assert!(
            !tb.hit_boxes
                .iter()
                .any(|h| h.id.starts_with(TITLEBAR_ZCHAT_HIT_PREFIX)),
            "floating terminal must not advertise dead CHAT chip"
        );
        assert!(app
            .open_or_flip_agent_chat_for_window(term_win, true)
            .is_none());
        assert!(!app.sync_auto_attach_agent_chats());
    }

    #[test]
    fn context_menu_offers_z_stack_actions_and_closing_chat_captures_ui_ghost() {
        let (_dir, mut app, out) = setup_stage_with_fleet(
            "zstk-ctx-ghost",
            vec![local_worker_agent(AgentStatus::Idle)],
        );
        let (t1, _) = open_local_terminal(&mut app, "agent-worker");
        let (t2, _) = open_local_terminal(&mut app, "plain-shell");
        app.drain_wm_effects();

        // Fleet-matched terminal offers "Open Agent Chat"; plain adjacent terminal offers "Stack Behind TERM".
        app.open_context_menu(out, Vec2::new(100.0, 100.0), MenuTarget::Window(t1));
        assert!(app
            .context_menu
            .model()
            .items
            .iter()
            .any(|it| it.label == "Open Agent Chat"));
        app.close_context_menu();

        app.open_context_menu(out, Vec2::new(100.0, 100.0), MenuTarget::Window(t2));
        let attach_idx = app
            .context_menu
            .model()
            .items
            .iter()
            .position(|it| it.label == "Stack Behind TERM")
            .expect("general AttachToZStack action between adjacent panes");
        let outcome = app.context_menu.activate(attach_idx);
        assert_eq!(
            outcome,
            crate::context_menu::MenuOutcome::Run(MenuAction::AttachToZStack(t1))
        );
        app.close_context_menu();

        // Closing an AgentChat with Pop3d enabled captures its UiDrawList into ClosingGhostDraw.
        let chat_win = app
            .open_or_flip_agent_chat_for_window(t1, true)
            .expect("open chat");
        app.live_config.anim.enabled = true;
        app.live_config.anim.pane_transition = crate::anim::PaneTransitionMode::Pop3d;
        app.animator.snap_all(&app.wm);
        let _ = app.prepare_base_windows(out);
        app.dispatch_wm_action(WmAction::CloseWindow(chat_win));
        app.drain_wm_effects();

        let ghosts = app.closing_ghosts.draws_for_output(out);
        let ghost = ghosts
            .iter()
            .find(|g| g.ui_draw_list.is_some())
            .expect("closing AgentChat ghost should snapshot its UiDrawList");
        let draws = StageApp::build_window_draws(&[], std::slice::from_ref(ghost), [0.1; 4], true);
        assert!(matches!(draws[0].content, WindowContent::Ui(_)));
    }

    #[test]
    fn agent_chat_copy_interception_live_enter_to_send_sync_and_cursor_hints() {
        let (_dir, mut app, out) = setup_stage_with_fleet(
            "zstk-chat-polish",
            vec![local_worker_agent(AgentStatus::Idle)],
        );
        let (term_win, _) = open_local_terminal(&mut app, "agent-worker");
        let chat_win = app
            .open_or_flip_agent_chat_for_window(term_win, true)
            .expect("open chat");
        let chat_sid = app.wm.windows[&chat_win].surface;
        app.wm.dispatch(WmAction::FocusWindow(chat_win));
        let _ = app.prepare_base_windows(out);

        // Host Copy & Paste keybinds both route to a focused AgentChat window.
        assert!(app.should_intercept_keybind(&crate::input::HostKeyCommand::Copy, false));
        assert!(app.should_intercept_keybind(&crate::input::HostKeyCommand::Paste, false));

        // Composer resize grip & input report NsResize and Text cursor hints.
        let dl = app.providers[&chat_sid].ui_draw_list().unwrap();
        let grip = dl
            .hit_boxes
            .iter()
            .find(|hb| hb.id == glyph_ui::CHAT_COMPOSER_RESIZE_HIT_ID)
            .expect("composer resize grip hit box")
            .rect;
        let comp = dl
            .hit_boxes
            .iter()
            .find(|hb| hb.id == glyph_ui::CHAT_COMPOSER_HIT_ID)
            .expect("composer hit box")
            .rect;
        if let Some(HostProvider::AgentChat(chat)) = app.providers.get(&chat_sid) {
            assert_eq!(
                chat.cursor_hint_at(grip[0] + grip[2] * 0.5, grip[1] + grip[3] * 0.5),
                crate::providers::ChatCursorHint::NsResize
            );
            assert_eq!(
                chat.cursor_hint_at(comp[0] + 10.0, comp[1] + 10.0),
                crate::providers::ChatCursorHint::Text
            );
        } else {
            panic!("expected AgentChat provider");
        }

        // Flipping `fleet.chat_enter_to_send` syncs live to open AgentChat providers so Enter sends.
        app.live_config.fleet.chat_enter_to_send = true;
        assert!(app.sync_agent_chat_preferences());
        app.fleet = FleetBridge::disabled();
        app.route_surface_events(vec![
            (chat_sid, SurfaceInput::Paste("send via enter".to_owned())),
            (
                chat_sid,
                SurfaceInput::Key {
                    key: "Enter".to_owned(),
                    code: Some("Enter".to_owned()),
                    text: None,
                    pressed: true,
                    repeat: false,
                    mods: Modifiers::default(),
                },
            ),
        ]);
        let _ = app.prepare_base_windows(out);
        let dl = app.providers[&chat_sid].ui_draw_list().unwrap();
        assert!(
            dl.texts.iter().any(|t| !t.text.is_empty()),
            "rebuilt draw list after live enter-to-send"
        );
        // When Enter sent while disconnected, draft was restored (not turned into a newline!).
        let all_texts: Vec<&str> = dl
            .texts
            .iter()
            .chain(dl.clips.iter().flat_map(|c| c.texts.iter()))
            .map(|t| t.text.as_str())
            .collect();
        assert!(
            all_texts.iter().any(|t| t.contains("send via enter")),
            "live enter-to-send must submit (and restore on disconnected error): {all_texts:?}"
        );

        // Per-pane font zoom (`Mod+=`/`-`/`0`) zooms the focused AgentChat window via HostProvider.
        let base_px = app.providers[&chat_sid].font_px().expect("chat font_px");
        let zoomed_in = app
            .dispatch_content_zoom(crate::app::input::ZoomAction::In { repeat: false })
            .expect("zoom in chat");
        assert!(zoomed_in.changed);
        assert!(zoomed_in.font_px > base_px);
        assert_eq!(
            app.providers[&chat_sid].font_px_override(),
            Some(zoomed_in.font_px)
        );
        let reset = app
            .dispatch_content_zoom(crate::app::input::ZoomAction::Reset)
            .expect("zoom reset chat");
        assert!(reset.changed);
        assert_eq!(app.providers[&chat_sid].font_px_override(), None);
        assert!((reset.font_px - base_px).abs() < 1e-3);
    }
}
