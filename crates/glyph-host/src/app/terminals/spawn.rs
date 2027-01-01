//! Local and remote terminal spawning, provider window registration, label syncing, and
//! split working-directory resolution.

use glyph_port::WmEvent;
use glyph_wm::{OutputId, SplitPlacement, SurfaceId, WindowId, WorkspaceId};
use term_session::Target;

use super::{resolve_split_cwd_from_candidates, term_zoom_key, TERM_ERR};
use crate::app::{
    parse_remote_tty_target, resolve_bus_stream_socket, StageApp, TerminalProvider,
    TerminalSpawner, WindowSpec,
};
use crate::fleet_bridge::FleetHostInfo;
use crate::fleet_spawn::validate_remote_shell_cwd;
use crate::metrics::NOTICE_ACTION_WARN_COLOR;
use crate::providers::terminal::DEFAULT_CELL_SIZE;
use crate::providers::HostProvider;

/// True when `dest_host` matches a known non-local fleet host whose status is offline.
/// Comparison is ASCII case-insensitive because `parse_remote_tty_target` lowercases host names
/// while `FleetBridge` preserves each host's advertised casing.
pub(super) fn is_remote_host_known_offline(hosts: &[FleetHostInfo], dest_host: &str) -> bool {
    hosts
        .iter()
        .any(|h| !h.is_local && h.name.eq_ignore_ascii_case(dest_host) && !h.up)
}

impl StageApp {
    /// `dest` is `<host>`, `<host>/<ns>` or `<host>/<ns>/<terminal_id>`, reached through the
    /// local bus's `stream.sock`. The window opens at once and waits until the terminal is
    /// attached or spawned there.
    pub(in crate::app) fn spawn_remote_tty_window(
        &mut self,
        dest: &str,
        command: Option<Vec<String>>,
        title: Option<String>,
    ) -> Result<(WindowId, SurfaceId), String> {
        self.spawn_remote_tty_window_with_cwd(dest, command, None, title)
    }

    /// Like [`Self::spawn_remote_tty_window`], with an optional remote `cwd` (empty / `"~"` for
    /// remote `$HOME`, or an absolute `/...` path on that host) and clear offline-host /
    /// missing-socket diagnostics.
    pub(in crate::app) fn spawn_remote_tty_window_with_cwd(
        &mut self,
        dest: &str,
        command: Option<Vec<String>>,
        cwd: Option<String>,
        title: Option<String>,
    ) -> Result<(WindowId, SurfaceId), String> {
        let dest = parse_remote_tty_target(dest)?;
        if dest.term_id.is_some() && command.as_ref().is_some_and(|c| !c.is_empty()) {
            return Err(format!(
                "remote tty: {} names an existing terminal; it takes no command",
                dest.label()
            ));
        }
        let cwd = match cwd {
            Some(raw) => validate_remote_shell_cwd(&raw)?,
            None => None,
        };
        let sock = resolve_bus_stream_socket(self.fleet.stream_socket()).ok_or_else(|| {
            let err = "remote tty: no local bus stream.sock found (is `agent bus run` up? \
             GLYPH_BUS_STREAM_SOCK names one)"
                .to_owned();
            self.record_diagnostic_error("terminal", TERM_ERR, &err);
            err
        })?;
        let host_known_offline = is_remote_host_known_offline(&self.fleet.hosts(), &dest.host);
        let target = Target::bus_stream(sock, &dest.host, &dest.ns);
        let (id, spawn) = match &dest.term_id {
            Some(id) => (id.clone(), None),
            None => {
                let id = self.terms.spawner.next_id();
                (
                    id.clone(),
                    Some(TerminalSpawner::remote_with_cwd(id, command, cwd)),
                )
            }
        };
        let title = title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| match &dest.term_id {
                Some(_) => format!("{}/{}/{id}", dest.host, dest.ns),
                None => format!("{}@{}", dest.ns, dest.host),
            });
        let why = if host_known_offline {
            format!("waiting for offline host {}/{}", dest.host, dest.ns)
        } else {
            format!("dialing {}/{}", dest.host, dest.ns)
        };
        // A new terminal's window knows how to spawn it, so a spawn that fails while the host
        // is away runs again when it returns.
        let opened = match &spawn {
            Some(opts) => {
                let sid = self.alloc_surface_id();
                let mut provider = TerminalProvider::unborn(
                    sid,
                    target.clone(),
                    opts.clone(),
                    Some(title),
                    &why,
                    DEFAULT_CELL_SIZE,
                );
                provider.set_home_namespace(false);
                self.register_provider_window_split(
                    HostProvider::Terminal(Box::new(provider)),
                    None,
                    SplitPlacement::Default,
                    true,
                )
            }
            None => self.open_terminal_window(
                target.clone(),
                id.clone(),
                Some(title),
                &why,
                SplitPlacement::Default,
                true,
            ),
        };
        let (win_id, sid) =
            opened.ok_or_else(|| "no active workspace available to host remote tty".to_owned())?;
        let pace_hz = Some(self.pace_hz_for_surface(sid));
        let ticket = match spawn {
            Some(mut opts) => {
                self.apply_predicted_spawn_cells(win_id, sid, &mut opts);
                opts.pace_hz = pace_hz;
                self.terms.dir.spawn(&target, opts)
            }
            None => self.terms.dir.attach_with_pace(&target, &id, pace_hz),
        };
        self.terms.requests.insert(ticket, sid);
        if host_known_offline {
            self.record_diagnostic_notice(
                "warn",
                "terminal",
                format!("{} offline", dest.host),
                format!(
                    "remote host '{}' is currently offline; pane will connect when reachable",
                    dest.host
                ),
                NOTICE_ACTION_WARN_COLOR,
            );
        } else {
            self.dismiss_transient_notice_on_user_action();
        }
        Ok((win_id, sid))
    }

    /// Spawn a new shell terminal directly into the active viewport inside a local or remote
    /// sidebar group (`group_key` is `<ns>` locally or `<ns>@<host>` remotely).
    pub(in crate::app) fn spawn_in_group(
        &mut self,
        key: &str,
    ) -> Result<(WindowId, SurfaceId), String> {
        let trimmed = key.trim();
        let target = if let Some(found) = self.terms.group_target(trimmed) {
            found
        } else if let Some((ns, host)) = trimmed.split_once('@') {
            return self.spawn_remote_tty_window_with_cwd(
                &format!("{host}/{ns}"),
                None,
                None,
                None,
            );
        } else if !trimmed.is_empty() && !trimmed.contains('/') {
            Target::namespace(trimmed)
        } else {
            let err = format!("unknown terminal group '{trimmed}'");
            self.record_diagnostic_error("terminal", TERM_ERR, &err);
            return Err(err);
        };
        match target {
            Target::BusStream { host, ns, .. } => {
                self.spawn_remote_tty_window_with_cwd(&format!("{host}/{ns}"), None, None, None)
            }
            local_target => {
                let cwd = self.focused_terminal_cwd();
                self.spawn_terminal_with_placement_in(
                    None,
                    None,
                    cwd,
                    SplitPlacement::Default,
                    local_target,
                )
            }
        }
    }

    /// Remote groups: `host` serves `groups` (its `termd_namespaces` in the fleet model) while
    /// its link is `up`; when it drops, its groups leave the list. The fleet driver calls this
    /// on each change; the groups show as `ns@host`.
    pub(in crate::app) fn host_groups_changed(&mut self, host: &str, groups: &[String], up: bool) {
        let Some(sock) = resolve_bus_stream_socket(self.fleet.stream_socket()) else {
            return;
        };
        let served: &[String] = if up { groups } else { &[] };
        self.terms.dir.set_remote_groups(&sock, host, served);
    }

    /// Opens a window for terminal `id` in `target` that waits, saying `why`, until a request
    /// attaches it. It takes keyboard focus only when `focus`.
    pub(in crate::app) fn open_terminal_window(
        &mut self,
        target: Target,
        id: String,
        title: Option<String>,
        why: &str,
        split: SplitPlacement,
        focus: bool,
    ) -> Option<(WindowId, SurfaceId)> {
        let is_home = target == self.terms.local;
        let sid = self.alloc_surface_id();
        let mut provider =
            TerminalProvider::waiting(sid, target, id, title, why, DEFAULT_CELL_SIZE);
        provider.set_home_namespace(is_home);
        self.register_provider_window_split(
            HostProvider::Terminal(Box::new(provider)),
            None,
            split,
            focus,
        )
    }

    /// Opens a window for terminal `id`, which `target` lists, and asks to attach it.
    pub(in crate::app) fn open_listed_terminal(
        &mut self,
        target: &Target,
        id: &str,
        focus: bool,
    ) -> Option<(WindowId, SurfaceId)> {
        let listed = self.terms.terminals_of(target).iter().find(|t| t.id == id);
        let title = listed.map(|t| t.title.clone());
        let label = listed.map(|t| t.label.clone());
        let opened = self.open_terminal_window(
            target.clone(),
            id.to_owned(),
            title,
            "attaching",
            SplitPlacement::Default,
            focus,
        )?;
        if let Some(label) = label {
            self.show_terminal_label(opened.1, &label);
        }
        let pace_hz = Some(self.pace_hz_for_surface(opened.1));
        let ticket = self.terms.dir.attach_with_pace(target, id, pace_hz);
        self.terms.requests.insert(ticket, opened.1);
        Some(opened)
    }

    /// Shows each terminal window's shared label as termd last listed it (title bar, and the
    /// dock's window rows, which read the window's title). Windows whose group is not listed
    /// live keep the label they had. Returns whether any title changed.
    pub(in crate::app) fn sync_terminal_labels(&mut self) -> bool {
        let terms = &self.terms;
        let retitled: Vec<(SurfaceId, String)> = self
            .providers
            .iter_mut()
            .filter_map(|(&sid, p)| {
                let HostProvider::Terminal(t) = p else {
                    return None;
                };
                let info = terms
                    .terminals_of(t.target())
                    .iter()
                    .find(|i| i.id == t.id())?;
                t.set_label(&info.label).map(|title| (sid, title))
            })
            .collect();
        let changed = !retitled.is_empty();
        for (sid, title) in retitled {
            self.set_window_title(sid, title);
        }
        if changed {
            self.screens.mark_redraw_all();
        }
        changed
    }

    /// Shows `label` (`""`: none) on terminal window `sid` now.
    fn show_terminal_label(&mut self, sid: SurfaceId, label: &str) {
        let title = self.terminal_mut(sid).and_then(|t| t.set_label(label));
        if let Some(title) = title {
            self.set_window_title(sid, title);
        }
    }

    pub(super) fn set_window_title(&mut self, sid: SurfaceId, title: String) {
        if let Some(win) = self
            .wm
            .surface_window
            .get(&sid)
            .and_then(|w| self.wm.windows.get_mut(w))
        {
            win.title = title;
        }
    }

    pub(in crate::app) fn register_provider_window(
        &mut self,
        provider: HostProvider,
        workspace: Option<WorkspaceId>,
    ) -> Option<(WindowId, SurfaceId)> {
        self.register_provider_window_split(provider, workspace, SplitPlacement::Default, true)
    }

    /// Opens a window for `provider`; it takes keyboard focus when its provider takes focus and
    /// `focus` says so.
    pub(in crate::app) fn register_provider_window_split(
        &mut self,
        mut provider: HostProvider,
        workspace: Option<WorkspaceId>,
        split: SplitPlacement,
        focus: bool,
    ) -> Option<(WindowId, SurfaceId)> {
        let font_aspect = self.compositor_font_aspect();
        if let HostProvider::Terminal(term) = &mut provider {
            term.set_font_aspect(font_aspect);
            term.set_config(self.live_config.terminal.clone());
            let zoom_key = term_zoom_key(term.target(), term.id());
            if let Some(saved_px) = self.pane_font_sizes.get(&zoom_key).copied() {
                let _ = term.set_font_size_override(Some(saved_px));
            }
            term.set_isolated(self.opts.isolated);
        }
        let meta = provider.as_provider().meta().clone();
        let sid = provider.as_provider().surface_id();
        let spec = WindowSpec {
            surface: sid,
            title: meta.title.clone(),
            app_id: meta.app_id,
            constraints: meta.constraints,
            initial_depth: meta.initial_depth,
            takes_key_focus: meta.takes_key_focus && focus,
            workspace,
        };
        let win_id = self.wm.open_window_split(spec, split)?;
        self.providers.insert(sid, provider);
        self.palette_live_dirty = true;
        self.mark_state_dirty();
        // A newly opened window changes `window_count` / dock lists on outputs with an expanded
        // dock even when `focus == false` (focused opens also emit `FocusChanged`).
        let outputs: Vec<OutputId> = self.wm.outputs.keys().copied().collect();
        for out_id in outputs {
            if self.output_has_expanded_dock(out_id) {
                self.screens.mark_redraw(out_id);
            }
        }
        if let Some(ctrl) = &self.control_server {
            ctrl.broadcast_event(&WmEvent::WindowOpened {
                window: win_id,
                title: meta.title,
            });
        }
        Some((win_id, sid))
    }

    pub(in crate::app) fn focused_terminal_cwd(&self) -> Option<String> {
        let win_id = self.wm.seat.keyboard_focus?;
        let win = self.wm.windows.get(&win_id)?;
        match self.providers.get(&win.surface)? {
            HostProvider::Terminal(term) => {
                let live_pwd = term.pwd();
                // A remote terminal's cwd is on its host: no local fallback.
                let cached_cwd = term.termd_id().and_then(|id| {
                    self.terms
                        .terminals_of(term.target())
                        .iter()
                        .find(|info| info.id == id)
                        .map(|info| info.cwd.as_str())
                });
                resolve_split_cwd_from_candidates(live_pwd, cached_cwd, None)
            }
            HostProvider::Scene3D(scene) => {
                resolve_split_cwd_from_candidates(None, None, Some(scene.repo_dir()))
            }
            HostProvider::AgentChat(_)
            | HostProvider::Wayland(_)
            | HostProvider::ExternalRing(_)
            | HostProvider::RemoteStream(_)
            | HostProvider::RemoteMedia(_) => None,
        }
    }

    pub(in crate::app) fn spawn_terminal(
        &mut self,
        title: Option<String>,
        command: Option<Vec<String>>,
    ) -> Result<(WindowId, SurfaceId), String> {
        self.spawn_terminal_with_placement(title, command, None, SplitPlacement::Default)
    }

    /// Opens a window for a new local terminal and asks the directory to spawn it there; the
    /// window waits until the spawn finishes (starting termd first when it is down).
    pub(in crate::app) fn spawn_terminal_with_placement(
        &mut self,
        title: Option<String>,
        command: Option<Vec<String>>,
        cwd: Option<String>,
        split: SplitPlacement,
    ) -> Result<(WindowId, SurfaceId), String> {
        let local = self.terms.local.clone();
        self.spawn_terminal_with_placement_in(title, command, cwd, split, local)
    }

    /// Predict the initial `(cols, rows)` for a newly placed terminal window from its authoritative
    /// `WmState` slot bounds and effective `cell_size`, falling back to `None` (keeping
    /// `100×32`) only when no layout/output bounds exist yet.
    pub(in crate::app) fn predicted_spawn_cells(
        &self,
        win_id: WindowId,
        sid: SurfaceId,
    ) -> Option<(u16, u16)> {
        let win = self.wm.windows.get(&win_id)?;
        let w = win.bounds.width;
        let h = if win.flags.fullscreen {
            win.bounds.height
        } else {
            (win.bounds.height - self.live_config.theme.titlebar_height).max(1.0)
        };
        if !w.is_finite() || !h.is_finite() || w <= 1.0 || h <= 1.0 {
            return None;
        }
        let cell_size = match self.providers.get(&sid) {
            Some(HostProvider::Terminal(term)) => term.cell_size(),
            _ => crate::providers::terminal::derive_terminal_cell_size(
                self.live_config.terminal.cell_height,
                self.compositor_font_aspect(),
            ),
        };
        Some(crate::providers::terminal::configure_to_cells(
            w, h, cell_size,
        ))
    }

    fn apply_predicted_spawn_cells(
        &mut self,
        win_id: WindowId,
        sid: SurfaceId,
        opts: &mut term_session::SpawnOptions,
    ) {
        if let Some((cols, rows)) = self.predicted_spawn_cells(win_id, sid) {
            opts.cols = cols;
            opts.rows = rows;
            if let Some(HostProvider::Terminal(term)) = self.providers.get_mut(&sid) {
                term.set_spawn_size(cols, rows);
            }
        }
    }

    /// Opens a window for a new terminal in `target` (local Stage group or another local
    /// `g3d-termd` namespace) and asks the directory to spawn it there.
    pub(in crate::app) fn spawn_terminal_with_placement_in(
        &mut self,
        title: Option<String>,
        command: Option<Vec<String>>,
        cwd: Option<String>,
        split: SplitPlacement,
        target: Target,
    ) -> Result<(WindowId, SurfaceId), String> {
        let id = self.terms.spawner.next_id();
        let is_local = target == self.terms.local;
        let mut opts = if is_local {
            self.terms.spawner.local(id.clone(), command, cwd.clone())
        } else {
            self.terms
                .spawner
                .foreign_local(id.clone(), command, cwd.clone())
        };
        let sid = self.alloc_surface_id();
        let mut provider = TerminalProvider::unborn(
            sid,
            target.clone(),
            opts.clone(),
            title,
            "starting",
            DEFAULT_CELL_SIZE,
        );
        provider.set_home_namespace(is_local);
        let Some((win_id, sid)) = self.register_provider_window_split(
            HostProvider::Terminal(Box::new(provider)),
            None,
            split,
            true,
        ) else {
            let err = "no active workspace available to host terminal window".to_owned();
            tracing::error!(target: "glyph_host::terminal", error = %err, "spawn terminal failed");
            self.record_diagnostic_error("terminal", TERM_ERR, &err);
            return Err(err);
        };
        self.apply_predicted_spawn_cells(win_id, sid, &mut opts);
        opts.pace_hz = Some(self.pace_hz_for_surface(sid));
        let ticket = self.terms.dir.spawn(&target, opts);
        self.terms.requests.insert(ticket, sid);
        if is_local {
            // Asked for here: if its window closes before termd lists it, it stays closed.
            self.terms.asked.insert(id);
        }
        tracing::info!(
            target: "glyph_host::terminal",
            window_id = win_id.0,
            surface_id = sid.0,
            ?split,
            cwd = ?cwd,
            "spawning terminal window"
        );
        self.diagnostics.record(
            "info",
            "terminal",
            format!("spawning terminal window {} (surface {})", win_id.0, sid.0),
        );
        self.dismiss_transient_notice_on_user_action();
        Ok((win_id, sid))
    }
}
