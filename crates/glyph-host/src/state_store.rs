//! Persistent Stage WM layout + `g3d-termd` session binding state store (`--stage-state`).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use glyph_wm::{WindowId, WmSnapshot, STORE_VERSION};
use serde::{Deserialize, Serialize};

/// Current on-disk schema version for [`StageStateFile`].
pub const STAGE_STATE_VERSION: u32 = 1;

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

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Persistent Stage WM + provider session state written to disk as v1 JSON.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StageStateFile {
    pub version: u32,
    pub namespace: String,
    pub wm: WmSnapshot,
    pub bindings: Vec<WindowBinding>,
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
    Terminal { termd_id: String, title: String },
    Repo3D { path: PathBuf, title: String },
    Ephemeral { app_id: String, title: String },
}

/// Strictly sanitize a namespace string to `[A-Za-z0-9._-]` with no path traversal.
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

fn default_state_path_with_env(
    namespace: &str,
    xdg_state_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> PathBuf {
    let sanitized = sanitize_namespace(namespace);
    let file_name = format!("state-{sanitized}.json");
    if let Some(xdg) = xdg_state_home.filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("glyph-stage").join(file_name);
    }
    if let Some(home) = home.filter(|v| !v.is_empty()) {
        return PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("glyph-stage")
            .join(file_name);
    }
    #[cfg(unix)]
    let fallback_dir = {
        // SAFETY: `geteuid` is always safe to call on Unix.
        let uid = unsafe { libc::geteuid() };
        std::env::temp_dir().join(format!("glyph-stage-uid-{uid}"))
    };
    #[cfg(not(unix))]
    let fallback_dir = std::env::temp_dir().join("glyph-stage");
    fallback_dir.join(file_name)
}

/// Resolve the default state file path for `namespace` under `$XDG_STATE_HOME/glyph-stage/`
/// (falling back to `$HOME/.local/state/glyph-stage/`).
#[must_use]
pub fn default_state_path(namespace: &str) -> PathBuf {
    let xdg = std::env::var_os("XDG_STATE_HOME");
    let home = std::env::var_os("HOME");
    default_state_path_with_env(namespace, xdg.as_deref(), home.as_deref())
}

/// Resolve the effective state file path, preferring an explicit `--stage-state` path when given.
#[must_use]
pub fn resolve_state_path(explicit: Option<&Path>, namespace: &str) -> PathBuf {
    match explicit {
        Some(path) => path.to_path_buf(),
        None => default_state_path(namespace),
    }
}

/// Atomically write `state` to `path` via a unique sibling `.tmp.<pid>` file with `0o600`
/// permissions (and `0o700` newly created parent directories on Unix), `sync_all()`, and `rename()`.
pub fn save_stage_state(path: &Path, state: &StageStateFile) -> Result<(), String> {
    if state.version != STAGE_STATE_VERSION {
        return Err(format!(
            "cannot save unsupported stage state version {} (expected {STAGE_STATE_VERSION})",
            state.version
        ));
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_parent_dir(parent)?;
    }

    let payload = serde_json::to_string_pretty(state)
        .map_err(|e| format!("failed serializing stage state: {e}"))?;

    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("invalid stage state path {}", path.display()))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_file_name(format!("{base_name}.tmp.{}.{seq}", std::process::id()));

    let write_res: io::Result<()> = (|| {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(payload.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed writing temporary stage state {}: {err}",
            tmp_path.display()
        ));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed committing stage state {} -> {}: {err}",
            tmp_path.display(),
            path.display()
        ));
    }
    // Sync the parent directory so the rename is durable across sudden power loss.
    #[cfg(unix)]
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

fn ensure_private_parent_dir(parent: &Path) -> Result<(), String> {
    if let Ok(lmeta) = fs::symlink_metadata(parent) {
        #[cfg(unix)]
        let meta = {
            use std::os::unix::fs::MetadataExt;
            if lmeta.file_type().is_symlink() {
                // Allow OS-owned root symlinks (e.g. macOS `/tmp -> private/tmp`), while
                // rejecting any user-owned symlink parent.
                if lmeta.uid() != 0 {
                    return Err(format!(
                        "stage state parent {} is a symlink",
                        parent.display()
                    ));
                }
                fs::metadata(parent).map_err(|e| {
                    format!(
                        "failed inspecting stage state parent {}: {e}",
                        parent.display()
                    )
                })?
            } else {
                lmeta
            }
        };
        #[cfg(not(unix))]
        let meta = {
            if lmeta.file_type().is_symlink() {
                return Err(format!(
                    "stage state parent {} is a symlink",
                    parent.display()
                ));
            }
            lmeta
        };
        if !meta.is_dir() {
            return Err(format!(
                "stage state parent {} is not a real directory",
                parent.display()
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            // SAFETY: `geteuid` is always safe to call on Unix.
            let euid = unsafe { libc::geteuid() };
            let is_sticky_tmp = meta.uid() == 0 && (meta.permissions().mode() & 0o1000) != 0;
            if meta.uid() != euid && !is_sticky_tmp {
                return Err(format!(
                    "stage state parent {} is owned by uid {} (expected {euid})",
                    parent.display(),
                    meta.uid()
                ));
            }
        }
        return Ok(());
    }
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(parent).map_err(|e| {
        format!(
            "failed creating stage state directory {}: {e}",
            parent.display()
        )
    })
}

fn sweep_stale_tmp_files(path: &Path) {
    let (Some(parent), Some(base_name)) = (
        path.parent().filter(|p| !p.as_os_str().is_empty()),
        path.file_name().and_then(|n| n.to_str()),
    ) else {
        return;
    };
    let prefix = format!("{base_name}.tmp.");
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(&prefix) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_file()
            && meta
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .is_some_and(|age| age >= STALE_TMP_AGE)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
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
/// Opens non-blockingly without following symlinks, refuses non-regular files and files over
/// [`MAX_STATE_FILE_BYTES`], and opportunistically sweeps stale sibling `.tmp.*` files.
pub fn load_stage_state_detailed(path: &Path) -> Result<Option<StageStateFile>, LoadStateError> {
    sweep_stale_tmp_files(path);
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(LoadStateError::Io {
                path: path.to_path_buf(),
                detail: e.to_string(),
            })
        }
    };
    let meta = file.metadata().map_err(|e| LoadStateError::Io {
        path: path.to_path_buf(),
        detail: e.to_string(),
    })?;
    if !meta.is_file() {
        return Err(LoadStateError::Io {
            path: path.to_path_buf(),
            detail: "state path is not a regular file".to_owned(),
        });
    }
    if meta.len() > MAX_STATE_FILE_BYTES {
        return Err(LoadStateError::Corrupt {
            path: path.to_path_buf(),
            detail: format!(
                "state file size {} exceeds {MAX_STATE_FILE_BYTES} bytes",
                meta.len()
            ),
        });
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
    file.take(MAX_STATE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| LoadStateError::Io {
            path: path.to_path_buf(),
            detail: e.to_string(),
        })?;
    if bytes.len() as u64 > MAX_STATE_FILE_BYTES {
        return Err(LoadStateError::Corrupt {
            path: path.to_path_buf(),
            detail: format!("state file exceeded {MAX_STATE_FILE_BYTES} bytes during read"),
        });
    }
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

/// Load a v1 [`StageStateFile`] from `path`.
///
/// Returns `Ok(None)` when the file does not exist, rejects unsupported schema versions cleanly,
/// and returns a descriptive `Err` on malformed JSON without panicking.
pub fn load_stage_state(path: &Path) -> Result<Option<StageStateFile>, String> {
    load_stage_state_detailed(path).map_err(|e| e.to_string())
}

/// Match saved [`WindowBinding`]s (`Terminal` by `termd_id` and `Repo3D` by `path`) to live
/// windows strictly 1-to-1 (no duplicate live targets).
///
/// Returns a remap table `saved_window_id -> live_window_id` suitable for
/// [`glyph_wm::WmState::restore_snapshot`].
#[must_use]
pub fn match_restored_windows(
    saved: &StageStateFile,
    live_terminals: &[(WindowId, String)],
    live_repos: &[(WindowId, PathBuf)],
) -> BTreeMap<WindowId, WindowId> {
    let mut remap: BTreeMap<WindowId, WindowId> = BTreeMap::new();
    let mut claimed_live: BTreeSet<WindowId> = BTreeSet::new();
    let mut unmatched_repos: Vec<(WindowId, &PathBuf)> = Vec::new();

    for binding in &saved.bindings {
        if remap.contains_key(&binding.window_id) {
            continue;
        }
        match &binding.kind {
            WindowBindingKind::Terminal { termd_id, .. } => {
                if let Some(&(live_id, _)) = live_terminals
                    .iter()
                    .find(|(lid, tid)| tid == termd_id && !claimed_live.contains(lid))
                {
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
#[derive(Clone, Debug)]
pub struct StateAutosave {
    debounce: Duration,
    max_wait: Duration,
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
            first_dirty: None,
            dirty_since: None,
        }
    }

    /// Record a state mutation at `now`, restarting the debounce timer (keeping `first_dirty`).
    pub fn mark_dirty(&mut self, now: Instant) {
        if self.first_dirty.is_none() {
            self.first_dirty = Some(now);
        }
        self.dirty_since = Some(now);
    }

    /// Whether unsaved mutations are currently pending.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty_since.is_some()
    }

    /// Clear the dirty flag (e.g. after an explicit save or clean shutdown save).
    pub fn mark_saved(&mut self) {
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

    /// Return `true` (and clear the dirty flag) once `now` is at least `debounce` past the last
    /// [`Self::mark_dirty`] call, or `max_wait` past the first unsaved mutation.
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
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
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
    fn default_and_resolve_state_path_follow_xdg_and_home_fallbacks() {
        let xdg = OsString::from("/var/xdg-state");
        let home = OsString::from("/var/example-user");
        let p_xdg = default_state_path_with_env("my-ns", Some(&xdg), Some(&home));
        assert_eq!(
            p_xdg,
            PathBuf::from("/var/xdg-state/glyph-stage/state-my-ns.json")
        );

        let p_home = default_state_path_with_env("../evil", None, Some(&home));
        assert_eq!(
            p_home.parent().unwrap(),
            Path::new("/var/example-user/.local/state/glyph-stage")
        );
        assert!(p_home
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("state-"));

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
            },
        });

        let live_terms = vec![
            (WindowId(100), "term-other".to_owned()),
            (WindowId(101), "term-alpha".to_owned()),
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
}
