//! `g3d-stage`: starts the installed Stage it sits beside, detached from the terminal it was
//! typed in.
//!
//! ```text
//! g3d-stage [STAGE_ARGS...]        start Stage and return
//! g3d-stage --fg [STAGE_ARGS...]   run Stage in this terminal
//! g3d-stage --installed [--short]  what is installed: its path and BUILD stamp (or stamp only)
//! ```
//!
//! It finds Stage from its own location, links resolved, so no path is compiled in: the program
//! beside it, and on macOS the application both are inside, which `open` starts. Every other
//! argument is Stage's own, `--help` included.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// The installed Stage `launcher` belongs to.
#[derive(Debug, PartialEq, Eq)]
struct Installed {
    program: PathBuf,
    /// The macOS application the program is inside.
    app: Option<PathBuf>,
    build_stamp: PathBuf,
}

impl Installed {
    fn beside(launcher: &Path) -> Option<Self> {
        let bin_dir = launcher.parent()?;
        let above = bin_dir.parent()?;
        let app = (bin_dir.ends_with("Contents/MacOS"))
            .then(|| above.parent())
            .flatten();
        Some(Self {
            program: bin_dir.join("glyph3d-stage"),
            app: app.map(Path::to_path_buf),
            build_stamp: match app {
                Some(_) => above.join("Resources/BUILD"),
                None => above.join("share/glyph3d/BUILD"),
            },
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Ask {
    Installed {
        short: bool,
    },
    /// Run Stage in place of this process.
    Foreground(Vec<OsString>),
    Detached(Vec<OsString>),
}

fn parse(args: impl IntoIterator<Item = OsString>) -> Ask {
    let mut args: Vec<OsString> = args.into_iter().collect();
    match args.first().and_then(|a| a.to_str()) {
        Some("--installed") => {
            let short = args.get(1).and_then(|a| a.to_str()) == Some("--short");
            Ask::Installed { short }
        }
        Some("--fg") => {
            args.remove(0);
            Ask::Foreground(args)
        }
        Some("-h" | "--help" | "-V" | "--version") => Ask::Foreground(args),
        _ => Ask::Detached(args),
    }
}

fn format_installed_stamp<'a>(raw: &'a str, path: &Path) -> Result<&'a str, String> {
    raw.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or_else(|| format!("empty BUILD stamp at {}", path.display()))
}

#[cfg(unix)]
fn start(stage: &Installed, ask: Ask) -> Result<(), String> {
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};

    let failed = |what: &Path, e: std::io::Error| format!("cannot run {}: {e}", what.display());
    match ask {
        Ask::Installed { short } => {
            let stamp = std::fs::read_to_string(&stage.build_stamp)
                .map_err(|e| format!("no BUILD stamp at {}: {e}", stage.build_stamp.display()))?;
            if short {
                let line = format_installed_stamp(&stamp, &stage.build_stamp)?;
                println!("{line}");
            } else {
                println!(
                    "{}",
                    stage.app.as_deref().unwrap_or(&stage.program).display()
                );
                print!("{stamp}");
            }
            Ok(())
        }
        Ask::Foreground(args) => Err(failed(
            &stage.program,
            Command::new(&stage.program).args(args).exec(),
        )),
        Ask::Detached(args) => {
            if let Some(app) = &stage.app {
                let mut open = Command::new("/usr/bin/open");
                if args.is_empty() {
                    open.arg("-a").arg(app);
                } else {
                    // Arguments reach only a new instance.
                    open.args(["-n", "-a"]).arg(app).arg("--args").args(args);
                }
                return Err(failed(Path::new("/usr/bin/open"), open.exec()));
            }
            let mut cmd = Command::new(&stage.program);
            // Stage writes its own log (`stagectl inspect` names it).
            cmd.args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            // SAFETY: setsid(2) is async-signal-safe and touches no memory of this process. A
            // session of its own keeps Stage alive when the terminal closes.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            cmd.spawn().map(drop).map_err(|e| failed(&stage.program, e))
        }
    }
}

#[cfg(not(unix))]
fn start(_: &Installed, _: Ask) -> Result<(), String> {
    Err("Stage installs on macOS and Linux".to_owned())
}

fn main() -> ExitCode {
    let result = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|e| format!("cannot tell where this program is: {e}"))
        .and_then(|me| {
            Installed::beside(&me).ok_or_else(|| format!("{} is in no directory", me.display()))
        })
        .and_then(|stage| start(&stage, parse(std::env::args_os().skip(1))));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("g3d-stage: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_is_found_in_an_application_and_under_a_prefix() {
        let app = Installed::beside(Path::new("/A/Glyph3D Stage.app/Contents/MacOS/g3d-stage"));
        assert_eq!(
            app,
            Some(Installed {
                program: PathBuf::from("/A/Glyph3D Stage.app/Contents/MacOS/glyph3d-stage"),
                app: Some(PathBuf::from("/A/Glyph3D Stage.app")),
                build_stamp: PathBuf::from("/A/Glyph3D Stage.app/Contents/Resources/BUILD"),
            })
        );
        let prefix = Installed::beside(Path::new("/p/bin/g3d-stage")).unwrap();
        assert_eq!(prefix.app, None);
        assert_eq!(prefix.program, Path::new("/p/bin/glyph3d-stage"));
        assert_eq!(prefix.build_stamp, Path::new("/p/share/glyph3d/BUILD"));
    }

    #[test]
    fn only_the_first_argument_is_the_launchers_own() {
        let ask = |args: &[&str]| parse(args.iter().map(OsString::from));
        let own = |args: &[&str]| args.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(ask(&["--installed"]), Ask::Installed { short: false });
        assert_eq!(
            ask(&["--installed", "--short"]),
            Ask::Installed { short: true }
        );
        assert_eq!(
            ask(&["--fg", "--stage-ns", "a b"]),
            Ask::Foreground(own(&["--stage-ns", "a b"]))
        );
        assert_eq!(ask(&["--help"]), Ask::Foreground(own(&["--help"])));
        assert_eq!(ask(&["-h"]), Ask::Foreground(own(&["-h"])));
        assert_eq!(ask(&["--version"]), Ask::Foreground(own(&["--version"])));
        assert_eq!(ask(&["-V"]), Ask::Foreground(own(&["-V"])));
        assert_eq!(ask(&[]), Ask::Detached(vec![]));
        assert_eq!(
            ask(&["--stage-ns", "--fg"]),
            Ask::Detached(own(&["--stage-ns", "--fg"]))
        );
    }

    #[test]
    fn installed_short_stamp_returns_first_nonempty_line_and_rejects_empty() {
        let p = Path::new("/p/share/glyph3d/BUILD");
        assert_eq!(
            format_installed_stamp("v0.1.0-105-ge56c4701 main 2026-12-25 03:26\n", p).unwrap(),
            "v0.1.0-105-ge56c4701 main 2026-12-25 03:26"
        );
        assert_eq!(
            format_installed_stamp("\n  e56c4701 main  \nsecond\n", p).unwrap(),
            "e56c4701 main"
        );
        assert!(format_installed_stamp("", p)
            .unwrap_err()
            .contains("empty BUILD stamp"));
        assert!(format_installed_stamp("   \n\t\n", p)
            .unwrap_err()
            .contains("empty BUILD stamp"));
    }
}
