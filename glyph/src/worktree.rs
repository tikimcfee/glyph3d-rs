//! Seeded copy-on-write worktree management (`cargo glyph wt start|clean|seed-refresh`).
//!
//! Clones a warm seed `target/` and rewrites cargo's fingerprints for the new path: `<repo>-<4char>`
//! layout, in-tree `<worktree>/target/`, equal-length `.fingerprint`/`.d`/`build/*/output` path
//! rewriting, mtime matching against `<repo>-seed`, path-leak checks, `.seed-rustc` drift/size-cap
//! resets, and post-warm `incremental/` stripping on seed builds.

use std::collections::{BTreeSet, HashSet};
use std::ffi::CString;
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::Subcommand;
use regex::bytes::Regex as BytesRegex;

const DEFAULT_SEED_MAX_GIB: u64 = 32;
const BYTES_PER_GIB: u64 = 1024 * 1024 * 1024;

#[derive(Subcommand)]
pub(crate) enum WtCmd {
    /// Create `<repo>-NAME` on branch `wt/NAME` off `BASE` with a CoW target from `<repo>-seed`.
    Start {
        /// Exactly 4 lowercase alphanumeric characters, not `seed`.
        name: String,
        /// Base git ref or revision (default: `origin/main`).
        #[arg(default_value = "origin/main")]
        base: String,
    },
    /// Remove worktree `<repo>-NAME` and its `target/` (branch `wt/NAME` stays).
    Clean {
        /// Exactly 4 lowercase alphanumeric characters, not `seed`.
        name: String,
    },
    /// Refresh `<repo>-seed` to `origin/main`, warm clippy/test/doc/glyph build, and check leaks.
    SeedRefresh {
        /// Wipe `<repo>-seed/target` before warming.
        #[arg(long)]
        clean: bool,
        /// Auto-clean `<repo>-seed/target` before warming if it exceeds this size in GiB (0 disables).
        #[arg(long, default_value_t = DEFAULT_SEED_MAX_GIB)]
        max_gib: u64,
        /// Keep `incremental/` directories after warming instead of stripping them.
        #[arg(long)]
        keep_incremental: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SeedRefreshOpts {
    clean: bool,
    max_gib: u64,
    keep_incremental: bool,
}

impl Default for SeedRefreshOpts {
    fn default() -> Self {
        Self {
            clean: false,
            max_gib: DEFAULT_SEED_MAX_GIB,
            keep_incremental: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RepoLayout {
    main: PathBuf,
    base: PathBuf,
    repo: String,
    seed_wt: PathBuf,
    seed_rev_file: PathBuf,
    seed_rustc_file: PathBuf,
    seed_lock_file: PathBuf,
}

impl RepoLayout {
    fn discover() -> Result<Self, String> {
        let out = Command::new("git")
            .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .output()
            .map_err(|e| format!("failed to run git rev-parse: {e}"))?;
        if !out.status.success() {
            return Err("not inside a git checkout".to_string());
        }
        let common = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        let main = common
            .parent()
            .ok_or_else(|| format!("unexpected git common dir: {}", common.display()))?;
        let main = fs::canonicalize(main).unwrap_or_else(|_| main.to_path_buf());
        let base = main
            .parent()
            .ok_or_else(|| format!("main checkout has no parent: {}", main.display()))?
            .to_path_buf();
        let repo = main
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .ok_or_else(|| format!("main checkout has no directory name: {}", main.display()))?;
        let seed_wt = base.join(format!("{repo}-seed"));
        let seed_rev_file = seed_wt.join("target/.seed-rev");
        let seed_rustc_file = seed_wt.join("target/.seed-rustc");
        let seed_lock_file = common.join("glyph-seed.lock");
        Ok(Self {
            main,
            base,
            repo,
            seed_wt,
            seed_rev_file,
            seed_rustc_file,
            seed_lock_file,
        })
    }

    fn wt_dir(&self, name: &str) -> PathBuf {
        self.base.join(format!("{}-{name}", self.repo))
    }
}

/// The main checkout's directory name, which every worktree of this repository shares.
pub(crate) fn repo_name() -> Result<String, String> {
    RepoLayout::discover().map(|layout| layout.repo)
}

/// Validates a seeded worktree short name (`^[a-z0-9]{4}$` and not `"seed"`).
pub(crate) fn validate_wt_name(name: &str) -> Result<(), String> {
    let valid = name.len() == 4
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name != "seed";
    if valid {
        Ok(())
    } else {
        Err(format!(
            "NAME must be exactly 4 of [a-z0-9], not 'seed' (got {name:?})"
        ))
    }
}

fn run_git(dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("git {args:?}: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git {} failed: {}", args.join(" "), err.trim()));
    }
    Ok(out.stdout)
}

fn run_git_status_ok(dir: &Path, args: &[&str]) -> Result<bool, String> {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()
        .map_err(|e| format!("git {args:?}: {e}"))?;
    Ok(status.success())
}

fn run_cargo_inherited(dir: &Path, args: &[&str]) -> Result<(), String> {
    let status = Command::new("cargo")
        .args(args)
        .current_dir(dir)
        .env_remove("CARGO_TARGET_DIR")
        .status()
        .map_err(|e| format!("cargo {}: {e}", args.join(" ")))?;
    if !status.success() {
        return Err(format!("cargo {} exited non-zero", args.join(" ")));
    }
    Ok(())
}

fn clone_tree(src: &Path, dst: &Path) -> Result<(), String> {
    let mut cmd = Command::new("cp");
    if cfg!(target_os = "macos") {
        cmd.arg("-cpR");
    } else {
        cmd.args(["-a", "--reflink=always"]);
    }
    let status = cmd
        .arg(src)
        .arg(dst)
        .status()
        .map_err(|e| format!("cp clone_tree: {e}"))?;
    if !status.success() {
        return Err(format!(
            "copy-on-write clone failed from {} to {}",
            src.display(),
            dst.display()
        ));
    }
    Ok(())
}

/// Replaces all occurrences of `from` with equal-length `to` in `buf`. Returns `true` if modified.
fn replace_equal_len_in_place(buf: &mut [u8], from: &[u8], to: &[u8]) -> bool {
    assert_eq!(from.len(), to.len(), "path rewrite requires equal length");
    if from.is_empty() || from == to {
        return false;
    }
    let len = from.len();
    let mut i = 0;
    let mut changed = false;
    while i + len <= buf.len() {
        if &buf[i..i + len] == from {
            buf[i..i + len].copy_from_slice(to);
            changed = true;
            i += len;
        } else {
            i += 1;
        }
    }
    changed
}

fn collect_files_recursive(dir: &Path, name_filter: Option<&str>, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            collect_files_recursive(&path, name_filter, out);
        } else if ft.is_file() {
            let keep = name_filter
                .is_none_or(|want| path.file_name().and_then(|n| n.to_str()) == Some(want));
            if keep {
                out.push(path);
            }
        }
    }
}

/// Rewrites `from` -> `to` in place across Cargo `.fingerprint`, `build/*/output`, and `deps/*.d`
/// under `target_dir`, preserving each touched file's original mtime.
pub(crate) fn rewrite_target_paths(
    target_dir: &Path,
    from: &[u8],
    to: &[u8],
) -> Result<usize, String> {
    if from.len() != to.len() {
        return Err(format!(
            "cannot rewrite paths of differing length ({} vs {})",
            from.len(),
            to.len()
        ));
    }
    let mut candidates = Vec::new();
    let Ok(profiles) = fs::read_dir(target_dir) else {
        return Ok(0);
    };
    for entry in profiles.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let p = entry.path();
        let fp = p.join(".fingerprint");
        if fp.is_dir() {
            collect_files_recursive(&fp, None, &mut candidates);
        }
        let build = p.join("build");
        if build.is_dir() {
            // Layout v1: `<profile>/build/<pkg>-<hash>/output`
            collect_files_recursive(&build, Some("output"), &mut candidates);
            // Layout v2 (Cargo 1.100+): `<profile>/build/<pkg>/<hash>/{fingerprint/*,run/{root-output,stdout},out/*.d}`
            if let Ok(pkgs) = fs::read_dir(&build) {
                for pkg in pkgs.flatten() {
                    if !pkg.file_type().is_ok_and(|t| t.is_dir()) {
                        continue;
                    }
                    let Ok(hashes) = fs::read_dir(pkg.path()) else {
                        continue;
                    };
                    for hash in hashes.flatten() {
                        if !hash.file_type().is_ok_and(|t| t.is_dir()) {
                            continue;
                        }
                        let unit = hash.path();
                        let v2_fp = unit.join("fingerprint");
                        if v2_fp.is_dir() {
                            collect_files_recursive(&v2_fp, None, &mut candidates);
                        }
                        let v2_run = unit.join("run");
                        if v2_run.is_dir() {
                            for name in ["root-output", "stdout", "output"] {
                                let f = v2_run.join(name);
                                if f.is_file() {
                                    candidates.push(f);
                                }
                            }
                        }
                        let v2_out = unit.join("out");
                        if v2_out.is_dir() {
                            if let Ok(out_entries) = fs::read_dir(&v2_out) {
                                for oe in out_entries.flatten() {
                                    let op = oe.path();
                                    if oe.file_type().is_ok_and(|t| t.is_file())
                                        && op.extension().and_then(|e| e.to_str()) == Some("d")
                                    {
                                        candidates.push(op);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let deps = p.join("deps");
        if deps.is_dir() {
            if let Ok(dep_entries) = fs::read_dir(&deps) {
                for de in dep_entries.flatten() {
                    let dp = de.path();
                    if de.file_type().is_ok_and(|t| t.is_file())
                        && dp.extension().and_then(|e| e.to_str()) == Some("d")
                    {
                        candidates.push(dp);
                    }
                }
            }
        }
    }

    let mut rewritten = 0usize;
    for path in candidates {
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        let Ok(mut bytes) = fs::read(&path) else {
            continue;
        };
        if !replace_equal_len_in_place(&mut bytes, from, to) {
            continue;
        }
        fs::write(&path, &bytes).map_err(|e| format!("write {}: {e}", path.display()))?;
        let file = File::options()
            .write(true)
            .open(&path)
            .map_err(|e| format!("open {} to restore mtime: {e}", path.display()))?;
        file.set_modified(mtime)
            .map_err(|e| format!("restore mtime on {}: {e}", path.display()))?;
        rewritten += 1;
    }
    Ok(rewritten)
}

fn set_mtime_nofollow(path: &Path, mtime: SystemTime) -> io::Result<()> {
    #[cfg(unix)]
    {
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let dur = mtime.duration_since(UNIX_EPOCH).unwrap_or_default();
        let ts = libc::timespec {
            tv_sec: i64::try_from(dur.as_secs()).unwrap_or(i64::MAX) as libc::time_t,
            tv_nsec: dur.subsec_nanos() as libc::c_long,
        };
        let times = [ts, ts];
        // SAFETY: `c_path` is a NUL-terminated path and `times` points to a valid 2-element
        // `timespec` array; `AT_SYMLINK_NOFOLLOW` updates symlinks without dereferencing.
        let rc = unsafe {
            libc::utimensat(
                libc::AT_FDCWD,
                c_path.as_ptr(),
                times.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(unix))]
    {
        let file = File::options().write(true).open(path)?;
        file.set_modified(mtime)
    }
}

/// Scans `bin_bytes` for `<base>/<repo>[A-Za-z0-9_-]*/` paths that do not match `seed_prefix`.
pub(crate) fn find_leaked_checkout_paths(
    bin_bytes: &[u8],
    base_dir: &Path,
    repo: &str,
    seed_wt: &Path,
) -> Result<Vec<String>, String> {
    let prefix = format!("{}/{repo}", base_dir.display());
    let escaped = regex::escape(&prefix);
    let rx = BytesRegex::new(&format!("{escaped}[A-Za-z0-9_-]*/"))
        .map_err(|e| format!("compile path-leak regex: {e}"))?;
    let expected = format!("{}/", seed_wt.display());
    let expected_bytes = expected.as_bytes();

    let mut leaks = BTreeSet::new();
    for m in rx.find_iter(bin_bytes) {
        if m.as_bytes() != expected_bytes {
            leaks.insert(String::from_utf8_lossy(m.as_bytes()).into_owned());
        }
    }
    Ok(leaks.into_iter().collect())
}

fn bytes_as_gib(bytes: u64) -> f64 {
    bytes as f64 / BYTES_PER_GIB as f64
}

fn rustc_version(cwd: &Path) -> Result<String, String> {
    let out = Command::new("rustc")
        .arg("--version")
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("failed to run rustc --version: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("rustc --version failed: {}", err.trim()));
    }
    let version = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if version.is_empty() {
        return Err("rustc --version produced empty output".to_string());
    }
    Ok(version)
}

/// Advisory file lock serializing `seed-refresh` (exclusive) against `wt start` clones (shared).
struct SeedLock {
    _file: File,
}

impl SeedLock {
    fn acquire(path: &Path, exclusive: bool) -> Result<Self, String> {
        let file = File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path)
            .map_err(|e| format!("open seed lock {}: {e}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd as _;
            let op = if exclusive {
                libc::LOCK_EX
            } else {
                libc::LOCK_SH
            };
            loop {
                // SAFETY: `file.as_raw_fd()` is a live open descriptor and `op` is a valid flock op.
                let rc = unsafe { libc::flock(file.as_raw_fd(), op) };
                if rc == 0 {
                    break;
                }
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(format!("flock {}: {err}", path.display()));
            }
        }
        #[cfg(not(unix))]
        let _ = exclusive;
        Ok(Self { _file: file })
    }
}

fn read_stamp(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Decides whether `wt start` must run `seed-refresh` before cloning the seed.
fn seed_refresh_trigger(
    recorded_rev: Option<&str>,
    origin_main: &str,
    recorded_rustc: Option<&str>,
    current_rustc: &str,
) -> Option<&'static str> {
    if recorded_rev != Some(origin_main) {
        return Some("lags origin/main");
    }
    if recorded_rustc != Some(current_rustc) {
        return Some("was built with a different rustc");
    }
    None
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir())
}

/// Disk usage of `root` in bytes, counting each `(dev, ino)` once via 512-byte allocated blocks
/// on the same filesystem (`dev == root_dev`, matching `du -xs` on Linux and macOS) without
/// following symlinks.
fn dir_size_bytes(root: &Path) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        let Ok(root_meta) = fs::symlink_metadata(root) else {
            return 0;
        };
        let root_dev = root_meta.dev();
        let mut seen: HashSet<(u64, u64)> = HashSet::new();
        seen.insert((root_dev, root_meta.ino()));
        let mut total = root_meta.blocks().saturating_mul(512);
        if !root_meta.file_type().is_dir() {
            return total;
        }

        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.dev() != root_dev {
                    continue;
                }
                if !seen.insert((meta.dev(), meta.ino())) {
                    continue;
                }
                total = total.saturating_add(meta.blocks().saturating_mul(512));
                if meta.file_type().is_dir() {
                    stack.push(path);
                }
            }
        }
        total
    }
    #[cfg(not(unix))]
    {
        let Ok(root_meta) = fs::symlink_metadata(root) else {
            return 0;
        };
        if !root_meta.file_type().is_dir() {
            return root_meta.len();
        }
        let mut total = 0u64;
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_dir() {
                    stack.push(path);
                } else if meta.file_type().is_file() {
                    total = total.saturating_add(meta.len());
                }
            }
        }
        total
    }
}

/// Decides whether `<repo>-seed/target` should be wiped before warming, returning a
/// human-readable reason when a clean is needed.
fn seed_needs_clean(
    target_dir: &Path,
    recorded_rustc: Option<&str>,
    current_rustc: &str,
    max_bytes: Option<u64>,
    force_clean: bool,
) -> Option<String> {
    if !target_dir.exists() {
        return None;
    }
    if force_clean {
        return Some("--clean requested".to_string());
    }
    let recorded = recorded_rustc.filter(|s| !s.is_empty());
    if recorded != Some(current_rustc) {
        let prev = recorded.unwrap_or("<none>");
        return Some(format!("rustc changed ({prev} -> {current_rustc})"));
    }
    if let Some(cap) = max_bytes.filter(|&c| c > 0) {
        let size = dir_size_bytes(target_dir);
        if size > cap {
            return Some(format!(
                "target/ is {:.1}G (> {:.1}G cap)",
                bytes_as_gib(size),
                bytes_as_gib(cap)
            ));
        }
    }
    None
}

/// Removes real non-symlink `incremental/` directories at depth 1 (`target/<profile>/incremental`)
/// and depth 2 (`target/<triple>/<profile>/incremental`), returning `(dirs_removed, bytes_freed)`.
pub(crate) fn strip_incremental_dirs(target_dir: &Path) -> Result<(usize, u64), String> {
    if !is_real_dir(target_dir) {
        return Ok((0, 0));
    }

    let mut dirs_removed = 0usize;
    let mut bytes_freed = 0u64;

    let entries1 =
        fs::read_dir(target_dir).map_err(|e| format!("read {}: {e}", target_dir.display()))?;
    for entry1 in entries1 {
        let entry1 = entry1.map_err(|e| format!("read entry in {}: {e}", target_dir.display()))?;
        let p1 = entry1.path();
        if !is_real_dir(&p1) {
            continue;
        }
        let Some(name1) = p1.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name1.starts_with('.') || matches!(name1, "doc" | "tmp" | "package" | "incremental") {
            continue;
        }

        // Depth 1: target/<profile>/incremental
        let inc1 = p1.join("incremental");
        if is_real_dir(&inc1) {
            let size = dir_size_bytes(&inc1);
            fs::remove_dir_all(&inc1).map_err(|e| format!("remove {}: {e}", inc1.display()))?;
            dirs_removed += 1;
            bytes_freed = bytes_freed.saturating_add(size);
        }

        // Depth 2: target/<triple>/<profile>/incremental
        let entries2 = fs::read_dir(&p1).map_err(|e| format!("read {}: {e}", p1.display()))?;
        for entry2 in entries2 {
            let entry2 = entry2.map_err(|e| format!("read entry in {}: {e}", p1.display()))?;
            let p2 = entry2.path();
            if !is_real_dir(&p2) {
                continue;
            }
            let Some(name2) = p2.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name2.starts_with('.')
                || matches!(
                    name2,
                    "deps" | "build" | "examples" | "incremental" | "doc" | "tmp" | "package"
                )
            {
                continue;
            }
            let inc2 = p2.join("incremental");
            if is_real_dir(&inc2) {
                let size = dir_size_bytes(&inc2);
                fs::remove_dir_all(&inc2).map_err(|e| format!("remove {}: {e}", inc2.display()))?;
                dirs_removed += 1;
                bytes_freed = bytes_freed.saturating_add(size);
            }
        }
    }

    Ok((dirs_removed, bytes_freed))
}

fn seed_refresh(layout: &RepoLayout, opts: SeedRefreshOpts) -> ExitCode {
    let _lock = match SeedLock::acquire(&layout.seed_lock_file, true) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("seed-refresh: {e}");
            return ExitCode::from(2);
        }
    };
    if let Err(e) = run_git(&layout.main, &["fetch", "-q", "origin"]) {
        eprintln!("seed-refresh: {e}");
        return ExitCode::from(2);
    }
    if !layout.seed_wt.is_dir() {
        let seed_str = layout.seed_wt.to_string_lossy().into_owned();
        if let Err(e) = run_git(
            &layout.main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                &seed_str,
                "origin/main",
            ],
        ) {
            eprintln!("seed-refresh: {e}");
            return ExitCode::from(2);
        }
    }
    match run_git(&layout.seed_wt, &["status", "--porcelain"]) {
        Ok(st) if !st.is_empty() => {
            eprintln!(
                "seed-refresh: {} has local changes; refusing",
                layout.seed_wt.display()
            );
            return ExitCode::from(2);
        }
        Err(e) => {
            eprintln!("seed-refresh: {e}");
            return ExitCode::from(2);
        }
        Ok(_) => {}
    }
    if let Err(e) = run_git(
        &layout.seed_wt,
        &["checkout", "-q", "--detach", "origin/main"],
    ) {
        eprintln!("seed-refresh: {e}");
        return ExitCode::from(2);
    }

    let current_rustc = match rustc_version(&layout.seed_wt) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("seed-refresh: {e}");
            return ExitCode::from(2);
        }
    };
    let recorded_rustc = read_stamp(&layout.seed_rustc_file);
    let target_dir = layout.seed_wt.join("target");
    let max_bytes = (opts.max_gib > 0).then(|| opts.max_gib.saturating_mul(BYTES_PER_GIB));
    if let Some(reason) = seed_needs_clean(
        &target_dir,
        recorded_rustc.as_deref(),
        &current_rustc,
        max_bytes,
        opts.clean,
    ) {
        println!("seed-refresh: {reason}; cleaning {}", target_dir.display());
        if let Err(e) = fs::remove_dir_all(&target_dir) {
            eprintln!(
                "seed-refresh: failed to clean {}: {e}",
                target_dir.display()
            );
            return ExitCode::from(2);
        }
    }
    // Stamp `.seed-rustc` right after the clean decision and before warming so an
    // interrupted or failed warm preserves partial progress instead of re-wiping on retry.
    // `.seed-rev` stays at the very end as the "warm completed" marker.
    if let Err(e) = fs::create_dir_all(&target_dir) {
        eprintln!(
            "seed-refresh: failed to create {}: {e}",
            target_dir.display()
        );
        return ExitCode::from(2);
    }
    if let Err(e) = fs::write(&layout.seed_rustc_file, format!("{current_rustc}\n")) {
        eprintln!(
            "seed-refresh: failed to write {}: {e}",
            layout.seed_rustc_file.display()
        );
        return ExitCode::from(2);
    }

    for args in [
        &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ][..],
        &["test", "--workspace", "--no-run"][..],
        &["test", "--workspace", "--doc"][..],
        &["glyph", "build"][..],
    ] {
        if let Err(e) = run_cargo_inherited(&layout.seed_wt, args) {
            eprintln!("seed-refresh: {e}");
            return ExitCode::from(1);
        }
    }

    let json_out = Command::new("cargo")
        .args(["test", "--workspace", "--no-run", "--message-format=json"])
        .current_dir(&layout.seed_wt)
        .env_remove("CARGO_TARGET_DIR")
        .output();
    let mut binaries: Vec<PathBuf> = Vec::new();
    if let Ok(o) = json_out {
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                if let Some(exe) = v["executable"].as_str() {
                    binaries.push(PathBuf::from(exe));
                }
            }
        }
    }
    binaries.push(layout.seed_wt.join("target/release/glyph"));
    binaries.push(layout.seed_wt.join("target/release/glyph3d-native"));

    let mut bad = false;
    for b in binaries {
        if !b.exists() {
            continue;
        }
        let Ok(bytes) = fs::read(&b) else { continue };
        match find_leaked_checkout_paths(&bytes, &layout.base, &layout.repo, &layout.seed_wt) {
            Ok(leaks) if !leaks.is_empty() => {
                eprintln!("seed-refresh: another checkout's path in {}", b.display());
                bad = true;
            }
            Err(e) => {
                eprintln!("seed-refresh: {e}");
                return ExitCode::from(2);
            }
            _ => {}
        }
    }
    if bad {
        eprintln!(
            "seed-refresh: touch the sources that use env!(\"CARGO_MANIFEST_DIR\") and rerun"
        );
        return ExitCode::from(3);
    }

    let final_bytes = if !opts.keep_incremental {
        match strip_incremental_dirs(&target_dir) {
            Ok((dirs, freed)) => {
                let final_bytes = dir_size_bytes(&target_dir);
                println!(
                    "seed-refresh: stripped {dirs} incremental/ dir(s) ({:.2} GiB freed); target/ is {:.2} GiB",
                    bytes_as_gib(freed),
                    bytes_as_gib(final_bytes),
                );
                final_bytes
            }
            Err(e) => {
                eprintln!("seed-refresh: failed to strip incremental/: {e}");
                return ExitCode::from(2);
            }
        }
    } else {
        let final_bytes = dir_size_bytes(&target_dir);
        println!(
            "seed-refresh: kept incremental/ (--keep-incremental); target/ is {:.2} GiB",
            bytes_as_gib(final_bytes),
        );
        final_bytes
    };
    if let Some(cap) = max_bytes.filter(|&c| final_bytes > c) {
        eprintln!(
            "seed-refresh: warning: fresh target/ ({:.2} GiB) exceeds --max-gib {} cap ({:.2} GiB); next refresh will wipe and rebuild",
            bytes_as_gib(final_bytes),
            opts.max_gib,
            bytes_as_gib(cap),
        );
    }

    let head_rev = match run_git(&layout.seed_wt, &["rev-parse", "HEAD"]) {
        Ok(b) => String::from_utf8_lossy(&b).trim().to_string(),
        Err(e) => {
            eprintln!("seed-refresh: {e}");
            return ExitCode::from(2);
        }
    };
    if let Err(e) = fs::write(&layout.seed_rev_file, format!("{head_rev}\n")) {
        eprintln!(
            "seed-refresh: failed to write {}: {e}",
            layout.seed_rev_file.display()
        );
        return ExitCode::from(2);
    }
    let summary = run_git(&layout.seed_wt, &["log", "--oneline", "-1"])
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .unwrap_or_default();
    println!("seed-refresh: {} at {summary}", layout.seed_wt.display());
    ExitCode::SUCCESS
}

fn wt_start(layout: &RepoLayout, name: &str, base: &str) -> ExitCode {
    if let Err(msg) = validate_wt_name(name) {
        eprintln!("wt-start: {msg}");
        return ExitCode::from(2);
    }
    let wt = layout.wt_dir(name);
    if wt.exists() {
        eprintln!("wt-start: {} exists", wt.display());
        return ExitCode::from(2);
    }
    if let Err(e) = run_git(&layout.main, &["fetch", "-q", "origin"]) {
        eprintln!("wt-start: {e}");
        return ExitCode::from(2);
    }
    let origin_main = match run_git(&layout.main, &["rev-parse", "origin/main"]) {
        Ok(b) => String::from_utf8_lossy(&b).trim().to_string(),
        Err(e) => {
            eprintln!("wt-start: {e}");
            return ExitCode::from(2);
        }
    };
    let rustc_cwd = if layout.seed_wt.is_dir() {
        layout.seed_wt.as_path()
    } else {
        layout.main.as_path()
    };
    let current_rustc = match rustc_version(rustc_cwd) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("wt-start: {e}");
            return ExitCode::from(2);
        }
    };

    let mut seed_lock = match SeedLock::acquire(&layout.seed_lock_file, false) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("wt-start: {e}");
            return ExitCode::from(2);
        }
    };
    let current_seed = read_stamp(&layout.seed_rev_file);
    let recorded_rustc = read_stamp(&layout.seed_rustc_file);
    if let Some(reason) = seed_refresh_trigger(
        current_seed.as_deref(),
        &origin_main,
        recorded_rustc.as_deref(),
        &current_rustc,
    ) {
        println!("wt-start: the seed {reason}; refreshing it first");
        drop(seed_lock);
        let code = seed_refresh(layout, SeedRefreshOpts::default());
        if code != ExitCode::SUCCESS {
            return code;
        }
        seed_lock = match SeedLock::acquire(&layout.seed_lock_file, false) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("wt-start: {e}");
                return ExitCode::from(2);
            }
        };
    }
    let seed_rev = match fs::read_to_string(&layout.seed_rev_file) {
        Ok(s) => s.trim().to_string(),
        Err(e) => {
            eprintln!(
                "wt-start: failed to read {}: {e}",
                layout.seed_rev_file.display()
            );
            return ExitCode::from(2);
        }
    };

    let branch = format!("wt/{name}");
    let wt_str = wt.to_string_lossy().into_owned();
    if let Err(e) = run_git(
        &layout.main,
        &["worktree", "add", "-q", "-b", &branch, &wt_str, base],
    ) {
        eprintln!("wt-start: {e}");
        return ExitCode::from(2);
    }

    let tgt = wt.join("target");
    if let Err(e) = clone_tree(&layout.seed_wt.join("target"), &tgt) {
        eprintln!("wt-start: {e}");
        return ExitCode::from(1);
    }
    drop(seed_lock);

    let from = format!("{}/", layout.seed_wt.display());
    let to = format!("{}/", wt.display());
    if let Err(e) = rewrite_target_paths(&tgt, from.as_bytes(), to.as_bytes()) {
        eprintln!("wt-start: {e}");
        return ExitCode::from(1);
    }

    if run_git_status_ok(&layout.seed_wt, &["diff", "--quiet", &seed_rev]).unwrap_or(false) {
        let changed_raw =
            run_git(&wt, &["diff", "--name-only", "-z", &seed_rev, "HEAD"]).unwrap_or_default();
        let changed: HashSet<String> = changed_raw
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        let tracked_raw = run_git(&wt, &["ls-files", "-z"]).unwrap_or_default();
        for raw in tracked_raw.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            let rel = String::from_utf8_lossy(raw);
            if changed.contains(rel.as_ref()) {
                continue;
            }
            let seed_file = layout.seed_wt.join(rel.as_ref());
            if let Ok(meta) = fs::symlink_metadata(&seed_file) {
                if let Ok(mtime) = meta.modified() {
                    let _ = set_mtime_nofollow(&wt.join(rel.as_ref()), mtime);
                }
            }
        }
        let now = SystemTime::now();
        for rel in &changed {
            let p = wt.join(rel);
            if fs::symlink_metadata(&p).is_ok() {
                let _ = set_mtime_nofollow(&p, now);
            }
        }
    } else {
        println!(
            "wt-start: the seed checkout differs from {seed_rev}; left mtimes as checked out (everything rebuilds once)"
        );
    }

    let now = SystemTime::now();
    if let Ok(bake_raw) = run_git(
        &wt,
        &[
            "grep",
            "-l",
            "-z",
            "-E",
            "CARGO_MANIFEST_DIR|CARGO_TARGET_TMPDIR|CARGO_BIN_EXE",
            "--",
            "*.rs",
            ":!experiments",
        ],
    ) {
        for raw in bake_raw.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            let rel = String::from_utf8_lossy(raw);
            let _ = set_mtime_nofollow(&wt.join(rel.as_ref()), now);
        }
    }

    let head_line = run_git(&wt, &["log", "--oneline", "-1", "HEAD"])
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .unwrap_or_default();
    let short_seed: String = seed_rev.chars().take(8).collect();
    println!(
        "wt-start: {} on {branch} off {head_line}; target/ cloned from the seed at {short_seed}",
        wt.display()
    );
    ExitCode::SUCCESS
}

fn wt_clean(layout: &RepoLayout, name: &str) -> ExitCode {
    if let Err(msg) = validate_wt_name(name) {
        eprintln!("wt-clean: bad NAME '{name}': {msg}");
        return ExitCode::from(2);
    }
    let wt = layout.wt_dir(name);
    let tgt = wt.join("target");
    if tgt.exists() {
        if let Err(e) = fs::remove_dir_all(&tgt) {
            eprintln!("wt-clean: failed to remove {}: {e}", tgt.display());
            return ExitCode::from(1);
        }
    }
    let wt_str = wt.to_string_lossy().into_owned();
    if let Err(e) = run_git(&layout.main, &["worktree", "remove", &wt_str]) {
        eprintln!("wt-clean: {e}");
        return ExitCode::from(1);
    }
    println!("wt-clean: removed {}", wt.display());
    ExitCode::SUCCESS
}

pub(crate) fn run_wt(cmd: WtCmd) -> ExitCode {
    let layout = match RepoLayout::discover() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("wt: {e}");
            return ExitCode::from(2);
        }
    };
    match cmd {
        WtCmd::Start { name, base } => wt_start(&layout, &name, &base),
        WtCmd::Clean { name } => wt_clean(&layout, &name),
        WtCmd::SeedRefresh {
            clean,
            max_gib,
            keep_incremental,
        } => seed_refresh(
            &layout,
            SeedRefreshOpts {
                clean,
                max_gib,
                keep_incremental,
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("glyph-wt-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn validates_four_char_worktree_names() {
        for good in ["ab12", "s0a1", "9999", "work"] {
            assert!(validate_wt_name(good).is_ok(), "{good}");
        }
        for bad in ["", "seed", "abc", "abcde", "Ab12", "a-12", "a_12"] {
            assert!(validate_wt_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn rewrites_target_paths_in_place_preserving_mtimes() {
        let dir = TempDir::new("rewrite");
        let tgt = dir.0.join("target");
        let fp = tgt.join("release/.fingerprint/pkg-123");
        let build = tgt.join("release/build/pkg-456");
        let deps = tgt.join("release/deps");
        fs::create_dir_all(&fp).unwrap();
        fs::create_dir_all(&build).unwrap();
        fs::create_dir_all(&deps).unwrap();

        let fp_file = fp.join("dep-lib-pkg");
        let out_file = build.join("output");
        let d_file = deps.join("pkg.d");
        let unrelated = deps.join("pkg.rlib");

        let from = "/tmp/repo-seed/";
        let to = "/tmp/repo-ab12/";
        assert_eq!(from.len(), to.len());

        let old_time = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for (p, content) in [
            (&fp_file, format!("\0{from}Cargo.toml\0{from}src/lib.rs\0")),
            (
                &out_file,
                format!("cargo:rerun-if-changed={from}build.rs\n"),
            ),
            (&d_file, format!("{from}target/x: {from}src/lib.rs\n")),
            (&unrelated, format!("binary:{from}ignored")),
        ] {
            fs::write(p, content.as_bytes()).unwrap();
            File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(old_time)
                .unwrap();
        }

        let count = rewrite_target_paths(&tgt, from.as_bytes(), to.as_bytes()).unwrap();
        assert_eq!(count, 3);
        assert_eq!(
            fs::read(&fp_file).unwrap(),
            format!("\0{to}Cargo.toml\0{to}src/lib.rs\0").as_bytes()
        );
        assert_eq!(
            fs::read_to_string(&out_file).unwrap(),
            format!("cargo:rerun-if-changed={to}build.rs\n")
        );
        assert_eq!(
            fs::read_to_string(&d_file).unwrap(),
            format!("{to}target/x: {to}src/lib.rs\n")
        );
        // Unrelated binary `.rlib` is untouched.
        assert!(fs::read_to_string(&unrelated).unwrap().contains(from));
        // Original mtime is preserved so cargo keeps units fresh.
        for p in [&fp_file, &out_file, &d_file] {
            assert_eq!(fs::metadata(p).unwrap().modified().unwrap(), old_time);
        }
    }

    #[test]
    fn detects_leaked_other_checkout_paths_and_accepts_seed_paths() {
        let base = Path::new("/work");
        let seed = Path::new("/work/glyph3d-rs-seed");
        let ok_bytes = b"prefix /work/glyph3d-rs-seed/native/src/lib.rs suffix";
        assert!(
            find_leaked_checkout_paths(ok_bytes, base, "glyph3d-rs", seed)
                .unwrap()
                .is_empty()
        );

        let bad_bytes =
            b"prefix /work/glyph3d-rs-ab12/native/src/lib.rs /work/glyph3d-rs/Cargo.toml";
        let leaks = find_leaked_checkout_paths(bad_bytes, base, "glyph3d-rs", seed).unwrap();
        assert_eq!(leaks, vec!["/work/glyph3d-rs-ab12/", "/work/glyph3d-rs/"]);
    }

    #[test]
    fn seed_needs_clean_handles_missing_force_rustc_and_size_cap() {
        let dir = TempDir::new("needs-clean");
        let missing = dir.0.join("does-not-exist");
        let cur = "rustc 1.86.0 (abc 2026-01-01)";

        // Missing target dir: never needs clean, even with --clean or mismatched rustc.
        assert_eq!(
            seed_needs_clean(&missing, None, cur, Some(1), true),
            None,
            "missing target/ should not request clean"
        );

        let tgt = dir.0.join("target");
        fs::create_dir_all(&tgt).unwrap();
        // Write 128 KiB of non-zero data so allocated blocks are definitely > 0 across filesystems.
        fs::write(tgt.join("blob.bin"), vec![0xA5u8; 128 * 1024]).unwrap();
        let actual_size = dir_size_bytes(&tgt);
        assert!(actual_size >= 128 * 1024, "actual_size={actual_size}");

        // --clean always wins when target exists.
        let reason = seed_needs_clean(&tgt, Some(cur), cur, None, true)
            .expect("--clean should request clean");
        assert!(reason.contains("--clean"), "{reason}");

        // Missing .seed-rustc (legacy bloated seed) triggers reset.
        let reason = seed_needs_clean(&tgt, None, cur, None, false)
            .expect("missing .seed-rustc should trigger clean");
        assert!(
            reason.contains("rustc changed") && reason.contains("<none>") && reason.contains(cur),
            "{reason}"
        );

        // Mismatched .seed-rustc (toolchain upgrade) triggers reset.
        let old = "rustc 1.85.0 (old 2025-12-01)";
        let reason = seed_needs_clean(&tgt, Some(old), cur, None, false)
            .expect("mismatched .seed-rustc should trigger clean");
        assert!(
            reason.contains("rustc changed") && reason.contains(old) && reason.contains(cur),
            "{reason}"
        );

        // Matching .seed-rustc under cap does not clean.
        assert_eq!(
            seed_needs_clean(&tgt, Some(cur), cur, Some(actual_size), false),
            None,
            "size == cap should not clean"
        );
        assert_eq!(
            seed_needs_clean(&tgt, Some(cur), cur, Some(actual_size + 65_536), false),
            None,
            "size < cap should not clean"
        );

        // Matching .seed-rustc over cap triggers clean.
        let cap = actual_size - 1;
        let reason = seed_needs_clean(&tgt, Some(cur), cur, Some(cap), false)
            .expect("size > cap should trigger clean");
        assert!(
            reason.contains("target/ is") && reason.contains("cap)"),
            "{reason}"
        );

        // Cap 0 (and None) disables size-based auto-clean.
        assert_eq!(
            seed_needs_clean(&tgt, Some(cur), cur, Some(0), false),
            None,
            "cap 0 disables auto-clean"
        );
        assert_eq!(
            seed_needs_clean(&tgt, Some(cur), cur, None, false),
            None,
            "None disables auto-clean"
        );
    }

    #[test]
    fn strip_incremental_dirs_removes_depth_1_and_2_preserves_rest_and_skips_symlinks() {
        let dir = TempDir::new("strip-inc");
        let tgt = dir.0.join("target");
        let payload = vec![0x5Au8; 64 * 1024];

        // Depth-1 and depth-2 real incremental/ directories that MUST be removed.
        let inc_debug = tgt.join("debug/incremental/pkg-1");
        let inc_release = tgt.join("release/incremental/pkg-2");
        let inc_triple = tgt.join("aarch64-unknown-linux-gnu/release/incremental/pkg-3");
        for p in [&inc_debug, &inc_release, &inc_triple] {
            fs::create_dir_all(p).unwrap();
            fs::write(p.join("query-cache.bin"), &payload).unwrap();
        }

        // Sibling directories and stamp files that MUST remain untouched.
        let keep_files = [
            tgt.join("debug/deps/libdemo.rlib"),
            tgt.join("debug/.fingerprint/demo-123/dep-lib-demo"),
            tgt.join("debug/build/demo-456/output"),
            tgt.join("aarch64-unknown-linux-gnu/release/deps/libcross.rlib"),
            tgt.join(".seed-rev"),
            tgt.join(".seed-rustc"),
        ];
        for f in &keep_files {
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, b"keep").unwrap();
        }

        // Symlink traps: neither symlinked `incremental` nor symlinked profile dirs may be followed.
        #[cfg(unix)]
        let outside_keep_files = {
            let outside_inc = dir.0.join("outside-inc");
            fs::create_dir_all(&outside_inc).unwrap();
            let outside_inc_file = outside_inc.join("must-survive.bin");
            fs::write(&outside_inc_file, &payload).unwrap();

            let dist_profile = tgt.join("dist");
            fs::create_dir_all(&dist_profile).unwrap();
            std::os::unix::fs::symlink(&outside_inc, dist_profile.join("incremental")).unwrap();

            let triple_debug = tgt.join("aarch64-unknown-linux-gnu/debug");
            fs::create_dir_all(&triple_debug).unwrap();
            std::os::unix::fs::symlink(&outside_inc, triple_debug.join("incremental")).unwrap();

            let outside_profile = dir.0.join("outside-profile");
            fs::create_dir_all(outside_profile.join("incremental")).unwrap();
            let outside_prof_file = outside_profile.join("incremental/must-survive-2.bin");
            fs::write(&outside_prof_file, &payload).unwrap();
            std::os::unix::fs::symlink(&outside_profile, tgt.join("linked-profile")).unwrap();

            vec![outside_inc_file, outside_prof_file]
        };

        let (removed, freed) = strip_incremental_dirs(&tgt).unwrap();
        assert_eq!(
            removed, 3,
            "only the 3 real incremental/ dirs should be removed"
        );
        assert!(
            freed >= 3 * 64 * 1024,
            "expected >= 192 KiB freed, got {freed}"
        );

        assert!(!tgt.join("debug/incremental").exists());
        assert!(!tgt.join("release/incremental").exists());
        assert!(!tgt
            .join("aarch64-unknown-linux-gnu/release/incremental")
            .exists());

        for f in &keep_files {
            assert!(f.is_file(), "preserved file disappeared: {}", f.display());
        }

        #[cfg(unix)]
        {
            assert!(fs::symlink_metadata(tgt.join("dist/incremental"))
                .unwrap()
                .file_type()
                .is_symlink());
            assert!(
                fs::symlink_metadata(tgt.join("aarch64-unknown-linux-gnu/debug/incremental"))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert!(fs::symlink_metadata(tgt.join("linked-profile"))
                .unwrap()
                .file_type()
                .is_symlink());
            for f in &outside_keep_files {
                assert!(
                    f.is_file(),
                    "symlink target file was harmed: {}",
                    f.display()
                );
            }
        }
    }

    #[test]
    fn dir_size_bytes_deduplicates_hardlinks() {
        let dir = TempDir::new("dir-size");
        assert_eq!(dir_size_bytes(&dir.0.join("missing")), 0);

        let sub = dir.0.join("tree");
        fs::create_dir_all(&sub).unwrap();
        let file_a = sub.join("a.bin");
        fs::write(&file_a, vec![0xABu8; 128 * 1024]).unwrap();

        let size_one = dir_size_bytes(&sub);
        assert!(size_one >= 128 * 1024, "size_one={size_one}");

        let link_a = sub.join("a-hardlink.bin");
        fs::hard_link(&file_a, &link_a).unwrap();
        let size_hardlinked = dir_size_bytes(&sub);
        assert_eq!(
            size_hardlinked, size_one,
            "hardlink to same inode must not be double-counted"
        );

        let file_b = sub.join("b.bin");
        fs::write(&file_b, vec![0xCDu8; 128 * 1024]).unwrap();
        let size_two = dir_size_bytes(&sub);
        assert!(
            size_two >= size_one + 128 * 1024,
            "distinct file must add to total: size_one={size_one}, size_two={size_two}"
        );

        // Symlink to an external file must not count the target's blocks.
        #[cfg(unix)]
        {
            let outside = dir.0.join("outside.bin");
            fs::write(&outside, vec![0xEFu8; 256 * 1024]).unwrap();
            std::os::unix::fs::symlink(&outside, sub.join("ext-link")).unwrap();
            let size_with_symlink = dir_size_bytes(&sub);
            assert!(
                size_with_symlink < size_two + 128 * 1024,
                "symlink target must not be followed: before={size_two}, after={size_with_symlink}"
            );
        }
    }

    #[test]
    fn seed_refresh_trigger_checks_both_rev_and_rustc() {
        let rev = "abc123";
        let rustc = "rustc 1.98.1 (deadbeef 2026-09-01)";
        assert_eq!(
            seed_refresh_trigger(Some(rev), rev, Some(rustc), rustc),
            None
        );
        assert!(seed_refresh_trigger(Some("old"), rev, Some(rustc), rustc)
            .unwrap()
            .contains("origin/main"));
        assert!(seed_refresh_trigger(None, rev, Some(rustc), rustc)
            .unwrap()
            .contains("origin/main"));
        assert!(
            seed_refresh_trigger(Some(rev), rev, Some("rustc 1.97.0"), rustc)
                .unwrap()
                .contains("rustc")
        );
        assert!(seed_refresh_trigger(Some(rev), rev, None, rustc)
            .unwrap()
            .contains("rustc"));
    }

    #[cfg(unix)]
    #[test]
    fn seed_lock_allows_shared_and_serializes_exclusive() {
        use std::os::unix::io::AsRawFd as _;
        let dir = TempDir::new("seed-lock");
        let lock_path = dir.0.join("glyph-seed.lock");

        let sh1 = SeedLock::acquire(&lock_path, false).unwrap();
        let sh2 = SeedLock::acquire(&lock_path, false).unwrap();
        // While shared locks are held, non-blocking exclusive flock must fail with EWOULDBLOCK.
        let probe = File::options().write(true).open(&lock_path).unwrap();
        // SAFETY: `probe.as_raw_fd()` is a live open descriptor.
        let rc = unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(rc, -1, "exclusive lock must not succeed while shared held");
        drop(sh1);
        drop(sh2);

        let ex = SeedLock::acquire(&lock_path, true).unwrap();
        // SAFETY: `probe.as_raw_fd()` is a live open descriptor.
        let rc = unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
        assert_eq!(rc, -1, "shared lock must not succeed while exclusive held");
        drop(ex);
    }

    #[test]
    fn stripping_incremental_preserves_cargo_fingerprint_freshness() {
        let dir = TempDir::new("cargo-fresh");
        let pkg = dir.0.join("probe");
        let target = pkg.join("target");
        fs::create_dir_all(pkg.join("src")).unwrap();
        fs::write(
            pkg.join("Cargo.toml"),
            "[package]\nname = \"seed_gc_probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        fs::write(pkg.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();

        let first = Command::new("cargo")
            .args(["check", "--offline", "--target-dir"])
            .arg(&target)
            .current_dir(&pkg)
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .env("CARGO_INCREMENTAL", "1")
            .output()
            .expect("run initial cargo check --offline");
        assert!(
            first.status.success(),
            "initial cargo check --offline failed: {}",
            String::from_utf8_lossy(&first.stderr)
        );

        assert!(
            target.join("debug/incremental").is_dir(),
            "expected cargo check with CARGO_INCREMENTAL=1 to populate target/debug/incremental"
        );

        let (removed, freed) = strip_incremental_dirs(&target).unwrap();
        assert_eq!(removed, 1);
        assert!(freed > 0, "expected non-zero incremental bytes freed");
        assert!(!target.join("debug/incremental").exists());

        let second = Command::new("cargo")
            .args([
                "check",
                "--offline",
                "--message-format=json",
                "--target-dir",
            ])
            .arg(&target)
            .current_dir(&pkg)
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .env("CARGO_INCREMENTAL", "1")
            .output()
            .expect("run second cargo check --offline");
        assert!(
            second.status.success(),
            "second cargo check --offline failed: {}",
            String::from_utf8_lossy(&second.stderr)
        );

        let mut artifact_count = 0usize;
        for line in String::from_utf8_lossy(&second.stdout).lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if v["reason"].as_str() == Some("compiler-artifact") {
                artifact_count += 1;
                assert_eq!(
                    v["fresh"].as_bool(),
                    Some(true),
                    "expected fresh=true after stripping incremental/, got: {line}"
                );
            }
        }
        assert!(
            artifact_count >= 1,
            "expected at least one compiler-artifact message in cargo JSON output"
        );
    }
}
