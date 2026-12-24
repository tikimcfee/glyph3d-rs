//! Bus-native Fleet Spawn & Roster projection for Stage.
//!
//! Shared by the native Spawn Modal (`spawn_modal.rs`), Command Palette, sidebar `+Agent` /
//! empty-viewport `+ Agent` entry points, and sandboxed live guest `LiveEffect::SpawnAgent`
//! syscalls. Consumes live `Slice::Roster` data directly from [`crate::fleet_bridge::FleetBridge`]
//! and builds validated [`fleet_client::SpawnRequest`] payloads for `control.sock` `OP_SPAWN`
//! with zero subprocesses, zero background threads, and zero sleep loops.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use agent_manager_core::View;
use fleet_client::{
    build_spawn_request, resolve_auto_pick, RosterView, SpawnRequest, SpawnRequestDraft,
};
use glyph_ui::{SpawnHarnessChoice, SpawnModelChoice};
use glyph_wm::SurfaceId;
use term_session::Target;

use crate::palette::expand_tilde_path;

/// Valid `--pick` task kinds offered in Stage's Auto mode.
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

/// Valid `--effort` values supported by `OP_SPAWN`.
const ALLOWED_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// Built-in harnesses always offered in the Spawn Modal even before any roster arrives.
const BUILTIN_HARNESSES: [&str; 2] = ["claude", "agy"];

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

/// Validate a model identifier passed to `OP_SPAWN`.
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

/// Validate an effort level passed to `OP_SPAWN`.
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

/// Validate a task kind passed to Auto pick.
pub fn validate_agent_pick(raw: &str) -> Result<String, String> {
    let k = raw.trim().to_ascii_lowercase();
    if ALLOWED_PICK_KINDS.contains(&k.as_str()) {
        Ok(k)
    } else {
        Err(format!("invalid pick task kind {raw:?}"))
    }
}

/// Validate a fleet host name for remote `OP_SPAWN`.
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

/// Validate a remote working directory for `OP_SPAWN` (`~`, `~/...`, or `/...`; rejects `~user`
/// and control chars).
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
/// Unlike `OP_SPAWN`, `g3d-termd` requires either `None` (remote `$HOME`) or an actual absolute
/// `/...` path — it does not expand `~` or `~/...`. Empty strings and bare `"~"` normalize to
/// `Ok(None)`.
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

/// Validate [`glyph_live_api::LiveEffect::SpawnAgent`] inputs strictly before any RPC is built.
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

/// Model / backend selection for an `OP_SPAWN` request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentModelSelection {
    /// Resolve `(harness, model, effort)` from the target host's live `Slice::Roster` via
    /// [`fleet_client::resolve_auto_pick`].
    Pick(String),
    /// Explicit harness, optional model, and optional effort.
    Explicit {
        backend: String,
        model: Option<String>,
        effort: Option<String>,
    },
}

/// Pending user/guest request to spawn an agent over `control.sock` `OP_SPAWN`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSpawnRequest {
    pub name: String,
    /// Target host name (`None` or `is_local == true` means local host).
    pub host: Option<String>,
    pub is_local: bool,
    pub selection: AgentModelSelection,
    pub cwd: Option<String>,
    /// Honored ONLY when `is_local == true` (remote bus `OP_SPAWN` forbids `trust_workspace`).
    pub trust_workspace: bool,
    /// Honored ONLY when `is_local == true` (remote bus `OP_SPAWN` forbids `skip_permissions`).
    pub skip_permissions: bool,
}

/// Validated `OP_SPAWN` request ready to send via [`crate::fleet_bridge::FleetBridge::spawn_agent`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedAgentSpawn {
    pub request: SpawnRequest,
    pub is_local: bool,
    pub host_label: String,
}

/// In-flight `OP_SPAWN` RPC tracked in `StageApp` until its [`fleet_client::Reply`] arrives.
#[derive(Clone, Debug)]
pub struct PendingAgentSpawn {
    pub surface_id: Option<SurfaceId>,
    pub target: Option<Target>,
    pub term_id: String,
    pub name: String,
    pub host_label: String,
    /// True when initiated by a sandboxed live guest (`LiveEffect::SpawnAgent`), counted
    /// separately from interactive user spawns for the guest in-flight cap.
    pub is_live_guest: bool,
}

/// Validate `req` and construct a bus-native [`PreparedAgentSpawn`] (`OP_SPAWN`).
///
/// Enforces:
/// - `name`, `host`, and `selection` (`Pick` resolves through `agent_manager_core::spawn::resolve_auto_pick`).
/// - Local `cwd` must exist and canonicalize; remote `cwd` must be `~`, `~/...`, or `/...`.
/// - `trust_workspace` and `skip_permissions` are emitted ONLY for local spawns.
/// - Final payload passes canonical `agent_wire::validate_spawn`.
pub fn build_spawn_request_for_stage(
    req: &AgentSpawnRequest,
    roster: &RosterSnapshot,
) -> Result<PreparedAgentSpawn, String> {
    let name = validate_agent_name(&req.name)?;

    let (wire_host, host_label) = if req.is_local {
        let label = req
            .host
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("local")
            .to_owned();
        (None, label)
    } else {
        let raw_host = req
            .host
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "remote agent spawn requires a target host".to_owned())?;
        let host = validate_host_name(raw_host)?;
        (Some(host.clone()), host)
    };

    let (backend, model, effort) = match &req.selection {
        AgentModelSelection::Pick(kind) => {
            let k = validate_agent_pick(kind)?;
            let (h, m, e) = roster.resolve_auto_pick(&host_label, &k).ok_or_else(|| {
                format!(
                    "no roster available for host '{host_label}' yet — pick an explicit harness or refresh roster"
                )
            })?;
            let b = validate_agent_backend(&h)?;
            let m = (!m.trim().is_empty())
                .then(|| validate_agent_model(&m))
                .transpose()?;
            let e = e
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(validate_agent_effort)
                .transpose()?;
            (b, m, e)
        }
        AgentModelSelection::Explicit {
            backend,
            model,
            effort,
        } => {
            let b = validate_agent_backend(backend)?;
            let m = model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(validate_agent_model)
                .transpose()?;
            let e = effort
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(validate_agent_effort)
                .transpose()?;
            (b, m, e)
        }
    };

    let cwd = if let Some(raw_cwd) = req.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if req.is_local {
            Some(validate_local_cwd(raw_cwd)?.display().to_string())
        } else {
            Some(validate_remote_cwd(raw_cwd)?)
        }
    } else {
        None
    };

    let request = build_spawn_request(SpawnRequestDraft {
        name: &name,
        host: wire_host.as_deref(),
        backend: &backend,
        model: model.as_deref(),
        effort: effort.as_deref(),
        cwd: cwd.as_deref(),
        task_id: None,
        message: None,
        trust_workspace: req.is_local && req.trust_workspace,
        skip_permissions: req.is_local && req.skip_permissions,
    })?;

    Ok(PreparedAgentSpawn {
        request,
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

/// One projected roster entry from `Slice::Roster` (`HostView.roster`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RosterEntry {
    pub harness: String,
    pub model: String,
    pub effort: Option<String>,
    pub available: bool,
}

impl RosterEntry {
    /// True when the entry is currently available for spawning.
    #[must_use]
    pub const fn is_usable(&self) -> bool {
        self.available
    }
}

/// Live fleet roster grouped by host name, projected directly from `Slice::Roster`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RosterSnapshot {
    pub by_host: BTreeMap<String, Vec<RosterEntry>>,
    views: BTreeMap<String, RosterView>,
}

impl RosterSnapshot {
    /// Project every host's `Slice::Roster` from `view` (zero JSON parsing, zero subprocesses).
    #[must_use]
    pub fn from_view(view: &View) -> Self {
        let mut views = BTreeMap::new();
        for hv in &view.hosts {
            let host = hv.host.trim();
            if host.is_empty() {
                continue;
            }
            if let Some(roster) = hv.roster.as_ref() {
                views.insert(host.to_owned(), roster.clone());
            }
        }
        Self::from_roster_views(views)
    }

    /// Build a [`RosterSnapshot`] from explicit per-host [`RosterView`] maps.
    #[must_use]
    pub fn from_roster_views(views: BTreeMap<String, RosterView>) -> Self {
        let mut by_host = BTreeMap::new();
        for (host, rv) in &views {
            let host_key = host.trim();
            if host_key.is_empty() {
                continue;
            }
            let mut entries: Vec<RosterEntry> = rv
                .entries
                .iter()
                .filter(|e| {
                    let h = e.harness.trim();
                    !h.is_empty() && !h.eq_ignore_ascii_case("shell")
                })
                .map(|e| RosterEntry {
                    harness: e.harness.trim().to_owned(),
                    model: e.model.trim().to_owned(),
                    effort: e
                        .effort
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    available: e.available,
                })
                .collect();
            // Keep usable entries ahead of unavailable ones while preserving roster order.
            entries.sort_by_key(|e| !e.is_usable());
            by_host.insert(host_key.to_owned(), entries);
        }
        Self { by_host, views }
    }

    /// Resolve an Auto / task-kind pick `(harness, model, effort)` strictly from `host`'s own
    /// live `Slice::Roster` via [`fleet_client::resolve_auto_pick`] (never falling back to a peer
    /// host's roster).
    #[must_use]
    pub fn resolve_auto_pick(
        &self,
        host: &str,
        kind: &str,
    ) -> Option<(String, String, Option<String>)> {
        let rv = self.views.get(host)?;
        resolve_auto_pick(rv, kind)
    }

    /// Resolve a default `(harness, model, effort)` for a guest `LiveEffect::SpawnAgent` on
    /// `host`: prefers `RosterView.recommended`, falling back to `resolve_auto_pick(host, "")`.
    /// When `explicit_model` is given without a backend, prefers the harness of a matching entry
    /// on `host` before falling back to `recommended` / default harness.
    #[must_use]
    pub fn resolve_guest_default(
        &self,
        host: &str,
        explicit_model: Option<&str>,
    ) -> Option<(String, Option<String>, Option<String>)> {
        let rv = self.views.get(host)?;
        if let Some(want_model) = explicit_model.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(entry) = self
                .entries_for_host(host)
                .iter()
                .find(|e| e.model.eq_ignore_ascii_case(want_model))
            {
                return Some((entry.harness.clone(), Some(want_model.to_owned()), None));
            }
            if let Some(rec) = rv.recommended.as_ref().filter(|r| {
                !r.harness.trim().is_empty() && !r.harness.eq_ignore_ascii_case("shell")
            }) {
                return Some((rec.harness.clone(), Some(want_model.to_owned()), None));
            }
            let (h, _, _) = resolve_auto_pick(rv, "")?;
            return Some((h, Some(want_model.to_owned()), None));
        }
        if let Some(rec) = rv
            .recommended
            .as_ref()
            .filter(|r| !r.harness.trim().is_empty() && !r.harness.eq_ignore_ascii_case("shell"))
        {
            return Some((rec.harness.clone(), rec.model.clone(), rec.effort.clone()));
        }
        let (h, m, e) = resolve_auto_pick(rv, "")?;
        let model = (!m.trim().is_empty()).then_some(m);
        Some((h, model, e))
    }

    /// All projected entries for `host` (usable entries sorted before unavailable ones).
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
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("shell") {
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
        if let Some(rv) = self.views.get(host) {
            for h in &rv.harnesses {
                push_harness(h);
            }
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

    /// Build the deduplicated model chips for `(host, harness)`.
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

#[cfg(test)]
mod tests {
    use fleet_client::RosterViewEntry;

    use super::*;

    fn sample_roster() -> RosterSnapshot {
        let mut views = BTreeMap::new();
        views.insert(
            "workstation".to_owned(),
            RosterView {
                harnesses: vec!["claude".into(), "agy".into(), "shell".into()],
                entries: vec![
                    RosterViewEntry {
                        key: "agy/gemini-4-carbon@high".into(),
                        harness: "agy".into(),
                        model: "gemini-4-carbon".into(),
                        effort: Some("high".into()),
                        available: false,
                        unavailable: Some("disabled".into()),
                        ..Default::default()
                    },
                    RosterViewEntry {
                        key: "agy/gemini-4-neon@high".into(),
                        harness: "agy".into(),
                        model: "gemini-4-neon".into(),
                        effort: Some("high".into()),
                        available: true,
                        tasks: vec!["feature".into()],
                        ..Default::default()
                    },
                    RosterViewEntry {
                        key: "agy/gemini-4-neon@xhigh".into(),
                        harness: "agy".into(),
                        model: "gemini-4-neon".into(),
                        effort: Some("xhigh".into()),
                        available: true,
                        ..Default::default()
                    },
                    RosterViewEntry {
                        key: "claude/claude-opus-5-5".into(),
                        harness: "claude".into(),
                        model: "claude-opus-5-5".into(),
                        effort: Some("high".into()),
                        available: true,
                        tasks: vec!["review".into()],
                        ..Default::default()
                    },
                    RosterViewEntry {
                        key: "claude/claude-sonnet-5-5".into(),
                        harness: "claude".into(),
                        model: "claude-sonnet-5-5".into(),
                        available: true,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        );
        views.insert("laptop".to_owned(), RosterView::default());
        RosterSnapshot::from_roster_views(views)
    }

    #[test]
    fn roster_projection_deduplicates_efforts_falls_back_to_peers_and_appends_recents() {
        let snap = sample_roster();
        let ws = snap.entries_for_host("workstation");
        assert_eq!(ws.len(), 5);
        assert!(ws[0].is_usable());
        assert!(!ws[4].is_usable());
        assert_eq!(snap.usable_count_for_host("workstation"), 4);
        assert_eq!(snap.usable_count_for_host("laptop"), 0);

        let mut recents = BTreeMap::new();
        recents.insert(
            "agy".to_owned(),
            vec!["gemini-4-helium".to_owned(), "gemini-4-neon".to_owned()],
        );
        recents.insert("codex".to_owned(), vec!["gpt-5.4".to_owned()]);

        let harnesses = snap.harnesses_for_host("workstation", &recents);
        let names: Vec<&str> = harnesses.iter().map(|h| h.backend.as_str()).collect();
        assert_eq!(names, vec!["agy", "claude", "codex"]);
        assert_eq!(harnesses[0].model_count, 3);
        assert!(harnesses[0].available);
        assert_eq!(harnesses[1].model_count, 2);
        assert_eq!(harnesses[2].model_count, 1);

        let agy_models = snap.models_for_harness("workstation", "agy", &recents);
        let model_ids: Vec<&str> = agy_models.iter().map(|m| m.model.as_str()).collect();
        assert_eq!(
            model_ids,
            vec!["", "gemini-4-neon", "gemini-4-carbon", "gemini-4-helium"]
        );
        assert_eq!(agy_models[1].default_effort.as_deref(), Some("high"));
        assert!(agy_models[1].available);
        assert!(!agy_models[2].available);
        assert!(agy_models[3].is_recent);

        // Empty-roster peer falls back to workstation's models + recents.
        let laptop_claude = snap.models_for_harness("laptop", "claude", &recents);
        let laptop_ids: Vec<&str> = laptop_claude.iter().map(|m| m.model.as_str()).collect();
        assert_eq!(laptop_ids, vec!["", "claude-opus-5-5", "claude-sonnet-5-5"]);
    }

    #[test]
    fn builds_local_and_remote_spawn_requests_with_auto_pick_and_local_only_security_flags() {
        let dir = std::env::temp_dir();
        let roster = sample_roster();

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
        let built = build_spawn_request_for_stage(&local_req, &roster).expect("local explicit");
        assert!(built.is_local);
        assert_eq!(built.request.name, "builder-1");
        assert_eq!(built.request.host, None);
        assert_eq!(built.request.backend, "claude");
        assert_eq!(built.request.model.as_deref(), Some("opus"));
        assert_eq!(built.request.effort.as_deref(), Some("high"));
        assert!(built.request.trust_workspace);
        assert!(built.request.skip_permissions);
        assert!(built.request.cwd.is_some());

        // Remote Auto pick resolves strictly against the target host's own roster and MUST strip
        // BOTH `trust_workspace` and `skip_permissions`!
        let mut views_with_laptop = BTreeMap::new();
        views_with_laptop.insert(
            "laptop".to_owned(),
            RosterView {
                harnesses: vec!["claude".into()],
                entries: vec![RosterViewEntry {
                    key: "claude/claude-opus-5-5@high".into(),
                    harness: "claude".into(),
                    model: "claude-opus-5-5".into(),
                    effort: Some("high".into()),
                    available: true,
                    tasks: vec!["review".into()],
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let laptop_roster = RosterSnapshot::from_roster_views(views_with_laptop);
        let remote_req = AgentSpawnRequest {
            name: "mac-worker".into(),
            host: Some("laptop".into()),
            is_local: false,
            selection: AgentModelSelection::Pick("review".into()),
            cwd: Some("~/projects/app".into()),
            trust_workspace: true,
            skip_permissions: true,
        };
        let remote = build_spawn_request_for_stage(&remote_req, &laptop_roster)
            .expect("remote pick on host with roster");
        assert!(!remote.is_local);
        assert_eq!(remote.request.host.as_deref(), Some("laptop"));
        assert_eq!(remote.request.backend, "claude");
        assert_eq!(remote.request.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(remote.request.effort.as_deref(), Some("high"));
        assert_eq!(remote.request.cwd.as_deref(), Some("~/projects/app"));
        assert!(!remote.request.trust_workspace);
        assert!(!remote.request.skip_permissions);

        // Auto pick on a host with an empty roster MUST fail cleanly instead of borrowing a peer's!
        let err = build_spawn_request_for_stage(&remote_req, &roster).expect_err(
            "empty laptop roster must refuse Auto pick rather than borrowing workstation",
        );
        assert!(
            err.contains("no roster available for host 'laptop'"),
            "{err}"
        );

        // Guest default pairs an explicit model with its matching local harness.
        assert_eq!(
            roster.resolve_guest_default("workstation", Some("gemini-4-neon")),
            Some(("agy".into(), Some("gemini-4-neon".into()), None))
        );

        // Remote cwd rules.
        assert!(validate_remote_cwd("~other/repo").is_err());
        assert!(validate_remote_cwd("relative/dir").is_err());
        assert!(validate_remote_cwd("~/../etc").is_err());
        assert_eq!(validate_remote_cwd("~").unwrap(), "~");
        assert_eq!(validate_remote_cwd("/srv/app").unwrap(), "/srv/app");

        // Remote shell cwd rules.
        assert_eq!(validate_remote_shell_cwd("").unwrap(), None);
        assert_eq!(validate_remote_shell_cwd(" ~ ").unwrap(), None);
        assert_eq!(
            validate_remote_shell_cwd("/srv/work").unwrap().as_deref(),
            Some("/srv/work")
        );
        assert!(validate_remote_shell_cwd("~/projects").is_err());
        assert!(validate_remote_shell_cwd("/srv/../etc").is_err());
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
}
