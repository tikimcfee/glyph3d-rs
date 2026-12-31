//! Repository filesystem walking and file filtering.

use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rayon::prelude::*;

use super::ignore::IgnoreScope;

/// Per-file read cap. Doubles as the ordinal-wall guard (2^24 B = 16 MiB).
pub const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;

pub const SKIP_DIRS: &[&str] = &[
    ".git",
    ".svn",
    ".hg",
    "node_modules",
    "target",
    ".pixi",
    "dist",
    "build",
    "out",
    ".next",
    ".nuxt",
    ".cache",
    "coverage",
    "__pycache__",
    ".idea",
    ".vscode",
    ".turbo",
    ".vercel",
    "tmp",
    "temp",
];

pub const SOURCE_EXTENSIONS: &[&str] = &[
    "rs", "js", "jsx", "ts", "tsx", "mjs", "cjs", "go", "py", "mojo", "c", "h", "cpp", "hpp", "cc",
    "hh", "cs", "java", "kt", "swift", "rb", "md", "markdown", "json", "jsonc", "toml", "yaml",
    "yml", "xml", "wgsl", "glsl", "vert", "frag", "metal", "css", "scss", "html", "htm", "sh",
    "bash", "zsh", "fish", "lock", "txt", "sql", "lua", "zig", "ex", "exs", "hs", "ml", "clj",
    "scala", "php", "pl", "r", "jl", "nim", "d", "vue", "svelte",
];

/// Stack-only O(1) case-insensitive check matching [`SOURCE_EXTENSIONS`] with zero heap allocation.
#[inline]
fn is_source_extension(ext: &str) -> bool {
    let bytes = ext.as_bytes();
    let len = bytes.len();
    if len == 0 || len > 8 {
        return false;
    }
    let mut lower = [0u8; 8];
    for (dst, &src) in lower[..len].iter_mut().zip(bytes) {
        *dst = src.to_ascii_lowercase();
    }
    matches!(
        &lower[..len],
        b"rs"
            | b"js"
            | b"jsx"
            | b"ts"
            | b"tsx"
            | b"mjs"
            | b"cjs"
            | b"go"
            | b"py"
            | b"mojo"
            | b"c"
            | b"h"
            | b"cpp"
            | b"hpp"
            | b"cc"
            | b"hh"
            | b"cs"
            | b"java"
            | b"kt"
            | b"swift"
            | b"rb"
            | b"md"
            | b"markdown"
            | b"json"
            | b"jsonc"
            | b"toml"
            | b"yaml"
            | b"yml"
            | b"xml"
            | b"wgsl"
            | b"glsl"
            | b"vert"
            | b"frag"
            | b"metal"
            | b"css"
            | b"scss"
            | b"html"
            | b"htm"
            | b"sh"
            | b"bash"
            | b"zsh"
            | b"fish"
            | b"lock"
            | b"txt"
            | b"sql"
            | b"lua"
            | b"zig"
            | b"ex"
            | b"exs"
            | b"hs"
            | b"ml"
            | b"clj"
            | b"scala"
            | b"php"
            | b"pl"
            | b"r"
            | b"jl"
            | b"nim"
            | b"d"
            | b"vue"
            | b"svelte"
    )
}

/// Fast jump-table match equivalent to `SKIP_DIRS.contains(&name)`.
#[inline]
fn is_skip_dir(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | ".svn"
            | ".hg"
            | "node_modules"
            | "target"
            | ".pixi"
            | "dist"
            | "build"
            | "out"
            | ".next"
            | ".nuxt"
            | ".cache"
            | "coverage"
            | "__pycache__"
            | ".idea"
            | ".vscode"
            | ".turbo"
            | ".vercel"
            | "tmp"
            | "temp"
    )
}

#[inline]
fn join_rel(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        let mut s = String::with_capacity(prefix.len() + 1 + name.len());
        s.push_str(prefix);
        s.push('/');
        s.push_str(name);
        s
    }
}

struct WalkCtx<'a> {
    root: &'a Path,
    limits: Option<RepoWalkLimits>,
    respect_gitignore: bool,
    aborted: AtomicBool,
    dirs_visited: AtomicUsize,
    source_files: AtomicUsize,
    source_bytes: AtomicU64,
    skipped_large: AtomicUsize,
    error: Mutex<Option<RepoWalkError>>,
    batches: Mutex<Vec<Vec<(String, PathBuf)>>>,
}

impl WalkCtx<'_> {
    fn set_error(&self, err: RepoWalkError) {
        self.aborted.store(true, Ordering::Relaxed);
        let mut guard = self.error.lock().expect("walk error mutex poisoned");
        if guard.is_none() {
            *guard = Some(err);
        }
    }
}

#[inline]
fn leaf_from_rel<'a>(rel_prefix: &str, rel: &'a str) -> &'a str {
    if rel_prefix.is_empty() {
        rel
    } else {
        &rel[rel_prefix.len() + 1..]
    }
}

fn walk_dir_task<'scope>(
    scope: &rayon::Scope<'scope>,
    ctx: &'scope WalkCtx<'scope>,
    mut dir: PathBuf,
    mut rel_prefix: String,
    mut active_ignore: Option<Arc<IgnoreScope>>,
) {
    let mut local_candidates: Vec<(String, PathBuf)> = Vec::new();
    let mut scratch = String::new();
    let mut raw_dirs: Vec<(String, PathBuf)> = Vec::new();
    let mut raw_files: Vec<(String, PathBuf, Option<std::fs::DirEntry>)> = Vec::new();
    let mut subdirs: Vec<(PathBuf, String)> = Vec::new();
    loop {
        if ctx.aborted.load(Ordering::Relaxed) {
            break;
        }
        let rd = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            Err(_) => break,
        };
        let dirs_now = ctx.dirs_visited.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(lim) = ctx.limits {
            if dirs_now > lim.max_dirs {
                ctx.set_error(RepoWalkError::TooManyDirs {
                    path: ctx.root.to_path_buf(),
                    dirs_visited: lim.max_dirs + 1,
                    max_dirs: lim.max_dirs,
                });
                break;
            }
        }

        raw_dirs.clear();
        raw_files.clear();
        subdirs.clear();
        let mut has_git = false;
        let mut has_gitignore = false;
        let mut has_ignore = false;

        for entry in rd.flatten() {
            if ctx.aborted.load(Ordering::Relaxed) {
                break;
            }
            let file_name_os = entry.file_name();
            let Some(name) = file_name_os.to_str() else {
                continue;
            };
            if ctx.respect_gitignore {
                match name {
                    ".git" => {
                        if let Ok(ft) = entry.file_type() {
                            if ft.is_dir() || ft.is_file() || ft.is_symlink() {
                                has_git = true;
                            }
                        }
                        continue;
                    }
                    ".gitignore" => {
                        if let Ok(ft) = entry.file_type() {
                            if ft.is_file() || ft.is_symlink() {
                                has_gitignore = true;
                            }
                        }
                        continue;
                    }
                    ".ignore" => {
                        if let Ok(ft) = entry.file_type() {
                            if ft.is_file() || ft.is_symlink() {
                                has_ignore = true;
                            }
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            if name.starts_with('.') && name != ".github" {
                continue;
            }
            let ft = match entry.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            if ft.is_dir() {
                if is_skip_dir(name) {
                    continue;
                }
                raw_dirs.push((join_rel(&rel_prefix, name), entry.path()));
            } else if ft.is_file() {
                let Some((_, ext)) = name.rsplit_once('.') else {
                    continue;
                };
                if !is_source_extension(ext) {
                    continue;
                }
                let path_for_file = entry.path();
                let kept_entry = ctx.limits.is_some().then_some(entry);
                raw_files.push((join_rel(&rel_prefix, name), path_for_file, kept_entry));
            }
        }

        if ctx.aborted.load(Ordering::Relaxed) {
            break;
        }

        if ctx.respect_gitignore && (has_git || has_gitignore || has_ignore) {
            active_ignore = IgnoreScope::load_dir(
                active_ignore,
                &dir,
                &rel_prefix,
                has_git,
                has_gitignore,
                has_ignore,
            );
        }

        for (rel, path) in raw_dirs.drain(..) {
            if let Some(ig) = active_ignore.as_deref() {
                let name = leaf_from_rel(&rel_prefix, &rel);
                if ig.is_ignored_entry(&rel_prefix, name, true, &mut scratch) {
                    continue;
                }
            }
            subdirs.push((path, rel));
        }

        for (rel, path, entry) in raw_files.drain(..) {
            if ctx.aborted.load(Ordering::Relaxed) {
                break;
            }
            if let Some(ig) = active_ignore.as_deref() {
                let name = leaf_from_rel(&rel_prefix, &rel);
                if ig.is_ignored_entry(&rel_prefix, name, false, &mut scratch) {
                    continue;
                }
            }
            if let Some(lim) = ctx.limits {
                let Ok(meta) = entry
                    .as_ref()
                    .map_or_else(|| std::fs::metadata(&path), std::fs::DirEntry::metadata)
                else {
                    continue;
                };
                let len = meta.len();
                if len > MAX_FILE_BYTES {
                    ctx.skipped_large.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let files_now = ctx.source_files.fetch_add(1, Ordering::Relaxed) + 1;
                let bytes_now = ctx
                    .source_bytes
                    .fetch_add(len, Ordering::Relaxed)
                    .saturating_add(len);
                if files_now > lim.max_files {
                    ctx.set_error(RepoWalkError::TooManyFiles {
                        path: ctx.root.to_path_buf(),
                        source_files: lim.max_files + 1,
                        max_files: lim.max_files,
                    });
                    break;
                }
                if bytes_now > lim.max_bytes {
                    ctx.set_error(RepoWalkError::TooManyBytes {
                        path: ctx.root.to_path_buf(),
                        source_bytes: bytes_now,
                        max_bytes: lim.max_bytes,
                    });
                    break;
                }
            }
            local_candidates.push((rel, path));
        }

        if ctx.aborted.load(Ordering::Relaxed) {
            break;
        }
        let Some((next_dir, next_rel)) = subdirs.pop() else {
            break;
        };
        for (sub_dir, sub_rel) in subdirs.drain(..) {
            let child_ignore = active_ignore.clone();
            scope.spawn(move |s| walk_dir_task(s, ctx, sub_dir, sub_rel, child_ignore));
        }
        dir = next_dir;
        rel_prefix = next_rel;
    }

    if !local_candidates.is_empty() && !ctx.aborted.load(Ordering::Relaxed) {
        ctx.batches
            .lock()
            .expect("walk batches mutex poisoned")
            .push(local_candidates);
    }
}

use glyph_scene_data::layout_types::RepoFile;

/// Upper bounds enforced during a single-pass bounded repository walk
/// ([`walk_repo_with_limits`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepoWalkLimits {
    /// Maximum matching source files accepted (enforced before reading file contents).
    pub max_files: usize,
    /// Maximum total source bytes accepted (enforced before reading file contents).
    pub max_bytes: u64,
    /// Maximum directories visited during traversal.
    pub max_dirs: usize,
}

/// Typed error returned by [`walk_repo_with_limits`] when a target path is not a directory
/// or exceeds [`RepoWalkLimits`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepoWalkError {
    NotADirectory {
        path: PathBuf,
    },
    TooManyDirs {
        path: PathBuf,
        dirs_visited: usize,
        max_dirs: usize,
    },
    TooManyFiles {
        path: PathBuf,
        source_files: usize,
        max_files: usize,
    },
    TooManyBytes {
        path: PathBuf,
        source_bytes: u64,
        max_bytes: u64,
    },
}

impl fmt::Display for RepoWalkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotADirectory { path } => {
                write!(f, "repo scene path is not a directory: {}", path.display())
            }
            Self::TooManyDirs { path, max_dirs, .. } => write!(
                f,
                "repo '{}' exceeds preflight limit (>{max_dirs} directories) — open a narrower repository subdirectory",
                path.display()
            ),
            Self::TooManyFiles {
                path, max_files, ..
            } => write!(
                f,
                "repo '{}' exceeds preflight limit (>{max_files} source files) — open a narrower repository subdirectory",
                path.display()
            ),
            Self::TooManyBytes {
                path, max_bytes, ..
            } => {
                if *max_bytes >= 1024 * 1024 {
                    let max_mib = max_bytes / (1024 * 1024);
                    write!(
                        f,
                        "repo '{}' exceeds preflight limit (>{max_mib} MiB of source text) — open a narrower repository subdirectory",
                        path.display()
                    )
                } else {
                    write!(
                        f,
                        "repo '{}' exceeds preflight limit (>{max_bytes} B of source text) — open a narrower repository subdirectory",
                        path.display()
                    )
                }
            }
        }
    }
}

impl std::error::Error for RepoWalkError {}

#[derive(Clone, Debug)]
pub struct WalkResult {
    pub files: Vec<RepoFile>,
    pub total_bytes: usize,
    pub skipped_large: usize,
    pub skipped_non_utf8: usize,
    pub dirs_visited: usize,
    /// The walk's own wall time, measured where the walk happens. The load's
    /// `walk` stat reads THIS — the old span inside `load_repo_from_walk`
    /// timed nothing (the walk arrives already done), which is why it printed
    /// 0.000s on corpora that take real milliseconds to read.
    pub walk_dur: std::time::Duration,
}

impl WalkResult {
    /// The in-memory walk: content the CALLER owns (P1-live — the seam's
    /// envelope bytes), not a directory. There are no skip semantics to
    /// report — the caller already decided what exists — so the counters are
    /// zero and `dirs_visited` is 1 (the notional root).
    pub fn from_files(files: Vec<RepoFile>) -> WalkResult {
        let total_bytes = files.iter().map(|f| f.bytes.len()).sum();
        WalkResult {
            files,
            total_bytes,
            skipped_large: 0,
            skipped_non_utf8: 0,
            dirs_visited: 1,
            walk_dur: std::time::Duration::ZERO,
        }
    }
}

/// Configuration for [`walk_repo_with_options`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepoWalkOptions {
    /// Optional single-pass discovery bounds.
    pub limits: Option<RepoWalkLimits>,
    /// Whether to honor scoped `.git/info/exclude`, `.gitignore`, and `.ignore`
    /// rules during traversal, pruning ignored directories before descending
    /// (default: `true`).
    pub respect_gitignore: bool,
}

impl Default for RepoWalkOptions {
    fn default() -> Self {
        Self {
            limits: None,
            respect_gitignore: true,
        }
    }
}

/// Recursive walk, deterministic order (files sorted by relative path).
///
/// Honors scoped `.git/info/exclude`, `.gitignore`, and `.ignore` rules rooted at
/// `root` (in addition to [`SKIP_DIRS`]), pruning ignored directories before
/// descending.
pub fn walk_repo(root: &Path) -> WalkResult {
    walk_repo_with_options(root, RepoWalkOptions::default())
        .expect("unbounded walk_repo never returns RepoWalkError")
}

/// Single-pass bounded recursive walk: enforces [`RepoWalkLimits`] during directory
/// discovery (aborting immediately before reading file contents if any limit is exceeded),
/// then reads and validates UTF-8 across the discovered candidates in parallel with Rayon.
///
/// Eliminates the redundant preflight-walk + full-walk double filesystem traversal while
/// preserving identical file filtering, `.gitignore` pruning, sorting, and `MAX_FILE_BYTES`
/// skip semantics as [`walk_repo`].
pub fn walk_repo_with_limits(
    root: &Path,
    limits: RepoWalkLimits,
) -> Result<WalkResult, RepoWalkError> {
    walk_repo_with_options(
        root,
        RepoWalkOptions {
            limits: Some(limits),
            ..Default::default()
        },
    )
}

/// Recursive parallel repository walk with explicit [`RepoWalkOptions`].
pub fn walk_repo_with_options(
    root: &Path,
    options: RepoWalkOptions,
) -> Result<WalkResult, RepoWalkError> {
    let _sp = tracing::info_span!("repo.walk", root = %root.display()).entered();
    let t0 = std::time::Instant::now();
    if options.limits.is_some() && !root.is_dir() {
        return Err(RepoWalkError::NotADirectory {
            path: root.to_path_buf(),
        });
    }

    let ctx = WalkCtx {
        root,
        limits: options.limits,
        respect_gitignore: options.respect_gitignore,
        aborted: AtomicBool::new(false),
        dirs_visited: AtomicUsize::new(0),
        source_files: AtomicUsize::new(0),
        source_bytes: AtomicU64::new(0),
        skipped_large: AtomicUsize::new(0),
        error: Mutex::new(None),
        batches: Mutex::new(Vec::new()),
    };

    rayon::scope(|s| {
        walk_dir_task(s, &ctx, root.to_path_buf(), String::new(), None);
    });

    if let Some(err) = ctx.error.into_inner().expect("walk error mutex poisoned") {
        return Err(err);
    }

    let dirs_visited = ctx.dirs_visited.load(Ordering::Relaxed);
    let skipped_large_discovery = ctx.skipped_large.load(Ordering::Relaxed);
    let batches = ctx
        .batches
        .into_inner()
        .expect("walk batches mutex poisoned");
    let total_candidates: usize = batches.iter().map(Vec::len).sum();
    let mut candidates: Vec<(String, PathBuf)> = Vec::with_capacity(total_candidates);
    for mut batch in batches {
        candidates.append(&mut batch);
    }
    candidates.par_sort_unstable_by(|a, b| a.0.cmp(&b.0));

    enum CandidateReadResult {
        File(RepoFile),
        SkippedLarge,
        SkippedNonUtf8,
        Error,
    }

    let read_results: Vec<CandidateReadResult> = candidates
        .into_par_iter()
        .map(|(rel, path)| {
            let Ok(file) = std::fs::File::open(&path) else {
                return CandidateReadResult::Error;
            };
            let hint_len = match file.metadata() {
                Ok(meta) => {
                    let len = meta.len();
                    if len > MAX_FILE_BYTES {
                        return CandidateReadResult::SkippedLarge;
                    }
                    len as usize
                }
                Err(_) => return CandidateReadResult::Error,
            };
            let mut bytes = Vec::with_capacity(hint_len.saturating_add(1));
            if file
                .take(MAX_FILE_BYTES + 1)
                .read_to_end(&mut bytes)
                .is_err()
            {
                return CandidateReadResult::Error;
            }
            if bytes.len() as u64 > MAX_FILE_BYTES {
                return CandidateReadResult::SkippedLarge;
            }
            if simdutf8::basic::from_utf8(&bytes).is_err() {
                return CandidateReadResult::SkippedNonUtf8;
            }
            let newline_count = memchr::memchr_iter(b'\n', &bytes).count();
            let dir = rel
                .rsplit_once('/')
                .map(|(d, _)| d.to_string())
                .unwrap_or_default();
            CandidateReadResult::File(RepoFile {
                rel_path: rel,
                dir,
                bytes,
                newline_count,
            })
        })
        .collect();

    let mut files = Vec::with_capacity(read_results.len());
    let mut total_bytes = 0usize;
    let mut skipped_large = skipped_large_discovery;
    let mut skipped_non_utf8 = 0usize;
    for res in read_results {
        match res {
            CandidateReadResult::File(f) => {
                total_bytes += f.bytes.len();
                files.push(f);
            }
            CandidateReadResult::SkippedLarge => {
                skipped_large += 1;
            }
            CandidateReadResult::SkippedNonUtf8 => {
                skipped_non_utf8 += 1;
            }
            CandidateReadResult::Error => {}
        }
    }
    Ok(WalkResult {
        files,
        total_bytes,
        skipped_large,
        skipped_non_utf8,
        dirs_visited,
        walk_dur: t0.elapsed(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "glyph_walk_test_{label}_{}_{id}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }
    }

    impl std::ops::Deref for TempDir {
        type Target = Path;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl AsRef<Path> for TempDir {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn walk_repo_with_limits_matches_unbounded_walk_repo_identically() {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../native/fixtures/g-pick-repo");
        let unbounded = walk_repo(&fixture);
        let bounded = walk_repo_with_limits(
            &fixture,
            RepoWalkLimits {
                max_files: 1000,
                max_bytes: 64 * 1024 * 1024,
                max_dirs: 1000,
            },
        )
        .expect("generous limits must succeed");

        assert_eq!(bounded.dirs_visited, unbounded.dirs_visited);
        assert_eq!(bounded.total_bytes, unbounded.total_bytes);
        assert_eq!(bounded.skipped_large, unbounded.skipped_large);
        assert_eq!(bounded.skipped_non_utf8, unbounded.skipped_non_utf8);
        assert_eq!(bounded.files.len(), unbounded.files.len());
        for (a, b) in bounded.files.iter().zip(&unbounded.files) {
            assert_eq!(a.rel_path, b.rel_path);
            assert_eq!(a.dir, b.dir);
            assert_eq!(a.bytes, b.bytes);
            assert_eq!(a.newline_count, b.newline_count);
        }
    }

    #[test]
    fn walk_repo_with_limits_enforces_dir_file_byte_and_not_dir_bounds() {
        let root = TempDir::new("bounds");
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap(); // skipped by SKIP_DIRS
        std::fs::write(root.join("target/ignored.rs"), "fn ignored() {}\n").unwrap();
        std::fs::write(root.join("one.rs"), "fn one() {}\n").unwrap(); // 12 B
        std::fs::write(root.join("a/two.rs"), "fn two() {}\n").unwrap(); // 12 B
        std::fs::write(root.join("a/b/three.rs"), "fn three() {}\n").unwrap(); // 14 B
        std::fs::write(root.join("a/bin.rs"), [0xFF, 0xFE, 0xFD]).unwrap(); // non-UTF-8 (3 B)

        // Not a directory.
        let err = walk_repo_with_limits(
            &root.join("one.rs"),
            RepoWalkLimits {
                max_files: 10,
                max_bytes: 1024,
                max_dirs: 10,
            },
        )
        .unwrap_err();
        assert!(matches!(err, RepoWalkError::NotADirectory { .. }));

        // Exceeds max_dirs (root, a, a/b = 3 dirs).
        let err = walk_repo_with_limits(
            &root,
            RepoWalkLimits {
                max_files: 10,
                max_bytes: 1024,
                max_dirs: 2,
            },
        )
        .unwrap_err();
        assert!(matches!(
            err,
            RepoWalkError::TooManyDirs {
                dirs_visited: 3,
                max_dirs: 2,
                ..
            }
        ));

        // Exceeds max_files (4 matching .rs files including bin.rs; target/ignored.rs skipped).
        let err = walk_repo_with_limits(
            &root,
            RepoWalkLimits {
                max_files: 3,
                max_bytes: 1024,
                max_dirs: 10,
            },
        )
        .unwrap_err();
        assert!(matches!(
            err,
            RepoWalkError::TooManyFiles {
                source_files: 4,
                max_files: 3,
                ..
            }
        ));

        // Exceeds max_bytes (12 + 12 + 14 + 3 = 41 B > 30 B).
        let err = walk_repo_with_limits(
            &root,
            RepoWalkLimits {
                max_files: 10,
                max_bytes: 30,
                max_dirs: 10,
            },
        )
        .unwrap_err();
        assert!(matches!(
            err,
            RepoWalkError::TooManyBytes { max_bytes: 30, .. }
        ));

        // Exact limits pass and skip non-UTF-8 cleanly.
        let ok = walk_repo_with_limits(
            &root,
            RepoWalkLimits {
                max_files: 4,
                max_bytes: 41,
                max_dirs: 3,
            },
        )
        .expect("exact limits must succeed");
        assert_eq!(ok.dirs_visited, 3);
        assert_eq!(ok.files.len(), 3);
        assert_eq!(ok.skipped_non_utf8, 1);
    }

    #[test]
    fn stack_extension_and_skip_dir_matchers_equal_canonical_tables() {
        for &ext in SOURCE_EXTENSIONS {
            assert!(is_source_extension(ext), "missed lowercase {ext:?}");
            assert!(
                is_source_extension(&ext.to_ascii_uppercase()),
                "missed uppercase {ext:?}"
            );
        }
        for bad in ["", "png", "bin", "wasm", "markdown2", "rs ", "r\0"] {
            assert!(!is_source_extension(bad), "unexpected match for {bad:?}");
        }
        for &dir in SKIP_DIRS {
            assert!(is_skip_dir(dir), "missed skip dir {dir:?}");
        }
        for keep in ["src", "crates", ".github", "native", "tools", "docs"] {
            assert!(!is_skip_dir(keep), "unexpectedly skipped {keep:?}");
        }
    }

    #[test]
    fn parallel_walk_is_deterministic_across_branching_dirs_and_mixed_case_exts() {
        let root = TempDir::new("parallel_det");
        for d in [
            "alpha/sub1",
            "alpha/sub2",
            "beta/nested/deep",
            ".github/workflows",
            ".hidden",
            "node_modules/pkg",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("README.MD"), "# Title\n").unwrap();
        std::fs::write(root.join("alpha/sub1/a.RS"), "fn a() {}\n").unwrap();
        std::fs::write(root.join("alpha/sub2/b.wgsl"), "@vertex fn v() {}\n").unwrap();
        std::fs::write(root.join("beta/nested/deep/c.Markdown"), "deep\n").unwrap();
        std::fs::write(root.join(".github/workflows/ci.YML"), "name: ci\n").unwrap();
        std::fs::write(root.join(".hidden/secret.rs"), "hidden\n").unwrap();
        std::fs::write(root.join("node_modules/pkg/index.js"), "ignored\n").unwrap();
        std::fs::write(root.join("alpha/logo.png"), [0x89, b'P', b'N', b'G']).unwrap();

        let expected = [
            ".github/workflows/ci.YML",
            "README.MD",
            "alpha/sub1/a.RS",
            "alpha/sub2/b.wgsl",
            "beta/nested/deep/c.Markdown",
        ];
        for _ in 0..4 {
            let w = walk_repo(&root);
            let paths: Vec<&str> = w.files.iter().map(|f| f.rel_path.as_str()).collect();
            assert_eq!(paths, expected);
            assert_eq!(w.dirs_visited, 9);
            let b = walk_repo_with_limits(
                &root,
                RepoWalkLimits {
                    max_files: 100,
                    max_bytes: 1024 * 1024,
                    max_dirs: 100,
                },
            )
            .expect("bounded walk succeeds");
            let b_paths: Vec<&str> = b.files.iter().map(|f| f.rel_path.as_str()).collect();
            assert_eq!(b_paths, expected);
            assert_eq!(b.dirs_visited, w.dirs_visited);
        }
    }

    #[test]
    fn walk_repo_respects_gitignore_nested_dot_ignore_and_git_exclude() {
        let root = TempDir::new("gitignore_full");
        for d in [
            ".git/info",
            "excluded_dir/deep",
            "ignored_dir/deep",
            "selective",
            "sub/sub_drop/deep",
            "sub/deeper",
            "sub/local_glob",
            "a/x/y",
            "b/a",
            "spaced ",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }

        // .git/info/exclude (lowest tier)
        std::fs::write(
            root.join(".git/info/exclude"),
            "*.sql\nexcluded_dir/\n*.excl_overridden\n",
        )
        .unwrap();
        // root .gitignore (overrides .git/info/exclude)
        std::fs::write(
            root.join(".gitignore"),
            "# root gitignore\n\
             *.txt   \n\
             !keep.txt\n\
             !override.sql\n\
             /root_only.rs\n\
             ignored_dir/\n\
             !ignored_dir/ghost.rs\n\
             selective/*\n\
             !selective/keep.rs\n\
             **/deep_drop.py\n\
             a/**/skip.rs\n\
             log[0-9].md\n\
             \\#hash.rs\n\
             \\!bang.rs\n\
             spaced\\    \n",
        )
        .unwrap();
        // root .ignore (highest tier: overrides both root and nested .gitignore)
        std::fs::write(
            root.join(".ignore"),
            "!dot_ignore_keep.txt\nignore_only.rs\n",
        )
        .unwrap();
        // nested sub/.gitignore (scoped to sub/)
        std::fs::write(
            root.join("sub/.gitignore"),
            "!sub_keep.txt\n\
             dot_ignore_keep.txt\n\
             /sub_local.rs\n\
             sub_drop/\n\
             local_glob/*.rs\n",
        )
        .unwrap();
        // nested sub/.ignore (overrides root .ignore inside sub/)
        std::fs::write(root.join("sub/.ignore"), "!ignore_only.rs\n").unwrap();

        let files = [
            ("excluded_dir/deep/x.rs", "excluded dir\n"),
            ("ignored_dir/ghost.rs", "cannot resurface\n"),
            ("ignored_dir/deep/y.rs", "pruned\n"),
            ("drop.sql", "select 1;\n"),
            ("override.sql", "select 2;\n"),
            ("drop.txt", "dropped\n"),
            ("keep.txt", "kept\n"),
            ("root_only.rs", "root ignored\n"),
            ("sub/root_only.rs", "nested kept\n"),
            ("selective/drop.rs", "dropped\n"),
            ("selective/keep.rs", "kept\n"),
            ("deep_drop.py", "dropped\n"),
            ("sub/deeper/deep_drop.py", "dropped\n"),
            ("a/skip.rs", "dropped\n"),
            ("a/x/y/skip.rs", "dropped\n"),
            ("a/x/y/keep.rs", "kept\n"),
            ("b/a/skip.rs", "kept because a/**/skip.rs is anchored\n"),
            ("log3.md", "dropped\n"),
            ("loga.md", "kept\n"),
            ("#hash.rs", "dropped escaped hash\n"),
            ("!bang.rs", "dropped escaped bang\n"),
            (
                "spaced /inside.rs",
                "pruned dir with escaped trailing space\n",
            ),
            ("ignore_only.rs", "ignored by root .ignore\n"),
            ("sub/ignore_only.rs", "kept by sub/.ignore\n"),
            (
                "sub/dot_ignore_keep.txt",
                "root .ignore beats sub/.gitignore\n",
            ),
            ("sub/sub_keep.txt", "kept by sub/.gitignore\n"),
            ("sub/sub_local.rs", "ignored anchored to sub/\n"),
            (
                "sub/deeper/sub_local.rs",
                "kept because /sub_local.rs is anchored to sub/\n",
            ),
            ("sub/sub_drop/deep/never.rs", "pruned by sub/.gitignore\n"),
            ("sub/local_glob/a.rs", "ignored by sub local_glob/*.rs\n"),
            ("sub/local_glob/a.py", "kept\n"),
        ];
        for (rel, body) in files {
            std::fs::write(root.join(rel), body).unwrap();
        }

        let respected = walk_repo(&root);
        let paths: Vec<&str> = respected
            .files
            .iter()
            .map(|f| f.rel_path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![
                "a/x/y/keep.rs",
                "b/a/skip.rs",
                "keep.txt",
                "loga.md",
                "override.sql",
                "selective/keep.rs",
                "sub/deeper/sub_local.rs",
                "sub/dot_ignore_keep.txt",
                "sub/ignore_only.rs",
                "sub/local_glob/a.py",
                "sub/root_only.rs",
                "sub/sub_keep.txt",
            ]
        );

        // Verify ignored directories were pruned BEFORE descending:
        // Visited dirs: root, selective, sub, sub/deeper, sub/local_glob, a, a/x, a/x/y, b, b/a = 10.
        // Excluded: excluded_dir (+deep), ignored_dir (+deep), sub/sub_drop (+deep), "spaced " = 7 pruned dirs!
        assert_eq!(respected.dirs_visited, 10);

        // With respect_gitignore = false, all 31 source files and 17 non-.git dirs are walked.
        let unfiltered = walk_repo_with_options(
            &root,
            RepoWalkOptions {
                limits: None,
                respect_gitignore: false,
            },
        )
        .expect("unfiltered walk succeeds");
        assert_eq!(unfiltered.files.len(), files.len());
        assert_eq!(unfiltered.dirs_visited, 17);
    }

    #[test]
    fn walk_repo_prunes_ignored_dir_and_descends_negated_dir_before_limits() {
        let root = TempDir::new("dir_pruning");
        std::fs::create_dir_all(root.join("pruned_gen/sub1/sub2")).unwrap();
        std::fs::create_dir_all(root.join("reopened_gen")).unwrap();
        std::fs::write(root.join("root.rs"), "fn root() {}\n").unwrap();
        for i in 0..20 {
            std::fs::write(
                root.join(format!("pruned_gen/sub1/sub2/f{i}.rs")),
                "fn pruned() {}\n",
            )
            .unwrap();
        }
        std::fs::write(root.join("pruned_gen/keep.rs"), "fn ghost() {}\n").unwrap();
        std::fs::write(root.join("reopened_gen/keep.rs"), "fn ok() {}\n").unwrap();
        std::fs::write(root.join("reopened_gen/drop.txt"), "ignored\n").unwrap();
        std::fs::write(
            root.join(".gitignore"),
            "pruned_gen/\n\
             !pruned_gen/keep.rs\n\
             reopened_gen/\n\
             !reopened_gen/\n\
             reopened_gen/*.txt\n",
        )
        .unwrap();

        // Tight limits (only 2 dirs: root + reopened_gen, 2 files: root.rs + reopened_gen/keep.rs)
        // must succeed because pruned_gen/ is pruned before descending and before limit accounting.
        let walked = walk_repo_with_limits(
            &root,
            RepoWalkLimits {
                max_dirs: 2,
                max_files: 2,
                max_bytes: 1024,
            },
        )
        .expect("pruned directory must not trip RepoWalkLimits");
        let paths: Vec<&str> = walked.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert_eq!(paths, vec!["reopened_gen/keep.rs", "root.rs"]);
        assert_eq!(walked.dirs_visited, 2);
    }

    #[test]
    fn walk_repo_handles_worktree_git_file_non_git_dir_and_symlinks() {
        let root = TempDir::new("worktree_and_symlinks");

        // Linked worktree layout: common .git dir + worktree .git pointer file.
        let common_git = root.join("main/.git");
        let wt_gitdir = common_git.join("worktrees/wt");
        let wt = root.join("wt");
        std::fs::create_dir_all(common_git.join("info")).unwrap();
        std::fs::create_dir_all(&wt_gitdir).unwrap();
        std::fs::create_dir_all(wt.join("src")).unwrap();
        std::fs::write(common_git.join("info/exclude"), "*.sql\n").unwrap();
        std::fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();
        std::fs::write(wt.join("src/keep.rs"), "fn keep() {}\n").unwrap();
        std::fs::write(wt.join("src/drop.sql"), "select 1;\n").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // Self-referential dir symlink + broken symlink must never loop or panic.
            symlink(&wt, wt.join("src/loop_link")).unwrap();
            symlink(wt.join("does_not_exist.rs"), wt.join("src/broken.rs")).unwrap();
        }

        let w = walk_repo(&wt);
        let paths: Vec<&str> = w.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert_eq!(paths, vec!["src/keep.rs"]);

        // Non-git directory with only .gitignore still applies .gitignore cleanly.
        let non_git = root.join("plain");
        std::fs::create_dir_all(&non_git).unwrap();
        std::fs::write(non_git.join(".gitignore"), "ignored.rs\n").unwrap();
        std::fs::write(non_git.join("ignored.rs"), "fn no() {}\n").unwrap();
        std::fs::write(non_git.join("kept.rs"), "fn yes() {}\n").unwrap();
        let w2 = walk_repo(&non_git);
        let paths2: Vec<&str> = w2.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert_eq!(paths2, vec!["kept.rs"]);
    }

    #[test]
    fn walk_repo_fixtures_walk_identically_with_and_without_gitignore() {
        let fixtures_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../native/fixtures");
        for name in [
            "g-pick-repo",
            "g-cluster-repo",
            "cubecl-fork",
            "tab-stops",
            "library-tree",
        ] {
            let dir = fixtures_root.join(name);
            let with_ig = walk_repo(&dir);
            let without_ig = walk_repo_with_options(
                &dir,
                RepoWalkOptions {
                    limits: None,
                    respect_gitignore: false,
                },
            )
            .expect("fixture walk succeeds");
            assert!(
                !with_ig.files.is_empty(),
                "fixture {name} must yield source files"
            );
            assert_eq!(with_ig.dirs_visited, without_ig.dirs_visited, "{name}");
            assert_eq!(with_ig.total_bytes, without_ig.total_bytes, "{name}");
            let a: Vec<&str> = with_ig.files.iter().map(|f| f.rel_path.as_str()).collect();
            let b: Vec<&str> = without_ig
                .files
                .iter()
                .map(|f| f.rel_path.as_str())
                .collect();
            assert_eq!(a, b, "fixture {name} paths must match identically");
        }
    }

    #[test]
    fn parallel_walk_determinism_with_nested_gitignores() {
        let root = TempDir::new("parallel_nested_ig");
        std::fs::write(root.join(".gitignore"), "*.tmp\n*.txt\n").unwrap();
        for branch in 0..8 {
            let bdir = root.join(format!("branch_{branch}"));
            std::fs::create_dir_all(bdir.join("deep/gen")).unwrap();
            std::fs::create_dir_all(bdir.join("deep/keep")).unwrap();
            std::fs::write(
                bdir.join(".gitignore"),
                if branch % 2 == 0 {
                    "gen/\n!note.txt\n"
                } else {
                    "gen/\n"
                },
            )
            .unwrap();
            std::fs::write(bdir.join("deep/gen/skip.rs"), "fn skip() {}\n").unwrap();
            std::fs::write(bdir.join("deep/keep/mod.rs"), "fn ok() {}\n").unwrap();
            std::fs::write(bdir.join("deep/keep/note.txt"), "hi\n").unwrap();
        }

        let baseline = walk_repo(&root);
        let baseline_paths: Vec<String> =
            baseline.files.iter().map(|f| f.rel_path.clone()).collect();
        assert_eq!(baseline_paths.len(), 12); // 8 mod.rs + 4 even-branch note.txt
        for _ in 0..8 {
            let run = walk_repo(&root);
            let paths: Vec<String> = run.files.iter().map(|f| f.rel_path.clone()).collect();
            assert_eq!(paths, baseline_paths);
            assert_eq!(run.dirs_visited, baseline.dirs_visited);
        }
    }

    #[cfg(unix)]
    #[test]
    fn walk_repo_skips_fifo_ignore_and_git_pointer_files_without_blocking() {
        use std::os::unix::fs::symlink;
        use std::process::Command;
        use std::sync::mpsc;
        use std::time::Duration;

        let root = TempDir::new("fifo_no_hang");
        let fifo_gitignore = root.join(".gitignore");
        let status = match Command::new("mkfifo").arg(&fifo_gitignore).status() {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => panic!("failed to invoke mkfifo: {e}"),
        };
        assert!(status.success(), "mkfifo .gitignore failed");

        // Also cover symlinked `.ignore` -> FIFO and a `.git` worktree pointer whose `commondir`
        // and `info/exclude` are FIFOs, plus a directory named `.gitignore` in a subdir.
        let hidden_fifo = root.join("pipe_target");
        assert!(Command::new("mkfifo")
            .arg(&hidden_fifo)
            .status()
            .unwrap()
            .success());
        symlink(&hidden_fifo, root.join(".ignore")).unwrap();

        let fake_gitdir = root.join("wt_gitdir");
        std::fs::create_dir_all(fake_gitdir.join("info")).unwrap();
        assert!(Command::new("mkfifo")
            .arg(fake_gitdir.join("commondir"))
            .status()
            .unwrap()
            .success());
        assert!(Command::new("mkfifo")
            .arg(fake_gitdir.join("info/exclude"))
            .status()
            .unwrap()
            .success());
        std::fs::write(
            root.join(".git"),
            format!("gitdir: {}\n", fake_gitdir.display()),
        )
        .unwrap();

        std::fs::create_dir_all(root.join("sub/.gitignore")).unwrap();
        std::fs::write(root.join("keep.rs"), "fn keep() {}\n").unwrap();
        std::fs::write(root.join("sub/also.rs"), "fn also() {}\n").unwrap();

        let walk_path = root.to_path_buf();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let res = walk_repo(&walk_path);
            let _ = tx.send(res);
        });

        let walked = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("walk_repo hung on FIFO .gitignore/.ignore/commondir/info/exclude");
        handle.join().expect("walk worker panicked");

        let paths: Vec<&str> = walked.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert_eq!(paths, vec!["keep.rs", "sub/also.rs"]);
    }

    #[test]
    fn walk_repo_anchors_slash_inside_character_classes_like_git() {
        let root = TempDir::new("bracket_slash_anchor");

        // 1. `[a/[z]` contains `/` inside `[...]` -> root-anchored: prunes `a/`, keeps `b/a/x.rs`.
        let r1 = root.join("case1");
        for d in ["a", "b/a"] {
            std::fs::create_dir_all(r1.join(d)).unwrap();
        }
        std::fs::write(r1.join(".gitignore"), "[a/[z]\n").unwrap();
        for rel in ["a/x.rs", "b/a/x.rs", "keep.rs"] {
            std::fs::write(r1.join(rel), "fn f() {}\n").unwrap();
        }
        let w1 = walk_repo(&r1);
        let p1: Vec<&str> = w1.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert_eq!(p1, vec!["b/a/x.rs", "keep.rs"]);

        // 2. `[]/[a-b]*` has literal leading `]` and `/` inside `[...]` -> root-anchored:
        //    ignores root `a.rs`/`b.rs`/`].rs`/`[.rs`, keeps nested `c/...`.
        let r2 = root.join("case2");
        std::fs::create_dir_all(r2.join("c/[")).unwrap();
        std::fs::write(r2.join(".gitignore"), "[]/[a-b]*\n").unwrap();
        for rel in [
            "a.rs", "b.rs", "].rs", "[.rs", "c/a.rs", "c/b.rs", "c/].rs", "c/[/a.rs", "keep.rs",
        ] {
            std::fs::write(r2.join(rel), "fn f() {}\n").unwrap();
        }
        let w2 = walk_repo(&r2);
        let p2: Vec<&str> = w2.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert_eq!(
            p2,
            vec!["c/[/a.rs", "c/].rs", "c/a.rs", "c/b.rs", "keep.rs"]
        );
    }

    #[test]
    fn walk_repo_workspace_sanity_is_sorted_and_excludes_gitignored_paths() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let root_gitignore = std::fs::read_to_string(workspace_root.join(".gitignore"))
            .expect("read workspace root .gitignore");

        // Self-contained checkout mirroring the real workspace `.gitignore` so the ignore
        // assertions actively exercise the ignore engine regardless of working-tree state.
        let root = TempDir::new("workspace_gitignore_sanity");
        for d in [
            ".git",
            "crates/glyph-layout/src",
            "native",
            "target/debug",
            "out",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join(".gitignore"), &root_gitignore).unwrap();
        std::fs::write(root.join("launch_config.toml"), "local = true\n").unwrap();
        std::fs::write(root.join("native/launch_config.toml"), "local = true\n").unwrap();
        std::fs::write(root.join("launch_config.example.toml"), "example = true\n").unwrap();
        std::fs::write(
            root.join("crates/glyph-layout/src/lib.rs"),
            "pub fn ok() {}\n",
        )
        .unwrap();
        std::fs::write(root.join("target/debug/gen.rs"), "fn gen() {}\n").unwrap();
        std::fs::write(root.join(".git/config.toml"), "git = true\n").unwrap();

        let respected = walk_repo(&root);
        let paths: Vec<&str> = respected
            .files
            .iter()
            .map(|f| f.rel_path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![
                "crates/glyph-layout/src/lib.rs",
                "launch_config.example.toml",
            ],
            "workspace .gitignore must exclude launch_config.toml & native/launch_config.toml"
        );
        assert!(
            respected
                .files
                .windows(2)
                .all(|w| w[0].rel_path < w[1].rel_path),
            "walked files must be strictly sorted by relative path"
        );

        // Counterfactual: disabling `respect_gitignore` surfaces the gitignored files (proving
        // the ignore engine — not SKIP_DIRS or missing files — filtered them out).
        let unfiltered = walk_repo_with_options(
            &root,
            RepoWalkOptions {
                limits: None,
                respect_gitignore: false,
            },
        )
        .expect("unfiltered walk succeeds");
        let unfiltered_paths: Vec<&str> = unfiltered
            .files
            .iter()
            .map(|f| f.rel_path.as_str())
            .collect();
        assert_eq!(
            unfiltered_paths,
            vec![
                "crates/glyph-layout/src/lib.rs",
                "launch_config.example.toml",
                "launch_config.toml",
                "native/launch_config.toml",
            ]
        );
    }
}
