//! The host half of live and compiled (`wall_core::run_mode`, 2026-11-27):
//! how this process was started, starting a switch, and taking over from the
//! wall it replaces.
//!
//! A switch runs `tools/wall-mode.sh <live|compiled|finish>` from the source
//! tree in a terminal of its own, in the `wall-host` termd namespace (never
//! the wall's own, where closing a terminal would end the wall). That terminal
//! then hosts the new wall, so its output is always one `g3d --ns wall-host
//! capture <id>` away, and `wall.mode` names the id. The new wall finds the
//! namespace's control socket held, asks the wall holding it to quit
//! (`app.quit`), and binds it once it is free (`GLYPH_WALL_TAKEOVER=1`): this
//! wall stays until the new one has booted, and stays for good if it never does.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use wall_core::run_mode::{ModeSwitch, RunMode, RunModeInfo};

/// The termd namespace a switched wall runs in (its terminal, not its terminals).
pub const HOST_NS: &str = "wall-host";

/// The script a switch runs, relative to a source tree.
pub const SWITCH_SCRIPT: &str = "tools/wall-mode.sh";

/// Set by `tools/wall-mode.sh` on the wall it starts: take the namespace over
/// from the wall holding it.
pub const TAKEOVER_ENV: &str = "GLYPH_WALL_TAKEOVER";

/// Set by `tools/wall-mode.sh`: the command that prints this wall's output.
pub const LOG_ENV: &str = "GLYPH_WALL_LOG";

/// How long a new wall keeps trying to ask the one it replaces to quit
/// (it cannot connect, or the write fails) before giving up and leaving.
pub const TAKEOVER_WAIT: Duration = Duration::from_secs(30);

/// How long a new wall waits for the one it replaces to leave once it has
/// asked it to quit (2026-12-04). A wall that has `app.quit` queued goes,
/// however long its loop takes to get there under load; giving up sooner
/// left the namespace with no wall at all when the old one went late.
pub const QUIT_WAIT: Duration = Duration::from_secs(600);

/// How this process was started, from its environment and where its binary is.
pub fn detect() -> RunModeInfo {
    let exe = std::env::current_exe().ok();
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let live = env("GLYPH_WALL_MODE").as_deref() == Some("live");
    let build_file = exe.as_deref().and_then(build_file_of);
    let build_text = build_file
        .as_deref()
        .and_then(|p| std::fs::read_to_string(p).ok());
    let (build, stamped_tree) = build_text.as_deref().map(parse_build).unwrap_or_default();
    let tree = if live {
        env("GLYPH_WALL_TREE")
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
    } else {
        stamped_tree
            .map(PathBuf::from)
            .or_else(|| exe.as_deref().and_then(tree_of_target_binary))
    };
    RunModeInfo {
        mode: if live {
            RunMode::Live
        } else {
            RunMode::Compiled
        },
        tree: tree
            .filter(|t| t.join(SWITCH_SCRIPT).is_file())
            .map(|t| t.to_string_lossy().into_owned()),
        build,
        // Named by tools/wall-mode.sh for the terminal it hosts this wall in. Not read
        // off `G3D_TERMD_ID`: a wall started from any shell in a terminal has that too,
        // and its output need not go there.
        log: env(LOG_ENV),
    }
}

/// The install's build stamp beside `exe`: `Contents/Resources/BUILD` in the
/// macOS app, `share/glyph3d-wall/BUILD` beside a Linux install's `bin`.
fn build_file_of(exe: &Path) -> Option<PathBuf> {
    let bin_dir = exe.parent()?;
    [
        bin_dir.join("../Resources/BUILD"),
        bin_dir.join("../share/glyph3d-wall/BUILD"),
    ]
    .into_iter()
    .find(|p| p.is_file())
}

/// A build stamp's first line, and its `tree <path>` line
/// (`tools/wall-install.sh` writes both).
pub fn parse_build(text: &str) -> (Option<String>, Option<String>) {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let stamp = lines.next().map(str::to_string);
    let tree = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("tree ").map(|t| t.trim().to_string()))
        .filter(|t| !t.is_empty());
    (stamp, tree)
}

/// The tree a `<tree>/target/<profile>/glyph3d-native` was built in.
fn tree_of_target_binary(exe: &Path) -> Option<PathBuf> {
    let target = exe.parent()?.parent()?;
    (target.file_name()? == "target").then(|| target.parent().map(Path::to_path_buf))?
}

/// The terminal ids a switch to `to` on namespace `ns` tries, in order: the
/// second while the first still hosts the wall being replaced (a restart into
/// the same mode).
pub fn host_terminal_ids(ns: &str, to: ModeSwitch) -> [String; 2] {
    let base = format!("wall-{ns}-{}", to.lands_in().as_str());
    [base.clone(), format!("{base}-2")]
}

/// The `g3d` CLI: `G3D_BIN`, else `~/.local/bin/g3d`, else `g3d` on `PATH`.
fn g3d_program() -> PathBuf {
    if let Some(p) = std::env::var_os("G3D_BIN").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    if let Some(home) = std::env::var_os("HOME") {
        let p = Path::new(&home).join(".local/bin/g3d");
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from("g3d")
}

/// Start a switch to `to` for namespace `ns`: `tools/wall-mode.sh` from
/// `tree` in a `wall-host` terminal. The terminal's id, or why it did not start.
pub fn start_switch(to: ModeSwitch, tree: &str, ns: &str) -> Result<String, String> {
    if tree.is_empty() {
        return Err(format!("no source tree to run {SWITCH_SCRIPT} from"));
    }
    let script = Path::new(tree).join(SWITCH_SCRIPT);
    if !script.is_file() {
        return Err(format!("{} is not there", script.display()));
    }
    let g3d = g3d_program();
    let mut last_err = String::new();
    for id in host_terminal_ids(ns, to) {
        let out = std::process::Command::new(&g3d)
            // termd keeps `G3D_TERMD_DIR` out of a terminal unless it is named: without
            // it a wall in a scratch directory would start its successor (and its
            // progress reports) in the default one (measured 2026-11-27).
            .args([
                "--ns", HOST_NS, "new", &id, "--cols", "120", "--rows", "36", "--cwd", tree,
            ])
            .args(["-e", "G3D_TERMD_DIR", "--"])
            .arg("/bin/bash")
            .arg(&script)
            .args([to.as_str(), "--ns", ns])
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| format!("{} could not run: {e}", g3d.display()))?;
        if out.status.success() {
            return Ok(id);
        }
        last_err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    }
    Err(format!("g3d could not start the switch: {last_err}"))
}

/// Whether this process was started to take over its namespace.
pub fn takeover_requested() -> bool {
    std::env::var(TAKEOVER_ENV).is_ok_and(|v| v == "1")
}

/// Take the namespace's control socket over from the wall holding it: ask it
/// to quit, then bind once it has gone. Asking is retried for
/// [`TAKEOVER_WAIT`]; once `app.quit` is written the old wall has it queued,
/// and this waits up to [`QUIT_WAIT`] for it to go, its reply or not
/// (2026-12-04: at load ~12 the old wall did not answer within the 5 s read
/// timeout, `Resource temporarily unavailable`, was taken for refusing, and
/// then left after the successor had given up). The socket asked is
/// remembered by its inode: if another wall binds the path first (two
/// switches at once), the one asked has gone and another has taken the
/// namespace over, and this gives up rather than wait out [`QUIT_WAIT`] on a
/// wall that is not leaving. Whichever successor binds first stays: neither
/// knows which switch was asked for last, and asking the winner to quit in
/// turn made the loser of the race the one that stayed.
pub fn take_over(
    target: &wall_control::Target,
    wake: std::sync::Arc<dyn Fn() + Send + Sync>,
) -> Result<wall_control::Server, String> {
    take_over_within(target, wake, TAKEOVER_WAIT, QUIT_WAIT)
}

/// A socket file's `(dev, inode)`: which wall's socket a path names.
type SocketId = (u64, u64);

fn take_over_within(
    target: &wall_control::Target,
    wake: std::sync::Arc<dyn Fn() + Send + Sync>,
    ask_wait: Duration,
    quit_wait: Duration,
) -> Result<wall_control::Server, String> {
    take_over_with_hooks(target, wake, ask_wait, quit_wait, || {}, |_| {})
}

fn take_over_with_hooks(
    target: &wall_control::Target,
    wake: std::sync::Arc<dyn Fn() + Send + Sync>,
    ask_wait: Duration,
    quit_wait: Duration,
    mut on_after_quit_written: impl FnMut(),
    mut on_before_bind: impl FnMut(bool),
) -> Result<wall_control::Server, String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    // The socket file's identity, to tell the wall asked from one bound after it.
    let socket_id = |path: &std::path::Path| {
        std::fs::symlink_metadata(path)
            .ok()
            .filter(|m| m.file_type().is_socket())
            .map(|m| (m.dev(), m.ino()))
    };
    let started = Instant::now();
    // Held open until the old wall has gone: its reply, if it comes, lands here.
    let mut asked: Option<(wall_control::Client, Instant, Option<SocketId>)> = None;
    let mut last_try: Option<Instant> = None;
    let mut last_note = started;
    loop {
        if asked.is_none() && last_try.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            last_try = Some(Instant::now());
            // Read before and right after connecting (before writing `app.quit`): a socket that
            // changed during `connect` is not known to be the one asked, while reading after
            // `app.quit` would race an old wall that unlinks its socket immediately.
            let before = target.resolve_socket().ok().and_then(|p| socket_id(&p));
            match wall_control::Client::connect(target) {
                Ok(mut client) => {
                    let after = socket_id(client.socket_path());
                    let id = before.filter(|_| after == before);
                    let _ = client.set_timeout(Some(Duration::from_secs(5)));
                    match client.request("app.quit") {
                        Ok(()) => {
                            on_after_quit_written();
                            log::warn!(
                                "asked the wall being replaced to quit; waiting for it to leave"
                            );
                            asked = Some((client, Instant::now(), id));
                            last_note = Instant::now();
                        }
                        Err(e) => log::warn!(
                            "could not ask the wall being replaced to quit (trying again): {e}"
                        ),
                    }
                }
                Err(e) => log::warn!("could not reach the wall being replaced (trying again): {e}"),
            }
        }
        on_before_bind(asked.is_some());
        match wall_control::Server::bind(target, wake.clone()) {
            Ok(server) => return Ok(server),
            Err(wall_control::Error::AlreadyRunning { path, .. }) => {
                if let Some((_, _, id)) = &asked {
                    let now_id = socket_id(&path);
                    if id.is_some() && now_id.is_some() && now_id != *id {
                        return Err(format!(
                            "the wall asked to quit has gone, and another wall took {} over first; it stays",
                            path.display()
                        ));
                    }
                }
                match &asked {
                    None if started.elapsed() >= ask_wait => {
                        return Err(format!(
                            "could not ask the wall holding {} to quit within {} s",
                            path.display(),
                            ask_wait.as_secs()
                        ));
                    }
                    Some((_, at, _)) if at.elapsed() >= quit_wait => {
                        return Err(format!(
                            "the wall holding {} was asked to quit and did not leave within {} s",
                            path.display(),
                            quit_wait.as_secs()
                        ));
                    }
                    Some((_, at, _)) if last_note.elapsed() >= Duration::from_secs(10) => {
                        last_note = Instant::now();
                        log::warn!(
                            "the wall being replaced has app.quit and is still leaving ({} s)",
                            at.elapsed().as_secs()
                        );
                    }
                    _ => {}
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            // Anything else (the namespace lock not opening, say) may pass, and once
            // app.quit is written giving up leaves the namespace with no wall: keep
            // trying until the same deadlines.
            Err(e) => {
                // Nothing will change these, so once no wall is left to wait for (none
                // asked yet, or the one asked has gone), say so now rather than in 600 s.
                let permanent = match &e {
                    wall_control::Error::NotASocket(_) | wall_control::Error::InvalidTarget(_) => {
                        true
                    }
                    wall_control::Error::Lock { source, .. } => {
                        source.kind() == std::io::ErrorKind::PermissionDenied
                    }
                    _ => false,
                };
                let asked_gone = asked.as_ref().is_some_and(|(_, _, id)| {
                    id.is_some() && target.resolve_socket().ok().and_then(|p| socket_id(&p)) != *id
                });
                if permanent && (asked.is_none() || asked_gone) {
                    return Err(format!("could not take the namespace over: {e}"));
                }
                match &asked {
                    None if started.elapsed() >= ask_wait => {
                        return Err(format!("could not take the namespace over: {e}"));
                    }
                    Some((_, at, _)) if at.elapsed() >= quit_wait => {
                        return Err(format!(
                            "the wall being replaced was asked to quit, and this one could not bind within {} s: {e}",
                            quit_wait.as_secs()
                        ));
                    }
                    _ if last_note.elapsed() >= Duration::from_secs(10) => {
                        last_note = Instant::now();
                        log::warn!("could not bind the control socket yet (trying again): {e}");
                    }
                    _ => {}
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wall that has `app.quit` queued but answers late (a loaded machine)
    /// is waited for past the time allowed to ask it, never given up on.
    #[test]
    fn a_takeover_waits_for_a_wall_that_answers_its_quit_late() {
        use std::os::unix::fs::PermissionsExt;
        let dir = PathBuf::from(format!("/tmp/g3d-tko-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let target = wall_control::Target::socket(dir.join("wall-tko.sock"));
        let wake: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(|| {});
        let old = wall_control::Server::bind(&target, wake.clone()).unwrap();
        let (bound_tx, bound_rx) = std::sync::mpsc::channel();
        let slow = std::thread::spawn(move || {
            bound_tx.send(()).unwrap();
            // Busy: nothing read for longer than the successor may spend asking.
            std::thread::sleep(Duration::from_millis(2500));
            let asked = old
                .recv_timeout(Duration::from_secs(5))
                .map(|r| r.line().to_string());
            drop(old);
            asked
        });
        bound_rx.recv().unwrap();
        let took = take_over_within(
            &target,
            wake,
            Duration::from_secs(1),
            Duration::from_secs(20),
        );
        let asked = slow.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(asked.as_deref(), Ok("app.quit"));
        assert!(took.is_ok(), "{:?}", took.err());
    }

    /// Two switches at once: the wall asked quits and another successor binds
    /// before this one can. This one gives up at once, leaving the other wall
    /// be, instead of waiting out the quit allowance for a wall already gone.
    #[test]
    fn a_takeover_gives_up_when_another_wall_binds_after_the_one_it_asked() {
        use std::os::unix::fs::PermissionsExt;
        let dir = PathBuf::from(format!("/tmp/g3d-tkb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("wall-tkb.sock");
        let target = wall_control::Target::socket(&path);
        let wake: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(|| {});
        let old = wall_control::Server::bind(&target, wake.clone()).unwrap();
        let other_wake = wake.clone();
        let (path2, dir2) = (path.clone(), dir.clone());
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let racer = std::thread::spawn(move || {
            let first = old
                .recv_timeout(Duration::from_secs(5))
                .map(|r| r.line().to_string());
            // The other successor: bound aside, then moved over the path in one
            // step, so this one never sees the path free in between.
            let aside = dir2.join("wall-tkb-aside.sock");
            let other =
                wall_control::Server::bind(&wall_control::Target::socket(&aside), other_wake)
                    .unwrap();
            std::fs::rename(&aside, &path2).unwrap();
            drop(old);
            let _ = done_rx.recv_timeout(Duration::from_secs(10));
            let second = other.try_recv().map(|r| r.line().to_string());
            (first, second)
        });
        let took = take_over_within(
            &target,
            wake,
            Duration::from_secs(1),
            Duration::from_secs(3),
        );
        let _ = done_tx.send(());
        let (first, second) = racer.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(first.as_deref(), Ok("app.quit"));
        assert_eq!(second, None, "the wall that bound first was asked to quit");
        let err = took
            .err()
            .expect("took the namespace from the wall that bound first");
        assert!(err.contains("took") && err.contains("over first"), "{err}");
    }

    /// A bind that fails for another reason after app.quit (here the namespace
    /// lock briefly unopenable) is tried again, never given up on at once: the
    /// wall asked is leaving, and giving up would leave the namespace no wall.
    #[test]
    fn a_takeover_keeps_trying_through_a_bind_error_after_asking() {
        use std::os::unix::fs::PermissionsExt;
        let dir = PathBuf::from(format!("/tmp/g3d-tke-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("wall-tke.sock");
        let lock = dir.join("wall-tke.sock.lock");
        let target = wall_control::Target::socket(&path);
        let wake: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(|| {});
        let old = wall_control::Server::bind(&target, wake.clone()).unwrap();
        // The lock path unusable from before the ask (a symlink to itself; the old
        // wall keeps its lock on the file it opened), so every bind after it fails.
        std::fs::remove_file(&lock).unwrap();
        std::os::unix::fs::symlink(&lock, &lock).unwrap();
        let leaving = std::thread::spawn(move || {
            let asked = old
                .recv_timeout(Duration::from_secs(5))
                .map(|r| r.line().to_string());
            drop(old);
            std::thread::sleep(Duration::from_millis(600));
            std::fs::remove_file(&lock).unwrap();
            asked
        });
        let took = take_over_within(
            &target,
            wake,
            Duration::from_secs(1),
            Duration::from_secs(10),
        );
        let asked = leaving.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(asked.as_deref(), Ok("app.quit"));
        assert!(took.is_ok(), "{:?}", took.err());
    }

    /// A bind error nothing will change (here a plain file where the socket
    /// goes) ends the takeover once the wall asked has gone, not at QUIT_WAIT.
    #[test]
    fn a_takeover_gives_up_at_once_on_a_lasting_bind_error_once_the_old_wall_left() {
        use std::os::unix::fs::PermissionsExt;
        let dir = PathBuf::from(format!("/tmp/g3d-tkp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("wall-tkp.sock");
        let target = wall_control::Target::socket(&path);
        let wake: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(|| {});
        let old = wall_control::Server::bind(&target, wake.clone()).unwrap();
        let path2 = path.clone();
        let (replaced_tx, replaced_rx) = std::sync::mpsc::channel::<()>();
        let leaving = std::thread::spawn(move || {
            let asked = old
                .recv_timeout(Duration::from_secs(5))
                .map(|r| r.line().to_string());
            drop(old);
            std::fs::write(&path2, b"not a socket").unwrap();
            let _ = replaced_tx.send(());
            asked
        });
        let started = Instant::now();
        let mut waited_for_replace = false;
        let took = take_over_with_hooks(
            &target,
            wake,
            Duration::from_secs(1),
            Duration::from_secs(10),
            || {},
            |is_asked| {
                // Synchronize with `leaving` so `Server::bind` runs strictly after `drop(old)` and
                // `fs::write(&path2, b"not a socket")`, preventing a race where `Server::bind`
                // re-binds the socket path and causes `fs::write` to fail with ENXIO.
                if is_asked && !waited_for_replace {
                    waited_for_replace = true;
                    replaced_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("old wall dropped and replaced socket with plain file");
                }
            },
        );
        let took_for = started.elapsed();
        let asked = leaving.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(asked.as_deref(), Ok("app.quit"));
        let err = took.err().expect("took the namespace over a plain file");
        assert!(err.contains("non-socket"), "{err}");
        assert!(
            took_for < Duration::from_secs(5),
            "gave up after {took_for:?}"
        );
    }

    /// Deterministic regression test: if the old wall reacts immediately to `app.quit`, drops its
    /// socket, and a non-socket file appears before the successor checks the path after writing
    /// `app.quit`, the successor must still know which socket it asked (captured before writing
    /// `app.quit`) and give up at once instead of waiting out `quit_wait`.
    #[test]
    fn a_takeover_gives_up_at_once_even_if_old_wall_unlinks_right_after_quit_write() {
        use std::os::unix::fs::PermissionsExt;
        let dir = PathBuf::from(format!("/tmp/g3d-tkq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("wall-tkq.sock");
        let target = wall_control::Target::socket(&path);
        let wake: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(|| {});
        let old = wall_control::Server::bind(&target, wake.clone()).unwrap();
        let path2 = path.clone();
        let (replaced_tx, replaced_rx) = std::sync::mpsc::channel::<()>();
        let leaving = std::thread::spawn(move || {
            let asked = old
                .recv_timeout(Duration::from_secs(5))
                .map(|r| r.line().to_string());
            drop(old);
            std::fs::write(&path2, b"not a socket").unwrap();
            let _ = replaced_tx.send(());
            asked
        });
        let started = Instant::now();
        let took = take_over_with_hooks(
            &target,
            wake,
            Duration::from_secs(1),
            Duration::from_secs(2),
            || {
                // Force the old wall to finish unlinking + plain-file replacement right after
                // `client.request("app.quit")` succeeds.
                replaced_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("old wall dropped and replaced socket with plain file");
            },
            |_| {},
        );
        let took_for = started.elapsed();
        let asked = leaving.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(asked.as_deref(), Ok("app.quit"));
        let err = took.err().expect("must fail over a plain file");
        assert!(
            err.contains("non-socket") && !err.contains("could not bind within"),
            "must give up immediately on permanent non-socket error, not wait out quit_wait: {err}"
        );
        assert!(
            took_for < Duration::from_secs(1),
            "gave up after {took_for:?}, expected immediate exit"
        );
    }

    #[test]
    fn a_build_stamp_names_the_build_and_the_tree_it_came_from() {
        assert_eq!(
            parse_build("e9c7f55 wall-live 2026-11-27 15:33\ntree /src/glyph3d-rs/.claude/worktrees/wall-live\n"),
            (
                Some("e9c7f55 wall-live 2026-11-27 15:33".to_string()),
                Some("/src/glyph3d-rs/.claude/worktrees/wall-live".to_string())
            )
        );
        // A stamp from before the tree line: the build, no tree.
        assert_eq!(
            parse_build("e9c7f55 main 2026-11-27 15:33\n"),
            (Some("e9c7f55 main 2026-11-27 15:33".to_string()), None)
        );
        assert_eq!(parse_build(""), (None, None));
    }

    #[test]
    fn a_target_binary_knows_its_tree() {
        assert_eq!(
            tree_of_target_binary(Path::new("/src/wall-live/target/release/glyph3d-native")),
            Some(PathBuf::from("/src/wall-live"))
        );
        assert_eq!(
            tree_of_target_binary(Path::new(
                "/Applications/W.app/Contents/MacOS/glyph3d-native"
            )),
            None
        );
    }

    #[test]
    fn a_switch_is_hosted_by_a_terminal_named_for_what_it_lands_in() {
        assert_eq!(
            host_terminal_ids("rs-wall", ModeSwitch::Live),
            ["wall-rs-wall-live", "wall-rs-wall-live-2"]
        );
        assert_eq!(
            host_terminal_ids("rs-wall", ModeSwitch::Finish)[0],
            "wall-rs-wall-compiled"
        );
        let err = start_switch(ModeSwitch::Live, "/nonexistent-tree", "rs-wall").unwrap_err();
        assert!(err.contains("tools/wall-mode.sh is not there"), "{err}");
    }
}
