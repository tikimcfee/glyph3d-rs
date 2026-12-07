//! Wall-owned multiplexed remote terminal bridge (`agent screen --mux --socket PATH`).
//!
//! Spawns at most one child process per wall — zero Zenoh or Tokio crates in `glyph3d-rs`,
//! zero new long-lived daemon, zero polling timers. The bridge exits automatically when its
//! stdin hits EOF or `--parent-pid` leaves, and is waited on via OS filesystem notifications
//! (`SocketWatcher`) plus a stderr-EOF wakeup if the child exits early.

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use termd_client::{code, Error, Target, MAX_SOCKET_PATH_BYTES};

use crate::fs_watch::{SocketWatcher, WatchEvent, WatchWake};
use crate::hub::{HubOptions, SessionHub};

/// Structured failure returned when attaching or listing a remote `<host>/<ns>/<terminal>`
/// through the multiplexed `agent screen --mux` bridge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteAttachError {
    /// Target host is not linked on the bus (`no_host`): an unlinked SSH fallback is allowed.
    NoHost(String),
    /// Remote host refused to serve the requested namespace (`refused`).
    Refused(String),
    /// Target host is up, and the named terminal does not exist (`no_terminal`).
    NoTerminal(String),
    /// Malformed remote terminal id or unsupported request (`bad_request` / `unsupported`).
    BadRequest(String),
    /// Could not start or speak `mux` + `link_state` with `agent screen --mux`
    /// (for example, an older or stub `agent` CLI): an unlinked SSH fallback is allowed.
    BridgeUnavailable(String),
    /// Other transport or protocol failure.
    Other(String),
}

impl RemoteAttachError {
    /// Whether this failure means the host is unlinked or the mux bridge is unavailable, so an
    /// explicit unlinked-host SSH fallback (when provided) may be used.
    ///
    /// Linked-host refusals (`NoTerminal`, `Refused`, `BadRequest`) must NEVER fall back to SSH.
    pub const fn allows_unlinked_fallback(&self) -> bool {
        matches!(self, Self::NoHost(_) | Self::BridgeUnavailable(_))
    }

    pub(crate) fn from_termd_error(err: Error) -> Self {
        match err.code() {
            Some(code::NO_HOST) => Self::NoHost(err.to_string()),
            Some(code::REFUSED) => Self::Refused(err.to_string()),
            Some(code::NO_TERMINAL) => Self::NoTerminal(err.to_string()),
            Some(code::BAD_REQUEST | code::UNSUPPORTED) => Self::BadRequest(err.to_string()),
            _ => Self::Other(err.to_string()),
        }
    }
}

impl fmt::Display for RemoteAttachError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoHost(m)
            | Self::Refused(m)
            | Self::NoTerminal(m)
            | Self::BadRequest(m)
            | Self::BridgeUnavailable(m)
            | Self::Other(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for RemoteAttachError {}

/// Configuration for spawning the wall-owned `agent screen --mux --socket PATH` child.
#[derive(Clone, Debug)]
pub struct RemoteBridgeConfig {
    /// Path (or binary name) of the `agent` CLI (`wall_agents` resolved binary).
    pub agent_program: PathBuf,
    /// Optional leading arguments passed to `agent_program` before `screen --mux ...`
    /// (used by tests to run interpreter scripts without triggering OS Gatekeeper or `ETXTBSY`).
    pub prefix_args: Vec<OsString>,
    /// Private Unix domain socket path served by this wall's mux bridge (`0600`, `< 100` bytes).
    pub socket_path: PathBuf,
}

impl RemoteBridgeConfig {
    /// Computes a private `0700`-directory socket path beside `termd-<ns>.sock` for this wall
    /// process (`mux-<ns>-<pid>.sock`, falling back to `mux-<pid>.sock` if `wall_ns` would push
    /// the path past macOS's `sun_path` limit).
    pub fn for_namespace(agent_program: PathBuf, wall_ns: &str) -> Result<Self, String> {
        let dir = termd_client::paths::socket_dir();
        let pid = std::process::id();
        let safe_ns: String = wall_ns
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            .take(24)
            .collect();
        let named = if safe_ns.is_empty() {
            dir.join(format!("mux-{pid}.sock"))
        } else {
            dir.join(format!("mux-{safe_ns}-{pid}.sock"))
        };
        let socket_path = if named.as_os_str().len() <= MAX_SOCKET_PATH_BYTES {
            named
        } else {
            let short = dir.join(format!("mux-{pid}.sock"));
            if short.as_os_str().len() > MAX_SOCKET_PATH_BYTES {
                return Err(format!(
                    "mux socket path exceeds {MAX_SOCKET_PATH_BYTES} bytes: {}",
                    short.display()
                ));
            }
            short
        };
        Ok(Self {
            agent_program,
            prefix_args: Vec::new(),
            socket_path,
        })
    }
}

/// Owned `agent screen --mux --socket PATH --parent-pid PID` child process.
///
/// Keeping `stdin` open ties the child's lifetime directly to this handle (in addition to
/// `--parent-pid` pidfd/kqueue monitoring): dropping `ManagedBridgeChild` closes stdin, kills the
/// child, joins the dedicated `waitid(WNOWAIT)` waiter (never waiting on stderr EOF, so
/// grandchildren inheriting stderr cannot hang `Drop`), reaps the child, and removes its socket.
pub(crate) struct ManagedBridgeChild {
    child: Child,
    stdin: Option<ChildStdin>,
    socket_path: PathBuf,
    exit_join: Option<thread::JoinHandle<()>>,
}

impl Drop for ManagedBridgeChild {
    fn drop(&mut self) {
        // Close stdin first so a healthy bridge sees EOF immediately, then signal the child
        // BEFORE joining `exit_join` and BEFORE calling `wait()` (reaping): keeping the zombie
        // unreaped until `exit_join` finishes ensures `waitid(P_PID, WNOWAIT)` cannot race with
        // PID reuse and never depends on stderr EOF.
        drop(self.stdin.take());
        let _ = self.child.kill();
        if let Some(join) = self.exit_join.take() {
            let _ = join.join();
        }
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.socket_path);
    }
}

struct ClearWakeGuard<'a>(&'a Mutex<Option<WatchWake>>);

impl Drop for ClearWakeGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.0.lock() {
            *guard = None;
        }
    }
}

/// Spawns `agent screen --mux --socket PATH --parent-pid PID` and connects a [`SessionHub`] to it
/// using kernel filesystem notifications (`SocketWatcher`) plus a dedicated `waitid(WNOWAIT)`
/// exit waiter (zero sleeps, never blocked by stderr-inheriting grandchildren).
pub(crate) fn spawn_and_connect_bridge(
    config: &RemoteBridgeConfig,
    options: HubOptions,
    wake: Arc<dyn Fn() + Send + Sync>,
    stop_wake_slot: &Mutex<Option<WatchWake>>,
    cancelled: &AtomicBool,
) -> Result<(ManagedBridgeChild, SessionHub), RemoteAttachError> {
    if cancelled.load(Ordering::Acquire) {
        return Err(RemoteAttachError::BridgeUnavailable(
            "mux bridge startup cancelled".into(),
        ));
    }
    if let Some(parent) = config.socket_path.parent() {
        ensure_private_dir(parent).map_err(|e| {
            RemoteAttachError::BridgeUnavailable(format!(
                "cannot prepare mux socket dir {}: {e}",
                parent.display()
            ))
        })?;
    }
    // Remove any stale socket left by an earlier run with the same path.
    let _ = fs::remove_file(&config.socket_path);

    let (mut watcher, watch_wake) = SocketWatcher::new(config.socket_path.clone(), None)
        .map_err(|e| RemoteAttachError::BridgeUnavailable(format!("mux socket watcher: {e}")))?;

    if let Ok(mut guard) = stop_wake_slot.lock() {
        *guard = Some(watch_wake.clone());
    }
    let _clear_wake = ClearWakeGuard(stop_wake_slot);
    if cancelled.load(Ordering::Acquire) {
        return Err(RemoteAttachError::BridgeUnavailable(
            "mux bridge startup cancelled".into(),
        ));
    }

    // Arm the watcher BEFORE spawning so socket creation racing ahead of our loop stays queued.
    watcher.arm();

    let mut cmd = Command::new(&config.agent_program);
    cmd.args(&config.prefix_args)
        .arg("screen")
        .arg("--mux")
        .arg("--socket")
        .arg(&config.socket_path)
        .arg("--parent-pid")
        .arg(std::process::id().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = spawn_with_etxtbsy_retry(&mut cmd).map_err(|e| {
        RemoteAttachError::BridgeUnavailable(format!(
            "could not spawn `{}` screen --mux: {e}",
            config.agent_program.display()
        ))
    })?;

    let child_pid = child.id();
    let stdin = child.stdin.take();
    let stderr_buf = Arc::new(Mutex::new(String::new()));
    // Detached stderr capture thread: NEVER joined, so a grandchild inheriting stderr (e.g.
    // macOS `posix_spawn` bus autostart) can never hang startup exit detection or `Drop`.
    if let Some(mut err_pipe) = child.stderr.take() {
        let buf = Arc::clone(&stderr_buf);
        let _ = thread::Builder::new()
            .name("term-mux-stderr".into())
            .spawn(move || {
                let mut chunk = [0u8; 1024];
                let mut total = 0usize;
                loop {
                    match err_pipe.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if total < 4096 {
                                let keep = n.min(4096 - total);
                                total += keep;
                                if let Ok(mut guard) = buf.lock() {
                                    guard.push_str(&String::from_utf8_lossy(&chunk[..keep]));
                                }
                            }
                        }
                    }
                }
            });
    }

    // Dedicated `waitid(P_PID, WNOWAIT)` thread: detects child exit immediately independent of
    // stderr EOF and without reaping (so `ManagedBridgeChild::drop` cannot hit PID reuse).
    let exit_ready = Arc::new(AtomicBool::new(false));
    let exit_join = {
        let ready = Arc::clone(&exit_ready);
        let wake_on_exit = watch_wake.clone();
        thread::Builder::new()
            .name("term-mux-wait".into())
            .spawn(move || {
                wait_until_child_exited_nowait(child_pid);
                ready.store(true, Ordering::Release);
                wake_on_exit.trigger();
            })
            .ok()
    };

    let mut managed = ManagedBridgeChild {
        child,
        stdin,
        socket_path: config.socket_path.clone(),
        exit_join,
    };

    let target = Target::socket(&config.socket_path);
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(RemoteAttachError::BridgeUnavailable(
                "mux bridge startup cancelled".into(),
            ));
        }
        watcher.arm();
        if config.socket_path.exists() {
            // Once the bridge creates the socket path, treat any connect or handshake error
            // (after `connect_mux_socket`'s brief `bind -> listen` retry) as final rather than
            // returning to `watcher.wait()`, where no further filesystem event would arrive.
            let hub = connect_mux_socket(&target, options, wake)?;
            return Ok((managed, hub));
        }

        if exit_ready.load(Ordering::Acquire) {
            if let Some(join) = managed.exit_join.take() {
                let _ = join.join();
            }
            let status_desc = match managed.child.wait() {
                Ok(status) => status.to_string(),
                Err(e) => format!("wait error: {e}"),
            };
            let detail = stderr_buf
                .lock()
                .map(|s| s.trim().replace('\n', "; "))
                .unwrap_or_default();
            let suffix = if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            };
            return Err(RemoteAttachError::BridgeUnavailable(format!(
                "agent screen --mux exited ({status_desc}){suffix}"
            )));
        }

        match watcher.wait() {
            WatchEvent::Closed => {
                return Err(RemoteAttachError::BridgeUnavailable(
                    "mux socket watcher closed".into(),
                ));
            }
            WatchEvent::Changed | WatchEvent::Woken => {}
        }
    }
}

/// Connects to an existing mux bridge Unix socket and validates that `WELCOME.features` advertises
/// both `"mux"` and `"link_state"` (agreed v1).
pub(crate) fn connect_mux_socket(
    target: &Target,
    options: HubOptions,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> Result<SessionHub, RemoteAttachError> {
    let sock_path = target
        .resolve_socket()
        .map_err(RemoteAttachError::BridgeUnavailable)?;
    let mut attempt = 0u8;
    let hub = loop {
        match SessionHub::connect_with(target, options.clone(), Arc::clone(&wake)) {
            Ok(hub) => break hub,
            Err(Error::Io(ref io_err))
                if io_err.kind() == io::ErrorKind::ConnectionRefused
                    && sock_path.exists()
                    && attempt < 16 =>
            {
                // Bridge the microsecond `bind()` -> `listen()` window on a freshly bound socket.
                attempt += 1;
                thread::yield_now();
            }
            Err(err) => {
                return Err(RemoteAttachError::BridgeUnavailable(format!(
                    "mux connect {}: {err}",
                    sock_path.display()
                )));
            }
        }
    };

    let welcome = hub.welcome();
    if !welcome.has_feature("mux") || !welcome.has_feature("link_state") {
        return Err(RemoteAttachError::BridgeUnavailable(format!(
            "mux socket {} does not advertise required mux + link_state features (got {:?})",
            sock_path.display(),
            welcome.features
        )));
    }
    Ok(hub)
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        if !dir.exists() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)?;
    }
    Ok(())
}

/// Spawns `cmd`, retrying transient Linux `ETXTBSY` (`ExecutableFileBusy`) when launching a
/// freshly written script or binary (see repo AGENTS.md tripwires).
fn spawn_with_etxtbsy_retry(cmd: &mut Command) -> io::Result<Child> {
    const ETXTBSY: i32 = 26;
    for attempt in 0..8 {
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(err) if err.raw_os_error() == Some(ETXTBSY) && attempt + 1 < 8 => {
                thread::yield_now();
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("loop always returns on the final attempt")
}

/// Blocks until child `pid` has entered the exited/zombie state WITHOUT reaping it (`WNOWAIT`),
/// bridging the microsecond kernel window between closing inherited pipe fds (`exit_files`) and
/// publishing exit status (`exit_notify`). Safe against PID reuse because the caller keeps `Child`
/// unreaped until this helper's thread is joined.
fn wait_until_child_exited_nowait(pid: u32) {
    #[cfg(unix)]
    {
        // SAFETY: `siginfo` is an out-parameter initialized by `waitid`; `P_PID` + `WNOWAIT`
        // observes the child's exit without reaping it. Retries `EINTR`.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            loop {
                let rc = libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                );
                if rc == 0 {
                    break;
                }
                if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    break;
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}
