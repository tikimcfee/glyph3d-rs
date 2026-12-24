//! Terminals and repo scenes: [`StageTerminals`] state, directory reconciliation (`sync`),
//! local/remote terminal spawning (`spawn`), Fleet Spawn Modal (`fleet_modal`), dock
//! Machine -> Group -> Terminal tree (`dock_tree`), two-step kill/stop (`kill`), async 3D repo
//! loading (`repo`), and pure badge / palette-jump / CWD helpers.

mod dock_tree;
mod fleet_modal;
mod kill;
mod repo;
mod spawn;
mod sync;
#[cfg(test)]
mod tests_dock;
#[cfg(test)]
mod tests_lifecycle;
#[cfg(test)]
mod tests_repo_gpu;

use super::*;
use crate::terminal_plan::BootPending;
use term_session::{HubOptions, NsState, Target};

#[cfg(test)]
pub(super) use self::dock_tree::group_entries;
#[cfg(test)]
pub(super) use self::repo::repo_error_notice_label;

/// The notice a failed terminal spawn or attach shows; the local group coming back clears it.
const TERM_ERR: &str = "TERM ERR";

/// Private directory-reconciliation bookkeeping owned by [`StageTerminals`]: last directory
/// snapshot, per-group liveness versions, retry timestamps, held groups, and in-flight kills.
#[derive(Default)]
struct DirectorySyncState {
    /// Kills termd has not answered, by the window that says it is closing.
    kills: HashMap<Ticket, SurfaceId>,
    /// The snapshot version each waiting window last asked to attach at.
    tried: HashMap<SurfaceId, u64>,
    snapshot: Arc<Snapshot>,
    /// The snapshot version at which each group last went live.
    live_since: HashMap<Target, u64>,
    /// Groups a window of this Stage holds a terminal in: the directory keeps them until let go.
    held: HashSet<Target>,
}

/// Stage's side of its terminals: the directory that owns every termd connection, the local
/// namespace, ids and spawn options, and the requests in flight.
pub(super) struct StageTerminals {
    pub(super) dir: TerminalDirectory,
    pub(super) local: Target,
    pub(super) spawner: TerminalSpawner,
    /// Spawns and attaches in flight, by the window that asked.
    pub(super) requests: HashMap<Ticket, SurfaceId>,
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
    /// The boot decision, until the local namespace first answers.
    pub(super) boot: Option<BootPending>,
    /// Local ids in the last live list, or kept by the state file (`None`: neither yet).
    pub(super) known_local: Option<HashSet<String>>,
    /// Local ids this Stage spawned that termd has not listed yet: never "new from outside".
    pub(super) asked: HashSet<String>,
    /// Windows opened without focus and not focused since: marked `new` in the dock.
    pub(super) unseen: HashSet<SurfaceId>,
    /// Whether the user last left each group folded, by [`group_key`]; the state file keeps it.
    /// A group never touched is open when it is the start group, folded otherwise.
    pub(super) folds: BTreeMap<String, bool>,
    /// One Stage per namespace: held for the process's life, released by the kernel on exit.
    pub(super) instance_lock: Option<local_sock::SocketLock>,
    /// Private directory snapshot, retry, hold, and kill-ack tracking.
    sync: DirectorySyncState,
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
            labels: HashMap::new(),
            pending_spawn_labels: HashMap::new(),
            pending_agent_spawns: HashSet::new(),
            failed_agent_spawns: HashSet::new(),
            boot: None,
            known_local: None,
            asked: HashSet::new(),
            folds: BTreeMap::new(),
            unseen: HashSet::new(),
            instance_lock: None,
            sync: DirectorySyncState::default(),
        }
    }

    /// The target behind a dock group key ([`group_key`]).
    pub(super) fn group_target(&self, key: &str) -> Option<Target> {
        std::iter::once(&self.local)
            .chain(self.sync.snapshot.namespaces.keys())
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
        &self.sync.snapshot
    }

    #[cfg(test)]
    pub(super) fn set_snapshot_for_test(&mut self, snapshot: Snapshot) {
        self.sync.snapshot = Arc::new(snapshot);
    }

    /// The live terminals of `target`, empty unless it is live.
    pub(super) fn terminals_of(&self, target: &Target) -> &[TermInfo] {
        match self.sync.snapshot.namespaces.get(target) {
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

/// Persistence key in [`super::StageStateFile::pane_font_sizes`] for one terminal (`term:<group>/<id>`).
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

/// Same as `local_terminal_badge`, using an already-acquired [`crate::fleet_bridge::FleetView`]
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
