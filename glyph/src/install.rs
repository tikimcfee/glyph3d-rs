//! Installs Stage for the user running it (`cargo glyph install`).
//!
//! ```text
//! Linux, under --prefix (default ~/.local):
//!   bin/glyph3d-stage bin/stagectl bin/g3d-stage bin/g3d-desk
//!   share/glyph3d/        atlas, fonts, user guide and the BUILD stamp
//!   share/applications/   the desktop entry
//!   ~/.config/systemd/user/g3d-desk.service  (default prefix; <prefix>/lib/systemd/user/ otherwise)
//! macOS:
//!   <--app-dir, default ~/Applications>/Glyph3D Stage.app   (cargo glyph bundle makes it)
//!   <--prefix>/bin/{g3d-stage,stagectl,g3d-desk}            links into the app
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
    /// Build Stage with 2-stage LLVM Profile-Guided Optimization on top of the `dist` profile.
    #[arg(long, conflicts_with_all = ["fast", "no_build", "uninstall"])]
    pub pgo: bool,
    /// Install what the chosen profile last built.
    #[arg(long)]
    pub no_build: bool,
    /// Remove what an install put here. Saved state and running daemons are left alone.
    #[arg(long, conflicts_with_all = ["fast", "pgo", "no_build", "sign", "termd_bin", "without_termd"])]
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

/// Name of the persistent Linux user systemd unit for `g3d-desk`.
pub const DESK_SERVICE_NAME: &str = "g3d-desk.service";

/// Where an install goes.
struct Places {
    bin: PathBuf,
    share: PathBuf,
    desktop: PathBuf,
    systemd_unit: PathBuf,
    /// True when installing into the user's default prefix (so live `systemctl --user` applies).
    manage_systemd: bool,
    app: PathBuf,
}

impl Places {
    fn new(
        home: &Path,
        config_home: Option<&Path>,
        prefix: Option<&Path>,
        app_dir: Option<&Path>,
    ) -> Self {
        let default_prefix = home.join(".local");
        let prefix = prefix.map_or_else(|| default_prefix.clone(), payload::absolutize);
        let custom_prefix = prefix != default_prefix;
        let app_dir = app_dir.map_or_else(|| home.join("Applications"), payload::absolutize);
        let systemd_unit = if custom_prefix {
            prefix.join("lib/systemd/user").join(DESK_SERVICE_NAME)
        } else {
            config_home
                .map(payload::absolutize)
                .unwrap_or_else(|| home.join(".config"))
                .join("systemd/user")
                .join(DESK_SERVICE_NAME)
        };
        Self {
            bin: prefix.join("bin"),
            share: prefix.join("share/glyph3d"),
            desktop: prefix.join("share/applications/glyph3d-stage.desktop"),
            systemd_unit,
            manage_systemd: !custom_prefix,
            app: app_dir.join(format!("{APP_NAME}.app")),
        }
    }
}

/// Format a path as one safe `ExecStart=` argv token for a systemd unit (escaping `%` specifiers
/// and double-quoting whenever whitespace, quotes, or backslashes appear).
fn systemd_exec_arg(path: &Path) -> String {
    let raw = path.display().to_string();
    let escaped = raw.replace('%', "%%");
    let needs_quotes = escaped.is_empty()
        || escaped
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | ';'));
    if needs_quotes {
        let quoted = escaped.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{quoted}\"")
    } else {
        escaped
    }
}

/// Render the persistent user systemd unit for `g3d-desk serve` under `graphical-session.target`.
pub fn render_desk_service(desk_bin: &Path) -> String {
    let bin = systemd_exec_arg(desk_bin);
    format!(
        "[Unit]\n\
         Description=Glyph3D Stage zero-idle desktop KVM and snapshot host daemon (g3d-desk)\n\
         PartOf=graphical-session.target\n\
         After=graphical-session.target pipewire.service xdg-desktop-portal.service rmuxai-bus.service\n\
         Wants=rmuxai-bus.service\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={bin} serve\n\
         Restart=on-failure\n\
         RestartSec=2\n\
         KillMode=mixed\n\
         TimeoutStopSec=5\n\
         MemoryHigh=1G\n\
         \n\
         [Install]\n\
         WantedBy=graphical-session.target\n"
    )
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
    )?;
    install_text(
        &render_desk_service(&to.bin.join("g3d-desk")),
        &to.systemd_unit,
        0o644,
    )
}

/// Parse a positive PID from `systemctl --user show -p MainPID --value`.
fn parse_systemd_main_pid(raw: &str) -> Option<u32> {
    raw.trim().parse::<u32>().ok().filter(|&pid| pid > 0)
}

/// Extract a valid 64-char lowercase-hex `code_fingerprint` from `g3d-desk --version --json`.
/// Fails closed (`None`) on legacy payloads, missing fields, malformed JSON, or invalid values.
fn parse_desk_code_fingerprint(json: &str) -> Option<String> {
    let val: serde_json::Value = serde_json::from_str(json).ok()?;
    let fp = val.get("code_fingerprint")?.as_str()?.trim();
    (fp.len() == 64 && fp.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| fp.to_owned())
}

/// Decide whether an active `g3d-desk.service` must be restarted after installing a new build.
///
/// Returns `false` **only** when the rendered unit file did not change AND both the currently
/// running binary and the newly installed binary expose identical non-empty code fingerprints;
/// fails closed (`true`) in every other case (unit change, code change, legacy pre-fingerprint
/// binary, or probe failure).
fn desk_service_needs_restart(
    running_fp: Option<&str>,
    installed_fp: Option<&str>,
    unit_changed: bool,
) -> bool {
    if unit_changed {
        return true;
    }
    !matches!(
        (running_fp, installed_fp),
        (Some(running), Some(installed)) if !running.is_empty() && running == installed
    )
}

fn probe_desk_fingerprint(exe: &Path) -> Option<String> {
    let out = capture(Command::new(exe).args(["--version", "--json"])).ok()?;
    parse_desk_code_fingerprint(&out)
}

fn probe_running_desk_fingerprint(to: &Places) -> Option<String> {
    if !to.manage_systemd {
        return None;
    }
    let active = Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", DESK_SERVICE_NAME])
        .status()
        .is_ok_and(|s| s.success());
    if !active {
        return None;
    }
    let pid_raw = capture(Command::new("systemctl").args([
        "--user",
        "show",
        "-p",
        "MainPID",
        "--value",
        DESK_SERVICE_NAME,
    ]))
    .ok()?;
    let pid = parse_systemd_main_pid(&pid_raw)?;
    probe_desk_fingerprint(&PathBuf::from(format!("/proc/{pid}/exe")))
}

/// Best-effort user systemd activation for `g3d-desk.service` on default-prefix Linux installs:
/// reloads unit files, enables the unit for future graphical logins, and restarts it if already
/// running when `needs_restart` is true (skipping restart when both unit and `g3d-desk` code
/// fingerprint are unchanged), or starts it now when `graphical-session.target` is active and no
/// transient `g3d-desk-live.service` holds the capability.
fn sync_desk_systemd_unit(to: &Places, needs_restart: bool) {
    if !to.manage_systemd {
        return;
    }
    if let Err(e) = capture(Command::new("systemctl").args(["--user", "daemon-reload"])) {
        println!("note  systemd user daemon-reload skipped ({e})");
        return;
    }
    if let Err(e) = capture(Command::new("systemctl").args(["--user", "enable", DESK_SERVICE_NAME]))
    {
        eprintln!("WARN  could not enable {DESK_SERVICE_NAME}: {e}");
    }
    let is_active = |unit: &str| {
        Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", unit])
            .status()
            .is_ok_and(|s| s.success())
    };
    if is_active(DESK_SERVICE_NAME) {
        if needs_restart {
            match capture(Command::new("systemctl").args(["--user", "restart", DESK_SERVICE_NAME]))
            {
                Ok(_) => println!("    restarted {DESK_SERVICE_NAME}"),
                Err(e) => eprintln!("WARN  could not restart {DESK_SERVICE_NAME}: {e}"),
            }
        } else {
            println!("    kept {DESK_SERVICE_NAME} running (code and unit unchanged)");
        }
    } else if is_active("graphical-session.target") && !is_active("g3d-desk-live.service") {
        match capture(Command::new("systemctl").args(["--user", "start", DESK_SERVICE_NAME])) {
            Ok(_) => println!("    started {DESK_SERVICE_NAME}"),
            Err(e) => eprintln!("WARN  could not start {DESK_SERVICE_NAME}: {e}"),
        }
    }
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
            pgo: args.pgo,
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
    link_into_app(to, "stagectl")?;
    link_into_app(to, "g3d-desk")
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
        if to.manage_systemd && to.systemd_unit.exists() {
            let _ = capture(Command::new("systemctl").args([
                "--user",
                "disable",
                "--now",
                DESK_SERVICE_NAME,
            ]));
        }
        paths.push(to.desktop.clone());
        paths.push(to.systemd_unit.clone());
    }
    for path in &paths {
        if remove(path)? {
            println!("removed {}", path.display());
        }
    }
    if !macos && to.manage_systemd {
        let _ = capture(Command::new("systemctl").args(["--user", "daemon-reload"]));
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
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let to = Places::new(
        &home,
        config_home.as_deref(),
        args.prefix.as_deref(),
        args.app_dir.as_deref(),
    );
    if args.uninstall {
        return uninstall(&to, macos);
    }
    let profile = if args.fast { "release" } else { "dist" };
    if macos {
        install_macos(repo, args, profile, &to)?;
        println!("==> Installed {}", to.app.display());
    } else {
        let built = payload::stage_binaries(repo, profile, !args.no_build, args.pgo)?;
        let stamp_profile = crate::dist::dist_profile_label(repo, profile);
        let prev_unit = fs::read_to_string(&to.systemd_unit).ok();
        let running_fp = probe_running_desk_fingerprint(&to);
        install_linux(repo, &built, &stamp_profile, &to)?;
        let new_unit = fs::read_to_string(&to.systemd_unit).ok();
        let unit_changed = match (&prev_unit, &new_unit) {
            (Some(prev), Some(next)) => prev != next,
            _ => true,
        };
        let installed_fp = if to.manage_systemd {
            probe_desk_fingerprint(&to.bin.join("g3d-desk"))
        } else {
            None
        };
        let needs_restart = desk_service_needs_restart(
            running_fp.as_deref(),
            installed_fp.as_deref(),
            unit_changed,
        );
        sync_desk_systemd_unit(&to, needs_restart);
        if let Some(dir) = to.desktop.parent() {
            // Optional: a desktop without it reads the entry itself.
            let _ = capture(Command::new("update-desktop-database").arg(dir));
        }
        println!("==> Installed Stage's assets in {}", to.share.display());
        println!("    desk service: {}", to.systemd_unit.display());
        match Termd::find(None) {
            Ok(termd) => println!("    g3d-termd: {}", termd.bin.display()),
            Err(_) => println!(
                "WARN  no g3d-termd found: Stage's terminals need one in {} or on PATH",
                to.bin.display()
            ),
        }
    }
    println!(
        "    commands: g3d-stage, stagectl, g3d-desk (in {})",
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
        let to = Places::new(home, None, None, None);
        assert_eq!(to.bin, Path::new("/srv/h/.local/bin"));
        assert_eq!(
            to.systemd_unit,
            Path::new("/srv/h/.config/systemd/user/g3d-desk.service")
        );
        assert!(to.manage_systemd);
        assert_eq!(to.app, Path::new("/srv/h/Applications/Glyph3D Stage.app"));

        let xdg = Places::new(home, Some(Path::new("/srv/cfg")), None, None);
        assert_eq!(
            xdg.systemd_unit,
            Path::new("/srv/cfg/systemd/user/g3d-desk.service")
        );
        assert!(xdg.manage_systemd);

        let explicit_default = Places::new(home, None, Some(Path::new("/srv/h/.local")), None);
        assert_eq!(
            explicit_default.systemd_unit,
            Path::new("/srv/h/.config/systemd/user/g3d-desk.service")
        );
        assert!(explicit_default.manage_systemd);

        let to = Places::new(
            home,
            None,
            Some(Path::new("/opt/x")),
            Some(Path::new("/apps")),
        );
        assert_eq!(to.share, Path::new("/opt/x/share/glyph3d"));
        assert_eq!(
            to.systemd_unit,
            Path::new("/opt/x/lib/systemd/user/g3d-desk.service")
        );
        assert!(!to.manage_systemd);
        assert_eq!(to.app, Path::new("/apps/Glyph3D Stage.app"));
    }

    #[test]
    fn desk_service_quotes_spaces_and_escapes_specifiers() {
        let plain = render_desk_service(Path::new("/srv/bin/g3d-desk"));
        assert!(plain.contains("\nExecStart=/srv/bin/g3d-desk serve\n"));
        assert!(plain.contains("\nPartOf=graphical-session.target\n"));
        assert!(plain.contains("\nWantedBy=graphical-session.target\n"));
        assert!(plain.contains("\nMemoryHigh=1G\n"));

        let spaced = render_desk_service(Path::new("/srv/my 100% dir/g3d-desk"));
        assert!(
            spaced.contains("\nExecStart=\"/srv/my 100%% dir/g3d-desk\" serve\n"),
            "{spaced}"
        );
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
        let to = Places::new(&dir.0, None, Some(&dir.0.join("p x")), None);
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
        let unit = fs::read_to_string(&to.systemd_unit).unwrap();
        assert!(
            unit.contains(&format!(
                "\nExecStart=\"{}\" serve\n",
                to.bin.join("g3d-desk").display()
            )),
            "{unit}"
        );
        assert!(to.share.join("atlas/curves.bin").is_file());

        uninstall(&to, false).unwrap();
        assert!(!to.share.exists() && !to.desktop.exists() && !to.systemd_unit.exists());
        assert_eq!(fs::read_to_string(&stranger).unwrap(), "theirs");
        assert_eq!(fs::read_dir(&to.bin).unwrap().count(), 1);
        uninstall(&to, false).expect("nothing left to remove is not an error");
    }

    #[test]
    fn a_link_into_the_app_replaces_the_script_that_was_there() {
        let dir = Scratch::new("install-link");
        let to = Places::new(&dir.0, None, None, None);
        install_text("#!/bin/sh\n", &to.bin.join("g3d-stage"), 0o755).unwrap();
        link_into_app(&to, "g3d-stage").unwrap();
        assert_eq!(
            fs::read_link(to.bin.join("g3d-stage")).unwrap(),
            to.app.join("Contents/MacOS/g3d-stage")
        );
    }

    #[test]
    fn parse_desk_code_fingerprint_validates_schema_and_fails_closed() {
        let fp = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let valid = format!(
            r#"{{"binary":"g3d-desk","version":"0.1.0","build_revision":"deadbeef","local_changes":false,"code_fingerprint":"{fp}","platform":"linux/amd64"}}"#
        );
        assert_eq!(parse_desk_code_fingerprint(&valid).as_deref(), Some(fp));

        // Legacy pre-fingerprint JSON -> fail closed (`None`).
        let legacy = r#"{"binary":"g3d-desk","version":"0.1.0","build_revision":"deadbeef","local_changes":false,"platform":"linux/amd64"}"#;
        assert_eq!(parse_desk_code_fingerprint(legacy), None);

        // Malformed JSON, empty string, whitespace, non-string, wrong length, or uppercase hex.
        for bad in [
            "",
            "   ",
            "{not-json",
            r#"{"code_fingerprint":""}"#,
            r#"{"code_fingerprint":"   "}"#,
            r#"{"code_fingerprint":null}"#,
            r#"{"code_fingerprint":12345}"#,
            r#"{"code_fingerprint":"deadbeef"}"#,
            r#"{"code_fingerprint":"0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef"}"#,
            r#"{"code_fingerprint":"zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"}"#,
        ] {
            assert_eq!(
                parse_desk_code_fingerprint(bad),
                None,
                "expected None for {bad:?}"
            );
        }
    }

    #[test]
    fn desk_service_needs_restart_only_skips_when_unit_and_fingerprints_match() {
        let fp_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let fp_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        // The ONLY skip-restart case: unchanged unit + equal non-empty fingerprints.
        assert!(!desk_service_needs_restart(Some(fp_a), Some(fp_a), false));

        // Every other case fails closed (`true`).
        assert!(desk_service_needs_restart(Some(fp_a), Some(fp_a), true));
        assert!(desk_service_needs_restart(Some(fp_a), Some(fp_b), false));
        assert!(desk_service_needs_restart(Some(fp_a), Some(fp_b), true));
        assert!(desk_service_needs_restart(None, Some(fp_a), false));
        assert!(desk_service_needs_restart(Some(fp_a), None, false));
        assert!(desk_service_needs_restart(None, None, false));
        assert!(desk_service_needs_restart(None, None, true));
        assert!(desk_service_needs_restart(Some(""), Some(""), false));
    }

    #[test]
    fn parse_systemd_main_pid_rejects_zero_and_invalid() {
        assert_eq!(parse_systemd_main_pid("4242\n"), Some(4242));
        assert_eq!(parse_systemd_main_pid("  1  "), Some(1));
        for bad in ["0", "0\n", "", "   ", "-1", "abc"] {
            assert_eq!(
                parse_systemd_main_pid(bad),
                None,
                "expected None for {bad:?}"
            );
        }
    }
}
