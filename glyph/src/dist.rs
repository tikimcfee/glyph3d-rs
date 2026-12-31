//! The one way a `dist` build is made (`cargo glyph dist`).
//!
//! `dist` is the profile an install and a release run (Cargo.toml). Built through here, a
//! binary carries no path into the machine that built it:
//!
//! - `--remap-path-prefix` rewrites the build user's home, cargo's home and this checkout in
//!   every path rustc writes. The panic locations of registry and git dependencies are
//!   absolute paths: one Stage binary held 610 strings naming the home directory, all but two
//!   of them these (measured 2026-12-21, on the macOS laptop).
//! - `--cfg glyph_dist` compiles `glyph_text::checkout_root`'s compile-time path out: the other
//!   two.
//! - The toolchain's own sources are remapped to `/rustc/<commit hash>`, which is how the
//!   prebuilt standard library already spells them (84 strings in the same binary). The other
//!   64 were of generic code instantiated here, and read as wherever this host's package manager
//!   unpacked `rust-src`. Nothing reads that path at run time; this gives a release one spelling
//!   for the standard library, the same from any host with the same toolchain.
//! - The profile strips debug info, which on macOS is what names every object file by its
//!   absolute path under `target/`.
//!
//! Afterwards every binary is read back, and the build fails if the home directory or this
//! checkout is still named in one. A host whose own configuration displaces the flags is then
//! a red build, not a quiet leak.
//!
//! The flags travel as `--config target.'cfg(all())'.rustflags=[..]`. Cargo joins that with a
//! host's own `target.*.rustflags` (a linker argument, say); `build.rustflags` beside one would
//! be dropped whole. `RUSTFLAGS` in the environment outranks both, so it is removed for this
//! build: a dist build takes its flags from here and from files, not from a shell.
//!
//! `cargo build --profile dist` by hand still works and still leaves the paths in: it is this
//! command's build that `cargo glyph install`, `bundle` and `release` run. Flags that
//! differ rebuild the whole profile, which is the other reason to have one door.

use crate::paths::root as workspace_root;
use clap::Args;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// What a dist build makes when no `--bin` names one: Stage, its control client, its launcher,
/// and its zero-idle desktop KVM daemon.
pub const DIST_BINS: [&str; 4] = ["glyph3d-stage", "stagectl", "g3d-stage", "g3d-desk"];

/// Headless CPU training binary built in Stage 1 of `cargo glyph dist --pgo` (never installed).
pub const PGO_TRAIN_BIN: &str = "glyph-pgo-train";

/// CLI flags for `cargo glyph dist`.
#[derive(Args, Debug, Clone)]
pub struct DistArgs {
    /// Binary to build; repeat for several (default: glyph3d-stage, stagectl, g3d-stage and g3d-desk).
    #[arg(long = "bin", value_name = "NAME", conflicts_with = "check")]
    pub bins: Vec<String>,
    /// Build with 2-stage LLVM Profile-Guided Optimization (instrument -> headless CPU train ->
    /// llvm-profdata merge -> profile-use dist build).
    #[arg(long, conflicts_with = "check")]
    pub pgo: bool,
    /// Build nothing: read these files and exit 1 if one names this machine's home
    /// directory or this checkout.
    #[arg(long, value_name = "FILE", num_args = 1..)]
    pub check: Vec<PathBuf>,
}

/// The toolchain's standard-library sources and the name its own build gave them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toolchain {
    /// `<sysroot>/lib/rustlib/src/rust`, where the `rust-src` component is unpacked.
    pub sources: PathBuf,
    /// What follows `/rustc/` in the paths the prebuilt standard library carries
    /// ([`toolchain_id`]).
    pub id: String,
}

/// The rustc flags of a dist build: the cfg, then one remap per path that would name this
/// machine. rustc applies the LAST prefix that matches, so the widest path comes first, and
/// the toolchain's sources (under the home with rustup) after the home.
pub fn dist_rustflags(
    home: Option<&Path>,
    cargo_home: Option<&Path>,
    toolchain: Option<&Toolchain>,
    repo: &Path,
) -> Vec<String> {
    let mut flags = vec!["--cfg".to_owned(), "glyph_dist".to_owned()];
    let rustc_dir = toolchain.map(|t| format!("/rustc/{}", t.id));
    let remaps = [
        (home, "~"),
        (cargo_home, "~/.cargo"),
        (
            toolchain.map(|t| t.sources.as_path()),
            rustc_dir.as_deref().unwrap_or_default(),
        ),
        (Some(repo), "."),
    ];
    for (from, to) in remaps {
        if let Some(from) = from.filter(|p| is_nameable(p)) {
            flags.push(format!("--remap-path-prefix={}={to}", from.display()));
        }
    }
    flags
}

/// Rustflags for Stage 1/3 (instrumented PGO training build): preserves [`dist_rustflags`] so
/// crate disambiguators and symbol names match Stage 3/3 identically.
pub fn pgo_generate_rustflags(base: &[String], pgo_build_dir: &Path) -> Vec<String> {
    pgo_rustflags(base, "profile-generate", pgo_build_dir)
}

/// Rustflags for Stage 3/3 (PGO-optimized `dist` build) consuming `merged_profdata`.
pub fn pgo_use_rustflags(base: &[String], merged_profdata: &Path) -> Vec<String> {
    pgo_rustflags(base, "profile-use", merged_profdata)
}

/// Rustflags for a PGO stage: preserves `base`, then adds `-C <profile_flag>=<path>`.
fn pgo_rustflags(base: &[String], profile_flag: &str, path: &Path) -> Vec<String> {
    let mut flags = base.to_vec();
    flags.push("-C".to_owned());
    flags.push(format!("{profile_flag}={}", path.display()));
    flags
}

/// Expected location of rustup's `llvm-tools` `llvm-profdata` inside `sysroot` for `host`.
pub fn sysroot_llvm_profdata(sysroot: &Path, host: &str) -> PathBuf {
    sysroot
        .join("lib/rustlib")
        .join(host)
        .join("bin")
        .join("llvm-profdata")
}

fn find_executable_in_path(name: &str, path_env: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    path_env.and_then(|paths| {
        std::env::split_paths(paths)
            .map(|dir| dir.join(name))
            .find(|candidate| crate::payload::is_executable(candidate))
    })
}

/// Locate an `llvm-profdata` binary compatible with `repo`'s `rustc`, preferring rustup's own
/// `llvm-tools` component (exact LLVM match), then `PATH`, then `xcrun` on macOS.
pub fn find_llvm_profdata(repo: &Path) -> Result<PathBuf, String> {
    if let (Some(sysroot), Some(verbose)) = (
        rustc_says(repo, &["--print", "sysroot"]),
        rustc_verbose(repo),
    ) {
        if let Some(host) = rustc_field(&verbose, "host") {
            let candidate = sysroot_llvm_profdata(Path::new(sysroot.trim()), host);
            if crate::payload::is_executable(&candidate) {
                return Ok(candidate);
            }
        }
    }
    if let Some(found) =
        find_executable_in_path("llvm-profdata", std::env::var_os("PATH").as_deref())
    {
        return Ok(found);
    }
    if cfg!(target_os = "macos") {
        if let Ok(out) = Command::new("xcrun")
            .args(["--find", "llvm-profdata"])
            .output()
        {
            if out.status.success() {
                let candidate = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
                if crate::payload::is_executable(&candidate) {
                    return Ok(candidate);
                }
            }
        }
    }
    Err(
        "llvm-profdata not found (checked rustc sysroot llvm-tools, PATH, and xcrun). \
         Install with `rustup component add llvm-tools` or your system LLVM package."
            .to_owned(),
    )
}

/// Marker written beside `target/dist` binaries when built with `--pgo` and cleared by plain
/// `dist`, so `--no-build` installs stamp the true profile.
pub const PGO_STAMP_MARKER: &str = ".pgo";

/// Effective `BUILD` stamp profile label for `target/<profile>` (`"dist+pgo"` when `profile` is
/// `"dist"` and [`PGO_STAMP_MARKER`] sits beside the binaries).
pub fn dist_profile_label(repo: &Path, profile: &str) -> String {
    if profile == "dist" && repo.join("target/dist").join(PGO_STAMP_MARKER).is_file() {
        "dist+pgo".to_owned()
    } else {
        profile.to_owned()
    }
}

/// Pattern passed via `LLVM_PROFILE_FILE` during PGO Stage 2/3, escaping any literal `%`
/// in `pgo_train_dir` so LLVM does not treat it as a format specifier.
pub fn llvm_profile_file_pattern(pgo_train_dir: &Path) -> String {
    let escaped = pgo_train_dir.display().to_string().replace('%', "%%");
    format!("{escaped}/train-%p-%m.profraw")
}

/// Removes a scratch directory on drop so raw PGO profiles never linger after a failed build.
struct CleanupDir(PathBuf);

impl Drop for CleanupDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Collect sorted trainer `train-*.profraw` profile outputs from `dir`, ignoring any stray
/// `default_*.profraw` files; fails if none were produced.
pub fn collect_profraw_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let entries =
        fs::read_dir(dir).map_err(|e| format!("failed to read {}: {e}", dir.display()))?;
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("train-") && name.ends_with(".profraw"))
        })
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(format!(
            "PGO training produced no train-*.profraw files in {}",
            dir.display()
        ));
    }
    Ok(files)
}

/// One `name: value` line of `rustc -vV`'s output (`release`, `host`).
pub fn rustc_field<'a>(version_verbose: &'a str, name: &str) -> Option<&'a str> {
    version_verbose
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// The directory under `/rustc/` that a toolchain's own build remapped its sources to: its
/// commit hash, or its release when it was built without one (`commit-hash: unknown`), which is
/// the choice rustc's build makes. Read from `rustc -vV`.
pub fn toolchain_id(version_verbose: &str) -> Option<&str> {
    rustc_field(version_verbose, "commit-hash")
        .filter(|hash| *hash != "unknown")
        .or_else(|| rustc_field(version_verbose, "release"))
}

/// What the `rustc` a build in `repo` runs says of itself (`rustc -vV`).
pub fn rustc_verbose(repo: &Path) -> Option<String> {
    rustc_says(repo, &["-vV"])
}

fn rustc_says(repo: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("rustc")
        .current_dir(repo)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// What the `rustc` a build here runs calls its sources; `None` when it cannot be asked or has
/// no `rust-src` (nothing is remapped then, and nothing needs to be).
fn toolchain(repo: &Path) -> Option<Toolchain> {
    let sysroot = rustc_says(repo, &["--print", "sysroot"])?;
    let sources = PathBuf::from(sysroot.trim()).join("lib/rustlib/src/rust");
    let id = toolchain_id(&rustc_verbose(repo)?)?.to_owned();
    sources.is_dir().then_some(Toolchain { sources, id })
}

/// Whether `path` is one worth remapping or searching for: absolute, and not the root, which
/// is a prefix of every path.
fn is_nameable(path: &Path) -> bool {
    path.is_absolute() && path.parent().is_some()
}

/// `items` as a TOML array of basic strings, for a `--config KEY=VALUE` argument.
fn toml_string_array(items: &[String]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|s| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    format!("[{}]", quoted.join(", "))
}

/// The paths a dist binary must not name: the build user's home, cargo's home, the toolchain's
/// sources, and this checkout — skipping any already covered by a wider path (e.g. a checkout
/// under the home, which the home already matches).
pub fn machine_paths(
    home: Option<&Path>,
    cargo_home: Option<&Path>,
    toolchain: Option<&Toolchain>,
    repo: &Path,
) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    for path in [
        home,
        cargo_home,
        toolchain.map(|t| t.sources.as_path()),
        Some(repo),
    ]
    .into_iter()
    .flatten()
    {
        if is_nameable(path) && !paths.iter().any(|p| path.starts_with(p)) {
            paths.push(path.to_path_buf());
        }
    }
    paths
}

/// How many times `bytes` holds one of `paths`.
pub fn count_machine_paths(bytes: &[u8], paths: &[PathBuf]) -> usize {
    paths
        .iter()
        .map(|path| {
            let needle = path.as_os_str().as_encoded_bytes();
            bytes.windows(needle.len()).filter(|w| *w == needle).count()
        })
        .sum()
}

/// Reads each file and counts the machine paths in it; `Err` names every file that holds one
/// (or could not be read), with its count.
pub fn check_files(files: &[PathBuf], paths: &[PathBuf]) -> Result<(), String> {
    if paths.is_empty() {
        return Err(
            "no home directory or checkout path to look for: the check would pass \
             whatever the files hold"
                .to_owned(),
        );
    }
    let mut found = Vec::new();
    for file in files {
        let bytes =
            fs::read(file).map_err(|e| format!("failed to read {}: {e}", file.display()))?;
        let n = count_machine_paths(&bytes, paths);
        if n > 0 {
            found.push(format!("{}: {n} path(s) into this machine", file.display()));
        }
    }
    if found.is_empty() {
        Ok(())
    } else {
        Err(found.join("\n"))
    }
}

/// The build user's home directory, as the environment names it.
pub fn home_dir() -> Option<PathBuf> {
    env_path("HOME")
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The machine paths discovered for this host and `repo` (`HOME`, `CARGO_HOME`, `rustc` sysroot
/// sources, and `repo`).
pub fn host_machine_paths(repo: &Path) -> Vec<PathBuf> {
    machine_paths(
        home_dir().as_deref(),
        env_path("CARGO_HOME").as_deref(),
        toolchain(repo).as_ref(),
        repo,
    )
}

fn run_dist_cargo_build(
    repo: &Path,
    bins: &[String],
    flags: &[String],
    target_dir: Option<&Path>,
) -> Result<(), String> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(repo)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .args([
            "build",
            "--profile",
            "dist",
            "-p",
            "glyph-host",
            "-p",
            "glyph-port",
            "-p",
            "glyph-desk",
        ]);
    if let Some(dir) = target_dir {
        cmd.arg("--target-dir").arg(dir);
    }
    cmd.args(bins.iter().map(|bin| format!("--bin={bin}")))
        .arg("--config")
        .arg(format!(
            "target.'cfg(all())'.rustflags={}",
            toml_string_array(flags)
        ));
    let status = cmd
        .status()
        .map_err(|e| format!("failed to run cargo build --profile dist: {e}"))?;
    if !status.success() {
        return Err(format!(
            "cargo build --profile dist failed for {}",
            bins.join(", ")
        ));
    }
    Ok(())
}

fn verify_dist_outputs(
    repo: &Path,
    bins: &[String],
    home: Option<&Path>,
    cargo_home: Option<&Path>,
    tc: Option<&Toolchain>,
) -> Result<Vec<PathBuf>, String> {
    let built: Vec<PathBuf> = bins
        .iter()
        .map(|bin| repo.join("target/dist").join(bin))
        .collect();
    check_files(&built, &machine_paths(home, cargo_home, tc, repo)).map_err(|found| {
        format!(
            "{found}\na dist build must not name the machine that made it: something displaced \
             this build's rustc flags (a `target.*.rustflags` of this host's that contradicts \
             them?), or a new compile-time path wants `glyph_text::checkout_root`"
        )
    })?;
    Ok(built)
}

/// The host facts and the dist rustflags for `repo`, computed once so `build` and
/// `build_with_pgo` share one source of truth.
fn dist_env(
    repo: &Path,
) -> (
    Option<PathBuf>,
    Option<PathBuf>,
    Option<Toolchain>,
    Vec<String>,
) {
    let home = home_dir();
    let cargo_home = env_path("CARGO_HOME");
    let tc = toolchain(repo);
    let flags = dist_rustflags(home.as_deref(), cargo_home.as_deref(), tc.as_ref(), repo);
    (home, cargo_home, tc, flags)
}

/// Builds `bins` in the dist profile with [`dist_rustflags`], then checks each against
/// [`machine_paths`]. Returns where they are.
pub fn build(repo: &Path, bins: &[String]) -> Result<Vec<PathBuf>, String> {
    let (home, cargo_home, tc, flags) = dist_env(repo);
    run_dist_cargo_build(repo, bins, &flags, None)?;
    let _ = fs::remove_file(repo.join("target/dist").join(PGO_STAMP_MARKER));
    verify_dist_outputs(
        repo,
        bins,
        home.as_deref(),
        cargo_home.as_deref(),
        tc.as_ref(),
    )
}

/// Builds `bins` in the dist profile with 3-stage LLVM Profile-Guided Optimization:
/// 1. Stage 1/3: instrumented build of [`PGO_TRAIN_BIN`] in isolated `target/pgo-gen`
///    (build-script/proc-macro profiles land in `target/pgo-data/build` and are discarded)
/// 2. Stage 2/3: headless CPU training run into isolated `target/pgo-data/train` and
///    `llvm-profdata merge` into `target/pgo-data/merged.profdata`
/// 3. Stage 3/3: profile-guided build of `bins` into `target/dist`, [`check_files`] verification,
///    `.pgo` marker write, and cleanup of `target/pgo-data`.
pub fn build_with_pgo(repo: &Path, bins: &[String]) -> Result<Vec<PathBuf>, String> {
    let profdata_tool = find_llvm_profdata(repo)?;
    let (home, cargo_home, tc, base_flags) = dist_env(repo);

    let pgo_gen_dir = repo.join("target/pgo-gen");
    let pgo_data_dir = repo.join("target/pgo-data");
    let pgo_build_dir = pgo_data_dir.join("build");
    let pgo_train_dir = pgo_data_dir.join("train");
    if pgo_data_dir.exists() {
        fs::remove_dir_all(&pgo_data_dir)
            .map_err(|e| format!("failed to clear {}: {e}", pgo_data_dir.display()))?;
    }
    fs::create_dir_all(&pgo_build_dir)
        .map_err(|e| format!("failed to create {}: {e}", pgo_build_dir.display()))?;
    fs::create_dir_all(&pgo_train_dir)
        .map_err(|e| format!("failed to create {}: {e}", pgo_train_dir.display()))?;
    let _cleanup_pgo_data = CleanupDir(pgo_data_dir.clone());

    println!("==> PGO stage 1/3: building instrumented {PGO_TRAIN_BIN}");
    let gen_flags = pgo_generate_rustflags(&base_flags, &pgo_build_dir);
    run_dist_cargo_build(
        repo,
        &[PGO_TRAIN_BIN.to_owned()],
        &gen_flags,
        Some(&pgo_gen_dir),
    )?;

    let trainer = pgo_gen_dir.join("dist").join(PGO_TRAIN_BIN);
    println!("==> PGO stage 2/3: running headless training workload");
    let status = Command::new(&trainer)
        .current_dir(repo)
        .arg("--repo")
        .arg(repo)
        .env(
            "LLVM_PROFILE_FILE",
            llvm_profile_file_pattern(&pgo_train_dir),
        )
        .status()
        .map_err(|e| format!("failed to run {}: {e}", trainer.display()))?;
    if !status.success() {
        return Err(format!("{PGO_TRAIN_BIN} failed ({status})"));
    }

    let profraws = collect_profraw_files(&pgo_train_dir)?;
    let merged = pgo_data_dir.join("merged.profdata");
    let merge_out = Command::new(&profdata_tool)
        .arg("merge")
        .arg("-o")
        .arg(&merged)
        .args(&profraws)
        .output()
        .map_err(|e| format!("failed to run {}: {e}", profdata_tool.display()))?;
    if !merge_out.status.success() {
        let stderr = String::from_utf8_lossy(&merge_out.stderr);
        return Err(format!(
            "{} merge failed ({}): {}\n\
             hint: if llvm-profdata's LLVM version lags rustc's, run `rustup component add llvm-tools`",
            profdata_tool.display(),
            merge_out.status,
            stderr.trim()
        ));
    }
    let merged_len = fs::metadata(&merged)
        .map_err(|e| format!("missing merged profile {}: {e}", merged.display()))?
        .len();
    if merged_len == 0 {
        return Err(format!("merged profile {} is empty", merged.display()));
    }
    println!(
        "ok    merged {} .profraw file(s) -> {:.1} MiB ({})",
        profraws.len(),
        merged_len as f64 / (1024.0 * 1024.0),
        profdata_tool.display()
    );

    println!("==> PGO stage 3/3: building profile-guided dist binaries");
    let use_flags = pgo_use_rustflags(&base_flags, &merged);
    run_dist_cargo_build(repo, bins, &use_flags, None)?;
    let built = verify_dist_outputs(
        repo,
        bins,
        home.as_deref(),
        cargo_home.as_deref(),
        tc.as_ref(),
    )?;
    fs::write(repo.join("target/dist").join(PGO_STAMP_MARKER), "pgo\n")
        .map_err(|e| format!("failed to write {}: {e}", PGO_STAMP_MARKER))?;

    Ok(built)
}

/// Entry point for `cargo glyph dist`.
pub fn run_dist(args: DistArgs) -> ExitCode {
    let repo = workspace_root();
    let result = if args.check.is_empty() {
        let bins: Vec<String> = if args.bins.is_empty() {
            DIST_BINS.iter().map(|&b| b.to_owned()).collect()
        } else {
            args.bins
        };
        let built = if args.pgo {
            build_with_pgo(&repo, &bins)
        } else {
            build(&repo, &bins)
        };
        built.map(|built| {
            for bin in built {
                println!("ok    {} names no path into this machine", bin.display());
            }
        })
    } else {
        check_files(&args.check, &host_machine_paths(&repo))
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("FAIL  {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rustflags_carry_the_cfg_and_remap_widest_first() {
        // A rustup toolchain: its sources are under the home, so their remap must come after.
        let toolchain = Toolchain {
            sources: PathBuf::from("/home/user/.rustup/toolchains/stable/lib/rustlib/src/rust"),
            id: "abcdef1234".to_owned(),
        };
        let flags = dist_rustflags(
            Some(Path::new("/home/user")),
            Some(Path::new("/opt/cargo")),
            Some(&toolchain),
            Path::new("/home/user/src/glyph3d"),
        );
        assert_eq!(
            flags,
            [
                "--cfg",
                "glyph_dist",
                "--remap-path-prefix=/home/user=~",
                "--remap-path-prefix=/opt/cargo=~/.cargo",
                "--remap-path-prefix=/home/user/.rustup/toolchains/stable/lib/rustlib/src/rust=/rustc/abcdef1234",
                "--remap-path-prefix=/home/user/src/glyph3d=.",
            ]
        );
        // No home, no toolchain sources, and nothing remaps the root or a relative path: every
        // path starts with `/`.
        assert_eq!(
            dist_rustflags(None, Some(Path::new("/")), None, Path::new("checkout")),
            ["--cfg", "glyph_dist"]
        );
    }

    #[test]
    fn fields_are_read_from_rustc_verbose_version() {
        let text = "rustc 1.98.0 (abcdef123 2026-11-20)\nbinary: rustc\ncommit-hash: abcdef1234\nhost: aarch64-apple-darwin\nrelease: 1.98.0\nLLVM version: 21.1\n";
        assert_eq!(rustc_field(text, "release"), Some("1.98.0"));
        assert_eq!(rustc_field(text, "host"), Some("aarch64-apple-darwin"));
        // A name is the whole key: `host` is not `host-something`, and an empty value is none.
        assert_eq!(rustc_field("hostile: x\n", "host"), None);
        assert_eq!(rustc_field("rustc 1.98.0\nrelease: \n", "release"), None);
        assert_eq!(rustc_field("no such line", "release"), None);
        // The sources' own name: the commit hash, and the release for a toolchain built
        // without one.
        assert_eq!(toolchain_id(text), Some("abcdef1234"));
        assert_eq!(
            toolchain_id("commit-hash: unknown\nrelease: 1.98.0\n"),
            Some("1.98.0")
        );
        assert_eq!(toolchain_id("release: 1.98.0\n"), Some("1.98.0"));
        assert_eq!(toolchain_id("binary: rustc\n"), None);
    }

    #[test]
    fn the_config_argument_survives_quotes_backslashes_and_spaces() {
        let flags = vec![
            "--remap-path-prefix=/srv/a b=~".to_owned(),
            r#"--x=q"u\o"#.to_owned(),
        ];
        let toml_text = format!("flags = {}", toml_string_array(&flags));
        let parsed: toml::Table = toml_text.parse().expect("a TOML array");
        let back: Vec<String> = parsed["flags"]
            .as_array()
            .expect("array")
            .iter()
            .map(|v| v.as_str().expect("string").to_owned())
            .collect();
        assert_eq!(back, flags);
    }

    #[test]
    fn machine_paths_are_counted_and_a_clean_file_passes() {
        let home = Path::new("/home/user");
        let repo = Path::new("/home/user/src/glyph3d");
        let tc = Toolchain {
            sources: PathBuf::from("/opt/rust/lib/rustlib/src/rust"),
            id: "abcdef1234".to_owned(),
        };
        // A checkout under the home is found by the home; one elsewhere is its own path.
        let paths = machine_paths(Some(home), None, None, repo);
        assert_eq!(paths, [home.to_path_buf()]);
        assert_eq!(
            machine_paths(
                Some(home),
                Some(Path::new("/opt/cargo")),
                Some(&tc),
                Path::new("/srv/glyph3d")
            ),
            [
                home.to_path_buf(),
                PathBuf::from("/opt/cargo"),
                tc.sources.clone(),
                PathBuf::from("/srv/glyph3d"),
            ]
        );
        // The root and a relative path are never searched for.
        assert_eq!(
            machine_paths(Some(Path::new("/")), None, None, Path::new("rel")),
            Vec::<PathBuf>::new()
        );
        assert_eq!(machine_paths(None, None, None, repo), [repo.to_path_buf()]);

        let clean = b"\0panicked at ~/.cargo/registry/src/x-1.0/src/lib.rs\0crates/a/src/b.rs\0";
        assert_eq!(count_machine_paths(clean, &paths), 0);
        // One registry path and one checkout path, each counted once.
        let dirty =
            b"\0/home/user/.cargo/registry/src/x-1.0/src/lib.rs\0/home/user/src/glyph3d/crates/a\0";
        assert_eq!(count_machine_paths(dirty, &paths), 2);

        let dir = std::env::temp_dir().join(format!("glyph-dist-check-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (clean_file, dirty_file) = (dir.join("clean"), dir.join("dirty"));
        fs::write(&clean_file, clean).unwrap();
        fs::write(&dirty_file, dirty).unwrap();
        assert_eq!(
            check_files(std::slice::from_ref(&clean_file), &paths),
            Ok(())
        );
        let err = check_files(&[clean_file.clone(), dirty_file], &paths).unwrap_err();
        assert!(err.contains("dirty: 2 path(s)"), "{err}");
        assert!(!err.contains("clean:"), "{err}");
        // Nothing to look for is not a pass, and neither is a file that cannot be read.
        assert!(check_files(&[clean_file], &[]).is_err());
        assert!(check_files(&[dir.join("absent")], &paths).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pgo_rustflags_preserve_dist_remaps_and_sysroot_lookup() {
        let base = dist_rustflags(
            Some(Path::new("/home/user")),
            None,
            None,
            Path::new("/home/user/src/glyph3d"),
        );
        let gen = pgo_generate_rustflags(&base, Path::new("/srv/repo/target/pgo-data"));
        assert_eq!(&gen[..base.len()], base.as_slice());
        assert_eq!(
            &gen[base.len()..],
            ["-C", "profile-generate=/srv/repo/target/pgo-data"]
        );

        let use_flags = pgo_use_rustflags(
            &base,
            Path::new("/srv/repo/target/pgo-data/merged.profdata"),
        );
        assert_eq!(&use_flags[..base.len()], base.as_slice());
        assert_eq!(
            &use_flags[base.len()..],
            [
                "-C",
                "profile-use=/srv/repo/target/pgo-data/merged.profdata"
            ]
        );

        assert_eq!(
            sysroot_llvm_profdata(Path::new("/opt/rust"), "x86_64-unknown-linux-gnu"),
            PathBuf::from("/opt/rust/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-profdata")
        );
        assert_eq!(
            llvm_profile_file_pattern(Path::new("/srv/100%/target/pgo-data/train")),
            "/srv/100%%/target/pgo-data/train/train-%p-%m.profraw"
        );
    }

    #[test]
    fn collect_profraw_files_keeps_only_trainer_profiles_and_ignores_default_ones() {
        let dir = crate::payload::Scratch::new("dist-profraw");
        assert!(collect_profraw_files(&dir.0).is_err());
        fs::write(dir.0.join("notes.txt"), "ignore").unwrap();
        fs::write(dir.0.join("default_12345_0.profraw"), b"build-script").unwrap();
        assert!(
            collect_profraw_files(&dir.0).is_err(),
            "stray build-script/proc-macro default_*.profraw must not be merged"
        );
        fs::write(dir.0.join("train-200-b.profraw"), b"b").unwrap();
        fs::write(dir.0.join("train-100-a.profraw"), b"a").unwrap();
        let found = collect_profraw_files(&dir.0).expect("trainer profraw files");
        let names: Vec<&str> = found
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(names, ["train-100-a.profraw", "train-200-b.profraw"]);
    }

    #[test]
    fn dist_profile_label_reflects_pgo_marker_for_no_build_installs() {
        let dir = crate::payload::Scratch::new("dist-pgo-label");
        assert_eq!(dist_profile_label(&dir.0, "dist"), "dist");
        assert_eq!(dist_profile_label(&dir.0, "release"), "release");
        let dist_dir = dir.0.join("target/dist");
        fs::create_dir_all(&dist_dir).unwrap();
        fs::write(dist_dir.join(PGO_STAMP_MARKER), "pgo\n").unwrap();
        assert_eq!(dist_profile_label(&dir.0, "dist"), "dist+pgo");
        assert_eq!(dist_profile_label(&dir.0, "release"), "release");
        fs::remove_file(dist_dir.join(PGO_STAMP_MARKER)).unwrap();
        assert_eq!(dist_profile_label(&dir.0, "dist"), "dist");
    }
}
