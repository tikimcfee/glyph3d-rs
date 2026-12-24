//! Terminals and repo scenes: spawn, attach, hide and kill, plus the local agent badges
//! and the hidden-terminal list.

use super::*;
use crate::fleet_bridge::FleetHostInfo;
use crate::fleet_spawn::{
    discover_local_repo_chips, suggest_unique_agent_name, validate_remote_shell_cwd,
    PendingAgentSpawn, PreparedAgentSpawn,
};
use crate::metrics::NOTICE_ACTION_WARN_COLOR;
use crate::providers::repo_scene::{validate_stage_repo_path, STAGE_REPO_WALK_LIMITS};
use crate::providers::terminal::DEFAULT_CELL_SIZE;
use crate::spawn_modal::{ShellSpawnSubmit, SpawnModalOutcome};
use crate::terminal_plan::{
    arm_holds, group_rows, groups_let_go, note_known_local, note_live, plan, route_done,
    settle_asked, skip_asked, BootPending, GroupRow, GroupState, Step, WindowView,
};
use term_session::{HubOptions, NsState, Target};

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

/// The notice a failed terminal spawn or attach shows; the local group coming back clears it.
const TERM_ERR: &str = "TERM ERR";

/// Stage's side of its terminals: the directory that owns every termd connection, the local
/// namespace, ids and spawn options, and the requests in flight.
pub(super) struct StageTerminals {
    pub(super) dir: TerminalDirectory,
    pub(super) local: Target,
    pub(super) spawner: TerminalSpawner,
    /// Spawns and attaches in flight, by the window that asked.
    pub(super) requests: HashMap<Ticket, SurfaceId>,
    /// Kills termd has not answered, by the window that says it is closing.
    kills: HashMap<Ticket, SurfaceId>,
    /// Label changes termd has not answered, by the terminal's dock key.
    pub(super) labels: HashMap<Ticket, String>,
    /// Shared `termd` labels waiting for an in-flight spawn to finish attaching before calling
    /// `set_label` (eliminates any race between `Spawn` and `SetLabel` job threads).
    pub(super) pending_spawn_labels: HashMap<SurfaceId, String>,
    /// Waiting panes whose `agent spawn` worker is currently running off-thread: kept out of
    /// `terminal_plan::plan`'s `Step::Drop` until the worker finishes and hands off to `attach`.
    pub(super) pending_agent_spawns: HashSet<SurfaceId>,
    /// Waiting panes whose `agent spawn` failed before creating a terminal: kept visible with the
    /// error message until the user explicitly closes the pane.
    pub(super) failed_agent_spawns: HashSet<SurfaceId>,
    /// The snapshot version each waiting window last asked to attach at.
    tried: HashMap<SurfaceId, u64>,
    /// The boot decision, until the local namespace first answers.
    pub(super) boot: Option<BootPending>,
    /// Local ids in the last live list, or kept by the state file (`None`: neither yet).
    pub(super) known_local: Option<HashSet<String>>,
    /// Local ids this Stage spawned that termd has not listed yet: never "new from outside".
    pub(super) asked: HashSet<String>,
    snapshot: Arc<Snapshot>,
    /// The snapshot version at which each group last went live.
    live_since: HashMap<Target, u64>,
    /// Windows opened without focus and not focused since: marked `new` in the dock.
    pub(super) unseen: HashSet<SurfaceId>,
    /// Groups a window of this Stage holds a terminal in: the directory keeps them until let go.
    held: HashSet<Target>,
    /// Whether the user last left each group folded, by [`group_key`]; the state file keeps it.
    /// A group never touched is open when it is the start group, folded otherwise.
    pub(super) folds: BTreeMap<String, bool>,
    /// One Stage per namespace: held for the process's life, released by the kernel on exit.
    pub(super) instance_lock: Option<local_sock::SocketLock>,
}

impl StageTerminals {
    pub(super) fn new(namespace: &str, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let options = HubOptions {
            client_name: crate::TERMD_CLIENT_NAME.to_owned(),
            ..HubOptions::default()
        };
        Self::with_hub_options(namespace, wake, options)
    }

    pub(super) fn with_hub_options(
        namespace: &str,
        wake: Arc<dyn Fn() + Send + Sync>,
        options: HubOptions,
    ) -> Self {
        Self {
            dir: TerminalDirectory::new(options, wake),
            local: Target::namespace(namespace),
            spawner: TerminalSpawner::default(),
            requests: HashMap::new(),
            kills: HashMap::new(),
            labels: HashMap::new(),
            pending_spawn_labels: HashMap::new(),
            pending_agent_spawns: HashSet::new(),
            failed_agent_spawns: HashSet::new(),
            tried: HashMap::new(),
            boot: None,
            known_local: None,
            asked: HashSet::new(),
            snapshot: Arc::default(),
            live_since: HashMap::new(),
            folds: BTreeMap::new(),
            unseen: HashSet::new(),
            held: HashSet::new(),
            instance_lock: None,
        }
    }

    /// The target behind a dock group key ([`group_key`]).
    pub(super) fn group_target(&self, key: &str) -> Option<Target> {
        std::iter::once(&self.local)
            .chain(self.snapshot.namespaces.keys())
            .find(|t| group_key(t) == key)
            .cloned()
    }

    fn is_folded(&self, target: &Target, show_hidden_terminals: bool, has_open: bool) -> bool {
        let touched = self.folds.get(&group_key(target)).copied();
        match touched {
            Some(folded) => folded,
            // When the global `Hidden` toggle is OFF, untouched non-start groups with no open
            // panes default to folded (`▸`) as calm hidden-only rows; groups showing open panes
            // (or any untouched group when `Hidden` is toggled ON) show expanded (`▾`).
            None => !show_hidden_terminals && !has_open && *target != self.local,
        }
    }

    /// The directory's view as Stage last read it.
    pub(super) fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    #[cfg(test)]
    pub(super) fn set_snapshot_for_test(&mut self, snapshot: Snapshot) {
        self.snapshot = Arc::new(snapshot);
    }

    /// The live terminals of `target`, empty unless it is live.
    pub(super) fn terminals_of(&self, target: &Target) -> &[TermInfo] {
        match self.snapshot.namespaces.get(target) {
            Some(NsState::Live(terms)) => terms,
            _ => &[],
        }
    }

    /// Splits a dock terminal key `<group>/<id>` into its target and id.
    pub(super) fn terminal_key(&self, key: &str) -> Option<(Target, String)> {
        let (group, id) = key.split_once('/')?;
        Some((self.group_target(group)?, id.to_owned()))
    }

    /// Hash dock-relevant local UI state (`folds` + `unseen`) with zero heap allocations for
    /// `DockCacheKey` invalidation.
    pub(super) fn hash_dock_state<H: std::hash::Hasher>(&self, state: &mut H) {
        use std::hash::Hash;
        self.folds.len().hash(state);
        for (k, v) in &self.folds {
            k.hash(state);
            v.hash(state);
        }
        // Order-independent mix of `unseen` surface IDs so HashSet iteration order never jitters
        // the cache key.
        self.unseen.len().hash(state);
        let mut xor = 0u64;
        let mut sum = 0u64;
        for sid in &self.unseen {
            let mut z = sid.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            xor ^= z;
            sum = sum.wrapping_add(z);
        }
        xor.hash(state);
        sum.hash(state);
    }
}

/// Persistence key in [`StageStateFile::pane_font_sizes`] for one terminal (`term:<group>/<id>`).
pub(super) fn term_zoom_key(target: &Target, id: &str) -> String {
    format!("term:{}/{id}", group_key(target))
}

/// A group's name in the dock and its hit ids: the namespace, `ns@host` for a remote one.
/// Never contains `/`, which separates it from a terminal id.
pub(super) fn group_key(target: &Target) -> String {
    match target {
        Target::Namespace(ns) | Target::NamespaceIn { ns, .. } => ns.clone(),
        Target::BusStream { host, ns, .. } => format!("{ns}@{host}"),
        Target::Socket(path) => path.display().to_string().replace('/', "|"),
    }
}

/// True when `dest_host` matches a known non-local fleet host whose status is offline.
/// Comparison is ASCII case-insensitive because `parse_remote_tty_target` lowercases host names
/// while `FleetBridge` preserves each host's advertised casing.
fn is_remote_host_known_offline(hosts: &[FleetHostInfo], dest_host: &str) -> bool {
    hosts
        .iter()
        .any(|h| !h.is_local && h.name.eq_ignore_ascii_case(dest_host) && !h.up)
}

impl StageApp {
    /// `dest` is `<host>`, `<host>/<ns>` or `<host>/<ns>/<terminal_id>`, reached through the
    /// local bus's `stream.sock`. The window opens at once and waits until the terminal is
    /// attached or spawned there.
    pub(super) fn spawn_remote_tty_window(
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
    pub(super) fn spawn_remote_tty_window_with_cwd(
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
    pub(super) fn spawn_in_group(&mut self, key: &str) -> Result<(WindowId, SurfaceId), String> {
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

    /// Open Stage's native Fleet Spawn Modal pre-populated with live fleet hosts, cached roster,
    /// focused terminal CWD + quick repo chips, and a non-colliding agent name suggestion.
    pub(super) fn open_spawn_modal(
        &mut self,
        mode: glyph_ui::SpawnMode,
        initial_host: Option<&str>,
    ) {
        self.palette.close();
        self.close_context_menu();
        self.settings.on_blur();
        self.guide.on_blur();
        self.viewer.on_blur();
        self.dismiss_grabbing_popups_except(None);
        self.leave_hover();
        self.fleet.request_refresh();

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

    fn collect_spawn_modal_hosts(&self) -> Vec<crate::fleet_bridge::FleetHostInfo> {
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
                crate::fleet_bridge::FleetHostInfo {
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
    pub(super) fn sync_spawn_modal_live_data(&mut self) {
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
    pub(super) fn apply_spawn_modal_outcome(&mut self, outcome: SpawnModalOutcome) {
        match outcome {
            SpawnModalOutcome::Ignored => {}
            SpawnModalOutcome::Redraw => {
                self.screens.mark_redraw_all();
            }
            SpawnModalOutcome::Closed => {
                self.sync_macos_option_as_alt();
                self.screens.mark_redraw_all();
            }
            SpawnModalOutcome::RefreshRoster => {
                self.fleet.request_refresh();
                self.sync_spawn_modal_live_data();
            }
            SpawnModalOutcome::SubmitAgent(prepared) => {
                self.sync_macos_option_as_alt();
                self.mark_state_dirty();
                self.spawn_fleet_agent_into_viewport(prepared);
                self.drain_wm_effects();
                self.screens.mark_redraw_all();
            }
            SpawnModalOutcome::SubmitShell(shell) => {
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
    pub(super) fn spawn_fleet_agent_into_viewport(&mut self, prepared: PreparedAgentSpawn) {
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
    pub(super) fn handle_agent_spawn_reply(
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

    /// Remote groups: `host` serves `groups` (its `termd_namespaces` in the fleet model) while
    /// its link is `up`; when it drops, its groups leave the list. The fleet driver calls this
    /// on each change; the groups show as `ns@host`.
    pub(super) fn host_groups_changed(&mut self, host: &str, groups: &[String], up: bool) {
        let Some(sock) = resolve_bus_stream_socket(self.fleet.stream_socket()) else {
            return;
        };
        let served: &[String] = if up { groups } else { &[] };
        self.terms.dir.set_remote_groups(&sock, host, served);
    }

    /// Opens a window for terminal `id` in `target` that waits, saying `why`, until a request
    /// attaches it. It takes keyboard focus only when `focus`.
    pub(super) fn open_terminal_window(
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
    pub(super) fn open_listed_terminal(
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
    pub(super) fn sync_terminal_labels(&mut self) -> bool {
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

    fn set_window_title(&mut self, sid: SurfaceId, title: String) {
        if let Some(win) = self
            .wm
            .surface_window
            .get(&sid)
            .and_then(|w| self.wm.windows.get_mut(w))
        {
            win.title = title;
        }
    }

    pub(super) fn register_provider_window(
        &mut self,
        provider: HostProvider,
        workspace: Option<WorkspaceId>,
    ) -> Option<(WindowId, SurfaceId)> {
        self.register_provider_window_split(provider, workspace, SplitPlacement::Default, true)
    }

    /// Opens a window for `provider`; it takes keyboard focus when its provider takes focus and
    /// `focus` says so.
    pub(super) fn register_provider_window_split(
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
        self.mark_state_dirty();
        // A newly opened window changes `window_count` / dock lists on outputs with an expanded
        // dock even when `focus == false` (focused opens also emit `FocusChanged`).
        if !self.dock.config().collapsed {
            let outputs: Vec<OutputId> = self.wm.outputs.keys().copied().collect();
            for out_id in outputs {
                if self.output_has_expanded_dock(out_id) {
                    self.screens.mark_redraw(out_id);
                }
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

    pub(super) fn focused_terminal_cwd(&self) -> Option<String> {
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
            HostProvider::Wayland(_)
            | HostProvider::ExternalRing(_)
            | HostProvider::RemoteStream(_)
            | HostProvider::RemoteMedia(_) => None,
        }
    }

    pub(super) fn spawn_terminal(
        &mut self,
        title: Option<String>,
        command: Option<Vec<String>>,
    ) -> Result<(WindowId, SurfaceId), String> {
        self.spawn_terminal_with_placement(title, command, None, SplitPlacement::Default)
    }

    /// Opens a window for a new local terminal and asks the directory to spawn it there; the
    /// window waits until the spawn finishes (starting termd first when it is down).
    pub(super) fn spawn_terminal_with_placement(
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
    pub(super) fn predicted_spawn_cells(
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
    pub(super) fn spawn_terminal_with_placement_in(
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
    pub(super) fn spawn_repo_scene(
        &mut self,
        dir: PathBuf,
        title: Option<String>,
    ) -> Result<(WindowId, SurfaceId), String> {
        self.spawn_repo_scene_inner(
            None,
            dir,
            title,
            STAGE_REPO_WALK_LIMITS,
            #[cfg(test)]
            None,
        )
    }

    #[cfg(test)]
    pub(super) fn spawn_repo_scene_with_gpu(
        &mut self,
        gpu: &GpuContext,
        dir: PathBuf,
        title: Option<String>,
        limits: glyph_engine::RepoWalkLimits,
        on_stage: Option<crate::providers::repo_scene::RepoLoadStageHook>,
    ) -> Result<(WindowId, SurfaceId), String> {
        self.spawn_repo_scene_inner(Some(gpu), dir, title, limits, on_stage)
    }

    fn spawn_repo_scene_inner(
        &mut self,
        gpu_override: Option<&GpuContext>,
        dir: PathBuf,
        title: Option<String>,
        limits: glyph_engine::RepoWalkLimits,
        #[cfg(test)] on_stage: Option<crate::providers::repo_scene::RepoLoadStageHook>,
    ) -> Result<(WindowId, SurfaceId), String> {
        tracing::info!(
            target: "glyph_host::repo",
            dir = %dir.display(),
            "opening 3D repo scene (async)"
        );
        // Synchronous cheap O(1) path-policy guard: rejects non-directories, `/`, and `$HOME`
        // immediately before allocating a window or spawning any background worker.
        let canon_dir = match validate_stage_repo_path(&dir) {
            Ok(canon) => canon,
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

        let (home, max_dim, shared_pipelines, shared_atlas) = match (|| -> Result<_, String> {
            let gpu = gpu_override
                .or(self.gpu.as_ref())
                .ok_or_else(|| "GPU context not initialized".to_owned())?;
            let compositor = self
                .compositor
                .as_ref()
                .ok_or_else(|| "StageCompositor not initialized".to_owned())?;
            Ok((
                glyph_gpu::budget::SlotHome::of(gpu),
                gpu.device.limits().max_texture_dimension_2d,
                Arc::clone(compositor.shared_pipelines()),
                Arc::clone(compositor.shared_atlas()),
            ))
        })() {
            Ok(handles) => handles,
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

        // The scene resolves every glyph it shows as it loads: a full atlas gets its room back
        // first.
        self.rebuild_full_atlas_for_new_scene(gpu_override);

        let sid = self.alloc_surface_id();
        let tex_id = self.alloc_texture_id();
        let scale_factor = self
            .wm
            .seat
            .active_output
            .and_then(|o| self.screens.get(o))
            .map_or(1.0, |s| s.scale_factor);

        let mut provider = Scene3DProvider::new_loading(
            sid,
            tex_id,
            dir.clone(),
            canon_dir.clone(),
            title,
            (800, 600),
            max_dim,
            shared_pipelines,
            shared_atlas,
            limits,
            self.repo_load_tx.clone(),
            self.make_wake_fn(),
        );
        #[cfg(test)]
        if let Some(hook) = on_stage {
            provider.set_test_load_stage_hook(hook);
        }
        provider.set_scale_factor(scale_factor);
        let loading_label = glyph_port::SurfaceProvider::meta(&provider).title.clone();

        if let Some((win_id, sid)) =
            self.register_provider_window(HostProvider::Scene3D(Box::new(provider)), None)
        {
            if let Some(HostProvider::Scene3D(scene3d)) = self.providers.get(&sid) {
                scene3d.start_async_load(home);
            }
            tracing::info!(
                target: "glyph_host::repo",
                dir = %canon_dir.display(),
                window_id = win_id.0,
                surface_id = sid.0,
                "spawned background 3D repo loader"
            );
            self.record_diagnostic_notice(
                "info",
                "repo",
                &loading_label,
                format!(
                    "loading 3D repo '{}' (window {})",
                    canon_dir.display(),
                    win_id.0
                ),
                [0.24, 0.78, 0.96, 1.0],
            );
            Ok((win_id, sid))
        } else {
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

    /// Drain completed background `+Repo` loads on the UI thread: attaches finished 3D scenes
    /// smoothly to their windows, closes failed loading windows with exact diagnostics, and
    /// drops results for windows that were closed mid-load.
    pub(super) fn drain_pending_repo_loads(&mut self) -> bool {
        self.drain_pending_repo_loads_inner(None)
    }

    #[cfg(test)]
    pub(super) fn drain_pending_repo_loads_with_gpu(&mut self, gpu: &GpuContext) -> bool {
        self.drain_pending_repo_loads_inner(Some(gpu))
    }

    fn drain_pending_repo_loads_inner(&mut self, gpu_override: Option<&GpuContext>) -> bool {
        let mut completions = Vec::new();
        while let Ok(done) = self.repo_load_rx.try_recv() {
            completions.push(done);
        }
        if completions.is_empty() {
            return false;
        }
        let mut any_changed = false;
        for done in completions {
            let is_matching_active = matches!(
                self.providers.get(&done.surface_id),
                Some(HostProvider::Scene3D(scene3d)) if scene3d.matches_active_load(done.load_id)
            );
            if !is_matching_active {
                // Window closed mid-load or superseded by an atlas reload; drop staged data cleanly.
                continue;
            }
            match done.result {
                Ok(payload) => {
                    let source_files = payload.source_files;
                    let source_bytes = payload.source_bytes;
                    let dirs_visited = payload.dirs_visited;
                    let walk_ms = payload.walk_ms;
                    let layout_ms = payload.layout_ms;
                    let stage_ms = payload.stage_ms;
                    let gpu_t0 = Instant::now();
                    let finish_res = (|| {
                        let gpu = gpu_override
                            .or(self.gpu.as_ref())
                            .ok_or_else(|| "GPU context not initialized".to_owned())?;
                        let compositor = self
                            .compositor
                            .as_mut()
                            .ok_or_else(|| "StageCompositor not initialized".to_owned())?;
                        let Some(HostProvider::Scene3D(scene3d)) =
                            self.providers.get_mut(&done.surface_id)
                        else {
                            return Ok(None);
                        };
                        Ok(scene3d.finish_async_load(gpu, compositor, done.load_id, payload))
                    })();
                    match finish_res {
                        Ok(Some(ready_title)) => {
                            let gpu_ms = gpu_t0.elapsed().as_secs_f64() * 1000.0;
                            let win_id = self.wm.surface_window.get(&done.surface_id).copied();
                            let title_changed = win_id
                                .and_then(|wid| self.wm.windows.get(&wid))
                                .is_some_and(|w| w.title != ready_title);
                            self.set_window_title(done.surface_id, ready_title);
                            tracing::info!(
                                target: "glyph_host::repo",
                                dir = %done.repo_dir.display(),
                                window_id = win_id.map(|w| w.0),
                                surface_id = done.surface_id.0,
                                source_files,
                                source_bytes,
                                dirs_visited,
                                walk_ms,
                                layout_ms,
                                stage_ms,
                                gpu_ms,
                                "opened 3D repo scene"
                            );
                            self.diagnostics.record(
                                "info",
                                "repo",
                                format!(
                                    "opened 3D repo '{}' ({source_files} files, walk {:.0} ms, layout {:.0} ms, gpu {:.0} ms)",
                                    done.repo_dir.display(),
                                    walk_ms,
                                    layout_ms,
                                    gpu_ms,
                                ),
                            );
                            let cleared_notice = self
                                .diagnostics
                                .notice()
                                .is_some_and(|(label, _)| label.starts_with("Loading "))
                                && self.diagnostics.clear_notice();
                            if cleared_notice {
                                self.screens.mark_redraw_all();
                            } else {
                                self.mark_surface_output_if_shown(done.surface_id);
                                if title_changed {
                                    if let Some(wid) = win_id {
                                        self.mark_outputs_for_window_meta(
                                            wid,
                                            done.surface_id,
                                            true,
                                            false,
                                            false,
                                        );
                                    }
                                }
                            }
                            any_changed = true;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            self.fail_pending_repo_load(done.surface_id, &done.repo_dir, err);
                            any_changed = true;
                        }
                    }
                }
                Err(err) => {
                    self.fail_pending_repo_load(done.surface_id, &done.repo_dir, err);
                    any_changed = true;
                }
            }
        }
        any_changed
    }

    fn fail_pending_repo_load(&mut self, sid: SurfaceId, repo_dir: &Path, err: String) {
        // A scene that was shown and is being loaded again (the glyph atlas was replaced)
        // keeps its window: it still has the picture the scene last drew, and the next
        // replacement tries the load again. Closing it would take away a window a person had
        // open because of something a program printed.
        let mut keeps_its_window = false;
        if let Some(HostProvider::Scene3D(scene3d)) = self.providers.get_mut(&sid) {
            scene3d.cancel_pending_load();
            keeps_its_window = scene3d.shows_its_last_picture();
        }
        if keeps_its_window {
            tracing::error!(
                target: "glyph_host::repo",
                dir = %repo_dir.display(),
                error = %err,
                "failed loading 3D repo scene again; its window keeps the last picture"
            );
            let label = repo_error_notice_label(&err);
            self.record_diagnostic_error(
                "repo",
                label,
                format!(
                    "load 3D repo '{}' again: {err}; its window keeps the last picture",
                    repo_dir.display()
                ),
            );
            return;
        }
        if let Some(&win_id) = self.wm.surface_window.get(&sid) {
            self.wm.dispatch(WmAction::CloseWindow(win_id));
        }
        tracing::error!(
            target: "glyph_host::repo",
            dir = %repo_dir.display(),
            error = %err,
            "failed opening 3D repo scene"
        );
        let label = repo_error_notice_label(&err);
        self.record_diagnostic_error(
            "repo",
            label,
            format!("open 3D repo '{}': {err}", repo_dir.display()),
        );
    }

    /// Brings terminal windows in line with the directory: finished requests attach or say why,
    /// then [`crate::terminal_plan::plan`]'s steps run. Returns whether anything changed.
    #[cfg(test)]
    pub(super) fn sync_terminals(&mut self) -> bool {
        self.sync_terminals_with_attached().0
    }

    /// Brings terminal windows in line with the directory, returning `(changed, attached_any)`
    /// where `attached_any` is true when at least one `Live` session attached on this call.
    pub(super) fn sync_terminals_with_attached(&mut self) -> (bool, bool) {
        let dir_ver = self.terms.dir.snapshot_version();
        let moved = dir_ver != self.terms.snapshot.version;
        let has_pending = self.terms.dir.has_pending();
        if !moved && !has_pending && self.terms.boot.is_none() {
            let providers = &self.providers;
            let held = &self.terms.held;
            let steady_providers = providers.values().all(|p| match p {
                HostProvider::Terminal(t) => t.is_live() && held.contains(t.target()),
                _ => true,
            });
            let steady_held = steady_providers
                && held.iter().all(|target| {
                    providers
                        .values()
                        .any(|p| matches!(p, HostProvider::Terminal(t) if t.target() == target))
                });
            let steady_sets = steady_held
                && self
                    .terms
                    .unseen
                    .iter()
                    .all(|sid| providers.contains_key(sid))
                && self
                    .terms
                    .pending_spawn_labels
                    .keys()
                    .all(|sid| providers.contains_key(sid))
                && self
                    .terms
                    .pending_agent_spawns
                    .iter()
                    .all(|sid| providers.contains_key(sid))
                && self
                    .terms
                    .failed_agent_spawns
                    .iter()
                    .all(|sid| providers.contains_key(sid));
            if steady_sets {
                return (false, false);
            }
        }

        let snapshot = if moved {
            self.terms.dir.snapshot()
        } else {
            Arc::clone(&self.terms.snapshot)
        };
        let moved = snapshot.version != self.terms.snapshot.version;
        if moved {
            let live = |s: &Snapshot| {
                matches!(s.namespaces.get(&self.terms.local), Some(NsState::Live(_)))
            };
            if live(&snapshot)
                && !live(&self.terms.snapshot)
                && self
                    .diagnostics
                    .notice()
                    .is_some_and(|(label, _)| label == TERM_ERR)
            {
                // What failed while the local group was away is retried now; the notice is stale.
                self.diagnostics.clear_notice();
            }
            note_live(&self.terms.snapshot, &snapshot, &mut self.terms.live_since);
            self.terms.snapshot = Arc::clone(&snapshot);
        }
        let mut changed = moved;

        // A refused kill or stop leaves its windows as they were and says why; an accepted one
        // changes the list when termd reports the terminals closed.
        for acked in self.terms.dir.take_acked() {
            // A refused label change says why; an accepted one arrives as a `labeled` event.
            if let Some(key) = self.terms.labels.remove(&acked.ticket) {
                if let Err(err) = acked.result {
                    changed = true;
                    self.record_diagnostic_error("terminal", "LABEL ERR", format!("{key}: {err}"));
                }
                continue;
            }
            let window = self.terms.kills.remove(&acked.ticket);
            if let Err(err) = acked.result {
                changed = true;
                if let Some(term) = window.and_then(|sid| self.terminal_mut(sid)) {
                    term.set_closing(false);
                }
                self.record_diagnostic_error("terminal", "KILL ERR", err);
            }
        }

        let mut attached_any = false;
        let mut attached_to_label: Vec<(Target, String, String)> = Vec::new();
        for done in self.terms.dir.take_done() {
            changed = true;
            let providers = &self.providers;
            let Some(sid) = route_done(&mut self.terms.requests, done.ticket, |sid| {
                providers.contains_key(&sid)
            }) else {
                continue; // its window was closed meanwhile; the session drops here
            };
            let Some(HostProvider::Terminal(term)) = self.providers.get_mut(&sid) else {
                continue;
            };
            match done.result {
                Ok(session) => {
                    term.attach(session);
                    attached_any = true;
                    if let Some(pending_label) = self.terms.pending_spawn_labels.remove(&sid) {
                        attached_to_label.push((
                            term.target().clone(),
                            term.id().to_owned(),
                            pending_label,
                        ));
                    }
                }
                Err(err) => {
                    if term.spawn_options().is_some() {
                        self.terms.asked.remove(term.id());
                    }
                    self.terms.pending_spawn_labels.remove(&sid);
                    term.wait(&err);
                    self.terms.tried.insert(sid, snapshot.version);
                    tracing::warn!(target: "glyph_host::terminal", error = %err, "terminal request failed");
                    self.record_diagnostic_error("terminal", TERM_ERR, err);
                }
            }
        }
        for (target, id, pending_label) in attached_to_label {
            if let Err(err) = self.rename_terminal(&target, &id, &pending_label) {
                tracing::debug!(
                    target: "glyph_host::terminal",
                    %id,
                    error = %err,
                    "deferred post-spawn set_label skipped"
                );
            }
        }

        let in_flight: HashSet<SurfaceId> = self.terms.requests.values().copied().collect();
        let views: Vec<WindowView<'_>> = self
            .providers
            .iter()
            .filter_map(|(&sid, p)| match p {
                HostProvider::Terminal(t) => Some(WindowView {
                    surface: sid,
                    target: t.target(),
                    id: t.id(),
                    live: t.is_live(),
                    waiting_why: t.waiting_why(),
                    in_flight: in_flight.contains(&sid)
                        || self.terms.pending_agent_spawns.contains(&sid)
                        || self.terms.failed_agent_spawns.contains(&sid),
                    tried_at: self.terms.tried.get(&sid).copied(),
                    unborn: t.spawn_options().is_some(),
                    live_since: self.terms.live_since.get(t.target()).copied(),
                }),
                _ => None,
            })
            .collect();
        let mut steps = plan(
            &snapshot,
            &self.terms.local,
            &views,
            &mut self.terms.boot,
            self.terms.known_local.as_ref(),
        );
        drop(views);
        skip_asked(&mut steps, &self.terms.asked);
        for step in steps {
            changed = true;
            self.apply_terminal_step(step, snapshot.version);
        }
        if changed {
            self.sync_terminal_labels();
        }

        if moved {
            let local_state = snapshot.namespaces.get(&self.terms.local);
            note_known_local(&mut self.terms.known_local, local_state);
            if let Some(NsState::Live(terms)) = local_state {
                settle_asked(&mut self.terms.asked, terms);
            }
            let still_armed = self
                .kill_arm
                .armed_target(Instant::now())
                .is_none_or(|arm| arm_holds(arm, &snapshot, &self.terms.live_since));
            if !still_armed {
                let _ = self.kill_arm.cancel();
            }
            let providers = &self.providers;
            self.terms
                .tried
                .retain(|sid, _| providers.contains_key(sid));
            // Prune saved zoom sizes for terminals that no longer exist in any live namespace
            // (permanently killed/exited, including hidden ones), while preserving hidden live
            // terminals, unborn/in-flight spawns, offline remote groups, and Viewer/Guide keys.
            if self.terms.boot.is_none() {
                let open_term_keys: HashSet<String> = providers
                    .values()
                    .filter_map(|p| match p {
                        HostProvider::Terminal(t) => Some(term_zoom_key(t.target(), t.id())),
                        _ => None,
                    })
                    .collect();
                let mut live_by_group: HashMap<String, HashSet<&str>> = HashMap::new();
                for (target, ns_state) in &snapshot.namespaces {
                    if let NsState::Live(terms) = ns_state {
                        let gkey = group_key(target);
                        let set = live_by_group.entry(gkey).or_default();
                        for info in terms {
                            set.insert(info.id.as_str());
                        }
                    }
                }
                let local_group = group_key(&self.terms.local);
                let asked = &self.terms.asked;
                let before_len = self.pane_font_sizes.len();
                self.pane_font_sizes.retain(|key, _| {
                    let Some(rest) = key.strip_prefix("term:") else {
                        return true;
                    };
                    if open_term_keys.contains(key) {
                        return true;
                    }
                    let Some((gkey, tid)) = rest.split_once('/') else {
                        return true;
                    };
                    if gkey == local_group && asked.contains(tid) {
                        return true;
                    }
                    match live_by_group.get(gkey) {
                        Some(live_ids) => live_ids.contains(tid),
                        None => true,
                    }
                });
                if self.pane_font_sizes.len() != before_len {
                    self.mark_state_dirty();
                }
            }
        }
        // A window closed before it was ever focused is no longer new.
        let providers = &self.providers;
        self.terms.unseen.retain(|sid| providers.contains_key(sid));
        self.terms
            .pending_spawn_labels
            .retain(|sid, _| providers.contains_key(sid));
        self.terms
            .pending_agent_spawns
            .retain(|sid| providers.contains_key(sid));
        self.terms
            .failed_agent_spawns
            .retain(|sid| providers.contains_key(sid));
        let held: HashSet<Target> = providers
            .values()
            .filter_map(|p| match p {
                HostProvider::Terminal(t) => Some(t.target().clone()),
                _ => None,
            })
            .collect();
        for target in groups_let_go(&self.terms.held, &held, &self.terms.local) {
            self.terms.dir.release(target);
        }
        self.terms.held = held;
        if attached_any {
            self.sync_provider_output_state();
        }
        (changed, attached_any)
    }

    fn apply_terminal_step(&mut self, step: Step, version: u64) {
        match step {
            Step::Attach { surface } => {
                let (target, id) = match self.providers.get(&surface) {
                    Some(HostProvider::Terminal(t)) => (t.target().clone(), t.id().to_owned()),
                    _ => return,
                };
                let pace_hz = Some(self.pace_hz_for_surface(surface));
                let ticket = self.terms.dir.attach_with_pace(&target, &id, pace_hz);
                self.terms.requests.insert(ticket, surface);
                self.terms.tried.insert(surface, version);
            }
            Step::Respawn { surface } => {
                let (target, id, mut opts) = match self.providers.get(&surface) {
                    Some(HostProvider::Terminal(t)) => {
                        let Some(opts) = t.spawn_options().cloned() else {
                            return;
                        };
                        (t.target().clone(), t.id().to_owned(), opts)
                    }
                    _ => return,
                };
                if target == self.terms.local {
                    // Asked for again: if its window closes before termd lists it, it stays closed.
                    self.terms.asked.insert(id);
                }
                opts.pace_hz = Some(self.pace_hz_for_surface(surface));
                let ticket = self.terms.dir.spawn(&target, opts);
                self.terms.requests.insert(ticket, surface);
                self.terms.tried.insert(surface, version);
            }
            Step::Wait { surface, why } => {
                if let Some(term) = self.terminal_mut(surface) {
                    term.wait(&why);
                }
            }
            Step::Drop { surface } => {
                if let Some(HostProvider::Terminal(t)) = self.providers.get(&surface) {
                    tracing::info!(
                        target: "glyph_host::terminal",
                        termd_id = %t.id(),
                        "terminal gone from its live namespace; closing its window"
                    );
                    let zoom_key = term_zoom_key(t.target(), t.id());
                    if self.pane_font_sizes.remove(&zoom_key).is_some() {
                        self.mark_state_dirty();
                    }
                }
                if let Some(&win_id) = self.wm.surface_window.get(&surface) {
                    self.wm.dispatch(WmAction::CloseWindow(win_id));
                    self.drain_wm_effects();
                }
            }
            Step::Open { id, new } => {
                // Someone may be typing elsewhere: the window opens beside the others and takes
                // focus only when it is the first. A new one is marked in the dock until focused.
                let focus = self.wm.windows.is_empty();
                let local = self.terms.local.clone();
                if let Some((_, sid)) = self.open_listed_terminal(&local, &id, focus) {
                    if new && !focus {
                        self.terms.unseen.insert(sid);
                    }
                    self.terms.tried.insert(sid, version);
                }
            }
            Step::SpawnInitial => {
                let _ = self.spawn_terminal(None, None);
            }
        }
    }

    /// Asks the directory for fresh lists (titles change without a follow event) and for one
    /// connection attempt where a namespace is down. Results arrive through the snapshot.
    pub(super) fn refresh_groups(&self) {
        self.terms.dir.refresh();
    }
    /// The dock's Machine -> Group -> Terminal tree, plus the truthful total count of hidden
    /// (unmounted) terminals across every machine and group (including folded ones).
    pub(super) fn build_dock_group_entries(
        &self,
        now: Instant,
        windows: &[glyph_ui::DockSurfaceEntry],
        dock_cfg: &crate::dock::DockConfig,
    ) -> (Vec<DockHiddenTerminalEntry>, usize) {
        let fleet_view = self.fleet.view();
        self.build_dock_group_entries_with_fleet(now, windows, dock_cfg, &fleet_view)
    }

    /// Same as [`Self::build_dock_group_entries`], reusing a caller-held [`crate::fleet_bridge::FleetView`]
    /// snapshot so the entire dock build acquires the fleet lock at most once.
    pub(super) fn build_dock_group_entries_with_fleet(
        &self,
        now: Instant,
        windows: &[glyph_ui::DockSurfaceEntry],
        dock_cfg: &crate::dock::DockConfig,
        fleet: &crate::fleet_bridge::FleetView,
    ) -> (Vec<DockHiddenTerminalEntry>, usize) {
        use crate::dock::DockGroupSort;

        struct TerminalItem {
            id: String,
            entry: DockHiddenTerminalEntry,
            focused: bool,
            on_active_workspace: bool,
            workspace_rank: usize,
            title_lower: String,
        }

        struct GroupItem {
            target: Target,
            key: String,
            short_name: String,
            state: GroupState,
            is_folded: bool,
            open_count: usize,
            tucked_hidden: usize,
            has_focused: bool,
            has_active_ws: bool,
            has_open: bool,
            min_workspace_rank: usize,
            terminals: Vec<TerminalItem>,
        }

        struct MachineItem {
            host_name: String,
            is_local: bool,
            online: bool,
            has_focused: bool,
            has_active_ws: bool,
            has_open: bool,
            min_workspace_rank: usize,
            groups: Vec<GroupItem>,
        }

        fn group_priority(short_name: &str) -> u8 {
            if short_name.eq_ignore_ascii_case("default") {
                0
            } else if short_name.eq_ignore_ascii_case("agents") {
                1
            } else {
                2
            }
        }

        fn short_group_name(target: &Target) -> String {
            match target {
                Target::Namespace(ns)
                | Target::NamespaceIn { ns, .. }
                | Target::BusStream { ns, .. } => ns.clone(),
                Target::Socket(_) => group_key(target),
            }
        }

        let show_hidden = dock_cfg.show_hidden_terminals;
        let sort = dock_cfg.group_sort;

        let mut open: HashMap<(Target, String), SurfaceId> = HashMap::new();
        for (&sid, p) in &self.providers {
            if let HostProvider::Terminal(t) = p {
                open.insert((t.target().clone(), t.id().to_owned()), sid);
            }
        }
        let window_lookup: HashMap<u64, (usize, &glyph_ui::DockSurfaceEntry)> = windows
            .iter()
            .enumerate()
            .map(|(idx, w)| (w.window_id, (idx, w)))
            .collect();
        let fleet_hosts = fleet.hosts();
        let local_host_name = fleet_hosts
            .iter()
            .find(|h| h.is_local)
            .map(|h| h.name.clone())
            .or_else(|| {
                fleet
                    .local_host()
                    .filter(|h| !h.trim().is_empty())
                    .map(str::to_owned)
            })
            .or_else(|| crate::links::local_machine_hostname().map(str::to_owned))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "local".to_owned());
        let local_key = local_host_name.to_ascii_lowercase();

        let mut machines: HashMap<String, MachineItem> = HashMap::new();
        machines.insert(
            local_key.clone(),
            MachineItem {
                host_name: local_host_name.clone(),
                is_local: true,
                online: true,
                has_focused: false,
                has_active_ws: false,
                has_open: false,
                min_workspace_rank: usize::MAX,
                groups: Vec::new(),
            },
        );
        // Seed every online remote fleet host so hosts with 0 terminals yet still appear as a
        // Machine section with a 1-click `+` spawn button.
        for host in fleet_hosts {
            if host.is_local || !host.up {
                continue;
            }
            let key = host.name.trim().to_ascii_lowercase();
            if key.is_empty() || key == local_key {
                continue;
            }
            machines.entry(key).or_insert_with(|| MachineItem {
                host_name: host.name.clone(),
                is_local: false,
                online: true,
                has_focused: false,
                has_active_ws: false,
                has_open: false,
                min_workspace_rank: usize::MAX,
                groups: Vec::new(),
            });
        }

        let home = self.home_dir.as_deref();
        let open_keys: HashSet<(Target, String)> = open.keys().cloned().collect();
        // Enumerate every active group and every terminal (unfolded) via `terminal_plan::group_rows`
        // so group inclusion and hidden counts stay single-source-of-truth.
        let raw_rows = group_rows(
            &self.terms.snapshot,
            &self.terms.local,
            &open_keys,
            &HashSet::new(),
        );

        struct RawTerm {
            id: String,
            info: Option<termd_client::TermInfo>,
            open: bool,
        }
        struct RawGroup {
            target: Target,
            state: GroupState,
            terms: Vec<RawTerm>,
        }

        let mut raw_groups: Vec<RawGroup> = Vec::new();
        for row in raw_rows {
            match row {
                GroupRow::Group { target, state, .. } => {
                    raw_groups.push(RawGroup {
                        target,
                        state,
                        terms: Vec::new(),
                    });
                }
                GroupRow::Terminal { id, info, open, .. } => {
                    if let Some(group) = raw_groups.last_mut() {
                        group.terms.push(RawTerm { id, info, open });
                    }
                }
            }
        }

        let mut total_hidden_terminals = 0usize;

        for RawGroup {
            target,
            state,
            terms: listed_terms,
        } in raw_groups
        {
            let key = group_key(&target);
            let short_name = short_group_name(&target);
            let is_local_target = !matches!(target, Target::BusStream { .. });

            let mut terminal_items = Vec::with_capacity(listed_terms.len());
            let mut open_count = 0usize;
            let mut hidden_count = 0usize;

            for RawTerm {
                id,
                info,
                open: is_open,
            } in listed_terms
            {
                let sid_opt = open.get(&(target.clone(), id.clone())).copied();
                if is_open {
                    open_count += 1;
                } else {
                    hidden_count += 1;
                }
                let win_match = sid_opt
                    .and_then(|sid| self.wm.surface_window.get(&sid))
                    .and_then(|wid| window_lookup.get(&wid.0).copied());
                let (workspace_rank, window) = match win_match {
                    Some((rank, w)) => (rank, Some(w.clone())),
                    None => (usize::MAX, None),
                };
                let focused = window.as_ref().is_some_and(|w| w.focused);
                let on_active_workspace = window.as_ref().is_some_and(|w| w.on_active_workspace);

                let mut title = info
                    .as_ref()
                    .and_then(|i| {
                        let lbl = i.label.trim();
                        if !lbl.is_empty() {
                            Some(lbl)
                        } else {
                            let t = i.title.trim();
                            (!t.is_empty()).then_some(t)
                        }
                    })
                    .map_or_else(|| id.clone(), str::to_owned);
                if let Some(w) = window.as_ref().filter(|_| info.is_none()) {
                    title.clone_from(&w.title);
                }

                let status_badge = is_local_target
                    .then(|| fleet.badge_for_terminal(Some(&id), &title))
                    .flatten();
                let subtitle = info
                    .as_ref()
                    .map(|i| shorten_cwd_for_dock(&i.cwd, home))
                    .unwrap_or_default();
                let entry = DockHiddenTerminalEntry {
                    termd_id: format!("{key}/{id}"),
                    title: title.clone(),
                    subtitle,
                    open: is_open,
                    new: sid_opt.is_some_and(|sid| self.terms.unseen.contains(&sid)),
                    indented: true,
                    status_badge,
                    kill_armed_progress: self.kill_arm.terminal_progress(&target, &id, now),
                    window,
                    ..DockHiddenTerminalEntry::default()
                };
                terminal_items.push(TerminalItem {
                    id,
                    entry,
                    focused,
                    on_active_workspace,
                    workspace_rank,
                    title_lower: title.to_ascii_lowercase(),
                });
            }

            let is_folded = self.terms.is_folded(&target, show_hidden, open_count > 0);
            total_hidden_terminals += hidden_count;
            let tucked_hidden = if !show_hidden || is_folded {
                hidden_count
            } else {
                0
            };

            match sort {
                DockGroupSort::Host => {
                    terminal_items.sort_by(|a, b| {
                        (!a.entry.open)
                            .cmp(&(!b.entry.open))
                            .then_with(|| (!a.on_active_workspace).cmp(&(!b.on_active_workspace)))
                            .then_with(|| a.workspace_rank.cmp(&b.workspace_rank))
                            .then_with(|| a.title_lower.cmp(&b.title_lower))
                            .then_with(|| a.id.cmp(&b.id))
                    });
                }
                DockGroupSort::Active => {
                    terminal_items.sort_by(|a, b| {
                        (!a.focused)
                            .cmp(&(!b.focused))
                            .then_with(|| (!a.on_active_workspace).cmp(&(!b.on_active_workspace)))
                            .then_with(|| (!a.entry.open).cmp(&(!b.entry.open)))
                            .then_with(|| a.workspace_rank.cmp(&b.workspace_rank))
                            .then_with(|| a.title_lower.cmp(&b.title_lower))
                            .then_with(|| a.id.cmp(&b.id))
                    });
                }
                DockGroupSort::Name => {
                    terminal_items.sort_by(|a, b| {
                        a.title_lower
                            .cmp(&b.title_lower)
                            .then_with(|| a.id.cmp(&b.id))
                    });
                }
            }

            let has_focused = terminal_items.iter().any(|t| t.focused);
            let has_active_ws = terminal_items.iter().any(|t| t.on_active_workspace);
            let has_open = open_count > 0;
            let min_workspace_rank = terminal_items
                .iter()
                .map(|t| t.workspace_rank)
                .min()
                .unwrap_or(usize::MAX);

            let machine_key = match &target {
                Target::BusStream { host, .. } => {
                    let matched = fleet_hosts
                        .iter()
                        .find(|h| !h.is_local && h.name.eq_ignore_ascii_case(host));
                    let display_host = matched.map_or_else(|| host.clone(), |h| h.name.clone());
                    let online =
                        matched.map_or_else(|| !matches!(state, GroupState::Down(_)), |h| h.up);
                    let mkey = display_host.to_ascii_lowercase();
                    let entry = machines.entry(mkey.clone()).or_insert_with(|| MachineItem {
                        host_name: display_host,
                        is_local: false,
                        online,
                        has_focused: false,
                        has_active_ws: false,
                        has_open: false,
                        min_workspace_rank: usize::MAX,
                        groups: Vec::new(),
                    });
                    if online {
                        entry.online = true;
                    }
                    mkey
                }
                _ => local_key.clone(),
            };

            let group_item = GroupItem {
                target,
                key,
                short_name,
                state,
                is_folded,
                open_count,
                tucked_hidden,
                has_focused,
                has_active_ws,
                has_open,
                min_workspace_rank,
                terminals: terminal_items,
            };
            if let Some(machine) = machines.get_mut(&machine_key) {
                machine.groups.push(group_item);
            }
        }

        let mut machine_list: Vec<MachineItem> = machines.into_values().collect();
        for machine in &mut machine_list {
            match sort {
                DockGroupSort::Host => {
                    machine.groups.sort_by(|a, b| {
                        group_priority(&a.short_name)
                            .cmp(&group_priority(&b.short_name))
                            .then_with(|| {
                                a.short_name
                                    .to_ascii_lowercase()
                                    .cmp(&b.short_name.to_ascii_lowercase())
                            })
                            .then_with(|| a.key.cmp(&b.key))
                    });
                }
                DockGroupSort::Active => {
                    machine.groups.sort_by(|a, b| {
                        (!a.has_focused)
                            .cmp(&(!b.has_focused))
                            .then_with(|| (!a.has_active_ws).cmp(&(!b.has_active_ws)))
                            .then_with(|| (!a.has_open).cmp(&(!b.has_open)))
                            .then_with(|| a.min_workspace_rank.cmp(&b.min_workspace_rank))
                            .then_with(|| {
                                group_priority(&a.short_name).cmp(&group_priority(&b.short_name))
                            })
                            .then_with(|| {
                                a.short_name
                                    .to_ascii_lowercase()
                                    .cmp(&b.short_name.to_ascii_lowercase())
                            })
                            .then_with(|| a.key.cmp(&b.key))
                    });
                }
                DockGroupSort::Name => {
                    machine.groups.sort_by(|a, b| {
                        a.short_name
                            .to_ascii_lowercase()
                            .cmp(&b.short_name.to_ascii_lowercase())
                            .then_with(|| a.key.cmp(&b.key))
                    });
                }
            }
            machine.has_focused = machine.groups.iter().any(|g| g.has_focused);
            machine.has_active_ws = machine.groups.iter().any(|g| g.has_active_ws);
            machine.has_open = machine.groups.iter().any(|g| g.has_open);
            machine.min_workspace_rank = machine
                .groups
                .iter()
                .map(|g| g.min_workspace_rank)
                .min()
                .unwrap_or(usize::MAX);
        }

        match sort {
            DockGroupSort::Host => {
                machine_list.sort_by(|a, b| {
                    (!a.is_local)
                        .cmp(&(!b.is_local))
                        .then_with(|| (!a.online).cmp(&(!b.online)))
                        .then_with(|| {
                            a.host_name
                                .to_ascii_lowercase()
                                .cmp(&b.host_name.to_ascii_lowercase())
                        })
                        .then_with(|| a.host_name.cmp(&b.host_name))
                });
            }
            DockGroupSort::Active => {
                machine_list.sort_by(|a, b| {
                    (!a.has_focused)
                        .cmp(&(!b.has_focused))
                        .then_with(|| (!a.has_active_ws).cmp(&(!b.has_active_ws)))
                        .then_with(|| (!a.has_open).cmp(&(!b.has_open)))
                        .then_with(|| a.min_workspace_rank.cmp(&b.min_workspace_rank))
                        .then_with(|| (!a.is_local).cmp(&(!b.is_local)))
                        .then_with(|| (!a.online).cmp(&(!b.online)))
                        .then_with(|| {
                            a.host_name
                                .to_ascii_lowercase()
                                .cmp(&b.host_name.to_ascii_lowercase())
                        })
                });
            }
            DockGroupSort::Name => {
                machine_list.sort_by(|a, b| {
                    a.host_name
                        .to_ascii_lowercase()
                        .cmp(&b.host_name.to_ascii_lowercase())
                        .then_with(|| a.host_name.cmp(&b.host_name))
                });
            }
        }

        let mut entries = Vec::new();
        for machine in machine_list {
            let folded = self.dock.is_machine_collapsed(&machine.host_name);
            entries.push(DockHiddenTerminalEntry {
                termd_id: machine.host_name.clone(),
                title: machine.host_name.clone(),
                subtitle: if machine.is_local {
                    "local".to_owned()
                } else if !machine.online {
                    "offline".to_owned()
                } else {
                    String::new()
                },
                open: machine.online,
                machine: Some(folded),
                is_local: machine.is_local,
                ..DockHiddenTerminalEntry::default()
            });
            if folded {
                continue;
            }
            for group in machine.groups {
                let subtitle = match (&group.state, &group.target) {
                    (GroupState::Live(count), _) => {
                        if group.tucked_hidden > 0 && group.open_count == 0 {
                            format!("{} hidden", group.tucked_hidden)
                        } else if group.tucked_hidden > 0 {
                            format!("{}", group.open_count)
                        } else {
                            format!("{count}")
                        }
                    }
                    (GroupState::Connecting, _) => "connecting".to_owned(),
                    (GroupState::Down(_), Target::BusStream { .. }) => "not reachable".to_owned(),
                    (GroupState::Down(_), _) => "not running".to_owned(),
                };
                entries.push(DockHiddenTerminalEntry {
                    termd_id: group.key,
                    title: group.short_name,
                    subtitle,
                    open: matches!(group.state, GroupState::Live(_)),
                    group: Some(group.is_folded),
                    hidden_count: group.tucked_hidden,
                    indented: true,
                    kill_armed_progress: self.kill_arm.group_progress(&group.target, now),
                    ..DockHiddenTerminalEntry::default()
                });
                for term in group.terminals {
                    if term.entry.open || (show_hidden && !group.is_folded) {
                        entries.push(term.entry);
                    }
                }
            }
        }

        (entries, total_hidden_terminals)
    }

    /// The dock's group list using the live `DockConfig`.
    pub(super) fn build_hidden_terminal_entries(
        &self,
        now: Instant,
        windows: &[glyph_ui::DockSurfaceEntry],
    ) -> Vec<DockHiddenTerminalEntry> {
        self.build_dock_group_entries(now, windows, self.dock.config())
            .0
    }

    /// Folds or unfolds a group in the dock list.
    pub(super) fn toggle_group_fold(&mut self, key: &str) {
        if let Some(target) = self.terms.group_target(key) {
            let has_open = self
                .providers
                .values()
                .any(|p| matches!(p, HostProvider::Terminal(t) if t.target() == &target));
            let folded =
                self.terms
                    .is_folded(&target, self.dock.config().show_hidden_terminals, has_open);
            self.terms.folds.insert(key.to_owned(), !folded);
            self.mark_state_dirty();
            self.screens.mark_redraw_all();
        }
    }

    /// Focuses the window of dock terminal `key` (`<group>/<id>`), or opens one for it.
    pub(super) fn attach_hidden_terminal(&mut self, key: &str) {
        let _ = self.kill_arm.cancel();
        let Some((target, termd_id)) = self.terms.terminal_key(key) else {
            return;
        };
        let open = self.terminal_surface(&target, &termd_id);
        if let Some(&win_id) = open.and_then(|sid| self.wm.surface_window.get(&sid)) {
            self.focus_and_raise(win_id);
            self.screens.mark_redraw_all();
            return;
        }
        match self.open_listed_terminal(&target, &termd_id, true) {
            Some((win_id, sid)) => {
                tracing::info!(
                    target: "glyph_host::terminal",
                    termd_id = %termd_id,
                    window_id = win_id.0,
                    surface_id = sid.0,
                    "re-attaching hidden terminal"
                );
                self.dismiss_transient_notice_on_user_action();
                self.screens.mark_redraw_all();
            }
            None => self.record_diagnostic_error(
                "terminal",
                "ATTACH ERR",
                format!("no active workspace available to attach hidden terminal '{termd_id}'"),
            ),
        }
    }
    /// The two-step stop of a whole group: the first press arms it (the notice names the group
    /// and its count), the second, from the same caller (`by`), asks termd to stop it.
    pub(super) fn trigger_stop_group(&mut self, key: &str, by: ArmedBy) -> Result<bool, String> {
        let Some(target) = self.terms.group_target(key) else {
            let _ = self.kill_arm.cancel();
            return Err(format!("no group {key:?}"));
        };
        let now = Instant::now();
        self.screens.mark_redraw_all();
        let live_since = match self.terms.snapshot.namespaces.get(&target) {
            Some(NsState::Live(_)) => self.terms.live_since.get(&target).copied().unwrap_or(0),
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

    fn terminal_mut(&mut self, surface: SurfaceId) -> Option<&mut TerminalProvider> {
        match self.providers.get_mut(&surface) {
            Some(HostProvider::Terminal(term)) => Some(term),
            _ => None,
        }
    }

    /// The window showing terminal `id` of `target`, if one is open.
    pub(super) fn terminal_surface(&self, target: &Target, id: &str) -> Option<SurfaceId> {
        self.providers.iter().find_map(|(&sid, p)| match p {
            HostProvider::Terminal(t) if t.target() == target && t.id() == id => Some(sid),
            _ => None,
        })
    }

    /// Asks termd to kill terminal `id` of `target`. Its window, if it has one, says it is
    /// closing until termd lists the terminal closed; a refusal puts it back and shows why.
    pub(super) fn kill_terminal(&mut self, target: &Target, id: &str) {
        match self.terms.dir.kill(target, id) {
            Ok(ticket) => {
                if let Some(sid) = self.terminal_surface(target, id) {
                    self.terms.kills.insert(ticket, sid);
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
    pub(super) fn trigger_kill_hidden_terminal(&mut self, termd_id: &str) {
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
    pub(super) fn surface_kill_target(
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
    pub(super) fn window_kill_target(&self, win_id: WindowId) -> ArmedKillTarget {
        match self.wm.windows.get(&win_id).map(|w| w.surface) {
            Some(sid) => self.surface_kill_target(win_id, sid),
            None => ArmedKillTarget::Window(win_id),
        }
    }

    pub(super) fn trigger_kill_focused_window(&mut self) {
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

    pub(super) fn permanently_kill_window(&mut self, win_id: WindowId) {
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

/// Resolve a local agent badge for a window provider; remote terminals (`term.is_remote()`)
/// are never matched against local fleet agents by title.
#[cfg(test)]
pub(super) fn local_terminal_badge(
    fleet: &FleetBridge,
    provider: Option<&HostProvider>,
    title: &str,
) -> Option<(String, [f32; 4])> {
    match provider {
        Some(HostProvider::Terminal(t)) if !t.is_remote() => {
            fleet.badge_for_terminal(t.termd_id(), title)
        }
        _ => None,
    }
}

/// Same as [`local_terminal_badge`], using an already-acquired [`crate::fleet_bridge::FleetView`]
/// so per-window loops avoid repeated mutex locks.
pub(super) fn local_terminal_badge_with_view(
    fleet: &crate::fleet_bridge::FleetView,
    provider: Option<&HostProvider>,
    title: &str,
) -> Option<(String, [f32; 4])> {
    match provider {
        Some(HostProvider::Terminal(t)) if !t.is_remote() => {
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
        if term.is_remote() {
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

/// A cwd as the dock shows it: `~` for home, then at most the last two folders
/// (`~/dev/glyph`, `…/proj/src`).
pub(super) fn shorten_cwd_for_dock(cwd: &str, home: Option<&str>) -> String {
    let trimmed = cwd.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return if cwd.trim().is_empty() {
            String::new()
        } else {
            "/".to_owned()
        };
    }
    let (prefix, rest) = match home
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty())
        .and_then(|h| {
            if trimmed == h {
                Some("")
            } else {
                trimmed.strip_prefix(h).and_then(|r| r.strip_prefix('/'))
            }
        }) {
        Some(rest) => ("~", rest),
        None => ("", trimmed.trim_start_matches('/')),
    };
    let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
    let tail = parts[parts.len().saturating_sub(2)..].join("/");
    match (prefix, parts.len()) {
        ("~", 0) => "~".to_owned(),
        ("~", 1 | 2) => format!("~/{tail}"),
        (_, 0) => "/".to_owned(),
        ("", 1 | 2) => format!("/{tail}"),
        _ => format!("…/{tail}"),
    }
}

#[cfg(test)]
pub(super) fn group_entries(
    rows: &[GroupRow],
    fleet: &FleetBridge,
    kill_arm: &ArmedKillState,
    now: Instant,
    home: Option<&str>,
) -> Vec<DockHiddenTerminalEntry> {
    rows.iter()
        .map(|row| match row {
            GroupRow::Group {
                target,
                state,
                folded,
            } => DockHiddenTerminalEntry {
                termd_id: group_key(target),
                title: group_key(target),
                subtitle: match (state, target) {
                    (GroupState::Live(count), _) => format!("{count}"),
                    (GroupState::Connecting, _) => "connecting".to_owned(),
                    (GroupState::Down(_), Target::BusStream { .. }) => "not reachable".to_owned(),
                    (GroupState::Down(_), _) => "not running".to_owned(),
                },
                open: matches!(state, GroupState::Live(_)),
                group: Some(*folded),
                kill_armed_progress: kill_arm.group_progress(target, now),
                ..DockHiddenTerminalEntry::default()
            },
            GroupRow::Terminal {
                target,
                id,
                info,
                open,
            } => {
                let key = format!("{}/{id}", group_key(target));
                let title = info
                    .as_ref()
                    .and_then(|i| {
                        let lbl = i.label.trim();
                        if !lbl.is_empty() {
                            Some(lbl)
                        } else {
                            let t = i.title.trim();
                            (!t.is_empty()).then_some(t)
                        }
                    })
                    .map_or_else(|| id.clone(), str::to_owned);
                DockHiddenTerminalEntry {
                    // Local agents only: a remote terminal with the same id is another one.
                    status_badge: matches!(
                        target,
                        Target::Namespace(_) | Target::NamespaceIn { .. }
                    )
                    .then(|| fleet.badge_for_terminal(Some(id), &title))
                    .flatten(),
                    kill_armed_progress: kill_arm.terminal_progress(target, id, now),
                    termd_id: key,
                    title,
                    subtitle: info
                        .as_ref()
                        .map(|i| shorten_cwd_for_dock(&i.cwd, home))
                        .unwrap_or_default(),
                    open: *open,
                    ..DockHiddenTerminalEntry::default()
                }
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    use serde_json::json;
    use termd_client::cells::{
        cells_flags, encode_cells, CellsFrame, CellsHeader, WireCell, WireCursorShape, WireRow,
        WireStyle, CELLS_FORMAT_VER,
    };
    use termd_client::frame::{self, ty, FrameDecoder};

    use super::*;
    use crate::app::control::tests::{private_dir, test_app, test_app_waking};
    use crate::app::tests::ScratchDir;

    #[test]
    fn a_terminal_window_is_killed_in_its_own_group() {
        let dir = private_dir("kill-own-group");
        let mut app = test_app(&dir.0);
        let other = Target::bus_stream(dir.0.join("no-bus.sock"), "nowhere", "agents");
        let (win, _) = app
            .open_terminal_window(
                other.clone(),
                "stage-1".into(),
                None,
                "waiting",
                SplitPlacement::Default,
                true,
            )
            .expect("a window");
        // The group is not live, so the kill is refused for that group, not sent to the start
        // group's terminal of the same id, and the window stays.
        app.permanently_kill_window(win);
        app.drain_wm_effects();
        assert!(app.wm.windows.contains_key(&win));
        let err = app.diagnostics.last_error().unwrap_or_default().to_owned();
        assert!(err.contains("nowhere/agents"), "{err}");
    }

    #[test]
    fn mod_x_on_a_terminal_and_its_dock_row_arm_one_kill() {
        let dir = private_dir("kill-arm-one");
        let mut app = test_app(&dir.0);
        let group = app.terms.local.clone();
        let (win, _) = app
            .open_terminal_window(
                group.clone(),
                "t1".into(),
                None,
                "waiting",
                SplitPlacement::Default,
                true,
            )
            .expect("a window");
        assert_eq!(app.wm.seat.keyboard_focus, Some(win));
        app.trigger_kill_focused_window();
        let terminal = ArmedKillTarget::Terminal(group.clone(), "t1".into());
        let now = Instant::now();
        assert_eq!(app.kill_arm.armed_target(now), Some(&terminal));
        // The window's slab shows the arm, and so does the terminal's dock row.
        assert!(app.kill_arm.progress(&app.window_kill_target(win), now) > 0.0);
        assert!(app.kill_arm.terminal_progress(&group, "t1", now) > 0.0);
        // The dock row's × confirms it rather than arming a second kill.
        app.trigger_kill_hidden_terminal(&format!("{}/t1", group_key(&group)));
        assert_eq!(app.kill_arm.armed_target(Instant::now()), None);
        let err = app.diagnostics.last_error().unwrap_or_default();
        assert!(err.contains("nowhere"), "a kill was asked: {err}");
    }

    #[test]
    fn focus_change_and_hide_disarm_terminal_kill_arm_and_hidden_arm_does_not_poll() {
        let dir = private_dir("kill-arm-disarm");
        let mut app = test_app(&dir.0);
        let group = app.terms.local.clone();
        let (win1, _) = app
            .open_terminal_window(
                group.clone(),
                "t1".into(),
                None,
                "waiting",
                SplitPlacement::Default,
                true,
            )
            .expect("win1");
        let (win2, _) = app
            .open_terminal_window(
                group.clone(),
                "t2".into(),
                None,
                "waiting",
                SplitPlacement::Default,
                true,
            )
            .expect("win2");
        app.drain_wm_effects();
        assert_eq!(app.wm.seat.keyboard_focus, Some(win2));

        // 1. Arming focused terminal drives the slab hazard animation; moving focus disarms it.
        app.trigger_kill_focused_window();
        let now = Instant::now();
        assert!(app
            .kill_arm
            .is_window_armed(now, |t, id| { app.terminal_surface(t, id).is_some() }));
        app.dispatch_wm_action(WmAction::FocusWindow(win1));
        app.drain_wm_effects();
        assert_eq!(app.wm.seat.keyboard_focus, Some(win1));
        assert_eq!(
            app.kill_arm.armed_target(Instant::now()),
            None,
            "moving focus off an armed terminal must disarm it"
        );

        // 2. Hiding (`Mod+W` / CloseWindow) an armed terminal disarms it so its dock row is not
        //    left armed for immediate permanent kill.
        app.trigger_kill_focused_window();
        assert_eq!(
            app.kill_arm.armed_target(Instant::now()),
            Some(&ArmedKillTarget::Terminal(group.clone(), "t1".into()))
        );
        app.dispatch_wm_action(WmAction::CloseWindow(win1));
        app.drain_wm_effects();
        assert_eq!(
            app.kill_arm.armed_target(Instant::now()),
            None,
            "hiding an armed terminal window must disarm it"
        );

        // 3. Arming a hidden terminal in the dock does NOT spin ControlFlow::Poll, and switching
        //    focus between unrelated open windows keeps the hidden dock arm intact.
        let (win3, _) = app
            .open_terminal_window(
                group.clone(),
                "t3".into(),
                None,
                "waiting",
                SplitPlacement::Default,
                true,
            )
            .expect("win3");
        app.drain_wm_effects();
        app.trigger_kill_hidden_terminal(&format!("{}/t1", group_key(&group)));
        let now = Instant::now();
        assert_eq!(
            app.kill_arm.armed_target(now),
            Some(&ArmedKillTarget::Terminal(group.clone(), "t1".into()))
        );
        assert!(
            !app.kill_arm
                .is_window_armed(now, |t, id| { app.terminal_surface(t, id).is_some() }),
            "a hidden terminal arm must not spin ControlFlow::Poll"
        );
        app.dispatch_wm_action(WmAction::FocusWindow(win2));
        app.drain_wm_effects();
        assert_eq!(app.wm.seat.keyboard_focus, Some(win2));
        assert_eq!(
            app.kill_arm.armed_target(Instant::now()),
            Some(&ArmedKillTarget::Terminal(group, "t1".into())),
            "focusing unrelated windows must leave a hidden terminal arm intact"
        );
        let _ = win3;
    }

    #[test]
    fn a_waiting_window_is_in_the_dock_with_its_focus() {
        let dir = private_dir("dock-waiting");
        let mut app = test_app(&dir.0);
        let group = app.terms.local.clone();
        let (win, _) = app
            .open_terminal_window(
                group.clone(),
                "t1".into(),
                Some("saved shell".into()),
                "connecting to g3d-termd",
                SplitPlacement::Default,
                true,
            )
            .expect("a window");
        let output = app.wm.seat.active_output.expect("an output");
        let windows =
            crate::dock::collect_dock_surfaces(&app.wm, output, |_| ("TERM".to_owned(), None));
        let entries = app.build_hidden_terminal_entries(Instant::now(), &windows);
        let row = entries
            .iter()
            .find(|e| e.termd_id == format!("{}/t1", group_key(&group)))
            .expect("its group lists it while it waits");
        assert!(row.open);
        assert_eq!(row.title, "saved shell");
        let window = row.window.as_ref().expect("with its window");
        assert_eq!(window.window_id, win.0);
        assert!(window.focused);
    }

    #[test]
    fn a_terminal_error_notice_clears_when_the_local_group_comes_back() {
        let dir = private_dir("term-err-clears");
        let (_refuse, refused) = mpsc::channel();
        let group = Target::Socket(dir.0.join("termd.sock"));
        let (wake, woken) = mpsc::channel();
        let mut app = test_app_waking(&dir.0, Arc::new(move || _ = wake.send(())));
        app.terms.local = group.clone();
        // A spawn failed while the group was away.
        app.record_diagnostic_error("terminal", TERM_ERR, "g3d-termd not found");
        termd_that_refuses_kills(&dir.0.join("termd.sock"), refused);
        app.terms.dir.watch(&group);
        while !matches!(
            app.terms.snapshot().namespaces.get(&group),
            Some(NsState::Live(_))
        ) {
            woken
                .recv_timeout(Duration::from_secs(20))
                .expect("the group comes up");
            app.sync_terminals();
        }
        assert_eq!(app.diagnostics.notice(), None);
        // Other notices stay.
        app.record_diagnostic_error("terminal", "KILL ERR", "refused");
        app.sync_terminals();
        assert!(app.diagnostics.notice().is_some());
    }

    #[test]
    fn a_new_window_closed_unseen_is_forgotten() {
        let dir = private_dir("unseen-closed");
        let mut app = test_app(&dir.0);
        for id in ["first", "away"] {
            let new = Step::Open {
                id: id.into(),
                new: true,
            };
            app.apply_terminal_step(new, 1);
        }
        let &sid = app.terms.unseen.iter().next().expect("the second is new");
        let win = app.wm.surface_window[&sid];
        app.dispatch_wm_action(WmAction::CloseWindow(win));
        app.drain_wm_effects();
        app.sync_terminals();
        assert!(app.terms.unseen.is_empty());
    }

    fn terminal_id(app: &StageApp, sid: SurfaceId) -> String {
        match &app.providers[&sid] {
            HostProvider::Terminal(t) => t.id().to_owned(),
            _ => panic!("not a terminal"),
        }
    }

    #[test]
    fn a_spawn_asked_again_is_never_taken_for_one_made_outside_stage() {
        let dir = private_dir("respawn-asked");
        let (wake, woken) = mpsc::channel();
        let mut app = test_app_waking(&dir.0, Arc::new(move || _ = wake.send(())));
        let (_, sid) = app.spawn_terminal(None, None).expect("a window");
        let id = terminal_id(&app, sid);
        // Its group is unreachable: the spawn fails and is no longer asked for.
        while app.terms.asked.contains(&id) {
            woken
                .recv_timeout(Duration::from_secs(20))
                .expect("the spawn fails");
            app.sync_terminals();
        }
        app.apply_terminal_step(Step::Respawn { surface: sid }, 2);
        assert!(app.terms.asked.contains(&id), "asked for again");
    }

    /// A scripted termd with one terminal, `t1`, showing `still here`. It answers each kill with
    /// a refusal, once `refuse` says so.
    fn termd_that_refuses_kills(socket: &Path, refuse: mpsc::Receiver<()>) {
        let listener = UnixListener::bind(socket).expect("bind the scripted termd");
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("Stage connects");
            let mut frames = FrameDecoder::default();
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = sock.read(&mut buf) {
                frames.feed(&buf[..n]);
                while let Some(got) = frames.next_frame().expect("a whole frame") {
                    let reply = match got.ty {
                        ty::REQUEST => scripted_reply(&got.payload, &refuse),
                        ty::HELLO => {
                            let welcome = json!({
                                "proto": [1, 15], "daemon": "g3d-termd/scripted", "engine": "none",
                                "ns": "scripted", "features": ["raw", "cells", "view", "suspend", "pace", "terminals_follow"],
                                "max_frame": 16 << 20, "instance": "scripted", "generation": 1,
                            });
                            frame::encode_json(ty::WELCOME, 0, &welcome)
                        }
                        _ => continue,
                    };
                    if sock.write_all(&reply).is_err() {
                        return;
                    }
                }
            }
        });
    }

    fn scripted_reply(request: &[u8], refuse: &mpsc::Receiver<()>) -> Vec<u8> {
        let request: serde_json::Value = serde_json::from_slice(request).expect("a request");
        let req = &request["req"];
        let body = match request["op"].as_str() {
            Some("terminals_follow") => json!({"req": req, "ok": true, "terminals": [{
                "id": "t1", "handle": 1, "pid": 1, "argv": ["sh"], "cwd": "/", "cols": 80,
                "rows": 24, "title": "t1", "alt": false, "seq": 0, "created_at": 1,
                "subscribers": {"own": 0, "attach": 0, "watch": 0},
            }]}),
            Some("subscribe") => json!({"req": req, "ok": true, "handle": 1, "role": "attach",
                "seq": 0, "cols": 80, "rows": 24}),
            Some("kill") => {
                refuse.recv().expect("the test says when to refuse");
                json!({"req": req, "ok": false,
                    "error": {"code": "busy", "message": "the program is being saved"}})
            }
            _ => json!({"req": req, "ok": true}),
        };
        let mut out = frame::encode_json(ty::REPLY, 0, &body);
        if request["op"] == "subscribe" {
            let cells: Vec<WireCell> = "still here"
                .chars()
                .map(|c| WireCell {
                    content: u32::from(c),
                    style_idx: 0,
                    width: 1,
                })
                .collect();
            let frame = CellsFrame {
                header: CellsHeader {
                    seq: 1,
                    frame_id: 1,
                    cols: 80,
                    rows: 24,
                    flags: cells_flags::FULL,
                    cursor_col: 0,
                    cursor_row: 0,
                    cursor_flags: CellsHeader::pack_cursor_flags(
                        true,
                        false,
                        false,
                        WireCursorShape::Block,
                        false,
                    ),
                    format_ver: CELLS_FORMAT_VER,
                    dirty_row_count: 1,
                },
                scroll: None,
                colors: None,
                styles: vec![WireStyle::DEFAULT],
                rows: vec![WireRow {
                    row_y: 0,
                    flags: 0,
                    cells,
                }],
                clusters: Vec::new(),
                hyperlinks: None,
            };
            out.extend(encode_cells(1, &frame).expect("encode cells frame"));
        }
        out
    }

    fn shown_text(app: &StageApp, sid: SurfaceId) -> String {
        let screen = app.providers[&sid].as_provider().cell_screen();
        let screen = screen.expect("a terminal has a screen");
        (0..screen.rows)
            .flat_map(|row| screen.row(row).iter())
            .filter_map(|cell| char::from_u32(cell.content))
            .filter(|c| *c != '\0')
            .collect()
    }

    #[test]
    fn a_refused_kill_puts_the_window_back_and_says_why() {
        let dir = private_dir("kill-refused");
        let (refuse, refused) = mpsc::channel();
        let group = Target::Socket(dir.0.join("termd.sock"));
        termd_that_refuses_kills(&dir.0.join("termd.sock"), refused);
        let (wake, woken) = mpsc::channel();
        let mut app = test_app_waking(&dir.0, Arc::new(move || _ = wake.send(())));
        app.terms.local = group.clone();
        app.terms.dir.watch(&group);
        let (win, sid) = app
            .open_terminal_window(
                group,
                "t1".into(),
                None,
                "attaching",
                SplitPlacement::Default,
                true,
            )
            .expect("a window");
        let until = |app: &mut StageApp, what: &str, done: &dyn Fn(&StageApp) -> bool| loop {
            app.sync_terminals();
            app.poll_providers(0.0);
            if done(app) {
                break;
            }
            let news = woken.recv_timeout(Duration::from_secs(20));
            news.unwrap_or_else(|_| panic!("{what}: never; shown: {}", shown_text(app, sid)));
        };
        until(&mut app, "the terminal shows", &|app| {
            shown_text(app, sid).contains("still here")
        });

        app.permanently_kill_window(win);
        app.poll_providers(0.0);
        assert!(shown_text(&app, sid).contains("Closing."));
        assert_eq!(app.diagnostics.last_error(), None, "nothing is wrong yet");

        refuse.send(()).expect("termd is waiting to refuse");
        until(&mut app, "the refusal", &|app| {
            app.diagnostics.last_error().is_some()
        });
        let why = app.diagnostics.last_error().unwrap_or_default();
        assert!(why.contains("the program is being saved"), "{why}");
        let (notice, _) = app.diagnostics.notice().expect("a notice");
        assert_eq!(notice, "KILL ERR");
        let shown = shown_text(&app, sid);
        assert!(shown.contains("still here"), "{shown}");
        assert!(!shown.contains("Closing."), "{shown}");
        assert!(app.wm.windows.contains_key(&win), "the window stays");
    }

    #[test]
    fn a_terminal_made_outside_stage_opens_in_the_background_unless_it_is_the_first() {
        let dir = private_dir("outside-open");
        let mut app = test_app(&dir.0);
        app.apply_terminal_step(
            Step::Open {
                id: "first".into(),
                new: true,
            },
            1,
        );
        let first = app
            .wm
            .seat
            .keyboard_focus
            .expect("the first window takes focus");
        assert!(!app.wm.windows[&first].flags.urgent);
        let ws = app.wm.active_workspace().expect("a workspace");
        let view = app.wm.workspaces[&ws].target_view_offset;

        for i in 0..10 {
            app.apply_terminal_step(
                Step::Open {
                    id: format!("away-{i}"),
                    new: true,
                },
                2,
            );
            app.drain_wm_effects();
        }
        assert_eq!(app.wm.windows.len(), 11);
        assert_eq!(app.wm.seat.keyboard_focus, Some(first), "focus stays put");
        assert_eq!(
            app.wm.workspaces[&ws].target_view_offset, view,
            "the view stays put"
        );
        assert!(
            app.wm.windows.values().all(|w| !w.flags.urgent),
            "new is not urgent"
        );
        assert_eq!(
            app.terms.unseen.len(),
            10,
            "each new one is marked in the dock"
        );

        // Focusing one clears its mark.
        let sid = *app.terms.unseen.iter().next().unwrap();
        let win = app.wm.surface_window[&sid];
        app.dispatch_wm_action(WmAction::FocusWindow(win));
        app.drain_wm_effects();
        assert!(!app.terms.unseen.contains(&sid));
        assert_eq!(app.terms.unseen.len(), 9);
    }
    use crate::app::wayland::format_exited_app_detail;
    use crate::keybinds::is_modifier_keycode;

    #[test]
    fn remote_terminal_with_matching_title_receives_no_local_agent_badge_or_palette_jump() {
        use crate::fleet_bridge::{AgentStatus, FleetAgent};
        use crate::providers::terminal::TerminalProvider;
        use term_session::Target;

        let local_agent = FleetAgent {
            name: "lead".to_owned(),
            host: "node-1".to_owned(),
            status: AgentStatus::Processing,
            session: "agent-lead".to_owned(),
            backend: "claude".to_owned(),
        };
        let fleet = FleetBridge::from_static(vec![local_agent.clone()]);

        let remote_surface = SurfaceId(900);
        let remote_term = TerminalProvider::waiting(
            remote_surface,
            Target::bus_stream("/run/bus/stream.sock", "peer-box", "agents"),
            "agent-lead".into(),
            Some("lead".into()),
            "dialing",
            (9.0, 18.0),
        );
        assert!(remote_term.is_remote());
        assert_eq!(remote_term.termd_id(), None);

        let local_surface = SurfaceId(901);
        let local_term = TerminalProvider::waiting(
            local_surface,
            Target::namespace("agents"),
            "agent-lead".into(),
            Some("lead".into()),
            "attaching",
            (9.0, 18.0),
        );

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
        assert!(is_modifier_keycode(KeyCode::SuperLeft));
        assert!(!is_modifier_keycode(KeyCode::KeyB));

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
    fn group_entries_mark_open_terminals_and_carry_kill_arm() {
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
            "…/example-user2/x"
        );
        assert_eq!(
            shorten_cwd_for_dock(
                "/var/example-user/dev/glyph/crates/ui",
                Some("/var/example-user")
            ),
            "…/crates/ui"
        );
        assert_eq!(shorten_cwd_for_dock("/srv/a/b/c", None), "…/b/c");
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
            label: String::new(),
            alt: false,
            seq: 0,
            created_at: 0,
            subscribers: Default::default(),
            owner: None,
        };
        let mut labeled = mk_info("t-hid-a", "worker", "/var/example-user");
        labeled.label = "build-worker".to_owned();
        let cached = vec![
            mk_info("t-open", "editor", "/var/example-user/dev"),
            mk_info("t-hid-b", "", "/var/example-user/dev/repo"),
            labeled,
        ];
        let ns = Target::namespace("g");
        let snapshot = Snapshot {
            version: 1,
            namespaces: [(ns.clone(), NsState::Live(cached))].into_iter().collect(),
        };
        let open = HashSet::from([(ns.clone(), "t-open".to_owned())]);
        let rows = group_rows(&snapshot, &ns, &open, &HashSet::new());
        let fleet = FleetBridge::disabled();
        let mut arm = ArmedKillState::new();
        let t0 = Instant::now();
        arm.trigger(
            ArmedKillTarget::Terminal(ns.clone(), "t-hid-b".to_owned()),
            t0,
        );

        let rows = group_entries(
            &rows,
            &fleet,
            &arm,
            t0 + Duration::from_millis(750),
            Some("/var/example-user"),
        );
        assert_eq!(rows.len(), 4);
        assert_eq!((rows[0].title.as_str(), rows[0].group), ("g", Some(false)));
        assert_eq!(rows[0].subtitle, "3");
        assert_eq!(rows[1].termd_id, "g/t-hid-a");
        assert_eq!(rows[1].title, "build-worker");
        assert_eq!(rows[1].subtitle, "~");
        assert_eq!(rows[1].kill_armed_progress, 0.0);

        assert_eq!(rows[2].termd_id, "g/t-hid-b");
        assert_eq!(rows[2].title, "t-hid-b");
        assert_eq!(rows[2].subtitle, "~/dev/repo");
        assert!(!rows[2].open);
        assert!((rows[2].kill_armed_progress - 0.75).abs() < 1e-3);
        assert!(rows[3].open);
    }

    #[test]
    fn a_group_not_answered_yet_says_connecting() {
        let start = Target::namespace("g");
        let remote = Target::bus_stream("/run/bus/stream.sock", "box", "agents");
        let snapshot = Snapshot {
            version: 1,
            namespaces: [(remote, NsState::Connecting)].into_iter().collect(),
        };
        let rows = group_rows(&snapshot, &start, &HashSet::new(), &HashSet::new());
        let arm = ArmedKillState::new();
        let fleet = FleetBridge::disabled();
        let entries = group_entries(&rows, &fleet, &arm, Instant::now(), None);
        let said: Vec<(&str, &str, bool)> = entries
            .iter()
            .map(|e| (e.title.as_str(), e.subtitle.as_str(), e.open))
            .collect();
        assert_eq!(
            said,
            vec![
                ("g", "connecting", false),
                ("agents@box", "connecting", false)
            ]
        );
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

    #[test]
    fn remote_host_offline_check_is_case_insensitive() {
        let hosts = vec![
            FleetHostInfo {
                name: "Local-Box".to_owned(),
                is_local: true,
                up: false,
                termd_namespaces: vec!["default".to_owned()],
            },
            FleetHostInfo {
                name: "Peer-Host".to_owned(),
                is_local: false,
                up: false,
                termd_namespaces: vec!["default".to_owned()],
            },
            FleetHostInfo {
                name: "Online-Host".to_owned(),
                is_local: false,
                up: true,
                termd_namespaces: vec!["default".to_owned()],
            },
        ];
        // Lowercased dest host from `parse_remote_tty_target` matches mixed-case fleet entry.
        assert!(is_remote_host_known_offline(&hosts, "peer-host"));
        assert!(is_remote_host_known_offline(&hosts, "PEER-HOST"));
        // Online remote host and local host are never reported as offline remotes.
        assert!(!is_remote_host_known_offline(&hosts, "online-host"));
        assert!(!is_remote_host_known_offline(&hosts, "local-box"));
        assert!(!is_remote_host_known_offline(&hosts, "unknown-host"));
    }

    fn test_term_info(id: &str, title: &str, cwd: &str) -> termd_client::TermInfo {
        termd_client::TermInfo {
            id: id.to_owned(),
            handle: 0,
            pid: 123,
            argv: vec!["sh".to_owned()],
            cwd: cwd.to_owned(),
            cols: 80,
            rows: 24,
            title: title.to_owned(),
            label: String::new(),
            alt: false,
            seq: 0,
            created_at: 0,
            subscribers: Default::default(),
            owner: None,
        }
    }

    #[test]
    fn dock_groups_machine_tree_hidden_filter_and_truthful_badge_count() {
        let dir = private_dir("dock-machine-hidden");
        let mut app = test_app(&dir.0);
        let sock = dir.0.join("bus.sock");
        app.fleet = FleetBridge::with_fixed_hosts(
            Some("workstation".to_owned()),
            vec![
                FleetHostInfo {
                    name: "workstation".to_owned(),
                    is_local: true,
                    up: true,
                    termd_namespaces: vec!["default".into(), "agents".into(), "rmux-bus".into()],
                },
                FleetHostInfo {
                    name: "Laptop-M2".to_owned(),
                    is_local: false,
                    up: true,
                    termd_namespaces: vec!["default".into()],
                },
                FleetHostInfo {
                    name: "idle-box".to_owned(),
                    is_local: false,
                    up: true,
                    termd_namespaces: vec![],
                },
                FleetHostInfo {
                    name: "offline-phone".to_owned(),
                    is_local: false,
                    up: false,
                    termd_namespaces: vec![],
                },
            ],
            vec![],
        );

        let local_default = Target::NamespaceIn {
            dir: dir.0.clone(),
            ns: "default".into(),
        };
        app.terms.local = local_default.clone();
        let local_agents = Target::NamespaceIn {
            dir: dir.0.clone(),
            ns: "agents".into(),
        };
        let local_bus = Target::NamespaceIn {
            dir: dir.0.clone(),
            ns: "rmux-bus".into(),
        };
        let remote_default = Target::bus_stream(&sock, "laptop-m2", "default");

        let _ = app
            .open_terminal_window(
                local_default.clone(),
                "t-open".into(),
                Some("shell".into()),
                "waiting",
                SplitPlacement::Default,
                true,
            )
            .expect("open local terminal");

        app.terms.set_snapshot_for_test(Snapshot {
            version: 1,
            namespaces: [
                (
                    local_default,
                    NsState::Live(vec![
                        test_term_info("t-open", "shell", "/srv/app"),
                        test_term_info("t-hid", "bg-worker", "/srv/app"),
                    ]),
                ),
                (local_agents, NsState::Live(vec![])),
                (
                    local_bus,
                    NsState::Live(vec![test_term_info("bus-1", "bus", "/srv/bus")]),
                ),
                (
                    remote_default,
                    NsState::Live(vec![test_term_info("r-hid", "remote-bg", "/srv/work")]),
                ),
            ]
            .into_iter()
            .collect(),
        });

        let out = app.wm.seat.active_output.expect("active output");
        let windows =
            crate::dock::collect_dock_surfaces(&app.wm, out, |_| ("TERM".to_owned(), None));

        // 1. Default (`show_hidden_terminals == false`): every group header stays visible, hidden
        // child rows are omitted, online host with 0 terminals (`idle-box`) renders a machine row,
        // offline empty host (`offline-phone`) is omitted, and `hidden_count` totals all 3 hidden.
        let mut cfg = crate::dock::DockConfig::default();
        let (rows, total_hidden) = app.build_dock_group_entries(Instant::now(), &windows, &cfg);
        assert_eq!(total_hidden, 3);

        let machines: Vec<(&str, bool, bool)> = rows
            .iter()
            .filter(|r| r.machine.is_some())
            .map(|r| (r.termd_id.as_str(), r.is_local, r.open))
            .collect();
        assert_eq!(
            machines,
            vec![
                ("workstation", true, true),
                ("idle-box", false, true),
                ("Laptop-M2", false, true),
            ],
            "local first, then online remote machines A-Z including 0-terminal online host"
        );

        let bus_hdr = rows
            .iter()
            .find(|r| r.termd_id == "rmux-bus")
            .expect("rmux-bus header stays visible");
        assert_eq!(bus_hdr.group, Some(true));
        assert_eq!(bus_hdr.hidden_count, 1);
        assert_eq!(bus_hdr.subtitle, "1 hidden");
        assert!(bus_hdr.indented);

        // Remote group header uses crisp short title `"default"`, canonical key `"default@laptop-m2"`.
        let remote_hdr = rows
            .iter()
            .find(|r| r.termd_id == "default@laptop-m2")
            .expect("remote group header");
        assert_eq!(remote_hdr.title, "default");
        assert_eq!(remote_hdr.hidden_count, 1);
        assert_eq!(remote_hdr.subtitle, "1 hidden");
        assert!(remote_hdr.indented);

        // Only open terminal row is emitted when `Hidden` is OFF.
        let child_ids: Vec<&str> = rows
            .iter()
            .filter(|r| r.machine.is_none() && r.group.is_none())
            .map(|r| r.termd_id.as_str())
            .collect();
        assert_eq!(
            child_ids,
            vec![format!("{}/t-open", group_key(&app.terms.local))]
        );

        // 2. Toggle `show_hidden_terminals == true`: untouched groups open up and reveal all 3 hidden rows.
        cfg.show_hidden_terminals = true;
        let (rows_shown, total_hidden_shown) =
            app.build_dock_group_entries(Instant::now(), &windows, &cfg);
        assert_eq!(total_hidden_shown, 3);
        let revealed: Vec<&str> = rows_shown
            .iter()
            .filter(|r| r.machine.is_none() && r.group.is_none())
            .map(|r| r.termd_id.as_str())
            .collect();
        assert!(
            revealed.iter().any(|id| id.ends_with("/t-hid")),
            "{revealed:?}"
        );
        assert!(revealed.contains(&"rmux-bus/bus-1"), "{revealed:?}");
        assert!(
            revealed.contains(&"default@laptop-m2/r-hid"),
            "{revealed:?}"
        );

        // 3. Folding `Laptop-M2` hides its groups/terminals but keeps `total_hidden == 3` truthful.
        assert!(app.dock.toggle_machine_collapsed("laptop-m2"));
        let (rows_folded, total_hidden_folded) =
            app.build_dock_group_entries(Instant::now(), &windows, &cfg);
        assert_eq!(total_hidden_folded, 3);
        assert!(rows_folded
            .iter()
            .any(|r| r.termd_id == "Laptop-M2" && r.machine == Some(true)));
        assert!(!rows_folded
            .iter()
            .any(|r| r.termd_id == "default@laptop-m2"));
    }

    #[test]
    fn dock_groups_three_way_sort_host_active_and_name() {
        use crate::dock::{DockConfig, DockGroupSort};

        let dir = private_dir("dock-three-way-sort");
        let mut app = test_app(&dir.0);
        let sock = dir.0.join("bus.sock");
        app.fleet = FleetBridge::with_fixed_hosts(
            Some("zeta-box".to_owned()),
            vec![
                FleetHostInfo {
                    name: "zeta-box".to_owned(),
                    is_local: true,
                    up: true,
                    termd_namespaces: vec!["default".into(), "agents".into(), "zz-custom".into()],
                },
                FleetHostInfo {
                    name: "alpha-mac".to_owned(),
                    is_local: false,
                    up: true,
                    termd_namespaces: vec!["default".into(), "work".into()],
                },
                FleetHostInfo {
                    name: "beta-old".to_owned(),
                    is_local: false,
                    up: false,
                    termd_namespaces: vec!["ops".into()],
                },
            ],
            vec![],
        );

        let local_default = Target::NamespaceIn {
            dir: dir.0.clone(),
            ns: "default".into(),
        };
        app.terms.local = local_default.clone();
        let local_agents = Target::NamespaceIn {
            dir: dir.0.clone(),
            ns: "agents".into(),
        };
        let local_custom = Target::NamespaceIn {
            dir: dir.0.clone(),
            ns: "zz-custom".into(),
        };
        let alpha_default = Target::bus_stream(&sock, "alpha-mac", "default");
        let alpha_work = Target::bus_stream(&sock, "alpha-mac", "work");
        let beta_ops = Target::bus_stream(&sock, "beta-old", "ops");

        // Open unfocused local terminal, then focused remote terminal in `work@alpha-mac`.
        let _ = app
            .open_terminal_window(
                local_default.clone(),
                "z-local".into(),
                Some("z-local".into()),
                "waiting",
                SplitPlacement::Default,
                true,
            )
            .expect("open local");
        let _ = app
            .open_terminal_window(
                alpha_work.clone(),
                "a-open".into(),
                Some("z-focused".into()),
                "waiting",
                SplitPlacement::Default,
                true,
            )
            .expect("open focused remote");

        app.terms.set_snapshot_for_test(Snapshot {
            version: 1,
            namespaces: [
                (
                    local_default,
                    NsState::Live(vec![test_term_info("z-local", "z-local", "/srv")]),
                ),
                (local_agents, NsState::Live(vec![])),
                (local_custom, NsState::Live(vec![])),
                (alpha_default, NsState::Live(vec![])),
                (
                    alpha_work,
                    NsState::Live(vec![
                        test_term_info("a-open", "z-focused", "/srv"),
                        test_term_info("b-hid", "a-hidden", "/srv"),
                    ]),
                ),
                (beta_ops, NsState::Connecting),
            ]
            .into_iter()
            .collect(),
        });

        let out = app.wm.seat.active_output.expect("active output");
        let windows = crate::dock::collect_dock_surfaces(&app.wm, out, |w| {
            let kind = match app.providers.get(&w.surface) {
                Some(HostProvider::Terminal(t)) if t.is_remote() => "RMT",
                _ => "TERM",
            };
            (kind.to_owned(), None)
        });

        let machine_order = |sort: DockGroupSort| -> Vec<String> {
            let cfg = DockConfig {
                show_hidden_terminals: true,
                group_sort: sort,
                ..DockConfig::default()
            };
            app.build_dock_group_entries(Instant::now(), &windows, &cfg)
                .0
                .into_iter()
                .filter(|r| r.machine.is_some())
                .map(|r| r.termd_id)
                .collect()
        };

        // 1. Host: local `zeta-box`, then online `alpha-mac`, then offline `beta-old`.
        assert_eq!(
            machine_order(DockGroupSort::Host),
            vec!["zeta-box", "alpha-mac", "beta-old"]
        );

        // 2. Active: `alpha-mac` (has focused pane) bubbles above local `zeta-box`.
        assert_eq!(
            machine_order(DockGroupSort::Active),
            vec!["alpha-mac", "zeta-box", "beta-old"]
        );
        let active_rows = app
            .build_dock_group_entries(
                Instant::now(),
                &windows,
                &DockConfig {
                    show_hidden_terminals: true,
                    group_sort: DockGroupSort::Active,
                    ..DockConfig::default()
                },
            )
            .0;
        let alpha_groups: Vec<&str> = active_rows
            .iter()
            .skip_while(|r| r.termd_id != "alpha-mac")
            .skip(1)
            .take_while(|r| r.machine.is_none())
            .filter(|r| r.group.is_some())
            .map(|r| r.title.as_str())
            .collect();
        assert_eq!(alpha_groups, vec!["work", "default"]);

        // 3. Name: machines A-Z (`alpha-mac`, `beta-old`, `zeta-box`), groups A-Z, terminals A-Z.
        assert_eq!(
            machine_order(DockGroupSort::Name),
            vec!["alpha-mac", "beta-old", "zeta-box"]
        );
        let name_rows = app
            .build_dock_group_entries(
                Instant::now(),
                &windows,
                &DockConfig {
                    show_hidden_terminals: true,
                    group_sort: DockGroupSort::Name,
                    ..DockConfig::default()
                },
            )
            .0;
        let alpha_work_terms: Vec<&str> = name_rows
            .iter()
            .skip_while(|r| r.termd_id != "work@alpha-mac")
            .skip(1)
            .take_while(|r| r.machine.is_none() && r.group.is_none())
            .map(|r| r.title.as_str())
            .collect();
        assert_eq!(
            alpha_work_terms,
            vec!["a-hidden", "z-focused"],
            "Name sort orders terminals strictly A-Z by display title"
        );
    }

    #[test]
    fn spawn_mode_for_host_picks_agent_for_local_or_rostered_host_and_shell_otherwise() {
        let dir = private_dir("dock-spawn-host-mode");
        let mut app = test_app(&dir.0);
        app.fleet = FleetBridge::with_fixed_hosts(
            Some("workstation".to_owned()),
            vec![
                FleetHostInfo {
                    name: "workstation".to_owned(),
                    is_local: true,
                    up: true,
                    termd_namespaces: vec!["default".into()],
                },
                FleetHostInfo {
                    name: "shell-only-peer".to_owned(),
                    is_local: false,
                    up: true,
                    termd_namespaces: vec!["default".into()],
                },
            ],
            vec![],
        );
        assert_eq!(
            app.spawn_mode_for_host("workstation"),
            glyph_ui::SpawnMode::Agent
        );
        assert_eq!(
            app.spawn_mode_for_host("shell-only-peer"),
            glyph_ui::SpawnMode::Shell
        );
    }

    fn make_sample_repo(parent: &Path, name: &str) -> PathBuf {
        let repo = parent.join(name);
        std::fs::create_dir_all(repo.join("src")).expect("mkdir src");
        std::fs::write(
            repo.join("src/main.rs"),
            "fn main() {\n    println!(\"hello async repo\");\n}\n",
        )
        .expect("write main.rs");
        std::fs::write(
            repo.join("src/lib.rs"),
            "pub fn sum(a: i32, b: i32) -> i32 { a + b }\n",
        )
        .expect("write lib.rs");
        repo
    }

    fn test_gpu_app_with_wake(scratch: &Path, gpu: &GpuContext) -> (StageApp, mpsc::Receiver<()>) {
        let (wake_tx, wake_rx) = mpsc::channel();
        let wake_tx = Arc::new(Mutex::new(wake_tx));
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = wake_tx.lock().unwrap_or_else(|e| e.into_inner()).send(());
        });
        let mut app = crate::app::control::tests::test_app_waking(scratch, wake);
        let compositor = StageCompositor::new(gpu, wgpu::TextureFormat::Bgra8UnormSrgb);
        app.shared_pipelines = Some(Arc::clone(compositor.shared_pipelines()));
        app.shared_atlas = Some(Arc::clone(compositor.shared_atlas()));
        app.compositor = Some(compositor);
        (app, wake_rx)
    }

    #[test]
    fn gpu_async_repo_load_completes_smoothly_and_wakes_event_loop() {
        let gpu = glyph_gpu::gpu::test_device::context();
        let dir = private_dir("async-repo-ok");
        let repo_dir = make_sample_repo(&dir.0, "sample-repo");
        let (mut app, wake_rx) = test_gpu_app_with_wake(&dir.0, &gpu);

        let after_walk_barrier = Arc::new(std::sync::Barrier::new(2));
        let barrier_clone = Arc::clone(&after_walk_barrier);
        let stage_hook: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |stage| {
            if stage == "after_walk" {
                barrier_clone.wait();
            }
        });

        let (win_id, sid) = app
            .spawn_repo_scene_with_gpu(
                &gpu,
                repo_dir.clone(),
                None,
                STAGE_REPO_WALK_LIMITS,
                Some(stage_hook),
            )
            .expect("async spawn_repo_scene returns immediately");

        // Mid-load state: loading placeholder is visible, zero GPU texture yet, zero polling spin.
        assert_eq!(
            app.wm.windows.get(&win_id).expect("window").title,
            "Loading sample-repo..."
        );
        {
            let Some(HostProvider::Scene3D(scene3d)) = app.providers.get_mut(&sid) else {
                panic!("expected Scene3D provider");
            };
            assert!(scene3d.is_loading());
            assert_eq!(scene3d.ready_title(), "3D: sample-repo");
            assert!(!scene3d.is_animating(), "loading window must not poll-spin");
            assert!(
                glyph_port::SurfaceProvider::external_texture(scene3d.as_ref()).is_none(),
                "loading placeholder exposes no GPU texture before completion"
            );
            // Mid-load resize configure is accepted and remembered for the first 3D frame.
            glyph_port::SurfaceProvider::handle_message(
                scene3d.as_mut(),
                CompositorMessage::Configure {
                    surface: sid,
                    configure: glyph_wm::WindowConfigure {
                        serial: glyph_wm::ConfigureSerial(7),
                        width: 640.0,
                        height: 480.0,
                        depth: crate::providers::repo_scene::DEFAULT_SCENE_DEPTH,
                        flags: glyph_wm::WindowStateFlags::default(),
                    },
                },
            );
            let msgs = glyph_port::SurfaceProvider::poll(scene3d.as_mut(), 0.016);
            assert!(msgs.iter().any(|m| matches!(
                m,
                SurfaceMessage::Commit {
                    ack_configure: Some(glyph_wm::ConfigureSerial(7)),
                    ..
                }
            )));
        }

        // State persistence mid-load records the clean ready title, never "Loading ...".
        let saved = app.build_stage_state();
        assert!(saved.bindings.iter().any(|b| matches!(
            &b.kind,
            WindowBindingKind::Repo3D { title, .. } if title == "3D: sample-repo"
        )));

        // Release worker after walk and wait deterministically on the event-loop wake channel.
        after_walk_barrier.wait();
        wake_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("worker must fire event-loop wake on completion");

        assert!(
            app.drain_pending_repo_loads_with_gpu(&gpu),
            "draining finished async repo load must mutate state"
        );
        assert_eq!(
            app.wm.windows.get(&win_id).expect("window").title,
            "3D: sample-repo"
        );
        assert!(
            app.diagnostics
                .notice()
                .is_none_or(|(label, _)| !label.starts_with("Loading ")),
            "loading notice must clear once 3D scene attaches"
        );

        let comp = app.compositor.as_mut().expect("compositor");
        let Some(HostProvider::Scene3D(scene3d)) = app.providers.get_mut(&sid) else {
            panic!("expected ready Scene3D provider");
        };
        assert!(!scene3d.is_loading());
        let desc = glyph_port::SurfaceProvider::external_texture(scene3d.as_ref())
            .expect("ready scene exposes registered offscreen GPU texture");
        assert_eq!((desc.width, desc.height), (640, 480));
        assert!(scene3d.render_if_needed(&gpu, comp, 0.0));
        assert!(Arc::ptr_eq(
            comp.shared_atlas(),
            scene3d.shared_atlas().expect("shared atlas")
        ));
        assert!(Arc::ptr_eq(
            comp.shared_pipelines(),
            scene3d.shared_pipelines().expect("shared pipelines")
        ));
    }

    #[test]
    fn gpu_async_repo_load_propagates_sync_path_and_background_limit_errors() {
        let gpu = glyph_gpu::gpu::test_device::context();
        let dir = private_dir("async-repo-err");
        let repo_dir = make_sample_repo(&dir.0, "bounded-repo");
        let (mut app, wake_rx) = test_gpu_app_with_wake(&dir.0, &gpu);

        // Missing directory fails synchronously before opening any window.
        let missing = dir.0.join("does-not-exist");
        let err = app
            .spawn_repo_scene_with_gpu(&gpu, missing, None, STAGE_REPO_WALK_LIMITS, None)
            .expect_err("nonexistent directory must fail synchronously");
        assert!(err.contains("not a directory"), "{err}");
        assert!(app.wm.windows.is_empty());
        assert_eq!(
            app.diagnostics.notice().map(|(l, _)| l).as_deref(),
            Some("REPO ERR: bad path")
        );

        // Over-limit repo (max_files=1 on 2-file repo) fails in the single-pass background walk,
        // wakes the event loop, closes the loading placeholder, and surfaces "REPO ERR: too large".
        let (win_id, sid) = app
            .spawn_repo_scene_with_gpu(
                &gpu,
                repo_dir,
                None,
                glyph_engine::RepoWalkLimits {
                    max_files: 1,
                    max_bytes: 1024 * 1024,
                    max_dirs: 100,
                },
                None,
            )
            .expect("path guard passes and spawns background worker");
        assert!(app.wm.windows.contains_key(&win_id));
        assert!(app.providers.contains_key(&sid));

        wake_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("worker must wake event loop on bounded-walk error");
        assert!(app.drain_pending_repo_loads_with_gpu(&gpu));
        app.drain_wm_effects();
        assert!(
            app.wm.windows.is_empty() && app.providers.is_empty(),
            "failed loading window must close cleanly"
        );
        assert_eq!(
            app.diagnostics.notice().map(|(l, _)| l).as_deref(),
            Some("REPO ERR: too large")
        );
    }

    #[test]
    fn gpu_async_repo_load_mid_load_cancellation_drops_cleanly_with_zero_leak() {
        let gpu = glyph_gpu::gpu::test_device::context();
        let dir = private_dir("async-repo-cancel");
        let repo_dir = make_sample_repo(&dir.0, "cancel-repo");
        let (mut app, wake_rx) = test_gpu_app_with_wake(&dir.0, &gpu);

        // Case A: window closed BEFORE the worker exits its walk barrier.
        let entered_tx_pair = mpsc::channel::<()>();
        let entered_tx = Arc::new(Mutex::new(entered_tx_pair.0));
        let release_pair = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_pair.1));
        let exited_pair = mpsc::channel::<()>();
        let exited_tx = Arc::new(Mutex::new(exited_pair.0));

        let stage_hook: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |stage| {
            if stage == "before_walk" {
                let _ = entered_tx
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .send(());
                let _ = release_rx
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .recv_timeout(Duration::from_secs(30));
                let _ = exited_tx.lock().unwrap_or_else(|e| e.into_inner()).send(());
            }
        });

        let (win_id, sid) = app
            .spawn_repo_scene_with_gpu(
                &gpu,
                repo_dir.clone(),
                None,
                STAGE_REPO_WALK_LIMITS,
                Some(stage_hook),
            )
            .expect("spawn loading window");
        // Wait until worker is confirmed inside before_walk.
        entered_tx_pair
            .1
            .recv_timeout(Duration::from_secs(30))
            .expect("worker entered before_walk");

        // Close window mid-load: sets cancel flag and removes provider immediately.
        app.wm.dispatch(WmAction::CloseWindow(win_id));
        app.drain_wm_effects();
        assert!(!app.wm.windows.contains_key(&win_id));
        assert!(!app.providers.contains_key(&sid));

        // Unblock worker and wait for it to observe cancel and exit cleanly.
        release_pair.0.send(()).expect("release worker");
        exited_pair
            .1
            .recv_timeout(Duration::from_secs(30))
            .expect("worker exited before_walk");
        assert!(
            !app.drain_pending_repo_loads_with_gpu(&gpu),
            "cancelled worker must not attach any scene"
        );
        assert!(
            wake_rx.try_recv().is_err(),
            "worker cancelled before sending must not fire a spurious wake"
        );

        // Case B: completion already arrived in the channel right before the window closed.
        let (win_id2, sid2) = app
            .spawn_repo_scene_with_gpu(&gpu, repo_dir, None, STAGE_REPO_WALK_LIMITS, None)
            .expect("spawn second loading window");
        wake_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("second worker completed and sent payload to channel");

        // Close window BEFORE draining the already-buffered completion.
        app.wm.dispatch(WmAction::CloseWindow(win_id2));
        app.drain_wm_effects();
        assert!(!app.providers.contains_key(&sid2));

        // Draining the stale completion drops the staged payload cleanly with zero panic/leak.
        assert!(!app.drain_pending_repo_loads_with_gpu(&gpu));
        assert!(app.wm.windows.is_empty());
        assert!(app.providers.is_empty());
    }

    /// A repo scene resolves every glyph it shows while it loads, and a full glyph atlas hands
    /// out none that are new: a scene opened then would come up blank, and then hold back the
    /// rebuild that would fix it. So opening one rebuilds a full atlas first, due or not.
    #[test]
    fn gpu_a_repo_scene_opened_on_a_full_glyph_atlas_gets_one_with_room() {
        use crate::app::tests::fill_glyph_atlas;

        let gpu = glyph_gpu::gpu::test_device::context();
        let dir = private_dir("repo-on-full-atlas");
        let repo_dir = make_sample_repo(&dir.0, "full-atlas-repo");
        let (mut app, wake_rx) = test_gpu_app_with_wake(&dir.0, &gpu);
        let shared_atlas = Arc::clone(app.shared_atlas.as_ref().expect("the shared atlas"));
        let atlas = || shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
        // A budget a few frames of new mark stacks fill, with room to spare for a small repo.
        atlas().set_max_rows(64);

        // Full, rebuilt, and full again straight away: the next rebuild is not due for a
        // while, so nothing but the scene's opening would bring it now.
        fill_glyph_atlas(&mut app, &gpu, 0);
        assert!(app.sync_text_render_config_with_gpu(&gpu));
        fill_glyph_atlas(&mut app, &gpu, 100_000);
        assert!(!app.sync_text_render_config_with_gpu(&gpu));
        assert!(atlas().is_full());
        let generation = atlas().generation();

        let (_win_id, sid) = app
            .spawn_repo_scene_with_gpu(&gpu, repo_dir, None, STAGE_REPO_WALK_LIMITS, None)
            .expect("spawn loading window");
        // Rebuilt before the load began.
        assert!(
            !atlas().is_full() && atlas().generation() > generation,
            "a repo scene was left to load against a full glyph atlas"
        );
        let slots = atlas().font_atlas().slot_count();
        wake_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the load completed and woke the event loop");
        assert!(app.drain_pending_repo_loads_with_gpu(&gpu));
        let Some(HostProvider::Scene3D(scene3d)) = app.providers.get(&sid) else {
            panic!("expected a ready Scene3D provider");
        };
        assert!(!scene3d.is_loading());
        // The scene's glyphs were made, not refused.
        assert!(
            atlas().font_atlas().slot_count() > slots,
            "the scene resolved no glyph of its own"
        );
        assert!(!atlas().is_full());
    }

    /// A ready repo scene is not laid out again on the frame's thread when the glyph atlas is
    /// replaced. It is loaded again in the background, the window shows what the scene last
    /// drew until that is done, and the new scene looks from where the old one did.
    #[test]
    fn gpu_a_ready_repo_scene_is_loaded_again_in_the_background_when_the_atlas_is_replaced() {
        let gpu = glyph_gpu::gpu::test_device::context();
        let dir = private_dir("repo-reload-background");
        let repo_dir = make_sample_repo(&dir.0, "background-repo");
        let (mut app, wake_rx) = test_gpu_app_with_wake(&dir.0, &gpu);

        // The second load (the first one after the atlas is replaced) stops at its first step
        // until released, so the test can look at the window while it is under way.
        let attempt = Arc::new(AtomicUsize::new(0));
        let entered_pair = mpsc::channel::<()>();
        let entered_tx = Arc::new(Mutex::new(entered_pair.0));
        let release_pair = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_pair.1));
        let stage_hook: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |stage| {
            if stage == "before_walk" && attempt.fetch_add(1, Ordering::AcqRel) == 1 {
                let _ = entered_tx
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .send(());
                let _ = release_rx
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .recv_timeout(Duration::from_secs(60));
            }
        });
        let (win_id, sid) = app
            .spawn_repo_scene_with_gpu(
                &gpu,
                repo_dir,
                None,
                STAGE_REPO_WALK_LIMITS,
                Some(stage_hook),
            )
            .expect("spawn loading window");
        wake_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the first load completed");
        assert!(app.drain_pending_repo_loads_with_gpu(&gpu));
        let pose = ([12.0, 34.0, 56.0], 0.4, -0.2);
        {
            let Some(HostProvider::Scene3D(scene3d)) = app.providers.get_mut(&sid) else {
                panic!("expected a Scene3D provider");
            };
            assert!(!scene3d.is_loading());
            scene3d.set_cam_pose(pose.0, pose.1, pose.2);
            let compositor = app.compositor.as_mut().expect("the compositor");
            assert!(scene3d.render_if_needed(&gpu, compositor, 0.0));
            assert!(!scene3d.shows_its_last_picture());
            // A key that flies the camera goes down, and stays down.
            glyph_port::SurfaceProvider::handle_message(
                scene3d.as_mut(),
                glyph_port::CompositorMessage::Input {
                    surface: sid,
                    event: glyph_port::SurfaceInput::Key {
                        key: "w".to_owned(),
                        code: Some("KeyW".to_owned()),
                        text: Some("w".to_owned()),
                        pressed: true,
                        repeat: false,
                        mods: glyph_port::Modifiers::default(),
                    },
                },
            );
            assert!(scene3d.is_animating());
        }

        // The atlas is replaced (a weight change replaces it as a rebuild does). The call is
        // back while the scene's new load is still at its first step, on its own thread.
        app.live_config.compose.font_weight = 700.0;
        assert!(app.sync_text_render_config_with_gpu(&gpu));
        assert!(
            matches!(app.providers.get(&sid), Some(HostProvider::Scene3D(s)) if s.is_loading()),
            "the scene was laid out again on the frame's thread"
        );
        entered_pair
            .1
            .recv_timeout(Duration::from_secs(60))
            .expect("the scene's new load began on its worker");
        {
            let Some(HostProvider::Scene3D(scene3d)) = app.providers.get(&sid) else {
                panic!("expected a Scene3D provider");
            };
            assert!(
                scene3d.shows_its_last_picture(),
                "the window lost its picture while the scene loads again"
            );
            assert!(scene3d.matches_active_load(2));
        }
        // The window is given another size while its scene loads: the new scene draws at it.
        {
            let Some(HostProvider::Scene3D(scene3d)) = app.providers.get_mut(&sid) else {
                panic!("expected a Scene3D provider");
            };
            assert_ne!(scene3d.rendered_px(), (640, 480));
            glyph_port::SurfaceProvider::handle_message(
                scene3d.as_mut(),
                glyph_port::CompositorMessage::Configure {
                    surface: sid,
                    configure: glyph_wm::WindowConfigure {
                        serial: glyph_wm::ConfigureSerial(77),
                        width: 640.0,
                        height: 480.0,
                        depth: 1.0,
                        flags: glyph_wm::WindowStateFlags::default(),
                    },
                },
            );
        }
        assert_eq!(
            app.wm.windows.get(&win_id).expect("window").title,
            "3D: background-repo",
            "a scene loading again is titled as a new one"
        );
        assert!(
            !app.drain_pending_repo_loads_with_gpu(&gpu),
            "nothing has finished"
        );

        // Replaced once more while that load is under way: the load is dropped for a newer
        // one, and where the camera was is not forgotten.
        app.live_config.compose.font_weight = 520.0;
        assert!(app.sync_text_render_config_with_gpu(&gpu));
        {
            let Some(HostProvider::Scene3D(scene3d)) = app.providers.get(&sid) else {
                panic!("expected a Scene3D provider");
            };
            // What the dropped load may still send is not taken for the newer one's.
            assert!(scene3d.matches_active_load(3) && !scene3d.matches_active_load(2));
        }
        release_pair.0.send(()).expect("release the dropped load");
        wake_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the newest load completed");
        assert!(app.drain_pending_repo_loads_with_gpu(&gpu));
        let Some(HostProvider::Scene3D(scene3d)) = app.providers.get(&sid) else {
            panic!("expected a Scene3D provider");
        };
        assert!(!scene3d.is_loading() && !scene3d.shows_its_last_picture());
        let (eye, yaw, pitch) = scene3d.cam_pose().expect("the new scene's camera");
        assert_eq!(eye, pose.0);
        assert!((yaw - pose.1).abs() < 1e-5 && (pitch - pose.2).abs() < 1e-5);
        assert_eq!(scene3d.rendered_px(), (640, 480));
        assert_eq!(
            app.wm.windows.get(&win_id).expect("window").title,
            "3D: background-repo"
        );
        // The key that was down when the old scene went is not down for the new one: its
        // release, with no scene to give it to, would have been missed. One frame, and the
        // scene is still.
        let Some(HostProvider::Scene3D(scene3d)) = app.providers.get_mut(&sid) else {
            panic!("expected a Scene3D provider");
        };
        let compositor = app.compositor.as_mut().expect("the compositor");
        assert!(scene3d.render_if_needed(&gpu, compositor, 0.1));
        assert!(
            !scene3d.is_animating(),
            "a key held when the scene was dropped is held for ever"
        );
        assert_eq!(scene3d.cam_pose().map(|pose| pose.0), Some(pose.0));
    }

    /// A scene being loaded again whose load fails (its directory is gone) keeps its window,
    /// on the picture it last drew, and is tried again at the next replacement of the atlas.
    /// The window was open, and what set the reload off may be a program's output.
    #[test]
    fn gpu_a_repo_scene_whose_reload_fails_keeps_its_window_and_is_tried_again() {
        let gpu = glyph_gpu::gpu::test_device::context();
        let dir = private_dir("repo-reload-fails");
        let repo_dir = make_sample_repo(&dir.0, "vanishing-repo");
        let (mut app, wake_rx) = test_gpu_app_with_wake(&dir.0, &gpu);
        let (win_id, sid) = app
            .spawn_repo_scene_with_gpu(&gpu, repo_dir.clone(), None, STAGE_REPO_WALK_LIMITS, None)
            .expect("spawn loading window");
        wake_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the first load completed");
        assert!(app.drain_pending_repo_loads_with_gpu(&gpu));
        let pose = ([1.0, 2.0, 3.0], 0.25, -0.1);
        {
            let Some(HostProvider::Scene3D(scene3d)) = app.providers.get_mut(&sid) else {
                panic!("expected a Scene3D provider");
            };
            scene3d.set_cam_pose(pose.0, pose.1, pose.2);
            let compositor = app.compositor.as_mut().expect("the compositor");
            assert!(scene3d.render_if_needed(&gpu, compositor, 0.0));
        }

        // The repository goes away, and the atlas is replaced.
        std::fs::remove_dir_all(&repo_dir).expect("remove the repo");
        app.live_config.compose.font_weight = 700.0;
        assert!(app.sync_text_render_config_with_gpu(&gpu));
        wake_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the reload came back");
        assert!(app.drain_pending_repo_loads_with_gpu(&gpu));
        app.drain_wm_effects();
        assert!(
            app.wm.windows.contains_key(&win_id),
            "the repo window was closed because its background reload failed"
        );
        {
            let Some(HostProvider::Scene3D(scene3d)) = app.providers.get(&sid) else {
                panic!("the scene's provider went with the failed reload");
            };
            assert!(!scene3d.is_loading() && scene3d.shows_its_last_picture());
        }
        assert!(
            app.diagnostics.notice().is_some(),
            "nothing says the scene could not be loaded again"
        );

        // It is back, and the atlas is replaced again: the scene is loaded, and looks from
        // where it did before any of this.
        let _ = make_sample_repo(&dir.0, "vanishing-repo");
        app.live_config.compose.font_weight = 520.0;
        assert!(app.sync_text_render_config_with_gpu(&gpu));
        wake_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the second reload completed");
        assert!(app.drain_pending_repo_loads_with_gpu(&gpu));
        let Some(HostProvider::Scene3D(scene3d)) = app.providers.get(&sid) else {
            panic!("expected a Scene3D provider");
        };
        assert!(!scene3d.is_loading() && !scene3d.shows_its_last_picture());
        let (eye, yaw, pitch) = scene3d.cam_pose().expect("the new scene's camera");
        assert_eq!(eye, pose.0);
        assert!((yaw - pose.1).abs() < 1e-5 && (pitch - pose.2).abs() < 1e-5);
        assert!(app.wm.windows.contains_key(&win_id));
    }

    #[test]
    fn gpu_async_repo_load_restarts_cleanly_on_shared_atlas_reload() {
        let gpu = glyph_gpu::gpu::test_device::context();
        let dir = private_dir("async-repo-reload");
        let repo_dir = make_sample_repo(&dir.0, "reload-repo");
        let (mut app, wake_rx) = test_gpu_app_with_wake(&dir.0, &gpu);

        // Hold ONLY the first load attempt at before_walk; replacement loads proceed immediately.
        let attempt = Arc::new(AtomicUsize::new(0));
        let entered_pair = mpsc::channel::<()>();
        let entered_tx = Arc::new(Mutex::new(entered_pair.0));
        let release_pair = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_pair.1));
        let stage_hook: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |stage| {
            if stage == "before_walk" && attempt.fetch_add(1, Ordering::AcqRel) == 0 {
                let _ = entered_tx
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .send(());
                let _ = release_rx
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .recv_timeout(Duration::from_secs(30));
            }
        });

        let (win_id, sid) = app
            .spawn_repo_scene_with_gpu(
                &gpu,
                repo_dir,
                None,
                STAGE_REPO_WALK_LIMITS,
                Some(stage_hook),
            )
            .expect("spawn loading window");
        entered_pair
            .1
            .recv_timeout(Duration::from_secs(30))
            .expect("first worker paused at before_walk");

        // Trigger a live font_weight reload while the window is still loading.
        app.live_config.compose.font_weight = 700.0;
        assert!(app.sync_text_render_config_with_gpu(&gpu));

        // Release the superseded first worker; the replacement load completes and wakes Stage.
        release_pair.0.send(()).expect("release stale worker");
        wake_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("replacement load must wake event loop");

        assert!(app.drain_pending_repo_loads_with_gpu(&gpu));
        assert_eq!(
            app.wm.windows.get(&win_id).expect("window").title,
            "3D: reload-repo"
        );
        let Some(HostProvider::Scene3D(scene3d)) = app.providers.get(&sid) else {
            panic!("expected ready Scene3D provider");
        };
        assert!(!scene3d.is_loading());
    }
}
