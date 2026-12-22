//! `cargo glyph live`: Stage as a Relax live session. Stage's own source runs under makepad's
//! `relax` JIT, which watches the tree and applies each saved edit to the running process or
//! refuses it (`crates/glyph-host/src/live/tree.rs`), and `stagectl live ...` loads guest
//! programs. Guide: `docs/stage-live.md`.
//!
//! In the foreground this process becomes Relax. `--run PROGRAM` instead starts a session of its
//! own, `cargo glyph live --session DIR`, which boots Stage with every path it writes under DIR,
//! runs PROGRAM against it, and stops it; this process then ends the session's terminal daemon
//! and removes DIR, however the session went. `--hidden` puts the session in a virtual KWin.
//!
//! `--export REV` runs a commit instead of the working tree. The export has one path per work
//! directory, so Relax's cache stays warm, and is written holding the repository's GPU lock: a
//! Stage running from it would take the new files as live edits, and the lock says none is.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use clap::Args;
use serde::{Deserialize, Serialize};

use crate::paths::{root, self_exe};
use crate::relax::relax_bin;

/// How long Stage has to leave when asked, before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(30);

#[derive(Args, Debug)]
pub(crate) struct LiveArgs {
    /// Run an export of commit REV (made in WORK/src) instead of the working tree.
    #[arg(long, value_name = "REV")]
    export: Option<String>,
    /// Where the export and Relax's cache live (default: ~/.cache/glyph-stage-relax, or under
    /// $XDG_CACHE_HOME).
    #[arg(long, value_name = "DIR")]
    work: Option<PathBuf>,
    /// The terminal group Stage starts in (default: live-PID).
    #[arg(long, value_name = "NAME")]
    ns: Option<String>,
    /// Share the default `stage.json` and `live/` directory. Without it a Stage in any group but
    /// `default` gets its own (`--stage-isolated`).
    #[arg(long)]
    shared_config: bool,
    /// Turn on Relax's inspect endpoint (`relax inspect <pid> ...`).
    #[arg(long)]
    inspect: bool,
    /// Run PROGRAM against a private live Stage, holding the repository's GPU lock, and exit as it
    /// does. It gets STAGE_SOCKET, STAGE_PID, STAGE_NS, STAGE_SRC (the tree that runs), STAGE_DIR
    /// (private, removed afterwards), STAGE_LOG, STAGE_RELAX, STAGECTL, and RELAX_LIVE_LOG
    /// (Relax's verdicts, one JSON line per edit).
    #[arg(long, value_name = "PROGRAM", conflicts_with = "check")]
    run: Option<PathBuf>,
    /// With --run, on Linux: on a virtual display (KWin's), not in a window.
    #[arg(long, requires = "run")]
    hidden: bool,
    /// With --run: end the session after this many seconds.
    #[arg(long, value_name = "SECS", default_value_t = 600, requires = "run")]
    timeout: u64,
    /// Only check the types (`relax check`): the one compiler that sees `cfg(relax)` code.
    #[arg(long)]
    check: bool,
    /// The inside of a --run session.
    #[arg(long, value_name = "DIR", hide = true, exclusive = true)]
    session: Option<PathBuf>,
    /// Arguments for Stage, or for --run's PROGRAM.
    #[arg(last = true)]
    args: Vec<OsString>,
}

/// What `--run` tells the session it starts, in `plan.json` in the session's directory.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Plan {
    relax: PathBuf,
    src: PathBuf,
    cache: PathBuf,
    ns: String,
    stagectl: PathBuf,
    program: PathBuf,
    args: Vec<OsString>,
    inspect: bool,
}

fn failed(what: &str, path: &Path) -> impl FnOnce(std::io::Error) -> String {
    let what = format!("cannot {what} {}", path.display());
    move |e| format!("{what}: {e}")
}

/// Runs `cmd`; an error names the program.
fn succeeds(cmd: &mut Command) -> Result<(), String> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    match cmd.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("{name} failed ({status})")),
        Err(e) => Err(format!("cannot run {name}: {e}")),
    }
}

/// `git args` in `repo`, its answer trimmed.
fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git").arg("-C").arg(repo).args(args).output();
    let out = out.map_err(|e| format!("cannot run git: {e}"))?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git {}: {}", args.join(" "), why.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Makes `work/src` exactly the files of `repo`'s commit `rev`, rewriting only those that
/// differ. git does it, with an index of the export's own beside it.
fn export(repo: &Path, rev: &str, work: &Path) -> Result<PathBuf, String> {
    let rev = git(
        repo,
        &["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
    )?;
    let git_dir = git(repo, &["rev-parse", "--absolute-git-dir"])?;
    let src = work.join("src");
    fs::create_dir_all(&src).map_err(failed("create", &src))?;
    let in_export = |args: &[&str]| {
        succeeds(
            Command::new("git")
                .env("GIT_DIR", &git_dir)
                .env("GIT_WORK_TREE", &src)
                .env("GIT_INDEX_FILE", work.join("src.index"))
                .current_dir(&src)
                .args(args),
        )
    };
    in_export(&["read-tree", "--reset", "-u", &rev])?;
    // What a session left there. Only in `src`: it is the working tree and the directory.
    in_export(&["clean", "-ffdxq"])?;
    eprintln!("live: source is an export of {rev} at {}", src.display());
    Ok(src)
}

/// `relax run` of Stage from `src`, up to Stage's own arguments.
fn relax_stage(relax: &Path, src: &Path, cache: &Path, inspect: bool, ns: &str) -> Command {
    let mut cmd = Command::new(relax);
    cmd.current_dir(src).env("RELAX_CACHE_DIR", cache).args([
        "run",
        "--allow-c",
        "glyph-host",
        "--",
        "--stage-ns",
        ns,
    ]);
    if inspect {
        cmd.env("MAKEPAD_REMOTE", "1");
    }
    cmd
}

/// Where a foreground session's Relax verdicts go: private to this user, and to this process,
/// so concurrent Stages do not share one.
fn verdict_log(ns: &str) -> Result<PathBuf, String> {
    let uid = local_sock::current_euid();
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|dir| !dir.is_empty())
        .map_or_else(
            || PathBuf::from(format!("/tmp/glyph-stage-uid-{uid}")),
            |dir| PathBuf::from(dir).join("glyph-stage"),
        );
    local_sock::ensure_private_dir(&dir, "verdict log directory")?;
    let safe = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    let ns = ns.replace(|c: char| !safe(c), "_");
    Ok(dir.join(format!("relax-live-{ns}-{}.jsonl", std::process::id())))
}

/// Stage's arguments in the foreground, after its group.
fn foreground_args(args: &LiveArgs, ns: &str) -> Vec<OsString> {
    let isolated = OsString::from("--stage-isolated");
    let adds = ns != "default" && !args.shared_config && !args.args.contains(&isolated);
    let isolated = adds.then_some(isolated);
    isolated.into_iter().chain(args.args.clone()).collect()
}

fn live(args: &LiveArgs) -> Result<ExitCode, String> {
    if let Some(dir) = &args.session {
        return session(dir);
    }
    let relax = relax_bin()?;
    let work = match &args.work {
        // git runs in it, and is given paths under it.
        Some(work) => crate::payload::absolutize(work),
        None => std::env::var_os("XDG_CACHE_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".cache")))
            .ok_or("no HOME for the cache: name a directory with --work")?
            .join("glyph-stage-relax"),
    };
    let cache = work.join("rcache");
    fs::create_dir_all(&cache).map_err(failed("create", &cache))?;
    let cache = fs::canonicalize(&cache).map_err(failed("find", &cache))?;
    if args.hidden && !cfg!(target_os = "linux") {
        return Err("--hidden needs Linux: its display is a virtual KWin".to_owned());
    }
    let program = args.run.as_deref().map(runnable).transpose()?;
    if program.is_some() && !crate::plugin_watch::on_path("g3d") {
        return Err("--run needs g3d on PATH, to stop the session's terminals".to_owned());
    }
    let stagectl = program.as_ref().map(|_| build_stagectl()).transpose()?;

    // Held until this process, and what it becomes or starts, is gone.
    let _lock = match args.export.is_some() || program.is_some() {
        true => Some(crate::gpu_run::hold("a live Stage")?),
        false => None,
    };
    let src = match &args.export {
        Some(rev) => export(&root(), rev, &work)?,
        None => root(),
    };
    let ns = args.ns.clone();
    let ns = ns.unwrap_or_else(|| format!("live-{}", std::process::id()));

    if let (Some(program), Some(stagectl)) = (program, stagectl) {
        let inspect = args.inspect;
        let plan = Plan {
            relax,
            src,
            cache,
            ns,
            stagectl,
            program,
            args: args.args.clone(),
            inspect,
        };
        return run(&plan, args.hidden, Duration::from_secs(args.timeout));
    }
    let mut cmd = if args.check {
        let mut cmd = Command::new(&relax);
        cmd.current_dir(&src).env("RELAX_CACHE_DIR", &cache).args([
            "check",
            "--allow-c",
            "glyph-host",
        ]);
        cmd
    } else {
        let mut cmd = relax_stage(&relax, &src, &cache, args.inspect, &ns);
        cmd.args(foreground_args(args, &ns));
        // A Stage's terminals name that Stage's socket, which is not this one's.
        cmd.env_remove("GLYPH_STAGE_SOCKET");
        if std::env::var_os("RELAX_LIVE_LOG").is_none_or(|log| log.is_empty()) {
            cmd.env("RELAX_LIVE_LOG", verdict_log(&ns)?);
        }
        cmd
    };
    Err(format!("cannot run {}: {}", relax.display(), cmd.exec()))
}

/// `--run`'s program, absolute, once it is one that can run here.
fn runnable(program: &Path) -> Result<PathBuf, String> {
    let program = fs::canonicalize(program).map_err(failed("find", program))?;
    let runs = |m: fs::Metadata| m.is_file() && m.permissions().mode() & 0o111 != 0;
    if fs::metadata(&program).is_ok_and(runs) {
        Ok(program)
    } else {
        Err(format!("{} is not a program", program.display()))
    }
}

fn build_stagectl() -> Result<PathBuf, String> {
    let mut build = Command::new("cargo");
    build
        .current_dir(root())
        .env_remove("CARGO_TARGET_DIR")
        .args(["build", "-p", "glyph-port", "--bin", "stagectl"]);
    succeeds(&mut build)?;
    Ok(root().join("target/debug/stagectl"))
}

/// The process group a signal to this process is passed on to; 0 for none.
static SESSION: AtomicI32 = AtomicI32::new(0);

extern "C" fn pass_on(_: libc::c_int) {
    let group = SESSION.load(Ordering::Relaxed);
    if group > 0 {
        // SAFETY: kill is async-signal-safe, and `group` is led by a child not yet waited for.
        unsafe { libc::kill(-group, libc::SIGTERM) };
    }
}

/// From here on this process outlives an interrupt or termination, to clean up after the
/// processes that share it. Programs started from here get the default action back.
fn outlive_signals() {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: `pass_on` only loads an atomic and calls kill.
        unsafe { libc::signal(signal, pass_on as *const () as libc::sighandler_t) };
    }
}

/// Runs `plan` in a session of its own, and leaves nothing of it behind.
fn run(plan: &Plan, hidden: bool, limit: Duration) -> Result<ExitCode, String> {
    // Short: it holds sockets, whose paths have a small limit.
    let dir = PathBuf::from(format!("/tmp/glyph-live-{}", std::process::id()));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(failed("create", &dir))?;
    let done = run_in(&dir, plan, hidden, limit);
    session_gone(&dir);
    stop_terminals(&dir.join("termd"), &plan.ns);
    fs::remove_dir_all(&dir).map_err(failed("remove", &dir))?;
    done
}

/// Waits until the session in `dir` is over. With `--hidden` it isn't our child: a signal ends
/// `dbus-run-session` at once, while the session still stops Stage, which writes to `dir`.
fn session_gone(dir: &Path) {
    // Its last act, after which its pid may be another process's.
    if dir.join("exit").exists() {
        return;
    }
    let pid = fs::read_to_string(dir.join("session.pid")).ok();
    let Some(pid) = pid.and_then(|pid| pid.parse::<libc::pid_t>().ok()) else {
        return;
    };
    let Ok(exit) = local_sock::ProcessExit::of(pid as u32) else {
        return;
    };
    std::thread::scope(|s| {
        let (told, hears) = mpsc::channel();
        s.spawn(move || {
            exit.wait();
            let _ = told.send(());
        });
        // It gives Stage one grace itself.
        if hears.recv_timeout(STOP_GRACE * 2).is_err() {
            eprintln!("live: the session did not end; killing it");
            // SAFETY: a plain syscall, on a process the thread has not seen exit.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    });
}

/// Stops the terminal daemon Stage started, which outlives Stage by design, and waits for its
/// exit: until then it writes to `dir`.
fn stop_terminals(dir: &Path, ns: &str) {
    let lock = fs::read_to_string(dir.join(format!("termd-{ns}.sock.lock")));
    let pid = lock.ok().and_then(|pid| pid.trim().parse().ok());
    let exit = pid.and_then(|pid| local_sock::ProcessExit::of(pid).ok());
    let mut stop = Command::new("g3d");
    let stop = stop.env("G3D_TERMD_DIR", dir).args(["--ns", ns, "stop"]);
    let stopped = stop.output().is_ok_and(|out| out.status.success());
    match exit {
        Some(exit) if stopped => exit.wait(),
        Some(_) => eprintln!(
            "live: could not stop the terminal daemon in {}",
            dir.display()
        ),
        None => {}
    }
}

fn run_in(dir: &Path, plan: &Plan, hidden: bool, limit: Duration) -> Result<ExitCode, String> {
    let file = dir.join("plan.json");
    let text = serde_json::to_vec(plan).map_err(|e| e.to_string())?;
    fs::write(&file, text).map_err(failed("write", &file))?;
    let me = self_exe();
    let mut cmd = if hidden {
        // KWin splits this as a command line.
        let inside = format!("'{}' live --session {}", me.display(), dir.display());
        let mut cmd = Command::new("dbus-run-session");
        cmd.args(["kwin_wayland", "--virtual", "--no-lockscreen"])
            .args(["--width", "1600", "--height", "1000", "--socket"])
            .arg(format!("glyph-live-{}", std::process::id()))
            .args(["--exit-with-session", &inside]);
        cmd
    } else {
        let mut cmd = Command::new(me);
        cmd.args(["live", "--session"]).arg(dir);
        cmd
    };
    outlive_signals();
    let name = cmd.get_program().to_string_lossy().into_owned();
    let mut child = cmd
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot run {name}: {e}"))?;
    let group = child.id() as libc::pid_t;
    SESSION.store(group, Ordering::Relaxed);
    let ended = end_within(&mut child, limit, -group);
    SESSION.store(0, Ordering::Relaxed);
    // The session's own word, since what KWin exits with is KWin's.
    let code = fs::read_to_string(dir.join("exit")).ok();
    match code.and_then(|code| code.parse::<u8>().ok()) {
        Some(code) if ended => Ok(ExitCode::from(code)),
        _ if ended => Err("the session ended before its program did".to_owned()),
        _ => Err(format!("the session took over {} s", limit.as_secs())),
    }
}

/// The inside of a session: boots Stage, runs the program, stops Stage, and leaves the
/// program's exit code in `dir/exit`.
fn session(dir: &Path) -> Result<ExitCode, String> {
    let pid = dir.join("session.pid");
    fs::write(&pid, std::process::id().to_string()).map_err(failed("write", &pid))?;
    let file = dir.join("plan.json");
    let text = fs::read(&file).map_err(failed("read", &file))?;
    let plan: Plan = serde_json::from_slice(&text).map_err(|e| e.to_string())?;
    // Stage and the program get them too, and end by them.
    outlive_signals();
    let code = run_plan(dir, &plan).unwrap_or_else(|e| {
        eprintln!("live: {e}");
        1
    });
    let exit = dir.join("exit");
    fs::write(&exit, code.to_string()).map_err(failed("write", &exit))?;
    Ok(ExitCode::from(code))
}

/// The variables Stage and the program share: the toolchain and Relax's git store stay the
/// person's, and everything Stage writes is under `dir`.
fn session_env(dir: &Path, plan: &Plan, home: &Path) -> Vec<(&'static str, OsString)> {
    // Also the program's, which may start a Stage again.
    let inspect = plan.inspect.then(|| ("MAKEPAD_REMOTE", "1".into()));
    let kept = |name: &'static str, default: &str| {
        let value = std::env::var_os(name).filter(|v| !v.is_empty());
        (name, value.unwrap_or_else(|| home.join(default).into()))
    };
    let own = |name: &'static str, path: &str| (name, dir.join(path).into());
    vec![
        kept("CARGO_HOME", ".cargo"),
        kept("RUSTUP_HOME", ".rustup"),
        kept("RELAX_HOME", ".relax"),
        own("HOME", "home"),
        own("XDG_STATE_HOME", "state"),
        own("XDG_CONFIG_HOME", "config"),
        own("XDG_CACHE_HOME", "cache"),
        own("G3D_TERMD_DIR", "termd"),
        own("RELAX_LIVE_LOG", "relax-live.jsonl"),
        own("STAGE_SOCKET", "c.sock"),
        own("STAGE_LOG", "stage.log"),
        ("STAGE_DIR", dir.into()),
        ("STAGE_NS", plan.ns.clone().into()),
        ("STAGE_SRC", plan.src.clone().into()),
        ("STAGE_RELAX", plan.relax.clone().into()),
        ("STAGECTL", plan.stagectl.clone().into()),
        ("RELAX_CACHE_DIR", plan.cache.clone().into()),
        ("GLYPH_NO_FLEET", "1".into()),
    ]
    .into_iter()
    .chain(inspect)
    .collect()
}

fn run_plan(dir: &Path, plan: &Plan) -> Result<u8, String> {
    for name in ["home", "state", "config", "cache", "termd"] {
        let path = dir.join(name);
        let made = fs::DirBuilder::new().mode(0o700).create(&path);
        made.map_err(failed("create", &path))?;
    }
    let home = std::env::var_os("HOME").ok_or("HOME is unset")?;
    let env = session_env(dir, plan, Path::new(&home));
    let (socket, log) = (dir.join("c.sock"), dir.join("stage.log"));
    let out = fs::File::create(&log).map_err(failed("create", &log))?;
    let err = out.try_clone().map_err(failed("open", &log))?;
    let start = Instant::now();
    let mut stage = relax_stage(&plan.relax, &plan.src, &plan.cache, plan.inspect, &plan.ns)
        .arg("--stage-socket")
        .arg(&socket)
        .args(["--stage-wayland", "none"])
        .envs(env.iter().cloned())
        .env_remove("GLYPH_STAGE_SOCKET")
        .stdout(out)
        .stderr(err)
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", plan.relax.display()))?;
    let ran = drive(&stage, plan, &env, &socket, &log, start);
    stop(&mut stage);
    ran
}

/// Waits for Stage to answer, then runs the program and returns its exit code.
fn drive(
    stage: &Child,
    plan: &Plan,
    env: &[(&'static str, OsString)],
    socket: &Path,
    log: &Path,
    start: Instant,
) -> Result<u8, String> {
    let up = local_sock::accepts_before_exit(socket, stage)
        .map_err(|e| format!("cannot wait for {}: {e}", socket.display()))?;
    let answers = || {
        let mut ping = Command::new(&plan.stagectl);
        let ping = ping.arg("--socket").arg(socket).arg("ping").output();
        ping.is_ok_and(|out| out.status.success())
    };
    if !up || !answers() {
        let text = fs::read_to_string(log).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        let end = lines[lines.len().saturating_sub(30)..].join("\n");
        return Err(format!("Stage did not come up; the end of its log:\n{end}"));
    }
    eprintln!(
        "live: Stage up in {:.1} s (pid {}, source {})",
        start.elapsed().as_secs_f64(),
        stage.id(),
        plan.src.display()
    );
    let status = Command::new(&plan.program)
        .args(&plan.args)
        .envs(env.iter().cloned())
        .env_remove("GLYPH_STAGE_SOCKET")
        .env("STAGE_PID", stage.id().to_string())
        .status()
        .map_err(|e| format!("cannot run {}: {e}", plan.program.display()))?;
    Ok(status
        .code()
        .and_then(|c| u8::try_from(c).ok())
        .unwrap_or(1))
}

/// Asks `child` to leave, and kills it when it has not within [`STOP_GRACE`].
fn stop(child: &mut Child) {
    let pid = child.id() as libc::pid_t;
    end_within(child, Duration::ZERO, pid);
}

/// Waits for `child`. Past `limit`, `target` (its pid, or its group's, negative) is told to end,
/// and killed when `child` is still there [`STOP_GRACE`] later. Whether it ended by itself.
fn end_within(child: &mut Child, limit: Duration, target: libc::pid_t) -> bool {
    std::thread::scope(|s| {
        let (told, hears) = mpsc::channel();
        s.spawn(move || {
            let _ = child.wait();
            let _ = told.send(());
        });
        for (patience, signal) in [(limit, libc::SIGTERM), (STOP_GRACE, libc::SIGKILL)] {
            if hears.recv_timeout(patience).is_ok() {
                return signal == libc::SIGTERM;
            }
            // SAFETY: still our child, or the group it leads: the thread has not said it was
            // reaped.
            unsafe { libc::kill(target, signal) };
        }
        false
    })
}

/// Entry point for `cargo glyph live`. Returns only when Stage did not take this process over.
pub(crate) fn run_live(args: &LiveArgs) -> ExitCode {
    live(args).unwrap_or_else(|e| {
        eprintln!("live: {e}");
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::payload::Scratch;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        live: LiveArgs,
    }

    fn parse(args: &[&str]) -> LiveArgs {
        let args = std::iter::once("live").chain(args.iter().copied());
        Cli::try_parse_from(args).unwrap().live
    }

    #[test]
    fn a_stage_outside_the_default_group_is_isolated_once() {
        let of = |args: &[&str], ns: &str| {
            let args = foreground_args(&parse(args), ns);
            args.into_iter()
                .map(|a| a.into_string().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(of(&[], "play"), ["--stage-isolated"]);
        assert_eq!(
            of(&["--", "--stage-app", "x"], "play"),
            ["--stage-isolated", "--stage-app", "x"]
        );
        assert_eq!(
            of(&["--", "--stage-isolated"], "play"),
            ["--stage-isolated"]
        );
        assert_eq!(of(&["--shared-config"], "play"), [""; 0]);
        assert_eq!(of(&[], "default"), [""; 0]);
    }

    /// The export follows the commit exactly and rewrites only what differs, whatever a session
    /// left in it, and nothing outside it is touched.
    #[test]
    fn an_export_is_the_commit_and_keeps_unchanged_files() {
        let dir = Scratch::new("live-export");
        let (repo, work) = (dir.0.join("repo"), dir.0.join("work"));
        fs::create_dir_all(repo.join("sub")).unwrap();
        let commit = |files: &[(&str, &str)]| {
            for (name, text) in files {
                fs::write(repo.join(name), text).unwrap();
            }
            git(&repo, &["add", "-A"]).unwrap();
            let who = ["-c", "user.name=t", "-c", "user.email=noreply@example.com"];
            git(&repo, &[&who[..], &["commit", "-qm", "x"]].concat()).unwrap();
        };
        git(&dir.0, &["init", "-q", "repo"]).unwrap();
        commit(&[
            ("same", "same"),
            ("sub/edit", "old"),
            ("gone", "gone"),
            (".gitignore", "junk"),
        ]);
        let src = export(&repo, "HEAD", &work).unwrap();
        let read = |name: &str| fs::read_to_string(src.join(name)).unwrap();
        assert_eq!(
            (read("sub/edit"), read("gone")),
            ("old".into(), "gone".into())
        );
        let inode = |name: &str| {
            use std::os::unix::fs::MetadataExt as _;
            let m = fs::metadata(src.join(name)).unwrap();
            (m.ino(), m.mtime(), m.mtime_nsec())
        };
        let before = inode("same");

        // A session's leavings: a kept patch, a new file, an ignored one.
        fs::write(src.join("sub/edit"), "patched by a session").unwrap();
        fs::write(src.join("stray"), "x").unwrap();
        fs::write(src.join("junk"), "x").unwrap();
        fs::remove_file(repo.join("gone")).unwrap();
        commit(&[("sub/edit", "new")]);
        fs::write(repo.join("junk"), "the person's").unwrap();
        fs::write(repo.join("unsaved"), "the person's").unwrap();

        export(&repo, "HEAD", &work).unwrap();
        assert_eq!(read("sub/edit"), "new");
        assert_eq!(inode("same"), before, "an unchanged file is not rewritten");
        for name in ["gone", "stray", "junk", "unsaved"] {
            assert!(!src.join(name).exists(), "{name}");
        }
        assert!(repo.join("junk").exists() && repo.join("unsaved").exists());
        assert_eq!(
            git(&repo, &["status", "--porcelain"]).unwrap(),
            "?? unsaved"
        );
        assert!(export(&repo, "no-such", &work).is_err());
    }

    /// A stand-in Relax serves the socket; the program sees it, and its exit code comes back.
    #[test]
    fn a_session_that_is_not_the_child_is_waited_for_until_it_is_over() {
        let dir = Scratch::new("live-gone");
        // It never got as far as saying who it is.
        session_gone(&dir.0);

        // `cat` runs until its stdin closes.
        let mut cat = Command::new("cat");
        let mut cat = cat.stdin(std::process::Stdio::piped()).spawn().unwrap();
        fs::write(dir.0.join("session.pid"), cat.id().to_string()).unwrap();
        std::thread::scope(|s| {
            let (told, hears) = mpsc::channel();
            let dir = &dir.0;
            s.spawn(move || {
                session_gone(dir);
                let _ = told.send(());
            });
            let early = hears.recv_timeout(Duration::from_millis(300));
            assert!(early.is_err(), "returned while the session ran");
            drop(cat.stdin.take());
            hears.recv_timeout(STOP_GRACE).unwrap();
        });

        // A session that left its exit code is over, whoever has its pid now.
        fs::write(dir.0.join("session.pid"), std::process::id().to_string()).unwrap();
        fs::write(dir.0.join("exit"), "0").unwrap();
        session_gone(&dir.0);
        cat.wait().unwrap();
    }

    #[test]
    fn a_session_runs_its_program_against_stage_and_stops_it() {
        let dir = PathBuf::from(format!("/tmp/glyph-live-test-{}", std::process::id()));
        fs::create_dir_all(dir.join("src")).unwrap();
        let put = |name: &str, text: &str| {
            let path = dir.join(name);
            fs::write(&path, text).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        // The test serves the socket itself; the stand-in says it runs, to its log and then to the
        // program, and lives until it is told to stop.
        let relax = put(
            "relax",
            "#!/bin/sh\ntrap 'exit 0' TERM\necho started \"$@\"\necho up >$STAGE_DIR/started\nwhile :; do sleep 1; done\n",
        );
        let plan = |program: &Path, relax: &Path| Plan {
            relax: relax.into(),
            src: dir.join("src"),
            cache: dir.join("rcache"),
            ns: "t".into(),
            stagectl: "/usr/bin/true".into(),
            program: program.into(),
            args: vec!["one".into(), "a b".into()],
            inspect: true,
        };
        let program = put("program", "#!/bin/sh\nread _ <$STAGE_DIR/started\nkill -0 $STAGE_PID && [ -S $STAGE_SOCKET ] && [ $HOME = $STAGE_DIR/home ] && [ $MAKEPAD_REMOTE = 1 ] && [ \"$2\" = 'a b' ] && exit 7\n");
        let made = |name: &str| {
            let d = dir.join(name);
            fs::create_dir(&d).unwrap();
            d
        };
        let up = made("up");
        succeeds(Command::new("mkfifo").arg(up.join("started"))).unwrap();
        let _server = std::os::unix::net::UnixListener::bind(up.join("c.sock")).unwrap();
        assert_eq!(run_plan(&up, &plan(&program, &relax)), Ok(7));
        let log = fs::read_to_string(up.join("stage.log")).unwrap();
        assert!(
            log.contains("run --allow-c glyph-host -- --stage-ns t --stage-socket"),
            "{log}"
        );

        let broken = put("broken", "#!/bin/sh\necho no such crate\nexit 3\n");
        let err = run_plan(&made("down"), &plan(&program, &broken)).unwrap_err();
        assert!(
            err.contains("did not come up") && err.contains("no such crate"),
            "{err}"
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
