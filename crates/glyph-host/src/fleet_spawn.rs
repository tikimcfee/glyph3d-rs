//! Canonical Fleet Spawn & Roster Engine for Stage.
//!
//! Shared by the native Spawn Modal (`spawn_modal.rs`), Command Palette, sidebar `+Agent` /
//! empty-viewport `+ Agent` entry points, and sandboxed live guest `LiveEffect::SpawnAgent`
//! syscalls so validation, `agent roster list --json` caching, `agent spawn` argv construction,
//! timeouts, and `AGENT_NAME` stripping have a single owner.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use glyph_ui::{SpawnHarnessChoice, SpawnModelChoice};
use glyph_wm::SurfaceId;
use serde::Deserialize;
use term_session::Target;

use crate::palette::expand_tilde_path;

/// Global cap on concurrent detached `agent spawn` worker threads.
pub const MAX_IN_FLIGHT_AGENT_SPAWNS: usize = 2;

/// Bounded wait timeout for background `agent roster list --json` queries.
const ROSTER_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// Bounded wait timeout for detached `agent spawn` calls (local or remote over bus).
const AGENT_SPAWN_TIMEOUT: Duration = Duration::from_secs(45);

/// Valid `--pick` task kinds supported by `agent spawn --pick <kind>`.
pub const ALLOWED_PICK_KINDS: [&str; 10] = [
    "edit",
    "bugfix",
    "feature",
    "long-horizon",
    "review",
    "research",
    "design",
    "test",
    "kernel",
    "chat",
];

/// Valid `--effort` values supported by `agent spawn --effort <level>`.
const ALLOWED_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

static IN_FLIGHT_AGENT_SPAWNS: AtomicUsize = AtomicUsize::new(0);

/// RAII concurrency slot for detached `agent spawn` worker threads.
pub struct InFlightAgentSpawnGuard;

impl InFlightAgentSpawnGuard {
    pub fn try_acquire() -> Option<Self> {
        IN_FLIGHT_AGENT_SPAWNS
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                (cur < MAX_IN_FLIGHT_AGENT_SPAWNS).then_some(cur + 1)
            })
            .ok()
            .map(|_| Self)
    }
}

impl Drop for InFlightAgentSpawnGuard {
    fn drop(&mut self) {
        let _ = IN_FLIGHT_AGENT_SPAWNS.fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
            Some(cur.saturating_sub(1))
        });
    }
}

/// Returns `true` when fleet integration is explicitly disabled via environment variables.
#[must_use]
pub fn fleet_disabled_by_env() -> bool {
    let check = |key: &str| {
        std::env::var(key)
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true"))
    };
    check("GLYPH_NO_FLEET") || check("GLYPH_STAGE_NO_FLEET")
}

/// Returns `true` when `path` exists as an executable regular file.
#[must_use]
pub fn is_executable_agent_binary(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Validate an agent name (`1..=48`, `[a-z0-9-]`, must not start with `'-'`).
pub fn validate_agent_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() || name.len() > 48 {
        return Err(format!(
            "invalid agent name {raw:?}: length must be 1..=48 bytes"
        ));
    }
    if name.starts_with('-') {
        return Err(format!(
            "invalid agent name {raw:?}: must not start with '-'"
        ));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(format!(
            "invalid agent name {raw:?}: only [a-z0-9-] allowed"
        ));
    }
    Ok(name.to_owned())
}

/// Validate an agent backend/harness identifier (`claude`, `agy`, `shell`, etc.).
pub fn validate_agent_backend(raw: &str) -> Result<String, String> {
    let b = raw.trim();
    if b.is_empty() || b.len() > 24 || b.starts_with('-') {
        return Err(format!("invalid agent backend {raw:?}"));
    }
    if !b
        .bytes()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
    {
        return Err(format!("invalid agent backend {raw:?}"));
    }
    Ok(b.to_owned())
}

/// Validate a model identifier passed to `--model`.
pub fn validate_agent_model(raw: &str) -> Result<String, String> {
    let m = raw.trim();
    if m.is_empty() || m.len() > 64 || m.starts_with('-') {
        return Err(format!("invalid agent model {raw:?}"));
    }
    if !m
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b':' | b'/' | b'-'))
    {
        return Err(format!("invalid agent model {raw:?}"));
    }
    Ok(m.to_owned())
}

/// Validate an effort level passed to `--effort`.
pub fn validate_agent_effort(raw: &str) -> Result<String, String> {
    let e = raw.trim().to_ascii_lowercase();
    if ALLOWED_EFFORTS.contains(&e.as_str()) {
        Ok(e)
    } else {
        Err(format!(
            "invalid effort {raw:?}: expected one of {}",
            ALLOWED_EFFORTS.join(", ")
        ))
    }
}

/// Validate a task kind passed to `--pick`.
pub fn validate_agent_pick(raw: &str) -> Result<String, String> {
    let k = raw.trim().to_ascii_lowercase();
    if ALLOWED_PICK_KINDS.contains(&k.as_str()) {
        Ok(k)
    } else {
        Err(format!("invalid pick task kind {raw:?}"))
    }
}

/// Validate a fleet host name for `--host`.
pub fn validate_host_name(raw: &str) -> Result<String, String> {
    let h = raw.trim();
    if h.is_empty() || h.len() > 64 || h.starts_with('-') {
        return Err(format!("invalid host name {raw:?}"));
    }
    if !h
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
    {
        return Err(format!("invalid host name {raw:?}"));
    }
    Ok(h.to_owned())
}

/// Validate an existing local working directory (expanding `~`, rejecting `..`, canonicalizing).
pub fn validate_local_cwd(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 1024 || trimmed.chars().any(char::is_control) {
        return Err(format!("invalid working directory {raw:?}"));
    }
    let path = expand_tilde_path(trimmed);
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!(
            "working directory {raw:?} must not contain '..' path traversal"
        ));
    }
    if !path.is_dir() {
        return Err(format!(
            "working directory '{}' is not an existing directory",
            path.display()
        ));
    }
    std::fs::canonicalize(&path).map_err(|err| {
        format!(
            "failed to canonicalize working directory '{}': {err}",
            path.display()
        )
    })
}

/// Validate a remote working directory for `agent spawn --cwd` (`~`, `~/...`, or `/...`; rejects
/// `~user` and control chars).
pub fn validate_remote_cwd(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 1024 || trimmed.chars().any(char::is_control) {
        return Err(format!("invalid remote directory {raw:?}"));
    }
    if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with('/') {
        if trimmed.split('/').any(|seg| seg == "..") {
            return Err(format!(
                "remote directory {raw:?} must not contain '..' path traversal"
            ));
        }
        Ok(trimmed.to_owned())
    } else if trimmed.starts_with('~') {
        Err("remote directory cannot use '~user'; use '~', '~/...', or '/...'".to_owned())
    } else {
        Err("remote directory must be '~', '~/...', or an absolute '/...' path".to_owned())
    }
}

/// Validate a remote working directory for `g3d-termd` shell spawns.
///
/// Unlike `agent spawn`, `g3d-termd` requires either `None` (which opens in the remote user's
/// `$HOME`) or an actual absolute `/...` path — it does not expand `~` or `~/...`.
/// Empty strings and bare `"~"` normalize to `Ok(None)`.
pub fn validate_remote_shell_cwd(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "~" {
        return Ok(None);
    }
    if trimmed.len() > 1024 || trimmed.chars().any(char::is_control) {
        return Err(format!("invalid remote directory {raw:?}"));
    }
    if trimmed.starts_with('/') {
        if trimmed.split('/').any(|seg| seg == "..") {
            return Err(format!(
                "remote directory {raw:?} must not contain '..' path traversal"
            ));
        }
        Ok(Some(trimmed.to_owned()))
    } else {
        Err("Remote shell cwd must be empty (home) or an absolute /path".to_owned())
    }
}

/// Strictly validated arguments for [`glyph_live_api::LiveEffect::SpawnAgent`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedSpawnAgent {
    pub name: String,
    pub backend: Option<String>,
    pub model: Option<String>,
    pub cwd: Option<PathBuf>,
}

/// Validate [`glyph_live_api::LiveEffect::SpawnAgent`] inputs strictly before any process boundary
/// is touched.
pub fn validate_spawn_agent_args(
    name: &str,
    backend: Option<&str>,
    model: Option<&str>,
    cwd: Option<&str>,
) -> Result<ValidatedSpawnAgent, String> {
    let name = validate_agent_name(name)?;
    let backend = match backend.map(str::trim).filter(|s| !s.is_empty()) {
        Some(b) => Some(validate_agent_backend(b)?),
        None => None,
    };
    let model = match model.map(str::trim).filter(|s| !s.is_empty()) {
        Some(m) => Some(validate_agent_model(m)?),
        None => None,
    };
    let cwd = match cwd.map(str::trim).filter(|s| !s.is_empty()) {
        Some(c) => Some(validate_local_cwd(c)?),
        None => None,
    };
    Ok(ValidatedSpawnAgent {
        name,
        backend,
        model,
        cwd,
    })
}

/// Model / backend selection for an `agent spawn` invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentModelSelection {
    /// Let `agent spawn --pick <kind>` pick harness, model, and effort from the roster.
    Pick(String),
    /// Explicit `--backend`, optional `--model`, and optional `--effort`.
    Explicit {
        backend: String,
        model: Option<String>,
        effort: Option<String>,
    },
}

/// Validated or pending request to launch an agent via `agent spawn`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSpawnRequest {
    pub name: String,
    /// Target host name (`None` or `is_local == true` means local host).
    pub host: Option<String>,
    pub is_local: bool,
    pub selection: AgentModelSelection,
    pub cwd: Option<String>,
    /// Honored ONLY when `is_local == true` (bus remote spawn forbids `--trust-workspace`).
    pub trust_workspace: bool,
    /// Honored ONLY when `is_local == true` (bus remote spawn forbids `--skip-permissions`).
    pub skip_permissions: bool,
}

/// Built, validated `agent` CLI invocation ready to execute off-thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltAgentSpawnCmd {
    pub name: String,
    pub argv: Vec<String>,
    pub local_cwd: Option<PathBuf>,
    pub is_local: bool,
    pub host_label: String,
}

/// Validate `req` and construct exact `agent` CLI arguments (without the binary path itself).
///
/// Enforces:
/// - `name`, `host`, `selection` (`--pick` never combined with `--backend`/`--model`/`--effort`).
/// - Local `cwd` must exist and canonicalize; remote `cwd` must be `~`, `~/...`, or `/...`.
/// - `--trust-workspace` is emitted ONLY for local spawns.
pub fn build_agent_spawn_cmd(req: &AgentSpawnRequest) -> Result<BuiltAgentSpawnCmd, String> {
    let name = validate_agent_name(&req.name)?;
    let mut argv = vec!["spawn".to_owned(), name.clone()];

    let host_label = if req.is_local {
        req.host
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("local")
            .to_owned()
    } else {
        let raw_host = req
            .host
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "remote agent spawn requires a target host".to_owned())?;
        let host = validate_host_name(raw_host)?;
        argv.push("--host".to_owned());
        argv.push(host.clone());
        host
    };

    match &req.selection {
        AgentModelSelection::Pick(kind) => {
            let k = validate_agent_pick(kind)?;
            argv.push("--pick".to_owned());
            argv.push(k);
        }
        AgentModelSelection::Explicit {
            backend,
            model,
            effort,
        } => {
            let b = validate_agent_backend(backend)?;
            argv.push("--backend".to_owned());
            argv.push(b);
            if let Some(m) = model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                argv.push("--model".to_owned());
                argv.push(validate_agent_model(m)?);
            }
            if let Some(e) = effort.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                argv.push("--effort".to_owned());
                argv.push(validate_agent_effort(e)?);
            }
        }
    }

    let local_cwd =
        if let Some(raw_cwd) = req.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if req.is_local {
                let dir = validate_local_cwd(raw_cwd)?;
                argv.push("--cwd".to_owned());
                argv.push(dir.display().to_string());
                Some(dir)
            } else {
                let remote_dir = validate_remote_cwd(raw_cwd)?;
                argv.push("--cwd".to_owned());
                argv.push(remote_dir);
                None
            }
        } else {
            None
        };

    if req.is_local && req.trust_workspace {
        argv.push("--trust-workspace".to_owned());
    }
    if req.is_local && req.skip_permissions {
        argv.push("--skip-permissions".to_owned());
    }

    Ok(BuiltAgentSpawnCmd {
        name,
        argv,
        local_cwd,
        is_local: req.is_local,
        host_label,
    })
}

/// Sanitize a folder basename or prefix into a valid lowercase `[a-z0-9-]` stem and append the
/// first non-colliding numeric suffix (`<stem>-1`, `<stem>-2`, ...).
#[must_use]
pub fn suggest_unique_agent_name(preferred_stem: Option<&str>, taken_names: &[String]) -> String {
    let mut stem = String::new();
    if let Some(raw) = preferred_stem {
        for ch in raw.chars() {
            let c = ch.to_ascii_lowercase();
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                stem.push(c);
            } else if (c == '-' || c == '_' || c == ' ') && !stem.is_empty() && !stem.ends_with('-')
            {
                stem.push('-');
            }
            if stem.len() >= 24 {
                break;
            }
        }
    }
    while stem.ends_with('-') {
        stem.pop();
    }
    if stem.is_empty() {
        stem = "agent".to_owned();
    }
    let mut taken: HashSet<String> = HashSet::with_capacity(taken_names.len() * 2);
    for raw in taken_names {
        let trimmed = raw.trim().to_ascii_lowercase();
        if !trimmed.is_empty() {
            if let Some(stripped) = trimmed.strip_prefix("agent-") {
                if !stripped.is_empty() {
                    taken.insert(stripped.to_owned());
                }
            }
            taken.insert(trimmed);
        }
    }
    for idx in 1..=999usize {
        let candidate = format!("{stem}-{idx}");
        if !taken.contains(&candidate) {
            return candidate;
        }
    }
    format!("{stem}-{}", std::process::id() % 10_000)
}

/// Format an absolute path compactly using `~` when inside `home_dir`.
#[must_use]
pub fn abbreviate_home_path(path: &Path, home_dir: Option<&Path>) -> String {
    if let Some(home) = home_dir {
        if path == home {
            return "~".to_owned();
        }
        if let Ok(rel) = path.strip_prefix(home) {
            if !rel.as_os_str().is_empty() {
                return format!("~/{}", rel.display());
            }
        }
    }
    path.display().to_string()
}

/// Build up to 6 quick local CWD chips: open terminal CWDs first, then top-level git repos in
/// `~/dev`, deduplicated and `~`-abbreviated.
#[must_use]
pub fn discover_local_repo_chips(open_cwds: &[String], home_dir: Option<&Path>) -> Vec<String> {
    const MAX_CHIPS: usize = 6;
    let mut seen: HashSet<String> = HashSet::new();
    let mut chips: Vec<String> = Vec::new();

    let mut push_path = |raw: &Path| -> bool {
        if chips.len() >= MAX_CHIPS {
            return false;
        }
        if !raw.is_dir() {
            return true;
        }
        let label = abbreviate_home_path(raw, home_dir);
        if seen.insert(label.clone()) {
            chips.push(label);
        }
        chips.len() < MAX_CHIPS
    };

    for cwd in open_cwds {
        let trimmed = cwd.trim();
        if trimmed.is_empty() {
            continue;
        }
        let path = expand_tilde_path(trimmed);
        if !push_path(&path) {
            break;
        }
    }

    if let Some(home) = home_dir {
        let dev_dir = home.join("dev");
        if let Ok(read_dir) = std::fs::read_dir(&dev_dir) {
            let mut repos: Vec<PathBuf> = read_dir
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.is_dir() && p.join(".git").exists())
                .collect();
            repos.sort();
            for repo in repos {
                if !push_path(&repo) {
                    break;
                }
            }
        }
    }

    chips
}

/// One parsed entry from `agent roster list --json`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RosterEntry {
    pub key: String,
    pub harness: String,
    pub model: String,
    pub effort: Option<String>,
    pub tasks: Vec<String>,
    pub speed: String,
    pub cost: String,
    pub enabled: bool,
    pub available: bool,
    pub unavailable: Option<String>,
}

impl RosterEntry {
    /// True when the entry is both enabled and currently available for spawning.
    #[must_use]
    pub const fn is_usable(&self) -> bool {
        self.enabled && self.available
    }
}

/// Built-in harnesses always offered in the Spawn Modal even before any roster arrives.
const BUILTIN_HARNESSES: [&str; 2] = ["claude", "agy"];

/// Parsed roster grouped by host name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RosterSnapshot {
    pub by_host: BTreeMap<String, Vec<RosterEntry>>,
}

impl RosterSnapshot {
    /// All roster entries for `host` (usable entries sorted before unavailable ones).
    #[must_use]
    pub fn entries_for_host(&self, host: &str) -> &[RosterEntry] {
        self.by_host.get(host).map_or(&[], Vec::as_slice)
    }

    /// Number of currently usable entries for `host`.
    #[must_use]
    pub fn usable_count_for_host(&self, host: &str) -> usize {
        self.entries_for_host(host)
            .iter()
            .filter(|e| e.is_usable())
            .count()
    }

    /// Build the ordered, deduplicated list of harness choices for `host`.
    ///
    /// Order:
    /// 1. Harnesses present in `host`'s roster (preserving usable-first order)
    /// 2. Harnesses present on peer hosts' rosters (so hosts with empty rosters still surface
    ///    known fleet harnesses)
    /// 3. Built-in defaults (`claude`, `agy`)
    /// 4. Any non-empty custom harnesses remembered in `recent_models`
    #[must_use]
    pub fn harnesses_for_host(
        &self,
        host: &str,
        recent_models: &BTreeMap<String, Vec<String>>,
    ) -> Vec<SpawnHarnessChoice> {
        let mut ordered: Vec<String> = Vec::new();
        let mut seen_lower: HashSet<String> = HashSet::new();
        let mut push_harness = |raw: &str| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return;
            }
            let lower = trimmed.to_ascii_lowercase();
            if seen_lower.insert(lower) {
                ordered.push(trimmed.to_owned());
            }
        };

        let host_entries = self.entries_for_host(host);
        for e in host_entries {
            push_harness(&e.harness);
        }
        for (peer_host, entries) in &self.by_host {
            if peer_host == host {
                continue;
            }
            for e in entries {
                push_harness(&e.harness);
            }
        }
        for builtin in BUILTIN_HARNESSES {
            push_harness(builtin);
        }
        for harness in recent_models.keys() {
            push_harness(harness);
        }

        ordered
            .into_iter()
            .map(|backend| {
                let mut has_host_entry = false;
                let mut host_any_usable = false;
                for e in host_entries {
                    if e.harness.eq_ignore_ascii_case(&backend) {
                        has_host_entry = true;
                        if e.is_usable() {
                            host_any_usable = true;
                        }
                    }
                }
                let models = self.models_for_harness(host, &backend, recent_models);
                let model_count = models.iter().filter(|m| !m.model.is_empty()).count();
                SpawnHarnessChoice {
                    label: backend.clone(),
                    backend,
                    model_count,
                    available: if has_host_entry {
                        host_any_usable
                    } else {
                        true
                    },
                }
            })
            .collect()
    }

    /// Build the deduplicated model chips for `(host, harness)`:
    /// 1. Leading `"default"` chip (`model == ""`)
    /// 2. Deduplicated models for `harness` from `host`'s roster (collapsing multi-effort entries
    ///    such as `gemini-4-neon@high` + `@xhigh` into one chip, keeping `available = any(usable)`
    ///    and `default_effort = first usable entry's effort` or first entry's effort)
    /// 3. If `host` has no roster entries for `harness`, falls back to deduplicated models seen for
    ///    `harness` on peer hosts
    /// 4. Remembered custom/recent models for `harness` from `recent_models` not already listed
    #[must_use]
    pub fn models_for_harness(
        &self,
        host: &str,
        harness: &str,
        recent_models: &BTreeMap<String, Vec<String>>,
    ) -> Vec<SpawnModelChoice> {
        let mut out = vec![SpawnModelChoice {
            model: String::new(),
            label: "default".to_owned(),
            default_effort: None,
            available: true,
            is_recent: false,
        }];
        let harness = harness.trim();
        if harness.is_empty() {
            return out;
        }

        struct ModelAgg {
            model: String,
            available: bool,
            usable_effort: Option<String>,
            first_effort: Option<String>,
        }

        let mut aggs: Vec<ModelAgg> = Vec::new();
        let push_entry = |aggs: &mut Vec<ModelAgg>, e: &RosterEntry| {
            if !e.harness.eq_ignore_ascii_case(harness) {
                return;
            }
            let m = e.model.trim();
            if m.is_empty() {
                return;
            }
            let usable = e.is_usable();
            let eff = e
                .effort
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if let Some(existing) = aggs.iter_mut().find(|a| a.model.eq_ignore_ascii_case(m)) {
                existing.available |= usable;
                if usable && existing.usable_effort.is_none() && eff.is_some() {
                    existing.usable_effort = eff;
                } else if existing.first_effort.is_none() && eff.is_some() {
                    existing.first_effort = eff;
                }
            } else {
                aggs.push(ModelAgg {
                    model: m.to_owned(),
                    available: usable,
                    usable_effort: if usable { eff.clone() } else { None },
                    first_effort: eff,
                });
            }
        };

        for e in self.entries_for_host(host) {
            push_entry(&mut aggs, e);
        }
        if aggs.is_empty() {
            for (peer_host, entries) in &self.by_host {
                if peer_host == host {
                    continue;
                }
                for e in entries {
                    push_entry(&mut aggs, e);
                }
            }
        }

        // Keep usable models ahead of unavailable ones while preserving relative roster order.
        aggs.sort_by_key(|a| !a.available);
        for agg in aggs {
            out.push(SpawnModelChoice {
                label: agg.model.clone(),
                model: agg.model,
                default_effort: agg.usable_effort.or(agg.first_effort),
                available: agg.available,
                is_recent: false,
            });
        }

        for (recent_harness, recent_list) in recent_models {
            if !recent_harness.eq_ignore_ascii_case(harness) {
                continue;
            }
            for raw_model in recent_list {
                let m = raw_model.trim();
                if m.is_empty() {
                    continue;
                }
                if !out[1..].iter().any(|c| c.model.eq_ignore_ascii_case(m)) {
                    out.push(SpawnModelChoice {
                        label: m.to_owned(),
                        model: m.to_owned(),
                        default_effort: None,
                        available: true,
                        is_recent: true,
                    });
                }
            }
        }

        out
    }
}

#[derive(Deserialize)]
struct RawRosterDoc {
    #[serde(default)]
    hosts: Vec<RawRosterHost>,
}

#[derive(Deserialize)]
struct RawRosterHost {
    host: String,
    #[serde(default)]
    entries: Vec<RawRosterEntry>,
}

#[derive(Deserialize)]
struct RawRosterEntry {
    #[serde(default)]
    key: String,
    #[serde(default)]
    harness: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    tasks: Vec<String>,
    #[serde(default)]
    speed: String,
    #[serde(default)]
    cost: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default = "default_true")]
    available: bool,
    #[serde(default)]
    unavailable: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Parse `agent roster list --json` output into a [`RosterSnapshot`].
pub fn parse_roster_json(raw: &str) -> Result<RosterSnapshot, String> {
    let doc: RawRosterDoc =
        serde_json::from_str(raw).map_err(|e| format!("failed parsing roster JSON: {e}"))?;
    let mut by_host = BTreeMap::new();
    for h in doc.hosts {
        let host = h.host.trim();
        if host.is_empty() {
            continue;
        }
        let mut entries: Vec<RosterEntry> = h
            .entries
            .into_iter()
            .filter(|e| !e.harness.trim().is_empty())
            .map(|e| RosterEntry {
                key: e.key.trim().to_owned(),
                harness: e.harness.trim().to_owned(),
                model: e.model.trim().to_owned(),
                effort: e
                    .effort
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                tasks: e.tasks,
                speed: e.speed.trim().to_owned(),
                cost: e.cost.trim().to_owned(),
                enabled: e.enabled,
                available: e.available,
                unavailable: e
                    .unavailable
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            })
            .collect();
        // Keep usable entries first while preserving relative roster order within each group.
        entries.sort_by_key(|e| !e.is_usable());
        by_host.insert(host.to_owned(), entries);
    }
    Ok(RosterSnapshot { by_host })
}

/// Async events delivered from background roster fetches and `agent spawn` workers back to
/// `StageApp::tick_and_schedule`.
#[derive(Debug)]
pub enum FleetSpawnEvent {
    RosterLoaded(Result<RosterSnapshot, String>),
    AgentFinished {
        surface_id: Option<SurfaceId>,
        target: Option<Target>,
        term_id: String,
        name: String,
        host_label: String,
        /// `Ok(summary)` on exit 0; `Err(concise_reason)` on failure.
        result: Result<String, String>,
        /// True even on non-zero exit when the CLI left a live session waiting for sign-in so
        /// Stage should still attach the pane for interactive login.
        attachable_session: bool,
    },
}

/// Drain one child stdio pipe concurrently so large outputs (>16 KiB macOS / >64 KiB Linux pipe
/// buffers) never deadlock `try_wait`, while capping retained memory cleanly.
fn spawn_pipe_drainer<R: std::io::Read + Send + 'static>(
    pipe: Option<R>,
) -> Option<std::thread::JoinHandle<Vec<u8>>> {
    const MAX_CAPTURED_BYTES: usize = 4 * 1024 * 1024;
    let mut reader = pipe?;
    std::thread::Builder::new()
        .name("stage-fleet-pipe".to_owned())
        .spawn(move || {
            let mut out = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if out.len() < MAX_CAPTURED_BYTES {
                            let take = (MAX_CAPTURED_BYTES - out.len()).min(n);
                            out.extend_from_slice(&chunk[..take]);
                        }
                    }
                }
            }
            out
        })
        .ok()
}

/// Wait for a spawned child process with a hard deadline, draining stdout/stderr concurrently so
/// large outputs (such as `agent roster list --json`) never block on OS pipe buffers.
fn wait_child_with_timeout(
    mut child: std::process::Child,
    timeout: Duration,
) -> Result<std::process::Output, String> {
    let stdout_rx = spawn_pipe_drainer(child.stdout.take());
    let stderr_rx = spawn_pipe_drainer(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!("timed out after {}s", timeout.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!("process wait failed: {e}"));
            }
        }
    };
    let stdout = stdout_rx.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = stderr_rx.and_then(|h| h.join().ok()).unwrap_or_default();
    status.map(|status| std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// Extract a concise single-line summary from command stdout/stderr.
fn concise_cli_output(stdout: &[u8], stderr: &[u8]) -> String {
    let pick = |bytes: &[u8]| {
        String::from_utf8_lossy(bytes)
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(|l| l.chars().take(160).collect::<String>())
    };
    pick(stderr).or_else(|| pick(stdout)).unwrap_or_default()
}

/// Stage-owned coordinator for background roster fetches and `agent spawn` worker threads.
pub struct FleetSpawnManager {
    tx: mpsc::Sender<FleetSpawnEvent>,
    rx: mpsc::Receiver<FleetSpawnEvent>,
    roster: RosterSnapshot,
    roster_loaded_once: bool,
    roster_loading: bool,
    roster_error: Option<String>,
}

impl FleetSpawnManager {
    #[must_use]
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            roster: RosterSnapshot::default(),
            roster_loaded_once: false,
            roster_loading: false,
            roster_error: None,
        }
    }

    #[must_use]
    pub fn roster(&self) -> &RosterSnapshot {
        &self.roster
    }

    #[must_use]
    pub const fn roster_loading(&self) -> bool {
        self.roster_loading
    }

    #[must_use]
    pub fn roster_error(&self) -> Option<&str> {
        self.roster_error.as_deref()
    }

    #[cfg(test)]
    pub fn set_roster_for_test(&mut self, snapshot: RosterSnapshot) {
        self.roster = snapshot;
        self.roster_loaded_once = true;
        self.roster_loading = false;
        self.roster_error = None;
    }

    /// Trigger a background `agent roster list --json` fetch if one has not loaded yet.
    pub fn ensure_roster_loaded(&mut self, fleet_enabled: bool, wake: Arc<dyn Fn() + Send + Sync>) {
        if !self.roster_loaded_once && !self.roster_loading {
            self.refresh_roster(fleet_enabled, wake);
        }
    }

    /// Trigger a fresh non-blocking `agent roster list --json` fetch.
    pub fn refresh_roster(&mut self, fleet_enabled: bool, wake: Arc<dyn Fn() + Send + Sync>) {
        if self.roster_loading {
            return;
        }
        if !fleet_enabled || fleet_disabled_by_env() {
            self.roster_loading = false;
            self.roster_error = Some("Fleet disabled".to_owned());
            return;
        }
        let agent_bin = fleet_client::find_agent_binary();
        if !is_executable_agent_binary(&agent_bin) {
            self.roster_loading = false;
            self.roster_error = Some("agent binary unavailable".to_owned());
            return;
        }
        self.roster_loading = true;
        self.roster_error = None;
        let tx = self.tx.clone();
        let spawn_res = std::thread::Builder::new()
            .name("stage-fleet-roster".to_owned())
            .spawn(move || {
                let outcome = (|| -> Result<RosterSnapshot, String> {
                    let mut cmd = Command::new(&agent_bin);
                    cmd.args(["roster", "list", "--json"])
                        .env_remove("AGENT_NAME")
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped());
                    let child = cmd
                        .spawn()
                        .map_err(|e| format!("failed to launch agent roster: {e}"))?;
                    let out = wait_child_with_timeout(child, ROSTER_FETCH_TIMEOUT)?;
                    if !out.status.success() {
                        let msg = concise_cli_output(&out.stdout, &out.stderr);
                        return Err(if msg.is_empty() {
                            format!("agent roster exited with {}", out.status)
                        } else {
                            msg
                        });
                    }
                    let text = String::from_utf8_lossy(&out.stdout);
                    parse_roster_json(&text)
                })();
                let _ = tx.send(FleetSpawnEvent::RosterLoaded(outcome));
                wake();
            });
        if let Err(err) = spawn_res {
            self.roster_loading = false;
            self.roster_error = Some(format!("roster thread failed: {err}"));
        }
    }

    /// Run a validated [`BuiltAgentSpawnCmd`] on a detached worker thread with `AGENT_NAME`
    /// removed, posting [`FleetSpawnEvent::AgentFinished`] and invoking `wake` on completion.
    pub fn launch_agent_spawn(
        &self,
        fleet_enabled: bool,
        built: BuiltAgentSpawnCmd,
        surface_id: Option<SurfaceId>,
        target: Option<Target>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<(), String> {
        if !fleet_enabled || fleet_disabled_by_env() {
            return Err(format!("fleet disabled: skipped spawn '{}'", built.name));
        }
        let agent_bin = fleet_client::find_agent_binary();
        if !is_executable_agent_binary(&agent_bin) {
            return Err(format!(
                "agent binary unavailable: skipped spawn '{}'",
                built.name
            ));
        }
        let Some(guard) = InFlightAgentSpawnGuard::try_acquire() else {
            return Err(format!(
                "too many agent spawns in flight (cap {MAX_IN_FLIGHT_AGENT_SPAWNS}): skipped '{}'",
                built.name
            ));
        };
        let tx = self.tx.clone();
        let term_id = format!("agent-{}", built.name);
        std::thread::Builder::new()
            .name("stage-fleet-spawn-agent".to_owned())
            .spawn(move || {
                let _guard = guard;
                let mut cmd = Command::new(&agent_bin);
                cmd.args(&built.argv)
                    .env_remove("AGENT_NAME")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                if let Some(dir) = &built.local_cwd {
                    cmd.current_dir(dir);
                }
                let (result, attachable_session) = match cmd.spawn() {
                    Ok(child) => match wait_child_with_timeout(child, AGENT_SPAWN_TIMEOUT) {
                        Ok(out) if out.status.success() => {
                            let summary = concise_cli_output(&out.stdout, &out.stderr);
                            (Ok(summary), true)
                        }
                        Ok(out) => {
                            let combined = format!(
                                "{}\n{}",
                                String::from_utf8_lossy(&out.stdout),
                                String::from_utf8_lossy(&out.stderr)
                            );
                            let attachable = combined.contains("Select login method")
                                || combined.contains("sign-in")
                                || combined.contains("agent attach");
                            let concise = concise_cli_output(&out.stdout, &out.stderr);
                            let msg = if concise.is_empty() {
                                format!("agent spawn exited with {}", out.status)
                            } else {
                                concise
                            };
                            (Err(msg), attachable)
                        }
                        Err(err) => (Err(err), false),
                    },
                    Err(err) => (Err(format!("failed to launch agent binary: {err}")), false),
                };
                let _ = tx.send(FleetSpawnEvent::AgentFinished {
                    surface_id,
                    target,
                    term_id,
                    name: built.name,
                    host_label: built.host_label,
                    result,
                    attachable_session,
                });
                wake();
            })
            .map(|_| ())
            .map_err(|err| format!("failed spawning worker thread: {err}"))
    }

    /// Drain all completed background roster & agent-spawn events.
    pub fn drain_events(&mut self) -> Vec<FleetSpawnEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            if let FleetSpawnEvent::RosterLoaded(ref res) = ev {
                self.roster_loading = false;
                self.roster_loaded_once = true;
                match res {
                    Ok(snap) => {
                        self.roster = snap.clone();
                        self.roster_error = None;
                    }
                    Err(err) => {
                        self.roster_error = Some(err.clone());
                    }
                }
            }
            out.push(ev);
        }
        out
    }
}

impl Default for FleetSpawnManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_agent_roster_json_and_sorts_usable_first() {
        let raw = r#"{
          "hosts": [
            {
              "host": "workstation",
              "entries": [
                {
                  "key": "agy/old-model@high",
                  "harness": "agy",
                  "model": "old-model",
                  "effort": "high",
                  "tasks": ["feature"],
                  "speed": "fast",
                  "cost": "low",
                  "enabled": false,
                  "available": false,
                  "unavailable": "disabled"
                },
                {
                  "key": "claude/opus@xhigh",
                  "harness": "claude",
                  "model": "opus",
                  "effort": "xhigh",
                  "tasks": ["feature", "review"],
                  "speed": "medium",
                  "cost": "high",
                  "enabled": true,
                  "available": true
                }
              ]
            },
            {
              "host": "laptop",
              "entries": []
            }
          ]
        }"#;
        let snap = parse_roster_json(raw).expect("parse roster JSON");
        let ws = snap.entries_for_host("workstation");
        assert_eq!(ws.len(), 2);
        assert!(ws[0].is_usable());
        assert_eq!(ws[0].harness, "claude");
        assert_eq!(ws[0].effort.as_deref(), Some("xhigh"));
        assert!(!ws[1].is_usable());
        assert_eq!(snap.usable_count_for_host("workstation"), 1);
        assert_eq!(snap.usable_count_for_host("laptop"), 0);
    }

    #[test]
    fn roster_projection_deduplicates_efforts_falls_back_to_peers_and_appends_recents() {
        let raw = r#"{
          "hosts": [
            {
              "host": "workstation",
              "entries": [
                {"key":"agy/gemini-4-carbon@high","harness":"agy","model":"gemini-4-carbon","effort":"high","enabled":false,"available":false,"unavailable":"disabled"},
                {"key":"agy/gemini-4-neon@high","harness":"agy","model":"gemini-4-neon","effort":"high","enabled":true,"available":true},
                {"key":"agy/gemini-4-neon@xhigh","harness":"agy","model":"gemini-4-neon","effort":"xhigh","enabled":true,"available":true},
                {"key":"claude/claude-opus-5-5","harness":"claude","model":"claude-opus-5-5","enabled":true,"available":true},
                {"key":"claude/claude-sonnet-5-5","harness":"claude","model":"claude-sonnet-5-5","enabled":true,"available":true}
              ]
            },
            {
              "host": "laptop",
              "entries": []
            }
          ]
        }"#;
        let snap = parse_roster_json(raw).expect("parse roster");
        let mut recents = BTreeMap::new();
        recents.insert(
            "agy".to_owned(),
            vec!["gemini-4-helium".to_owned(), "gemini-4-neon".to_owned()],
        );
        recents.insert("codex".to_owned(), vec!["gpt-5.4".to_owned()]);

        // Local host surfaces roster harnesses + recent custom harness `codex`.
        let harnesses = snap.harnesses_for_host("workstation", &recents);
        let names: Vec<&str> = harnesses.iter().map(|h| h.backend.as_str()).collect();
        assert_eq!(names, vec!["agy", "claude", "codex"]);
        assert_eq!(harnesses[0].model_count, 3); // neon, carbon, helium (deduped!)
        assert!(harnesses[0].available);
        assert_eq!(harnesses[1].model_count, 2);
        assert_eq!(harnesses[2].model_count, 1);

        // `agy` collapses `@high` + `@xhigh` into ONE `gemini-4-neon` chip with default_effort="high",
        // preserves disabled `gemini-4-carbon` as clickable (`available: false`), and appends recent
        // `gemini-4-helium` without duplicating `gemini-4-neon`.
        let agy_models = snap.models_for_harness("workstation", "agy", &recents);
        let model_ids: Vec<&str> = agy_models.iter().map(|m| m.model.as_str()).collect();
        assert_eq!(
            model_ids,
            vec!["", "gemini-4-neon", "gemini-4-carbon", "gemini-4-helium"]
        );
        assert_eq!(agy_models[0].label, "default");
        assert_eq!(agy_models[1].default_effort.as_deref(), Some("high"));
        assert!(agy_models[1].available);
        assert!(!agy_models[1].is_recent);
        assert!(!agy_models[2].available);
        assert_eq!(agy_models[2].default_effort.as_deref(), Some("high"));
        assert!(agy_models[3].is_recent);
        assert!(agy_models[3].available);

        // Empty-roster peer `laptop` falls back to workstation's models + recents!
        let laptop_harnesses = snap.harnesses_for_host("laptop", &recents);
        assert!(laptop_harnesses.iter().any(|h| h.backend == "claude"));
        assert!(laptop_harnesses.iter().any(|h| h.backend == "agy"));
        assert!(laptop_harnesses.iter().any(|h| h.backend == "codex"));
        let laptop_claude = snap.models_for_harness("laptop", "claude", &recents);
        let laptop_claude_ids: Vec<&str> = laptop_claude.iter().map(|m| m.model.as_str()).collect();
        assert_eq!(
            laptop_claude_ids,
            vec!["", "claude-opus-5-5", "claude-sonnet-5-5"]
        );
    }

    #[test]
    fn builds_local_and_remote_agent_spawn_argv_with_trust_and_cwd_rules() {
        let dir = std::env::temp_dir();
        let local_req = AgentSpawnRequest {
            name: "builder-1".into(),
            host: Some("workstation".into()),
            is_local: true,
            selection: AgentModelSelection::Explicit {
                backend: "claude".into(),
                model: Some("opus".into()),
                effort: Some("high".into()),
            },
            cwd: Some(dir.display().to_string()),
            trust_workspace: true,
            skip_permissions: true,
        };
        let built = build_agent_spawn_cmd(&local_req).expect("local explicit");
        assert!(built.argv.contains(&"--trust-workspace".to_owned()));
        assert!(built.argv.contains(&"--skip-permissions".to_owned()));
        assert!(!built.argv.contains(&"--host".to_owned()));
        assert!(built.argv.contains(&"--backend".to_owned()));
        assert!(built.argv.contains(&"--model".to_owned()));
        assert!(built.argv.contains(&"--effort".to_owned()));
        assert!(built.local_cwd.is_some());

        // Local spawn with `skip_permissions: false` omits `--skip-permissions`.
        let mut local_safe = local_req;
        local_safe.skip_permissions = false;
        let built_safe = build_agent_spawn_cmd(&local_safe).expect("local safe");
        assert!(built_safe.argv.contains(&"--trust-workspace".to_owned()));
        assert!(!built_safe.argv.contains(&"--skip-permissions".to_owned()));

        // Remote spawn MUST omit BOTH `--trust-workspace` and `--skip-permissions` even if both
        // flags are `true`, and accept `~/...` without requiring it to exist locally!
        let remote_req = AgentSpawnRequest {
            name: "mac-worker".into(),
            host: Some("laptop".into()),
            is_local: false,
            selection: AgentModelSelection::Pick("feature".into()),
            cwd: Some("~/projects/app".into()),
            trust_workspace: true,
            skip_permissions: true,
        };
        let remote = build_agent_spawn_cmd(&remote_req).expect("remote pick");
        assert!(
            !remote.argv.contains(&"--trust-workspace".to_owned()),
            "remote spawn must never emit --trust-workspace: {:?}",
            remote.argv
        );
        assert!(
            !remote.argv.contains(&"--skip-permissions".to_owned()),
            "remote spawn must never emit --skip-permissions: {:?}",
            remote.argv
        );
        assert!(remote.argv.windows(2).any(|w| w == ["--host", "laptop"]));
        assert!(remote.argv.windows(2).any(|w| w == ["--pick", "feature"]));
        assert!(!remote.argv.contains(&"--backend".to_owned()));
        assert!(!remote.argv.contains(&"--model".to_owned()));
        assert!(remote
            .argv
            .windows(2)
            .any(|w| w == ["--cwd", "~/projects/app"]));
        assert!(remote.local_cwd.is_none());

        // Remote `~user` and relative paths are refused cleanly.
        assert!(validate_remote_cwd("~other/repo").is_err());
        assert!(validate_remote_cwd("relative/dir").is_err());
        assert!(validate_remote_cwd("~/../etc").is_err());
        assert_eq!(validate_remote_cwd("~").unwrap(), "~");
        assert_eq!(validate_remote_cwd("/srv/app").unwrap(), "/srv/app");

        // Remote shell (`g3d-termd`) treats blank / `"~"` as remote `$HOME` (`None`), accepts
        // absolute `/...` paths, and rejects `~/...`, `~user`, relative paths, and `..` traversal.
        assert_eq!(validate_remote_shell_cwd("").unwrap(), None);
        assert_eq!(validate_remote_shell_cwd("   ").unwrap(), None);
        assert_eq!(validate_remote_shell_cwd("~").unwrap(), None);
        assert_eq!(validate_remote_shell_cwd(" ~ ").unwrap(), None);
        assert_eq!(
            validate_remote_shell_cwd("/srv/work").unwrap().as_deref(),
            Some("/srv/work")
        );
        assert_eq!(
            validate_remote_shell_cwd(" /opt/dev ").unwrap().as_deref(),
            Some("/opt/dev")
        );
        let tilde_sub_err = validate_remote_shell_cwd("~/projects").unwrap_err();
        assert!(
            tilde_sub_err.contains("Remote shell cwd must be empty (home) or an absolute /path"),
            "unexpected error: {tilde_sub_err}"
        );
        assert!(validate_remote_shell_cwd("~other/repo").is_err());
        assert!(validate_remote_shell_cwd("relative/dir").is_err());
        assert!(validate_remote_shell_cwd("/srv/../etc").is_err());
        assert!(validate_remote_shell_cwd("/srv/\0bad").is_err());
    }

    #[test]
    fn suggests_non_colliding_agent_names() {
        let taken = vec![
            "glyph-1".to_owned(),
            "agent-glyph-2".to_owned(),
            "agent-1".to_owned(),
        ];
        assert_eq!(
            suggest_unique_agent_name(Some("glyph_3d"), &taken),
            "glyph-3d-1"
        );
        assert_eq!(suggest_unique_agent_name(Some("glyph"), &taken), "glyph-3");
        assert_eq!(suggest_unique_agent_name(None, &taken), "agent-2");
    }

    #[test]
    fn fleet_disabled_gracefully_skips_roster_and_spawn() {
        let mut mgr = FleetSpawnManager::new();
        mgr.refresh_roster(false, Arc::new(|| {}));
        assert!(!mgr.roster_loading());
        assert_eq!(mgr.roster_error(), Some("Fleet disabled"));

        let built = build_agent_spawn_cmd(&AgentSpawnRequest {
            name: "offline-test".into(),
            host: None,
            is_local: true,
            selection: AgentModelSelection::Pick("edit".into()),
            cwd: None,
            trust_workspace: true,
            skip_permissions: false,
        })
        .unwrap();
        let err = mgr
            .launch_agent_spawn(false, built, None, None, Arc::new(|| {}))
            .expect_err("fleet disabled must refuse spawn");
        assert!(err.contains("fleet disabled"));
    }

    #[cfg(unix)]
    #[test]
    fn wait_child_with_timeout_drains_large_stdout_without_pipe_deadlock() {
        // Emit 256 KiB of stdout (> 16 KiB macOS pipe buffer and > 64 KiB Linux pipe buffer).
        let child = Command::new("sh")
            .args([
                "-c",
                "dd if=/dev/zero bs=1024 count=256 2>/dev/null | tr '\\0' 'A'",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sh");
        let out = wait_child_with_timeout(child, Duration::from_secs(5))
            .expect("256 KiB stdout must drain concurrently without timing out");
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), 256 * 1024);
    }
}
