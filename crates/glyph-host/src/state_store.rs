//! Persistent Stage WM layout + `g3d-termd` session binding state store (`--stage-state`).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use glyph_wm::{WindowId, WmSnapshot, STORE_VERSION};
use serde::{Deserialize, Serialize};

/// Current on-disk schema version for [`StageStateFile`].
pub const STAGE_STATE_VERSION: u32 = 1;

/// Maximum number of saved Stage OS output windows restored on boot.
pub const MAX_RESTORED_OUTPUTS: usize = 8;

/// Default autosave debounce window after the most recent layout mutation.
pub const DEFAULT_AUTOSAVE_DEBOUNCE: Duration = Duration::from_secs(1);

/// Maximum wait before flushing dirty state during continuous layout activity.
pub const DEFAULT_AUTOSAVE_MAX_WAIT: Duration = Duration::from_secs(10);

/// Upper bound on a state JSON file read during boot (4 MiB) to guard against FIFOs/OOM.
pub const MAX_STATE_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Stale temporary sibling age threshold swept opportunistically on load.
const STALE_TMP_AGE: Duration = Duration::from_secs(300);

/// Structured error returned by [`load_stage_state_detailed`] so callers can distinguish
/// a newer unsupported schema (preserve untouched!) from malformed JSON (quarantine aside).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadStateError {
    UnsupportedVersion { found: u32, path: PathBuf },
    Corrupt { path: PathBuf, detail: String },
    Io { path: PathBuf, detail: String },
}

impl std::fmt::Display for LoadStateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedVersion { found, path } => write!(
                f,
                "unsupported stage state version {found} in {} (expected {STAGE_STATE_VERSION})",
                path.display()
            ),
            Self::Corrupt { path, detail } => {
                write!(f, "malformed stage state in {}: {detail}", path.display())
            }
            Self::Io { path, detail } => {
                write!(f, "failed reading stage state {}: {detail}", path.display())
            }
        }
    }
}

impl std::error::Error for LoadStateError {}

pub use fleet_client::{record_recent_spawn_model, sanitize_recent_spawn_models, SavedSpawnChoice};
#[cfg(test)]
use fleet_client::{MAX_RECENT_SPAWN_HARNESSES, MAX_RECENT_SPAWN_MODELS_PER_HARNESS};

/// Connected display monitor bounds in physical screen coordinates.
/// Logical monitor bounds (`x`, `y`, `width`, `height`) in logical display points.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MonitorRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Convert a physical pixel coordinate `(x, y)` to logical display points using `scale_factor`
/// (matching `winit::dpi::PhysicalPosition::to_logical::<i32>`).
#[must_use]
pub fn physical_pos_to_logical(pos: (i32, i32), scale_factor: f64) -> (i32, i32) {
    let s = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    (
        (f64::from(pos.0) / s).round() as i32,
        (f64::from(pos.1) / s).round() as i32,
    )
}

/// Convert a physical monitor rect `(pos, size)` to logical display points using that monitor's
/// `scale_factor` so mixed-DPI multi-monitor setups (e.g. 2x Retina + 1x external on macOS)
/// validate and restore window positions in one consistent logical coordinate space.
#[must_use]
pub fn physical_monitor_to_logical(
    pos: (i32, i32),
    size: (u32, u32),
    scale_factor: f64,
) -> MonitorRect {
    let s = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let (x, y) = physical_pos_to_logical(pos, s);
    let width = (f64::from(size.0) / s).round().max(1.0) as u32;
    let height = (f64::from(size.1) / s).round().max(1.0) as u32;
    MonitorRect {
        x,
        y,
        width,
        height,
    }
}

/// Validate a persisted OS window logical `outer_position` against the currently connected
/// logical monitor rects. Returns `Some(pos)` only when at least 64×48 logical px of the window
/// (with its top edge at or below the monitor's top edge) intersects at least one live monitor;
/// returns `None` for disconnected or off-screen coordinates so the OS places the window visibly.
#[must_use]
pub fn validate_restored_window_position(
    pos: (i32, i32),
    size: (u32, u32),
    monitors: &[MonitorRect],
) -> Option<(i32, i32)> {
    if monitors.is_empty() {
        return None;
    }
    let w = i64::from(size.0.max(320));
    let h = i64::from(size.1.max(240));
    let left = i64::from(pos.0);
    let top = i64::from(pos.1);
    let right = left.saturating_add(w);
    let bottom = top.saturating_add(h);
    let min_vis_x = 64i64.min(w);
    let min_vis_y = 48i64.min(h);

    for m in monitors {
        if m.width == 0 || m.height == 0 {
            continue;
        }
        let m_left = i64::from(m.x);
        let m_top = i64::from(m.y);
        let m_right = m_left.saturating_add(i64::from(m.width));
        let m_bottom = m_top.saturating_add(i64::from(m.height));
        let ix = right.min(m_right) - left.max(m_left);
        let iy = bottom.min(m_bottom) - top.max(m_top);
        if ix >= min_vis_x && iy >= min_vis_y && top >= m_top && top < m_bottom {
            return Some(pos);
        }
    }
    None
}

fn is_default_dock_tab(tab: &glyph_ui::DockTab) -> bool {
    *tab == glyph_ui::DockTab::Workspace
}

/// Per-output persisted OS window geometry and dock UI state stored in [`StageStateFile::outputs`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedOutputState {
    pub name: String,
    pub logical_size: (u32, u32),
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outer_position: Option<(i32, i32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dock: Option<crate::dock::DockConfig>,
    #[serde(default, skip_serializing_if = "is_default_dock_tab")]
    pub dock_tab: glyph_ui::DockTab,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dock_folds: BTreeMap<String, bool>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub dock_machine_folds: BTreeSet<String>,
}

/// Deduplicate saved outputs by non-empty `name` (keeping first occurrence) and cap at
/// [`MAX_RESTORED_OUTPUTS`].
#[must_use]
pub fn dedup_and_cap_saved_outputs(raw: &[SavedOutputState]) -> Vec<SavedOutputState> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(raw.len().min(MAX_RESTORED_OUTPUTS));
    for item in raw {
        let name = item.name.trim();
        if name.is_empty() || !seen.insert(name.to_owned()) {
            continue;
        }
        let mut cloned = item.clone();
        cloned.name = name.to_owned();
        cloned.logical_size = (
            cloned.logical_size.0.max(320),
            cloned.logical_size.1.max(240),
        );
        out.push(cloned);
        if out.len() >= MAX_RESTORED_OUTPUTS {
            break;
        }
    }
    out
}

/// Persistent Stage WM + provider session state written to disk as v1 JSON.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StageStateFile {
    pub version: u32,
    pub namespace: String,
    pub wm: WmSnapshot,
    pub bindings: Vec<WindowBinding>,
    /// Per-output OS window sizes, positions, and per-output dock UI state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<SavedOutputState>,
    /// The dock's groups the user folded (`true`) or opened (`false`), by the name the dock
    /// shows. A group not in it starts as it always has.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dock_folds: BTreeMap<String, bool>,
    /// The dock's machine sections the user folded (lowercased host names).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub dock_machine_folds: BTreeSet<String>,
    /// Most-recently-used Command Palette command labels (capped at 4).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_palette_commands: Vec<String>,
    /// The local terminal ids Stage last saw listed. At boot a listed id outside this set is new
    /// and opens; one in it without a window was hidden by the user and stays hidden. `None` in
    /// a file from an older Stage: unknown ids stay hidden that once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_terminals: Option<BTreeSet<String>>,
    /// Per-pane saved content font sizes in logical pixels, keyed by stable content identity:
    /// `"term:<group>/<termd_id>"` for terminals, `"viewer"` for File Viewer, `"guide"` for Guide.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pane_font_sizes: BTreeMap<String, f32>,
    /// Most-recently-used custom/recent spawn models per harness (capped at 8 models/harness,
    /// 12 harnesses).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub recent_spawn_models: BTreeMap<String, Vec<String>>,
    /// Last submitted explicit agent harness/model/effort choice in the Fleet Spawn Modal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_spawn_choice: Option<SavedSpawnChoice>,
}

impl StageStateFile {
    /// Construct a v1 state document for `namespace`.
    #[must_use]
    pub fn new(namespace: impl Into<String>, wm: WmSnapshot, bindings: Vec<WindowBinding>) -> Self {
        Self {
            version: STAGE_STATE_VERSION,
            namespace: namespace.into(),
            wm,
            bindings,
            outputs: Vec::new(),
            dock_folds: BTreeMap::new(),
            dock_machine_folds: BTreeSet::new(),
            recent_palette_commands: Vec::new(),
            known_terminals: None,
            pane_font_sizes: BTreeMap::new(),
            recent_spawn_models: BTreeMap::new(),
            last_spawn_choice: None,
        }
    }

    /// Gives every local terminal entry without a group the group Stage started in.
    /// A terminal window saved without its group belongs to the file's own namespace (the
    /// group the Stage that wrote it ran in), never to whichever group reads it.
    /// Remote entries (`host: Some(_)`) keep their explicit `(host, ns)`.
    pub fn read_groups(&mut self) {
        for binding in &mut self.bindings {
            if let WindowBindingKind::Terminal {
                ns: ns @ None,
                host: None,
                ..
            } = &mut binding.kind
            {
                *ns = Some(self.namespace.clone());
            }
        }
    }
}

/// Mapping from a saved WM [`WindowId`] to the session/resource it displayed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowBinding {
    pub window_id: WindowId,
    pub kind: WindowBindingKind,
}

/// Persistent identity of a window's backing provider across restarts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowBindingKind {
    Terminal {
        termd_id: String,
        title: String,
        /// The group (termd namespace) the terminal lives in. An entry from an older Stage has
        /// none; [`StageStateFile::read_groups`] reads it as the file's own namespace.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ns: Option<String>,
        /// For remote terminals reached over the fleet bus (`Target::BusStream`), the peer host
        /// name (`None` for local terminals).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
    },
    Repo3D {
        path: PathBuf,
        title: String,
    },
    AgentChat {
        agent_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        harness: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        session_id: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        title: String,
    },
    Ephemeral {
        app_id: String,
        title: String,
    },
}

/// Sanitize a namespace into a file-name component: `[A-Za-z0-9._-]`, no `..`, no leading or
/// trailing `.`, at most 128 characters, `default` when nothing is left. Used for every
/// per-namespace file in [`stage_state_dir`] (state, session log, crash report).
#[must_use]
pub fn sanitize_namespace(namespace: &str) -> String {
    let mut out: String = namespace
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    while out.contains("..") {
        out = out.replace("..", "_");
    }
    let trimmed = out.trim_matches('.');
    if trimmed.is_empty() || trimmed.chars().all(|c| c == '_') {
        "default".to_owned()
    } else {
        trimmed.chars().take(128).collect()
    }
}

/// Stage's state directory, shared by layout state, session logs, crash reports, per-app logs
/// and isolated browser profiles: `$XDG_STATE_HOME/<APP_NAME>`, else
/// `$HOME/Library/Application Support/<APP_NAME>` (macOS) or `$HOME/.local/state/<APP_NAME>`,
/// else `<temp_dir>/<APP_NAME>-uid-<euid>` ([`crate::APP_NAME`]).
#[must_use]
pub fn stage_state_dir() -> PathBuf {
    stage_state_dir_from(
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
        cfg!(target_os = "macos"),
    )
}

/// [`stage_state_dir`] for explicit environment values.
#[must_use]
pub fn stage_state_dir_from(
    xdg_state_home: Option<&OsStr>,
    home: Option<&OsStr>,
    is_macos: bool,
) -> PathBuf {
    if let Some(xdg) = xdg_state_home.filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join(crate::APP_NAME);
    }
    if let Some(home) = home.filter(|v| !v.is_empty()) {
        let home = PathBuf::from(home);
        return if is_macos {
            home.join("Library/Application Support")
                .join(crate::APP_NAME)
        } else {
            home.join(".local/state").join(crate::APP_NAME)
        };
    }
    #[cfg(unix)]
    let fallback = format!("{}-uid-{}", crate::APP_NAME, local_sock::current_euid());
    #[cfg(not(unix))]
    let fallback = crate::APP_NAME.to_owned();
    std::env::temp_dir().join(fallback)
}

/// The default state file for `namespace`: `<stage_state_dir>/state-<namespace>.json`.
#[must_use]
pub fn default_state_path(namespace: &str) -> PathBuf {
    stage_state_dir().join(format!("state-{}.json", sanitize_namespace(namespace)))
}

/// Resolve the effective state file path, preferring an explicit `--stage-state` path when given.
#[must_use]
pub fn resolve_state_path(explicit: Option<&Path>, namespace: &str) -> PathBuf {
    match explicit {
        Some(path) => path.to_path_buf(),
        None => default_state_path(namespace),
    }
}

fn check_save_version(state: &StageStateFile) -> Result<(), String> {
    if state.version != STAGE_STATE_VERSION {
        return Err(format!(
            "cannot save unsupported stage state version {} (expected {STAGE_STATE_VERSION})",
            state.version
        ));
    }
    Ok(())
}

/// Write `state` to `path` via `afs` using [`local_sock::write_atomic_with`].
///
/// Enforces [`STAGE_STATE_VERSION`], serializes pretty JSON terminated with `\n`, and runs the
/// atomic write sequence (`check_replaceable` -> temp create -> write -> sync -> close -> rename
/// -> parent-dir sync) through `afs`. Callers targeting the OS filesystem should use
/// [`save_stage_state`], which also ensures a private `0o700` parent directory.
pub fn save_stage_state_with<F: local_sock::AtomicFs>(
    afs: &mut F,
    path: &Path,
    state: &StageStateFile,
) -> Result<(), String> {
    // Also validated here (in addition to `save_stage_state`) so direct `save_stage_state_with`
    // callers using a custom `AtomicFs` cannot bypass schema-version enforcement.
    check_save_version(state)?;
    let mut payload = serde_json::to_vec_pretty(state)
        .map_err(|e| format!("failed serializing stage state: {e}"))?;
    payload.push(b'\n');
    local_sock::write_atomic_with(afs, path, &payload)
        .map_err(|e| format!("failed saving stage state: {e}"))
}

/// Write `state` to `path` with [`local_sock::write_atomic_with`] via [`local_sock::StdAtomicFs`]
/// (`0o600`), creating a missing parent directory `0o700` and refusing an untrusted one.
pub fn save_stage_state(path: &Path, state: &StageStateFile) -> Result<(), String> {
    // Validate before `ensure_private_dir` so unsupported versions never create directories.
    check_save_version(state)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        local_sock::ensure_private_dir(parent, "stage state parent")?;
    }
    save_stage_state_with(&mut local_sock::StdAtomicFs, path, state)
}

/// Rename a malformed state file aside to `<path>.corrupt.<unix_secs>` so a bad edit or crash
/// is preserved for inspection rather than silently overwritten.
pub fn quarantine_corrupt_state(path: &Path) -> Result<PathBuf, String> {
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("invalid stage state path {}", path.display()))?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let dest = path.with_file_name(format!("{base_name}.corrupt.{ts}"));
    fs::rename(path, &dest).map_err(|e| {
        format!(
            "failed quarantining corrupt state {} -> {}: {e}",
            path.display(),
            dest.display()
        )
    })?;
    Ok(dest)
}

/// Load a v1 [`StageStateFile`] from `path` with structured error classification.
///
/// Reads with [`local_sock::read_bounded`] (regular files up to [`MAX_STATE_FILE_BYTES`], never
/// blocking on a FIFO) and opportunistically sweeps stale sibling `.tmp.*` files.
pub fn load_stage_state_detailed(path: &Path) -> Result<Option<StageStateFile>, LoadStateError> {
    local_sock::sweep_stale_tmp_files(path, STALE_TMP_AGE);
    let bytes = match local_sock::read_bounded(path, MAX_STATE_FILE_BYTES) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            return Err(LoadStateError::Corrupt {
                path: path.to_path_buf(),
                detail: e.to_string(),
            })
        }
        Err(e) => {
            return Err(LoadStateError::Io {
                path: path.to_path_buf(),
                detail: e.to_string(),
            })
        }
    };
    let text = String::from_utf8(bytes).map_err(|e| LoadStateError::Corrupt {
        path: path.to_path_buf(),
        detail: format!("non-UTF-8 state JSON: {e}"),
    })?;

    #[derive(Deserialize)]
    struct VersionProbe {
        version: u32,
    }
    let probe: VersionProbe = serde_json::from_str(&text).map_err(|e| LoadStateError::Corrupt {
        path: path.to_path_buf(),
        detail: e.to_string(),
    })?;
    if probe.version != STAGE_STATE_VERSION {
        return Err(LoadStateError::UnsupportedVersion {
            found: probe.version,
            path: path.to_path_buf(),
        });
    }

    let state: StageStateFile =
        serde_json::from_str(&text).map_err(|e| LoadStateError::Corrupt {
            path: path.to_path_buf(),
            detail: e.to_string(),
        })?;
    if state.wm.version != STORE_VERSION {
        return Err(LoadStateError::UnsupportedVersion {
            found: state.wm.version,
            path: path.to_path_buf(),
        });
    }
    Ok(Some(state))
}

/// Match saved [`WindowBinding`]s (`Terminal` by `termd_id` and `Repo3D` by `path`) to live
/// windows strictly 1-to-1 (no duplicate live targets).
///
/// Returns a remap table `saved_window_id -> live_window_id` suitable for
/// [`glyph_wm::WmState::restore_snapshot`].
#[cfg(test)]
#[must_use]
pub fn match_restored_windows(
    saved: &StageStateFile,
    live_terminals: &[(WindowId, String, String)],
    live_repos: &[(WindowId, PathBuf)],
) -> BTreeMap<WindowId, WindowId> {
    match_restored_windows_with_chats(saved, live_terminals, live_repos, &[])
}

/// Like [`match_restored_windows`], also matching restored `AgentChat` windows by
/// `(agent_name, host, session_id)` so Z-stacked or popped-out chat layers restore into their
/// exact saved `Pane::back` / `z_stack_home` slots.
#[must_use]
pub fn match_restored_windows_with_chats(
    saved: &StageStateFile,
    live_terminals: &[(WindowId, String, String)],
    live_repos: &[(WindowId, PathBuf)],
    live_chats: &[(WindowId, String, Option<String>, String)],
) -> BTreeMap<WindowId, WindowId> {
    let mut remap: BTreeMap<WindowId, WindowId> = BTreeMap::new();
    let mut claimed_live: BTreeSet<WindowId> = BTreeSet::new();
    let mut unmatched_repos: Vec<(WindowId, &PathBuf)> = Vec::new();

    for binding in &saved.bindings {
        if remap.contains_key(&binding.window_id) {
            continue;
        }
        match &binding.kind {
            WindowBindingKind::Terminal {
                termd_id, ns, host, ..
            } => {
                let want_group = ns.as_deref().map(|g| match host.as_deref() {
                    Some(h) => format!("{g}@{h}"),
                    None => g.to_owned(),
                });
                if let Some(&(live_id, _, _)) = live_terminals.iter().find(|(lid, lgroup, tid)| {
                    tid == termd_id
                        && want_group.as_deref() == Some(lgroup.as_str())
                        && !claimed_live.contains(lid)
                }) {
                    claimed_live.insert(live_id);
                    remap.insert(binding.window_id, live_id);
                }
            }
            WindowBindingKind::Repo3D { path, .. } => {
                if let Some(&(live_id, _)) = live_repos
                    .iter()
                    .find(|(lid, p)| p == path && !claimed_live.contains(lid))
                {
                    claimed_live.insert(live_id);
                    remap.insert(binding.window_id, live_id);
                } else {
                    unmatched_repos.push((binding.window_id, path));
                }
            }
            WindowBindingKind::AgentChat {
                agent_name,
                host,
                session_id,
                ..
            } => {
                let host_eq = |a: &Option<String>, b: &Option<String>| match (a, b) {
                    (Some(x), Some(y)) => x.eq_ignore_ascii_case(y),
                    (None, None) => true,
                    _ => false,
                };
                if let Some(&(live_id, _, _, _)) =
                    live_chats.iter().find(|(lid, lname, lhost, lsess)| {
                        !claimed_live.contains(lid)
                            && host_eq(lhost, host)
                            && ((!agent_name.is_empty() && lname == agent_name)
                                || (!session_id.is_empty() && lsess == session_id))
                    })
                {
                    claimed_live.insert(live_id);
                    remap.insert(binding.window_id, live_id);
                }
            }
            WindowBindingKind::Ephemeral { .. } => {}
        }
    }

    // Second pass for Repo3D paths that refer to the same canonical on-disk directory.
    if !unmatched_repos.is_empty() && !live_repos.is_empty() {
        let canon_live: Vec<(WindowId, PathBuf)> = live_repos
            .iter()
            .filter(|(lid, _)| !claimed_live.contains(lid))
            .filter_map(|(lid, p)| fs::canonicalize(p).ok().map(|cp| (*lid, cp)))
            .collect();
        for (saved_id, saved_path) in unmatched_repos {
            let Ok(saved_canon) = fs::canonicalize(saved_path) else {
                continue;
            };
            if let Some(&(live_id, _)) = canon_live
                .iter()
                .find(|(lid, cp)| cp == &saved_canon && !claimed_live.contains(lid))
            {
                claimed_live.insert(live_id);
                remap.insert(saved_id, live_id);
            }
        }
    }

    remap
}

/// Debounced dirty tracker for periodic autosaving without thrashing disk during drags,
/// bounded by `max_wait` so sustained activity still persists regularly.
///
/// State stays dirty from the first [`Self::mark_dirty`] until [`Self::mark_saved`], so a save
/// that fails is retried by the next mutation's save or the exit flush instead of being lost.
#[derive(Clone, Debug)]
pub struct StateAutosave {
    debounce: Duration,
    max_wait: Duration,
    /// Unsaved mutations exist.
    dirty: bool,
    /// The pending save's schedule: first and latest mutation since the last due save.
    first_dirty: Option<Instant>,
    dirty_since: Option<Instant>,
}

impl Default for StateAutosave {
    fn default() -> Self {
        Self::new()
    }
}

impl StateAutosave {
    /// Create a debouncer using [`DEFAULT_AUTOSAVE_DEBOUNCE`] (1.0 s) and
    /// [`DEFAULT_AUTOSAVE_MAX_WAIT`] (10.0 s).
    #[must_use]
    pub fn new() -> Self {
        Self::with_debounce(DEFAULT_AUTOSAVE_DEBOUNCE)
    }

    /// Create a debouncer with a custom debounce interval.
    #[must_use]
    pub fn with_debounce(debounce: Duration) -> Self {
        Self {
            debounce,
            max_wait: DEFAULT_AUTOSAVE_MAX_WAIT.max(debounce),
            dirty: false,
            first_dirty: None,
            dirty_since: None,
        }
    }

    /// Record a state mutation at `now`, restarting the debounce timer (keeping `first_dirty`).
    pub fn mark_dirty(&mut self, now: Instant) {
        self.dirty = true;
        if self.first_dirty.is_none() {
            self.first_dirty = Some(now);
        }
        self.dirty_since = Some(now);
    }

    /// Whether unsaved mutations are pending, including ones whose save came due and failed.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Record a successful save: nothing is pending any more.
    pub fn mark_saved(&mut self) {
        self.dirty = false;
        self.first_dirty = None;
        self.dirty_since = None;
    }

    /// When the next debounced save becomes due, if dirty.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        let debounce_due = self.dirty_since.map(|t| t + self.debounce)?;
        let max_due = self.first_dirty.map(|t| t + self.max_wait);
        Some(match max_due {
            Some(m) => debounce_due.min(m),
            None => debounce_due,
        })
    }

    /// Return `true` once `now` is at least `debounce` past the last [`Self::mark_dirty`] call,
    /// or `max_wait` past the first one, and clear the schedule so it fires once. The state stays
    /// dirty until the caller's save succeeds and calls [`Self::mark_saved`].
    pub fn take_if_due(&mut self, now: Instant) -> bool {
        let Some(since) = self.dirty_since else {
            return false;
        };
        let quiet_elapsed = now.saturating_duration_since(since) >= self.debounce;
        let max_elapsed = self
            .first_dirty
            .is_some_and(|first| now.saturating_duration_since(first) >= self.max_wait);
        if quiet_elapsed || max_elapsed {
            self.first_dirty = None;
            self.dirty_since = None;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use glyph_wm::{SurfaceId, WindowSpec, WmState};

    use super::*;

    /// Load a v1 [`StageStateFile`] from `path`.
    ///
    /// Returns `Ok(None)` when the file does not exist, rejects unsupported schema versions cleanly,
    /// and returns a descriptive `Err` on malformed JSON without panicking.
    pub(crate) fn load_stage_state(path: &Path) -> Result<Option<StageStateFile>, String> {
        load_stage_state_detailed(path).map_err(|e| e.to_string())
    }

    fn sample_state() -> StageStateFile {
        let mut wm = WmState::new();
        wm.add_output("output-1", (1600.0, 1000.0), 1.0);
        let w1 = wm
            .open_window(WindowSpec::new(SurfaceId(1), "shell", "glyph.terminal"))
            .unwrap();
        let w2 = wm
            .open_window(WindowSpec::new(SurfaceId(2), "repo", "glyph.repo"))
            .unwrap();
        let w3 = wm
            .open_window(WindowSpec::new(SurfaceId(3), "mpv", "mpv"))
            .unwrap();
        StageStateFile::new(
            "rs-stage",
            wm.snapshot(),
            vec![
                WindowBinding {
                    window_id: w1,
                    kind: WindowBindingKind::Terminal {
                        termd_id: "term-alpha".to_owned(),
                        title: "shell".to_owned(),
                        ns: None,
                        host: None,
                    },
                },
                WindowBinding {
                    window_id: w2,
                    kind: WindowBindingKind::Repo3D {
                        path: PathBuf::from("/workspace/demo"),
                        title: "repo".to_owned(),
                    },
                },
                WindowBinding {
                    window_id: w3,
                    kind: WindowBindingKind::Ephemeral {
                        app_id: "mpv".to_owned(),
                        title: "mpv".to_owned(),
                    },
                },
            ],
        )
    }

    fn scratch_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "glyph-host-state-store-test-{}-{tag}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn sanitize_namespace_blocks_traversal_and_keeps_safe_chars() {
        assert_eq!(sanitize_namespace("rs-stage"), "rs-stage");
        assert_eq!(sanitize_namespace("my.ns_01-a"), "my.ns_01-a");
        for malicious in [
            "../../etc/passwd",
            "..\\..\\windows\\system32",
            "..",
            ".",
            "",
            "///",
            "a/../b",
            "ns\0with\nctrl",
        ] {
            let s = sanitize_namespace(malicious);
            assert!(!s.is_empty(), "empty for {malicious:?}");
            assert!(!s.contains(".."), "traversal left in {s:?}");
            assert!(!s.contains('/') && !s.contains('\\'), "slash in {s:?}");
            assert!(
                s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')),
                "illegal char in {s:?}"
            );
        }
        assert_eq!(sanitize_namespace(".."), "default");
        assert_eq!(sanitize_namespace(""), "default");
    }

    #[test]
    fn stage_state_dir_follows_xdg_then_platform_home_then_per_uid_temp() {
        let xdg = OsString::from("/var/xdg-state");
        let home = OsString::from("/var/example-user");
        for is_macos in [false, true] {
            assert_eq!(
                stage_state_dir_from(Some(&xdg), Some(&home), is_macos),
                PathBuf::from("/var/xdg-state/glyph-stage")
            );
        }
        // The Linux path is the one existing state files live at; it must not move.
        assert_eq!(
            stage_state_dir_from(None, Some(&home), false),
            PathBuf::from("/var/example-user/.local/state/glyph-stage")
        );
        assert_eq!(
            stage_state_dir_from(None, Some(&home), true),
            PathBuf::from("/var/example-user/Library/Application Support/glyph-stage")
        );
        let fallback = stage_state_dir_from(Some(OsStr::new("")), None, false);
        assert_eq!(fallback.parent(), Some(std::env::temp_dir().as_path()));
        #[cfg(unix)]
        assert_eq!(
            fallback.file_name().unwrap().to_str().unwrap(),
            format!("glyph-stage-uid-{}", local_sock::current_euid())
        );

        let p = default_state_path("../evil");
        assert_eq!(p.parent(), Some(stage_state_dir().as_path()));
        assert_eq!(p.file_name().unwrap(), "state-__evil.json");

        let explicit = Path::new("/custom/stage.json");
        assert_eq!(resolve_state_path(Some(explicit), "ignored"), explicit);
        assert_eq!(
            resolve_state_path(None, "rs-stage"),
            default_state_path("rs-stage")
        );
    }

    #[test]
    fn atomic_save_and_load_round_trip_and_handle_missing_or_corrupt_files() {
        let dir = scratch_dir("roundtrip");
        let path = dir.join("nested").join("state.json");

        // Missing file -> Ok(None).
        assert_eq!(load_stage_state(&path).unwrap(), None);

        let state = sample_state();
        save_stage_state(&path, &state).expect("save");
        let loaded = load_stage_state(&path).expect("load").expect("some");
        assert_eq!(loaded, state);

        // Legacy state files containing a `dock` field load cleanly (unknown fields are ignored)
        // and re-saving strips `dock` so `stage.json` remains the sole owner of DockConfig.
        let mut legacy = serde_json::to_value(&state).unwrap();
        legacy["dock"] = serde_json::json!({
            "side": "right",
            "width": 300.0,
            "collapsed": true,
            "minimap_visible": false
        });
        fs::write(&path, legacy.to_string()).unwrap();
        let loaded = load_stage_state(&path)
            .expect("legacy state with dock loads")
            .expect("some");
        assert_eq!(loaded, state);
        save_stage_state(&path, &loaded).expect("re-save without dock");
        let saved_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(
            saved_json.get("dock").is_none(),
            "state file must not serialize dock: {saved_json}"
        );

        // No stray temp files remain beside the state file.
        let siblings: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert_eq!(siblings.len(), 1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600, "state file must be owner-only 0600");
            let dir_mode = fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "created state dir must be 0700");
        }

        // Unsupported version rejected cleanly.
        let mut bad_ver = serde_json::to_value(&state).unwrap();
        bad_ver["version"] = serde_json::json!(99);
        fs::write(&path, bad_ver.to_string()).unwrap();
        let err = load_stage_state(&path).unwrap_err();
        assert!(err.contains("99"), "expected version error, got: {err}");

        // Malformed JSON rejected cleanly without panicking.
        fs::write(&path, "{not valid json").unwrap();
        assert!(load_stage_state(&path).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_saved_without_a_group_belong_to_the_files_namespace_not_the_reader() {
        // Shaped like main's: namespace "rs-stage", no `ns` on any window.
        let mut state = sample_state();
        for b in &mut state.bindings {
            if let WindowBindingKind::Terminal { ns, .. } = &mut b.kind {
                *ns = None;
            }
        }
        // Read by a Stage started in `default`.
        state.read_groups();
        let groups: Vec<Option<String>> = state
            .bindings
            .iter()
            .filter_map(|b| match &b.kind {
                WindowBindingKind::Terminal { ns, .. } => Some(ns.clone()),
                _ => None,
            })
            .collect();
        assert!(!groups.is_empty());
        assert!(
            groups.iter().all(|g| g.as_deref() == Some("rs-stage")),
            "{groups:?}"
        );
    }

    #[test]
    fn match_restored_windows_is_strictly_one_to_one() {
        let mut state = sample_state();
        let s1 = state.bindings[0].window_id;
        let s2 = state.bindings[1].window_id;
        let s3 = state.bindings[2].window_id;
        // Add a duplicate terminal binding with the same termd_id to confirm 1-to-1 matching.
        let s_dup = WindowId(999);
        state.bindings.push(WindowBinding {
            window_id: s_dup,
            kind: WindowBindingKind::Terminal {
                termd_id: "term-alpha".to_owned(),
                title: "dup".to_owned(),
                ns: Some("rs-stage".to_owned()),
                host: None,
            },
        });
        // The first entry is from an older Stage, without a group: it is in the file's own.
        state.read_groups();

        let group = |g: &str| g.to_owned();
        let live_terms = vec![
            (WindowId(100), group("rs-stage"), "term-other".to_owned()),
            // The same id in another group is another terminal.
            (WindowId(102), group("elsewhere"), "term-alpha".to_owned()),
            (WindowId(101), group("rs-stage"), "term-alpha".to_owned()),
        ];
        let live_repos = vec![(WindowId(202), PathBuf::from("/workspace/demo"))];

        let remap = match_restored_windows(&state, &live_terms, &live_repos);
        assert_eq!(remap.get(&s1), Some(&WindowId(101)));
        assert_eq!(remap.get(&s2), Some(&WindowId(202)));
        assert_eq!(remap.get(&s3), None, "ephemeral windows are not matched");
        assert_eq!(
            remap.get(&s_dup),
            None,
            "live terminal 101 must not be assigned twice"
        );
        assert_eq!(remap.len(), 2);
    }

    #[test]
    fn state_autosave_debounces_until_quiet_interval_elapses() {
        let mut auto = StateAutosave::new();
        let t0 = Instant::now();
        assert!(!auto.is_dirty());
        assert!(!auto.take_if_due(t0));

        auto.mark_dirty(t0);
        assert!(auto.is_dirty());
        assert!(!auto.take_if_due(t0 + Duration::from_millis(500)));
        assert!(auto.is_dirty());

        // Another edit resets the debounce window.
        auto.mark_dirty(t0 + Duration::from_millis(700));
        assert!(!auto.take_if_due(t0 + Duration::from_millis(1200)));
        assert!(auto.take_if_due(t0 + Duration::from_millis(1700)));
        auto.mark_saved();
        assert!(!auto.is_dirty());
        assert!(!auto.take_if_due(t0 + Duration::from_secs(5)));

        // Explicit mark_saved clears pending dirty state.
        auto.mark_dirty(t0 + Duration::from_secs(6));
        assert!(auto.is_dirty());
        auto.mark_saved();
        assert!(!auto.is_dirty());
        assert!(!auto.take_if_due(t0 + Duration::from_secs(10)));

        // Continuous mark_dirty traffic (every 500ms, beating the 1s quiet debounce) still forces
        // a save at max-wait (10s).
        auto.mark_dirty(t0);
        for step in 1..20 {
            let t = t0 + Duration::from_millis(step * 500);
            assert!(!auto.take_if_due(t), "should still debounce at step {step}");
            auto.mark_dirty(t);
        }
        assert!(
            auto.take_if_due(t0 + Duration::from_secs(10)),
            "autosave must flush at max_wait even under continuous edits"
        );
    }

    #[test]
    fn state_autosave_keeps_a_failed_save_pending_until_one_succeeds() {
        let mut auto = StateAutosave::new();
        let t0 = Instant::now();
        auto.mark_dirty(t0);
        let due = t0 + DEFAULT_AUTOSAVE_DEBOUNCE;
        assert!(auto.take_if_due(due));

        // The save failed (no mark_saved): still dirty, so the exit flush writes it, but not
        // rescheduled, so a failing disk is not retried in a loop.
        assert!(auto.is_dirty());
        assert_eq!(auto.next_deadline(), None);
        assert!(!auto.take_if_due(due + Duration::from_secs(60)));

        // The next mutation schedules a fresh save that includes the lost one.
        let t1 = due + Duration::from_secs(60);
        auto.mark_dirty(t1);
        assert_eq!(auto.next_deadline(), Some(t1 + DEFAULT_AUTOSAVE_DEBOUNCE));
        assert!(auto.take_if_due(t1 + DEFAULT_AUTOSAVE_DEBOUNCE));
        auto.mark_saved();
        assert!(!auto.is_dirty());
    }

    #[test]
    fn load_detailed_distinguishes_unsupported_version_and_quarantines_corrupt() {
        let dir = scratch_dir("quarantine");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");

        // Newer version reports UnsupportedVersion so caller preserves it untouched.
        let mut newer: serde_json::Value = serde_json::to_value(sample_state()).unwrap();
        newer["version"] = serde_json::json!(STAGE_STATE_VERSION + 1);
        fs::write(&path, newer.to_string()).unwrap();
        assert!(matches!(
            load_stage_state_detailed(&path),
            Err(LoadStateError::UnsupportedVersion { found, .. }) if found == STAGE_STATE_VERSION + 1
        ));

        // Corrupt JSON reports Corrupt and quarantines cleanly aside.
        fs::write(&path, "{broken").unwrap();
        assert!(matches!(
            load_stage_state_detailed(&path),
            Err(LoadStateError::Corrupt { .. })
        ));
        let backup = quarantine_corrupt_state(&path).expect("quarantine backup");
        assert!(backup.exists());
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_stage_state_rejects_group_writable_0770_parent_dir() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch_dir("gw");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o770)).unwrap();
        let path = dir.join("state.json");
        let state = sample_state();
        assert!(
            save_stage_state(&path, &state).is_err(),
            "group-writable 0o770 parent dir must be rejected"
        );
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawn_choice_and_recent_models_roundtrip_and_respect_caps() {
        let mut state = sample_state();
        for idx in 0..10 {
            record_recent_spawn_model(&mut state.recent_spawn_models, "agy", &format!("m-{idx}"));
        }
        // MRU order: newest first, capped at MAX_RECENT_SPAWN_MODELS_PER_HARNESS (8).
        assert_eq!(
            state.recent_spawn_models["agy"].len(),
            MAX_RECENT_SPAWN_MODELS_PER_HARNESS
        );
        assert_eq!(state.recent_spawn_models["agy"][0], "m-9");
        // Re-recording an existing model promotes it to index 0 without duplicating.
        record_recent_spawn_model(&mut state.recent_spawn_models, "agy", "m-5");
        assert_eq!(state.recent_spawn_models["agy"][0], "m-5");
        assert_eq!(
            state.recent_spawn_models["agy"].len(),
            MAX_RECENT_SPAWN_MODELS_PER_HARNESS
        );

        // Harness cap: adding 15 harnesses never exceeds MAX_RECENT_SPAWN_HARNESSES (12).
        for idx in 0..15 {
            record_recent_spawn_model(
                &mut state.recent_spawn_models,
                &format!("custom-{idx}"),
                "v1",
            );
        }
        assert!(state.recent_spawn_models.len() <= MAX_RECENT_SPAWN_HARNESSES);
        assert!(state.recent_spawn_models.contains_key("agy"));

        state.last_spawn_choice = Some(SavedSpawnChoice {
            harness: "codex".to_owned(),
            model: "gpt-5.4".to_owned(),
            effort: Some("high".to_owned()),
        });

        let json = serde_json::to_string(&state).expect("serialize state");
        let parsed: StageStateFile = serde_json::from_str(&json).expect("deserialize state");
        assert_eq!(parsed.last_spawn_choice, state.last_spawn_choice);
        assert_eq!(parsed.recent_spawn_models, state.recent_spawn_models);

        // Legacy JSON missing both fields deserializes cleanly to empty/None.
        let mut raw: serde_json::Value = serde_json::from_str(&json).unwrap();
        let obj = raw.as_object_mut().unwrap();
        obj.remove("recent_spawn_models");
        obj.remove("last_spawn_choice");
        let legacy: StageStateFile = serde_json::from_value(raw).expect("legacy JSON");
        assert!(legacy.recent_spawn_models.is_empty());
        assert_eq!(legacy.last_spawn_choice, None);
    }
}

#[cfg(test)]
mod verify_crash_durability;
