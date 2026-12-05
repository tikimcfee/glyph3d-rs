//! The host half of publishing the wall's focus (`wall_core::focus_publish`,
//! `wall.focus.publish`, 2026-11-28): running `agent focus --client wall ...`
//! off the window thread.
//!
//! The window thread says what it wants published on every pump
//! ([`FocusPublisher::update`]): a channel send when that changed, and nothing
//! when it did not. A worker thread waits for [`COALESCE`] of quiet before it
//! runs the newest want, so a lasso sweeping focus across terminals, or an
//! alt-tab, publishes once. A run is bounded by [`RUN_TIMEOUT`].
//!
//! Failures are said once: the first failure after a success (or the start)
//! posts one notice, and later ones stay quiet until one succeeds. An `agent`
//! that rejects the flags (one built before `agent focus --client`) is
//! *unsupported*: the worker stops running anything until publishing is turned
//! off and on again. When the wall quits with a focus published, it publishes
//! `--clear` ([`FocusPublisher::shutdown`]).

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use wall_core::focus_publish::{focus_argv, FocusTarget};
use wall_core::wall::Wall;

/// How long focus must stay put before it is published.
pub const COALESCE: Duration = Duration::from_millis(150);

/// The longest one `agent focus` may run.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(5);

/// How the last run went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    /// It failed: the first line it printed, or how it ended.
    Failed(String),
    /// The installed `agent` does not know these flags.
    Unsupported(String),
}

impl Outcome {
    /// `ok`, `failed` or `unsupported`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Failed(_) => "failed",
            Self::Unsupported(_) => "unsupported",
        }
    }
}

#[derive(Default)]
struct Shared {
    /// The last arguments run, and how and when that went.
    last: Option<(Vec<String>, Outcome, SystemTime)>,
    /// Bumped on every run, for the window thread to notice.
    gen: u64,
    unsupported: bool,
    failing: bool,
    notice: Option<String>,
}

enum Msg {
    Want(Vec<String>),
    /// Publishing was turned on again: try an unsupported `agent` once more.
    Retry,
}

/// Publishes the wall's focus from a worker thread.
pub struct FocusPublisher {
    program: PathBuf,
    ns: String,
    tx: Sender<Msg>,
    shared: Arc<Mutex<Shared>>,
    /// The last arguments handed to the worker.
    wanted: Option<Vec<String>>,
    /// The wall's `focus_epoch` last seen: a change means the setting was set again.
    seen_epoch: u64,
    seen_gen: u64,
}

fn is_clear(argv: &[String]) -> bool {
    argv.last().is_some_and(|a| a == "--clear")
}

/// Whether `stderr` says the `agent` does not know a flag or the command
/// (clap: `unexpected argument`; cobra: `unknown flag`, `unknown command`).
pub fn rejects_flags(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    [
        "unexpected argument",
        "unknown flag",
        "unknown command",
        "unrecognized",
        "unknown shorthand flag",
    ]
    .iter()
    .any(|p| s.contains(p))
}

/// Run `program argv` within `timeout`: how it went.
pub fn run_agent(program: &PathBuf, argv: &[String], timeout: Duration) -> Outcome {
    let child = Command::new(program)
        .args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return Outcome::Failed(format!("{} could not run: {e}", program.display())),
    };
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Outcome::Failed(format!("timed out after {} ms", timeout.as_millis()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Outcome::Failed(e.to_string()),
        }
    };
    if status.success() {
        return Outcome::Ok;
    }
    let mut err = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        let _ = std::io::Read::read_to_string(&mut pipe, &mut err);
    }
    let first = err
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string();
    let said = if first.is_empty() {
        format!("exited with {status}")
    } else {
        first
    };
    if rejects_flags(&err) {
        Outcome::Unsupported(said)
    } else {
        Outcome::Failed(said)
    }
}

impl FocusPublisher {
    /// Start the worker: it runs `program` for namespace `ns` and calls `wake`
    /// when a run finished, so the window thread reads the outcome.
    pub fn start(program: PathBuf, ns: String, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (tx, rx) = mpsc::channel::<Msg>();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let shared_bg = Arc::clone(&shared);
        let program_bg = program.clone();
        let spawned = std::thread::Builder::new()
            .name("wall-focus-publish".to_string())
            .spawn(move || {
                let mut sent: Option<Vec<String>> = None;
                while let Ok(first) = rx.recv() {
                    let mut want = None;
                    let mut msg = Some(first);
                    // Take the newest want once COALESCE has passed with none newer.
                    loop {
                        match msg.take() {
                            Some(Msg::Want(w)) => want = Some(w),
                            Some(Msg::Retry) => {
                                let mut sh = shared_bg.lock().expect("focus publish state poisoned");
                                sh.unsupported = false;
                                sh.failing = false;
                                sent = None;
                            }
                            None => {}
                        }
                        match rx.recv_timeout(COALESCE) {
                            Ok(m) => msg = Some(m),
                            Err(RecvTimeoutError::Timeout) => break,
                            Err(RecvTimeoutError::Disconnected) => return,
                        }
                    }
                    let Some(want) = want else { continue };
                    if sent.as_ref() == Some(&want)
                        || shared_bg.lock().expect("focus publish state poisoned").unsupported
                    {
                        continue;
                    }
                    let outcome = run_agent(&program_bg, &want, RUN_TIMEOUT);
                    {
                        let mut sh = shared_bg.lock().expect("focus publish state poisoned");
                        match &outcome {
                            Outcome::Ok => {
                                sh.failing = false;
                                sent = Some(want.clone());
                            }
                            Outcome::Unsupported(why) => {
                                sh.unsupported = true;
                                sh.notice = Some(format!(
                                    "focus publishing is off for now: this agent CLI does not know `agent focus --client` ({why}); turn it on again once agent is updated"
                                ));
                            }
                            Outcome::Failed(why) => {
                                if !sh.failing {
                                    sh.notice = Some(format!("focus publishing failed: {why} (said once; wall.focus.publish shows the latest)"));
                                }
                                sh.failing = true;
                            }
                        }
                        sh.last = Some((want, outcome, SystemTime::now()));
                        sh.gen += 1;
                    }
                    wake();
                }
            });
        if let Err(e) = spawned {
            log::warn!("could not start the focus publisher: {e}");
        }
        Self {
            program,
            ns,
            tx,
            shared,
            wanted: None,
            seen_epoch: 0,
            seen_gen: 0,
        }
    }

    /// Say what is focused now: hands the worker a new want when it changed,
    /// posts a failure's one notice, and refreshes `wall.focus.publish`'s report.
    /// Never blocks on the worker.
    pub fn update(&mut self, wall: &mut Wall) -> bool {
        let on = wall.config().focus_publish;
        // Set again (on, off and on, another bot), however fast: try an `agent` that
        // refused once more, and publish what is focused afresh.
        if wall.focus_epoch() != self.seen_epoch {
            self.seen_epoch = wall.focus_epoch();
            if on {
                let _ = self.tx.send(Msg::Retry);
                self.wanted = None;
            }
        }
        let want = if on {
            Some(focus_argv(
                &wall.focus_target(),
                &self.ns,
                &wall.config().focus_for_bot,
            ))
        } else if self.wanted.as_deref().is_some_and(|w| !is_clear(w)) {
            // Turned off with a focus out there: take it back.
            Some(focus_argv(&FocusTarget::Nothing, &self.ns, ""))
        } else {
            None
        };
        if let Some(want) = want {
            if self.wanted.as_ref() != Some(&want) {
                let _ = self.tx.send(Msg::Want(want.clone()));
                self.wanted = Some(want);
            }
        }
        let (notice, report) = {
            let mut sh = self.shared.lock().expect("focus publish state poisoned");
            let notice = sh.notice.take();
            let report = (sh.gen != self.seen_gen).then(|| {
                self.seen_gen = sh.gen;
                sh.last
                    .as_ref()
                    .map(|(argv, outcome, _)| describe(argv, outcome))
            });
            (notice, report)
        };
        let changed = notice.is_some() || report.is_some();
        if let Some(n) = notice {
            wall.notify(&n);
        }
        if let Some(r) = report {
            wall.set_focus_report(r);
        }
        changed
    }

    /// The line `app.where` prints: whether it is on, for which bot, how the last
    /// run went and what it ran.
    pub fn where_line(&self, wall: &Wall) -> String {
        let cfg = wall.config();
        let sh = self.shared.lock().expect("focus publish state poisoned");
        let (state, last) = match &sh.last {
            Some((argv, outcome, _)) => (outcome.as_str(), argv.join(" ")),
            None => ("idle", String::new()),
        };
        format!(
            "focus_publish on={} for_bot={} state={state} last={last:?}",
            cfg.focus_publish,
            if cfg.focus_for_bot.is_empty() {
                "-"
            } else {
                cfg.focus_for_bot.as_str()
            },
        )
    }

    /// The wall is quitting: take a published focus back (`--clear`), within a second.
    pub fn shutdown(&mut self) {
        let sh = self.shared.lock().expect("focus publish state poisoned");
        let published = sh
            .last
            .as_ref()
            .is_some_and(|(argv, outcome, _)| *outcome == Outcome::Ok && !is_clear(argv));
        let unsupported = sh.unsupported;
        drop(sh);
        if published && !unsupported {
            let clear = focus_argv(&FocusTarget::Nothing, &self.ns, "");
            let _ = run_agent(&self.program, &clear, Duration::from_secs(1));
        }
    }
}

fn describe(argv: &[String], outcome: &Outcome) -> String {
    let cmd = format!("agent {}", argv.join(" "));
    match outcome {
        Outcome::Ok => format!("{cmd} · ok"),
        Outcome::Failed(why) => format!("{cmd} · failed: {why}"),
        Outcome::Unsupported(why) => format!("{cmd} · not supported by this agent: {why}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rejected_flag_is_unsupported_and_other_failures_are_not() {
        assert!(rejects_flags(
            "error: unexpected argument '--client' found\n\nUsage: agent focus"
        ));
        assert!(rejects_flags("Error: unknown flag: --client"));
        assert!(!rejects_flags("Error: no bus running"));
    }

    #[test]
    fn a_run_says_how_it_went() {
        let sh = PathBuf::from("/bin/sh");
        let run = |script: &str| {
            run_agent(
                &sh,
                &["-c".to_string(), script.to_string()],
                Duration::from_secs(5),
            )
        };
        assert_eq!(run("exit 0"), Outcome::Ok);
        assert_eq!(
            run("echo 'Error: no bus running' >&2; exit 1"),
            Outcome::Failed("Error: no bus running".into())
        );
        assert!(matches!(
            run("echo 'Error: unknown flag: --client' >&2; exit 1"),
            Outcome::Unsupported(_)
        ));
        let slow = run_agent(
            &sh,
            &["-c".to_string(), "sleep 5".to_string()],
            Duration::from_millis(100),
        );
        assert_eq!(slow, Outcome::Failed("timed out after 100 ms".into()));
        let missing = run_agent(
            &PathBuf::from("/nonexistent/agent"),
            &[],
            Duration::from_secs(1),
        );
        assert!(
            matches!(missing, Outcome::Failed(ref w) if w.contains("could not run")),
            "{missing:?}"
        );
    }
}
