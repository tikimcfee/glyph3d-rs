//! What a `ui_drive` invocation is allowed to do, decided before anything is started: its
//! arguments, the display Stage will be given, the name of the run's scratch directory, and
//! what to do about the shell Stage opens at boot. Plain decisions over plain data, so
//! `crates/glyph-host/src/app/input/tests_inject.rs` holds them without starting a Stage.

use std::path::{Path, PathBuf};

use clap::Parser;

#[derive(Parser, Debug, Clone)]
#[command(
    name = "ui_drive",
    about = "Run a UI script against a private Stage, with real synthetic input"
)]
pub struct Args {
    /// The script: JSON, see `tools/ui-drive/`.
    #[arg(long, value_name = "PATH", required_unless_present = "hold")]
    pub script: Option<PathBuf>,
    /// Instead of a script: boot the private Stage, write `<out>/hold.json` (its socket and
    /// this program's PID), keep it up for SECS for an outside `stagectl --socket`, then tear
    /// down. SIGINT or SIGTERM to this program ends the hold sooner, with the same teardown.
    #[arg(long, value_name = "SECS", conflicts_with_all = ["script", "check"],
          value_parser = clap::value_parser!(u64).range(1..=3600))]
    pub hold: Option<u64>,
    /// The Wayland socket Stage opens its window on: the NAME given to
    /// `kwin_wayland --virtual --socket NAME`. Required to start a Stage; Stage gets this
    /// display and no other.
    #[arg(long, value_name = "NAME")]
    pub wayland_display: Option<String>,
    /// With --hold: the fixture fleet a script asks for with `"fleet": true`.
    #[arg(long)]
    pub fleet: bool,
    /// With --hold: keep the shell Stage opens at boot (a real login shell).
    #[arg(long)]
    pub keep_boot_terminal: bool,
    /// With --hold: start Stage without `--stage-allow-input-injection`, to see it refuse.
    #[arg(long)]
    pub no_input_injection: bool,
    /// Where the pictures and report.json go (default `target/ui-drive/<script name>`).
    #[arg(long, value_name = "DIR")]
    pub out: Option<PathBuf>,
    /// The Stage to start (default: `glyph3d-stage` of this example's own build).
    #[arg(long, value_name = "PATH")]
    pub stage_bin: Option<PathBuf>,
    /// The whole run's budget in seconds, boot and teardown included.
    #[arg(long, default_value_t = 150)]
    pub deadline_secs: u64,
    /// Parse and check the script, print its steps, and exit: no Stage, no GPU.
    #[arg(long)]
    pub check: bool,
}

/// What the arguments come to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Read the script, print it, start nothing.
    Check,
    /// Start a Stage on `wayland_display`.
    Start {
        /// The value of Stage's `WAYLAND_DISPLAY`, and its only display.
        wayland_display: String,
    },
}

impl Args {
    /// Whether these arguments may start a Stage, and on which display. `socket_exists` says
    /// whether a path is there (the display's socket).
    ///
    /// A Stage is started only on a display named here. The caller's own `WAYLAND_DISPLAY` and
    /// `DISPLAY` are never a default: a shell that carries a desktop's display would get a
    /// Stage window on that desktop.
    pub fn plan(
        &self,
        runtime_dir: Option<&Path>,
        socket_exists: impl Fn(&Path) -> bool,
    ) -> Result<Plan, String> {
        // clap lets a conflict (--script with --hold) waive a requirement, so this is said here.
        if self.hold.is_none() && (self.fleet || self.keep_boot_terminal || self.no_input_injection)
        {
            return Err(
                "--fleet, --keep-boot-terminal and --no-input-injection go with --hold".to_owned(),
            );
        }
        if self.check {
            return Ok(Plan::Check);
        }
        let Some(name) = self
            .wayland_display
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
        else {
            return Err(
                "--wayland-display NAME is required to start a Stage: the socket given to \
                 `kwin_wayland --virtual --socket NAME`. Nothing was started: without it a \
                 Stage would open its window on whatever display this shell carries"
                    .to_owned(),
            );
        };
        let socket = if Path::new(name).is_absolute() {
            PathBuf::from(name)
        } else if name.contains('/') {
            return Err(format!(
                "--wayland-display '{name}' is neither a socket name nor an absolute path"
            ));
        } else {
            match runtime_dir.filter(|d| d.is_absolute()) {
                Some(dir) => dir.join(name),
                None => {
                    return Err(format!(
                        "XDG_RUNTIME_DIR is not set, so the socket '{name}' cannot be found"
                    ));
                }
            }
        };
        if !socket_exists(&socket) {
            return Err(format!(
                "no Wayland socket at {}: start `kwin_wayland --virtual --socket {name}` first \
                 (nothing was started)",
                socket.display()
            ));
        }
        Ok(Plan::Start {
            wayland_display: name.to_owned(),
        })
    }
}

/// The variables Stage must not inherit: another display, and a caller's own Stage.
pub const STAGE_ENV_REMOVED: [&str; 11] = [
    "DISPLAY",
    "WAYLAND_SOCKET",
    "GLYPH_STAGE_SOCKET",
    "GLYPH_STAGE_CONFIG",
    "GLYPH_STAGE_SHADER_DIR",
    "GLYPH_STAGE_LIVE_DIR",
    "GLYPH_STAGE_LOG",
    "GLYPH_PROFILE",
    "GLYPH_NO_FLEET",
    "GLYPH_STAGE_NO_FLEET",
    "GLYPH_BUS_CONTROL_SOCKET",
];

/// The name of a run's scratch directory under `/tmp` and of its terminal group: this
/// process's id and six hex digits of `salt` (the clock), so a later run that gets the same
/// id does not get the same name. Short: a socket path holds about a hundred bytes.
pub fn scratch_name(pid: u32, salt: u128) -> String {
    format!("ui-drive-{pid}-{:06x}", salt & 0xff_ffff)
}

/// What a look at Stage found of the shell it opens at boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootShell {
    /// No window, and no terminal listed in the run's group.
    Absent,
    /// Its window is there and its terminal is not listed yet: the group's daemon is still
    /// coming up, and a stop sent now is refused ("not live").
    Opening,
    /// The run's group lists a terminal: it can be stopped.
    Listed,
}

/// What to do next about the shell Stage opens at boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootTerminalStep {
    /// Look again in a moment.
    Wait,
    /// Its terminal is listed: stop its group now (the run's own), and say so with
    /// [`BootTerminalWatch::stop_sent`] once the group took the stop.
    Stop,
    /// It was stopped and is gone: input may be sent.
    Done,
    /// Give up, and send no input.
    Fail(&'static str),
}

/// Follows the boot terminal from not yet there, to opening, to listed, to stopped and gone.
/// The run sends no input before [`BootTerminalStep::Done`]: Stage opens that shell once, a
/// moment after it first answers, and a run that did not see it and stop it cannot know a key
/// will not be typed into it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BootTerminalWatch {
    seen: bool,
    stop_sent: bool,
}

impl BootTerminalWatch {
    /// Whether a look has found the shell or its window. The time it gets starts again then.
    pub fn seen(&self) -> bool {
        self.seen
    }

    /// The group took the stop. The time the shell gets to go starts then.
    pub fn stop_sent(&mut self) {
        self.stop_sent = true;
    }

    /// `found`: what this look found. `time_up`: the time for the next thing to happen (the
    /// shell to appear, its terminal to be listed, the stopped shell to go) has passed.
    pub fn step(&mut self, found: BootShell, time_up: bool) -> BootTerminalStep {
        if found != BootShell::Absent {
            self.seen = true;
        }
        match (self.stop_sent, found) {
            (true, BootShell::Absent) => BootTerminalStep::Done,
            (true, _) if time_up => BootTerminalStep::Fail(
                "the shell Stage opened at boot did not stop in time: no input was sent",
            ),
            (true, _) => BootTerminalStep::Wait,
            // Listed is always worth a stop, also at the last moment.
            (false, BootShell::Listed) => BootTerminalStep::Stop,
            (false, BootShell::Opening) if time_up => BootTerminalStep::Fail(
                "the window Stage opened at boot never listed its terminal, so its shell could \
                 not be stopped: no input was sent",
            ),
            (false, BootShell::Absent) if time_up && self.seen => BootTerminalStep::Fail(
                "the window Stage opened at boot went before its shell could be stopped, and \
                 it may open again: no input was sent",
            ),
            (false, BootShell::Absent) if time_up => BootTerminalStep::Fail(
                "the shell Stage opens at boot did not appear in time, so it could not be \
                 stopped, and it may still open: no input was sent",
            ),
            (false, _) => BootTerminalStep::Wait,
        }
    }
}
