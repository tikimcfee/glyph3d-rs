//! Repository filesystem walking and file filtering.

use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

use rayon::prelude::*;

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

fn walk_dir_task<'scope>(
    scope: &rayon::Scope<'scope>,
    ctx: &'scope WalkCtx<'scope>,
    mut dir: PathBuf,
    mut rel_prefix: String,
) {
    let mut local_candidates: Vec<(String, PathBuf)> = Vec::new();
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

        let mut subdirs: Vec<(PathBuf, String)> = Vec::new();
        for entry in rd.flatten() {
            if ctx.aborted.load(Ordering::Relaxed) {
                break;
            }
            let file_name_os = entry.file_name();
            let Some(name) = file_name_os.to_str() else {
                continue;
            };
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
                subdirs.push((entry.path(), join_rel(&rel_prefix, name)));
            } else if ft.is_file() {
                let Some((_, ext)) = name.rsplit_once('.') else {
                    continue;
                };
                if !is_source_extension(ext) {
                    continue;
                }
                if let Some(lim) = ctx.limits {
                    let Ok(meta) = entry.metadata() else {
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
                local_candidates.push((join_rel(&rel_prefix, name), entry.path()));
            }
        }

        if ctx.aborted.load(Ordering::Relaxed) {
            break;
        }
        let Some((next_dir, next_rel)) = subdirs.pop() else {
            break;
        };
        for (sub_dir, sub_rel) in subdirs {
            scope.spawn(move |s| walk_dir_task(s, ctx, sub_dir, sub_rel));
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

/// Recursive walk, deterministic order (files sorted by relative path).
pub fn walk_repo(root: &Path) -> WalkResult {
    walk_repo_inner(root, None).expect("unbounded walk_repo never returns RepoWalkError")
}

/// Single-pass bounded recursive walk: enforces [`RepoWalkLimits`] during directory
/// discovery (aborting immediately before reading file contents if any limit is exceeded),
/// then reads and validates UTF-8 across the discovered candidates in parallel with Rayon.
///
/// Eliminates the redundant preflight-walk + full-walk double filesystem traversal while
/// preserving identical file filtering, sorting, and `MAX_FILE_BYTES` skip semantics as
/// [`walk_repo`].
pub fn walk_repo_with_limits(
    root: &Path,
    limits: RepoWalkLimits,
) -> Result<WalkResult, RepoWalkError> {
    walk_repo_inner(root, Some(limits))
}

fn walk_repo_inner(
    root: &Path,
    limits: Option<RepoWalkLimits>,
) -> Result<WalkResult, RepoWalkError> {
    let _sp = tracing::info_span!("repo.walk", root = %root.display()).entered();
    let t0 = std::time::Instant::now();
    if limits.is_some() && !root.is_dir() {
        return Err(RepoWalkError::NotADirectory {
            path: root.to_path_buf(),
        });
    }

    let ctx = WalkCtx {
        root,
        limits,
        aborted: AtomicBool::new(false),
        dirs_visited: AtomicUsize::new(0),
        source_files: AtomicUsize::new(0),
        source_bytes: AtomicU64::new(0),
        skipped_large: AtomicUsize::new(0),
        error: Mutex::new(None),
        batches: Mutex::new(Vec::new()),
    };

    rayon::scope(|s| {
        walk_dir_task(s, &ctx, root.to_path_buf(), String::new());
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

    fn make_temp_dir(label: &str) -> PathBuf {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "glyph_walk_test_{label}_{}_{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        dir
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
        let root = make_temp_dir("bounds");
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

        let _ = std::fs::remove_dir_all(&root);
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
        let root = make_temp_dir("parallel_det");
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

        let _ = std::fs::remove_dir_all(&root);
    }
}
