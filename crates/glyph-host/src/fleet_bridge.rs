//! Stage's view of the fleet: titlebar status pills and Command Palette entries for live agents,
//! served to `ControlCommand::QueryAdapter { name: "fleet" }`.
//!
//! [`fleet_client::Fleet`] owns the bus connection and the model; this module only finds the
//! socket and projects the model's agents for Stage. Kept inside `glyph-host` so `glyph-wm` and
//! `glyph-port` stay agent-agnostic.
//!
//! - Degrades to a zero-thread no-op when `GLYPH_NO_FLEET=1` (or `GLYPH_STAGE_NO_FLEET=1`) or
//!   when no bus installation is found at startup ([`discover_control_socket`]).
//! - **Namespace scope:** [`match_terminal_to_agent`] requires an exact match on the terminal's
//!   `termd_id` (or exact title match against an agent's session/name) to avoid false-positive
//!   status pills.

use std::ffi::OsStr;
use std::os::unix::fs::FileTypeExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use agent_manager_core::{Slice, View};
use fleet_client::{Fleet, SpawnRequest};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::fleet_spawn::RosterSnapshot;

/// Client name this bridge sends in `hello`.
const CLIENT_NAME: &str = "stage";
/// Lifecycle state reported for a fleet agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentStatus {
    Processing,
    Waiting,
    Idle,
    Ended,
    Unknown(String),
}

impl Default for AgentStatus {
    fn default() -> Self {
        Self::Unknown(String::new())
    }
}

impl AgentStatus {
    /// Parse a status label case-insensitively (`"processing"`, `"waiting"`, `"idle"`, `"ended"`).
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "processing" => Self::Processing,
            "waiting" => Self::Waiting,
            "idle" => Self::Idle,
            "ended" => Self::Ended,
            _ => Self::Unknown(trimmed.to_owned()),
        }
    }

    /// Canonical lowercase status string for wire serialization.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Processing => "processing",
            Self::Waiting => "waiting",
            Self::Idle => "idle",
            Self::Ended => "ended",
            Self::Unknown(s) => s.as_str(),
        }
    }
}

impl Serialize for AgentStatus {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for AgentStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::parse(&raw))
    }
}

/// One fleet agent entry projected from the fleet bus.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetAgent {
    pub name: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub status: AgentStatus,
    #[serde(default)]
    pub session: String,
    #[serde(default)]
    pub backend: String,
    #[serde(default)]
    pub namespace: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub parent: String,
    #[serde(default)]
    pub tool: String,
    #[serde(default)]
    pub tool_input: String,
    #[serde(default)]
    pub cwd: String,
}

/// Map an [`AgentStatus`] to a compact `(label, sRGB accent color)` titlebar status pill.
#[must_use]
pub fn status_pill(status: &AgentStatus) -> (String, [f32; 4]) {
    match status {
        AgentStatus::Processing => ("RUN".to_owned(), [0.22, 0.82, 0.56, 1.0]),
        AgentStatus::Waiting => ("WAIT".to_owned(), [0.95, 0.68, 0.18, 1.0]),
        AgentStatus::Idle => ("IDLE".to_owned(), [0.46, 0.64, 0.88, 1.0]),
        AgentStatus::Ended => ("END".to_owned(), [0.52, 0.54, 0.58, 1.0]),
        // The fleet's `error` is not a state of its own here, but it is not a shrug either.
        AgentStatus::Unknown(s) if s.trim().eq_ignore_ascii_case("error") => {
            ("ERROR".to_owned(), [0.96, 0.44, 0.34, 1.0])
        }
        AgentStatus::Unknown(s) => {
            let truncated: String = s.trim().to_uppercase().chars().take(6).collect();
            let label = if truncated.is_empty() {
                "UNK".to_owned()
            } else {
                truncated
            };
            (label, [0.58, 0.60, 0.65, 1.0])
        }
    }
}

#[inline]
fn is_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'
}

/// Returns `true` when `needle` occurs in `haystack` bounded on both sides by non-identifier
/// characters (or string edges), preventing prefix collisions like `"worker"` matching `"worker-2"`.
fn contains_identifier_token(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let idx = start + rel;
        let end = idx + needle.len();
        let before_ok = haystack[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident_char(c));
        let after_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_ident_char(c));
        if before_ok && after_ok {
            return true;
        }
        // Advance safely to the next UTF-8 character boundary.
        let step = haystack[idx..].chars().next().map_or(1, char::len_utf8);
        start = idx + step;
    }
    false
}

/// Match a terminal surface against known [`FleetAgent`] entries, optionally restricting to
/// `local_host` so local terminals never show a remote host's same-named agent status.
fn match_terminal_to_agent_scoped<'a>(
    agents: &'a [FleetAgent],
    local_host: Option<&str>,
    termd_id: Option<&str>,
    title: &str,
) -> Option<&'a FleetAgent> {
    let scope_ok = |a: &FleetAgent| match local_host.map(str::trim).filter(|s| !s.is_empty()) {
        Some(local) => a.host.is_empty() || a.host.eq_ignore_ascii_case(local),
        None => true,
    };

    // An authoritative termd id is the only key when present; the title only without one.
    let key = termd_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| title.trim());
    if key.is_empty() {
        return None;
    }
    let find = |f: &dyn Fn(&FleetAgent) -> bool| agents.iter().find(|a| scope_ok(a) && f(a));
    find(&|a| !a.session.is_empty() && a.session == key)
        .or_else(|| {
            let name = key.strip_prefix("agent-")?;
            find(&|a| !a.name.is_empty() && a.name == name)
        })
        .or_else(|| find(&|a| !a.name.is_empty() && a.name == key))
}

/// Match a terminal surface against known [`FleetAgent`] entries.
///
/// Precedence:
/// 1. When an authoritative `termd_id` is present (any live `g3d-termd` terminal), match ONLY by
///    exact `termd_id` against `agent.session`, `agent-{agent.name}`, or `agent.name` — never fall
///    through to arbitrary window titles so user shells (`stage-*`) are never mislabeled.
/// 2. When `termd_id` is absent (offline/custom terminal), match ONLY by exact trimmed `title`
///    against `agent.session`, `agent-{agent.name}`, or `agent.name`.
#[must_use]
pub fn match_terminal_to_agent<'a>(
    agents: &'a [FleetAgent],
    termd_id: Option<&str>,
    title: &str,
) -> Option<&'a FleetAgent> {
    match_terminal_to_agent_scoped(agents, None, termd_id, title)
}

/// Match a local or remote terminal surface against known [`FleetAgent`] entries.
///
/// - When `terminal_host` is `None` (local terminal), scopes matching to `local_host` using the
///   exact behavior of [`match_terminal_to_agent_scoped`].
/// - When `terminal_host` is `Some(remote_host)`, restricts strictly to agents whose
///   `agent.host == remote_host` (never matching agents with an empty host), matching by
///   authoritative `termd_id` (`agent.session`, `agent-{name}`, `agent.name`), else exact title
///   token fallback (`agent.session`, `agent-{name}`, `agent.name`, or `{agent.name}@{remote_host}`)
///   only when `termd_id` is absent.
#[must_use]
pub fn match_terminal_to_agent_for_host<'a>(
    agents: &'a [FleetAgent],
    local_host: &str,
    terminal_host: Option<&str>,
    termd_id: Option<&str>,
    title: &str,
) -> Option<&'a FleetAgent> {
    match terminal_host {
        None => match_terminal_to_agent_scoped(agents, Some(local_host), termd_id, title),
        Some(remote_host) => {
            let remote = remote_host.trim();
            if remote.is_empty() {
                return None;
            }
            let scope_ok =
                |a: &FleetAgent| !a.host.is_empty() && a.host.eq_ignore_ascii_case(remote);
            let find =
                |f: &dyn Fn(&FleetAgent) -> bool| agents.iter().find(|a| scope_ok(a) && f(a));
            if let Some(id) = termd_id.map(str::trim).filter(|s| !s.is_empty()) {
                return find(&|a| !a.session.is_empty() && a.session == id)
                    .or_else(|| {
                        let name = id.strip_prefix("agent-")?;
                        find(&|a| !a.name.is_empty() && a.name == name)
                    })
                    .or_else(|| find(&|a| !a.name.is_empty() && a.name == id));
            }
            let title_key = title.trim();
            if title_key.is_empty() {
                return None;
            }
            find(&|a| !a.session.is_empty() && a.session == title_key)
                .or_else(|| {
                    let name = title_key.strip_prefix("agent-")?;
                    find(&|a| !a.name.is_empty() && a.name == name)
                })
                .or_else(|| find(&|a| !a.name.is_empty() && a.name == title_key))
                .or_else(|| {
                    let (name, host_part) = title_key.rsplit_once('@')?;
                    (host_part.eq_ignore_ascii_case(remote) && !name.is_empty())
                        .then(|| find(&|a| !a.name.is_empty() && a.name == name))
                        .flatten()
                })
        }
    }
}

const MAX_BADGE_NAME_CHARS: usize = 24;

pub(crate) fn sanitize_badge_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned();
    glyph_ui::truncate_with_ellipsis(&cleaned, MAX_BADGE_NAME_CHARS).into_owned()
}

/// A [`FleetAgent`] as a dock row shows it: its name, what it is doing and its harness.
#[must_use]
pub fn dock_agent(agent: &FleetAgent) -> glyph_ui::DockAgent {
    use glyph_ui::DockAgentState as State;
    let state = match &agent.status {
        AgentStatus::Processing => State::Running,
        AgentStatus::Waiting => State::Waiting,
        AgentStatus::Idle => State::Idle,
        AgentStatus::Ended => State::Ended,
        AgentStatus::Unknown(s) if s.trim().eq_ignore_ascii_case("error") => State::Error,
        AgentStatus::Unknown(_) => State::Unknown,
    };
    glyph_ui::DockAgent {
        name: sanitize_badge_name(&agent.name),
        state,
        harness: sanitize_badge_name(&agent.backend),
    }
}

/// Format a titlebar status pill for a matched [`FleetAgent`].
///
/// Uses compact labels (`RUN`, `WAIT`, `IDLE`, `END`) when the window `title` already names the
/// agent as a whole identifier token, and `"{name}: {short}"` otherwise (sanitized and capped).
#[must_use]
pub fn format_agent_badge(agent: &FleetAgent, title: &str) -> (String, [f32; 4]) {
    let (short, color) = status_pill(&agent.status);
    let safe_name = sanitize_badge_name(&agent.name);
    if safe_name.is_empty() || contains_identifier_token(title, &safe_name) {
        (short, color)
    } else {
        (format!("{safe_name}: {short}"), color)
    }
}

fn is_truthy_flag(val: &str) -> bool {
    matches!(val.trim().to_ascii_lowercase().as_str(), "1" | "true")
}

/// Pure, testable `<bus_dir>/control.sock` discovery matching [`discover_control_socket`]'s rules:
/// 1. Disabled (`None`) when `no_fleet` is `"1"` or `"true"`.
/// 2. Explicit `GLYPH_BUS_CONTROL_SOCKET` if non-empty (returned even before the socket exists so
///    the client connects once the bus binds; rejected only if an existing non-socket file
///    occupies that path).
/// 3. Beside an absolute `agent` program: [`fleet_client::control_socket_for`]
///    (`<agent dir>/.rmuxai/bus/control.sock`).
/// 4. `$HOME/.local/bin/.rmuxai/bus/control.sock` when `$HOME/.local/bin/.rmuxai` or
///    `$HOME/.local/bin/agent` exists (even if `control.sock` is not yet bound).
#[must_use]
pub fn discover_control_socket_with(
    no_fleet: Option<&str>,
    explicit_socket: Option<&OsStr>,
    agent_program: Option<&Path>,
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    if no_fleet.is_some_and(is_truthy_flag) {
        return None;
    }
    if let Some(explicit) = explicit_socket.filter(|s| !s.is_empty()) {
        let p = PathBuf::from(explicit);
        if let Ok(meta) = std::fs::symlink_metadata(&p) {
            if !meta.file_type().is_socket() {
                return None;
            }
        }
        return Some(p);
    }
    if let Some(program) = agent_program.filter(|p| p.is_absolute()) {
        return fleet_client::control_socket_for(program);
    }
    let local_bin = home_dir
        .filter(|p| !p.as_os_str().is_empty())?
        .join(".local/bin");
    let rmux_dir = local_bin.join(".rmuxai");
    (rmux_dir.is_dir() || local_bin.join("agent").is_file())
        .then(|| rmux_dir.join("bus").join(fleet_client::CONTROL_SOCKET_FILE))
}

/// Discover the optional fleet bus `control.sock` from the environment and the installed `agent`
/// program ([`fleet_client::find_agent_binary`]).
///
/// Returns `None` (zero-thread no-op) when `GLYPH_NO_FLEET` (or `GLYPH_STAGE_NO_FLEET`) is
/// `"1"`/`"true"` or when no fleet bus installation is present.
#[must_use]
pub fn discover_control_socket() -> Option<PathBuf> {
    let no_fleet = std::env::var("GLYPH_NO_FLEET")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var("GLYPH_STAGE_NO_FLEET").ok());
    let explicit_socket = std::env::var_os("GLYPH_BUS_CONTROL_SOCKET");
    let agent_program = fleet_client::find_agent_binary();
    let home_dir = std::env::var_os("HOME").map(PathBuf::from);
    discover_control_socket_with(
        no_fleet.as_deref(),
        explicit_socket.as_deref(),
        Some(&agent_program),
        home_dir.as_deref(),
    )
}

/// Live agents of the local host (even across a transient failed read) plus every reachable peer
/// host in `view`, in the model's order.
fn project_agents(view: &View, local_host: Option<&str>) -> Vec<FleetAgent> {
    let local = local_host.filter(|h| !h.is_empty());
    view.hosts
        .iter()
        .filter(|hv| hv.reachable || local.is_some_and(|l| hv.host == l))
        .flat_map(|hv| {
            hv.agents
                .iter()
                .filter(|a| a.live && !a.name.trim().is_empty())
                .map(move |a| FleetAgent {
                    name: a.name.trim().to_owned(),
                    host: hv.host.clone(),
                    status: AgentStatus::parse(&a.status),
                    session: a.session.clone(),
                    backend: a.backend.clone(),
                    namespace: a.namespace.clone(),
                    session_id: a.session_id.clone(),
                    parent: a.parent.clone(),
                    tool: a.tool.clone(),
                    tool_input: a.tool_input.clone(),
                    cwd: a.cwd.clone(),
                })
        })
        .collect()
}

/// One fleet host known to Stage (the local host first, then linked peers in view order).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetHostInfo {
    pub name: String,
    pub is_local: bool,
    pub up: bool,
    #[serde(default)]
    pub termd_namespaces: Vec<String>,
}

/// The projection Stage reads, rebuilt when the fleet publishes a new snapshot.
#[derive(Clone, Debug, Default, PartialEq)]
struct Seen {
    agents: Vec<FleetAgent>,
    local_host: Option<String>,
    connected: bool,
    last_error: Option<String>,
    /// Each reachable peer host and the termd groups it serves.
    host_groups: Vec<(String, Vec<String>)>,
    /// Full host inventory (local host first, then all linked peer hosts including offline ones).
    hosts: Vec<FleetHostInfo>,
    /// Live per-host `Slice::Roster` snapshot projected from the bus view.
    roster: Arc<RosterSnapshot>,
    /// True once at least one connected view with hosts has been projected.
    roster_loaded: bool,
}

fn project_hosts(snap: &fleet_client::Snapshot) -> Vec<FleetHostInfo> {
    let mut out = Vec::new();
    let local_name = snap
        .local_host
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(local) = local_name {
        let local_view = snap.model.view.hosts.iter().find(|h| h.host == local);
        out.push(FleetHostInfo {
            name: local.to_owned(),
            is_local: true,
            up: snap.connected || local_view.is_some_and(|h| h.reachable),
            termd_namespaces: local_view
                .map(|h| h.termd_namespaces.clone())
                .unwrap_or_default(),
        });
    }
    for peer in snap.linked_hosts() {
        let name = peer.host.trim();
        if name.is_empty() || out.iter().any(|h| h.name == name) {
            continue;
        }
        out.push(FleetHostInfo {
            name: name.to_owned(),
            is_local: false,
            up: peer.reachable,
            termd_namespaces: peer.groups,
        });
    }
    out
}

/// What to tell the directory when the fleet's hosts move from `prev` to `next`: every host in
/// `next` with its groups (`true`), and every host that left (`false`, no groups).
pub fn host_group_changes(
    prev: &[String],
    next: &[(String, Vec<String>)],
) -> Vec<(String, Vec<String>, bool)> {
    let mut out: Vec<(String, Vec<String>, bool)> = next
        .iter()
        .map(|(h, g)| (h.clone(), g.clone(), true))
        .collect();
    out.extend(
        prev.iter()
            .filter(|h| !next.iter().any(|(n, _)| n == *h))
            .map(|h| (h.clone(), Vec::new(), false)),
    );
    out
}

/// Stage's fleet status over [`fleet_client::Fleet`]; a zero-thread no-op when the bus is
/// unavailable or disabled via `GLYPH_NO_FLEET=1` (or `GLYPH_STAGE_NO_FLEET=1`).
#[derive(Debug)]
pub struct FleetBridge {
    fleet: Option<Arc<Fleet>>,
    /// Control socket path used when [`Fleet::start`] succeeded.
    control_socket: Option<PathBuf>,
    /// Fixed agents for tests: enabled and read as connected, with no thread.
    fixed: bool,
    seen: Arc<Mutex<Arc<Seen>>>,
    /// Monotonic version bumped whenever `seen` changes (lock-free cache key for Dock/TitleBars).
    generation: Arc<AtomicU64>,
}

/// Immutable point-in-time view of the fleet projection acquired with a single mutex lock so
/// per-frame Dock and TitleBar builders can resolve all terminal badges and hosts without
/// repeated lock acquisitions or vector clones.
#[derive(Clone, Debug)]
pub struct FleetView(Arc<Seen>);

impl FleetView {
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.0.connected
    }

    #[must_use]
    pub fn local_host(&self) -> Option<&str> {
        self.0.local_host.as_deref()
    }

    #[must_use]
    pub fn hosts(&self) -> &[FleetHostInfo] {
        if self.0.connected {
            &self.0.hosts
        } else {
            &[]
        }
    }

    #[must_use]
    pub fn agents(&self) -> &[FleetAgent] {
        if self.0.connected {
            &self.0.agents
        } else {
            &[]
        }
    }

    #[must_use]
    pub fn badge_for_terminal(
        &self,
        termd_id: Option<&str>,
        title: &str,
    ) -> Option<(String, [f32; 4])> {
        if !self.0.connected {
            return None;
        }
        let agent = match_terminal_to_agent_scoped(
            &self.0.agents,
            self.0.local_host.as_deref(),
            termd_id,
            title,
        )?;
        Some(format_agent_badge(agent, title))
    }

    /// The local agent a terminal belongs to, with its dock pill: one match for both.
    #[must_use]
    pub fn agent_for_terminal(
        &self,
        termd_id: Option<&str>,
        title: &str,
    ) -> Option<((String, [f32; 4]), glyph_ui::DockAgent)> {
        if !self.0.connected {
            return None;
        }
        let agent = match_terminal_to_agent_scoped(
            &self.0.agents,
            self.0.local_host.as_deref(),
            termd_id,
            title,
        )?;
        Some((format_agent_badge(agent, title), dock_agent(agent)))
    }
}

/// Replaces `seen` with `snap`'s projection; returns whether it differs (only then is there
/// anything new for Stage to draw). Computes the full projection before locking `seen` so UI
/// readers never contend with fleet projection work.
fn reproject(
    seen: &Mutex<Arc<Seen>>,
    generation: &AtomicU64,
    snap: &fleet_client::Snapshot,
) -> bool {
    let agents = project_agents(&snap.model.view, snap.local_host.as_deref());
    let host_groups: Vec<(String, Vec<String>)> = snap
        .linked_hosts()
        .into_iter()
        .filter(|h| h.reachable)
        .map(|h| (h.host, h.groups))
        .collect();
    let hosts = project_hosts(snap);
    let roster = RosterSnapshot::from_view(&snap.model.view);
    let roster_loaded = snap.connected && !snap.model.view.hosts.is_empty();

    let mut seen_guard = seen.lock().unwrap_or_else(|e| e.into_inner());
    let roster_arc = if *seen_guard.roster == roster {
        Arc::clone(&seen_guard.roster)
    } else {
        Arc::new(roster)
    };
    let next = Seen {
        agents,
        local_host: snap.local_host.clone(),
        connected: snap.connected,
        last_error: snap.last_error.clone(),
        host_groups,
        hosts,
        roster: roster_arc,
        roster_loaded,
    };
    if **seen_guard == next {
        return false;
    }
    *seen_guard = Arc::new(next);
    generation.fetch_add(1, Ordering::Release);
    true
}

impl FleetBridge {
    /// Auto-discover `<bus_dir>/control.sock` and start following the agents slice, or return
    /// [`Self::disabled`] (zero threads) if unavailable or opted out via `GLYPH_NO_FLEET`.
    #[must_use]
    pub fn start(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        match discover_control_socket() {
            Some(socket_path) => Self::start_with_socket(socket_path, wake),
            None => Self::disabled(),
        }
    }

    /// Start against an explicit `control.sock` path (custom bus locations and hermetic tests).
    /// `wake` runs only when Stage's projection changed.
    #[must_use]
    pub fn start_with_socket(socket_path: PathBuf, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let seen: Arc<Mutex<Arc<Seen>>> = Arc::default();
        let generation: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));
        let me: Arc<OnceLock<Weak<Fleet>>> = Arc::default();
        let (w_seen, w_gen, w_me, w_wake) = (
            Arc::clone(&seen),
            Arc::clone(&generation),
            Arc::clone(&me),
            Arc::clone(&wake),
        );
        let on_publish = Arc::new(move || {
            let Some(fleet) = w_me.get().and_then(Weak::upgrade) else {
                return;
            };
            if reproject(&w_seen, &w_gen, &fleet.snapshot()) || fleet.has_replies() {
                w_wake();
            }
        });
        let control_socket = socket_path.clone();
        match Fleet::start(
            socket_path,
            CLIENT_NAME,
            on_publish,
            &[Slice::Agents, Slice::Roster],
        ) {
            Ok(fleet) => {
                let fleet = Arc::new(fleet);
                let _ = me.set(Arc::downgrade(&fleet));
                // A publish before `me` was set is read (and woken for) here.
                if reproject(&seen, &generation, &fleet.snapshot()) {
                    wake();
                }
                Self {
                    fleet: Some(fleet),
                    control_socket: Some(control_socket),
                    fixed: false,
                    seen,
                    generation,
                }
            }
            Err(err) => {
                log::warn!("glyph-host: fleet bridge disabled: {err}");
                Self::disabled()
            }
        }
    }

    /// Create a zero-overhead disabled bridge (no thread, no socket).
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            fleet: None,
            control_socket: None,
            fixed: false,
            seen: Arc::default(),
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Whether this bridge is active (live fleet or test fixture).
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.fleet.is_some() || self.fixed
    }

    /// Monotonic generation bumped whenever the fleet projection changes (lock-free).
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Acquire one immutable snapshot view of the fleet projection (1 lock acquisition).
    #[must_use]
    pub fn view(&self) -> FleetView {
        FleetView(self.seen())
    }

    /// Stage's projection as of the last change.
    fn seen(&self) -> Arc<Seen> {
        Arc::clone(&self.seen.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Local host name reported by the fleet bus `hello` (or its view), if known.
    #[must_use]
    pub fn local_host(&self) -> Option<String> {
        self.seen().local_host.clone()
    }

    /// The bus's `stream.sock` ([`Fleet::stream_socket`]), while there is a fleet. It stays
    /// the same while the bus is down, so the groups watched through it can be let go.
    #[must_use]
    pub fn stream_socket(&self) -> Option<PathBuf> {
        self.fleet.as_deref().map(Fleet::stream_socket)
    }

    /// The bus's `control.sock` path stored when this bridge started, while there is a fleet.
    #[must_use]
    pub fn control_socket(&self) -> Option<PathBuf> {
        self.control_socket.clone()
    }

    /// The bus's optional `data.sock` ([`Fleet::data_socket`]) when advertised in `hello`.
    #[must_use]
    pub fn data_socket(&self) -> Option<PathBuf> {
        self.fleet.as_deref().and_then(Fleet::data_socket)
    }

    /// Live host inventory (local host first, followed by linked peer hosts including offline
    /// peers) while connected; empty while disconnected.
    #[must_use]
    pub fn hosts(&self) -> Vec<FleetHostInfo> {
        let seen = self.seen();
        if seen.connected {
            seen.hosts.clone()
        } else {
            Vec::new()
        }
    }

    #[cfg(test)]
    #[must_use]
    pub fn with_fixed_hosts(
        local_host: Option<String>,
        hosts: Vec<FleetHostInfo>,
        agents: Vec<FleetAgent>,
    ) -> Self {
        let host_groups = hosts
            .iter()
            .filter(|h| !h.is_local && h.up)
            .map(|h| (h.name.clone(), h.termd_namespaces.clone()))
            .collect();
        static NEXT_FIXED_GEN: AtomicU64 = AtomicU64::new(1 << 48);
        Self {
            fleet: None,
            control_socket: None,
            fixed: true,
            seen: Arc::new(Mutex::new(Arc::new(Seen {
                agents,
                local_host,
                connected: true,
                host_groups,
                hosts,
                ..Seen::default()
            }))),
            generation: Arc::new(AtomicU64::new(
                NEXT_FIXED_GEN.fetch_add(1, Ordering::Relaxed),
            )),
        }
    }

    /// Reachable peer hosts and their termd groups while connected; empty while disconnected.
    #[must_use]
    pub fn host_groups(&self) -> Vec<(String, Vec<String>)> {
        let seen = self.seen();
        if seen.connected {
            seen.host_groups.clone()
        } else {
            Vec::new()
        }
    }

    /// Known live fleet agents while connected; empty while disconnected so palette entries
    /// never show stale statuses.
    #[must_use]
    pub fn live_agents(&self) -> Vec<FleetAgent> {
        let seen = self.seen();
        if seen.connected {
            seen.agents.clone()
        } else {
            Vec::new()
        }
    }

    /// Live per-host `Slice::Roster` snapshot (zero-copy `Arc`).
    #[must_use]
    pub fn roster(&self) -> Arc<RosterSnapshot> {
        Arc::clone(&self.seen().roster)
    }

    /// True while connected to the live bus and awaiting the initial `Slice::Roster` view.
    #[must_use]
    pub fn roster_loading(&self) -> bool {
        let seen = self.seen();
        self.fleet.is_some() && seen.connected && !seen.roster_loaded && seen.last_error.is_none()
    }

    /// Human-readable roster status error when fleet is disabled, disconnected, or errored.
    #[must_use]
    pub fn roster_error(&self) -> Option<String> {
        if !self.is_enabled() {
            return Some("Fleet disabled".to_owned());
        }
        let seen = self.seen();
        if !seen.connected {
            return seen
                .last_error
                .clone()
                .or_else(|| Some("Connecting to fleet bus…".to_owned()));
        }
        seen.last_error.clone()
    }

    #[cfg(test)]
    pub fn set_roster_for_test(&self, snapshot: RosterSnapshot) {
        let mut guard = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        let mut next = (**guard).clone();
        next.roster = Arc::new(snapshot);
        next.roster_loaded = true;
        *guard = Arc::new(next);
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// Ask the fleet to read the agents and roster slices again. A bus that is down reconnects on
    /// its own.
    pub fn request_refresh(&self) {
        if let Some(fleet) = &self.fleet {
            fleet.refresh();
        }
    }

    /// Spawn a fleet agent over `control.sock` (`OP_SPAWN`, local or remote).
    pub fn spawn_agent(&self, req: &SpawnRequest) -> Result<u64, String> {
        if !self.is_enabled() {
            return Err(format!("fleet disabled: skipped spawn '{}'", req.name));
        }
        let Some(fleet) = self.fleet.as_deref() else {
            return Err(format!(
                "fleet bus unavailable: skipped spawn '{}'",
                req.name
            ));
        };
        fleet.spawn_agent(req)
    }

    /// Send a human-originated message to `agent` (local when `host` is `None`, else remote
    /// `agent@host`) over `control.sock` (`OP_SEND`, non-blocking dispatch), returning the reply
    /// ticket so callers can surface asynchronous bus errors inline.
    pub fn send_agent_message(
        &self,
        agent: &str,
        host: Option<&str>,
        text: &str,
    ) -> Result<u64, String> {
        let agent = agent.trim();
        if agent.is_empty() {
            return Err("cannot send message: empty agent name".to_owned());
        }
        if text.trim().is_empty() {
            return Err(format!("cannot send empty message to '{agent}'"));
        }
        if !self.is_enabled() {
            return Err(format!("fleet disabled: skipped send to '{agent}'"));
        }
        let Some(fleet) = self.fleet.as_deref() else {
            return Err(format!("fleet bus unavailable: skipped send to '{agent}'"));
        };
        let target_host = host.map(str::trim).unwrap_or("");
        Ok(fleet.send_message(target_host, agent, text, false))
    }

    /// Request one bounded regular-file read from `host` over the fleet bus (`OP_READ_FILE`).
    /// Returns `None` when the fleet bridge is disabled.
    #[must_use]
    pub fn read_file(&self, host: &str, path: &str, max_bytes: u64) -> Option<u64> {
        self.fleet
            .as_deref()
            .map(|f| f.read_file(host, path, max_bytes))
    }

    /// Drain pending RPC replies (such as `read_file` responses) in arrival order.
    #[must_use]
    pub fn take_replies(&self) -> Vec<fleet_client::Reply> {
        self.fleet
            .as_deref()
            .map(Fleet::take_replies)
            .unwrap_or_default()
    }

    /// Resolve a titlebar status pill `(label, sRGB color)` for a local terminal window, if it
    /// matches a known fleet agent on the local host while connected.
    #[cfg(test)]
    #[must_use]
    pub fn badge_for_terminal(
        &self,
        termd_id: Option<&str>,
        title: &str,
    ) -> Option<(String, [f32; 4])> {
        let seen = self.seen();
        if !seen.connected {
            return None;
        }
        let agent = match_terminal_to_agent_scoped(
            &seen.agents,
            seen.local_host.as_deref(),
            termd_id,
            title,
        )?;
        Some(format_agent_badge(agent, title))
    }

    /// JSON response payload for `ControlCommand::QueryAdapter { name: "fleet" }`.
    #[must_use]
    pub fn query_json(&self) -> serde_json::Value {
        let seen = self.seen();
        serde_json::json!({
            "adapter": "fleet",
            "enabled": self.is_enabled(),
            "connected": seen.connected,
            "transport": "control.sock",
            "local_host": seen.local_host,
            "hosts": seen.hosts,
            "count": seen.agents.len(),
            "agents": seen.agents,
            "last_error": seen.last_error,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Condvar;
    use std::time::{Duration, Instant};

    use agent_manager_core::{AgentRow, HostView};
    use agent_wire::{AgentChangeEvent, KindedEvent, StatusEvent, OP_VIEW};
    use fleet_client::fake_bus::FakeBus;

    use super::*;

    #[test]
    fn a_host_arriving_changing_and_leaving_changes_its_groups() {
        let arrive = vec![("peer".to_owned(), vec!["agents".to_owned()])];
        assert_eq!(
            host_group_changes(&[], &arrive),
            vec![("peer".to_owned(), vec!["agents".to_owned()], true)]
        );
        let changed = vec![(
            "peer".to_owned(),
            vec!["agents".to_owned(), "tests".to_owned()],
        )];
        assert_eq!(
            host_group_changes(&["peer".to_owned()], &changed),
            vec![(
                "peer".to_owned(),
                vec!["agents".to_owned(), "tests".to_owned()],
                true
            )]
        );
        assert_eq!(
            host_group_changes(&["peer".to_owned()], &[]),
            vec![("peer".to_owned(), Vec::new(), false)]
        );
    }

    impl FleetBridge {
        /// An enabled bridge over fixed agents (no thread, no socket), read as connected.
        pub(crate) fn from_static(agents: Vec<FleetAgent>) -> Self {
            Self::from_static_with_host(agents, None)
        }

        /// [`Self::from_static`] scoped to an explicit `local_host`.
        pub(crate) fn from_static_with_host(
            agents: Vec<FleetAgent>,
            local_host: Option<String>,
        ) -> Self {
            static NEXT_STATIC_GEN: AtomicU64 = AtomicU64::new(1 << 49);
            Self {
                fleet: None,
                control_socket: None,
                fixed: true,
                seen: Arc::new(Mutex::new(Arc::new(Seen {
                    agents,
                    local_host,
                    connected: true,
                    ..Seen::default()
                }))),
                generation: Arc::new(AtomicU64::new(
                    NEXT_STATIC_GEN.fetch_add(1, Ordering::Relaxed),
                )),
            }
        }

        /// The latest agents, connected or not.
        pub(crate) fn agents(&self) -> Vec<FleetAgent> {
            self.seen().agents.clone()
        }
    }

    fn sample_agent(name: &str, status: AgentStatus) -> FleetAgent {
        FleetAgent {
            name: name.to_owned(),
            host: "workstation".to_owned(),
            status,
            session: format!("agent-{name}"),
            backend: "agy".to_owned(),
            ..FleetAgent::default()
        }
    }

    #[test]
    fn agent_status_parses_case_insensitively_and_maps_pills() {
        assert_eq!(AgentStatus::parse("Processing"), AgentStatus::Processing);
        assert_eq!(AgentStatus::parse(" WAITING "), AgentStatus::Waiting);
        assert_eq!(AgentStatus::parse("idle"), AgentStatus::Idle);
        assert_eq!(AgentStatus::parse("ENDED"), AgentStatus::Ended);
        assert_eq!(
            AgentStatus::parse("booting"),
            AgentStatus::Unknown("booting".to_owned())
        );

        assert_eq!(status_pill(&AgentStatus::Processing).0, "RUN");
        assert_eq!(status_pill(&AgentStatus::Waiting).0, "WAIT");
        assert_eq!(status_pill(&AgentStatus::Idle).0, "IDLE");
        assert_eq!(status_pill(&AgentStatus::Ended).0, "END");

        let (unk_label, unk_color) = status_pill(&AgentStatus::Unknown("bootstrapping".to_owned()));
        assert_eq!(unk_label, "BOOTST");
        assert_eq!(unk_color[3], 1.0);

        let (utf8_label, _) = status_pill(&AgentStatus::Unknown("🦀✨🚀🔥🎉🌟⚡".to_owned()));
        assert_eq!(utf8_label.chars().count(), 6);
        assert_eq!(status_pill(&AgentStatus::Unknown(String::new())).0, "UNK");

        // The fleet's `error` has its own pill, in a colour no other status has, and its
        // own state on a dock row; any other status Stage does not know stays neutral.
        let error = AgentStatus::parse(" Error ");
        let (label, color) = status_pill(&error);
        assert_eq!(label, "ERROR");
        assert_ne!(color, unk_color);
        assert!(color[0] > 0.9 && color[1] < 0.5, "{color:?}");
        let agent = |status: AgentStatus| FleetAgent {
            name: " atlas\u{7} ".to_owned(),
            status,
            backend: "claude".to_owned(),
            ..FleetAgent::default()
        };
        use glyph_ui::DockAgentState as State;
        for (status, state) in [
            (AgentStatus::Processing, State::Running),
            (AgentStatus::Waiting, State::Waiting),
            (AgentStatus::Idle, State::Idle),
            (AgentStatus::Ended, State::Ended),
            (error, State::Error),
            (
                AgentStatus::Unknown("bootstrapping".to_owned()),
                State::Unknown,
            ),
        ] {
            let row = dock_agent(&agent(status));
            assert_eq!(
                (row.state, row.name.as_str(), row.harness.as_str()),
                (state, "atlas", "claude")
            );
        }

        let agent = sample_agent("builder", AgentStatus::Waiting);
        let json = serde_json::to_string(&agent).expect("serialize");
        let parsed: FleetAgent = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed, agent);
    }

    #[test]
    fn terminal_matching_and_badge_formatting_avoid_prefix_collisions() {
        let agents = vec![
            sample_agent("worker", AgentStatus::Idle),
            sample_agent("worker-2", AgentStatus::Waiting),
            FleetAgent {
                name: "reviewer".to_owned(),
                host: "host-a".to_owned(),
                status: AgentStatus::Processing,
                session: "custom-sess-99".to_owned(),
                backend: "claude".to_owned(),
                ..FleetAgent::default()
            },
        ];

        let m = match_terminal_to_agent(&agents, Some("custom-sess-99"), "zsh").expect("session");
        assert_eq!(m.name, "reviewer");
        let m = match_terminal_to_agent(&agents, Some("agent-worker-2"), "shell").expect("prefix");
        assert_eq!(m.name, "worker-2");
        let m = match_terminal_to_agent(&agents, Some("worker"), "shell").expect("name");
        assert_eq!(m.name, "worker");

        assert!(match_terminal_to_agent(&agents, Some("stage-123-1"), "worker-2 — bash").is_none());
        assert!(match_terminal_to_agent(&agents, Some("stage-123-1"), "worker").is_none());

        let m = match_terminal_to_agent(&agents, None, "worker-2").expect("exact title");
        assert_eq!(m.name, "worker-2");
        assert!(match_terminal_to_agent(&agents, None, "worker-2 — bash").is_none());
        assert!(match_terminal_to_agent(&agents, None, "ssh worker").is_none());
        assert!(match_terminal_to_agent(&agents, Some("myworker"), "myworker — zsh").is_none());

        let bridge = FleetBridge::from_static(agents);
        assert!(bridge.is_enabled());
        let (compact, _) = bridge
            .badge_for_terminal(Some("agent-worker-2"), "worker-2 — zsh")
            .expect("compact badge");
        assert_eq!(compact, "WAIT");

        let (prefixed_collision, _) = bridge
            .badge_for_terminal(Some("agent-worker"), "worker-2")
            .expect("prefixed badge on substring collision");
        assert_eq!(prefixed_collision, "worker: IDLE");

        let (prefixed, _) = bridge
            .badge_for_terminal(Some("custom-sess-99"), "zsh")
            .expect("prefixed badge");
        assert_eq!(prefixed, "reviewer: RUN");

        // Cross-host same-name isolation: local terminal matches only `local_host` ("omega"),
        // never an alphabetically earlier remote host ("alpha").
        let cross_host = FleetBridge::from_static_with_host(
            vec![
                FleetAgent {
                    name: "lead".to_owned(),
                    host: "alpha".to_owned(),
                    status: AgentStatus::Waiting,
                    session: "agent-lead".to_owned(),
                    backend: "agy".to_owned(),
                    ..FleetAgent::default()
                },
                FleetAgent {
                    name: "lead".to_owned(),
                    host: "omega".to_owned(),
                    status: AgentStatus::Processing,
                    session: "agent-lead".to_owned(),
                    backend: "agy".to_owned(),
                    ..FleetAgent::default()
                },
                FleetAgent {
                    name: "only-remote".to_owned(),
                    host: "alpha".to_owned(),
                    status: AgentStatus::Waiting,
                    session: "agent-only-remote".to_owned(),
                    backend: "agy".to_owned(),
                    ..FleetAgent::default()
                },
            ],
            Some("omega".to_owned()),
        );
        let (local_badge, _) = cross_host
            .badge_for_terminal(Some("agent-lead"), "zsh")
            .expect("local lead badge");
        assert_eq!(local_badge, "lead: RUN");
        assert!(
            cross_host
                .badge_for_terminal(Some("agent-only-remote"), "zsh")
                .is_none(),
            "remote-only agent must never badge a local terminal"
        );

        // Long / control-char agent names are sanitized and capped.
        let noisy = FleetAgent {
            name: "agent\x1b[31m-very-long-name-exceeding-twenty-four-chars".to_owned(),
            host: "omega".to_owned(),
            status: AgentStatus::Idle,
            session: "s".to_owned(),
            backend: "agy".to_owned(),
            ..FleetAgent::default()
        };
        let (clean_badge, _) = format_agent_badge(&noisy, "zsh");
        assert!(!clean_badge.chars().any(char::is_control));
        assert!(clean_badge.contains('…'), "{clean_badge}");

        let disabled = FleetBridge::disabled();
        assert!(!disabled.is_enabled());
        assert!(disabled.fleet.is_none());
        assert!(disabled.agents().is_empty());
        assert!(disabled
            .badge_for_terminal(Some("agent-worker"), "worker")
            .is_none());
        let dj = disabled.query_json();
        assert_eq!(dj["adapter"], "fleet");
        assert_eq!(dj["enabled"], false);
        assert_eq!(dj["connected"], false);
        assert_eq!(dj["transport"], "control.sock");
        assert_eq!(dj["count"], 0);
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = PathBuf::from(format!("/tmp/gfb-{prefix}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn socket_discovery_respects_no_fleet_explicit_agent_program_and_home_before_bind() {
        use std::os::unix::net::UnixListener;

        let tmp = TempDir::new("disc");
        let explicit_sock = tmp.path.join("explicit.sock");
        let _l1 = UnixListener::bind(&explicit_sock).expect("bind explicit");
        let agent_program = tmp.path.join("custom-bin/agent");
        let home_dir = tmp.path.join("home");
        let home_rmux = home_dir.join(".local/bin/.rmuxai");
        std::fs::create_dir_all(&home_rmux).expect("mkdir home .rmuxai");
        let reg_file = tmp.path.join("not-a-socket");
        std::fs::write(&reg_file, b"text").expect("write regular file");
        let disc = |no: Option<&str>, explicit: Option<&Path>, prog: Option<&Path>, home| {
            discover_control_socket_with(no, explicit.map(Path::as_os_str), prog, home)
        };

        // GLYPH_NO_FLEET=1 / true disables discovery outright.
        for no in ["1", "TRUE"] {
            assert_eq!(
                disc(
                    Some(no),
                    Some(&explicit_sock),
                    Some(&agent_program),
                    Some(&home_dir)
                ),
                None
            );
        }
        // An explicit socket wins over the agent program and HOME, even before bind.
        assert_eq!(
            disc(
                Some("0"),
                Some(&explicit_sock),
                Some(&agent_program),
                Some(&home_dir)
            ),
            Some(explicit_sock.clone())
        );
        let future_sock = tmp.path.join("future.sock");
        assert_eq!(
            disc(None, Some(&future_sock), None, Some(&home_dir)),
            Some(future_sock)
        );
        // An existing non-socket file is refused.
        assert_eq!(disc(None, Some(&reg_file), None, Some(&home_dir)), None);
        // Beside an absolute agent program (fleet-client's rule), even before bind.
        assert_eq!(
            disc(None, None, Some(&agent_program), Some(&home_dir)),
            Some(tmp.path.join("custom-bin/.rmuxai/bus/control.sock"))
        );
        // A bare (PATH-less) `agent` falls through to HOME/.local/bin/.rmuxai.
        assert_eq!(
            disc(None, None, Some(Path::new("agent")), Some(&home_dir)),
            Some(home_rmux.join("bus/control.sock"))
        );
        // A home without rmuxai installed: zero-thread no-op.
        assert_eq!(
            disc(None, None, None, Some(&tmp.path.join("empty-home"))),
            None
        );
    }

    fn row(name: &str, status: &str) -> AgentRow {
        AgentRow {
            name: name.to_owned(),
            backend: "agy".to_owned(),
            status: status.to_owned(),
            live: true,
            session: format!("agent-{name}"),
            session_id: format!("sess-{name}"),
            ..AgentRow::default()
        }
    }

    fn status(host: &str, agent: &str, status: &str, hook: &str) -> KindedEvent {
        KindedEvent::Status(StatusEvent {
            host: host.to_owned(),
            agent: agent.to_owned(),
            status: status.to_owned(),
            event: hook.to_owned(),
            ..StatusEvent::default()
        })
    }

    // ── End to end over fleet-client's FakeBus ──────────────────────────────────────────────

    /// Counts wakes so a test can wait on the bridge (a condvar with a ceiling, never a sleep).
    #[derive(Default)]
    struct Wakes {
        n: Mutex<u64>,
        cv: Condvar,
    }

    impl Wakes {
        fn callback(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
            let me = Arc::clone(self);
            Arc::new(move || {
                *me.n.lock().expect("wakes") += 1;
                me.cv.notify_all();
            })
        }

        fn wait_for(&self, what: &str, mut pred: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut n = self.n.lock().expect("wakes");
            while !pred() {
                let left = deadline.saturating_duration_since(Instant::now());
                assert!(!left.is_zero(), "timed out waiting for {what}");
                n = self.cv.wait_timeout(n, left).expect("wakes").0;
            }
        }
    }

    fn fake_view(agents: Vec<AgentRow>) -> View {
        View {
            host: "node-1".to_owned(),
            hosts: vec![HostView {
                host: "node-1".to_owned(),
                reachable: true,
                agents,
                ..HostView::default()
            }],
            ..View::default()
        }
    }

    fn status_of(bridge: &FleetBridge, name: &str) -> Option<AgentStatus> {
        bridge
            .agents()
            .into_iter()
            .find(|a| a.name == name)
            .map(|a| a.status)
    }

    /// Stage is woken (its `fleet_dirty` set) only when what it shows changed: a published
    /// snapshot whose difference Stage doesn't project leaves it alone.
    #[test]
    fn only_a_changed_projection_marks_stage_dirty() {
        let seen = Mutex::new(Arc::default());
        let gen = AtomicU64::new(0);
        let mut snap = fleet_client::Snapshot {
            connected: true,
            local_host: Some("node-1".to_owned()),
            ..fleet_client::Snapshot::default()
        };
        snap.model.view = fake_view(vec![row("builder", "idle")]);
        assert!(reproject(&seen, &gen, &snap), "the first view is news");
        assert_eq!(gen.load(Ordering::Acquire), 1);
        snap.version += 1;
        snap.model.view.hosts[0].agents[0].detail = "unprojected-detail".to_owned();
        snap.touched = vec![("node-1".to_owned(), "builder".to_owned())];
        assert!(
            !reproject(&seen, &gen, &snap),
            "a change Stage doesn't show leaves fleet_dirty false"
        );
        assert_eq!(gen.load(Ordering::Acquire), 1);
        snap.model.view.hosts[0].agents[0].session_id = "sess-other".to_owned();
        assert!(
            reproject(&seen, &gen, &snap),
            "projected session_id change marks stage dirty"
        );
        assert_eq!(gen.load(Ordering::Acquire), 2);
        assert_eq!(seen.lock().unwrap().agents[0].session_id, "sess-other");
        snap.model.view.hosts[0].agents[0].status = "waiting".to_owned();
        assert!(reproject(&seen, &gen, &snap));
        assert_eq!(gen.load(Ordering::Acquire), 3);
        assert_eq!(seen.lock().unwrap().agents[0].status, AgentStatus::Waiting);
    }

    /// The groups Stage shows are each reachable peer's, as the fleet's linked hosts report
    /// them; the local host and unreachable peers add none.
    #[test]
    fn host_groups_are_the_reachable_linked_hosts_groups() {
        let seen = Mutex::new(Arc::default());
        let gen = AtomicU64::new(0);
        let mut snap = fleet_client::Snapshot {
            connected: true,
            local_host: Some("node-1".to_owned()),
            ..fleet_client::Snapshot::default()
        };
        snap.model.view = fake_view(Vec::new());
        snap.model.view.hosts[0].termd_namespaces = vec!["mine".to_owned()];
        for (host, reachable) in [("peer-a", true), ("peer-b", false)] {
            snap.model.view.hosts.push(HostView {
                host: host.to_owned(),
                reachable,
                termd_namespaces: vec!["default".to_owned()],
                ..HostView::default()
            });
        }
        assert!(reproject(&seen, &gen, &snap));
        assert_eq!(
            seen.lock().unwrap().host_groups,
            vec![("peer-a".to_owned(), vec!["default".to_owned()])]
        );
    }

    #[test]
    fn fake_bus_connects_reads_view_and_applies_live_events() {
        let bus = FakeBus::start("node-1");
        bus.set_view(fake_view(vec![row("builder", "processing")]));
        let wakes = Arc::new(Wakes::default());
        let bridge = FleetBridge::start_with_socket(bus.control_path(), wakes.callback());
        assert!(bridge.is_enabled());
        wakes.wait_for("the first view", || bridge.agents().len() == 1);
        assert_eq!(bridge.local_host().as_deref(), Some("node-1"));
        assert_eq!(bridge.stream_socket(), Some(bus.stream_path()));
        let q = bridge.query_json();
        assert_eq!(q["connected"], true);
        assert_eq!(q["transport"], "control.sock");
        assert_eq!(q["count"], 1);
        assert_eq!(q["agents"][0]["name"], "builder");
        assert_eq!(q["agents"][0]["status"], "processing");
        let reads = bus.requests_of(OP_VIEW);
        assert_eq!(
            reads[0].payload["only"],
            serde_json::json!(["agents", "roster"])
        );
        assert_eq!(bus.subscriber_count(), 1);

        // An in-place status event updates the pill without a read.
        bus.push_event(status("node-1", "builder", "processing", "PostToolUse"));
        bus.edit_view(|v| v.hosts[0].agents[0].status = "waiting".to_owned());
        bus.push_event(status("node-1", "builder", "waiting", "PermissionRequest"));
        wakes.wait_for("waiting", || {
            status_of(&bridge, "builder") == Some(AgentStatus::Waiting)
        });
        assert_eq!(
            bridge.badge_for_terminal(Some("agent-builder"), "zsh"),
            Some(format_agent_badge(&bridge.agents()[0], "zsh"))
        );

        // A spawned agent is read in.
        bus.edit_view(|v| v.hosts[0].agents.push(row("helper", "idle")));
        bus.push_event(KindedEvent::Agent(AgentChangeEvent {
            host: "node-1".to_owned(),
            agent: "helper".to_owned(),
            change: "spawned".to_owned(),
            ..AgentChangeEvent::default()
        }));
        wakes.wait_for("the spawned agent", || {
            status_of(&bridge, "helper") == Some(AgentStatus::Idle)
        });
    }

    #[test]
    fn fake_bus_drop_and_return_resubscribes_and_reads_afresh() {
        let mut bus = FakeBus::start("node-1");
        bus.set_view(fake_view(vec![row("builder", "idle")]));
        let wakes = Arc::new(Wakes::default());
        let bridge = FleetBridge::start_with_socket(bus.control_path(), wakes.callback());
        wakes.wait_for("the first view", || bridge.agents().len() == 1);
        let reads = bus.requests_of(OP_VIEW).len();

        bus.go_down();
        wakes.wait_for("down", || {
            !bridge.query_json()["connected"].as_bool().unwrap_or(true)
        });
        assert!(bridge.query_json()["last_error"].is_string());
        assert_eq!(bridge.agents().len(), 1, "the last agents stay while down");
        assert!(
            bridge.live_agents().is_empty(),
            "live_agents() suppresses stale palette entries while disconnected"
        );
        assert_eq!(
            bridge.badge_for_terminal(Some("agent-builder"), "zsh"),
            None,
            "live badges are suppressed while disconnected so pills never go stale"
        );

        bus.edit_view(|v| v.hosts[0].agents.push(row("helper", "processing")));
        bus.come_up();
        wakes.wait_for("the new bus's view", || bridge.agents().len() == 2);
        assert_eq!(bridge.live_agents().len(), 2);
        assert!(bridge.query_json()["connected"].as_bool().unwrap_or(false));
        assert_eq!(bridge.query_json()["last_error"], serde_json::Value::Null);
        assert!(bus.hellos() >= 2);
        assert_eq!(bus.subscriber_count(), 1);
        assert!(bus.requests_of(OP_VIEW).len() > reads);

        // A caller's refresh reads again.
        let before = bus.requests_of(OP_VIEW).len();
        bridge.request_refresh();
        bus.wait_requests("a refresh read", |r| {
            r.iter().filter(|x| x.rpc == OP_VIEW).count() > before
        });
        drop(bridge);
        bus.wait_subscribers(0);
    }

    #[test]
    fn fake_bus_projects_live_roster_and_dispatches_op_spawn() {
        use fleet_client::{RosterView, RosterViewEntry, OP_SPAWN};

        let bus = FakeBus::start("node-1");
        let mut view = fake_view(Vec::new());
        view.hosts[0].roster = Some(RosterView {
            harnesses: vec!["claude".into(), "agy".into()],
            entries: vec![RosterViewEntry {
                key: "claude/opus@high".into(),
                harness: "claude".into(),
                model: "opus".into(),
                effort: Some("high".into()),
                available: true,
                tasks: vec!["review".into()],
                ..Default::default()
            }],
            ..Default::default()
        });
        bus.set_view(view);
        bus.set_reply(
            OP_SPAWN,
            Ok(serde_json::json!({
                "name": "rev-1",
                "host": "node-1",
                "status": "idle",
            })),
        );
        let wakes = Arc::new(Wakes::default());
        let bridge = FleetBridge::start_with_socket(bus.control_path(), wakes.callback());
        wakes.wait_for("roster loaded", || {
            bridge.roster().usable_count_for_host("node-1") == 1
        });
        assert_eq!(
            bridge.roster().resolve_auto_pick("node-1", "review"),
            Some(("claude".into(), "opus".into(), Some("high".into())))
        );

        let ticket = bridge
            .spawn_agent(&SpawnRequest {
                name: "rev-1".into(),
                backend: "claude".into(),
                model: Some("opus".into()),
                effort: Some("high".into()),
                trust_workspace: true,
                ..Default::default()
            })
            .expect("spawn_agent");
        let mut replies = Vec::new();
        wakes.wait_for("spawn reply", || {
            replies = bridge.take_replies();
            !replies.is_empty()
        });
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].ticket, ticket);
        let resp = fleet_client::decode_spawn_reply(&replies[0]).expect("decode spawn reply");
        assert_eq!(resp.name, "rev-1");
        assert_eq!(resp.host, "node-1");
        let sent = bus.requests_of(OP_SPAWN);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].payload["name"], "rev-1");
        assert_eq!(sent[0].payload["trust_workspace"], true);
    }

    #[test]
    fn match_terminal_to_agent_for_host_separates_local_and_remote_hosts() {
        let agents = vec![
            FleetAgent {
                name: "lead".to_owned(),
                host: "workstation-1".to_owned(),
                status: AgentStatus::Processing,
                session: "agent-lead".to_owned(),
                backend: "agy".to_owned(),
                ..FleetAgent::default()
            },
            FleetAgent {
                name: "lead".to_owned(),
                host: "peer-mac".to_owned(),
                status: AgentStatus::Waiting,
                session: "agent-lead".to_owned(),
                backend: "claude".to_owned(),
                ..FleetAgent::default()
            },
            FleetAgent {
                name: "m2-helper".to_owned(),
                host: "peer-mac".to_owned(),
                status: AgentStatus::Idle,
                session: "custom-m2-sess".to_owned(),
                backend: "claude".to_owned(),
                ..FleetAgent::default()
            },
            FleetAgent {
                name: "hostless".to_owned(),
                host: String::new(),
                status: AgentStatus::Idle,
                session: "agent-hostless".to_owned(),
                backend: "agy".to_owned(),
                ..FleetAgent::default()
            },
        ];

        // Local terminal (`terminal_host = None`) matches local host + hostless agents only.
        let local = match_terminal_to_agent_for_host(
            &agents,
            "workstation-1",
            None,
            Some("agent-lead"),
            "zsh",
        )
        .expect("local match");
        assert_eq!(local.host, "workstation-1");
        assert_eq!(local.status, AgentStatus::Processing);
        assert!(match_terminal_to_agent_for_host(
            &agents,
            "workstation-1",
            None,
            Some("custom-m2-sess"),
            "zsh"
        )
        .is_none());
        let hostless = match_terminal_to_agent_for_host(
            &agents,
            "workstation-1",
            None,
            Some("agent-hostless"),
            "zsh",
        )
        .expect("hostless local fallback");
        assert_eq!(hostless.name, "hostless");

        // Remote terminal (`terminal_host = Some("peer-mac")`) matches peer-mac strictly.
        let remote_prefix = match_terminal_to_agent_for_host(
            &agents,
            "workstation-1",
            Some("peer-mac"),
            Some("agent-lead"),
            "zsh",
        )
        .expect("remote agent- prefix");
        assert_eq!(remote_prefix.host, "peer-mac");
        assert_eq!(remote_prefix.status, AgentStatus::Waiting);

        let remote_sess = match_terminal_to_agent_for_host(
            &agents,
            "workstation-1",
            Some("peer-mac"),
            Some("custom-m2-sess"),
            "zsh",
        )
        .expect("remote session");
        assert_eq!(remote_sess.name, "m2-helper");

        let remote_name = match_terminal_to_agent_for_host(
            &agents,
            "workstation-1",
            Some("peer-mac"),
            Some("m2-helper"),
            "zsh",
        )
        .expect("remote name");
        assert_eq!(remote_name.name, "m2-helper");

        // Authoritative non-matching remote termd_id must NOT fall back to title.
        assert!(match_terminal_to_agent_for_host(
            &agents,
            "workstation-1",
            Some("peer-mac"),
            Some("stage-999"),
            "lead",
        )
        .is_none());

        // Remote title fallback when termd_id is absent (exact name, agent-name, or name@host).
        assert_eq!(
            match_terminal_to_agent_for_host(
                &agents,
                "workstation-1",
                Some("peer-mac"),
                None,
                "lead"
            )
            .map(|a| (a.host.as_str(), a.name.as_str())),
            Some(("peer-mac", "lead"))
        );
        assert_eq!(
            match_terminal_to_agent_for_host(
                &agents,
                "workstation-1",
                Some("peer-mac"),
                None,
                "lead@peer-mac"
            )
            .map(|a| (a.host.as_str(), a.name.as_str())),
            Some(("peer-mac", "lead"))
        );
        assert!(match_terminal_to_agent_for_host(
            &agents,
            "workstation-1",
            Some("peer-mac"),
            None,
            "ssh lead"
        )
        .is_none());

        // Hostless agents must NEVER match an explicit remote host; blank remote host matches none.
        assert!(match_terminal_to_agent_for_host(
            &agents,
            "workstation-1",
            Some("peer-mac"),
            Some("agent-hostless"),
            "hostless"
        )
        .is_none());
        assert!(match_terminal_to_agent_for_host(
            &agents,
            "workstation-1",
            Some("  "),
            Some("agent-lead"),
            "lead"
        )
        .is_none());
    }

    #[test]
    fn project_agents_carries_extended_metadata_and_bridge_exposes_sockets_and_send() {
        use fleet_client::OP_SEND;

        let bus = FakeBus::start("node-1");
        let mut r = row("worker", "waiting");
        r.namespace = "agents".to_owned();
        r.session_id = "sess-42".to_owned();
        r.parent = "lead@node-1".to_owned();
        r.tool = "Bash".to_owned();
        r.tool_input = r#"{"command":"cargo test"}"#.to_owned();
        r.cwd = "/workspace/glyph3d-rs".to_owned();
        bus.set_view(fake_view(vec![r]));
        bus.set_reply(
            OP_SEND,
            Ok(serde_json::json!({
                "status": "held",
                "held": true,
                "held_count": 1,
                "held_until": "idle",
            })),
        );

        let wakes = Arc::new(Wakes::default());
        let bridge = FleetBridge::start_with_socket(bus.control_path(), wakes.callback());
        assert_eq!(bridge.control_socket(), Some(bus.control_path()));
        wakes.wait_for("projected extended metadata", || bridge.agents().len() == 1);
        assert_eq!(bridge.stream_socket(), Some(bus.stream_path()));

        let projected = &bridge.agents()[0];
        assert_eq!(projected.name, "worker");
        assert_eq!(projected.host, "node-1");
        assert_eq!(projected.status, AgentStatus::Waiting);
        assert_eq!(projected.namespace, "agents");
        assert_eq!(projected.session_id, "sess-42");
        assert_eq!(projected.parent, "lead@node-1");
        assert_eq!(projected.tool, "Bash");
        assert_eq!(projected.tool_input, r#"{"command":"cargo test"}"#);
        assert_eq!(projected.cwd, "/workspace/glyph3d-rs");

        // Legacy JSON without extended fields still deserializes cleanly via #[serde(default)].
        let legacy: FleetAgent = serde_json::from_str(
            r#"{"name":"legacy","host":"h1","status":"idle","session":"s1","backend":"agy"}"#,
        )
        .expect("legacy json deserializes");
        assert_eq!(legacy.name, "legacy");
        assert_eq!(legacy.namespace, "");
        assert_eq!(legacy.session_id, "");
        assert_eq!(legacy.cwd, "");

        // Non-blocking OP_SEND dispatch works for local and remote targets; empty/disabled error.
        assert!(bridge.send_agent_message("", None, "hi").is_err());
        assert!(bridge.send_agent_message("worker", None, "   ").is_err());
        assert!(FleetBridge::disabled()
            .send_agent_message("worker", None, "hi")
            .is_err());

        bridge
            .send_agent_message("worker", Some("peer-2"), "ship it")
            .expect("send_agent_message");
        bus.wait_requests("OP_SEND request", |reqs| {
            reqs.iter().any(|r| r.rpc == OP_SEND)
        });
        let sends = bus.requests_of(OP_SEND);
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].target, "peer-2");
        assert_eq!(sends[0].payload["agent"], "worker");
        assert_eq!(sends[0].payload["message"], "ship it");
        assert_eq!(sends[0].payload["from"], "user");
        assert_eq!(sends[0].payload["now"], false);
    }
}
