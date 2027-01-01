//! Terminals and repo scenes: [`StageTerminals`] state, directory reconciliation (`sync`),
//! local/remote terminal spawning (`spawn`), Fleet Spawn Modal (`fleet_modal`), dock
//! Machine -> Group -> Terminal tree (`dock_tree`), two-step kill/stop (`kill`), async 3D repo
//! loading (`repo`), and pure badge / palette-jump / CWD helpers.

pub(super) mod agent_chat;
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

    /// Hash dock-relevant local UI state (`unseen`) with zero heap allocations for
    /// `DockCacheKey` invalidation.
    pub(super) fn hash_dock_state<H: std::hash::Hasher>(&self, state: &mut H) {
        use std::hash::Hash;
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

struct RawPaletteJump {
    rank_bucket: u8,
    sort_key: String,
    cmd: PaletteCommand,
    search_blob: String,
    live_kind: LiveTargetKind,
    primary_disambig: String,
    unique_disambig: String,
}

fn finalize_palette_jumps(mut entries: Vec<RawPaletteJump>) -> Vec<PaletteDynamicEntry> {
    // Disambiguate colliding labels (e.g. two shells in the same folder or two detached shells)
    // so every row is uniquely identifiable and maps back unambiguously from Recent/MRU.
    let mut label_counts: HashMap<String, usize> = HashMap::new();
    let mut label_primary_counts: HashMap<(String, String), usize> = HashMap::new();
    for entry in &entries {
        *label_counts.entry(entry.cmd.label.clone()).or_insert(0) += 1;
        *label_primary_counts
            .entry((entry.cmd.label.clone(), entry.primary_disambig.clone()))
            .or_insert(0) += 1;
    }
    for entry in &mut entries {
        if label_counts.get(&entry.cmd.label).copied().unwrap_or(0) > 1 {
            let suffix = if label_primary_counts
                .get(&(entry.cmd.label.clone(), entry.primary_disambig.clone()))
                .copied()
                .unwrap_or(0)
                > 1
            {
                &entry.unique_disambig
            } else {
                &entry.primary_disambig
            };
            entry.cmd.label.push_str(&format!(" · #{suffix}"));
            entry.sort_key = entry.cmd.label.to_ascii_lowercase();
        }
    }
    entries.sort_by(|a, b| {
        a.rank_bucket
            .cmp(&b.rank_bucket)
            .then_with(|| a.sort_key.cmp(&b.sort_key))
    });
    entries
        .into_iter()
        .map(|entry| PaletteDynamicEntry {
            command: entry.cmd,
            search_blob: Some(entry.search_blob),
            live_kind: entry.live_kind,
        })
        .collect()
}

/// Sanitize a pane/window/workspace title for single-line palette display and Recent persistence,
/// stripping ASCII/Unicode control characters and bidi override/isolate code points and collapsing
/// whitespace.
fn clean_pane_title(raw: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_ws = true;
    for ch in raw.chars() {
        if ch.is_control()
            || matches!(
                ch,
                '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            )
        {
            if matches!(ch, '\n' | '\r' | '\t') && !last_ws {
                out.push(' ');
                last_ws = true;
            }
            continue;
        }
        if ch.is_whitespace() {
            if !last_ws {
                out.push(' ');
                last_ws = true;
            }
        } else {
            out.push(ch);
            last_ws = false;
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Build palette jump commands (with secondary search blobs) for EVERY open Stage window/pane
/// across all outputs and workspaces — including local/remote terminals, matched local fleet
/// agents, Agent Chat Z-stack layers, 3D repo scenes, nested Wayland apps, remote desktop/media
/// streams, inactive tabs, and floating windows.
pub(super) fn collect_open_pane_palette_jumps(
    wm: &WmState,
    providers: &HashMap<SurfaceId, HostProvider>,
    local_agents: &[crate::fleet_bridge::FleetAgent],
    active_output: Option<OutputId>,
    home: Option<&str>,
) -> Vec<PaletteDynamicEntry> {
    let mut output_ids: Vec<OutputId> = wm.outputs.keys().copied().collect();
    output_ids.sort_by_key(|&id| (Some(id) != active_output, id.0));
    let multi_output = output_ids.len() > 1;

    let mut seen_windows: HashSet<WindowId> = HashSet::new();
    let mut seen_local_agents: HashSet<(String, String)> = HashSet::new();
    let mut raw_entries: Vec<RawPaletteJump> = Vec::new();

    for out_id in output_ids {
        let Some(out) = wm.outputs.get(&out_id) else {
            continue;
        };
        let multi_ws = out.workspaces.len() > 1;
        let out_name_clean = clean_pane_title(&out.name, "");
        let other_output = multi_output && Some(out_id) != active_output;

        for &ws_id in &out.workspaces {
            let Some(ws) = wm.workspaces.get(&ws_id) else {
                continue;
            };
            let on_active_ws = Some(out_id) == active_output && ws_id == out.active_workspace;
            let ws_name_clean = clean_pane_title(&ws.name, "");
            let mut ws_windows: Vec<(WindowId, bool)> = Vec::new();
            ws.layout
                .for_each_window(&mut |wid| ws_windows.push((wid, false)));
            for &wid in &ws.floating {
                ws_windows.push((wid, true));
            }

            for (wid, floating) in ws_windows {
                if !seen_windows.insert(wid) {
                    continue;
                }
                let Some(win) = wm.windows.get(&wid) else {
                    continue;
                };
                let provider = providers.get(&win.surface);
                let ws_suffix = if other_output {
                    match (out_name_clean.is_empty(), ws_name_clean.is_empty()) {
                        (false, false) => format!(" · {out_name_clean}/{ws_name_clean}"),
                        (false, true) => format!(" · {out_name_clean}"),
                        (true, false) => format!(" · {ws_name_clean}"),
                        (true, true) => String::new(),
                    }
                } else if multi_ws && !on_active_ws && !ws_name_clean.is_empty() {
                    format!(" · {ws_name_clean}")
                } else {
                    String::new()
                };

                let mut blob_parts: Vec<String> = Vec::new();
                blob_parts.push(win.title.clone());
                if !win.app_id.is_empty() {
                    blob_parts.push(win.app_id.clone());
                }
                if !ws_name_clean.is_empty() {
                    blob_parts.push(ws_name_clean.clone());
                }
                if multi_output && !out_name_clean.is_empty() {
                    blob_parts.push(out_name_clean.clone());
                }
                let is_z_back =
                    !floating && wm.z_stack_front_of(wid).is_some_and(|front| front != wid);
                let is_inactive_tab = !floating && wm.is_inactive_tab(wid);
                let live_kind = if is_z_back || is_inactive_tab {
                    LiveTargetKind::OpenBack
                } else {
                    LiveTargetKind::OpenFront
                };
                if floating {
                    blob_parts.push("float floating".to_owned());
                }
                if is_z_back {
                    blob_parts.push("zstack stacked back".to_owned());
                }
                if is_inactive_tab {
                    blob_parts.push("tab inactive".to_owned());
                }

                let (rank_bucket, label, shortcut, disambig) = match provider {
                    Some(HostProvider::Terminal(term)) => {
                        let group = group_key(term.target());
                        let termd_id = term.termd_id().unwrap_or("");
                        if !termd_id.is_empty() {
                            blob_parts.push(termd_id.to_owned());
                        }
                        if !group.is_empty() {
                            blob_parts.push(group.clone());
                        }
                        let pwd = term.pwd().unwrap_or("");
                        if !pwd.is_empty() {
                            blob_parts.push(pwd.to_owned());
                        }
                        let disambig = if !termd_id.is_empty() {
                            termd_id.to_owned()
                        } else {
                            wid.0.to_string()
                        };

                        if !term.is_remote() {
                            if let Some(agent) =
                                match_terminal_to_agent(local_agents, term.termd_id(), &win.title)
                                    .filter(|agent| {
                                        seen_local_agents
                                            .insert((agent.host.clone(), agent.name.clone()))
                                    })
                            {
                                let (pill, _) = status_pill(&agent.status);
                                // Keep the full sanitized agent name (unlike titlebar pills which
                                // cap at 24 chars) so long names like `macos-windowing-shenanigans-plan`
                                // remain both readable and directly fuzzy-searchable in the palette.
                                let safe_name = clean_pane_title(&agent.name, "agent");
                                blob_parts.push(agent.name.clone());
                                blob_parts.push(format!("{:?}", agent.status));
                                blob_parts.push(pill.to_owned());
                                blob_parts.push("agent terminal pane jump".to_owned());
                                let lbl = format!("Agent: {safe_name} [{pill}]{ws_suffix}");
                                (0u8, lbl, "jump".to_owned(), disambig)
                            } else {
                                let title = clean_pane_title(&win.title, "terminal");
                                let short_cwd = shorten_cwd_for_dock(pwd, home);
                                let cwd_part = if !short_cwd.is_empty()
                                    && !title.contains(short_cwd.as_str())
                                {
                                    format!(" · {short_cwd}")
                                } else {
                                    String::new()
                                };
                                blob_parts.push("terminal shell pane jump".to_owned());
                                (
                                    1u8,
                                    format!("Terminal: {title}{cwd_part}{ws_suffix}"),
                                    "term".to_owned(),
                                    disambig,
                                )
                            }
                        } else {
                            let title = clean_pane_title(&win.title, "remote");
                            let group_part = if !group.is_empty() && !title.contains(group.as_str())
                            {
                                format!(" ({group})")
                            } else {
                                String::new()
                            };
                            blob_parts.push("remote terminal shell pane jump".to_owned());
                            (
                                1u8,
                                format!("Terminal: {title}{group_part}{ws_suffix}"),
                                "remote".to_owned(),
                                disambig,
                            )
                        }
                    }
                    Some(HostProvider::AgentChat(chat)) => {
                        let binding = chat.binding();
                        blob_parts.push(binding.agent_name.clone());
                        blob_parts.push(binding.harness.clone());
                        if let Some(h) = &binding.host {
                            blob_parts.push(h.clone());
                        }
                        blob_parts.push("chat agent transcript zstack pane jump".to_owned());
                        let stripped = win
                            .title
                            .trim()
                            .strip_prefix("Chat:")
                            .map(str::trim)
                            .unwrap_or_else(|| win.title.trim());
                        let title = clean_pane_title(stripped, &binding.agent_name);
                        (
                            2u8,
                            format!("Chat: {title}{ws_suffix}"),
                            "chat".to_owned(),
                            wid.0.to_string(),
                        )
                    }
                    Some(HostProvider::Scene3D(scene)) => {
                        let dir = scene.repo_dir().display().to_string();
                        if !dir.is_empty() {
                            blob_parts.push(dir);
                        }
                        blob_parts.push("repo scene 3d pane jump".to_owned());
                        let title = clean_pane_title(&win.title, "3D Repo");
                        (
                            3u8,
                            format!("Repo: {title}{ws_suffix}"),
                            "repo".to_owned(),
                            wid.0.to_string(),
                        )
                    }
                    Some(HostProvider::Wayland(_)) => {
                        blob_parts.push("window app wayland pane jump".to_owned());
                        let fallback = if win.app_id.is_empty() {
                            "window"
                        } else {
                            win.app_id.as_str()
                        };
                        let title = clean_pane_title(&win.title, fallback);
                        (
                            3u8,
                            format!("Window: {title}{ws_suffix}"),
                            "jump".to_owned(),
                            wid.0.to_string(),
                        )
                    }
                    Some(HostProvider::RemoteMedia(m)) => {
                        let is_desk = m.app_id() == "glyph.desk";
                        blob_parts.push("desk media stream remote pane jump".to_owned());
                        let title = clean_pane_title(&win.title, "stream");
                        let (prefix, tag) = if is_desk {
                            ("Desk", "desk")
                        } else {
                            ("Stream", "stream")
                        };
                        (
                            3u8,
                            format!("{prefix}: {title}{ws_suffix}"),
                            tag.to_owned(),
                            wid.0.to_string(),
                        )
                    }
                    Some(HostProvider::RemoteStream(_)) => {
                        blob_parts.push("stream remote pane jump".to_owned());
                        let title = clean_pane_title(&win.title, "stream");
                        (
                            3u8,
                            format!("Stream: {title}{ws_suffix}"),
                            "stream".to_owned(),
                            wid.0.to_string(),
                        )
                    }
                    Some(HostProvider::ExternalRing(_)) | None => {
                        blob_parts.push("pane window ring jump".to_owned());
                        let fallback = if win.app_id.is_empty() {
                            "pane"
                        } else {
                            win.app_id.as_str()
                        };
                        let title = clean_pane_title(&win.title, fallback);
                        (
                            3u8,
                            format!("Pane: {title}{ws_suffix}"),
                            "jump".to_owned(),
                            wid.0.to_string(),
                        )
                    }
                };

                let sort_key = label.to_ascii_lowercase();
                let search_blob = blob_parts.join(" ").to_lowercase();
                raw_entries.push(RawPaletteJump {
                    rank_bucket,
                    sort_key,
                    cmd: PaletteCommand {
                        label,
                        shortcut,
                        command: HostKeyCommand::Wm(WmAction::FocusWindow(wid)),
                    },
                    search_blob,
                    live_kind,
                    primary_disambig: disambig,
                    unique_disambig: format!("w{}", wid.0),
                });
            }
        }
    }

    finalize_palette_jumps(raw_entries)
}

/// Build palette attach commands for live detached (`g3d-termd`) terminals that are NOT currently
/// mounted as open Stage windows.
pub(super) fn collect_hidden_terminal_palette_jumps<F>(
    snapshot: &term_session::Snapshot,
    mut is_open: F,
    local_agents: &[crate::fleet_bridge::FleetAgent],
    home: Option<&str>,
) -> Vec<PaletteDynamicEntry>
where
    F: FnMut(&term_session::Target, &str) -> bool,
{
    let mut seen_local_agents: HashSet<(String, String)> = HashSet::new();
    let mut entries: Vec<RawPaletteJump> = Vec::new();
    for (target, state) in &snapshot.namespaces {
        let term_session::NsState::Live(terms) = state else {
            continue;
        };
        let group = group_key(target);
        let is_local = matches!(
            target,
            term_session::Target::Namespace(_) | term_session::Target::NamespaceIn { .. }
        );
        for info in terms {
            if is_open(target, &info.id) {
                continue;
            }
            let key = format!("{group}/{}", info.id);
            let raw_title = if !info.label.trim().is_empty() {
                info.label.trim()
            } else if !info.title.trim().is_empty() {
                info.title.trim()
            } else {
                info.id.as_str()
            };
            let title = clean_pane_title(raw_title, &info.id);
            let short_cwd = shorten_cwd_for_dock(&info.cwd, home);
            let mut blob_parts = vec![
                title.clone(),
                info.id.clone(),
                group.clone(),
                "hidden detached attach terminal".to_owned(),
            ];
            if !info.cwd.is_empty() {
                blob_parts.push(info.cwd.clone());
            }

            let (bucket, label) = if is_local {
                if let Some(agent) =
                    match_terminal_to_agent(local_agents, Some(info.id.as_str()), raw_title).filter(
                        |agent| seen_local_agents.insert((agent.host.clone(), agent.name.clone())),
                    )
                {
                    let (pill, _) = status_pill(&agent.status);
                    let safe_name = clean_pane_title(&agent.name, "agent");
                    blob_parts.push(agent.name.clone());
                    blob_parts.push(format!("{:?}", agent.status));
                    blob_parts.push(pill.to_owned());
                    blob_parts.push("agent".to_owned());
                    (0u8, format!("Agent: {safe_name} [{pill}] (hidden)"))
                } else {
                    let cwd_part = if !short_cwd.is_empty() && !title.contains(short_cwd.as_str()) {
                        format!(" · {short_cwd}")
                    } else {
                        String::new()
                    };
                    (1u8, format!("Terminal: {title}{cwd_part} (hidden)"))
                }
            } else {
                (1u8, format!("Terminal: {title} ({group}, hidden)"))
            };

            let sort_key = label.to_ascii_lowercase();
            let search_blob = blob_parts.join(" ").to_lowercase();
            entries.push(RawPaletteJump {
                rank_bucket: bucket,
                sort_key,
                cmd: PaletteCommand {
                    label,
                    shortcut: "attach".to_owned(),
                    command: HostKeyCommand::AttachHiddenTerminal(key.clone()),
                },
                search_blob,
                live_kind: LiveTargetKind::HiddenAttach,
                primary_disambig: info.id.clone(),
                unique_disambig: key,
            });
        }
    }
    finalize_palette_jumps(entries)
}

/// Build palette switch commands for workspaces on `active_output` (`#workspaces` scope).
pub(super) fn collect_workspace_palette_jumps(
    wm: &WmState,
    active_output: Option<OutputId>,
) -> Vec<PaletteDynamicEntry> {
    let Some(out_id) = active_output.or_else(|| wm.outputs.keys().next().copied()) else {
        return Vec::new();
    };
    let Some(out) = wm.outputs.get(&out_id) else {
        return Vec::new();
    };
    let mut entries = Vec::with_capacity(out.workspaces.len());
    for &ws_id in &out.workspaces {
        let Some(ws) = wm.workspaces.get(&ws_id) else {
            continue;
        };
        let mut count = 0usize;
        ws.layout.for_each_window(&mut |_| count += 1);
        count += ws.floating.len();
        let active = ws_id == out.active_workspace;
        // Skip empty unnamed trailing grid-slot workspaces (2D world-space empty slots) so
        // `#workspaces` lists only active, occupied, or user-named workspaces.
        if count == 0 && !active && !ws.named {
            continue;
        }
        let count_desc = match count {
            0 => "empty".to_owned(),
            1 => "1 pane".to_owned(),
            n => format!("{n} panes"),
        };
        let ws_name = clean_pane_title(&ws.name, "workspace");
        let label = format!("Workspace: {ws_name} ({count_desc})");
        let blob = format!("{ws_name} workspace switch jump {count_desc}").to_lowercase();
        entries.push(PaletteDynamicEntry::with_blob(
            PaletteCommand {
                label,
                shortcut: if active {
                    "active".to_owned()
                } else {
                    "ws".to_owned()
                },
                command: HostKeyCommand::Wm(WmAction::SwitchWorkspace(ws_id)),
            },
            Some(blob),
        ));
    }
    entries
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
