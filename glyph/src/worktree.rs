//! Seeded copy-on-write worktree management (`cargo glyph wt start|clean|seed-refresh`).
//!
//! Clones a warm seed `target/` and rewrites cargo's fingerprints for the new path: `<repo>-<4char>`
//! layout, in-tree `<worktree>/target/`, equal-length `.fingerprint`/`.d`/`build/*/output` path
//! rewriting, mtime matching against `<repo>-seed`, and path-leak checks on seed builds.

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
    SeedRefresh,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RepoLayout {
    main: PathBuf,
    base: PathBuf,
    repo: String,
    seed_wt: PathBuf,
    seed_rev_file: PathBuf,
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
        Ok(Self {
            main,
            base,
            repo,
            seed_wt,
            seed_rev_file,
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
            collect_files_recursive(&build, Some("output"), &mut candidates);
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

fn seed_refresh(layout: &RepoLayout) -> ExitCode {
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
    let current_seed = fs::read_to_string(&layout.seed_rev_file)
        .ok()
        .map(|s| s.trim().to_string());
    if current_seed.as_deref() != Some(origin_main.as_str()) {
        println!("wt-start: the seed lags origin/main; refreshing it first");
        let code = seed_refresh(layout);
        if code != ExitCode::SUCCESS {
            return code;
        }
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
        WtCmd::SeedRefresh => seed_refresh(&layout),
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
}
