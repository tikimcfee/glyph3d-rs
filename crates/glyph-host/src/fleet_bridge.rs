//! Optional host-side fleet/agent status adapter (`ControlCommand::QueryAdapter { name: "fleet" }`)
//! mapping live terminal sessions to titlebar status pills and Command Palette quick-jump entries.
//!
//! Kept strictly inside `glyph-host` so `glyph-wm` and `glyph-port` remain 100% agent-agnostic.
//!
//! ## Known M4 Limitations & Tracked Follow-Ups
//! - **Polling exception (M5 follow-up):** M4 temporarily runs a background `Condvar` cadence
//!   ([`DEFAULT_REFRESH_INTERVAL`] = 3 s, plus bounded `poll(2)` / 10 ms exit-wait slices on the
//!   non-blocking `agent list --json` subprocess) as a documented exception to the zero-timers rule.
//!   M5 replaces this subprocess poll with an event-driven subscription to the fleet bus
//!   `stream.sock` via `agent-wire`.
//! - **Namespace scope:** [`match_terminal_to_agent`] requires an exact match on the terminal's
//!   `termd_id` (or exact title match against an agent's session/name) to avoid false-positive
//!   status pills. Under Stage's default `rs-stage` namespace (`stage-*` terminal IDs), pills and
//!   agent quick-jumps are intentionally inert unless Stage attaches to an agent namespace (e.g.
//!   `--stage-ns agents`) or opens agent-named sessions; `QueryAdapter { name: "fleet" }` still
//!   returns the full live agent list regardless of namespace.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Default background poll cadence for refreshing `agent list --json`.
pub const DEFAULT_REFRESH_INTERVAL: Duration = Duration::from_secs(3);

/// Hard upper bound on a single `agent list --json` invocation so a stalled binary never blocks
/// shutdown or leaks worker progress.
const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(2);

/// Cap stdout captured from `agent list --json` (2 MiB) to guard against runaway output.
const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;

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

/// One fleet agent entry parsed from `agent list --json`.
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

/// Parse `agent list --json` output into [`FleetAgent`] entries, ignoring unknown or null extra
/// fields so future `agent` CLI versions stay compatible.
pub fn parse_agent_list_json(raw: &str) -> Result<Vec<FleetAgent>, String> {
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid fleet agent JSON: {e}"))?;
    let items = match &value {
        serde_json::Value::Array(arr) => arr,
        serde_json::Value::Object(map) => match map.get("agents") {
            Some(serde_json::Value::Array(arr)) => arr,
            _ => {
                return Err("expected JSON array or {\"agents\": [...]} object".to_owned());
            }
        },
        _ => return Err("expected JSON array of fleet agents".to_owned()),
    };

    let mut agents = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err("fleet agent entry is not a JSON object".to_owned());
        };
        let Some(name) = obj
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let host = obj
            .get("host")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let status = obj
            .get("status")
            .and_then(serde_json::Value::as_str)
            .map_or_else(AgentStatus::default, AgentStatus::parse);
        let session = obj
            .get("session")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let backend = obj
            .get("backend")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        agents.push(FleetAgent {
            name: name.to_owned(),
            host,
            status,
            session,
            backend,
        });
    }
    Ok(agents)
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

/// Match a terminal's `termd_id` (and fallback window `title`) against live fleet agents.
///
/// Match priority:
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
    if let Some(tid) = termd_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(a) = agents
            .iter()
            .find(|a| !a.session.is_empty() && a.session == tid)
        {
            return Some(a);
        }
        if let Some(stripped) = tid.strip_prefix("agent-") {
            if let Some(a) = agents
                .iter()
                .find(|a| !a.name.is_empty() && a.name == stripped)
            {
                return Some(a);
            }
        }
        return agents.iter().find(|a| !a.name.is_empty() && a.name == tid);
    }

    let trimmed_title = title.trim();
    if trimmed_title.is_empty() {
        return None;
    }

    if let Some(a) = agents
        .iter()
        .find(|a| !a.session.is_empty() && a.session == trimmed_title)
    {
        return Some(a);
    }
    if let Some(stripped) = trimmed_title.strip_prefix("agent-") {
        if let Some(a) = agents
            .iter()
            .find(|a| !a.name.is_empty() && a.name == stripped)
        {
            return Some(a);
        }
    }
    agents
        .iter()
        .find(|a| !a.name.is_empty() && a.name == trimmed_title)
}

/// Format a titlebar status pill for a matched [`FleetAgent`].
///
/// Uses compact labels (`RUN`, `WAIT`, `IDLE`, `END`) when the window `title` already names the
/// agent as a whole identifier token, and `"{name}: {short}"` otherwise.
#[must_use]
pub fn format_agent_badge(agent: &FleetAgent, title: &str) -> (String, [f32; 4]) {
    let (short, color) = status_pill(&agent.status);
    if agent.name.is_empty() || contains_identifier_token(title, &agent.name) {
        (short, color)
    } else {
        (format!("{}: {short}", agent.name), color)
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: `c_path` is a valid NUL-terminated path and `libc::X_OK` checks effective-user
        // execute permission without side effects.
        unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn is_truthy_flag(val: &str) -> bool {
    matches!(val.trim().to_ascii_lowercase().as_str(), "1" | "true")
}

/// Pure, testable binary discovery matching [`discover_agent_bin`]'s precedence:
/// 1. Disabled when `no_fleet` is `"1"` or `"true"`.
/// 2. Explicit `GLYPH_AGENT_BIN` if executable.
/// 3. `$HOME/.local/bin/agent` if executable.
/// 4. First executable `agent` found on `PATH`.
#[must_use]
pub fn discover_agent_bin_with(
    no_fleet: Option<&str>,
    explicit_bin: Option<&OsStr>,
    home_dir: Option<&Path>,
    path_env: Option<&OsStr>,
) -> Option<PathBuf> {
    if no_fleet.is_some_and(is_truthy_flag) {
        return None;
    }
    if let Some(explicit) = explicit_bin.filter(|s| !s.is_empty()) {
        let p = PathBuf::from(explicit);
        if is_executable_file(&p) {
            return Some(p);
        }
    }
    if let Some(home) = home_dir {
        let candidate = home.join(".local").join("bin").join("agent");
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    if let Some(path_var) = path_env {
        for dir in std::env::split_paths(path_var) {
            let candidate = dir.join("agent");
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Discover the optional `agent` CLI binary from environment and `PATH`.
///
/// Returns `None` (clean zero-overhead no-op) when `GLYPH_STAGE_NO_FLEET` is `"1"`/`"true"` or
/// when no executable `agent` binary is installed.
#[must_use]
pub fn discover_agent_bin() -> Option<PathBuf> {
    let no_fleet = std::env::var("GLYPH_STAGE_NO_FLEET").ok();
    let explicit_bin = std::env::var_os("GLYPH_AGENT_BIN");
    let home_dir = std::env::var_os("HOME").map(PathBuf::from);
    let path_env = std::env::var_os("PATH");
    discover_agent_bin_with(
        no_fleet.as_deref(),
        explicit_bin.as_deref(),
        home_dir.as_deref(),
        path_env.as_deref(),
    )
}

#[derive(Default)]
struct SharedState {
    agents: Vec<FleetAgent>,
    last_error: Option<String>,
    consecutive_errors: u32,
    refresh_requested: bool,
    stop: bool,
}

fn is_stopped(shared: &(Mutex<SharedState>, Condvar)) -> bool {
    shared.0.lock().is_ok_and(|s| s.stop)
}

#[cfg(unix)]
fn run_agent_list_bounded(
    bin: &Path,
    timeout: Duration,
    shared: &(Mutex<SharedState>, Condvar),
) -> Result<Vec<FleetAgent>, String> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let kill_child_group = |child: &mut std::process::Child| {
        if let Ok(raw) = i32::try_from(child.id()) {
            if raw > 0 {
                // SAFETY: `child` was spawned with `process_group(0)` and has not been reaped yet,
                // so `-raw` targets exclusively this child's process group (including wrappers).
                unsafe {
                    let _ = libc::kill(-raw, libc::SIGKILL);
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    };

    let mut child = Command::new(bin)
        .args(["list", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("failed spawning {}: {e}", bin.display()))?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "agent subprocess stdout unavailable".to_owned())?;
    let fd = stdout.as_raw_fd();
    // Set O_NONBLOCK so a spurious POLLIN readiness notification can never block `read` past
    // `SUBPROCESS_TIMEOUT` or stall `FleetBridge::drop`.
    // SAFETY: `fd` is the live stdout pipe descriptor owned by `stdout`.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    let deadline = Instant::now() + timeout;
    let mut output = Vec::new();
    let mut buf = [0u8; 4096];

    loop {
        if is_stopped(shared) {
            kill_child_group(&mut child);
            return Err("fleet bridge stopping".to_owned());
        }
        let now = Instant::now();
        if now >= deadline {
            kill_child_group(&mut child);
            return Err("agent list timed out".to_owned());
        }
        let wait_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .clamp(1, 50) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid stack-allocated `pollfd` describing `stdout`'s live raw fd,
        // `nfds = 1`, and `poll` only inspects/writes `pfd.revents` within that single element.
        let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            kill_child_group(&mut child);
            return Err(format!("poll on agent stdout failed: {err}"));
        }
        if rc == 0 {
            continue;
        }
        if (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if output.len() + n > MAX_OUTPUT_BYTES {
                        kill_child_group(&mut child);
                        return Err("agent list output exceeded size limit".to_owned());
                    }
                    output.extend_from_slice(&buf[..n]);
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::Interrupted
                        || e.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    continue;
                }
                Err(e) => {
                    kill_child_group(&mut child);
                    return Err(format!("reading agent stdout failed: {e}"));
                }
            }
        } else if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            break;
        }
    }

    drop(stdout);

    // Wait for child exit within the remaining timeout budget without busy-spinning.
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                let now = Instant::now();
                if is_stopped(shared) || now >= deadline {
                    kill_child_group(&mut child);
                    return Err("agent list did not exit in time".to_owned());
                }
                let slice = deadline
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(10));
                match shared.0.lock() {
                    Ok(guard) => {
                        if guard.stop {
                            kill_child_group(&mut child);
                            return Err("fleet bridge stopping".to_owned());
                        }
                        let _ = shared.1.wait_timeout(guard, slice);
                    }
                    Err(_) => {
                        kill_child_group(&mut child);
                        return Err("fleet bridge state lock poisoned".to_owned());
                    }
                }
            }
            Err(e) => {
                kill_child_group(&mut child);
                return Err(format!("waiting on agent process failed: {e}"));
            }
        }
    };

    if !status.success() {
        return Err(format!("agent list exited with {status}"));
    }
    let raw =
        String::from_utf8(output).map_err(|e| format!("agent list produced invalid UTF-8: {e}"))?;
    parse_agent_list_json(&raw)
}

#[cfg(not(unix))]
fn run_agent_list_bounded(
    _bin: &Path,
    _timeout: Duration,
    _shared: &(Mutex<SharedState>, Condvar),
) -> Result<Vec<FleetAgent>, String> {
    Err("fleet bridge subprocess polling is only supported on Unix".to_owned())
}

/// Apply one refresh result into `state`; returns `true` only when the visible agent snapshot
/// changed (so idle hosts emit zero spurious redraws). After 2 consecutive errors, clears stale
/// agents so outdated pills do not masquerade as live.
fn apply_refresh_result(state: &mut SharedState, res: Result<Vec<FleetAgent>, String>) -> bool {
    match res {
        Ok(agents) => {
            state.last_error = None;
            state.consecutive_errors = 0;
            if state.agents != agents {
                state.agents = agents;
                true
            } else {
                false
            }
        }
        Err(err) => {
            state.last_error = Some(err);
            state.consecutive_errors = state.consecutive_errors.saturating_add(1);
            if state.consecutive_errors >= 2 && !state.agents.is_empty() {
                state.agents.clear();
                true
            } else {
                false
            }
        }
    }
}

/// Optional non-blocking fleet status bridge backed by a single lightweight worker thread.
///
/// Degrades to a zero-thread, zero-overhead no-op when `agent` is unavailable or disabled via
/// `GLYPH_STAGE_NO_FLEET=1`.
pub struct FleetBridge {
    enabled: bool,
    shared: Arc<(Mutex<SharedState>, Condvar)>,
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
    /// Auto-discover `agent` and start the background bridge, or return [`Self::disabled`] if
    /// unavailable or opted out via `GLYPH_STAGE_NO_FLEET`.
    #[must_use]
    pub fn start(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        #[cfg(not(unix))]
        {
            let _ = wake;
            return Self::disabled();
        }
        #[cfg(unix)]
        {
            let Some(bin) = discover_agent_bin() else {
                return Self::disabled();
            };
            Self::start_with_bin(bin, DEFAULT_REFRESH_INTERVAL, wake)
        }
    }

    /// Start the background bridge against an explicit `agent` binary path and refresh cadence.
    #[must_use]
    pub fn start_with_bin(
        bin: PathBuf,
        refresh_interval: Duration,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self::start_with_fetcher(
            move |shared| run_agent_list_bounded(&bin, SUBPROCESS_TIMEOUT, shared),
            refresh_interval,
            wake,
        )
    }

    fn start_with_fetcher<F>(
        mut fetch: F,
        refresh_interval: Duration,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self
    where
        F: FnMut(&(Mutex<SharedState>, Condvar)) -> Result<Vec<FleetAgent>, String>
            + Send
            + 'static,
    {
        let shared = Arc::new((Mutex::new(SharedState::default()), Condvar::new()));
        let bg = Arc::clone(&shared);
        let interval = refresh_interval.max(Duration::from_millis(50));

        let worker = thread::Builder::new()
            .name("glyph-fleet-bridge".to_owned())
            .spawn(move || loop {
                if is_stopped(&bg) {
                    break;
                }
                let result = fetch(&bg);
                let should_wake = match bg.0.lock() {
                    Ok(mut state) => {
                        if state.stop {
                            break;
                        }
                        apply_refresh_result(&mut state, result)
                    }
                    Err(_) => break,
                };
                if should_wake {
                    wake();
                }

                let mut guard = match bg.0.lock() {
                    Ok(g) => g,
                    Err(_) => break,
                };
                let next_deadline = Instant::now() + interval;
                while !guard.stop && !guard.refresh_requested {
                    let now = Instant::now();
                    if now >= next_deadline {
                        break;
                    }
                    let remaining = next_deadline.saturating_duration_since(now);
                    guard = match bg.1.wait_timeout(guard, remaining) {
                        Ok((g, _)) => g,
                        Err(_) => return,
                    };
                }
                if guard.stop {
                    break;
                }
                guard.refresh_requested = false;
            })
            .ok();

        let enabled = worker.is_some();
        Self {
            enabled,
            shared,
            worker,
        }
    }

    /// Create a zero-overhead disabled bridge (no thread, no subprocess).
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            shared: Arc::new((Mutex::new(SharedState::default()), Condvar::new())),
            worker: None,
        }
    }

    /// Create an enabled bridge backed by static agent data (no thread, no subprocess) for
    /// deterministic unit tests.
    #[must_use]
    pub fn from_static(agents: Vec<FleetAgent>) -> Self {
        Self {
            enabled: true,
            shared: Arc::new((
                Mutex::new(SharedState {
                    agents,
                    ..SharedState::default()
                }),
                Condvar::new(),
            )),
            worker: None,
        }
    }

    /// Whether this bridge is active (live worker or static test snapshot).
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Snapshot clone of the latest known fleet agents.
    #[must_use]
    pub fn agents(&self) -> Vec<FleetAgent> {
        if !self.enabled {
            return Vec::new();
        }
        self.shared
            .0
            .lock()
            .map(|s| s.agents.clone())
            .unwrap_or_default()
    }

    /// Wake the background worker to perform an immediate refresh (no-op when disabled or static).
    pub fn request_refresh(&self) {
        if !self.enabled || self.worker.is_none() {
            return;
        }
        if let Ok(mut state) = self.shared.0.lock() {
            state.refresh_requested = true;
            self.shared.1.notify_all();
        }
    }

    /// Resolve a titlebar status pill `(label, sRGB color)` for a terminal window, if it matches
    /// a known fleet agent.
    #[must_use]
    pub fn badge_for_terminal(
        &self,
        termd_id: Option<&str>,
        title: &str,
    ) -> Option<(String, [f32; 4])> {
        if !self.enabled {
            return None;
        }
        let guard = self.shared.0.lock().ok()?;
        let agent = match_terminal_to_agent(&guard.agents, termd_id, title)?;
        Some(format_agent_badge(agent, title))
    }

    /// JSON response payload for `ControlCommand::QueryAdapter { name: "fleet" }`.
    #[must_use]
    pub fn query_json(&self) -> serde_json::Value {
        let (agents, last_error) = match self.shared.0.lock() {
            Ok(s) => (s.agents.clone(), s.last_error.clone()),
            Err(_) => (
                Vec::new(),
                Some("fleet bridge state lock poisoned".to_owned()),
            ),
        };
        serde_json::json!({
            "adapter": "fleet",
            "enabled": self.enabled,
            "count": agents.len(),
            "agents": agents,
            "last_error": last_error,
        })
    }
}

impl Drop for FleetBridge {
    fn drop(&mut self) {
        if let Ok(mut state) = self.shared.0.lock() {
            state.stop = true;
            self.shared.1.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    use super::*;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "glyph-fleet-test-{prefix}-{}-{n}",
                std::process::id()
            ));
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

    fn write_exec_file(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dirs");
        }
        std::fs::write(path, contents).expect("write script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path).expect("metadata").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).expect("chmod +x");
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

        // UTF-8 safe truncation and empty fallback.
        let (utf8_label, _) = status_pill(&AgentStatus::Unknown("🦀✨🚀🔥🎉🌟⚡".to_owned()));
        assert_eq!(utf8_label.chars().count(), 6);
        assert_eq!(status_pill(&AgentStatus::Unknown(String::new())).0, "UNK");

        // Round-trip serde preserves canonical wire strings.
        let agent = sample_agent("builder", AgentStatus::Waiting);
        let json = serde_json::to_string(&agent).expect("serialize");
        let parsed: FleetAgent = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed, agent);
    }

    #[test]
    fn parse_agent_list_json_tolerates_missing_null_and_extra_fields() {
        let raw = r#"[
            {
                "name": "lead-a",
                "host": "host-a",
                "status": "processing",
                "session": "agent-lead-a",
                "backend": "agy",
                "parent": null,
                "created_at": "2026-12-11T13:12:37-06:00",
                "practice_ver": 10,
                "future_nested": { "flag": true }
            },
            {
                "name": "minimal-worker",
                "status": "WAITING",
                "backend": null
            },
            {
                "name": "",
                "status": "idle"
            }
        ]"#;

        let parsed = parse_agent_list_json(raw).expect("parse array");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "lead-a");
        assert_eq!(parsed[0].host, "host-a");
        assert_eq!(parsed[0].status, AgentStatus::Processing);
        assert_eq!(parsed[0].session, "agent-lead-a");
        assert_eq!(parsed[0].backend, "agy");

        assert_eq!(parsed[1].name, "minimal-worker");
        assert_eq!(parsed[1].host, "");
        assert_eq!(parsed[1].status, AgentStatus::Waiting);
        assert_eq!(parsed[1].session, "");
        assert_eq!(parsed[1].backend, "");

        // Wrapped {"agents": [...]} form also works.
        let wrapped = r#"{"agents": [{"name": "solo", "status": "idle"}]}"#;
        let parsed_wrapped = parse_agent_list_json(wrapped).expect("parse wrapped");
        assert_eq!(parsed_wrapped.len(), 1);
        assert_eq!(parsed_wrapped[0].status, AgentStatus::Idle);

        // Invalid payloads return Err.
        assert!(parse_agent_list_json("not json").is_err());
        assert!(parse_agent_list_json("42").is_err());
        assert!(parse_agent_list_json("{}").is_err());
        assert!(parse_agent_list_json("[123]").is_err());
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

        // Exact session match via termd_id.
        let m = match_terminal_to_agent(&agents, Some("custom-sess-99"), "zsh").expect("session");
        assert_eq!(m.name, "reviewer");

        // Exact `agent-<name>` match via termd_id.
        let m = match_terminal_to_agent(&agents, Some("agent-worker-2"), "shell").expect("prefix");
        assert_eq!(m.name, "worker-2");

        // Exact `<name>` match via termd_id.
        let m = match_terminal_to_agent(&agents, Some("worker"), "shell").expect("name");
        assert_eq!(m.name, "worker");

        // When `termd_id` is known (e.g. a regular user shell `stage-123-1`), NEVER fall through
        // to window title matching even if the title mentions an agent name.
        assert!(match_terminal_to_agent(&agents, Some("stage-123-1"), "worker-2 — bash").is_none());
        assert!(match_terminal_to_agent(&agents, Some("stage-123-1"), "worker").is_none());

        // Without `termd_id`, only exact title matches succeed (never arbitrary substring titles).
        let m = match_terminal_to_agent(&agents, None, "worker-2").expect("exact title");
        assert_eq!(m.name, "worker-2");
        assert!(match_terminal_to_agent(&agents, None, "worker-2 — bash").is_none());
        assert!(match_terminal_to_agent(&agents, None, "ssh worker").is_none());

        // Non-matching terminal returns None.
        assert!(match_terminal_to_agent(&agents, Some("myworker"), "myworker — zsh").is_none());

        // Compact badge uses whole-token match (`worker` on `worker-2` stays prefixed, never compact).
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

        // Disabled bridge always returns None and empty agents.
        let disabled = FleetBridge::disabled();
        assert!(!disabled.is_enabled());
        assert!(disabled.agents().is_empty());
        assert!(disabled
            .badge_for_terminal(Some("agent-worker"), "worker")
            .is_none());
        let dj = disabled.query_json();
        assert_eq!(dj["adapter"], "fleet");
        assert_eq!(dj["enabled"], false);
        assert_eq!(dj["count"], 0);
    }

    #[test]
    fn binary_discovery_respects_disable_flag_and_precedence() {
        let tmp = TempDir::new("discover");
        let explicit = tmp.path().join("explicit-agent");
        let home_dir = tmp.path().join("fake-home");
        let home_bin = home_dir.join(".local/bin/agent");
        let path_dir = tmp.path().join("bin-on-path");
        let path_bin = path_dir.join("agent");
        let non_exec = tmp.path().join("not-exec");

        write_exec_file(&explicit, "#!/bin/sh\n");
        write_exec_file(&home_bin, "#!/bin/sh\n");
        write_exec_file(&path_bin, "#!/bin/sh\n");
        std::fs::write(&non_exec, "plain text").expect("write non-exec");

        // Opt-out flag suppresses discovery regardless of available binaries.
        assert_eq!(
            discover_agent_bin_with(
                Some("1"),
                Some(explicit.as_os_str()),
                Some(&home_dir),
                Some(path_dir.as_os_str()),
            ),
            None
        );
        assert_eq!(
            discover_agent_bin_with(
                Some("TRUE"),
                Some(explicit.as_os_str()),
                Some(&home_dir),
                Some(path_dir.as_os_str()),
            ),
            None
        );

        // Explicit GLYPH_AGENT_BIN wins over $HOME/.local/bin/agent and PATH.
        assert_eq!(
            discover_agent_bin_with(
                Some("0"),
                Some(explicit.as_os_str()),
                Some(&home_dir),
                Some(path_dir.as_os_str()),
            ),
            Some(explicit)
        );

        // Non-executable explicit path falls through to $HOME/.local/bin/agent.
        #[cfg(unix)]
        assert_eq!(
            discover_agent_bin_with(
                None,
                Some(non_exec.as_os_str()),
                Some(&home_dir),
                Some(path_dir.as_os_str()),
            ),
            Some(home_bin)
        );

        // Without HOME binary, PATH search finds agent.
        let empty_home = tmp.path().join("empty-home");
        assert_eq!(
            discover_agent_bin_with(None, None, Some(&empty_home), Some(path_dir.as_os_str())),
            Some(path_bin)
        );

        // Missing everywhere yields None.
        assert_eq!(
            discover_agent_bin_with(None, None, Some(&empty_home), Some(OsStr::new(""))),
            None
        );
    }

    #[test]
    fn worker_wakes_only_on_snapshot_changes_and_drops_cleanly() {
        let (wake_tx, wake_rx) = mpsc::channel::<usize>();
        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake_count_bg = Arc::clone(&wake_count);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let n = wake_count_bg.fetch_add(1, Ordering::SeqCst) + 1;
            let _ = wake_tx.send(n);
        });

        let (entered_tx, entered_rx) = mpsc::channel::<usize>();
        let (gate3_tx, gate3_rx) = mpsc::channel::<()>();
        let (gate4_tx, gate4_rx) = mpsc::channel::<()>();
        let (gate5_tx, gate5_rx) = mpsc::channel::<()>();
        let call_num = Arc::new(AtomicUsize::new(0));

        let bridge = FleetBridge::start_with_fetcher(
            move |_| {
                let n = call_num.fetch_add(1, Ordering::SeqCst) + 1;
                let _ = entered_tx.send(n);
                match n {
                    1 | 2 => Ok(vec![sample_agent("alpha", AgentStatus::Idle)]),
                    3 => {
                        let _ = gate3_rx.recv();
                        Ok(vec![sample_agent("alpha", AgentStatus::Waiting)])
                    }
                    4 => {
                        let _ = gate4_rx.recv();
                        Err("bus temporarily offline".to_owned())
                    }
                    5 => {
                        let _ = gate5_rx.recv();
                        Ok(vec![sample_agent("alpha", AgentStatus::Waiting)])
                    }
                    _ => Ok(vec![sample_agent("alpha", AgentStatus::Waiting)]),
                }
            },
            Duration::from_secs(60),
            wake,
        );

        // Refresh 1 loads initial snapshot and wakes once.
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(1));
        assert_eq!(wake_rx.recv_timeout(Duration::from_secs(5)), Ok(1));
        assert_eq!(bridge.agents().len(), 1);
        assert_eq!(bridge.agents()[0].status, AgentStatus::Idle);

        // Refresh 2 returns identical data; request refresh 3 right after refresh 2 enters so
        // refresh 3's entry proves refresh 2 finished WITHOUT firing a second wake.
        bridge.request_refresh();
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(2));
        bridge.request_refresh();
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(3));
        assert_eq!(
            wake_count.load(Ordering::SeqCst),
            1,
            "unchanged snapshot must not trigger spurious wake"
        );

        // Release refresh 3 (status changed to Waiting) -> wake #2 fires.
        gate3_tx.send(()).expect("release refresh 3");
        assert_eq!(wake_rx.recv_timeout(Duration::from_secs(5)), Ok(2));
        assert_eq!(bridge.agents()[0].status, AgentStatus::Waiting);

        // Refresh 4 returns an error -> preserves last agents, records last_error, no wake.
        bridge.request_refresh();
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(4));
        gate4_tx.send(()).expect("release refresh 4");
        bridge.request_refresh();
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(5));
        assert_eq!(wake_count.load(Ordering::SeqCst), 2);
        let q = bridge.query_json();
        assert_eq!(q["enabled"], true);
        assert_eq!(q["count"], 1);
        assert_eq!(q["last_error"], "bus temporarily offline");

        // Release refresh 5 -> succeeds cleanly and exits cleanly on Drop.
        gate5_tx.send(()).expect("release refresh 5");
        drop(bridge);
    }

    #[cfg(unix)]
    #[test]
    fn start_with_bin_executes_fake_agent_script_end_to_end() {
        let tmp = TempDir::new("fake-cli");
        let payload = tmp.path().join("agents.json");
        let script = tmp.path().join("agent");
        std::fs::write(
            &payload,
            r#"[{"name":"builder","host":"node-1","status":"processing","session":"agent-builder","backend":"agy"}]"#,
        )
        .expect("write payload");
        write_exec_file(
            &script,
            &format!("#!/bin/sh\ncat \"{}\"\n", payload.display()),
        );

        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = wake_tx.send(());
        });

        let bridge = FleetBridge::start_with_bin(script, Duration::from_secs(60), wake);
        assert!(bridge.is_enabled());
        wake_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("initial subprocess refresh should wake");

        let agents = bridge.agents();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].name, "builder");
        assert_eq!(agents[0].status, AgentStatus::Processing);

        let badge = bridge
            .badge_for_terminal(Some("agent-builder"), "zsh")
            .expect("matched badge");
        assert_eq!(badge.0, "builder: RUN");

        let json = bridge.query_json();
        assert_eq!(json["adapter"], "fleet");
        assert_eq!(json["enabled"], true);
        assert_eq!(json["count"], 1);
        assert_eq!(json["last_error"], serde_json::Value::Null);

        drop(bridge);
    }
}
