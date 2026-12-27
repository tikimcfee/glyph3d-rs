//! A private Stage driven from outside, the way a hand drives it: a JSON script of synthetic
//! input (`stagectl input`), waits, expectations on the element table and the tree, and named
//! screenshots, run against a Stage this program starts and stops.
//!
//! ```sh
//! cargo build -p glyph-host --example ui_drive
//! cargo build -p glyph-host --bin glyph3d-stage   # by itself, and last: see below
//! # Stage opens a window and a GPU device. The window goes on the display named with
//! # --wayland-display and nowhere else: a virtual KWin session's, so nothing shows on a desk.
//! # On a host that shares its GPU go through `cargo glyph gpu-run`.
//! cargo glyph gpu-run timeout 170 dbus-run-session kwin_wayland --virtual --width 1600 \
//!     --height 1000 --no-lockscreen --socket ui-drive-1 --exit-with-session \
//!     "'$PWD/target/debug/examples/ui_drive' --wayland-display ui-drive-1 --script $PWD/tools/ui-drive/palette-tour.json --out $PWD/target/ui-drive/palette-tour"
//! ```
//!
//! The two builds are two commands on purpose. One `cargo build` naming both the example and
//! the binary gives the binary the example's dev-dependency features (`glyph-ui`'s
//! `test-support`), which is not the Stage a person runs; so does `cargo test` or
//! `cargo nextest` on `glyph-host`, which rebuilds `target/debug/glyph3d-stage` for the
//! integration tests. Build the binary by itself after either.
//!
//! **The display.** Without `--wayland-display NAME` nothing is started (exit 2), and NAME
//! must be a socket that is there. Stage gets `WAYLAND_DISPLAY=NAME` and no `DISPLAY`: the
//! display of the shell this is run from is never used, so a run cannot put a window on a
//! desktop by accident. `--check` reads a script and starts nothing.
//!
//! Everything the Stage touches is this run's own: a `0700` directory `/tmp/ui-drive-<pid>-<n>`
//! holding its control and surface sockets, state file, `stage.json`, session log, `HOME`, the
//! `XDG_*` directories and `G3D_TERMD_DIR`; a terminal group of the same name; no nested
//! Wayland display; and either no fleet (`GLYPH_NO_FLEET=1`) or, for a script with
//! `"fleet": true`, a fake bus (`fleet_client::fake_bus::FakeBus`) with one local host. Stage
//! is started with `--stage-allow-input-injection`, which is what lets the script's input in.
//!
//! One thing in a private Stage is not private: the shell of the window it opens at boot.
//! `g3d-termd` starts it as the user's own login shell in the user's own home, and whatever a
//! script types while no palette or modal has the keyboard would be typed into it. Stage has
//! no way to boot without it, so the run waits for that terminal, stops it, and only then
//! sends its first input; a run that does not see the terminal appear, or go, fails and tears
//! down having sent nothing. A script that says `"keep_boot_terminal": true` (or
//! `--keep-boot-terminal` with `--hold`) keeps the shell, and owns what it types.
//!
//! `--hold SECS` instead of `--script` keeps that Stage up for an outside client, with no steps:
//! once Stage answers it writes `<out>/hold.json` (`socket`, `driver_pid`, `stage_pid`,
//! `scratch_dir`), so `stagectl --socket <socket> ...` can be typed at it from another shell,
//! and it tears down when the time is up or on SIGINT or SIGTERM to `driver_pid`.
//! `--no-input-injection` starts it without the flag, to see `stagectl input` refused.
//!
//! `<out>/<name>.png` is one picture per `shot` step, `<out>/report.json` every step with what
//! Stage answered (for a pointer event: the point and the element that was hit), the pictures,
//! Stage's own memory figures, and what the teardown stopped. `<out>/stage.log` is the Stage's
//! output. Waits read `stagectl elements` and `tree`, which are the last frame's: "still" is
//! two equal looks with no frame pending (or four equal looks where a frame stays pending,
//! which the step's line in the report then says: an animation still running, as a rule).
//!
//! **Teardown.** The run ends by stopping the Stage it started (by PID), stopping the terminal
//! daemon of its own directory if one is up, and removing the directory, whether the script
//! passed, failed, panicked, ran out of time or was interrupted; a signal skips the last
//! readings and goes straight to it. If the daemon could not be stopped the directory is left
//! (the daemon lives in it), the report names it, and the run fails. Exit status: 0 passed, 1
//! failed or left something behind, 2 usage.
//!
//! A SIGKILL of this program cannot be torn down after. The kernel ends Stage with it (Linux),
//! and the fake bus is part of this process. What stays: the scratch directory, the terminal
//! daemon of that directory if Stage had started one (with the boot shell, if the kill came
//! before the run stopped it), and a fake bus's empty `/tmp/wfb-<pid>-<n>`. The run prints its
//! scratch directory when it starts; to clear up, `G3D_TERMD_DIR=<dir>/td g3d --ns <name> stop`
//! (the name is the directory's) and remove the directory. A later run never reuses the name.

#[cfg(unix)]
mod plan;
#[cfg(unix)]
mod script;

#[cfg(not(unix))]
fn main() {}

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    drive::main()
}

#[cfg(unix)]
mod drive {
    use std::collections::BTreeMap;
    use std::fs;
    // `pre_exec`, for the parent-death signal: Linux has it.
    #[cfg(target_os = "linux")]
    use std::os::unix::process::CommandExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitCode, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use agent_manager_core::{AgentRow, HostView, View};
    use clap::Parser;
    use fleet_client::fake_bus::FakeBus;
    use fleet_client::{RosterView, RosterViewEntry};
    use glyph_port::client::send_one_request;
    use glyph_port::{ControlCommand, INPUT_INJECTION_FLAG};
    use image::RgbaImage;
    use serde::Serialize;
    use serde_json::{json, Value};
    use termd_client::{ConnectOptions, Target, Termd};

    use crate::plan::{
        scratch_name, Args, BootShell, BootTerminalStep, BootTerminalWatch, Plan, STAGE_ENV_REMOVED,
    };
    use crate::script::{Expect, Script, Shot, Step};

    /// How long Stage gets to answer its first request.
    const BOOT_WITHIN: Duration = Duration::from_secs(60);
    /// How long Stage gets to end after SIGTERM before it is killed.
    const STOP_WITHIN: Duration = Duration::from_secs(5);
    /// How long the boot terminal gets to appear, and then to stop.
    const BOOT_TERMINAL_WITHIN: Duration = Duration::from_secs(10);
    /// The pause between two looks at Stage while waiting.
    const LOOK_EVERY: Duration = Duration::from_millis(60);
    /// The fixture fleet's one host.
    const FLEET_HOST: &str = glyph_ui::fixtures::LOCAL_HOST;

    /// Set by SIGINT and SIGTERM: the run stops at its next wait and tears down.
    static INTERRUPTED: AtomicBool = AtomicBool::new(false);

    extern "C" fn on_signal(_: libc::c_int) {
        INTERRUPTED.store(true, Ordering::SeqCst);
    }

    /// A step's line in the report.
    #[derive(Serialize, Debug)]
    struct StepReport {
        step: usize,
        kind: &'static str,
        what: String,
        ok: bool,
        ms: u64,
        #[serde(skip_serializing_if = "Value::is_null")]
        reply: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    }

    /// A picture's line in the report.
    #[derive(Serialize, Debug, Clone)]
    struct ShotReport {
        name: String,
        file: String,
        width: u32,
        height: u32,
        /// Captures taken until two in a row were the same picture.
        captures: u32,
        /// Whether two captures in a row were the same before the time was up.
        still: bool,
        /// The share of pixels that differ from the shot it had to differ from.
        #[serde(skip_serializing_if = "Option::is_none")]
        changed_from: Option<(String, f64)>,
    }

    /// What the teardown did.
    #[derive(Serialize, Debug, Default, Clone)]
    struct TeardownReport {
        stage_pid: u32,
        /// How Stage ended: `exited(0)`, `signal(15)`, `killed`.
        stage_ended: String,
        /// The terminal daemon of the run's own directory: stopped here, or already gone.
        termd: String,
        fleet: String,
        /// The run's scratch directory.
        scratch_dir: String,
        scratch_dir_removed: bool,
        /// What the teardown could not clear, each with how to; empty after a clean one.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        left_behind: Vec<String>,
    }

    #[derive(Serialize, Debug)]
    struct Report {
        script: String,
        description: String,
        /// `script`, or `hold` for a Stage kept up for an outside client.
        mode: &'static str,
        /// Whether Stage was started with `--stage-allow-input-injection`.
        input_injection: bool,
        /// How a hold ended: its time was up, or a signal.
        #[serde(skip_serializing_if = "Option::is_none")]
        hold_ended: Option<String>,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        failure: Option<String>,
        stage_args: Vec<String>,
        fleet: bool,
        /// The shell Stage opens at boot: `stopped`, `kept`, or why it was not stopped.
        boot_terminal: String,
        boot_ms: u64,
        total_ms: u64,
        steps: Vec<StepReport>,
        shots: Vec<ShotReport>,
        /// Stage's own figures (`stagectl inspect`), read after the last step.
        #[serde(skip_serializing_if = "Value::is_null")]
        inspect: Value,
        /// What `nvidia-smi` attributes to the Stage process, in MiB, when it can say.
        #[serde(skip_serializing_if = "Option::is_none")]
        nvidia_smi_used_mib: Option<u64>,
        teardown: TeardownReport,
    }

    /// The private Stage of one run. Dropping it tears it down, so a panic does too.
    struct PrivateStage {
        dir: PathBuf,
        ns: String,
        /// The one display Stage is given.
        wayland_display: String,
        process: Option<Child>,
        bus: Option<FakeBus>,
        args: Vec<String>,
        deadline: Instant,
        done: Option<TeardownReport>,
    }

    fn fixture_fleet() -> View {
        let agent = |name: &str, backend: &str, status: &str| AgentRow {
            name: name.to_owned(),
            backend: backend.to_owned(),
            status: status.to_owned(),
            live: true,
            session: format!("agent-{name}"),
            session_id: format!("sess-{name}"),
            ..AgentRow::default()
        };
        let entry = |harness: &str, model: &str, effort: Option<&str>| RosterViewEntry {
            key: match effort {
                Some(e) => format!("{harness}/{model}@{e}"),
                None => format!("{harness}/{model}"),
            },
            harness: harness.to_owned(),
            model: model.to_owned(),
            effort: effort.map(str::to_owned),
            available: true,
            tasks: vec!["build".to_owned(), "review".to_owned()],
            ..RosterViewEntry::default()
        };
        View {
            host: FLEET_HOST.to_owned(),
            hosts: vec![HostView {
                host: FLEET_HOST.to_owned(),
                reachable: true,
                agents: vec![
                    agent("builder", "claude", "processing"),
                    agent("reviewer", "codex", "waiting"),
                    agent("scout", "agy", "idle"),
                ],
                roster: Some(RosterView {
                    harnesses: vec!["claude".to_owned(), "codex".to_owned(), "agy".to_owned()],
                    entries: vec![
                        entry("claude", "opus", Some("high")),
                        entry("claude", "sonnet", None),
                        entry("codex", "gpt-5", Some("medium")),
                    ],
                    ..RosterView::default()
                }),
                ..HostView::default()
            }],
            ..View::default()
        }
    }

    /// `over` merged into `base`: objects key by key, anything else replaced; a script without
    /// a `config` (null) changes nothing.
    fn merge(base: &mut Value, over: &Value) {
        match (base, over) {
            (_, Value::Null) => {}
            (Value::Object(base), Value::Object(over)) => {
                for (key, value) in over {
                    merge(base.entry(key.clone()).or_insert(Value::Null), value);
                }
            }
            (base, over) => *base = over.clone(),
        }
    }

    /// The last lines of Stage's log, without its colour escapes.
    fn log_tail(path: &Path) -> String {
        let raw = fs::read_to_string(path).unwrap_or_default();
        let mut text = String::with_capacity(raw.len());
        let mut chars = raw.chars();
        while let Some(c) = chars.next() {
            if c == '\u{1b}' {
                // An escape sequence ends at its first letter.
                for e in chars.by_ref() {
                    if e.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                text.push(c);
            }
        }
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(30)..].join("\n")
    }

    impl PrivateStage {
        fn socket(&self) -> PathBuf {
            self.dir.join("ctl.sock")
        }

        fn log(&self) -> PathBuf {
            self.dir.join("stage.log")
        }

        fn pid(&self) -> u32 {
            self.process.as_ref().map_or(0, Child::id)
        }

        /// Fails when the run is out of time, was interrupted, or Stage is gone.
        fn alive(&mut self) -> Result<(), String> {
            if INTERRUPTED.load(Ordering::SeqCst) {
                return Err("interrupted".to_owned());
            }
            if Instant::now() >= self.deadline {
                return Err("the run's deadline passed".to_owned());
            }
            let log = self.log();
            match self.process.as_mut().map(Child::try_wait) {
                Some(Ok(None)) => Ok(()),
                Some(Ok(Some(status))) => Err(format!(
                    "Stage ended ({status}); its log ends:\n{}",
                    log_tail(&log)
                )),
                Some(Err(e)) => Err(format!("cannot ask after Stage: {e}")),
                None => Err("Stage was never started".to_owned()),
            }
        }

        /// One control command, answered: the result, or what Stage refused it with.
        fn ask(&mut self, command: ControlCommand) -> Result<Value, String> {
            self.alive()?;
            let reply = send_one_request(&self.socket(), command)?;
            match (reply.ok, reply.error) {
                (true, _) => Ok(reply.result.unwrap_or(Value::Null)),
                (false, Some(error)) => Err(error),
                (false, None) => Err("Stage refused the command without a reason".to_owned()),
            }
        }

        /// Sleep one look's pause, or fail when the wait's own time is up.
        fn pause(&mut self, until: Instant, waiting_for: &str) -> Result<(), String> {
            self.alive()?;
            if Instant::now() + LOOK_EVERY > until.min(self.deadline) {
                return Err(format!("timed out: {waiting_for}"));
            }
            std::thread::sleep(LOOK_EVERY);
            Ok(())
        }

        /// Boot the private Stage. A boot that fails is torn down here, and says what that
        /// stopped.
        fn start(
            script: &Script,
            allow_input: bool,
            wayland_display: &str,
            stage_bin: &Path,
            deadline: Instant,
        ) -> Result<Self, Box<(String, TeardownReport)>> {
            // A name of this run's own: `create_dir` fails on one that is there, so nothing of
            // an earlier run (one that was killed, say) is ever shared or in the way.
            let pid = std::process::id();
            let made = (0..16u128).find_map(|attempt| {
                let salt = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos());
                let name = scratch_name(pid, salt.wrapping_add(attempt.wrapping_mul(0x9e_3779)));
                let dir = Path::new("/tmp").join(&name);
                let mut builder = fs::DirBuilder::new();
                std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
                builder.create(&dir).ok().map(|()| (dir, name))
            });
            let Some((dir, ns)) = made else {
                let why = "cannot make a scratch directory under /tmp".to_owned();
                return Err(Box::new((why, TeardownReport::default())));
            };
            println!("  scratch: {} (terminal group {ns})", dir.display());
            let mut stage = Self {
                dir,
                ns,
                wayland_display: wayland_display.to_owned(),
                process: None,
                bus: None,
                args: Vec::new(),
                deadline,
                done: None,
            };
            match stage.boot(script, allow_input, stage_bin) {
                Ok(()) => Ok(stage),
                Err(e) => Err(Box::new((e, stage.teardown()))),
            }
        }

        fn boot(
            &mut self,
            script: &Script,
            allow_input: bool,
            stage_bin: &Path,
        ) -> Result<(), String> {
            let stage = self;
            let err = |what: &str, e: std::io::Error| format!("{what}: {e}");
            local_sock::ensure_private_dir(&stage.dir, "scratch")?;
            for name in ["td", "cache", "state", "config", "data", "home"] {
                local_sock::ensure_private_dir(&stage.dir.join(name), "scratch")?;
            }
            let mut config = json!({ "theme_preset": "dark" });
            merge(&mut config, &script.config);
            fs::write(stage.dir.join("stage.json"), config.to_string())
                .map_err(|e| err("stage.json", e))?;
            let log = fs::File::create(stage.log()).map_err(|e| err("stage.log", e))?;

            let d = &stage.dir;
            let flag = |name: &str, value: PathBuf| [name.to_owned(), value.display().to_string()];
            let mut args: Vec<String> = vec![
                "--stage-ns".to_owned(),
                stage.ns.clone(),
                "--stage-wayland".to_owned(),
                "none".to_owned(),
            ];
            if allow_input {
                args.push(INPUT_INJECTION_FLAG.to_owned());
            }
            args.extend(flag("--stage-socket", d.join("ctl.sock")));
            args.extend(flag("--stage-surface-socket", d.join("surf.sock")));
            args.extend(flag("--stage-state", d.join("state.json")));
            args.extend(flag("--stage-config", d.join("stage.json")));
            args.extend(flag("--stage-log", d.join("session.log")));
            stage.args.clone_from(&args);

            let mut command = Command::new(stage_bin);
            command
                .args(&args)
                .env("G3D_TERMD_DIR", d.join("td"))
                .env("HOME", d.join("home"))
                .env("XDG_CACHE_HOME", d.join("cache"))
                .env("XDG_CONFIG_HOME", d.join("config"))
                .env("XDG_STATE_HOME", d.join("state"))
                .env("XDG_DATA_HOME", d.join("data"))
                // The display named on the command line, and no other.
                .env("WAYLAND_DISPLAY", &stage.wayland_display)
                .stdin(Stdio::null())
                .stdout(log.try_clone().map_err(|e| err("stage.log", e))?)
                .stderr(log);
            // No other display, and nothing of the caller's own Stage, reaches this one.
            for name in STAGE_ENV_REMOVED {
                command.env_remove(name);
            }
            if script.fleet {
                let bus = FakeBus::start(FLEET_HOST);
                bus.offer_roster(true);
                bus.set_view(fixture_fleet());
                command.env("GLYPH_BUS_CONTROL_SOCKET", bus.control_path());
                stage.bus = Some(bus);
            } else {
                command.env("GLYPH_NO_FLEET", "1");
            }
            // If this program is killed outright, the kernel ends Stage with it.
            #[cfg(target_os = "linux")]
            // SAFETY: `prctl` is async-signal-safe and touches only the child being made.
            unsafe {
                command.pre_exec(|| {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let child = command
                .spawn()
                .map_err(|e| format!("cannot start {}: {e}", stage_bin.display()))?;
            stage.process = Some(child);

            // Wait for the first answer, bounded, watching for Stage ending instead.
            let boot_until = Instant::now() + BOOT_WITHIN;
            loop {
                stage.alive()?;
                if stage.socket().exists()
                    && send_one_request(&stage.socket(), ControlCommand::Ping).is_ok_and(|r| r.ok)
                {
                    break;
                }
                let log = stage.log();
                stage
                    .pause(boot_until, "Stage's first answer")
                    .map_err(|e| format!("{e}; its log ends:\n{}", log_tail(&log)))?;
            }
            // A `stage.json` Stage refused would leave the run on defaults without a word.
            let inspect = stage.ask(ControlCommand::Inspect)?;
            if let Some(refused) = inspect["config_error"].as_str().filter(|e| !e.is_empty()) {
                return Err(format!("Stage refused the run's stage.json: {refused}"));
            }
            let ports = stage.ask(ControlCommand::ListPorts)?;
            if ports["input_injection"] != allow_input {
                return Err(format!(
                    "the Stage at {} says input_injection {}, started {} {INPUT_INJECTION_FLAG}",
                    stage_bin.display(),
                    ports["input_injection"],
                    if allow_input { "with" } else { "without" }
                ));
            }
            Ok(())
        }

        /// Stop exactly what this run started. Safe to call twice.
        fn teardown(&mut self) -> TeardownReport {
            if let Some(done) = &self.done {
                return done.clone();
            }
            let mut report = TeardownReport::default();
            if let Some(mut child) = self.process.take() {
                report.stage_pid = child.id();
                let ended = match child.try_wait() {
                    Ok(Some(status)) => format!("already ended ({status})"),
                    _ => {
                        // SAFETY: our own child, not yet waited for, so the PID is still its.
                        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
                        let until = Instant::now() + STOP_WITHIN;
                        while matches!(child.try_wait(), Ok(None)) && Instant::now() < until {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        match child.try_wait() {
                            Ok(Some(status)) => format!("stopped ({status})"),
                            _ => {
                                let _ = child.kill();
                                let _ = child.wait();
                                "killed after it ignored SIGTERM".to_owned()
                            }
                        }
                    }
                };
                report.stage_ended = ended;
            } else {
                report.stage_ended = "never started".to_owned();
            }
            // The terminal daemon of this run's own directory and group, if Stage brought one up.
            let td = self.dir.join("td");
            let termd_socket = td.join(format!("termd-{}.sock", self.ns));
            let mut termd_left = false;
            report.termd = if termd_socket.exists() {
                let target = Target::namespace_in(&td, &self.ns);
                let opts = ConnectOptions::default();
                match Termd::connect_with(&target, "ui-drive-stop", opts, Box::new(|| {})) {
                    Ok(termd) => match termd.stop_and_wait() {
                        Ok(_) => "stopped".to_owned(),
                        Err(e) => {
                            termd_left = true;
                            format!("stop failed: {e}")
                        }
                    },
                    Err(e) => {
                        termd_left = true;
                        format!("not reachable: {e}")
                    }
                }
            } else {
                "not running (no socket left: it ends with its last terminal)".to_owned()
            };
            report.fleet = match self.bus.take() {
                Some(bus) => {
                    drop(bus);
                    "fake bus stopped".to_owned()
                }
                None => "none".to_owned(),
            };
            report.scratch_dir = self.dir.display().to_string();
            if termd_left {
                // A daemon that may still be up lives in this directory (its socket, its
                // log): removing it would leave a daemon nobody can reach. It stays, named.
                report.left_behind.push(format!(
                    "the terminal daemon of {dir} may still be running ({why}); its directory \
                     was left for it: G3D_TERMD_DIR={dir}/td g3d --ns {ns} stop, then remove {dir}",
                    dir = self.dir.display(),
                    why = report.termd,
                    ns = self.ns,
                ));
            } else {
                match fs::remove_dir_all(&self.dir) {
                    Ok(()) => report.scratch_dir_removed = true,
                    Err(e) => report
                        .left_behind
                        .push(format!("{} could not be removed: {e}", self.dir.display())),
                }
            }
            self.done = Some(report.clone());
            report
        }
    }

    impl Drop for PrivateStage {
        fn drop(&mut self) {
            self.teardown();
        }
    }

    /// How many windows the tree shows, and how many terminals its group `ns` lists.
    fn windows_and_terminals(tree: &Value, ns: &str) -> (usize, usize) {
        let empty = Vec::new();
        let windows = tree["outputs"]
            .as_array()
            .unwrap_or(&empty)
            .iter()
            .flat_map(|o| o["workspaces"].as_array().unwrap_or(&empty))
            .map(|ws| ws["windows"].as_array().map_or(0, Vec::len))
            .sum();
        let terminals = tree["groups"]
            .as_array()
            .unwrap_or(&empty)
            .iter()
            .filter(|g| g["group"] == ns)
            .map(|g| g["terminals"].as_array().map_or(0, Vec::len))
            .sum();
        (windows, terminals)
    }

    /// Stop the shell Stage opens at boot: a real login shell, which a stray key would type
    /// into. It is this run's own terminal, in its own group and daemon; the group is stopped
    /// through Stage, as `stagectl stop-group` twice, once Stage lists the terminal (before
    /// that the group's daemon is still coming up and the stop is refused). An error means
    /// the shell was not seen to appear, be stopped and go, and the caller must send no input.
    fn stop_boot_terminal(stage: &mut PrivateStage) -> Result<String, String> {
        let ns = stage.ns.clone();
        let mut watch = BootTerminalWatch::default();
        let mut until = Instant::now() + BOOT_TERMINAL_WITHIN;
        loop {
            let tree = stage.ask(ControlCommand::SurfaceTree)?;
            let found = match windows_and_terminals(&tree, &ns) {
                (0, 0) => BootShell::Absent,
                (_, 0) => BootShell::Opening,
                _ => BootShell::Listed,
            };
            let seen_before = watch.seen();
            let time_up = Instant::now() >= until;
            match watch.step(found, time_up) {
                BootTerminalStep::Wait => {}
                BootTerminalStep::Stop => {
                    // The first call arms the stop, the second within 3 s stops the group:
                    // the reply that says `stopping` is the one that did.
                    let mut stopping = false;
                    let mut refused = None;
                    for _ in 0..2 {
                        match stage.ask(ControlCommand::StopGroup { group: ns.clone() }) {
                            Ok(reply) if reply["stopping"] == true => {
                                stopping = true;
                                break;
                            }
                            Ok(_) => {}
                            Err(e) => {
                                refused = Some(e);
                                break;
                            }
                        }
                    }
                    if stopping {
                        watch.stop_sent();
                        until = Instant::now() + BOOT_TERMINAL_WITHIN;
                    } else if time_up {
                        return Err(format!(
                            "the group of the shell Stage opened at boot did not take the stop \
                             ({}): no input was sent",
                            refused.unwrap_or_else(|| "it stayed armed".to_owned())
                        ));
                    } else {
                        // Listed, and its group not live yet after all: look again.
                        stage.alive()?;
                        println!(
                            "  boot terminal: not stopped yet ({})",
                            refused.unwrap_or_else(|| "armed".to_owned())
                        );
                    }
                }
                BootTerminalStep::Done => return Ok("stopped".to_owned()),
                BootTerminalStep::Fail(why) => return Err(why.to_owned()),
            }
            if watch.seen() && !seen_before {
                until = Instant::now() + BOOT_TERMINAL_WITHIN;
            }
            stage.alive()?;
            std::thread::sleep(LOOK_EVERY);
        }
    }

    /// What must stop changing for Stage to count as still: the elements and the pointer, and
    /// each window's place as it is drawn.
    fn look(stage: &mut PrivateStage) -> Result<(Value, Value, Value), String> {
        let elements = stage.ask(ControlCommand::ListElements { output_id: None })?;
        let tree = stage.ask(ControlCommand::SurfaceTree)?;
        let empty = Vec::new();
        let mut poses = Vec::new();
        for output in tree["outputs"].as_array().unwrap_or(&empty) {
            for layer in output["hud_layers"].as_array().unwrap_or(&empty) {
                poses.push(json!([layer["kind"], layer["rect"], layer["scroll_px"]]));
            }
            for ws in output["workspaces"].as_array().unwrap_or(&empty) {
                poses.push(json!([ws["id"], ws["view_offset"]]));
                for win in ws["windows"].as_array().unwrap_or(&empty) {
                    poses.push(json!([
                        win["id"],
                        win["animated_translation"],
                        win["bounds"],
                        win["opacity"]
                    ]));
                }
            }
        }
        Ok((elements, tree, Value::Array(poses)))
    }

    /// Whether an output has a frame still to draw: the element table is that frame behind.
    fn frame_pending(elements: &Value) -> bool {
        elements["outputs"]
            .as_array()
            .is_some_and(|outs| outs.iter().any(|o| o["frame_pending"] == true))
    }

    /// How many looks running must agree before a wait stops minding a frame that stays
    /// pending (an output that is not being drawn, or something animating for ever).
    const LOOKS_WITHOUT_A_FRAME: u32 = 4;

    fn wait_still(stage: &mut PrivateStage, timeout_ms: u64) -> Result<Value, String> {
        let until = Instant::now() + Duration::from_millis(timeout_ms);
        let mut looks = 1_u32;
        let mut same_in_a_row = 1_u32;
        let (mut last_elements, _, mut last_poses) = look(stage)?;
        loop {
            stage.pause(until, "Stage to stand still")?;
            let (elements, _, poses) = look(stage)?;
            looks += 1;
            let pending = frame_pending(&elements);
            if elements == last_elements && poses == last_poses {
                same_in_a_row += 1;
                // Two equal looks at a table that is of the state as it is; or, where the
                // frame that would make it so does not come, a table that has stopped moving.
                if !pending || same_in_a_row >= LOOKS_WITHOUT_A_FRAME {
                    return Ok(json!({ "looks": looks, "frame_pending": pending }));
                }
            } else {
                same_in_a_row = 1;
            }
            last_elements = elements;
            last_poses = poses;
        }
    }

    fn expect(stage: &mut PrivateStage, want: &Expect) -> Result<Value, String> {
        let until = Instant::now() + Duration::from_millis(want.timeout_ms);
        let mut looks = 0_u32;
        let mut met_in_a_row = 0_u32;
        loop {
            let (elements, tree, _) = look(stage)?;
            looks += 1;
            let mut unmet = want.unmet(&elements, &tree);
            // The table is the last frame's. With a frame pending it may be of the state
            // before the step that is being checked, so the conditions count once that frame
            // is drawn, or, on a Stage that always has one pending (something animating), once
            // they have held `LOOKS_WITHOUT_A_FRAME` looks running.
            if unmet.is_empty() {
                met_in_a_row += 1;
                let pending = frame_pending(&elements);
                if !pending || met_in_a_row >= LOOKS_WITHOUT_A_FRAME {
                    return Ok(json!({ "looks": looks, "frame_pending": pending }));
                }
                unmet.push("a frame was still to be drawn".to_owned());
            } else {
                met_in_a_row = 0;
            }
            stage
                .pause(until, "the expectation")
                .map_err(|e| format!("{e}: {}", unmet.join("; ")))?;
        }
    }

    /// The share of pixels that differ between two pictures (1.0 when their sizes do).
    fn difference(a: &RgbaImage, b: &RgbaImage) -> f64 {
        if a.dimensions() != b.dimensions() {
            return 1.0;
        }
        let differing = a.pixels().zip(b.pixels()).filter(|(x, y)| x != y).count();
        differing as f64 / f64::from(a.width() * a.height()).max(1.0)
    }

    fn shot(
        stage: &mut PrivateStage,
        out: &Path,
        want: &Shot,
        taken: &BTreeMap<String, RgbaImage>,
    ) -> Result<(ShotReport, RgbaImage), String> {
        let path = out.join(&want.name).with_extension("png");
        let until = Instant::now() + Duration::from_millis(want.timeout_ms);
        let take = |stage: &mut PrivateStage| -> Result<RgbaImage, String> {
            stage.ask(ControlCommand::CaptureOutput {
                output_id: None,
                path: path.display().to_string(),
            })?;
            Ok(image::open(&path)
                .map_err(|e| format!("{}: {e}", path.display()))?
                .to_rgba8())
        };
        let mut captures = 1_u32;
        let mut last = take(stage)?;
        // Retake until two in a row are the same picture; a caret may blink for ever, so the
        // last one stands when the time is up, marked as not still.
        let still = loop {
            if stage.pause(until, "the picture to stand still").is_err() {
                stage.alive()?;
                break false;
            }
            let now = take(stage)?;
            captures += 1;
            let same = now == last;
            last = now;
            if same {
                break true;
            }
        };
        let changed_from = match &want.differs_from {
            Some(before) => {
                let earlier = taken
                    .get(before)
                    .ok_or_else(|| format!("no earlier shot '{before}'"))?;
                let share = difference(earlier, &last);
                if share <= 0.0 {
                    return Err(format!(
                        "shot '{}' is the same picture as '{before}': nothing changed on screen",
                        want.name
                    ));
                }
                Some((before.clone(), share))
            }
            None => None,
        };
        let report = ShotReport {
            name: want.name.clone(),
            file: path
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_default(),
            width: last.width(),
            height: last.height(),
            captures,
            still,
            changed_from,
        };
        Ok((report, last))
    }

    fn describe(step: &Step) -> (&'static str, String) {
        match step {
            Step::Input(event) => (
                "input",
                serde_json::to_string(event).unwrap_or_else(|_| event.kind().to_owned()),
            ),
            Step::Control(command) => ("control", command.to_string()),
            Step::WaitStill(_) => ("wait_still", String::new()),
            Step::Expect(want) => ("expect", serde_json::to_string(want).unwrap_or_default()),
            Step::Shot(want) => ("shot", want.name.clone()),
        }
    }

    /// What `nvidia-smi` attributes to process `pid`, in MiB; `None` when it does not list the
    /// process or does not answer within ten seconds.
    fn nvidia_smi_used_mib(pid: u32) -> Option<u64> {
        let mut child = Command::new("nvidia-smi")
            .args([
                "--query-compute-apps=pid,used_memory",
                "--format=csv,noheader,nounits",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        // The listing is a few lines, far under a pipe's buffer: waiting first cannot block it.
        let until = Instant::now() + Duration::from_secs(10);
        while matches!(child.try_wait(), Ok(None)) {
            if Instant::now() >= until {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let output = child.wait_with_output().ok()?;
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let (p, used) = line.split_once(',')?;
                (p.trim().parse::<u32>().ok()? == pid).then(|| used.trim().parse::<u64>().ok())?
            })
            .max()
    }

    /// Keep the Stage up for an outside client: write where it listens to `<out>/hold.json`,
    /// then wait for the hold's time to be up or for a signal. Says which ended it.
    fn hold(
        stage: &mut PrivateStage,
        secs: u64,
        out: &Path,
        allow_input: bool,
    ) -> Result<String, String> {
        let ready = out.join("hold.json");
        let info = json!({
            "socket": stage.socket(),
            "driver_pid": std::process::id(),
            "stage_pid": stage.pid(),
            "group": stage.ns,
            "scratch_dir": stage.dir,
            "input_injection": allow_input,
            "hold_secs": secs,
        });
        // Whole or absent: a client waiting on the file never reads half of it.
        local_sock::write_atomic(&ready, format!("{info}\n").as_bytes())
            .map_err(|e| format!("{}: {e}", ready.display()))?;
        println!(
            "  holding {secs} s: stagectl --socket {} <command>   (end it: kill -INT {})",
            stage.socket().display(),
            std::process::id()
        );
        let until = Instant::now() + Duration::from_secs(secs);
        let ended = loop {
            if INTERRUPTED.load(Ordering::SeqCst) {
                break Ok("a signal".to_owned());
            }
            if Instant::now() >= until {
                break Ok("its time was up".to_owned());
            }
            if let Err(e) = stage.alive() {
                break Err(format!("during the hold: {e}"));
            }
            std::thread::sleep(LOOK_EVERY);
        };
        let _ = fs::remove_file(&ready);
        ended
    }

    fn run_steps(
        stage: &mut PrivateStage,
        script: &Script,
        out: &Path,
        steps: &mut Vec<StepReport>,
        shots: &mut Vec<ShotReport>,
    ) -> Result<(), String> {
        let mut taken: BTreeMap<String, RgbaImage> = BTreeMap::new();
        for (idx, step) in script.steps.iter().enumerate() {
            let (kind, what) = describe(step);
            let start = Instant::now();
            let result = match step {
                Step::Input(event) => stage.ask(ControlCommand::Input {
                    event: event.clone(),
                    output_id: None,
                }),
                Step::Control(command) => serde_json::from_value::<ControlCommand>(command.clone())
                    .map_err(|e| format!("not a control command: {e}"))
                    .and_then(|command| stage.ask(command)),
                Step::WaitStill(wait) => wait_still(stage, wait.timeout_ms),
                Step::Expect(want) => expect(stage, want),
                Step::Shot(want) => shot(stage, out, want, &taken).map(|(report, picture)| {
                    let reply = serde_json::to_value(&report).unwrap_or(Value::Null);
                    taken.insert(report.name.clone(), picture);
                    shots.push(report);
                    reply
                }),
            };
            let ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            let line = |ok: bool, reply: Value, error: Option<String>| StepReport {
                step: idx + 1,
                kind,
                what: what.clone(),
                ok,
                ms,
                reply,
                error,
            };
            match result {
                Ok(reply) => {
                    println!("  {:>2}. {kind:<10} {ms:>5} ms  {what}", idx + 1);
                    steps.push(line(true, reply, None));
                }
                Err(error) => {
                    println!("  {:>2}. {kind:<10} FAILED  {what}\n      {error}", idx + 1);
                    steps.push(line(false, Value::Null, Some(error.clone())));
                    // What the screen showed when it went wrong, if Stage can still say.
                    let path = out.join("failure.png");
                    let _ = stage.ask(ControlCommand::CaptureOutput {
                        output_id: None,
                        path: path.display().to_string(),
                    });
                    return Err(format!("step {} ({kind}): {error}", idx + 1));
                }
            }
        }
        Ok(())
    }

    fn default_stage_bin() -> Result<PathBuf, String> {
        // `target/<profile>/examples/ui_drive` sits beside `target/<profile>/glyph3d-stage`.
        let exe = std::env::current_exe().map_err(|e| format!("cannot find myself: {e}"))?;
        let bin = exe
            .parent()
            .and_then(Path::parent)
            .map(|profile| profile.join("glyph3d-stage"))
            .ok_or_else(|| "cannot find the build this example is part of".to_owned())?;
        if bin.is_file() {
            Ok(bin)
        } else {
            Err(format!(
                "{} is not built: cargo build -p glyph-host --bin glyph3d-stage, or pass --stage-bin",
                bin.display()
            ))
        }
    }

    pub fn main() -> ExitCode {
        let args = Args::parse();
        let allow_input = !args.no_input_injection;
        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        // Decided before anything is read or started: which display, if any Stage at all.
        let wayland_display = match args.plan(runtime_dir.as_deref(), |p| p.exists()) {
            Ok(Plan::Check) => None,
            Ok(Plan::Start { wayland_display }) => Some(wayland_display),
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
        };
        let script = match (&args.script, args.hold) {
            (Some(path), _) => {
                let parsed = fs::read_to_string(path)
                    .map_err(|e| e.to_string())
                    .and_then(|text| Script::parse(&text));
                match parsed {
                    Ok(script) => script,
                    Err(e) => {
                        eprintln!("error: {}: {e}", path.display());
                        return ExitCode::from(2);
                    }
                }
            }
            // A hold is a script with no steps, then the wait.
            (None, Some(secs)) => Script {
                name: "hold".to_owned(),
                description: format!(
                    "A private Stage kept up for {secs} s for an outside stagectl, {} input.",
                    if allow_input { "taking" } else { "refusing" }
                ),
                fleet: args.fleet,
                keep_boot_terminal: args.keep_boot_terminal,
                config: Value::Null,
                steps: Vec::new(),
            },
            (None, None) => {
                eprintln!("error: give --script or --hold");
                return ExitCode::from(2);
            }
        };
        let Some(wayland_display) = wayland_display else {
            println!(
                "{}: {} steps, shots {:?}, fleet {}",
                script.name,
                script.steps.len(),
                script.shot_names(),
                script.fleet
            );
            for (idx, step) in script.steps.iter().enumerate() {
                let (kind, what) = describe(step);
                println!("  {:>2}. {kind:<10} {what}", idx + 1);
            }
            return ExitCode::SUCCESS;
        };
        let stage_bin = match args.stage_bin.map_or_else(default_stage_bin, Ok) {
            Ok(bin) => bin,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
        };
        let out = args
            .out
            .unwrap_or_else(|| Path::new("target/ui-drive").join(&script.name));
        // A capture is refused into a directory others can write: the pictures' is private.
        let out = match std::path::absolute(&out)
            .map_err(|e| e.to_string())
            .and_then(|out| local_sock::ensure_private_dir(&out, "ui-drive output").map(|()| out))
        {
            Ok(out) => out,
            Err(e) => {
                eprintln!("error: {}: {e}", out.display());
                return ExitCode::from(2);
            }
        };
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: a zeroed sigaction with a plain handler and an empty mask is valid.
            let mut act: libc::sigaction = unsafe { std::mem::zeroed() };
            act.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            act.sa_flags = libc::SA_RESTART;
            // SAFETY: installs a handler that only stores to an atomic.
            if unsafe { libc::sigaction(sig, &act, std::ptr::null_mut()) } != 0 {
                eprintln!("error: cannot watch signal {sig}");
                return ExitCode::FAILURE;
            }
        }

        let started = Instant::now();
        // Teardown has its own five seconds: the script's deadline leaves room for it. A hold
        // is its own budget, on top of the time Stage gets to boot.
        let deadline = started
            + match args.hold {
                Some(secs) => BOOT_WITHIN + Duration::from_secs(secs + 30),
                None => Duration::from_secs(args.deadline_secs.saturating_sub(10).max(5)),
            };
        println!("{}: {}", script.name, script.description);
        let mut steps = Vec::new();
        let mut shots = Vec::new();
        let mut inspect = Value::Null;
        let mut nvidia = None;
        let mut boot_ms = 0;
        let mut boot_terminal = "Stage did not start".to_owned();
        let mut stage_args = Vec::new();
        let teardown;
        let mut hold_ended = None;
        let booted =
            PrivateStage::start(&script, allow_input, &wayland_display, &stage_bin, deadline);
        let outcome = match booted {
            Ok(mut stage) => {
                boot_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                stage_args.clone_from(&stage.args);
                println!("  Stage {} answers after {boot_ms} ms", stage.pid());
                let stopped = if script.keep_boot_terminal {
                    Ok("kept".to_owned())
                } else {
                    stop_boot_terminal(&mut stage)
                };
                let outcome = match stopped {
                    Ok(what) => {
                        println!("  boot terminal: {what}");
                        boot_terminal = what;
                        run_steps(&mut stage, &script, &out, &mut steps, &mut shots)
                    }
                    Err(e) => {
                        boot_terminal = format!("not stopped: {e}");
                        Err(format!("the boot terminal could not be stopped: {e}"))
                    }
                };
                // Stage's figures are read before a hold (a signal that ends one ends the
                // asking), and not at all after a signal: that goes straight to the teardown.
                if !INTERRUPTED.load(Ordering::SeqCst) {
                    if let Ok(value) = stage.ask(ControlCommand::Inspect) {
                        inspect = value;
                    }
                    nvidia = nvidia_smi_used_mib(stage.pid());
                }
                let outcome = match (outcome, args.hold) {
                    (Ok(()), Some(secs)) => {
                        hold(&mut stage, secs, &out, allow_input).map(|ended| {
                            println!("  hold ended: {ended}");
                            hold_ended = Some(ended);
                        })
                    }
                    (outcome, _) => outcome,
                };
                let _ = fs::copy(stage.log(), out.join("stage.log"));
                teardown = stage.teardown();
                outcome
            }
            Err(failed) => {
                let (e, stopped) = *failed;
                teardown = stopped;
                Err(format!("Stage did not start: {e}"))
            }
        };
        // A run that passed and left a daemon or a directory behind has not passed.
        let outcome = match outcome {
            Ok(()) if !teardown.left_behind.is_empty() => Err(format!(
                "the teardown left something behind: {}",
                teardown.left_behind.join("; ")
            )),
            other => other,
        };
        let report = Report {
            script: script.name.clone(),
            description: script.description.clone(),
            mode: if args.hold.is_some() {
                "hold"
            } else {
                "script"
            },
            input_injection: allow_input,
            hold_ended,
            ok: outcome.is_ok(),
            failure: outcome.as_ref().err().cloned(),
            stage_args,
            fleet: script.fleet,
            boot_terminal,
            boot_ms,
            total_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            steps,
            shots,
            inspect,
            nvidia_smi_used_mib: nvidia,
            teardown,
        };
        let report_path = out.join("report.json");
        match serde_json::to_string_pretty(&report) {
            Ok(text) => {
                if let Err(e) = fs::write(&report_path, text + "\n") {
                    eprintln!("error: {}: {e}", report_path.display());
                }
            }
            Err(e) => eprintln!("error: report: {e}"),
        }
        println!(
            "  teardown: Stage {} {}; termd: {}; fleet: {}; scratch removed: {}",
            report.teardown.stage_pid,
            report.teardown.stage_ended,
            report.teardown.termd,
            report.teardown.fleet,
            report.teardown.scratch_dir_removed
        );
        for left in &report.teardown.left_behind {
            eprintln!("  LEFT BEHIND: {left}");
        }
        match &outcome {
            Ok(()) => {
                println!(
                    "{}: passed, {} steps, {} pictures in {}",
                    script.name,
                    report.steps.len(),
                    report.shots.len(),
                    out.display()
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!(
                    "{}: FAILED: {e}\n  report: {}",
                    script.name,
                    report_path.display()
                );
                ExitCode::FAILURE
            }
        }
    }
}
