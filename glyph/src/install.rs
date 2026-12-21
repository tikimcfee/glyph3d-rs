//! Installs Stage for the user running it (`cargo glyph install`).
//!
//! ```text
//! Linux, under --prefix (default ~/.local):
//!   bin/glyph3d-stage bin/stagectl bin/g3d-stage
//!   share/glyph3d/        atlas, fonts, user guide and the BUILD stamp
//!   share/applications/   the desktop entry
//! macOS:
//!   <--app-dir, default ~/Applications>/Glyph3D Stage.app   (cargo glyph bundle makes it)
//!   <--prefix>/bin/{g3d-stage,stagectl}                     links into the app
//! ```
//!
//! Each file is written beside its destination and renamed over it, and the app is swapped as
//! one directory, so a running Stage keeps the build it started with. `g3d-stage` starts the
//! installed Stage and says what is installed (`crates/glyph-port/src/bin/g3d-stage.rs`).

use crate::bundle::{BundleArgs, APP_NAME};
use crate::dist::DIST_BINS;
use crate::paths::root as workspace_root;
use crate::payload::{self, capture, install_file, install_text, is_executable, run, Termd};
use clap::Args;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// CLI flags for `cargo glyph install`.
#[derive(Args, Debug, Clone)]
pub struct InstallArgs {
    /// Install the edit loop's `release` profile: seconds to build, and more CPU to run. For a
    /// Stage that is only being tried.
    #[arg(long)]
    pub fast: bool,
    /// Install what the chosen profile last built.
    #[arg(long)]
    pub no_build: bool,
    /// Remove what an install put here. Saved state and running daemons are left alone.
    #[arg(long, conflicts_with_all = ["fast", "no_build", "sign", "termd_bin", "without_termd"])]
    pub uninstall: bool,
    /// Where the programs (and on Linux the assets) go (default: ~/.local).
    #[arg(long, value_name = "DIR")]
    pub prefix: Option<PathBuf>,
    /// macOS: where the application goes (default: ~/Applications).
    #[arg(long, value_name = "DIR")]
    pub app_dir: Option<PathBuf>,
    /// macOS: codesign identity (see `cargo glyph bundle --help`).
    #[arg(
        long,
        default_value = "auto",
        value_name = "IDENTITY",
        allow_hyphen_values = true
    )]
    pub sign: String,
    /// macOS: the g3d-termd to put in the application.
    #[arg(long, value_name = "PATH", conflicts_with = "without_termd")]
    pub termd_bin: Option<PathBuf>,
    /// macOS: put no g3d-termd in the application.
    #[arg(long)]
    pub without_termd: bool,
}

const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

/// Where an install goes.
struct Places {
    bin: PathBuf,
    share: PathBuf,
    desktop: PathBuf,
    app: PathBuf,
}

impl Places {
    fn new(home: &Path, prefix: Option<&Path>, app_dir: Option<&Path>) -> Self {
        let prefix = prefix.map_or_else(|| home.join(".local"), payload::absolutize);
        let app_dir = app_dir.map_or_else(|| home.join("Applications"), payload::absolutize);
        Self {
            bin: prefix.join("bin"),
            share: prefix.join("share/glyph3d"),
            desktop: prefix.join("share/applications/glyph3d-stage.desktop"),
            app: app_dir.join(format!("{APP_NAME}.app")),
        }
    }
}

/// The desktop entry with the installed program's full path: a menu does not search `~/.local`.
fn desktop_entry(template: &str, program: &Path) -> String {
    template
        .lines()
        .map(|line| match line.split_once('=') {
            Some((key @ ("Exec" | "TryExec"), _)) => format!("{key}={}\n", program.display()),
            _ => format!("{line}\n"),
        })
        .collect()
}

fn install_linux(repo: &Path, built: &Path, profile: &str, to: &Places) -> Result<(), String> {
    for bin in DIST_BINS {
        install_file(&built.join(bin), &to.bin.join(bin), 0o755)?;
    }
    payload::install_assets(repo, &to.share)?;
    let stamp = payload::build_stamp(&payload::checkout_stamp(repo), Some(repo), profile, None);
    install_text(&stamp, &to.share.join("BUILD"), 0o644)?;
    let template = repo.join("tools/linux/glyph3d-stage.desktop");
    let template = fs::read_to_string(&template)
        .map_err(|e| format!("failed to read {}: {e}", template.display()))?;
    install_text(
        &desktop_entry(&template, &to.bin.join("glyph3d-stage")),
        &to.desktop,
        0o644,
    )
}

/// Links `name` in the bin directory to the program inside the app.
fn link_into_app(to: &Places, name: &str) -> Result<(), String> {
    let (target, link) = (to.app.join("Contents/MacOS").join(name), to.bin.join(name));
    let new = to.bin.join(format!("{name}.new"));
    let _ = fs::remove_file(&new);
    fs::create_dir_all(&to.bin)
        .and_then(|()| std::os::unix::fs::symlink(&target, &new))
        .and_then(|()| fs::rename(&new, &link))
        .map_err(|e| format!("failed to link {}: {e}", link.display()))
}

fn install_macos(
    repo: &Path,
    args: &InstallArgs,
    profile: &str,
    to: &Places,
) -> Result<(), String> {
    let app = crate::bundle::bundle(
        repo,
        &BundleArgs {
            profile: profile.to_owned(),
            no_build: args.no_build,
            termd_bin: args.termd_bin.clone(),
            without_termd: args.without_termd,
            icon: None,
            out: None,
            sign: args.sign.clone(),
            dmg: None,
            notarize: None,
            portable: false,
            version: None,
        },
    )?;
    if let Some(dir) = to.app.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let new = to.app.with_file_name(format!(".{APP_NAME}.app.new"));
    if new.exists() {
        fs::remove_dir_all(&new).map_err(|e| format!("{}: {e}", new.display()))?;
    }
    run(Command::new("/usr/bin/ditto").arg(&app).arg(&new))?;
    crate::bundle::swap_dir(&new, &to.app)?;
    // So Spotlight and `open -a` see this copy at once.
    if let Err(e) = capture(Command::new(LSREGISTER).arg("-f").arg(&to.app)) {
        eprintln!("WARN  LaunchServices was not told of the new app: {e}");
    }
    link_into_app(to, "g3d-stage")?;
    link_into_app(to, "stagectl")
}

fn remove(path: &Path) -> Result<bool, String> {
    let gone = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => Err(e),
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
    };
    gone.map(|()| true)
        .map_err(|e| format!("failed to remove {}: {e}", path.display()))
}

fn uninstall(to: &Places, macos: bool) -> Result<(), String> {
    let mut paths: Vec<PathBuf> = DIST_BINS.iter().map(|bin| to.bin.join(bin)).collect();
    paths.push(to.share.clone());
    if macos {
        if to.app.is_dir() {
            let _ = capture(Command::new(LSREGISTER).arg("-u").arg(&to.app));
        }
        paths.push(to.app.clone());
    } else {
        paths.push(to.desktop.clone());
    }
    for path in &paths {
        if remove(path)? {
            println!("removed {}", path.display());
        }
    }
    println!("Saved state and running daemons are left alone.");
    Ok(())
}

fn install(repo: &Path, args: &InstallArgs) -> Result<(), String> {
    let macos = match std::env::consts::OS {
        "macos" => true,
        "linux" => false,
        other => return Err(format!("Stage installs on macOS and Linux, not {other}")),
    };
    let home = crate::dist::home_dir().ok_or("HOME is unset: nowhere to install to")?;
    let to = Places::new(&home, args.prefix.as_deref(), args.app_dir.as_deref());
    if args.uninstall {
        return uninstall(&to, macos);
    }
    let profile = if args.fast { "release" } else { "dist" };
    if macos {
        install_macos(repo, args, profile, &to)?;
        println!("==> Installed {}", to.app.display());
    } else {
        let built = payload::stage_binaries(repo, profile, !args.no_build)?;
        install_linux(repo, &built, profile, &to)?;
        if let Some(dir) = to.desktop.parent() {
            // Optional: a desktop without it reads the entry itself.
            let _ = capture(Command::new("update-desktop-database").arg(dir));
        }
        println!("==> Installed Stage's assets in {}", to.share.display());
        match Termd::find(None) {
            Ok(termd) => println!("    g3d-termd: {}", termd.bin.display()),
            Err(_) => println!(
                "WARN  no g3d-termd found: Stage's terminals need one in {} or on PATH",
                to.bin.display()
            ),
        }
    }
    println!(
        "    commands: g3d-stage, stagectl (in {})",
        to.bin.display()
    );
    let on_path = std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir == to.bin));
    if !on_path {
        println!("note  {} is not on this shell's PATH", to.bin.display());
    }
    if is_executable(&to.bin.join("glyph3d-native")) {
        println!(
            "note  {} is an older build that ran the wall; Stage does not use it",
            to.bin.join("glyph3d-native").display()
        );
    }
    Ok(())
}

/// Entry point for `cargo glyph install`.
pub fn run_install(args: &InstallArgs) -> ExitCode {
    match install(&workspace_root(), args) {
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
    use crate::payload::Scratch;

    #[test]
    fn places_default_to_the_home_and_follow_the_flags() {
        let home = Path::new("/srv/h");
        let to = Places::new(home, None, None);
        assert_eq!(to.bin, Path::new("/srv/h/.local/bin"));
        assert_eq!(to.app, Path::new("/srv/h/Applications/Glyph3D Stage.app"));
        let to = Places::new(home, Some(Path::new("/opt/x")), Some(Path::new("/apps")));
        assert_eq!(to.share, Path::new("/opt/x/share/glyph3d"));
        assert_eq!(to.app, Path::new("/apps/Glyph3D Stage.app"));
    }

    /// The Linux install, whole, into a scratch prefix with stand-in programs; then its removal,
    /// which leaves a stranger's file in the same directories alone.
    #[test]
    fn a_linux_install_puts_everything_in_place_and_uninstall_takes_only_that() {
        let dir = Scratch::new("install-linux");
        let built = dir.0.join("built");
        for bin in DIST_BINS {
            install_text(bin, &built.join(bin), 0o755).unwrap();
        }
        let to = Places::new(&dir.0, Some(&dir.0.join("p x")), None);
        let stranger = to.bin.join("g3d-termd");
        install_text("theirs", &stranger, 0o755).unwrap();
        let repo = workspace_root();
        install_linux(&repo, &built, "dist", &to).unwrap();
        for bin in DIST_BINS {
            assert!(is_executable(&to.bin.join(bin)), "{bin}");
        }
        let stamp = fs::read_to_string(to.share.join("BUILD")).unwrap();
        assert!(stamp.contains(&format!("\ntree {}\nprofile dist\n", repo.display())));
        let entry = fs::read_to_string(&to.desktop).unwrap();
        let program = to.bin.join("glyph3d-stage");
        for key in ["Exec", "TryExec"] {
            assert!(entry.contains(&format!("\n{key}={}\n", program.display())));
        }
        assert!(
            entry.contains("\nStartupWMClass=glyph3d-stage\n"),
            "{entry}"
        );
        assert!(to.share.join("atlas/curves.bin").is_file());

        uninstall(&to, false).unwrap();
        assert!(!to.share.exists() && !to.desktop.exists());
        assert_eq!(fs::read_to_string(&stranger).unwrap(), "theirs");
        assert_eq!(fs::read_dir(&to.bin).unwrap().count(), 1);
        uninstall(&to, false).expect("nothing left to remove is not an error");
    }

    #[test]
    fn a_link_into_the_app_replaces_the_script_that_was_there() {
        let dir = Scratch::new("install-link");
        let to = Places::new(&dir.0, None, None);
        install_text("#!/bin/sh\n", &to.bin.join("g3d-stage"), 0o755).unwrap();
        link_into_app(&to, "g3d-stage").unwrap();
        assert_eq!(
            fs::read_link(to.bin.join("g3d-stage")).unwrap(),
            to.app.join("Contents/MacOS/g3d-stage")
        );
    }
}
