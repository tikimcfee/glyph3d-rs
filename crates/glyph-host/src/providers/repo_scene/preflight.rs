//! Path-policy preflight, bounded filesystem walks, default [`RepoParams`], and git-root
//! discovery for Stage's interactive 3D Repo scenes.

use std::path::{Path, PathBuf};

use glyph_engine::repo::walk_only_prefetched_with_limits;
use glyph_engine::{RepoWalkError, RepoWalkLimits, SceneCullOptions};
use glyph_layout::repo::{PrefetchedRepo, RepoLayoutMode, RepoParams};
use glyph_text::fold::{ClusterMode, TabWidth, WrapMode};

/// Maximum supported source files accepted by Stage's interactive 3D Repo loader preflight.
pub const MAX_STAGE_REPO_FILES: usize = 50_000;
/// Maximum total source bytes accepted by Stage's interactive 3D Repo loader preflight (512 MiB).
pub const MAX_STAGE_REPO_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum directories visited during Stage's interactive 3D Repo preflight walk.
pub const MAX_STAGE_REPO_DIRS: usize = 25_000;

/// Default single-pass walk bounds enforced by Stage's interactive 3D Repo loader.
pub const STAGE_REPO_WALK_LIMITS: RepoWalkLimits = RepoWalkLimits {
    max_files: MAX_STAGE_REPO_FILES,
    max_bytes: MAX_STAGE_REPO_BYTES,
    max_dirs: MAX_STAGE_REPO_DIRS,
};

fn canonical_or_raw(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub(super) fn env_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub(super) fn default_ready_title(repo_dir: &Path) -> String {
    repo_dir
        .file_name()
        .and_then(|s| s.to_str())
        .map_or_else(|| "Repo 3D".to_owned(), |name| format!("3D: {name}"))
}

pub(super) fn default_loading_title(repo_dir: &Path) -> String {
    repo_dir.file_name().and_then(|s| s.to_str()).map_or_else(
        || "Loading Repo...".to_owned(),
        |name| format!("Loading {name}..."),
    )
}

/// Fast O(1) path-policy guard run synchronously before launching Stage's 3D Repo loader:
/// rejects non-directories, filesystem root (`/`), and `$HOME` with zero filesystem traversal.
pub fn validate_stage_repo_path(dir: &Path) -> Result<PathBuf, String> {
    let home = env_home_dir();
    validate_stage_repo_path_with_home(dir, home.as_deref())
}

/// Parameterized counterpart to [`validate_stage_repo_path`] for deterministic unit tests.
pub fn validate_stage_repo_path_with_home(
    dir: &Path,
    home: Option<&Path>,
) -> Result<PathBuf, String> {
    if !dir.is_dir() {
        return Err(format!(
            "repo scene path is not a directory: {}",
            dir.display()
        ));
    }

    let canon = canonical_or_raw(dir);
    if canon.parent().is_none() {
        return Err(
            "refusing to open filesystem root '/' as a 3D repo — use Command Palette 'repo <path>'"
                .to_owned(),
        );
    }
    if let Some(home_dir) = home {
        let canon_home = canonical_or_raw(home_dir);
        if canon == canon_home {
            return Err(format!(
                "refusing to open home directory '{}' as a 3D repo — use Command Palette 'repo <path>'",
                canon.display()
            ));
        }
    }
    Ok(canon)
}

/// Format a [`RepoWalkError`] using Stage's interactive preflight wording so dock/HUD notice
/// labels and user diagnostics remain consistent across sync and async `+Repo` loads.
#[must_use]
pub fn format_stage_walk_error(err: RepoWalkError) -> String {
    match err {
        RepoWalkError::NotADirectory { path } => {
            format!("repo scene path is not a directory: {}", path.display())
        }
        RepoWalkError::TooManyDirs { path, max_dirs, .. } => format!(
            "repo '{}' exceeds Stage preflight limit (>{max_dirs} directories) — open a narrower repository subdirectory",
            path.display()
        ),
        RepoWalkError::TooManyFiles {
            path, max_files, ..
        } => format!(
            "repo '{}' exceeds Stage preflight limit (>{max_files} source files) — open a narrower repository subdirectory",
            path.display()
        ),
        RepoWalkError::TooManyBytes {
            path, max_bytes, ..
        } => {
            if max_bytes >= 1024 * 1024 {
                let max_mib = max_bytes / (1024 * 1024);
                format!(
                    "repo '{}' exceeds Stage preflight limit (>{max_mib} MiB of source text) — open a narrower repository subdirectory",
                    path.display()
                )
            } else {
                format!(
                    "repo '{}' exceeds Stage preflight limit (>{max_bytes} B of source text) — open a narrower repository subdirectory",
                    path.display()
                )
            }
        }
    }
}

/// Default [`RepoParams`] used by Stage's interactive 3D `+Repo` scenes.
#[must_use]
pub fn default_stage_repo_params() -> RepoParams {
    RepoParams {
        wrap_mode: WrapMode::Back,
        cluster_mode: ClusterMode::Leader,
        tab_width: TabWidth::new(4).unwrap_or(TabWidth::ONE_CELL),
        layout_mode: RepoLayoutMode::Shelf,
        field_mode: SceneCullOptions::default().field_mode,
        ..Default::default()
    }
}

/// Single-pass path-policy guard + bounded filesystem walk + parallel UTF-8 file read
/// using Stage's default [`STAGE_REPO_WALK_LIMITS`] and `$HOME`.
pub fn walk_stage_repo(
    dir: &Path,
    params: RepoParams,
) -> Result<(PathBuf, PrefetchedRepo), String> {
    let home = env_home_dir();
    walk_stage_repo_with_limits(dir, home.as_deref(), params, STAGE_REPO_WALK_LIMITS)
}

/// Single-pass path-policy guard + bounded filesystem walk + parallel UTF-8 file read
/// returning `(canonical_dir, PrefetchedRepo)` with zero redundant directory traversal.
pub fn walk_stage_repo_with_limits(
    dir: &Path,
    home: Option<&Path>,
    params: RepoParams,
    limits: RepoWalkLimits,
) -> Result<(PathBuf, PrefetchedRepo), String> {
    let canon = validate_stage_repo_path_with_home(dir, home)?;
    let prefetched = walk_only_prefetched_with_limits(&canon, params, limits)
        .map_err(format_stage_walk_error)?;
    Ok((canon, prefetched))
}

/// Resolve the default repository directory for interactive `+Repo` / `SpawnRepoScene`:
/// 1. Explicit `--stage-repo` (`configured`) always wins.
/// 2. Otherwise search upward from `cwd` for a `.git` directory/file, stopping strictly BELOW
///    `home` and filesystem root (`/`). Returns `None` when no safe git repository root is found.
#[must_use]
pub fn resolve_default_repo_dir(
    configured: Option<&Path>,
    cwd: Option<&Path>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(dir) = configured {
        return Some(dir.to_path_buf());
    }
    let start = cwd?;
    if !start.is_dir() {
        return None;
    }
    let canon_home = home.map(canonical_or_raw);
    let mut cur = canonical_or_raw(start);
    loop {
        cur.parent()?;
        if canon_home.as_ref().is_some_and(|h| *h == cur) {
            return None;
        }
        if cur.join(".git").exists() {
            return Some(cur);
        }
        cur = cur.parent()?.to_path_buf();
    }
}
