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

/// CLI flags for `cargo glyph dist`.
#[derive(Args, Debug, Clone)]
pub struct DistArgs {
    /// Binary to build; repeat for several (default: glyph3d-stage, stagectl, g3d-stage and g3d-desk).
    #[arg(long = "bin", value_name = "NAME", conflicts_with = "check")]
    pub bins: Vec<String>,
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

/// Extra cargo feature args for a `dist` build on `host`.
///
/// Linux `aarch64` hosts (e.g. mobile/tablet Adreno/Freedreno GPUs without a Vulkan ICD) opt into
/// `glyph-host/gles` so `wgpu`'s GLES 3.1 backend is compiled in; desktop builds omit GLES.
pub fn dist_extra_features(host: Option<&str>) -> &'static [&'static str] {
    if host == Some("aarch64-unknown-linux-gnu") {
        &["--features", "glyph-host/gles"]
    } else {
        &[]
    }
}

/// Builds `bins` in the dist profile with [`dist_rustflags`], then checks each against
/// [`machine_paths`]. Returns where they are.
pub fn build(repo: &Path, bins: &[String]) -> Result<Vec<PathBuf>, String> {
    let home = home_dir();
    let cargo_home = env_path("CARGO_HOME");
    let tc = toolchain(repo);
    let host = rustc_verbose(repo)
        .as_deref()
        .and_then(|text| rustc_field(text, "host"))
        .map(str::to_owned);
    let flags = dist_rustflags(home.as_deref(), cargo_home.as_deref(), tc.as_ref(), repo);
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
        ])
        .args(dist_extra_features(host.as_deref()))
        .args(bins.iter().map(|bin| format!("--bin={bin}")))
        .arg("--config")
        .arg(format!(
            "target.'cfg(all())'.rustflags={}",
            toml_string_array(&flags)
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
    let built: Vec<PathBuf> = bins
        .iter()
        .map(|bin| repo.join("target/dist").join(bin))
        .collect();
    check_files(
        &built,
        &machine_paths(home.as_deref(), cargo_home.as_deref(), tc.as_ref(), repo),
    )
    .map_err(|found| {
        format!(
            "{found}\na dist build must not name the machine that made it: something displaced \
             this build's rustc flags (a `target.*.rustflags` of this host's that contradicts \
             them?), or a new compile-time path wants `glyph_text::checkout_root`"
        )
    })?;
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
        build(&repo, &bins).map(|built| {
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
        assert_eq!(
            dist_extra_features(Some("aarch64-unknown-linux-gnu")),
            &["--features", "glyph-host/gles"]
        );
        assert!(dist_extra_features(Some("x86_64-unknown-linux-gnu")).is_empty());
        assert!(dist_extra_features(Some("aarch64-apple-darwin")).is_empty());
        assert!(dist_extra_features(None).is_empty());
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
}
