//! Pure projection from `agent-manager-core`'s shared [`View`] / [`AgentRow`] / [`SessionRow`]
//! onto the wall's fleet snapshot, host-ordered groups, and Agent View session list shapes.
//!
//! Replaces the retired `agent export --json --follow --all` subprocess follower: the wall now
//! drives `agent_manager_core::Model` + `agent_manager_core::Follower` (`agent -q events
//! --all-hosts --json --all-kinds` plus sliced `agent manage view --json --only ...`) and projects
//! the shared model here without changing `wall_core::bus::AgentRecord` or the relationship graph.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};

use agent_manage::{AgentRow, MessageLine, SessionRow, View};

use crate::cli::{parse_rfc3339_ms, parse_rfc3339_nanos};
use crate::events::{ParentSession, SessionInfo, Workgroup};

/// One message one agent sent another (re-exported from [`agent_manage::MessageLine`]).
pub type FleetMessage = MessageLine;

/// Which hosts to include in the projected fleet snapshot and message stream
/// (from `launch_config.toml`'s `agent_hosts` setting).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum HostFilter {
    /// Follow every host reported by the bus (default, matching `agent_hosts = "all"` or unset).
    #[default]
    All,
    /// Keep only this machine's local host (`agent_hosts = ""`).
    LocalOnly,
    /// Keep this machine's local host plus the named remote hosts (`"host-a,host-b"`).
    Only(Vec<String>),
}

impl HostFilter {
    /// Parse `launch_config.toml`'s `agent_hosts` setting (`None` or `"all"` -> [`Self::All`],
    /// `Some("")` -> [`Self::LocalOnly`], comma-separated list -> [`Self::Only`]).
    pub fn parse(spec: Option<&str>) -> Self {
        let Some(raw) = spec else {
            return Self::All;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Self::LocalOnly;
        }
        if trimmed.eq_ignore_ascii_case("all") {
            return Self::All;
        }
        let hosts: Vec<String> = trimmed
            .split(',')
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        if hosts.is_empty() {
            Self::LocalOnly
        } else {
            Self::Only(hosts)
        }
    }

    /// Whether `host` passes this filter when the local machine is `local_host`.
    pub fn includes(&self, host: &str, local_host: &str) -> bool {
        match self {
            Self::All => true,
            Self::LocalOnly => host.is_empty() || (!local_host.is_empty() && host == local_host),
            Self::Only(hosts) => {
                host.is_empty()
                    || (!local_host.is_empty() && host == local_host)
                    || hosts.iter().any(|h| h == host)
            }
        }
    }

    /// Resolve the explicit host list for `agent manage view --hosts`, `agent events --hosts`,
    /// and `agent_manager_core::Model::set_hosts`.
    ///
    /// - [`Self::All`] returns `Some(vec![])` (unfiltered: omit `--hosts`, follow `--all-hosts`).
    /// - [`Self::LocalOnly`] returns `Some(vec![local_host])` once `local_host` is known, or
    ///   `None` beforehand so the caller can discover `local_host` via `manage view --local`
    ///   without contacting any remote peer.
    /// - [`Self::Only`] prepends `local_host` (deduplicated) to match `agent_hosts` semantics
    ///   (this host plus the listed peers), returning `None` until `local_host` is known so local
    ///   agents are never excluded.
    pub fn resolve_cli_hosts(&self, local_host: Option<&str>) -> Option<Vec<String>> {
        match self {
            Self::All => Some(Vec::new()),
            Self::LocalOnly => local_host
                .map(str::trim)
                .filter(|h| !h.is_empty())
                .map(|h| vec![h.to_string()]),
            Self::Only(hosts) => {
                let lh = local_host.map(str::trim).filter(|h| !h.is_empty())?;
                let mut out = vec![lh.to_string()];
                for h in hosts {
                    if !out.iter().any(|existing| existing == h) {
                        out.push(h.clone());
                    }
                }
                Some(out)
            }
        }
    }

    /// Fallback host list used only if a local-host probe succeeded without reporting a non-empty
    /// local host name.
    pub fn fallback_cli_hosts(&self) -> Vec<String> {
        match self {
            Self::All | Self::LocalOnly => Vec::new(),
            Self::Only(hosts) => hosts.clone(),
        }
    }
}

fn default_true() -> bool {
    true
}

fn is_true(v: &bool) -> bool {
    *v
}

/// Unreachable host record carried on [`FleetSnapshot`] from `agent-manager-core`'s
/// `HostView { reachable: false, error }`.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetHostError {
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One agent entry in a [`FleetSnapshot`], matching `wall_core::bus::AgentRecord` field-for-field
/// and in camelCase JSON.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetAgent {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub parent: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub data_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub created_at: String,
    /// When `agent cleanup` removed this agent (non-empty ONLY for real departed records from a
    /// `--departed` read; always empty on live agents and on `agent-manager-core`'s in-place
    /// `live = false` flip).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ended_at: String,
    #[serde(default)]
    pub live: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attached: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_input: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_mtime: Option<u64>,
    /// Whether this agent's host answered (`HostView.reachable`); defaults to `true`.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub host_reachable: bool,
    /// Host-level reachability error from `HostView.error`, when unreachable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_error: Option<String>,
}

impl Default for FleetAgent {
    fn default() -> Self {
        Self {
            name: String::new(),
            host: None,
            parent: String::new(),
            backend: String::new(),
            model: None,
            session: String::new(),
            namespace: None,
            data_dir: String::new(),
            cwd: None,
            created_at: String::new(),
            ended_at: String::new(),
            live: false,
            attached: None,
            status: None,
            end_reason: None,
            event: None,
            detail: None,
            tool: None,
            tool_input: None,
            status_at: None,
            session_id: None,
            transcript: None,
            harness: None,
            transcript_size: None,
            transcript_mtime: None,
            host_reachable: true,
            host_error: None,
        }
    }
}

impl FleetAgent {
    /// Whether `agent attach` can attach to this agent (`WallBus.busAttachable`).
    ///
    /// An omitted `attached` (`None`, when a remote host could not report it) is treated as
    /// attachable; only an explicit `Some(false)` refuses.
    pub fn attachable(&self) -> bool {
        self.attached != Some(false)
    }

    /// Whether this agent has a confirmed live local `termd` session (`attached == Some(true)`).
    pub fn has_session(&self) -> bool {
        self.attached == Some(true)
    }

    /// Format the `agent attach` target (`name` or `name@host`, `WallBus.busTarget`).
    pub fn target(&self) -> String {
        match self.host.as_deref().filter(|h| !h.is_empty()) {
            Some(host) => format!("{}@{host}", self.name),
            None => self.name.clone(),
        }
    }

    /// Effective status word: `"offline"` when this agent's host is unreachable, else `self.status`.
    pub fn effective_status(&self) -> Option<&str> {
        if !self.host_reachable {
            Some("offline")
        } else {
            self.status.as_deref()
        }
    }

    /// Display priority rank for sorting within a host (`WallBus.BUS_STATUSES`).
    pub fn status_rank(&self) -> u8 {
        match self.effective_status() {
            Some("waiting") => 0,
            Some("error") => 1,
            Some("processing") => 2,
            Some("idle") => 3,
            Some("ended") => 5,
            _ => 4,
        }
    }
}

/// Live agent entry inside a [`FleetHostGroup`], carrying precomputed `target` and `attachable`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FleetHostAgent {
    pub agent: FleetAgent,
    pub target: String,
    pub attachable: bool,
}

impl std::ops::Deref for FleetHostAgent {
    type Target = FleetAgent;

    fn deref(&self) -> &Self::Target {
        &self.agent
    }
}

/// One host's sorted live agents (`WallBus.busHosts`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FleetHostGroup {
    pub host: String,
    pub reachable: bool,
    pub error: Option<String>,
    pub agents: Vec<FleetHostAgent>,
}

/// Per-host reachability and error summary inside a [`FleetSnapshot`] (present even when the host
/// currently has zero agents).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FleetHostStatus {
    pub host: String,
    #[serde(default = "default_true")]
    pub reachable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Published fleet snapshot projected from [`agent_manage::View`] (matching
/// `wall_core::bus::AgentsSnapshot`).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FleetSnapshot {
    #[serde(default)]
    pub gen: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default)]
    pub dirs: Vec<String>,
    #[serde(default)]
    pub agents: Vec<FleetAgent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<FleetHostStatus>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unreachable_hosts: Vec<FleetHostError>,
}

fn locale_like_cmp(a: &str, b: &str) -> Ordering {
    for (ca, cb) in a.chars().zip(b.chars()) {
        let la = ca.to_ascii_lowercase();
        let lb = cb.to_ascii_lowercase();
        match la.cmp(&lb) {
            Ordering::Equal => match ca.cmp(&cb) {
                Ordering::Equal => continue,
                other => return other.reverse(),
            },
            other => return other,
        }
    }
    a.chars().count().cmp(&b.chars().count())
}

impl FleetSnapshot {
    /// Group live agents by host in `wall_core::bus::bus_hosts` order:
    /// this machine's host (`""` or `self.host`) first, then remote hosts alphabetically; within
    /// each host, `waiting` first (`status_rank`), then by name.
    pub fn by_host(&self) -> Vec<FleetHostGroup> {
        let mut by_host: BTreeMap<String, Vec<FleetHostAgent>> = BTreeMap::new();
        let mut host_order: Vec<String> = Vec::new();

        for a in &self.agents {
            if !a.live || a.name.is_empty() {
                continue;
            }
            let host = a.host.clone().unwrap_or_default();
            if !by_host.contains_key(&host) {
                host_order.push(host.clone());
            }
            by_host.entry(host).or_default().push(FleetHostAgent {
                target: a.target(),
                attachable: a.attachable(),
                agent: a.clone(),
            });
        }

        for list in by_host.values_mut() {
            list.sort_by(|x, y| {
                x.status_rank()
                    .cmp(&y.status_rank())
                    .then_with(|| locale_like_cmp(&x.name, &y.name))
            });
        }

        let local_host = self.host.as_deref().unwrap_or("");
        let here = |h: &str| -> u8 {
            if h.is_empty() || (!local_host.is_empty() && h == local_host) {
                0
            } else {
                1
            }
        };
        host_order.sort_by(|x, y| here(x).cmp(&here(y)).then_with(|| locale_like_cmp(x, y)));

        host_order
            .into_iter()
            .filter_map(|host| {
                by_host.remove(&host).map(|agents| {
                    let host_err = self.unreachable_hosts.iter().find(|u| u.host == host);
                    let reachable =
                        host_err.is_none() && agents.iter().all(|a| a.agent.host_reachable);
                    let error = host_err
                        .and_then(|u| u.error.clone())
                        .or_else(|| agents.iter().find_map(|a| a.agent.host_error.clone()));
                    FleetHostGroup {
                        host,
                        reachable,
                        error,
                        agents,
                    }
                })
            })
            .collect()
    }

    /// Look up an agent on THIS machine by bare `name`, never matching a remote namesake.
    pub fn local_agent(&self, name: &str) -> Option<&FleetAgent> {
        let local_host = self.host.as_deref().unwrap_or("");
        self.agents
            .iter()
            .find(|a| a.name == name && a.host.as_deref().unwrap_or("") == local_host)
    }

    /// Find a live agent by `name` or `name@host` (`WallBus.find`).
    pub fn find(&self, target: &str) -> Option<FleetHostAgent> {
        let hosts = self.by_host();
        for h in &hosts {
            for a in &h.agents {
                if a.target == target {
                    return Some(a.clone());
                }
            }
        }
        if !target.is_empty() && !target.contains('@') {
            if let Some(local_host) = self.host.as_deref().filter(|h| !h.is_empty()) {
                for h in hosts {
                    if h.host != local_host {
                        continue;
                    }
                    for a in h.agents {
                        if a.name == target {
                            return Some(a);
                        }
                    }
                }
            }
        }
        None
    }
}

fn opt_non_empty(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_string())
}

fn created_sort_key(s: &str) -> i128 {
    parse_rfc3339_nanos(s).unwrap_or(i128::MIN)
}

fn file_basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Name of the local host represented by `view` (using `View::host`, falling back to
/// `agent_manager_core::local_index(view)`).
pub fn local_host_of(view: &View) -> &str {
    if !view.host.is_empty() {
        return view.host.as_str();
    }
    view.hosts
        .get(agent_manager_core::local_index(view))
        .map_or("", |h| h.host.as_str())
}

/// Map one `agent_manage::AgentRow` on `host` into a [`FleetAgent`].
pub fn agent_row_to_fleet_agent(
    a: &AgentRow,
    host: &str,
    snap_host: &str,
    data_dir: &str,
    session_model: Option<&str>,
    host_reachable: bool,
    host_error: Option<&str>,
) -> FleetAgent {
    let mut status = a.status.clone();
    let mut end_reason = a.end_reason.clone();
    if !a.live && status.is_empty() {
        status = "ended".to_string();
        if end_reason.is_empty() {
            end_reason = "closed".to_string();
        }
    }
    let is_local = host.is_empty() || (!snap_host.is_empty() && host == snap_host);
    if a.live && is_local && a.attached == Some(false) && status != "ended" {
        status = "ended".to_string();
        end_reason = "gone".to_string();
    }

    let mut ns = a.namespace.clone();
    if ns.is_empty() && is_local {
        ns = "agents".to_string();
    }

    let mut sid = a.session_id.clone();
    if sid.is_empty() && a.harness == "claude" && !a.transcript.is_empty() {
        if let Some(stem) = file_basename(&a.transcript).strip_suffix(".jsonl") {
            if !stem.is_empty() {
                sid = stem.to_string();
            }
        }
    }

    let model = opt_non_empty(&a.model)
        .or_else(|| session_model.filter(|m| !m.is_empty()).map(str::to_owned));
    let status_at = opt_non_empty(&a.status_at).or_else(|| opt_non_empty(&a.since));
    let transcript_size = u64::try_from(a.transcript_size).ok().filter(|&n| n > 0);
    let transcript_mtime = if a.transcript_mtime.is_empty() {
        None
    } else {
        parse_rfc3339_ms(&a.transcript_mtime)
    };

    FleetAgent {
        name: a.name.clone(),
        host: opt_non_empty(host),
        parent: a.parent.clone(),
        backend: a.backend.clone(),
        model,
        session: a.session.clone(),
        namespace: opt_non_empty(&ns),
        data_dir: data_dir.to_string(),
        cwd: opt_non_empty(&a.cwd),
        created_at: a.created_at.clone(),
        ended_at: a.ended_at.clone(),
        live: a.live,
        attached: a.attached,
        status: opt_non_empty(&status),
        end_reason: opt_non_empty(&end_reason),
        event: opt_non_empty(&a.event),
        detail: opt_non_empty(&a.detail),
        tool: opt_non_empty(&a.tool),
        tool_input: opt_non_empty(&a.tool_input),
        status_at,
        session_id: opt_non_empty(&sid),
        transcript: opt_non_empty(&a.transcript),
        harness: opt_non_empty(&a.harness),
        transcript_size,
        transcript_mtime,
        host_reachable,
        host_error: (!host_reachable)
            .then(|| host_error.and_then(opt_non_empty))
            .flatten(),
    }
}

/// Project `agent_manager_core::Model`'s [`View`] into a deterministic [`FleetSnapshot`].
pub fn view_to_fleet_snapshot(view: &View, filter: &HostFilter, gen: u64) -> FleetSnapshot {
    let local_host = local_host_of(view);
    let mut list: Vec<FleetAgent> = Vec::new();
    let mut dirs: Vec<String> = Vec::new();
    let mut hosts: Vec<FleetHostStatus> = Vec::new();
    let mut unreachable_hosts: Vec<FleetHostError> = Vec::new();

    for hv in &view.hosts {
        if !filter.includes(&hv.host, local_host) {
            continue;
        }
        let host_err = opt_non_empty(&hv.error);
        if !hv.host.is_empty() {
            hosts.push(FleetHostStatus {
                host: hv.host.clone(),
                reachable: hv.reachable,
                error: host_err.clone(),
            });
        }
        if !hv.reachable {
            unreachable_hosts.push(FleetHostError {
                host: hv.host.clone(),
                error: host_err.clone(),
            });
        }
        if !hv.data.dir.is_empty() && !dirs.contains(&hv.data.dir) {
            dirs.push(hv.data.dir.clone());
        }
        let session_models: HashMap<&str, &str> = hv
            .sessions
            .iter()
            .filter(|s| !s.session_id.is_empty() && !s.model.is_empty())
            .map(|s| (s.session_id.as_str(), s.model.as_str()))
            .collect();
        for a in &hv.agents {
            if a.name.is_empty() {
                continue;
            }
            let derived_sid = if !a.session_id.is_empty() {
                Some(a.session_id.as_str())
            } else if a.harness == "claude" && !a.transcript.is_empty() {
                file_basename(&a.transcript)
                    .strip_suffix(".jsonl")
                    .filter(|s| !s.is_empty())
            } else {
                None
            };
            let s_model = derived_sid.and_then(|sid| session_models.get(sid).copied());
            list.push(agent_row_to_fleet_agent(
                a,
                &hv.host,
                local_host,
                &hv.data.dir,
                s_model,
                hv.reachable,
                host_err.as_deref(),
            ));
        }
    }

    list.sort_by(|x, y| {
        created_sort_key(&x.created_at)
            .cmp(&created_sort_key(&y.created_at))
            .then_with(|| x.name.cmp(&y.name))
            .then_with(|| x.host.cmp(&y.host))
    });
    dirs.sort();
    hosts.sort_by(|a, b| a.host.cmp(&b.host));
    unreachable_hosts.sort_by(|a, b| a.host.cmp(&b.host));

    FleetSnapshot {
        gen,
        host: opt_non_empty(local_host),
        dirs,
        agents: list,
        hosts,
        unreachable_hosts,
    }
}

/// Whether `msg` belongs to a host included by `filter`.
pub fn message_matches_filter(msg: &MessageLine, local_host: &str, filter: &HostFilter) -> bool {
    let host = match msg.host() {
        "" => msg.origin.as_str(),
        h => h,
    };
    filter.includes(host, local_host)
}

/// Map one `agent_manage::SessionRow` on `host` into [`SessionInfo`] for Agent Views.
pub fn session_row_to_info(row: &SessionRow, host: &str) -> SessionInfo {
    let workgroup = (!row.agent.is_empty()).then(|| Workgroup {
        name: row.agent.clone(),
        parent: String::new(),
        store: String::new(),
        host: host.to_string(),
    });
    let parent_session = (!row.parent_session.is_empty()).then(|| ParentSession {
        session_id: row.parent_session.clone(),
        tool_id: String::new(),
    });
    SessionInfo {
        session_id: row.session_id.clone(),
        harness: row.harness.clone(),
        path: row.path.clone(),
        size: u64::try_from(row.size).unwrap_or(0),
        mtime: row.mtime.clone(),
        cwd: row.cwd.clone(),
        project: row.project.clone(),
        title: row.title.clone(),
        agent_name: String::new(),
        model: row.model.clone(),
        version: String::new(),
        git_branch: row.git_branch.clone(),
        workgroup,
        status: row.status.clone(),
        end_reason: row.end_reason.clone(),
        status_at: String::new(),
        parent_session,
        continued_in: String::new(),
    }
}

/// Extract the local host's tracked sessions from `view` as [`SessionInfo`] entries (newest first).
pub fn local_sessions_from_view(view: &View) -> Vec<SessionInfo> {
    let Some(local) = view.hosts.get(agent_manager_core::local_index(view)) else {
        return Vec::new();
    };
    local
        .sessions
        .iter()
        .filter(|s| !s.untracked)
        .map(|s| session_row_to_info(s, &local.host))
        .collect()
}

#[cfg(test)]
mod tests {
    use agent_manage::{DataReport, HostView, Slice};

    use super::*;

    #[test]
    fn host_filter_parses_all_local_and_explicit_lists() {
        let all = HostFilter::parse(None);
        assert_eq!(all, HostFilter::All);
        assert_eq!(HostFilter::parse(Some("all")), HostFilter::All);
        assert!(all.includes("remote", "laptop"));

        let local = HostFilter::parse(Some(""));
        assert_eq!(local, HostFilter::LocalOnly);
        assert!(local.includes("laptop", "laptop"));
        assert!(!local.includes("remote", "laptop"));

        let subset = HostFilter::parse(Some("workstation, far-host "));
        assert_eq!(
            subset,
            HostFilter::Only(vec!["workstation".into(), "far-host".into()])
        );
        assert!(subset.includes("laptop", "laptop"));
        assert!(subset.includes("workstation", "laptop"));
        assert!(subset.includes("far-host", "laptop"));
        assert!(!subset.includes("other", "laptop"));
    }

    #[test]
    fn view_to_fleet_snapshot_preserves_every_wall_field_and_order() {
        let view = View {
            at: "2026-12-04T12:00:00Z".into(),
            host: "laptop".into(),
            hosts: vec![
                HostView {
                    host: "laptop".into(),
                    reachable: true,
                    slices: vec![Slice::Agents, Slice::Sessions],
                    data: DataReport {
                        dir: "/s/local".into(),
                        ..DataReport::default()
                    },
                    agents: vec![
                        AgentRow {
                            name: "worker".into(),
                            parent: "lead".into(),
                            backend: "claude".into(),
                            model: String::new(),
                            session: "agent-worker".into(),
                            namespace: String::new(),
                            status: "waiting".into(),
                            event: "PermissionRequest".into(),
                            detail: "Bash: cargo test".into(),
                            tool: "Bash".into(),
                            tool_input: r#"{"command":"cargo test"}"#.into(),
                            since: "2026-12-04T10:01:00Z".into(),
                            status_at: "2026-12-04T10:01:00Z".into(),
                            created_at: "2026-12-04T10:00:00Z".into(),
                            session_id: String::new(),
                            transcript: "/tmp/sess-1.jsonl".into(),
                            harness: "claude".into(),
                            transcript_size: 4096,
                            transcript_mtime: "2026-12-04T10:01:02.5Z".into(),
                            cwd: "/work".into(),
                            live: true,
                            attached: Some(true),
                            ..AgentRow::default()
                        },
                        AgentRow {
                            name: "gone-agent".into(),
                            backend: "agy".into(),
                            status: "processing".into(),
                            created_at: "2026-12-04T09:00:00Z".into(),
                            live: true,
                            attached: Some(false),
                            ..AgentRow::default()
                        },
                    ],
                    sessions: vec![SessionRow {
                        session_id: "sess-1".into(),
                        harness: "claude".into(),
                        path: "/tmp/sess-1.jsonl".into(),
                        model: "claude-opus-5-5".into(),
                        agent: "worker".into(),
                        status: "waiting".into(),
                        ..SessionRow::default()
                    }],
                    ..HostView::default()
                },
                HostView {
                    host: "hub".into(),
                    reachable: true,
                    agents: vec![AgentRow {
                        name: "lead".into(),
                        backend: "claude".into(),
                        model: "claude-opus-5-5".into(),
                        status: "idle".into(),
                        created_at: "2026-12-04T08:00:00Z".into(),
                        live: true,
                        attached: None,
                        ..AgentRow::default()
                    }],
                    ..HostView::default()
                },
            ],
            ..View::default()
        };

        let snap = view_to_fleet_snapshot(&view, &HostFilter::All, 7);
        assert_eq!(snap.gen, 7);
        assert_eq!(snap.host.as_deref(), Some("laptop"));
        assert_eq!(snap.dirs, vec!["/s/local"]);
        assert_eq!(snap.agents.len(), 3);
        // Sorted by created_at ascending: lead (08:00), gone-agent (09:00), worker (10:00).
        assert_eq!(snap.agents[0].name, "lead");
        assert_eq!(snap.agents[0].host.as_deref(), Some("hub"));
        assert_eq!(snap.agents[0].namespace, None);
        assert!(snap.agents[0].attachable());

        assert_eq!(snap.agents[1].name, "gone-agent");
        assert_eq!(snap.agents[1].status.as_deref(), Some("ended"));
        assert_eq!(snap.agents[1].end_reason.as_deref(), Some("gone"));
        assert!(!snap.agents[1].attachable());

        let worker = &snap.agents[2];
        assert_eq!(worker.name, "worker");
        assert_eq!(worker.namespace.as_deref(), Some("agents"));
        assert_eq!(worker.session_id.as_deref(), Some("sess-1"));
        assert_eq!(
            worker.tool_input.as_deref(),
            Some(r#"{"command":"cargo test"}"#)
        );
        assert_eq!(worker.transcript_size, Some(4096));
        assert!(worker.transcript_mtime.is_some());

        // Host ordering: local (`laptop`) first, then remote (`hub`); within `laptop`, waiting before ended.
        let hosts = snap.by_host();
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].host, "laptop");
        assert_eq!(hosts[0].agents[0].name, "worker");
        assert_eq!(hosts[0].agents[1].name, "gone-agent");
        assert_eq!(hosts[1].host, "hub");
        assert_eq!(hosts[1].agents[0].name, "lead");

        // Local sessions exclude untracked and map workgroup.name.
        let sessions = local_sessions_from_view(&view);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "sess-1");
        assert_eq!(
            sessions[0].workgroup.as_ref().map(|w| w.name.as_str()),
            Some("worker")
        );
    }

    #[test]
    fn message_matches_filter_respects_all_local_and_explicit_host_lists() {
        let local_msg = MessageLine {
            msg: "laptop:1".into(),
            origin: "laptop".into(),
            from: "a@laptop".into(),
            to: "b@laptop".into(),
            ..MessageLine::default()
        };
        let remote_msg = MessageLine {
            msg: "workstation:1".into(),
            origin: "workstation".into(),
            from: "x@workstation".into(),
            to: "y@workstation".into(),
            ..MessageLine::default()
        };
        let remote_origin_only = MessageLine {
            origin: "workstation".into(),
            from: "x@workstation".into(),
            to: "a@laptop".into(),
            ..MessageLine::default()
        };

        assert!(message_matches_filter(
            &local_msg,
            "laptop",
            &HostFilter::All
        ));
        assert!(message_matches_filter(
            &remote_msg,
            "laptop",
            &HostFilter::All
        ));

        assert!(message_matches_filter(
            &local_msg,
            "laptop",
            &HostFilter::LocalOnly
        ));
        assert!(!message_matches_filter(
            &remote_msg,
            "laptop",
            &HostFilter::LocalOnly
        ));
        assert!(!message_matches_filter(
            &remote_origin_only,
            "laptop",
            &HostFilter::LocalOnly
        ));

        let only_ws = HostFilter::Only(vec!["workstation".into()]);
        assert!(message_matches_filter(&local_msg, "laptop", &only_ws));
        assert!(message_matches_filter(&remote_msg, "laptop", &only_ws));

        let only_other = HostFilter::Only(vec!["hub".into()]);
        assert!(!message_matches_filter(&remote_msg, "laptop", &only_other));
    }

    #[test]
    fn session_row_to_info_maps_workgroup_parent_session_and_fields() {
        let row = SessionRow {
            session_id: "sess-child".into(),
            harness: "claude".into(),
            path: "/tmp/sess-child.jsonl".into(),
            size: 8192,
            mtime: "2026-12-04T11:00:00Z".into(),
            cwd: "/work".into(),
            project: "glyph3d-rs".into(),
            title: "Child work".into(),
            model: "claude-opus-5-5".into(),
            git_branch: "main".into(),
            agent: "helper".into(),
            status: "processing".into(),
            end_reason: String::new(),
            parent_session: "sess-root".into(),
            ..SessionRow::default()
        };
        let info = session_row_to_info(&row, "laptop");
        assert_eq!(info.session_id, "sess-child");
        assert_eq!(info.size, 8192);
        assert_eq!(info.model, "claude-opus-5-5");
        assert_eq!(info.git_branch, "main");
        let wg = info.workgroup.expect("workgroup");
        assert_eq!(wg.name, "helper");
        assert_eq!(wg.host, "laptop");
        let parent = info.parent_session.expect("parent_session");
        assert_eq!(parent.session_id, "sess-root");
    }

    #[test]
    fn local_sessions_from_view_skips_untracked_and_preserves_order() {
        let view = View {
            at: "2026-12-04T12:00:00Z".into(),
            host: "laptop".into(),
            hosts: vec![
                HostView {
                    host: "remote".into(),
                    reachable: true,
                    sessions: vec![SessionRow {
                        session_id: "remote-only".into(),
                        ..SessionRow::default()
                    }],
                    ..HostView::default()
                },
                HostView {
                    host: "laptop".into(),
                    reachable: true,
                    sessions: vec![
                        SessionRow {
                            session_id: "s-new".into(),
                            ..SessionRow::default()
                        },
                        SessionRow {
                            session_id: "s-hidden".into(),
                            untracked: true,
                            ..SessionRow::default()
                        },
                        SessionRow {
                            session_id: "s-old".into(),
                            ..SessionRow::default()
                        },
                    ],
                    ..HostView::default()
                },
            ],
            ..View::default()
        };
        let ids: Vec<String> = local_sessions_from_view(&view)
            .into_iter()
            .map(|s| s.session_id)
            .collect();
        assert_eq!(ids, vec!["s-new", "s-old"]);
    }

    #[test]
    fn view_to_fleet_snapshot_filters_hosts_and_derives_claude_session_id_and_model() {
        let view = View {
            at: "2026-12-04T12:00:00Z".into(),
            host: "laptop".into(),
            hosts: vec![
                HostView {
                    host: "laptop".into(),
                    reachable: true,
                    agents: vec![AgentRow {
                        name: "coder".into(),
                        backend: "claude".into(),
                        harness: "claude".into(),
                        transcript: "/tmp/projects/derived-42.jsonl".into(),
                        live: true,
                        attached: Some(true),
                        status: "idle".into(),
                        ..AgentRow::default()
                    }],
                    sessions: vec![SessionRow {
                        session_id: "derived-42".into(),
                        model: "claude-opus-5-5".into(),
                        ..SessionRow::default()
                    }],
                    ..HostView::default()
                },
                HostView {
                    host: "remote".into(),
                    reachable: true,
                    agents: vec![AgentRow {
                        name: "remote-agent".into(),
                        backend: "claude".into(),
                        live: true,
                        status: "idle".into(),
                        ..AgentRow::default()
                    }],
                    ..HostView::default()
                },
            ],
            ..View::default()
        };
        let snap = view_to_fleet_snapshot(&view, &HostFilter::LocalOnly, 3);
        assert_eq!(snap.agents.len(), 1);
        assert_eq!(snap.agents[0].name, "coder");
        assert_eq!(snap.agents[0].session_id.as_deref(), Some("derived-42"));
        assert_eq!(snap.agents[0].model.as_deref(), Some("claude-opus-5-5"));
    }

    #[test]
    fn host_filter_resolve_cli_hosts_prepends_local_and_deduplicates() {
        assert_eq!(HostFilter::All.resolve_cli_hosts(None), Some(Vec::new()));
        assert_eq!(
            HostFilter::All.resolve_cli_hosts(Some("laptop-2")),
            Some(Vec::new())
        );

        assert_eq!(HostFilter::LocalOnly.resolve_cli_hosts(None), None);
        assert_eq!(HostFilter::LocalOnly.resolve_cli_hosts(Some("")), None);
        assert_eq!(
            HostFilter::LocalOnly.resolve_cli_hosts(Some("laptop-2")),
            Some(vec!["laptop-2".to_string()])
        );

        let only = HostFilter::Only(vec!["workstation".into(), "laptop-2".into(), "hub".into()]);
        assert_eq!(only.resolve_cli_hosts(None), None);
        assert_eq!(
            only.resolve_cli_hosts(Some("laptop-2")),
            Some(vec![
                "laptop-2".to_string(),
                "workstation".to_string(),
                "hub".to_string(),
            ])
        );
    }

    #[test]
    fn view_to_fleet_snapshot_propagates_unreachable_host_and_error() {
        let view = View {
            host: "local-box".into(),
            hosts: vec![
                HostView {
                    host: "local-box".into(),
                    reachable: true,
                    agents: vec![AgentRow {
                        name: "local-worker".into(),
                        backend: "claude".into(),
                        live: true,
                        status: "idle".into(),
                        ..AgentRow::default()
                    }],
                    ..HostView::default()
                },
                HostView {
                    host: "peer-a".into(),
                    reachable: false,
                    error: "host unreachable: peer down".into(),
                    agents: vec![AgentRow {
                        name: "remote-worker".into(),
                        backend: "claude".into(),
                        live: true,
                        status: "processing".into(),
                        ..AgentRow::default()
                    }],
                    ..HostView::default()
                },
                HostView {
                    host: "peer-b".into(),
                    reachable: false,
                    error: "dial timeout".into(),
                    agents: Vec::new(),
                    ..HostView::default()
                },
            ],
            ..View::default()
        };

        let snap = view_to_fleet_snapshot(&view, &HostFilter::All, 9);
        assert_eq!(
            snap.unreachable_hosts,
            vec![
                FleetHostError {
                    host: "peer-a".into(),
                    error: Some("host unreachable: peer down".into()),
                },
                FleetHostError {
                    host: "peer-b".into(),
                    error: Some("dial timeout".into()),
                },
            ]
        );

        let local = snap
            .agents
            .iter()
            .find(|a| a.name == "local-worker")
            .unwrap();
        assert!(local.host_reachable);
        assert_eq!(local.host_error, None);
        assert_eq!(local.effective_status(), Some("idle"));

        let remote = snap
            .agents
            .iter()
            .find(|a| a.name == "remote-worker")
            .unwrap();
        assert!(!remote.host_reachable);
        assert_eq!(
            remote.host_error.as_deref(),
            Some("host unreachable: peer down")
        );
        assert_eq!(remote.effective_status(), Some("offline"));

        let groups = snap.by_host();
        assert_eq!(groups.len(), 2);
        assert!(groups[0].reachable);
        assert_eq!(groups[0].error, None);
        assert_eq!(groups[1].host, "peer-a");
        assert!(!groups[1].reachable);
        assert_eq!(
            groups[1].error.as_deref(),
            Some("host unreachable: peer down")
        );
    }
}
