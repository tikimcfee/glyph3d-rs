//! Isolated rebuild cache-contract and regression harness (`cargo glyph bench-rebuild`).
//!
//! Clones the repository into a private `0700` scratch directory outside the checkout, builds the
//! pure-CPU slice `-p glyph-text -p glyph-layout --lib` (a mid->leaf cascade with zero GPU/VRAM
//! dependency), and verifies both timing and Cargo incremental/fingerprint cache contracts across:
//!
//! - `cold`: fresh target dir (`compiled_units >= 1`, captures baseline `.rmeta` SHA-256)
//! - `noop`: repeated zero-edit builds (`compiled_units == 0`, SHA-256 == baseline)
//! - `wt_cow`: copy-on-write worktree + target clone with `incremental/` stripped (`fresh_units > 0`
//!   and overall fresh/total unit hit ratio `>= 0.80`)
//! - `edit_leaf` / `revert_leaf`: unique non-inline probe appended to `crates/glyph-layout/src/lib.rs`
//!   (`compiled_units >= 1`, SHA-256 changes on edit and matches baseline byte-for-byte on revert)
//! - `edit_mid` / `revert_mid`: unique non-inline probe appended to `crates/glyph-text/src/lib.rs`
//!   (`compiled_units >= 2` for mid->leaf cascade, SHA-256 changes on edit and matches baseline on
//!   revert)
//!
//! Artifact hashing prefers `glyph-layout`'s `.rmeta` over `.rlib` because incremental `.rlib` `ar`
//! archives embed a random per-session nonce in `.rcgu.o` member filenames, whereas `.rmeta`
//! carries the deterministic crate metadata & SVH hash (changing on every leaf or mid edit and
//! returning byte-for-byte identical on revert).

use crate::paths::root as workspace_root;
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Current Schema version emitted and accepted by `bench-rebuild`.
pub const BENCH_REBUILD_SCHEMA: u32 = 1;
/// Repository name recorded in Schema-1 reports.
pub const BENCH_REBUILD_REPO: &str = "glyph3d-rs";
/// Package slice measured by `bench-rebuild`.
pub const BENCH_REBUILD_SLICE: &str = "glyph-text+glyph-layout";

const MIN_WT_COW_HIT_RATIO: f64 = 0.80;

/// Stdout rendering format for `cargo glyph bench-rebuild`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    /// Human-readable aligned summary table.
    Table,
    /// Pretty-printed JSON.
    Json,
}

/// CLI flags for `cargo glyph bench-rebuild`.
#[derive(Args, Debug, Clone)]
pub struct BenchRebuildArgs {
    /// Measured iterations per iterative scenario (`noop`, `edit_leaf`, `edit_mid`; 1..=20).
    #[arg(long, default_value_t = 3, value_name = "N")]
    pub runs: usize,
    /// Parent directory for the private `0700` scratch workspace (default: `/var/tmp` if it is a
    /// directory, else the OS temp dir). Must not be equal to or inside the repository checkout.
    #[arg(long, value_name = "DIR")]
    pub work_dir: Option<PathBuf>,
    /// Write the Schema-1 JSON report atomically (temp file + rename) to this path.
    #[arg(long, value_name = "FILE")]
    pub out: Option<PathBuf>,
    /// Output format on stdout (`table` or `json`).
    #[arg(long, value_enum, default_value_t = OutputFormat::Table)]
    pub format: OutputFormat,
    /// Compare against a baseline Schema-1 JSON report.
    #[arg(long, value_name = "BASE.json")]
    pub compare: Option<PathBuf>,
    /// Candidate Schema-1 JSON report for offline comparison without running cargo (requires
    /// `--compare`).
    #[arg(long, value_name = "NEW.json", requires = "compare")]
    pub candidate: Option<PathBuf>,
    /// Maximum allowed median wall-time regression percent before flagging (finite, `>= 0.0`).
    #[arg(long, default_value_t = 15.0, value_name = "PCT")]
    pub max_regression_pct: f64,
    /// Minimum absolute median wall-time increase in ms required to flag a regression (finite,
    /// `>= 0.0`).
    #[arg(long, default_value_t = 20.0, value_name = "MS")]
    pub noise_floor_ms: f64,
    /// Exit 1 on regression, missing scenario, or contract failure.
    #[arg(long)]
    pub fail_on_regression: bool,
    /// Skip the copy-on-write worktree clone (`wt_cow`) scenario.
    #[arg(long)]
    pub skip_wt_cow: bool,
    /// Retain the isolated scratch workspace instead of removing it on exit.
    #[arg(long)]
    pub keep_work: bool,
}

/// Schema-1 JSON report produced by `cargo glyph bench-rebuild`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BenchReport {
    pub schema: u32,
    pub repo: String,
    pub slice: String,
    pub git_rev: String,
    pub rustc_version: String,
    pub cargo_version: String,
    #[serde(default)]
    pub runs: usize,
    pub all_ok: bool,
    pub failures: Vec<String>,
    pub rows: Vec<ScenarioRow>,
}

/// Per-scenario measurement and cache-contract verdict inside [`BenchReport`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScenarioRow {
    pub scenario: String,
    pub runs: usize,
    pub wall_ms: Vec<f64>,
    pub min_wall_ms: f64,
    pub median_wall_ms: f64,
    pub max_wall_ms: f64,
    pub compiled_units: Vec<usize>,
    pub fresh_units: Vec<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_hit_ratio: Option<f64>,
    pub artifact_sha256: Vec<String>,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contract_errors: Vec<String>,
}

/// Result of comparing a candidate [`BenchReport`] against a baseline [`BenchReport`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CompareReport {
    pub schema: u32,
    pub max_regression_pct: f64,
    pub noise_floor_ms: f64,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    pub failures: Vec<String>,
    pub rows: Vec<CompareRow>,
}

/// Per-scenario delta inside [`CompareReport`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CompareRow {
    pub scenario: String,
    pub base_median_ms: f64,
    pub cand_median_ms: Option<f64>,
    pub delta_ms: Option<f64>,
    pub delta_pct: Option<f64>,
    pub status: String,
}

/// Parsed summary of one `cargo build --message-format=json` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoJsonSummary {
    pub compiled_units: usize,
    pub fresh_units: usize,
    /// Primary `glyph-layout` library artifact path (`.rmeta` preferred, `.rlib` fallback).
    pub layout_artifact: Option<PathBuf>,
}

/// Validates numeric ranges and flag combinations in [`BenchRebuildArgs`].
pub fn validate_args(args: &BenchRebuildArgs) -> Result<(), String> {
    if !(1..=20).contains(&args.runs) {
        return Err(format!("--runs must be in 1..=20 (got {})", args.runs));
    }
    if !args.max_regression_pct.is_finite() || args.max_regression_pct < 0.0 {
        return Err(format!(
            "--max-regression-pct must be finite and >= 0.0 (got {})",
            args.max_regression_pct
        ));
    }
    if !args.noise_floor_ms.is_finite() || args.noise_floor_ms < 0.0 {
        return Err(format!(
            "--noise-floor-ms must be finite and >= 0.0 (got {})",
            args.noise_floor_ms
        ));
    }
    if args.candidate.is_some() && args.compare.is_none() {
        return Err("--candidate requires --compare".to_owned());
    }
    Ok(())
}

/// Lexically resolves `path` against `cwd`, collapsing `.` and `..` without touching the
/// filesystem.
fn lexical_normalize(path: &Path, cwd: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

/// Canonicalizes `path` when it exists, or canonicalizes the deepest existing ancestor and appends
/// normalized remaining components.
fn canonicalize_best_effort(path: &Path, cwd: &Path) -> PathBuf {
    let abs = lexical_normalize(path, cwd);
    if let Ok(canon) = fs::canonicalize(&abs) {
        return canon;
    }
    let mut tail: Vec<Component<'_>> = Vec::new();
    let mut cur = abs.as_path();
    loop {
        if let Ok(canon) = fs::canonicalize(cur) {
            let mut out = canon;
            for comp in tail.into_iter().rev() {
                match comp {
                    Component::CurDir => {}
                    Component::ParentDir => {
                        out.pop();
                    }
                    Component::Normal(seg) => out.push(seg),
                    _ => {}
                }
            }
            return out;
        }
        let mut comps = cur.components();
        let Some(last) = comps.next_back() else {
            break;
        };
        match last {
            Component::Normal(_) | Component::CurDir | Component::ParentDir => {
                tail.push(last);
                cur = comps.as_path();
            }
            _ => break,
        }
    }
    abs
}

/// Refuses any `work_dir` equal to or inside `repo` under BOTH lexical and canonical ancestry
/// checks, so scratch files never pollute or symlink back into the checkout.
pub fn validate_work_dir_outside_repo_at(
    work_dir: &Path,
    repo: &Path,
    cwd: &Path,
) -> Result<(), String> {
    let lex_work = lexical_normalize(work_dir, cwd);
    let lex_repo = lexical_normalize(repo, cwd);
    if lex_work == lex_repo || lex_work.starts_with(&lex_repo) {
        return Err(format!(
            "--work-dir {} must not be equal to or inside repository {} (lexical check)",
            lex_work.display(),
            lex_repo.display()
        ));
    }
    let canon_work = canonicalize_best_effort(work_dir, cwd);
    let canon_repo = canonicalize_best_effort(repo, cwd);
    if canon_work == canon_repo || canon_work.starts_with(&canon_repo) {
        return Err(format!(
            "--work-dir {} resolves to {} inside repository {} (canonical check)",
            work_dir.display(),
            canon_work.display(),
            canon_repo.display()
        ));
    }
    Ok(())
}

/// Parses stdout from `cargo build --message-format=json`, counting fresh vs compiled
/// `compiler-artifact` units and extracting the primary `glyph-layout` library artifact path
/// (preferring `.rmeta` for incremental-session determinism, with `.rlib` fallback).
pub fn parse_cargo_json(stdout: &str) -> CargoJsonSummary {
    let mut compiled_units = 0usize;
    let mut fresh_units = 0usize;
    let mut layout_artifact: Option<PathBuf> = None;

    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        if v.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-artifact") {
            continue;
        }
        let fresh = v
            .get("fresh")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if fresh {
            fresh_units += 1;
        } else {
            compiled_units += 1;
        }

        let target = v.get("target");
        let name = target
            .and_then(|t| t.get("name"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if name != "glyph-layout" && name != "glyph_layout" {
            continue;
        }
        let is_lib = match target
            .and_then(|t| t.get("kind"))
            .and_then(serde_json::Value::as_array)
        {
            Some(kinds) => kinds
                .iter()
                .any(|k| matches!(k.as_str(), Some("lib" | "rlib"))),
            None => true,
        };
        if !is_lib {
            continue;
        }
        if let Some(filenames) = v.get("filenames").and_then(serde_json::Value::as_array) {
            let mut rmeta: Option<PathBuf> = None;
            let mut rlib: Option<PathBuf> = None;
            for item in filenames {
                let Some(s) = item.as_str() else { continue };
                if s.ends_with(".rmeta") && rmeta.is_none() {
                    rmeta = Some(PathBuf::from(s));
                } else if s.ends_with(".rlib") && rlib.is_none() {
                    rlib = Some(PathBuf::from(s));
                }
            }
            if let Some(picked) = rmeta.or(rlib) {
                layout_artifact = Some(picked);
            }
        }
    }

    CargoJsonSummary {
        compiled_units,
        fresh_units,
        layout_artifact,
    }
}

fn round2(val: f64) -> f64 {
    (val * 100.0).round() / 100.0
}

fn round4(val: f64) -> f64 {
    (val * 10_000.0).round() / 10_000.0
}

fn stats_ms(samples: &[f64]) -> (f64, f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let min = sorted[0];
    let max = sorted[sorted.len() - 1];
    let mid = sorted.len() / 2;
    let median = if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        round2((sorted[mid - 1] + sorted[mid]) / 2.0)
    };
    (min, median, max)
}

/// Compares `cand` against `base`, gating `all_ok`, missing baseline rows, and `median_wall_ms`
/// regression when BOTH `delta_pct > max_regression_pct` AND `delta_ms > noise_floor_ms`.
pub fn compare_reports(
    base: &BenchReport,
    cand: &BenchReport,
    max_regression_pct: f64,
    noise_floor_ms: f64,
) -> CompareReport {
    let mut failures = Vec::new();
    let mut warnings = Vec::new();
    if base.schema != BENCH_REBUILD_SCHEMA {
        failures.push(format!(
            "unsupported baseline schema {} (expected {BENCH_REBUILD_SCHEMA})",
            base.schema
        ));
    }
    if cand.schema != BENCH_REBUILD_SCHEMA {
        failures.push(format!(
            "unsupported candidate schema {} (expected {BENCH_REBUILD_SCHEMA})",
            cand.schema
        ));
    }
    if base.repo != cand.repo {
        failures.push(format!(
            "report repo mismatch: baseline `{}` vs candidate `{}`",
            base.repo, cand.repo
        ));
    }
    if base.slice != cand.slice {
        failures.push(format!(
            "report slice mismatch: baseline `{}` vs candidate `{}`",
            base.slice, cand.slice
        ));
    }
    if base.rustc_version != cand.rustc_version {
        warnings.push(format!(
            "rustc_version differs: baseline `{}` vs candidate `{}`",
            base.rustc_version, cand.rustc_version
        ));
    }
    if base.runs != cand.runs {
        warnings.push(format!(
            "measured runs differ: baseline {} vs candidate {}",
            base.runs, cand.runs
        ));
    }
    if !base.all_ok {
        failures.push(format!(
            "baseline report failed contract check (all_ok=false: {})",
            if base.failures.is_empty() {
                "unspecified".to_owned()
            } else {
                base.failures.join("; ")
            }
        ));
    }
    if !cand.all_ok {
        failures.push(format!(
            "candidate report failed contract check (all_ok=false: {})",
            if cand.failures.is_empty() {
                "unspecified".to_owned()
            } else {
                cand.failures.join("; ")
            }
        ));
    }
    if base.rows.is_empty() {
        failures.push("baseline report contains no scenario rows".to_owned());
    }

    let cand_by_name: BTreeMap<&str, &ScenarioRow> =
        cand.rows.iter().map(|r| (r.scenario.as_str(), r)).collect();

    let mut rows = Vec::with_capacity(base.rows.len());
    for base_row in &base.rows {
        let Some(cand_row) = cand_by_name.get(base_row.scenario.as_str()).copied() else {
            failures.push(format!(
                "missing scenario `{}` in candidate report",
                base_row.scenario
            ));
            rows.push(CompareRow {
                scenario: base_row.scenario.clone(),
                base_median_ms: base_row.median_wall_ms,
                cand_median_ms: None,
                delta_ms: None,
                delta_pct: None,
                status: "missing".to_owned(),
            });
            continue;
        };

        if !base_row.median_wall_ms.is_finite()
            || base_row.median_wall_ms < 0.0
            || !cand_row.median_wall_ms.is_finite()
            || cand_row.median_wall_ms < 0.0
        {
            failures.push(format!(
                "invalid median_wall_ms in `{}`: base={}, cand={}",
                base_row.scenario, base_row.median_wall_ms, cand_row.median_wall_ms
            ));
            rows.push(CompareRow {
                scenario: base_row.scenario.clone(),
                base_median_ms: base_row.median_wall_ms,
                cand_median_ms: Some(cand_row.median_wall_ms),
                delta_ms: None,
                delta_pct: None,
                status: "invalid".to_owned(),
            });
            continue;
        }

        let delta_ms = round2(cand_row.median_wall_ms - base_row.median_wall_ms);
        let delta_pct = if base_row.median_wall_ms > 0.0 {
            Some(round2((delta_ms / base_row.median_wall_ms) * 100.0))
        } else if delta_ms == 0.0 {
            Some(0.0)
        } else {
            None
        };

        let status = if !base_row.ok || !cand_row.ok {
            failures.push(format!(
                "scenario `{}` failed cache contract (base.ok={}, cand.ok={})",
                base_row.scenario, base_row.ok, cand_row.ok
            ));
            "contract_fail".to_owned()
        } else {
            let pct_regressed = delta_pct.map_or(delta_ms > 0.0, |pct| pct > max_regression_pct);
            if pct_regressed && delta_ms > noise_floor_ms {
                let pct_str = delta_pct.map_or_else(|| "inf".to_owned(), |p| format!("{p:+.1}%"));
                failures.push(format!(
                    "regression in `{}`: {:.2} ms -> {:.2} ms ({:+.2} ms, {}; limits: >{:.1}% and >{:.1} ms)",
                    base_row.scenario,
                    base_row.median_wall_ms,
                    cand_row.median_wall_ms,
                    delta_ms,
                    pct_str,
                    max_regression_pct,
                    noise_floor_ms
                ));
                "regressed".to_owned()
            } else if delta_ms < -noise_floor_ms
                && delta_pct.is_some_and(|pct| pct < -max_regression_pct)
            {
                "improved".to_owned()
            } else {
                "ok".to_owned()
            }
        };

        rows.push(CompareRow {
            scenario: base_row.scenario.clone(),
            base_median_ms: base_row.median_wall_ms,
            cand_median_ms: Some(cand_row.median_wall_ms),
            delta_ms: Some(delta_ms),
            delta_pct,
            status,
        });
    }

    CompareReport {
        schema: BENCH_REBUILD_SCHEMA,
        max_regression_pct,
        noise_floor_ms,
        passed: failures.is_empty(),
        warnings,
        failures,
        rows,
    }
}

/// Removes the isolated scratch workspace on drop unless `--keep-work` was set.
struct ScratchGuard {
    path: PathBuf,
    keep: bool,
}

impl Drop for ScratchGuard {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn default_work_parent() -> PathBuf {
    let var_tmp = Path::new("/var/tmp");
    if var_tmp.is_dir() {
        var_tmp.to_path_buf()
    } else {
        std::env::temp_dir()
    }
}

fn create_private_scratch(parent: &Path, keep: bool) -> Result<ScratchGuard, String> {
    fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create work-dir {}: {e}", parent.display()))?;
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }

    for attempt in 0u32..100 {
        let dir = parent.join(format!("glyph-bench-rebuild-{pid}-{nanos}-{attempt}"));
        match builder.create(&dir) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                        .map_err(|e| format!("chmod 0700 {}: {e}", dir.display()))?;
                }
                return Ok(ScratchGuard { path: dir, keep });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "failed to create scratch directory {}: {e}",
                    dir.display()
                ));
            }
        }
    }
    Err(format!(
        "could not allocate unique scratch directory under {}",
        parent.display()
    ))
}

fn clone_repo_isolated(src: &Path, dst: &Path) -> Result<(), String> {
    let out = Command::new("git")
        .args(["clone", "--local", "--quiet", "--no-hardlinks"])
        .arg(src)
        .arg(dst)
        .output()
        .map_err(|e| format!("failed to run git clone: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git clone --local {} -> {} failed: {}",
            src.display(),
            dst.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("mkdir {}: {e}", dst.display()))?;
    let entries = fs::read_dir(src).map_err(|e| format!("read_dir {}: {e}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read_dir entry {}: {e}", src.display()))?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let ft = entry
            .file_type()
            .map_err(|e| format!("file_type {}: {e}", src_path.display()))?;
        if ft.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if ft.is_symlink() {
            #[cfg(unix)]
            {
                let target = fs::read_link(&src_path)
                    .map_err(|e| format!("read_link {}: {e}", src_path.display()))?;
                std::os::unix::fs::symlink(&target, &dst_path)
                    .map_err(|e| format!("symlink {}: {e}", dst_path.display()))?;
            }
            #[cfg(not(unix))]
            {
                fs::copy(&src_path, &dst_path)
                    .map_err(|e| format!("copy {}: {e}", src_path.display()))?;
            }
        } else {
            fs::copy(&src_path, &dst_path).map_err(|e| {
                format!("copy {} -> {}: {e}", src_path.display(), dst_path.display())
            })?;
        }
    }
    Ok(())
}

fn copy_target_cow(src: &Path, dst: &Path) -> Result<(), String> {
    let cp_ok = if cfg!(target_os = "macos") {
        Command::new("cp")
            .args(["-c", "-R"])
            .arg(src)
            .arg(dst)
            .status()
            .is_ok_and(|s| s.success())
    } else if cfg!(target_os = "linux") {
        Command::new("cp")
            .args(["-a", "--reflink=auto"])
            .arg(src)
            .arg(dst)
            .status()
            .is_ok_and(|s| s.success())
    } else {
        false
    };
    if cp_ok {
        return Ok(());
    }
    if dst.exists() {
        let _ = fs::remove_dir_all(dst);
    }
    copy_dir_recursive(src, dst)
}

fn tool_version(program: &str, args: &[&str], cwd: &Path) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("failed to run {program} {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        return Err(format!(
            "{program} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

struct BuildMeasurement {
    wall_ms: f64,
    compiled_units: usize,
    fresh_units: usize,
    artifact_sha256: String,
}

fn run_slice_build(repo_dir: &Path, target_dir: &Path) -> Result<BuildMeasurement, String> {
    let start = Instant::now();
    // Preserve host `~/.cargo/config.toml` and rustflags so we measure real host builds.
    let out = Command::new("cargo")
        .current_dir(repo_dir)
        .env("CARGO_TARGET_DIR", target_dir)
        .args([
            "build",
            "--message-format=json",
            "-p",
            "glyph-text",
            "-p",
            "glyph-layout",
            "--lib",
        ])
        .output()
        .map_err(|e| format!("failed to run cargo build: {e}"))?;
    let wall_ms = round2(start.elapsed().as_secs_f64() * 1000.0);
    if !out.status.success() {
        return Err(format!(
            "cargo build -p glyph-text -p glyph-layout --lib failed ({}):\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let summary = parse_cargo_json(&stdout);
    let artifact = summary.layout_artifact.ok_or_else(|| {
        "cargo build --message-format=json emitted no glyph-layout .rmeta/.rlib artifact".to_owned()
    })?;
    let artifact_sha256 = crate::release::sha256_file_hex(&artifact)?;
    Ok(BuildMeasurement {
        wall_ms,
        compiled_units: summary.compiled_units,
        fresh_units: summary.fresh_units,
        artifact_sha256,
    })
}

fn build_row(
    scenario: &str,
    measurements: &[BuildMeasurement],
    external_hit_ratio: Option<f64>,
    contract_errors: Vec<String>,
) -> ScenarioRow {
    let wall_ms: Vec<f64> = measurements.iter().map(|m| m.wall_ms).collect();
    let (min_wall_ms, median_wall_ms, max_wall_ms) = stats_ms(&wall_ms);
    let compiled_units: Vec<usize> = measurements.iter().map(|m| m.compiled_units).collect();
    let fresh_units: Vec<usize> = measurements.iter().map(|m| m.fresh_units).collect();
    let artifact_sha256: Vec<String> = measurements
        .iter()
        .map(|m| m.artifact_sha256.clone())
        .collect();
    let ok = contract_errors.is_empty();
    ScenarioRow {
        scenario: scenario.to_owned(),
        runs: measurements.len(),
        wall_ms,
        min_wall_ms,
        median_wall_ms,
        max_wall_ms,
        compiled_units,
        fresh_units,
        external_hit_ratio,
        artifact_sha256,
        ok,
        contract_errors,
    }
}

fn run_benchmarks(repo: &Path, args: &BenchRebuildArgs) -> Result<BenchReport, String> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| repo.to_path_buf());
    let work_parent = args.work_dir.clone().unwrap_or_else(default_work_parent);
    validate_work_dir_outside_repo_at(&work_parent, repo, &cwd)?;

    let scratch = create_private_scratch(&work_parent, args.keep_work)?;
    // Re-check canonical ancestry after creating parent/scratch in case of intermediate symlinks.
    validate_work_dir_outside_repo_at(&scratch.path, repo, &cwd)?;

    if args.keep_work {
        eprintln!(
            "note  keeping scratch workspace at {}",
            scratch.path.display()
        );
    }

    let iso_repo = scratch.path.join("repo");
    let iso_target = scratch.path.join("target");
    clone_repo_isolated(repo, &iso_repo)?;

    let git_rev = tool_version("git", &["rev-parse", "--short", "HEAD"], &iso_repo)?;
    let rustc_version = tool_version("rustc", &["--version"], &iso_repo)?;
    let cargo_version = tool_version("cargo", &["--version"], &iso_repo)?;

    let mut rows = Vec::new();
    let mut failures = Vec::new();

    // 1. cold (1 run)
    let cold_m = run_slice_build(&iso_repo, &iso_target)?;
    let baseline_sha = cold_m.artifact_sha256.clone();
    let mut cold_errs = Vec::new();
    if cold_m.compiled_units < 1 {
        cold_errs.push(format!(
            "cold: expected compiled_units >= 1, got {}",
            cold_m.compiled_units
        ));
    }
    failures.extend(cold_errs.iter().cloned());
    rows.push(build_row("cold", &[cold_m], None, cold_errs));

    // 2. noop (args.runs runs)
    let mut noop_ms = Vec::with_capacity(args.runs);
    let mut noop_errs = Vec::new();
    for run_idx in 1..=args.runs {
        let m = run_slice_build(&iso_repo, &iso_target)?;
        if m.compiled_units != 0 {
            noop_errs.push(format!(
                "noop run {run_idx}: expected compiled_units == 0, got {}",
                m.compiled_units
            ));
        }
        if m.artifact_sha256 != baseline_sha {
            noop_errs.push(format!(
                "noop run {run_idx}: artifact sha256 drifted ({} != {baseline_sha})",
                m.artifact_sha256
            ));
        }
        noop_ms.push(m);
    }
    failures.extend(noop_errs.iter().cloned());
    rows.push(build_row("noop", &noop_ms, None, noop_errs));

    // 3. wt_cow (1 run unless --skip-wt-cow)
    if !args.skip_wt_cow {
        let cow_repo = scratch.path.join("repo-cow");
        let cow_target = scratch.path.join("target-cow");
        clone_repo_isolated(&iso_repo, &cow_repo)?;
        copy_target_cow(&iso_target, &cow_target)?;
        let _ = crate::worktree::strip_incremental_dirs(&cow_target)?;
        let cow_m = run_slice_build(&cow_repo, &cow_target)?;
        let total = cow_m.fresh_units + cow_m.compiled_units;
        let ratio = if total > 0 {
            cow_m.fresh_units as f64 / total as f64
        } else {
            0.0
        };
        let mut cow_errs = Vec::new();
        if cow_m.fresh_units == 0 {
            cow_errs.push("wt_cow: expected fresh_units > 0, got 0".to_owned());
        }
        if ratio < MIN_WT_COW_HIT_RATIO {
            cow_errs.push(format!(
                "wt_cow: external dep hit ratio {:.3} < {:.2} ({}/{} fresh)",
                ratio, MIN_WT_COW_HIT_RATIO, cow_m.fresh_units, total
            ));
        }
        failures.extend(cow_errs.iter().cloned());
        rows.push(build_row("wt_cow", &[cow_m], Some(round4(ratio)), cow_errs));
    }

    // 4. edit_leaf (args.runs runs) + 5. revert_leaf (1 run)
    let leaf_file = iso_repo.join("crates/glyph-layout/src/lib.rs");
    let leaf_orig =
        fs::read(&leaf_file).map_err(|e| format!("failed to read {}: {e}", leaf_file.display()))?;
    let mut edit_leaf_ms = Vec::with_capacity(args.runs);
    let mut edit_leaf_errs = Vec::new();
    for run_idx in 1..=args.runs {
        let mut perturbed = leaf_orig.clone();
        let probe = format!(
            "\n#[doc(hidden)]\n#[inline(never)]\npub fn __bench_rebuild_leaf_probe() -> u32 {{\n    // bench-rebuild leaf probe {}\n    0x1111_{run_idx:04x}\n}}\n",
            "x".repeat(run_idx),
        );
        perturbed.extend_from_slice(probe.as_bytes());
        fs::write(&leaf_file, &perturbed)
            .map_err(|e| format!("failed to write {}: {e}", leaf_file.display()))?;
        let m = run_slice_build(&iso_repo, &iso_target)?;
        if m.compiled_units < 1 {
            edit_leaf_errs.push(format!(
                "edit_leaf run {run_idx}: expected compiled_units >= 1, got {}",
                m.compiled_units
            ));
        }
        if m.artifact_sha256 == baseline_sha {
            edit_leaf_errs.push(format!(
                "edit_leaf run {run_idx}: artifact sha256 did not change from baseline ({baseline_sha})"
            ));
        }
        edit_leaf_ms.push(m);
    }
    failures.extend(edit_leaf_errs.iter().cloned());
    rows.push(build_row("edit_leaf", &edit_leaf_ms, None, edit_leaf_errs));

    fs::write(&leaf_file, &leaf_orig)
        .map_err(|e| format!("failed to restore {}: {e}", leaf_file.display()))?;
    let rev_leaf_m = run_slice_build(&iso_repo, &iso_target)?;
    let mut rev_leaf_errs = Vec::new();
    if rev_leaf_m.compiled_units < 1 {
        rev_leaf_errs.push(format!(
            "revert_leaf: expected compiled_units >= 1, got {}",
            rev_leaf_m.compiled_units
        ));
    }
    if rev_leaf_m.artifact_sha256 != baseline_sha {
        rev_leaf_errs.push(format!(
            "revert_leaf: artifact sha256 did not match baseline ({} != {baseline_sha})",
            rev_leaf_m.artifact_sha256
        ));
    }
    failures.extend(rev_leaf_errs.iter().cloned());
    rows.push(build_row("revert_leaf", &[rev_leaf_m], None, rev_leaf_errs));

    // 6. edit_mid (args.runs runs) + 7. revert_mid (1 run)
    let mid_file = iso_repo.join("crates/glyph-text/src/lib.rs");
    let mid_orig =
        fs::read(&mid_file).map_err(|e| format!("failed to read {}: {e}", mid_file.display()))?;
    let mut edit_mid_ms = Vec::with_capacity(args.runs);
    let mut edit_mid_errs = Vec::new();
    for run_idx in 1..=args.runs {
        let mut perturbed = mid_orig.clone();
        let probe = format!(
            "\n#[doc(hidden)]\n#[inline(never)]\npub fn __bench_rebuild_mid_probe() -> u32 {{\n    // bench-rebuild mid probe {}\n    0x2222_{run_idx:04x}\n}}\n",
            "x".repeat(run_idx),
        );
        perturbed.extend_from_slice(probe.as_bytes());
        fs::write(&mid_file, &perturbed)
            .map_err(|e| format!("failed to write {}: {e}", mid_file.display()))?;
        let m = run_slice_build(&iso_repo, &iso_target)?;
        if m.compiled_units < 2 {
            edit_mid_errs.push(format!(
                "edit_mid run {run_idx}: expected compiled_units >= 2 (mid->leaf cascade), got {}",
                m.compiled_units
            ));
        }
        if m.artifact_sha256 == baseline_sha {
            edit_mid_errs.push(format!(
                "edit_mid run {run_idx}: artifact sha256 did not change from baseline ({baseline_sha})"
            ));
        }
        edit_mid_ms.push(m);
    }
    failures.extend(edit_mid_errs.iter().cloned());
    rows.push(build_row("edit_mid", &edit_mid_ms, None, edit_mid_errs));

    fs::write(&mid_file, &mid_orig)
        .map_err(|e| format!("failed to restore {}: {e}", mid_file.display()))?;
    let rev_mid_m = run_slice_build(&iso_repo, &iso_target)?;
    let mut rev_mid_errs = Vec::new();
    if rev_mid_m.compiled_units < 2 {
        rev_mid_errs.push(format!(
            "revert_mid: expected compiled_units >= 2 (mid->leaf cascade), got {}",
            rev_mid_m.compiled_units
        ));
    }
    if rev_mid_m.artifact_sha256 != baseline_sha {
        rev_mid_errs.push(format!(
            "revert_mid: artifact sha256 did not match baseline ({} != {baseline_sha})",
            rev_mid_m.artifact_sha256
        ));
    }
    failures.extend(rev_mid_errs.iter().cloned());
    rows.push(build_row("revert_mid", &[rev_mid_m], None, rev_mid_errs));

    Ok(BenchReport {
        schema: BENCH_REBUILD_SCHEMA,
        repo: BENCH_REBUILD_REPO.to_owned(),
        slice: BENCH_REBUILD_SLICE.to_owned(),
        git_rev,
        rustc_version,
        cargo_version,
        runs: args.runs,
        all_ok: failures.is_empty(),
        failures,
        rows,
    })
}

fn read_report_json(path: &Path) -> Result<BenchReport, String> {
    let text =
        fs::read_to_string(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let report: BenchReport = serde_json::from_str(&text)
        .map_err(|e| format!("failed to parse {}: {e}", path.display()))?;
    if report.schema != BENCH_REBUILD_SCHEMA {
        return Err(format!(
            "{}: unsupported schema {} (expected {BENCH_REBUILD_SCHEMA})",
            path.display(),
            report.schema
        ));
    }
    Ok(report)
}

/// Atomically writes pretty-printed JSON to `path` via a unique sibling temp file and rename.
pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let mut text = serde_json::to_string_pretty(value)
        .map_err(|e| format!("failed to serialize JSON: {e}"))?;
    text.push('\n');
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "bench-rebuild.json".to_owned());
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    for attempt in 0u32..100 {
        let tmp = path.with_file_name(format!(".{file_name}.tmp.{pid}.{nanos}.{attempt}"));
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(mut file) => {
                if let Err(e) = file.write_all(text.as_bytes()).and_then(|()| file.flush()) {
                    let _ = fs::remove_file(&tmp);
                    return Err(format!("failed to write {}: {e}", tmp.display()));
                }
                drop(file);
                if let Err(e) = fs::rename(&tmp, path) {
                    let _ = fs::remove_file(&tmp);
                    return Err(format!(
                        "failed to rename {} -> {}: {e}",
                        tmp.display(),
                        path.display()
                    ));
                }
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("failed to create {}: {e}", tmp.display())),
        }
    }
    Err(format!(
        "could not create temp file beside {}",
        path.display()
    ))
}

fn format_report_table(report: &BenchReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "bench-rebuild  repo={}  slice={}  rev={}\n",
        report.repo, report.slice, report.git_rev
    ));
    out.push_str(&format!("  rustc: {}\n", report.rustc_version));
    out.push_str(&format!("  cargo: {}\n\n", report.cargo_version));
    out.push_str(&format!(
        "{:<13} {:>4} {:>10} {:>10} {:>10} {:>9} {:>7} {:>8}  STATUS\n",
        "SCENARIO", "RUNS", "MIN(ms)", "MED(ms)", "MAX(ms)", "COMPILED", "FRESH", "HIT%"
    ));
    for row in &report.rows {
        let comp = row.compiled_units.last().copied().unwrap_or(0);
        let fresh = row.fresh_units.last().copied().unwrap_or(0);
        let hit = row
            .external_hit_ratio
            .map_or_else(|| "-".to_owned(), |r| format!("{:.1}%", r * 100.0));
        let status = if row.ok { "PASS" } else { "FAIL" };
        out.push_str(&format!(
            "{:<13} {:>4} {:>10.2} {:>10.2} {:>10.2} {:>9} {:>7} {:>8}  {status}\n",
            row.scenario,
            row.runs,
            row.min_wall_ms,
            row.median_wall_ms,
            row.max_wall_ms,
            comp,
            fresh,
            hit
        ));
    }
    if !report.failures.is_empty() {
        out.push_str("\nContract failures:\n");
        for f in &report.failures {
            out.push_str(&format!("  - {f}\n"));
        }
    }
    out.push_str(&format!(
        "\nOVERALL: {}\n",
        if report.all_ok { "PASS" } else { "FAIL" }
    ));
    out
}

fn format_compare_table(cmp: &CompareReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "bench-rebuild compare  max_regression={:.1}%  noise_floor={:.1}ms\n\n",
        cmp.max_regression_pct, cmp.noise_floor_ms
    ));
    out.push_str(&format!(
        "{:<13} {:>10} {:>10} {:>10} {:>9}  STATUS\n",
        "SCENARIO", "BASE(ms)", "CAND(ms)", "DELTA(ms)", "DELTA%"
    ));
    for row in &cmp.rows {
        let cand = row
            .cand_median_ms
            .map_or_else(|| "-".to_owned(), |v| format!("{v:.2}"));
        let delta = row
            .delta_ms
            .map_or_else(|| "-".to_owned(), |v| format!("{v:+.2}"));
        let pct = row
            .delta_pct
            .map_or_else(|| "-".to_owned(), |v| format!("{v:+.1}%"));
        out.push_str(&format!(
            "{:<13} {:>10.2} {:>10} {:>10} {:>9}  {}\n",
            row.scenario, row.base_median_ms, cand, delta, pct, row.status
        ));
    }
    if !cmp.warnings.is_empty() {
        out.push_str("\nWarnings:\n");
        for w in &cmp.warnings {
            out.push_str(&format!("  - {w}\n"));
        }
    }
    if !cmp.failures.is_empty() {
        out.push_str("\nGate failures:\n");
        for f in &cmp.failures {
            out.push_str(&format!("  - {f}\n"));
        }
    }
    out.push_str(&format!(
        "\nCOMPARE: {}\n",
        if cmp.passed { "PASS" } else { "FAIL" }
    ));
    out
}

/// Entry point for `cargo glyph bench-rebuild`.
pub fn run_bench_rebuild(args: BenchRebuildArgs) -> ExitCode {
    if let Err(e) = validate_args(&args) {
        eprintln!("FAIL  {e}");
        return ExitCode::from(1);
    }

    // Offline compare mode: `--compare BASE.json --candidate NEW.json`.
    if let (Some(base_path), Some(cand_path)) = (&args.compare, &args.candidate) {
        let base = match read_report_json(base_path) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("FAIL  {e}");
                return ExitCode::from(1);
            }
        };
        let cand = match read_report_json(cand_path) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("FAIL  {e}");
                return ExitCode::from(1);
            }
        };
        let cmp = compare_reports(&base, &cand, args.max_regression_pct, args.noise_floor_ms);
        if let Some(out_path) = &args.out {
            if let Err(e) = write_json_atomic(out_path, &cmp) {
                eprintln!("FAIL  {e}");
                return ExitCode::from(1);
            }
        }
        match args.format {
            OutputFormat::Json => {
                println!("{}", serde_json::to_string_pretty(&cmp).unwrap_or_default());
            }
            OutputFormat::Table => print!("{}", format_compare_table(&cmp)),
        }
        return if args.fail_on_regression && !cmp.passed {
            ExitCode::from(1)
        } else {
            ExitCode::SUCCESS
        };
    }

    let repo = workspace_root();
    let report = match run_benchmarks(&repo, &args) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("FAIL  {e}");
            return ExitCode::from(1);
        }
    };

    if let Some(out_path) = &args.out {
        if let Err(e) = write_json_atomic(out_path, &report) {
            eprintln!("FAIL  {e}");
            return ExitCode::from(1);
        }
    }

    if let Some(base_path) = &args.compare {
        let base = match read_report_json(base_path) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("FAIL  {e}");
                return ExitCode::from(1);
            }
        };
        let cmp = compare_reports(&base, &report, args.max_regression_pct, args.noise_floor_ms);
        match args.format {
            OutputFormat::Json => {
                println!("{}", serde_json::to_string_pretty(&cmp).unwrap_or_default());
            }
            OutputFormat::Table => {
                print!("{}", format_report_table(&report));
                println!();
                print!("{}", format_compare_table(&cmp));
            }
        }
        return if !report.all_ok || (args.fail_on_regression && !cmp.passed) {
            ExitCode::from(1)
        } else {
            ExitCode::SUCCESS
        };
    }

    match args.format {
        OutputFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_default()
            );
        }
        OutputFormat::Table => print!("{}", format_report_table(&report)),
    }
    if report.all_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::payload::Scratch;

    fn sample_row(scenario: &str, median_wall_ms: f64, ok: bool) -> ScenarioRow {
        ScenarioRow {
            scenario: scenario.to_owned(),
            runs: 3,
            wall_ms: vec![median_wall_ms; 3],
            min_wall_ms: median_wall_ms,
            median_wall_ms,
            max_wall_ms: median_wall_ms,
            compiled_units: vec![1; 3],
            fresh_units: vec![99; 3],
            external_hit_ratio: None,
            artifact_sha256: vec!["deadbeef".to_owned(); 3],
            ok,
            contract_errors: if ok {
                Vec::new()
            } else {
                vec![format!("{scenario}: contract failed")]
            },
        }
    }

    fn sample_report(rows: Vec<ScenarioRow>, all_ok: bool) -> BenchReport {
        BenchReport {
            schema: BENCH_REBUILD_SCHEMA,
            repo: BENCH_REBUILD_REPO.to_owned(),
            slice: BENCH_REBUILD_SLICE.to_owned(),
            git_rev: "abc1234".to_owned(),
            rustc_version: "rustc 1.101.0".to_owned(),
            cargo_version: "cargo 1.101.0".to_owned(),
            runs: 3,
            all_ok,
            failures: if all_ok {
                Vec::new()
            } else {
                vec!["contract failure".to_owned()]
            },
            rows,
        }
    }

    #[test]
    fn cargo_json_parser_counts_fresh_compiled_and_prefers_rmeta() {
        let stream = concat!(
            "not json warning line\n",
            r#"{"reason":"compiler-message","message":{"rendered":"hi"}}"#,
            "\n",
            r#"{"reason":"compiler-artifact","fresh":true,"target":{"name":"rayon","kind":["lib"]},"filenames":["/t/librayon.rlib"]}"#,
            "\n",
            // Missing `"fresh"` defaults to `false` (counts as compiled, not fresh).
            r#"{"reason":"compiler-artifact","target":{"name":"glyph_text","kind":["lib"]},"filenames":["/t/libglyph_text.rlib","/t/libglyph_text.rmeta"]}"#,
            "\n",
            r#"{"reason":"compiler-artifact","fresh":false,"target":{"name":"glyph_layout","kind":["lib"]},"filenames":["/t/libglyph_layout.rlib","/t/libglyph_layout.rmeta"]}"#,
            "\n",
            // `custom-build` carrying a `.rmeta` must be ignored by the target `kind` filter.
            r#"{"reason":"compiler-artifact","fresh":false,"target":{"name":"glyph-layout","kind":["custom-build"]},"filenames":["/t/build-script-build","/t/build_script.rmeta"]}"#,
            "\n",
            r#"{"reason":"build-finished","success":true}"#,
            "\n",
        );
        let parsed = parse_cargo_json(stream);
        assert_eq!(parsed.fresh_units, 1);
        assert_eq!(parsed.compiled_units, 3);
        assert_eq!(
            parsed.layout_artifact,
            Some(PathBuf::from("/t/libglyph_layout.rmeta"))
        );

        // Falls back to `.rlib` when `.rmeta` is absent.
        let rlib_only = r#"{"reason":"compiler-artifact","fresh":true,"target":{"name":"glyph-layout","kind":["lib"]},"filenames":["/t/libglyph_layout.rlib"]}"#;
        let parsed = parse_cargo_json(rlib_only);
        assert_eq!(parsed.fresh_units, 1);
        assert_eq!(parsed.compiled_units, 0);
        assert_eq!(
            parsed.layout_artifact,
            Some(PathBuf::from("/t/libglyph_layout.rlib"))
        );
    }

    #[test]
    fn comparator_enforces_regression_noise_floor_missing_and_contracts() {
        let base = sample_report(
            vec![
                sample_row("cold", 1000.0, true),
                sample_row("noop", 40.0, true),
                sample_row("edit_leaf", 200.0, true),
            ],
            true,
        );

        // Within both thresholds and noise floor: PASS.
        // - `cold`: +100ms is +10% (<= 15%) -> ok
        // - `noop`: 40 -> 55ms is +37.5% (> 15%), but +15ms <= 20ms noise floor -> ok
        // - `edit_leaf`: 200 -> 120ms is -40% and -80ms -> improved
        let ok_cand = sample_report(
            vec![
                sample_row("cold", 1100.0, true),
                sample_row("noop", 55.0, true),
                sample_row("edit_leaf", 120.0, true),
            ],
            true,
        );
        let cmp = compare_reports(&base, &ok_cand, 15.0, 20.0);
        assert!(cmp.passed, "{cmp:?}");
        assert!(cmp.warnings.is_empty());
        assert_eq!(cmp.rows[0].status, "ok");
        assert_eq!(cmp.rows[1].status, "ok");
        assert_eq!(cmp.rows[2].status, "improved");

        // Exceeds BOTH percent (>15%) AND noise floor (>20ms): REGRESSED.
        let reg_cand = sample_report(
            vec![
                sample_row("cold", 1200.0, true), // +200ms (+20%) -> regressed
                sample_row("noop", 40.0, true),
                sample_row("edit_leaf", 200.0, true),
            ],
            true,
        );
        let cmp = compare_reports(&base, &reg_cand, 15.0, 20.0);
        assert!(!cmp.passed);
        assert_eq!(cmp.rows[0].status, "regressed");
        assert!(cmp
            .failures
            .iter()
            .any(|f| f.contains("regression in `cold`")));

        // Zero baseline: 0 -> 0 passes with delta_pct=0.0; 0 -> 25ms (> 20ms floor) regresses.
        let zero_base = sample_report(vec![sample_row("noop", 0.0, true)], true);
        let zero_same = sample_report(vec![sample_row("noop", 0.0, true)], true);
        let cmp = compare_reports(&zero_base, &zero_same, 15.0, 20.0);
        assert!(cmp.passed, "{cmp:?}");
        assert_eq!(cmp.rows[0].delta_pct, Some(0.0));
        assert_eq!(cmp.rows[0].status, "ok");
        let zero_slow = sample_report(vec![sample_row("noop", 25.0, true)], true);
        let cmp = compare_reports(&zero_base, &zero_slow, 15.0, 20.0);
        assert!(!cmp.passed);
        assert_eq!(cmp.rows[0].delta_pct, None);
        assert_eq!(cmp.rows[0].status, "regressed");

        // Repo/slice mismatches and negative medians fail; rustc_version mismatch warns only.
        let mut wrong_repo = ok_cand.clone();
        wrong_repo.repo = "other-repo".to_owned();
        assert!(!compare_reports(&base, &wrong_repo, 15.0, 20.0).passed);

        let mut wrong_slice = ok_cand.clone();
        wrong_slice.slice = "other-slice".to_owned();
        assert!(!compare_reports(&base, &wrong_slice, 15.0, 20.0).passed);

        let neg_cand = sample_report(
            vec![
                sample_row("cold", -5.0, true),
                sample_row("noop", 40.0, true),
                sample_row("edit_leaf", 200.0, true),
            ],
            true,
        );
        let cmp = compare_reports(&base, &neg_cand, 15.0, 20.0);
        assert!(!cmp.passed);
        assert_eq!(cmp.rows[0].status, "invalid");

        let mut diff_rustc = ok_cand.clone();
        diff_rustc.rustc_version = "rustc 1.103.0-nightly".to_owned();
        let cmp = compare_reports(&base, &diff_rustc, 15.0, 20.0);
        assert!(cmp.passed, "{cmp:?}");
        assert!(cmp.warnings.iter().any(|w| w.contains("rustc_version")));

        // Missing scenario row fails gate.
        let missing_cand = sample_report(vec![sample_row("cold", 1000.0, true)], true);
        let cmp = compare_reports(&base, &missing_cand, 15.0, 20.0);
        assert!(!cmp.passed);
        assert_eq!(cmp.rows[1].status, "missing");
        assert!(cmp
            .failures
            .iter()
            .any(|f| f.contains("missing scenario `noop`")));

        // Contract failure (`all_ok=false` / `row.ok=false`) fails gate even when faster.
        let bad_contract = sample_report(
            vec![
                sample_row("cold", 500.0, true),
                sample_row("noop", 10.0, false),
                sample_row("edit_leaf", 100.0, true),
            ],
            false,
        );
        let cmp = compare_reports(&base, &bad_contract, 15.0, 20.0);
        assert!(!cmp.passed);
        assert_eq!(cmp.rows[1].status, "contract_fail");
        assert!(cmp.failures.iter().any(|f| f.contains("all_ok=false")));
    }

    #[test]
    fn work_dir_ancestry_guard_blocks_lexical_and_symlink_repo_paths() {
        let scratch = Scratch::new("bench-rebuild-ancestry");
        let repo = scratch.0.join("repo");
        let outside = scratch.0.join("outside");
        fs::create_dir_all(repo.join("sub")).unwrap();
        fs::create_dir_all(&outside).unwrap();

        // Outside sibling directory passes.
        assert_eq!(
            validate_work_dir_outside_repo_at(&outside, &repo, &scratch.0),
            Ok(())
        );
        // Repo itself, nested subdir, non-existent nested subdir, and relative `.` all fail.
        assert!(validate_work_dir_outside_repo_at(&repo, &repo, &scratch.0).is_err());
        assert!(validate_work_dir_outside_repo_at(&repo.join("sub"), &repo, &scratch.0).is_err());
        assert!(
            validate_work_dir_outside_repo_at(&repo.join("does/not/exist"), &repo, &scratch.0)
                .is_err()
        );
        assert!(validate_work_dir_outside_repo_at(Path::new("."), &repo, &repo).is_err());

        // External symlink pointing into repo is caught by canonical ancestry check.
        #[cfg(unix)]
        {
            let link_into_repo = outside.join("sneaky-link");
            std::os::unix::fs::symlink(repo.join("sub"), &link_into_repo).unwrap();
            let err = validate_work_dir_outside_repo_at(
                &link_into_repo.join("nested"),
                &repo,
                &scratch.0,
            )
            .unwrap_err();
            assert!(err.contains("canonical check"), "{err}");
        }
    }

    #[test]
    fn validate_args_rejects_bad_ranges_and_non_finite_thresholds() {
        let mut args = BenchRebuildArgs {
            runs: 3,
            work_dir: None,
            out: None,
            format: OutputFormat::Table,
            compare: None,
            candidate: None,
            max_regression_pct: 15.0,
            noise_floor_ms: 20.0,
            fail_on_regression: false,
            skip_wt_cow: false,
            keep_work: false,
        };
        assert_eq!(validate_args(&args), Ok(()));

        args.runs = 0;
        assert!(validate_args(&args).is_err());
        args.runs = 21;
        assert!(validate_args(&args).is_err());
        args.runs = 3;

        args.max_regression_pct = -0.1;
        assert!(validate_args(&args).is_err());
        args.max_regression_pct = f64::NAN;
        assert!(validate_args(&args).is_err());
        args.max_regression_pct = 15.0;

        args.noise_floor_ms = f64::INFINITY;
        assert!(validate_args(&args).is_err());
        args.noise_floor_ms = -1.0;
        assert!(validate_args(&args).is_err());
        args.noise_floor_ms = 20.0;

        args.candidate = Some(PathBuf::from("cand.json"));
        assert!(validate_args(&args).is_err());
    }

    #[test]
    fn atomic_json_roundtrips_report_cleanly() {
        let dir = Scratch::new("bench-rebuild-atomic");
        let out = dir.0.join("nested/report.json");
        let report = sample_report(vec![sample_row("cold", 1234.5, true)], true);
        write_json_atomic(&out, &report).unwrap();
        let loaded = read_report_json(&out).unwrap();
        assert_eq!(loaded, report);
    }
}
