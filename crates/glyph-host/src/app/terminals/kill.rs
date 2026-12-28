//! Two-step terminal, group, and window permanent kill / stop arming and dispatch.

use std::time::Instant;

use glyph_wm::{SurfaceId, WindowId, WmAction};
use term_session::{NsState, Target};

use super::group_key;
use crate::app::{KillArmOutcome, StageApp};
use crate::keybinds::KeybindAction;
use crate::kill_arm::{ArmedBy, ArmedKillTarget};
use crate::providers::terminal::TerminalProvider;
use crate::providers::HostProvider;

impl StageApp {
    /// The two-step stop of a whole group: the first press arms it (the notice names the group
    /// and its count), the second, from the same caller (`by`), asks termd to stop it.
    pub(in crate::app) fn trigger_stop_group(
        &mut self,
        key: &str,
        by: ArmedBy,
    ) -> Result<bool, String> {
        let Some(target) = self.terms.group_target(key) else {
            let _ = self.kill_arm.cancel();
            return Err(format!("no group {key:?}"));
        };
        let now = Instant::now();
        self.screens.mark_redraw_all();
        let live_since = match self.terms.sync.snapshot.namespaces.get(&target) {
            Some(NsState::Live(_)) => self
                .terms
                .sync
                .live_since
                .get(&target)
                .copied()
                .unwrap_or(0),
            _ => {
                let _ = self.kill_arm.cancel();
                return Err(format!("group {key:?} is not live"));
            }
        };
        match self.kill_arm.trigger(
            ArmedKillTarget::Group {
                target: target.clone(),
                live_since,
                by,
            },
            now,
        ) {
            KillArmOutcome::Armed(_) => Ok(true),
            KillArmOutcome::Confirmed(_) => {
                let count = self.terms.terminals_of(&target).len();
                self.terms.dir.stop(&target).inspect_err(|err| {
                    self.record_diagnostic_error("terminal", "STOP ERR", err.clone());
                })?;
                self.diagnostics.record(
                    "info",
                    "terminal",
                    format!("stopping group '{key}' ({count} terminals)"),
                );
                Ok(false)
            }
        }
    }

    pub(super) fn terminal_mut(&mut self, surface: SurfaceId) -> Option<&mut TerminalProvider> {
        match self.providers.get_mut(&surface) {
            Some(HostProvider::Terminal(term)) => Some(term),
            _ => None,
        }
    }

    /// The window showing terminal `id` of `target`, if one is open.
    pub(in crate::app) fn terminal_surface(&self, target: &Target, id: &str) -> Option<SurfaceId> {
        self.providers.iter().find_map(|(&sid, p)| match p {
            HostProvider::Terminal(t) if t.target() == target && t.id() == id => Some(sid),
            _ => None,
        })
    }

    /// Asks termd to kill terminal `id` of `target`. Its window, if it has one, says it is
    /// closing until termd lists the terminal closed; a refusal puts it back and shows why.
    pub(in crate::app) fn kill_terminal(&mut self, target: &Target, id: &str) {
        match self.terms.dir.kill(target, id) {
            Ok(ticket) => {
                if let Some(sid) = self.terminal_surface(target, id) {
                    self.terms.sync.kills.insert(ticket, sid);
                    if let Some(term) = self.terminal_mut(sid) {
                        term.set_closing(true);
                    }
                }
                let group = group_key(target);
                self.diagnostics.record(
                    "info",
                    "terminal",
                    format!("closing terminal '{group}/{id}'"),
                );
            }
            Err(err) => self.record_diagnostic_error("terminal", "KILL ERR", err),
        }
        self.screens.mark_redraw_all();
    }

    /// The two-step kill of dock terminal `termd_id` (`<group>/<id>`).
    pub(in crate::app) fn trigger_kill_hidden_terminal(&mut self, termd_id: &str) {
        let now = Instant::now();
        let Some((target, id)) = self.terms.terminal_key(termd_id) else {
            let _ = self.kill_arm.cancel();
            return;
        };
        match self
            .kill_arm
            .trigger(ArmedKillTarget::Terminal(target.clone(), id.clone()), now)
        {
            KillArmOutcome::Armed(_) => {
                tracing::info!(
                    target: "glyph_host::terminal",
                    termd_id = %termd_id,
                    "armed permanent kill for hidden terminal (click again within 3s)"
                );
                self.screens.mark_redraw_all();
            }
            KillArmOutcome::Confirmed(_) => self.kill_terminal(&target, &id),
        }
    }

    /// What a two-step kill of `(win_id, surface)` arms: its terminal when `surface` hosts one
    /// (works even after `win_id` has been removed from `self.wm.windows` during close).
    pub(in crate::app) fn surface_kill_target(
        &self,
        win_id: WindowId,
        surface: SurfaceId,
    ) -> ArmedKillTarget {
        match self.providers.get(&surface) {
            Some(HostProvider::Terminal(t)) => {
                ArmedKillTarget::Terminal(t.target().clone(), t.id().to_owned())
            }
            _ => ArmedKillTarget::Window(win_id),
        }
    }

    /// What a two-step kill of window `win_id` arms: its terminal when it shows one, so `Mod+X`
    /// on the window and the terminal's dock row arm and confirm the same kill.
    pub(in crate::app) fn window_kill_target(&self, win_id: WindowId) -> ArmedKillTarget {
        match self.wm.windows.get(&win_id).map(|w| w.surface) {
            Some(sid) => self.surface_kill_target(win_id, sid),
            None => ArmedKillTarget::Window(win_id),
        }
    }

    pub(in crate::app) fn trigger_kill_focused_window(&mut self) {
        let Some(win_id) = self.wm.seat.keyboard_focus else {
            return;
        };
        let now = Instant::now();
        match self.kill_arm.trigger(self.window_kill_target(win_id), now) {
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

    pub(in crate::app) fn permanently_kill_window(&mut self, win_id: WindowId) {
        let Some(sid) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
            return;
        };
        enum KillTarget {
            Terminal(Target, String),
            WaylandClient(glyph_wayland::ClientId),
            SurfaceOnly(&'static str),
        }
        let target = match self.providers.get(&sid) {
            Some(HostProvider::Terminal(t)) => {
                KillTarget::Terminal(t.target().clone(), t.id().to_owned())
            }
            Some(HostProvider::Wayland(w)) => KillTarget::WaylandClient(w.client_id()),
            Some(HostProvider::Scene3D(_)) => KillTarget::SurfaceOnly("3D repo scene"),
            Some(HostProvider::AgentChat(_)) => KillTarget::SurfaceOnly("agent chat"),
            Some(HostProvider::ExternalRing(_)) => KillTarget::SurfaceOnly("external frame ring"),
            Some(HostProvider::RemoteStream(_)) => KillTarget::SurfaceOnly("remote stream"),
            Some(HostProvider::RemoteMedia(_)) => KillTarget::SurfaceOnly("remote media"),
            None => KillTarget::SurfaceOnly("window"),
        };

        match target {
            KillTarget::Terminal(target, id) => self.kill_terminal(&target, &id),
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
