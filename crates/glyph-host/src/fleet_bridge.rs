//! Optional host-side fleet/agent status adapter (`ControlCommand::QueryAdapter { name: "fleet" }`)
//! mapping live terminal sessions to titlebar status pills and Command Palette quick-jump entries.
//!
//! Kept strictly inside `glyph-host` so `glyph-wm` and `glyph-port` remain 100% agent-agnostic.
//!
//! ## Event-Driven Transport (`control.sock`)
//! Connects directly to the local fleet bus Unix socket (`<bus_dir>/control.sock`) using the
//! `agent-wire` NDJSON protocol (`hello` -> `events_subscribe` -> `rpc fleet`) with zero polling
//! timers and zero subprocess spawning:
//! - Connected I/O blocks on `poll([sock_fd, wake_rd], -1)`, applying pushed `StatusEvent` updates
//!   in-place instantaneously and re-fetching `rpc fleet` snapshots on `AgentChangeEvent` /
//!   `ChangedEvent` / `request_refresh()`.
//! - Disconnected waits use kernel `inotify` / `kqueue` via [`term_session::fs_watch::SocketWatcher`]
//!   (parking on `wake_rd` if the bus parent directory does not yet exist) so rebinds reconnect
//!   immediately with zero idle wakeups.
//! - Degrades to a zero-thread, zero-overhead no-op when `GLYPH_NO_FLEET=1` (or
//!   `GLYPH_STAGE_NO_FLEET=1`) or when no `control.sock` is discovered at startup.
//! - **Namespace scope:** [`match_terminal_to_agent`] requires an exact match on the terminal's
//!   `termd_id` (or exact title match against an agent's session/name) to avoid false-positive
//!   status pills.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[cfg(unix)]
use std::io::{ErrorKind, Read, Write};
#[cfg(unix)]
use std::net::Shutdown;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
use agent_wire::{
    parse_control_line_bytes, ControlHelloData, ControlHostResult, ControlLine, ControlOp,
    ControlRequest, FleetHost, FleetView, KindedEvent, StatusEvent, AGENT_CHANGE_REMOVED,
    CHANGED_AGENTS, CHANGED_STATE, CHANGED_STORE, CONNECTED_START, OP_FLEET,
};
#[cfg(unix)]
use term_session::fs_watch::{SocketWatcher, WatchEvent, WatchWake};

/// Maximum accepted NDJSON line from `control.sock` (matches the bus's 16 MiB cap).
#[cfg(unix)]
const MAX_CONTROL_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Syscall write ceiling against a wedged bus (not a polling timer).
#[cfg(unix)]
const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Client identifier advertised in `ControlOp::Hello`.
#[cfg(unix)]
const CONTROL_CLIENT_NAME: &str = "glyph-stage";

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
}

/// Map an [`AgentStatus`] to a compact `(label, sRGB accent color)` titlebar status pill.
#[must_use]
pub fn status_pill(status: &AgentStatus) -> (String, [f32; 4]) {
    match status {
        AgentStatus::Processing => ("RUN".to_owned(), [0.22, 0.82, 0.56, 1.0]),
        AgentStatus::Waiting => ("WAIT".to_owned(), [0.95, 0.68, 0.18, 1.0]),
        AgentStatus::Idle => ("IDLE".to_owned(), [0.46, 0.64, 0.88, 1.0]),
        AgentStatus::Ended => ("END".to_owned(), [0.52, 0.54, 0.58, 1.0]),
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

#[cfg(unix)]
#[derive(Clone, Debug, PartialEq, Eq)]
struct HostStamp {
    bus_instance: String,
    host_ver: u64,
}

#[cfg(unix)]
impl HostStamp {
    fn from_raw(bus_instance: &str, host_ver: u64) -> Option<Self> {
        if host_ver == 0 {
            return None;
        }
        Some(Self {
            bus_instance: bus_instance.trim().to_owned(),
            host_ver,
        })
    }

    /// Returns `true` when `incoming` is strictly older than `self` on the same bus instance.
    fn is_newer_than(&self, incoming: &Self) -> bool {
        if !self.bus_instance.is_empty()
            && !incoming.bus_instance.is_empty()
            && self.bus_instance != incoming.bus_instance
        {
            // Different bus_instance means a bus restart; never treat the new instance as stale.
            return false;
        }
        incoming.host_ver < self.host_ver
    }
}

#[cfg(unix)]
struct ParsedHostSnapshot {
    host: String,
    stamp: Option<HostStamp>,
    agents: Vec<FleetAgent>,
}

#[cfg(unix)]
fn flatten_wire_agents(
    wire_agents: &[agent_wire::FleetAgent],
    host: &str,
    depth: usize,
    out: &mut Vec<FleetAgent>,
) {
    if depth > 32 {
        return;
    }
    for wa in wire_agents {
        let name = wa.name.trim();
        if wa.live && !name.is_empty() {
            out.push(FleetAgent {
                name: name.to_owned(),
                host: host.to_owned(),
                status: AgentStatus::parse(&wa.status),
                session: wa.session.clone(),
                backend: wa.backend.clone(),
            });
        }
        if !wa.children.is_empty() {
            flatten_wire_agents(&wa.children, host, depth + 1, out);
        }
    }
}

#[cfg(unix)]
fn parse_fleet_rpc_hosts(raw: &str, default_host: &str) -> Result<Vec<ParsedHostSnapshot>, String> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid fleet RPC JSON: {e}"))?;
    let Some(map) = val.as_object() else {
        return Err("expected JSON object in fleet RPC reply".to_owned());
    };
    if map.is_empty() {
        return Ok(Vec::new());
    }

    let is_host_result_map = map.values().all(|v| {
        v.as_object()
            .is_some_and(|o| o.get("ok").is_some_and(serde_json::Value::is_boolean))
    });

    let mut hosts = Vec::new();
    if is_host_result_map {
        let by_host: BTreeMap<String, ControlHostResult> = serde_json::from_value(val)
            .map_err(|e| format!("invalid fleet host-map reply: {e}"))?;
        for (host_key, res) in by_host {
            if !res.ok {
                continue;
            }
            let Some(data) = res.data else {
                continue;
            };
            // Skip one undecodable peer host rather than poisoning the entire multi-host snapshot.
            let fh: FleetHost = match serde_json::from_str(data.get()) {
                Ok(fh) => fh,
                Err(e) => {
                    log::warn!(
                        "glyph-host fleet bridge: skipping invalid FleetHost for {host_key}: {e}"
                    );
                    continue;
                }
            };
            let host_name = if fh.host.trim().is_empty() {
                host_key.as_str()
            } else {
                fh.host.trim()
            };
            let mut agents = Vec::new();
            flatten_wire_agents(&fh.agents, host_name, 0, &mut agents);
            hosts.push(ParsedHostSnapshot {
                host: host_name.to_owned(),
                stamp: HostStamp::from_raw(&fh.bus_instance, fh.host_ver),
                agents,
            });
        }
        return Ok(hosts);
    }

    if map.get("hosts").is_some_and(serde_json::Value::is_array) {
        let view: FleetView =
            serde_json::from_value(val).map_err(|e| format!("invalid FleetView reply: {e}"))?;
        for fh in &view.hosts {
            let host_name = if fh.host.trim().is_empty() {
                default_host
            } else {
                fh.host.trim()
            };
            let mut agents = Vec::new();
            flatten_wire_agents(&fh.agents, host_name, 0, &mut agents);
            hosts.push(ParsedHostSnapshot {
                host: host_name.to_owned(),
                stamp: HostStamp::from_raw(&fh.bus_instance, fh.host_ver),
                agents,
            });
        }
        return Ok(hosts);
    }

    let fh: FleetHost =
        serde_json::from_value(val).map_err(|e| format!("invalid FleetHost reply: {e}"))?;
    let host_name = if fh.host.trim().is_empty() {
        default_host
    } else {
        fh.host.trim()
    };
    let mut agents = Vec::new();
    flatten_wire_agents(&fh.agents, host_name, 0, &mut agents);
    hosts.push(ParsedHostSnapshot {
        host: host_name.to_owned(),
        stamp: HostStamp::from_raw(&fh.bus_instance, fh.host_ver),
        agents,
    });
    Ok(hosts)
}

/// Parse an `agent-wire` `OP_FLEET` reply payload (`ControlResponse.data`) into a flattened list
/// of [`FleetAgent`]s.
///
/// Handles:
/// - `target: "all"` map (`BTreeMap<String, ControlHostResult>`) where each host's `data` is a
///   [`agent_wire::FleetHost`] with nested `children` trees;
/// - single-host [`agent_wire::FleetHost`] objects;
/// - combined [`agent_wire::FleetView`] (`{"hosts": [...]}`) documents.
#[cfg(unix)]
pub fn parse_fleet_rpc_data(raw: &str, default_host: &str) -> Result<Vec<FleetAgent>, String> {
    let hosts = parse_fleet_rpc_hosts(raw, default_host)?;
    let mut out = Vec::new();
    for h in hosts {
        out.extend(h.agents);
    }
    Ok(out)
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
        Some(local) => a.host.is_empty() || a.host == local,
        None => true,
    };

    if let Some(tid) = termd_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(a) = agents
            .iter()
            .find(|a| scope_ok(a) && !a.session.is_empty() && a.session == tid)
        {
            return Some(a);
        }
        if let Some(stripped) = tid.strip_prefix("agent-") {
            if let Some(a) = agents
                .iter()
                .find(|a| scope_ok(a) && !a.name.is_empty() && a.name == stripped)
            {
                return Some(a);
            }
        }
        return agents
            .iter()
            .find(|a| scope_ok(a) && !a.name.is_empty() && a.name == tid);
    }

    let trimmed_title = title.trim();
    if trimmed_title.is_empty() {
        return None;
    }

    if let Some(a) = agents
        .iter()
        .find(|a| scope_ok(a) && !a.session.is_empty() && a.session == trimmed_title)
    {
        return Some(a);
    }
    if let Some(stripped) = trimmed_title.strip_prefix("agent-") {
        if let Some(a) = agents
            .iter()
            .find(|a| scope_ok(a) && !a.name.is_empty() && a.name == stripped)
        {
            return Some(a);
        }
    }
    agents
        .iter()
        .find(|a| scope_ok(a) && !a.name.is_empty() && a.name == trimmed_title)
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

const MAX_BADGE_NAME_CHARS: usize = 24;

pub(crate) fn sanitize_badge_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned();
    let count = cleaned.chars().count();
    if count <= MAX_BADGE_NAME_CHARS {
        return cleaned;
    }
    let mut truncated: String = cleaned.chars().take(MAX_BADGE_NAME_CHARS - 1).collect();
    truncated.push('…');
    truncated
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

fn find_agent_bin_dir(path_env: Option<&OsStr>) -> Option<PathBuf> {
    let path_env = path_env?;
    for dir in std::env::split_paths(path_env) {
        let candidate = dir.join("agent");
        if candidate.is_file() {
            // Match `wall-agents` discovery: use the PATH entry's own parent directory (do not
            // canonicalize symlinks away from `~/.local/bin/.rmuxai/bus/control.sock`).
            return Some(dir);
        }
    }
    None
}

/// Pure, testable `<bus_dir>/control.sock` discovery matching [`discover_control_socket`]'s rules:
/// 1. Disabled (`None`) when `no_fleet` is `"1"` or `"true"`.
/// 2. Explicit `GLYPH_BUS_CONTROL_SOCKET` if non-empty (returned even before the socket exists so
///    `SocketWatcher` connects automatically once the bus binds; rejected only if an existing
///    non-socket file occupies that path).
/// 3. `<agent binary dir>/.rmuxai/bus/control.sock` when an `agent` binary directory is found.
/// 4. Default `$HOME/.local/bin/.rmuxai/bus/control.sock` when `$HOME/.local/bin/.rmuxai` or
///    `$HOME/.local/bin/agent` exists (even if `control.sock` is not yet bound).
#[must_use]
pub fn discover_control_socket_with(
    no_fleet: Option<&str>,
    explicit_socket: Option<&OsStr>,
    agent_bin_dir: Option<&Path>,
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    if no_fleet.is_some_and(is_truthy_flag) {
        return None;
    }
    if let Some(explicit) = explicit_socket.filter(|s| !s.is_empty()) {
        let p = PathBuf::from(explicit);
        #[cfg(unix)]
        if let Ok(meta) = std::fs::symlink_metadata(&p) {
            if !meta.file_type().is_socket() {
                return None;
            }
        }
        return Some(p);
    }
    if let Some(bin_dir) = agent_bin_dir.filter(|p| !p.as_os_str().is_empty()) {
        return Some(bin_dir.join(".rmuxai").join("bus").join("control.sock"));
    }
    if let Some(home) = home_dir.filter(|p| !p.as_os_str().is_empty()) {
        let local_bin = home.join(".local").join("bin");
        let rmux_dir = local_bin.join(".rmuxai");
        if rmux_dir.is_dir() || local_bin.join("agent").is_file() {
            return Some(rmux_dir.join("bus").join("control.sock"));
        }
    }
    None
}

/// Discover the optional fleet bus `control.sock` from environment variables and installed `agent`
/// binary location.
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
    let agent_bin_dir = find_agent_bin_dir(std::env::var_os("PATH").as_deref());
    let home_dir = std::env::var_os("HOME").map(PathBuf::from);
    discover_control_socket_with(
        no_fleet.as_deref(),
        explicit_socket.as_deref(),
        agent_bin_dir.as_deref(),
        home_dir.as_deref(),
    )
}

#[derive(Default)]
struct SharedState {
    agents: Vec<FleetAgent>,
    local_host: Option<String>,
    connected: bool,
    last_error: Option<String>,
}

struct Shared {
    state: Mutex<SharedState>,
    stop: AtomicBool,
    refresh_requested: AtomicBool,
    #[cfg(unix)]
    wake_wr: Mutex<Option<OwnedFd>>,
    #[cfg(unix)]
    watch_wake: Mutex<Option<WatchWake>>,
}

impl Shared {
    fn new(
        initial: SharedState,
        #[cfg(unix)] wake_wr: Option<OwnedFd>,
        #[cfg(unix)] watch_wake: Option<WatchWake>,
    ) -> Self {
        Self {
            state: Mutex::new(initial),
            stop: AtomicBool::new(false),
            refresh_requested: AtomicBool::new(false),
            #[cfg(unix)]
            wake_wr: Mutex::new(wake_wr),
            #[cfg(unix)]
            watch_wake: Mutex::new(watch_wake),
        }
    }

    #[cfg(unix)]
    fn signal_worker(&self) {
        if let Ok(guard) = self.wake_wr.lock() {
            if let Some(wr) = guard.as_ref() {
                signal_pipe(wr.as_raw_fd());
            }
        }
        if let Ok(guard) = self.watch_wake.lock() {
            if let Some(ww) = guard.as_ref() {
                ww.trigger();
            }
        }
    }

    #[cfg(unix)]
    fn shutdown_worker(&self) {
        self.stop.store(true, Ordering::Release);
        if let Ok(mut guard) = self.wake_wr.lock() {
            if let Some(wr) = guard.take() {
                signal_pipe(wr.as_raw_fd());
                drop(wr);
            }
        }
        if let Ok(mut guard) = self.watch_wake.lock() {
            guard.take();
        }
    }
}

#[cfg(unix)]
fn make_nonblocking_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `fds` is a valid 2-element `c_int` array for atomic `pipe2(2)`.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: Both descriptors are newly created and uniquely owned here.
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: `fds` is a valid 2-element `c_int` array for `pipe(2)`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `fds[0]` is a newly created pipe descriptor uniquely owned here.
        let rd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: `fds[1]` is a newly created pipe descriptor uniquely owned here.
        let wr = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        for fd in [rd.as_raw_fd(), wr.as_raw_fd()] {
            // SAFETY: `fd` is a live descriptor owned by `rd`/`wr`.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `fd` is live and `F_SETFL` sets `O_NONBLOCK`.
            if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `fd` is live and `F_GETFD` reads descriptor flags.
            let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if fd_flags < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `fd` is live and `F_SETFD` sets `FD_CLOEXEC`.
            if unsafe { libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) } < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok((rd, wr))
    }
}

#[cfg(unix)]
fn signal_pipe(fd: RawFd) {
    let byte: u8 = 1;
    // SAFETY: `fd` is a valid non-blocking pipe write descriptor and `&byte` is 1 readable byte.
    unsafe {
        let _ = libc::write(fd, (&byte as *const u8).cast::<libc::c_void>(), 1);
    }
}

#[cfg(unix)]
fn drain_pipe(fd: RawFd) -> bool {
    let mut buf = [0u8; 64];
    let mut read_any = false;
    loop {
        // SAFETY: `fd` is a valid non-blocking pipe read descriptor and `buf` is writable.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n > 0 {
            read_any = true;
            continue;
        }
        if n == 0 {
            return !read_any;
        }
        if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
            continue;
        }
        return false;
    }
}

#[cfg(unix)]
fn current_euid() -> u32 {
    // SAFETY: POSIX `geteuid` reads kernel credentials and cannot fail.
    unsafe { libc::geteuid() }
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> std::io::Result<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `stream` owns an open Unix socket fd, `cred` is writable storage of `len` bytes.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast::<libc::c_void>(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if len as usize != std::mem::size_of::<libc::ucred>() {
        return Err(std::io::Error::other("unexpected SO_PEERCRED length"));
    }
    Ok(cred.uid)
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
))]
fn peer_uid(stream: &UnixStream) -> std::io::Result<u32> {
    let mut euid: libc::uid_t = 0;
    let mut egid: libc::gid_t = 0;
    // SAFETY: `stream` owns an open Unix socket fd and out-pointers are valid and aligned.
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(euid)
}

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    ))
))]
fn peer_uid(_stream: &UnixStream) -> std::io::Result<u32> {
    Err(std::io::Error::new(
        ErrorKind::Unsupported,
        "peer UID verification is not supported on this platform",
    ))
}

#[cfg(unix)]
fn socket_dev_ino(path: &Path) -> Option<(u64, u64)> {
    std::fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.file_type().is_socket())
        .map(|m| (m.dev(), m.ino()))
}

#[cfg(unix)]
enum DialError {
    /// Socket path does not exist on disk yet (clean disconnected state, not an error).
    Absent,
    /// Socket exists but connecting or UID verification failed.
    Failed(String),
}

#[cfg(unix)]
fn dial_control_socket(path: &Path) -> Result<(UnixStream, Option<(u64, u64)>), DialError> {
    let inode = socket_dev_ino(path);
    let stream = UnixStream::connect(path).map_err(|e| {
        if e.kind() == ErrorKind::NotFound {
            DialError::Absent
        } else {
            DialError::Failed(format!("{}: {e}", path.display()))
        }
    })?;
    let expected = current_euid();
    match peer_uid(&stream) {
        Ok(actual) if actual == expected => {}
        Ok(actual) => {
            let _ = stream.shutdown(Shutdown::Both);
            return Err(DialError::Failed(format!(
                "{}: peer uid {actual} does not match expected uid {expected}",
                path.display()
            )));
        }
        Err(e) => {
            let _ = stream.shutdown(Shutdown::Both);
            return Err(DialError::Failed(format!(
                "{}: peer UID check failed: {e}",
                path.display()
            )));
        }
    }
    stream.set_nonblocking(true).map_err(|e| {
        DialError::Failed(format!(
            "{}: failed setting nonblocking: {e}",
            path.display()
        ))
    })?;
    Ok((stream, inode))
}

#[cfg(unix)]
fn write_all_interruptible(
    stream: &mut UnixStream,
    wake_rd: RawFd,
    stop: &AtomicBool,
    mut bytes: &[u8],
) -> Result<(), String> {
    let deadline = Instant::now() + CONTROL_WRITE_TIMEOUT;
    while !bytes.is_empty() {
        if stop.load(Ordering::Acquire) {
            return Err("fleet bridge stopping".to_owned());
        }
        match stream.write(bytes) {
            Ok(0) => return Err("control.sock closed during write".to_owned()),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                let now = Instant::now();
                if now >= deadline {
                    return Err("control.sock write timed out".to_owned());
                }
                let rem_ms = deadline
                    .saturating_duration_since(now)
                    .as_millis()
                    .clamp(1, i32::MAX as u128) as libc::c_int;
                let mut fds = [
                    libc::pollfd {
                        fd: stream.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: wake_rd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                // SAFETY: `fds` points to 2 valid `pollfd` structs holding live file descriptors.
                let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, rem_ms) };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(format!("control.sock poll(POLLOUT) failed: {err}"));
                }
                if rc == 0 {
                    return Err("control.sock write timed out".to_owned());
                }
                if fds[1].revents != 0 {
                    let eof = drain_pipe(wake_rd);
                    if eof || stop.load(Ordering::Acquire) {
                        return Err("fleet bridge stopping".to_owned());
                    }
                    // Refresh bytes are tracked via `shared.refresh_requested`; draining `wake_rd`
                    // prevents a level-triggered POLLIN busy-spin while waiting for POLLOUT.
                }
                if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                    return Err("control.sock disconnected during write".to_owned());
                }
            }
            Err(e) => return Err(format!("writing to control.sock: {e}")),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn send_control_request(
    stream: &mut UnixStream,
    wake_rd: RawFd,
    stop: &AtomicBool,
    req: &ControlRequest,
) -> Result<(), String> {
    let mut line = serde_json::to_vec(req).map_err(|e| format!("encoding control request: {e}"))?;
    line.push(b'\n');
    write_all_interruptible(stream, wake_rd, stop, &line)
}

/// Blocks in `poll([wake_rd], -1)` until woken (returns `true`) or stopped/EOF (returns `false`).
#[cfg(unix)]
fn wait_on_wake_pipe(wake_rd: RawFd, stop: &AtomicBool) -> bool {
    let mut pfd = libc::pollfd {
        fd: wake_rd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        pfd.revents = 0;
        // SAFETY: `pfd` is a valid stack `pollfd` referencing live `wake_rd`; timeout `-1`
        // blocks in the kernel with zero timers.
        let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        if stop.load(Ordering::Acquire) {
            return false;
        }
        if pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            let eof = drain_pipe(wake_rd);
            if eof || stop.load(Ordering::Acquire) {
                return false;
            }
            return true;
        }
    }
}

#[cfg(unix)]
fn set_disconnected(shared: &Shared, err: Option<String>, wake: &Arc<dyn Fn() + Send + Sync>) {
    let should_wake = match shared.state.lock() {
        Ok(mut st) => {
            let changed = st.connected || !st.agents.is_empty();
            st.connected = false;
            st.local_host = None;
            st.agents.clear();
            st.last_error = err;
            changed
        }
        Err(_) => false,
    };
    if should_wake {
        wake();
    }
}

#[cfg(unix)]
fn apply_status_event(agents: &mut [FleetAgent], ev: &StatusEvent) -> (bool, bool) {
    let target_name = ev.agent.trim();
    if target_name.is_empty() {
        return (false, false);
    }
    let target_host = ev.host.trim();
    let next_status = AgentStatus::parse(&ev.status);
    let mut matched = false;
    let mut changed = false;
    for agent in agents.iter_mut() {
        let host_ok = target_host.is_empty() || agent.host.is_empty() || agent.host == target_host;
        if agent.name == target_name && host_ok {
            matched = true;
            if agent.status != next_status {
                agent.status = next_status.clone();
                changed = true;
            }
        }
    }
    (matched, changed)
}

#[cfg(unix)]
fn remove_agent_in_place(agents: &mut Vec<FleetAgent>, host: &str, name: &str) -> bool {
    let target_name = name.trim();
    if target_name.is_empty() {
        return false;
    }
    let target_host = host.trim();
    let before = agents.len();
    agents.retain(|a| {
        let host_ok = target_host.is_empty() || a.host.is_empty() || a.host == target_host;
        !(a.name == target_name && host_ok)
    });
    agents.len() != before
}

#[cfg(unix)]
struct SessionEnded {
    was_up: bool,
    snapshot_succeeded: bool,
    received_closing: bool,
    clean_eof: bool,
    connected_inode: Option<(u64, u64)>,
    reason: String,
}

#[cfg(unix)]
struct ActiveSession {
    next_id: u64,
    hello_id: Option<u64>,
    sub_id: Option<u64>,
    hello_done: bool,
    snapshot_succeeded: bool,
    local_host: String,
    fleet_rpc_id: Option<u64>,
    fleet_refresh_queued: bool,
    /// Highest `(bus_instance, host_ver)` applied per host from events or snapshots.
    applied_ver: HashMap<String, HostStamp>,
    /// Per `(host, agent_name)` stamp of the latest in-place `StatusEvent`, used during stale
    /// snapshot merges so newly spawned agents appear immediately while newer pushed status
    /// fields never regress.
    status_ver: HashMap<(String, String), HostStamp>,
    /// Caps follow-up refreshes on stale snapshots to at most 1 per `(host, watermark)` so a
    /// persistently lagging peer can never trigger an unbounded `OP_FLEET` RPC storm.
    stale_refresh_watermark: HashMap<String, HostStamp>,
    received_closing: bool,
    closing_reason: Option<String>,
}

#[cfg(unix)]
impl ActiveSession {
    fn new() -> Self {
        Self {
            next_id: 1,
            hello_id: None,
            sub_id: None,
            hello_done: false,
            snapshot_succeeded: false,
            local_host: String::new(),
            fleet_rpc_id: None,
            fleet_refresh_queued: false,
            applied_ver: HashMap::new(),
            status_ver: HashMap::new(),
            stale_refresh_watermark: HashMap::new(),
            received_closing: false,
            closing_reason: None,
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn resolved_host<'a>(&'a self, host: &'a str) -> &'a str {
        let trimmed = host.trim();
        if trimmed.is_empty() {
            self.local_host.as_str()
        } else {
            trimmed
        }
    }

    fn accept_event_stamp(&mut self, host: &str, bus_instance: &str, host_ver: u64) -> bool {
        let key = self.resolved_host(host).to_owned();
        let Some(inc) = HostStamp::from_raw(bus_instance, host_ver) else {
            return true;
        };
        if key.is_empty() {
            return true;
        }
        if let Some(cur) = self.applied_ver.get(&key) {
            if cur.is_newer_than(&inc) {
                return false;
            }
        }
        self.applied_ver.insert(key.clone(), inc);
        self.stale_refresh_watermark.remove(&key);
        true
    }

    fn request_fleet_snapshot(
        &mut self,
        stream: &mut UnixStream,
        wake_rd: RawFd,
        stop: &AtomicBool,
    ) -> Result<(), String> {
        if !self.hello_done {
            self.fleet_refresh_queued = true;
            return Ok(());
        }
        if self.fleet_rpc_id.is_some() {
            self.fleet_refresh_queued = true;
            return Ok(());
        }
        let id = self.alloc_id();
        send_control_request(
            stream,
            wake_rd,
            stop,
            &ControlRequest {
                id,
                op: ControlOp::Rpc {
                    target: "all".to_owned(),
                    rpc: OP_FLEET.to_owned(),
                    payload: None,
                },
            },
        )?;
        self.fleet_rpc_id = Some(id);
        Ok(())
    }

    fn handle_line(
        &mut self,
        line: &[u8],
        stream: &mut UnixStream,
        wake_rd: RawFd,
        shared: &Shared,
        wake: &Arc<dyn Fn() + Send + Sync>,
    ) -> Result<bool, String> {
        match parse_control_line_bytes(line) {
            ControlLine::Reply(resp) => {
                if Some(resp.id) == self.hello_id {
                    self.hello_id = None;
                    if !resp.ok {
                        return Err(format!("control.sock hello failed: {}", resp.error));
                    }
                    if let Some(raw) = resp.data.as_deref() {
                        if let Ok(hello) = serde_json::from_str::<ControlHelloData>(raw.get()) {
                            self.local_host = hello.local_host;
                        }
                    }
                    self.hello_done = true;
                    let local_host_opt =
                        (!self.local_host.is_empty()).then(|| self.local_host.clone());
                    let should_wake = shared.state.lock().is_ok_and(|mut st| {
                        let changed = !st.connected || st.local_host != local_host_opt;
                        st.connected = true;
                        st.local_host = local_host_opt;
                        st.last_error = None;
                        changed
                    });
                    if should_wake {
                        wake();
                    }
                    let sub_id = self.alloc_id();
                    self.sub_id = Some(sub_id);
                    send_control_request(
                        stream,
                        wake_rd,
                        &shared.stop,
                        &ControlRequest {
                            id: sub_id,
                            op: ControlOp::EventsSubscribe { hosts: Vec::new() },
                        },
                    )?;
                    self.fleet_refresh_queued = false;
                    self.request_fleet_snapshot(stream, wake_rd, &shared.stop)?;
                    return Ok(true);
                }

                if Some(resp.id) == self.sub_id {
                    self.sub_id = None;
                    if !resp.ok {
                        return Err(format!(
                            "control.sock events_subscribe failed: {}",
                            resp.error
                        ));
                    }
                    return Ok(true);
                }

                if Some(resp.id) == self.fleet_rpc_id {
                    self.fleet_rpc_id = None;
                    if resp.ok {
                        let parsed = match resp.data.as_deref() {
                            Some(raw) => parse_fleet_rpc_hosts(raw.get(), &self.local_host),
                            None => Ok(Vec::new()),
                        };
                        match parsed {
                            Ok(host_snaps) => {
                                self.snapshot_succeeded = true;
                                let mut queue_stale_refresh = false;
                                let should_wake = shared.state.lock().is_ok_and(|mut st| {
                                    st.last_error = None;
                                    let mut merged = Vec::new();
                                    for hs in host_snaps {
                                        // Unstamped replies (`host_ver == 0`, i.e. `None`) from
                                        // older peers are always applied without gating or
                                        // re-queuing refreshes.
                                        let cur_newer =
                                            match (self.applied_ver.get(&hs.host), &hs.stamp) {
                                                (Some(cur), Some(inc))
                                                    if cur.is_newer_than(inc) =>
                                                {
                                                    Some((cur.clone(), inc.clone()))
                                                }
                                                _ => None,
                                            };
                                        if let Some((cur_stamp, inc_stamp)) = cur_newer {
                                            // Per-agent merge: apply the snapshot's membership
                                            // (newly spawned agents appear immediately, removed
                                            // agents clear) while preserving any in-place status
                                            // whose event stamp is strictly newer than this
                                            // snapshot.
                                            for mut agent in hs.agents {
                                                let key = (hs.host.clone(), agent.name.clone());
                                                let keep_live_status =
                                                    self.status_ver.get(&key).is_some_and(|ev_s| {
                                                        ev_s.is_newer_than(&inc_stamp)
                                                    });
                                                if keep_live_status {
                                                    if let Some(existing) =
                                                        st.agents.iter().find(|a| {
                                                            a.host == hs.host
                                                                && a.name == agent.name
                                                        })
                                                    {
                                                        agent.status = existing.status.clone();
                                                    }
                                                }
                                                merged.push(agent);
                                            }
                                            // Cap follow-up refresh to at most 1 per host
                                            // watermark so a persistently lagging peer never
                                            // triggers an unbounded RPC storm.
                                            if self.stale_refresh_watermark.get(&hs.host)
                                                != Some(&cur_stamp)
                                            {
                                                self.stale_refresh_watermark
                                                    .insert(hs.host.clone(), cur_stamp);
                                                queue_stale_refresh = true;
                                            }
                                        } else {
                                            if let Some(inc) = hs.stamp {
                                                self.applied_ver
                                                    .insert(hs.host.clone(), inc.clone());
                                                self.stale_refresh_watermark.remove(&hs.host);
                                                self.status_ver.retain(|(h, _), s| {
                                                    h != &hs.host || s.is_newer_than(&inc)
                                                });
                                            } else {
                                                self.stale_refresh_watermark.remove(&hs.host);
                                            }
                                            merged.extend(hs.agents);
                                        }
                                    }
                                    if st.agents != merged {
                                        st.agents = merged;
                                        true
                                    } else {
                                        false
                                    }
                                });
                                if queue_stale_refresh {
                                    self.fleet_refresh_queued = true;
                                }
                                if should_wake {
                                    wake();
                                }
                            }
                            Err(err) => {
                                if let Ok(mut st) = shared.state.lock() {
                                    st.last_error = Some(err);
                                }
                            }
                        }
                    } else if let Ok(mut st) = shared.state.lock() {
                        st.last_error = Some(format!("fleet rpc error: {}", resp.error));
                    }
                    if self.fleet_refresh_queued {
                        self.fleet_refresh_queued = false;
                        self.request_fleet_snapshot(stream, wake_rd, &shared.stop)?;
                    }
                    return Ok(true);
                }

                if !resp.ok {
                    log::debug!(
                        "glyph-host fleet bridge: control reply error: {}",
                        resp.error
                    );
                }
                Ok(true)
            }
            ControlLine::Event(ev) => {
                match &ev.event {
                    KindedEvent::Status(st_ev) => {
                        if !self.accept_event_stamp(&st_ev.host, &ev.bus_instance, ev.host_ver) {
                            return Ok(true);
                        }
                        let host_key = self.resolved_host(&st_ev.host).to_owned();
                        let agent_key = st_ev.agent.trim().to_owned();
                        if let Some(inc) = HostStamp::from_raw(&ev.bus_instance, ev.host_ver) {
                            if !host_key.is_empty() && !agent_key.is_empty() {
                                self.status_ver.insert((host_key, agent_key), inc);
                            }
                        }
                        let (matched, changed) = shared
                            .state
                            .lock()
                            .map(|mut st| apply_status_event(&mut st.agents, st_ev))
                            .unwrap_or((false, false));
                        if changed {
                            wake();
                        }
                        // Only re-fetch on an unknown agent, or when an unstamped remote status
                        // event arrives while an RPC is already in flight (stamped events are
                        // preserved across in-flight snapshots via `status_ver` without extra
                        // fan-out amplification).
                        if !matched || (ev.host_ver == 0 && self.fleet_rpc_id.is_some()) {
                            self.request_fleet_snapshot(stream, wake_rd, &shared.stop)?;
                        }
                    }
                    KindedEvent::Agent(ag_ev) => {
                        if !self.accept_event_stamp(&ag_ev.host, &ev.bus_instance, ev.host_ver) {
                            return Ok(true);
                        }
                        if ag_ev.change == AGENT_CHANGE_REMOVED {
                            let removed = shared.state.lock().is_ok_and(|mut st| {
                                remove_agent_in_place(&mut st.agents, &ag_ev.host, &ag_ev.agent)
                            });
                            if removed {
                                wake();
                            }
                        }
                        self.request_fleet_snapshot(stream, wake_rd, &shared.stop)?;
                    }
                    KindedEvent::Changed(ch_ev) => {
                        if matches!(
                            ch_ev.what.as_str(),
                            CHANGED_AGENTS | CHANGED_STATE | CHANGED_STORE
                        ) {
                            self.request_fleet_snapshot(stream, wake_rd, &shared.stop)?;
                        }
                    }
                    KindedEvent::Connected { reason, .. } => {
                        if reason != CONNECTED_START {
                            self.request_fleet_snapshot(stream, wake_rd, &shared.stop)?;
                        }
                    }
                    KindedEvent::Alive { .. } => {
                        self.request_fleet_snapshot(stream, wake_rd, &shared.stop)?;
                    }
                    KindedEvent::Waiting { .. }
                    | KindedEvent::Session(_)
                    | KindedEvent::Message(_)
                    | KindedEvent::Focus(_)
                    | KindedEvent::ClientFocus(_) => {}
                }
                Ok(true)
            }
            ControlLine::Closing(c) => {
                self.received_closing = true;
                self.closing_reason = Some(format!(
                    "control.sock closing ({}): {}",
                    c.reason, c.message
                ));
                Ok(false)
            }
            ControlLine::UnknownEvent(ev_name) => {
                log::debug!("glyph-host fleet bridge: ignoring unknown bus event {ev_name:?}");
                Ok(true)
            }
            ControlLine::Other(why) => {
                log::debug!("glyph-host fleet bridge: skipping unparsed control line: {why}");
                Ok(true)
            }
        }
    }
}

#[cfg(unix)]
fn serve_session(
    shared: &Shared,
    mut stream: UnixStream,
    connected_inode: Option<(u64, u64)>,
    wake_rd: RawFd,
    wake: &Arc<dyn Fn() + Send + Sync>,
) -> SessionEnded {
    let mut sess = ActiveSession::new();
    let hello_id = sess.alloc_id();
    sess.hello_id = Some(hello_id);
    if let Err(err) = send_control_request(
        &mut stream,
        wake_rd,
        &shared.stop,
        &ControlRequest {
            id: hello_id,
            op: ControlOp::Hello {
                client: CONTROL_CLIENT_NAME.to_owned(),
            },
        },
    ) {
        return SessionEnded {
            was_up: false,
            snapshot_succeeded: false,
            received_closing: false,
            clean_eof: false,
            connected_inode,
            reason: err,
        };
    }

    let mut read_buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut fds = [
        libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake_rd,
            events: libc::POLLIN,
            revents: 0,
        },
    ];

    let mut clean_eof = false;
    let end_reason = loop {
        if shared.stop.load(Ordering::Acquire) {
            break "fleet bridge stopping".to_owned();
        }

        // Process any complete NDJSON lines already buffered (O(n) cursor + single drain).
        let mut line_stop_reason: Option<String> = None;
        let mut cursor = 0usize;
        while let Some(rel) = read_buf[cursor..].iter().position(|&b| b == b'\n') {
            let line_end = cursor + rel;
            if rel > MAX_CONTROL_LINE_BYTES {
                line_stop_reason = Some("control.sock line exceeded 16 MiB cap".to_owned());
                break;
            }
            let mut slice = &read_buf[cursor..line_end];
            if slice.last() == Some(&b'\r') {
                slice = &slice[..slice.len() - 1];
            }
            cursor = line_end + 1;
            if slice.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            match sess.handle_line(slice, &mut stream, wake_rd, shared, wake) {
                Ok(true) => {}
                Ok(false) => {
                    line_stop_reason = Some(
                        sess.closing_reason
                            .take()
                            .unwrap_or_else(|| "control.sock closing".to_owned()),
                    );
                    break;
                }
                Err(err) => {
                    line_stop_reason = Some(err);
                    break;
                }
            }
        }
        if cursor > 0 {
            read_buf.drain(..cursor);
        }
        if let Some(reason) = line_stop_reason {
            break reason;
        }
        if read_buf.len() > MAX_CONTROL_LINE_BYTES {
            break "control.sock line exceeded 16 MiB cap".to_owned();
        }

        // Honor any refresh requested while `write_all_interruptible` drained `wake_rd`.
        if shared.refresh_requested.swap(false, Ordering::AcqRel) {
            if let Err(err) = sess.request_fleet_snapshot(&mut stream, wake_rd, &shared.stop) {
                break err;
            }
        }

        fds[0].revents = 0;
        fds[1].revents = 0;
        // SAFETY: `fds` points to 2 valid `pollfd` structs holding live file descriptors;
        // timeout `-1` sleeps in the kernel with zero timer wakeups.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            break format!("control.sock poll failed: {err}");
        }

        if fds[1].revents != 0 {
            let eof = drain_pipe(wake_rd);
            if eof || shared.stop.load(Ordering::Acquire) {
                break "fleet bridge stopping".to_owned();
            }
            if shared.refresh_requested.swap(false, Ordering::AcqRel) {
                if let Err(err) = sess.request_fleet_snapshot(&mut stream, wake_rd, &shared.stop) {
                    break err;
                }
            }
        }

        if fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            let mut hit_eof = false;
            let mut read_err: Option<String> = None;
            let mut unterminated_len = read_buf.len();
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => {
                        hit_eof = true;
                        break;
                    }
                    Ok(n) => {
                        let data = &chunk[..n];
                        read_buf.extend_from_slice(data);
                        // Track trailing unterminated line length in O(n) so giant lines never
                        // rescan `read_buf` quadratically and multi-line bursts drain cleanly.
                        if let Some(pos) = data.iter().rposition(|&b| b == b'\n') {
                            unterminated_len = n - pos - 1;
                            break;
                        }
                        unterminated_len = unterminated_len.saturating_add(n);
                        if unterminated_len > MAX_CONTROL_LINE_BYTES {
                            read_err = Some("control.sock line exceeded 16 MiB cap".to_owned());
                            break;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => {
                        read_err = Some(format!("reading control.sock: {e}"));
                        break;
                    }
                }
            }
            if let Some(err) = read_err {
                break err;
            }
            // Drain any complete lines received right before EOF (e.g. a `closing` frame
            // written immediately before the bus closed the socket).
            if hit_eof {
                let mut eof_cursor = 0usize;
                while let Some(rel) = read_buf[eof_cursor..].iter().position(|&b| b == b'\n') {
                    let line_end = eof_cursor + rel;
                    let mut slice = &read_buf[eof_cursor..line_end];
                    if slice.last() == Some(&b'\r') {
                        slice = &slice[..slice.len() - 1];
                    }
                    eof_cursor = line_end + 1;
                    if slice.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    if let Ok(false) | Err(_) =
                        sess.handle_line(slice, &mut stream, wake_rd, shared, wake)
                    {
                        break;
                    }
                }
                clean_eof = true;
                break sess
                    .closing_reason
                    .take()
                    .unwrap_or_else(|| "control.sock closed".to_owned());
            }
        } else if fds[0].revents & libc::POLLNVAL != 0 {
            break "control.sock descriptor invalidated".to_owned();
        }
    };

    let _ = stream.shutdown(Shutdown::Both);
    SessionEnded {
        was_up: sess.hello_done,
        snapshot_succeeded: sess.snapshot_succeeded,
        received_closing: sess.received_closing,
        clean_eof,
        connected_inode,
        reason: end_reason,
    }
}

#[cfg(unix)]
fn run_worker(
    socket_path: PathBuf,
    shared: Arc<Shared>,
    wake_rd: OwnedFd,
    mut watcher: Option<SocketWatcher>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let mut consecutive_immediate_redials: u8 = 0;

    loop {
        if shared.stop.load(Ordering::Acquire) {
            return;
        }

        // Arm kernel directory watch (handles missing parent directories via nearest_existing_dir)
        // before dialing so any bind/mkdir/chmod racing with dial stays queued in the OS watcher.
        if let Some(w) = watcher.as_mut() {
            w.arm();
        }
        shared.refresh_requested.store(false, Ordering::Release);

        let ended = match dial_control_socket(&socket_path) {
            Ok((sock, inode)) => serve_session(&shared, sock, inode, wake_rd.as_raw_fd(), &wake),
            Err(DialError::Absent) => SessionEnded {
                was_up: false,
                snapshot_succeeded: false,
                received_closing: false,
                clean_eof: true,
                connected_inode: None,
                reason: String::new(),
            },
            Err(DialError::Failed(reason)) => SessionEnded {
                was_up: false,
                snapshot_succeeded: false,
                received_closing: false,
                clean_eof: false,
                connected_inode: None,
                reason,
            },
        };
        if shared.stop.load(Ordering::Acquire) {
            return;
        }

        if ended.snapshot_succeeded {
            consecutive_immediate_redials = 0;
        }

        let disconnect_err = if ended.received_closing || !ended.clean_eof {
            (!ended.reason.is_empty()).then_some(ended.reason)
        } else {
            None
        };
        set_disconnected(&shared, disconnect_err, &wake);

        // After any healthy session (whether mid-session `closing{slow_subscriber}` where the
        // bus never touches `control.sock`'s inode, OR unexpected EOF), try at most one immediate
        // redial before parking on the kernel watcher (prevents spinning on a flapping bus while
        // recovering immediately from `slow_subscriber`). Pre-hello refusals (`!was_up`, e.g.
        // `too_many_connections`) skip immediate redial and park cleanly.
        if ended.was_up && consecutive_immediate_redials == 0 {
            consecutive_immediate_redials = 1;
            continue;
        }

        // If the bus already replaced `control.sock` with a newer inode before we park, connect now.
        if let Some(old_ino) = ended.connected_inode {
            if let Some(cur_ino) = socket_dev_ino(&socket_path) {
                if cur_ino != old_ino {
                    consecutive_immediate_redials = 0;
                    continue;
                }
            }
        }

        if let Some(w) = watcher.as_mut() {
            w.arm();
            match w.wait() {
                WatchEvent::Closed => return,
                WatchEvent::Changed | WatchEvent::Woken => {
                    consecutive_immediate_redials = 0;
                }
            }
        } else if !wait_on_wake_pipe(wake_rd.as_raw_fd(), &shared.stop) {
            return;
        } else {
            consecutive_immediate_redials = 0;
        }
    }
}

/// Optional event-driven fleet status bridge backed by one persistent `<bus_dir>/control.sock`
/// worker thread (zero polling timers, zero subprocesses).
///
/// Degrades to a zero-thread, zero-overhead no-op when `control.sock` is unavailable or disabled
/// via `GLYPH_NO_FLEET=1` (or `GLYPH_STAGE_NO_FLEET=1`).
pub struct FleetBridge {
    enabled: bool,
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for FleetBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FleetBridge")
            .field("enabled", &self.enabled)
            .field("has_worker", &self.worker.is_some())
            .finish()
    }
}

impl FleetBridge {
    /// Auto-discover `<bus_dir>/control.sock` and start the event-driven worker, or return
    /// [`Self::disabled`] (zero threads) if unavailable or opted out via `GLYPH_NO_FLEET`.
    #[must_use]
    pub fn start(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        #[cfg(not(unix))]
        {
            let _ = wake;
            return Self::disabled();
        }
        #[cfg(unix)]
        {
            let Some(socket_path) = discover_control_socket() else {
                return Self::disabled();
            };
            Self::start_with_socket(socket_path, wake)
        }
    }

    /// Start the event-driven bridge against an explicit `control.sock` path (for custom bus
    /// locations and hermetic tests).
    #[must_use]
    pub fn start_with_socket(socket_path: PathBuf, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        #[cfg(not(unix))]
        {
            let _ = (socket_path, wake);
            return Self::disabled();
        }
        #[cfg(unix)]
        {
            let Ok((wake_rd, wake_wr)) = make_nonblocking_pipe() else {
                return Self::disabled();
            };
            let (watcher, watch_wake) = match SocketWatcher::new(socket_path.clone(), None) {
                Ok((w, ww)) => (Some(w), Some(ww)),
                Err(err) => {
                    log::warn!(
                        "glyph-host: fleet bridge SocketWatcher unavailable ({err}); falling back to wake-only reconnect"
                    );
                    (None, None)
                }
            };
            let shared = Arc::new(Shared::new(
                SharedState::default(),
                Some(wake_wr),
                watch_wake,
            ));
            let bg = Arc::clone(&shared);
            let worker = thread::Builder::new()
                .name("glyph-fleet-bridge".to_owned())
                .spawn(move || run_worker(socket_path, bg, wake_rd, watcher, wake))
                .ok();
            let enabled = worker.is_some();
            Self {
                enabled,
                shared,
                worker,
            }
        }
    }

    /// Create a zero-overhead disabled bridge (no thread, no socket).
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            shared: Arc::new(Shared::new(
                SharedState::default(),
                #[cfg(unix)]
                None,
                #[cfg(unix)]
                None,
            )),
            worker: None,
        }
    }

    /// Alias for [`Self::disabled`] (zero-overhead disabled bridge).
    #[must_use]
    pub fn start_disabled() -> Self {
        Self::disabled()
    }

    /// Create an enabled bridge backed by static agent data (no thread, no socket) for
    /// deterministic unit tests.
    #[must_use]
    pub fn from_static(agents: Vec<FleetAgent>) -> Self {
        Self::from_static_with_host(agents, None)
    }

    /// Create an enabled static bridge scoped to an explicit `local_host` (deterministic tests).
    #[must_use]
    pub fn from_static_with_host(agents: Vec<FleetAgent>, local_host: Option<String>) -> Self {
        Self {
            enabled: true,
            shared: Arc::new(Shared::new(
                SharedState {
                    agents,
                    local_host,
                    connected: false,
                    last_error: None,
                },
                #[cfg(unix)]
                None,
                #[cfg(unix)]
                None,
            )),
            worker: None,
        }
    }

    /// Whether this bridge is active (live worker or static test snapshot).
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Local host name reported by the fleet bus hello handshake, if connected.
    #[must_use]
    pub fn local_host(&self) -> Option<String> {
        if !self.enabled {
            return None;
        }
        self.shared
            .state
            .lock()
            .ok()
            .and_then(|s| s.local_host.clone())
    }

    /// Snapshot clone of the latest known fleet agents.
    #[must_use]
    pub fn agents(&self) -> Vec<FleetAgent> {
        if !self.enabled {
            return Vec::new();
        }
        self.shared
            .state
            .lock()
            .map(|s| s.agents.clone())
            .unwrap_or_default()
    }

    /// Wake the background worker to issue an immediate `rpc fleet` refresh (or retry connect if
    /// disconnected). No-op when disabled or static.
    pub fn request_refresh(&self) {
        if !self.enabled || self.worker.is_none() {
            return;
        }
        self.shared.refresh_requested.store(true, Ordering::Release);
        #[cfg(unix)]
        self.shared.signal_worker();
    }

    /// Resolve a titlebar status pill `(label, sRGB color)` for a local terminal window, if it
    /// matches a known fleet agent on the local host.
    #[must_use]
    pub fn badge_for_terminal(
        &self,
        termd_id: Option<&str>,
        title: &str,
    ) -> Option<(String, [f32; 4])> {
        if !self.enabled {
            return None;
        }
        let guard = self.shared.state.lock().ok()?;
        let agent = match_terminal_to_agent_scoped(
            &guard.agents,
            guard.local_host.as_deref(),
            termd_id,
            title,
        )?;
        Some(format_agent_badge(agent, title))
    }

    /// JSON response payload for `ControlCommand::QueryAdapter { name: "fleet" }`.
    #[must_use]
    pub fn query_json(&self) -> serde_json::Value {
        let (agents, connected, last_error) = match self.shared.state.lock() {
            Ok(s) => (s.agents.clone(), s.connected, s.last_error.clone()),
            Err(_) => (
                Vec::new(),
                false,
                Some("fleet bridge state lock poisoned".to_owned()),
            ),
        };
        serde_json::json!({
            "adapter": "fleet",
            "enabled": self.enabled,
            "connected": connected,
            "transport": "control.sock",
            "count": agents.len(),
            "agents": agents,
            "last_error": last_error,
        })
    }
}

impl Drop for FleetBridge {
    fn drop(&mut self) {
        #[cfg(unix)]
        self.shared.shutdown_worker();
        #[cfg(not(unix))]
        self.shared.stop.store(true, Ordering::Release);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            // Keep path short under `/tmp` so Unix socket paths stay well within macOS 104-byte sun_path.
            let path = PathBuf::from(format!("/tmp/gfb-{prefix}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn sample_agent(name: &str, status: AgentStatus) -> FleetAgent {
        FleetAgent {
            name: name.to_owned(),
            host: "workstation".to_owned(),
            status,
            session: format!("agent-{name}"),
            backend: "agy".to_owned(),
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

        let agent = sample_agent("builder", AgentStatus::Waiting);
        let json = serde_json::to_string(&agent).expect("serialize");
        let parsed: FleetAgent = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed, agent);
    }

    #[cfg(unix)]
    #[test]
    fn parse_fleet_rpc_data_flattens_all_hosts_and_single_host_nested_trees() {
        let all_hosts = serde_json::json!({
            "node-a": {
                "ok": true,
                "data": {
                    "host": "node-a",
                    "reachable": true,
                    "agents": [
                        {
                            "name": "lead",
                            "session": "agent-lead",
                            "backend": "agy",
                            "status": "processing",
                            "children": [
                                {
                                    "name": "lead-worker",
                                    "session": "agent-lead-worker",
                                    "backend": "claude",
                                    "status": "waiting",
                                    "children": [
                                        {
                                            "name": "lead-worker-sub",
                                            "session": "agent-lead-worker-sub",
                                            "backend": "agy",
                                            "status": "idle"
                                        }
                                    ]
                                },
                                {
                                    "name": "departed-old",
                                    "status": "ended",
                                    "live": false
                                }
                            ]
                        }
                    ]
                }
            },
            "node-b": {
                "ok": false,
                "error": "unreachable"
            },
            "node-corrupt": {
                "ok": true,
                "data": "not-an-object"
            }
        });
        let flat = parse_fleet_rpc_data(&all_hosts.to_string(), "fallback").expect("parse all");
        assert_eq!(flat.len(), 3);
        assert_eq!(flat[0].name, "lead");
        assert_eq!(flat[0].host, "node-a");
        assert_eq!(flat[0].status, AgentStatus::Processing);
        assert_eq!(flat[1].name, "lead-worker");
        assert_eq!(flat[1].host, "node-a");
        assert_eq!(flat[1].status, AgentStatus::Waiting);
        assert_eq!(flat[2].name, "lead-worker-sub");
        assert_eq!(flat[2].status, AgentStatus::Idle);

        let single_host = serde_json::json!({
            "host": "node-solo",
            "reachable": true,
            "agents": [
                {
                    "name": "solo-lead",
                    "session": "agent-solo-lead",
                    "backend": "agy",
                    "status": "idle",
                    "children": [
                        { "name": "solo-child", "status": "processing" }
                    ]
                }
            ]
        });
        let single_flat =
            parse_fleet_rpc_data(&single_host.to_string(), "fallback").expect("parse single");
        assert_eq!(single_flat.len(), 2);
        assert_eq!(single_flat[0].host, "node-solo");
        assert_eq!(single_flat[1].name, "solo-child");
        assert_eq!(single_flat[1].host, "node-solo");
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
                },
                FleetAgent {
                    name: "lead".to_owned(),
                    host: "omega".to_owned(),
                    status: AgentStatus::Processing,
                    session: "agent-lead".to_owned(),
                    backend: "agy".to_owned(),
                },
                FleetAgent {
                    name: "only-remote".to_owned(),
                    host: "alpha".to_owned(),
                    status: AgentStatus::Waiting,
                    session: "agent-only-remote".to_owned(),
                    backend: "agy".to_owned(),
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
        };
        let (clean_badge, _) = format_agent_badge(&noisy, "zsh");
        assert!(!clean_badge.chars().any(char::is_control));
        assert!(clean_badge.contains('…'), "{clean_badge}");

        let disabled = FleetBridge::start_disabled();
        assert!(!disabled.is_enabled());
        assert!(disabled.worker.is_none());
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

    #[cfg(unix)]
    #[test]
    fn socket_discovery_respects_no_fleet_explicit_agent_bin_and_home_before_bind() {
        use std::os::unix::net::UnixListener;

        let tmp = TempDir::new("disc");
        let explicit_sock = tmp.path().join("explicit.sock");
        let _l1 = UnixListener::bind(&explicit_sock).expect("bind explicit");

        let bin_dir = tmp.path().join("custom-bin");
        std::fs::create_dir_all(&bin_dir).expect("mkdir bin_dir");

        let home_dir = tmp.path().join("home");
        let home_rmux = home_dir.join(".local/bin/.rmuxai");
        std::fs::create_dir_all(&home_rmux).expect("mkdir home .rmuxai");

        let reg_file = tmp.path().join("not-a-socket");
        std::fs::write(&reg_file, b"text").expect("write regular file");

        // GLYPH_NO_FLEET=1 / true disables discovery cleanly.
        assert_eq!(
            discover_control_socket_with(
                Some("1"),
                Some(explicit_sock.as_os_str()),
                Some(&bin_dir),
                Some(&home_dir),
            ),
            None
        );
        assert_eq!(
            discover_control_socket_with(
                Some("TRUE"),
                Some(explicit_sock.as_os_str()),
                Some(&bin_dir),
                Some(&home_dir),
            ),
            None
        );

        // Explicit GLYPH_BUS_CONTROL_SOCKET wins over agent_bin_dir and HOME, even before bind.
        assert_eq!(
            discover_control_socket_with(
                Some("0"),
                Some(explicit_sock.as_os_str()),
                Some(&bin_dir),
                Some(&home_dir),
            ),
            Some(explicit_sock)
        );
        let future_sock = tmp.path().join("future.sock");
        assert_eq!(
            discover_control_socket_with(
                None,
                Some(future_sock.as_os_str()),
                Some(&bin_dir),
                Some(&home_dir),
            ),
            Some(future_sock)
        );
        // Existing non-socket regular file is still rejected cleanly.
        assert_eq!(
            discover_control_socket_with(
                None,
                Some(reg_file.as_os_str()),
                Some(&bin_dir),
                Some(&home_dir),
            ),
            None
        );

        // Installed agent_bin_dir resolves `<bin_dir>/.rmuxai/bus/control.sock` even before bind.
        assert_eq!(
            discover_control_socket_with(None, None, Some(&bin_dir), Some(&home_dir)),
            Some(bin_dir.join(".rmuxai/bus/control.sock"))
        );

        // HOME/.local/bin/.rmuxai resolves even if bus/control.sock has not been created yet.
        assert_eq!(
            discover_control_socket_with(None, None, None, Some(&home_dir)),
            Some(home_rmux.join("bus/control.sock"))
        );

        // Vanilla home without rmuxai installed returns None (zero-thread no-op).
        let empty_home = tmp.path().join("empty-home");
        assert_eq!(
            discover_control_socket_with(None, None, None, Some(&empty_home)),
            None
        );
    }

    #[cfg(unix)]
    mod control_sock_tests {
        use std::io::{BufRead, BufReader};
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;

        use super::*;

        const CEILING: Duration = Duration::from_secs(5);

        fn bind_bus(path: &Path) -> UnixListener {
            let _ = std::fs::remove_file(path);
            let l = UnixListener::bind(path).expect("bind fake control.sock");
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .expect("chmod 0600");
            l
        }

        struct FakeBusPeer {
            w: UnixStream,
            r: BufReader<UnixStream>,
        }

        impl FakeBusPeer {
            fn try_accept(listener: &UnixListener, timeout: Duration) -> Option<Self> {
                let mut pfd = libc::pollfd {
                    fd: listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ms = timeout.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
                // SAFETY: `pfd` is a valid stack `pollfd` referencing live `listener`.
                let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
                if rc <= 0 {
                    return None;
                }
                let (s, _) = listener.accept().expect("accept client");
                s.set_read_timeout(Some(CEILING)).expect("read timeout");
                Some(Self {
                    w: s.try_clone().expect("clone"),
                    r: BufReader::new(s),
                })
            }

            fn accept(listener: &UnixListener) -> Self {
                Self::try_accept(listener, CEILING)
                    .expect("timed out waiting for FleetBridge to connect")
            }

            fn read_req(&mut self) -> ControlRequest {
                let mut line = String::new();
                let n = self.r.read_line(&mut line).expect("read req");
                assert!(n > 0, "expected request, got EOF");
                serde_json::from_str(&line)
                    .unwrap_or_else(|e| panic!("invalid request {line:?}: {e}"))
            }

            fn send(&mut self, value: serde_json::Value) {
                let mut line = serde_json::to_vec(&value).expect("serialize");
                line.push(b'\n');
                self.w.write_all(&line).expect("write");
                self.w.flush().expect("flush");
            }

            fn handshake_and_send_fleet(&mut self, inst: &str, fleet_data: serde_json::Value) {
                let hello = self.read_req();
                assert!(matches!(
                    hello.op,
                    ControlOp::Hello { ref client } if client == "glyph-stage"
                ));
                self.send(serde_json::json!({
                    "id": hello.id,
                    "ok": true,
                    "bus_instance": inst,
                    "host_ver": 1,
                    "data": {
                        "local_host": "node-1",
                        "bus_instance": inst,
                        "host_ver": 1,
                        "capabilities": ["rpc", "events"]
                    }
                }));

                let sub = self.read_req();
                assert!(
                    matches!(sub.op, ControlOp::EventsSubscribe { ref hosts } if hosts.is_empty())
                );
                self.send(serde_json::json!({ "id": sub.id, "ok": true }));

                let rpc = self.read_req();
                assert!(matches!(
                    rpc.op,
                    ControlOp::Rpc { ref target, ref rpc, .. } if target == "all" && rpc == "fleet"
                ));
                self.send(serde_json::json!({
                    "id": rpc.id,
                    "ok": true,
                    "data": fleet_data
                }));
            }
        }

        fn wait_until<F>(wake_rx: &mpsc::Receiver<()>, mut pred: F)
        where
            F: FnMut() -> bool,
        {
            let deadline = Instant::now() + CEILING;
            while !pred() {
                let rem = deadline
                    .checked_duration_since(Instant::now())
                    .expect("timed out waiting for FleetBridge wake condition");
                wake_rx
                    .recv_timeout(rem)
                    .expect("expected wake notification before timeout");
            }
        }

        #[test]
        fn connects_populates_nested_agents_and_applies_live_status_events_instantly() {
            let tmp = TempDir::new("live");
            let sock = tmp.path().join("control.sock");
            let listener = bind_bus(&sock);

            let (wake_tx, wake_rx) = mpsc::channel::<()>();
            let wake_tx = Mutex::new(wake_tx);
            let bridge = FleetBridge::start_with_socket(
                sock,
                Arc::new(move || {
                    let _ = wake_tx.lock().unwrap().send(());
                }),
            );
            assert!(bridge.is_enabled());

            let mut peer = FakeBusPeer::accept(&listener);
            peer.handshake_and_send_fleet(
                "inst-1",
                serde_json::json!({
                    "node-1": {
                        "ok": true,
                        "data": {
                            "host": "node-1",
                            "reachable": true,
                            "agents": [
                                {
                                    "name": "lead",
                                    "session": "agent-lead",
                                    "backend": "agy",
                                    "status": "idle",
                                    "children": [
                                        {
                                            "name": "helper",
                                            "session": "agent-helper",
                                            "backend": "claude",
                                            "status": "processing"
                                        }
                                    ]
                                }
                            ]
                        }
                    }
                }),
            );

            wait_until(&wake_rx, || bridge.agents().len() == 2);
            let agents = bridge.agents();
            assert_eq!(agents[0].name, "lead");
            assert_eq!(agents[0].status, AgentStatus::Idle);
            assert_eq!(agents[1].name, "helper");
            assert_eq!(agents[1].status, AgentStatus::Processing);

            let q = bridge.query_json();
            assert_eq!(q["adapter"], "fleet");
            assert_eq!(q["enabled"], true);
            assert_eq!(q["connected"], true);
            assert_eq!(q["transport"], "control.sock");
            assert_eq!(q["count"], 2);
            assert_eq!(q["last_error"], serde_json::Value::Null);

            let (badge_before, _) = bridge
                .badge_for_terminal(Some("agent-lead"), "zsh")
                .expect("lead badge");
            assert_eq!(badge_before, "lead: IDLE");

            // Push live StatusEvent -> updates in-place instantaneously without an RPC round-trip.
            peer.send(serde_json::json!({
                "ev": "bus",
                "bus_instance": "inst-1",
                "host_ver": 2,
                "kind": "status",
                "host": "node-1",
                "agent": "lead",
                "status": "waiting"
            }));

            wait_until(&wake_rx, || {
                bridge
                    .agents()
                    .iter()
                    .any(|a| a.name == "lead" && a.status == AgentStatus::Waiting)
            });
            let (badge_after, _) = bridge
                .badge_for_terminal(Some("agent-lead"), "zsh")
                .expect("updated lead badge");
            assert_eq!(badge_after, "lead: WAIT");

            // Push AgentChangeEvent(removed) -> removes in-place and triggers fresh rpc fleet.
            peer.send(serde_json::json!({
                "ev": "bus",
                "bus_instance": "inst-1",
                "host_ver": 3,
                "kind": "agent",
                "host": "node-1",
                "agent": "helper",
                "change": "removed"
            }));
            let refresh_rpc = peer.read_req();
            assert!(matches!(
                refresh_rpc.op,
                ControlOp::Rpc { ref target, ref rpc, .. } if target == "all" && rpc == "fleet"
            ));
            peer.send(serde_json::json!({
                "id": refresh_rpc.id,
                "ok": true,
                "data": {
                    "node-1": {
                        "ok": true,
                        "data": {
                            "host": "node-1",
                            "reachable": true,
                            "agents": [
                                {
                                    "name": "lead",
                                    "session": "agent-lead",
                                    "backend": "agy",
                                    "status": "waiting"
                                }
                            ]
                        }
                    }
                }
            }));
            wait_until(&wake_rx, || bridge.agents().len() == 1);
            assert_eq!(bridge.agents()[0].name, "lead");

            // Drop joins cleanly via self-pipe (bounded by CEILING, no flaky wall-clock race).
            let (drop_tx, drop_rx) = mpsc::channel::<()>();
            thread::spawn(move || {
                drop(bridge);
                let _ = drop_tx.send(());
            });
            drop_rx
                .recv_timeout(CEILING)
                .expect("FleetBridge::drop must join cleanly via self-pipe");
        }

        #[test]
        fn late_snapshot_preserves_newer_status_merges_membership_and_caps_stale_refreshes() {
            let tmp = TempDir::new("stalever");
            let sock = tmp.path().join("control.sock");
            let listener = bind_bus(&sock);

            let (wake_tx, wake_rx) = mpsc::channel::<()>();
            let wake_tx = Mutex::new(wake_tx);
            let bridge = FleetBridge::start_with_socket(
                sock,
                Arc::new(move || {
                    let _ = wake_tx.lock().unwrap().send(());
                }),
            );

            // 1. Initial host_ver=1 snapshot (`lead` = processing).
            let mut peer = FakeBusPeer::accept(&listener);
            peer.handshake_and_send_fleet(
                "inst-1",
                serde_json::json!({
                    "node-1": {
                        "ok": true,
                        "data": {
                            "host": "node-1",
                            "bus_instance": "inst-1",
                            "host_ver": 1,
                            "reachable": true,
                            "agents": [
                                { "name": "lead", "session": "agent-lead", "status": "processing" }
                            ]
                        }
                    }
                }),
            );
            wait_until(&wake_rx, || {
                bridge
                    .agents()
                    .iter()
                    .any(|a| a.name == "lead" && a.status == AgentStatus::Processing)
            });

            // 2. Start an in-flight `rpc fleet`, then push a newer StatusEvent (host_ver=5,
            //    `waiting`) BEFORE the slow reply (host_ver=4, `lead` = processing + `new-worker`
            //    = idle) arrives.
            bridge.request_refresh();
            let slow_rpc = peer.read_req();
            peer.send(serde_json::json!({
                "ev": "bus",
                "bus_instance": "inst-1",
                "host_ver": 5,
                "kind": "status",
                "host": "node-1",
                "agent": "lead",
                "status": "waiting"
            }));
            wait_until(&wake_rx, || {
                bridge
                    .agents()
                    .iter()
                    .any(|a| a.name == "lead" && a.status == AgentStatus::Waiting)
            });

            // Deliver stale snapshot (host_ver=4): `lead` MUST stay Waiting, AND `new-worker`
            // MUST appear immediately (no livelock!).
            peer.send(serde_json::json!({
                "id": slow_rpc.id,
                "ok": true,
                "data": {
                    "node-1": {
                        "ok": true,
                        "data": {
                            "host": "node-1",
                            "bus_instance": "inst-1",
                            "host_ver": 4,
                            "reachable": true,
                            "agents": [
                                { "name": "lead", "session": "agent-lead", "status": "processing" },
                                { "name": "new-worker", "session": "agent-new-worker", "status": "idle" }
                            ]
                        }
                    }
                }
            }));
            // Exactly ONE follow-up refresh RPC is sent for watermark host_ver=5.
            let followup_rpc = peer.read_req();
            let agents_now = bridge.agents();
            assert_eq!(agents_now.len(), 2, "new-worker must be merged immediately");
            assert_eq!(
                agents_now.iter().find(|a| a.name == "lead").unwrap().status,
                AgentStatus::Waiting
            );
            assert_eq!(
                agents_now
                    .iter()
                    .find(|a| a.name == "new-worker")
                    .unwrap()
                    .status,
                AgentStatus::Idle
            );

            // If the peer STILL returns a stale reply (host_ver=4) for the same watermark, it
            // must NOT trigger an unbounded RPC storm (no second follow-up RPC!).
            peer.send(serde_json::json!({
                "id": followup_rpc.id,
                "ok": true,
                "data": {
                    "node-1": {
                        "ok": true,
                        "data": {
                            "host": "node-1",
                            "bus_instance": "inst-1",
                            "host_ver": 4,
                            "reachable": true,
                            "agents": [
                                { "name": "lead", "session": "agent-lead", "status": "processing" },
                                { "name": "new-worker", "session": "agent-new-worker", "status": "idle" }
                            ]
                        }
                    }
                }
            }));
            peer.w.flush().unwrap();
            let mut pfd = libc::pollfd {
                fd: peer.r.get_ref().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: valid stack `pollfd` referencing live peer socket.
            let rc = unsafe { libc::poll(&mut pfd, 1, 120) };
            assert_eq!(
                rc, 0,
                "persistently stale host_ver must not trigger an unbounded RPC loop"
            );
            assert_eq!(
                bridge
                    .agents()
                    .iter()
                    .find(|a| a.name == "lead")
                    .unwrap()
                    .status,
                AgentStatus::Waiting
            );

            // 3. Unstamped reply (`host_ver: 0` / omitted from an older peer) applies cleanly
            //    with zero follow-up RPC loop.
            bridge.request_refresh();
            let unstamped_rpc = peer.read_req();
            peer.send(serde_json::json!({
                "id": unstamped_rpc.id,
                "ok": true,
                "data": {
                    "node-1": {
                        "ok": true,
                        "data": {
                            "host": "node-1",
                            "reachable": true,
                            "agents": [
                                { "name": "lead", "session": "agent-lead", "status": "idle" }
                            ]
                        }
                    }
                }
            }));
            wait_until(&wake_rx, || {
                bridge.agents().len() == 1 && bridge.agents()[0].status == AgentStatus::Idle
            });
            pfd.revents = 0;
            // SAFETY: valid stack `pollfd` referencing live peer socket.
            let rc = unsafe { libc::poll(&mut pfd, 1, 120) };
            assert_eq!(
                rc, 0,
                "unstamped host_ver==0 reply must not trigger an unrequested RPC loop"
            );

            drop(bridge);
            drop(peer);
            drop(listener);
        }

        #[test]
        fn slow_subscriber_closing_redials_same_listener_without_refresh_wake() {
            // Standalone test that NEVER calls `request_refresh()` so `SocketWatcher`'s wake pipe
            // has zero stale bytes: proves `closing{slow_subscriber}` redials immediately on the
            // same unchanged listener rather than parking forever.
            let tmp = TempDir::new("slowsub");
            let sock = tmp.path().join("control.sock");
            let listener = bind_bus(&sock);

            let (wake_tx, wake_rx) = mpsc::channel::<()>();
            let wake_tx = Mutex::new(wake_tx);
            let bridge = FleetBridge::start_with_socket(
                sock,
                Arc::new(move || {
                    let _ = wake_tx.lock().unwrap().send(());
                }),
            );

            let mut peer1 = FakeBusPeer::accept(&listener);
            peer1.handshake_and_send_fleet(
                "inst-1",
                serde_json::json!({
                    "node-1": {
                        "ok": true,
                        "data": {
                            "host": "node-1",
                            "bus_instance": "inst-1",
                            "host_ver": 1,
                            "reachable": true,
                            "agents": [
                                { "name": "lead", "session": "agent-lead", "status": "processing" }
                            ]
                        }
                    }
                }),
            );
            wait_until(&wake_rx, || {
                bridge.query_json()["connected"] == true && bridge.agents().len() == 1
            });

            // Bus sends `closing{slow_subscriber}` WITHOUT unlinking or touching `control.sock`.
            peer1.send(serde_json::json!({
                "ev": "closing",
                "reason": "slow_subscriber",
                "message": "event queue exceeded 256 KiB"
            }));
            drop(peer1);

            let mut peer2 = FakeBusPeer::accept(&listener);
            peer2.handshake_and_send_fleet(
                "inst-1",
                serde_json::json!({
                    "node-1": {
                        "ok": true,
                        "data": {
                            "host": "node-1",
                            "bus_instance": "inst-1",
                            "host_ver": 2,
                            "reachable": true,
                            "agents": [
                                { "name": "lead", "session": "agent-lead", "status": "idle" }
                            ]
                        }
                    }
                }),
            );
            wait_until(&wake_rx, || {
                bridge.query_json()["connected"] == true
                    && bridge
                        .agents()
                        .iter()
                        .any(|a| a.name == "lead" && a.status == AgentStatus::Idle)
            });

            drop(bridge);
            drop(peer2);
            drop(listener);
        }

        #[test]
        fn flapping_post_hello_eof_redials_at_most_once_and_parks_without_spinning() {
            let tmp = TempDir::new("flap");
            let sock = tmp.path().join("control.sock");
            let listener = bind_bus(&sock);

            let (wake_tx, _wake_rx) = mpsc::channel::<()>();
            let wake_tx = Mutex::new(wake_tx);
            let bridge = FleetBridge::start_with_socket(
                sock,
                Arc::new(move || {
                    let _ = wake_tx.lock().unwrap().send(());
                }),
            );

            // Twice in a row: accept, complete hello (was_up = true), immediately drop before
            // sending a fleet snapshot (snapshot_succeeded = false).
            for _ in 0..2 {
                let mut peer = FakeBusPeer::accept(&listener);
                let hello = peer.read_req();
                peer.send(serde_json::json!({
                    "id": hello.id,
                    "ok": true,
                    "data": { "local_host": "node-1", "bus_instance": "inst-flap", "host_ver": 1 }
                }));
                drop(peer);
            }

            // Third connection must NOT spin immediately (worker parked on SocketWatcher).
            assert!(
                FakeBusPeer::try_accept(&listener, Duration::from_millis(150)).is_none(),
                "flapping bus must not cause unbounded immediate redials"
            );
            // Waking via `request_refresh()` proves the worker was parked on SocketWatcher (not
            // dead or hung) and accepts exactly one fresh dial.
            bridge.request_refresh();
            let _peer3 = FakeBusPeer::accept(&listener);
            drop(bridge);
        }

        #[test]
        fn handles_closing_disconnect_and_socket_recreation_via_watcher() {
            let tmp = TempDir::new("recon");
            let sock = tmp.path().join("control.sock");
            let listener1 = bind_bus(&sock);

            let (wake_tx, wake_rx) = mpsc::channel::<()>();
            let wake_tx = Mutex::new(wake_tx);
            let bridge = FleetBridge::start_with_socket(
                sock.clone(),
                Arc::new(move || {
                    let _ = wake_tx.lock().unwrap().send(());
                }),
            );

            let mut peer1 = FakeBusPeer::accept(&listener1);
            peer1.handshake_and_send_fleet(
                "inst-1",
                serde_json::json!({
                    "node-1": {
                        "ok": true,
                        "data": {
                            "host": "node-1",
                            "reachable": true,
                            "agents": [
                                { "name": "alpha", "session": "agent-alpha", "status": "idle" }
                            ]
                        }
                    }
                }),
            );
            wait_until(&wake_rx, || {
                bridge.query_json()["connected"] == true && bridge.agents().len() == 1
            });

            // Bus sends `closing`, drops listener and unlinks socket.
            peer1.send(serde_json::json!({
                "ev": "closing",
                "reason": "too_many_connections",
                "message": "bus restarting"
            }));
            drop(listener1);
            let _ = std::fs::remove_file(&sock);
            drop(peer1);

            wait_until(&wake_rx, || {
                bridge.query_json()["connected"] == false && bridge.agents().is_empty()
            });

            // Recreate control.sock -> kernel watcher wakes worker and reconnects with zero timers.
            let listener2 = bind_bus(&sock);
            let mut peer2 = FakeBusPeer::accept(&listener2);
            peer2.handshake_and_send_fleet(
                "inst-2",
                serde_json::json!({
                    "node-1": {
                        "ok": true,
                        "data": {
                            "host": "node-1",
                            "reachable": true,
                            "agents": [
                                { "name": "beta", "session": "agent-beta", "status": "processing" }
                            ]
                        }
                    }
                }),
            );

            wait_until(&wake_rx, || {
                bridge.query_json()["connected"] == true
                    && bridge
                        .agents()
                        .iter()
                        .any(|a| a.name == "beta" && a.status == AgentStatus::Processing)
            });

            drop(bridge);
            drop(peer2);
            drop(listener2);
        }

        #[test]
        fn missing_parent_dir_connects_automatically_when_dir_and_socket_appear() {
            let tmp = TempDir::new("lateparent");
            let late_dir = tmp.path().join("missing-bus");
            let sock = late_dir.join("control.sock");

            let (wake_tx, wake_rx) = mpsc::channel::<()>();
            let wake_tx = Mutex::new(wake_tx);
            let bridge = FleetBridge::start_with_socket(
                sock.clone(),
                Arc::new(move || {
                    let _ = wake_tx.lock().unwrap().send(());
                }),
            );
            assert!(bridge.is_enabled());
            assert_eq!(bridge.query_json()["connected"], false);

            // Create the missing parent dir and socket WITHOUT calling request_refresh():
            // SocketWatcher watches nearest_existing_dir and wakes the worker automatically.
            std::fs::create_dir_all(&late_dir).expect("mkdir late_dir");
            let listener = bind_bus(&sock);

            let mut peer = FakeBusPeer::accept(&listener);
            peer.handshake_and_send_fleet(
                "inst-late",
                serde_json::json!({
                    "node-1": {
                        "ok": true,
                        "data": {
                            "host": "node-1",
                            "reachable": true,
                            "agents": [
                                { "name": "gamma", "session": "agent-gamma", "status": "idle" }
                            ]
                        }
                    }
                }),
            );

            wait_until(&wake_rx, || {
                bridge.query_json()["connected"] == true && bridge.agents().len() == 1
            });
            assert_eq!(bridge.agents()[0].name, "gamma");

            // Calling request_refresh() while connected issues a fresh rpc fleet snapshot.
            bridge.request_refresh();
            let refresh_req = peer.read_req();
            assert!(matches!(
                refresh_req.op,
                ControlOp::Rpc { ref target, ref rpc, .. } if target == "all" && rpc == "fleet"
            ));
            peer.send(serde_json::json!({
                "id": refresh_req.id,
                "ok": true,
                "data": {
                    "host": "node-1",
                    "reachable": true,
                    "agents": [
                        { "name": "gamma", "session": "agent-gamma", "status": "waiting" }
                    ]
                }
            }));
            wait_until(&wake_rx, || {
                bridge
                    .agents()
                    .iter()
                    .any(|a| a.name == "gamma" && a.status == AgentStatus::Waiting)
            });

            drop(bridge);
        }

        #[test]
        fn starts_before_socket_exists_and_connects_automatically_on_bind() {
            let tmp = TempDir::new("prebind");
            let sock = tmp.path().join("control.sock");

            let (wake_tx, wake_rx) = mpsc::channel::<()>();
            let wake_tx = Mutex::new(wake_tx);
            let bridge = FleetBridge::start_with_socket(
                sock.clone(),
                Arc::new(move || {
                    let _ = wake_tx.lock().unwrap().send(());
                }),
            );
            assert!(bridge.is_enabled());
            assert_eq!(bridge.query_json()["connected"], false);

            // Bind socket AFTER bridge started -> kernel watcher wakes and connects with zero timers.
            let listener = bind_bus(&sock);
            let mut peer = FakeBusPeer::accept(&listener);
            peer.handshake_and_send_fleet(
                "inst-pre",
                serde_json::json!({
                    "node-1": {
                        "ok": true,
                        "data": {
                            "host": "node-1",
                            "reachable": true,
                            "agents": [
                                { "name": "delta", "session": "agent-delta", "status": "idle" }
                            ]
                        }
                    }
                }),
            );

            wait_until(&wake_rx, || {
                bridge.query_json()["connected"] == true && bridge.agents().len() == 1
            });
            assert_eq!(bridge.agents()[0].name, "delta");
            drop(bridge);
        }
    }
}
