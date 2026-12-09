//! Bus `stream.sock` discovery, passive `watch_links` liveness watcher, and `probe` helper.
//!
//! Replaces `remote.rs`'s `mux.sock` protocol path with `rmuxai` Stage 1's generic byte-stream
//! socket (`<bus_dir>/stream.sock`, `rmuxai/docs/ARCHITECTURE.md` § "Generic bus byte stream"):
//! - `watch_links`: `{"op":"watch_links"}\n` -> NDJSON `{"ev":"bus","up":bool}` and
//!   `{"ev":"link","host":"<H>","up":bool,"reason"?:...,"ver":u64}` (monotonic `ver` per host;
//!   `up == true` iff BOTH `rmux/<H>/alive` AND `rmux/<H>/serves/stream` are held).
//! - `probe`: `{"op":"probe","reason":"wake|network|manual"}\n` -> `{"ok":true}\n` (short-lived).
//! - Passive `SocketWatcher` (`inotify`/`kqueue`) on `stream.sock` absence or EOF: zero timers,
//!   zero polling, zero idle wake-ups.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Deserialize;
use termd_client::paths::{check_socket_parent, current_uid, verify_peer_uid};
use termd_client::{code, EndedInfo, Error};

use crate::fs_watch::{SocketWatcher, WatchEvent, WatchWake};

/// Timeout for one-shot `probe` calls on `stream.sock`.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Structured failure when attaching to a remote terminal through `rmuxai`'s `stream.sock`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteAttachError {
    /// Local `stream.sock` is absent, refusing connections, or not serving (A2 fail loud).
    BusStreamUnavailable(String),
    /// Target host is not linked on the local bus (`code: "no_host"`).
    NoHost(String),
    /// Target host is linked but currently offline or not serving streams
    /// (`host_offline`, `not_ready`).
    HostOffline(String),
    /// Local `rmuxai` bus router is temporarily down (`code: "bus_down"`).
    BusDown(String),
    /// Transient transport interruption during an active connection or batch write (`restart`,
    /// `NotConnected`, `BrokenPipe`, `UnexpectedEof`, `ConnectionReset`).
    TransientTransport(String),
    /// Target host refused the stream (`code: "refused"` or `"not_found"`).
    Refused(String),
    /// Remote terminal does not exist (`code: "no_terminal"`), optionally carrying exact 1.10
    /// `EndedInfo` when `last_created_at` matched `g3d-termd`'s close ring.
    NoTerminal {
        message: String,
        ended: Option<EndedInfo>,
    },
    /// Per-host or per-caller stream limit exceeded (`code: "too_many"`).
    TooMany(String),
    /// Stream dial timed out (`code: "timeout"`, 10 s cap — manual Retry only, NO auto-redial).
    Timeout(String),
    /// Malformed request or invalid remote terminal id (`code: "bad_request"` or `"local"`).
    BadRequest(String),
    /// Any other transport or protocol failure.
    Other(String),
}

impl RemoteAttachError {
    /// Returns `true` only when the target host is unlinked (`no_host`), allowing legacy
    /// unlinked-host SSH fallback until Stage 3 removes SSH fallback.
    ///
    /// `BusStreamUnavailable` deliberately returns `false` so linked hosts fail loud when
    /// `stream.sock` is absent/refusing (m2 A2) instead of silently spawning duplicate SSH shells.
    pub fn allows_unlinked_fallback(&self) -> bool {
        matches!(self, Self::NoHost(_))
    }

    /// Maps a [`termd_client::Error`] from `Target::BusStream` dial or `subscribe` onto a
    /// structured [`RemoteAttachError`].
    pub fn from_termd_error(err: Error) -> Self {
        match err {
            Error::BusDial(d) => match d.code.as_str() {
                code::NO_HOST => Self::NoHost(d.message),
                code::HOST_OFFLINE | code::NOT_READY => Self::HostOffline(d.message),
                code::BUS_DOWN => Self::BusDown(d.message),
                code::REFUSED | code::NOT_FOUND => Self::Refused(d.message),
                code::TOO_MANY => Self::TooMany(d.message),
                code::TIMEOUT => Self::Timeout(d.message),
                code::BAD_REQUEST | "local" => Self::BadRequest(d.message),
                _ => Self::Other(d.to_string()),
            },
            Error::Wire(w) => match w.code.as_str() {
                code::NO_TERMINAL => Self::NoTerminal {
                    message: w.message,
                    ended: w.ended.map(|e| *e),
                },
                code::NO_HOST => Self::NoHost(w.message),
                code::HOST_OFFLINE | code::NOT_READY => Self::HostOffline(w.message),
                code::BUS_DOWN => Self::BusDown(w.message),
                code::REFUSED | code::NOT_FOUND => Self::Refused(w.message),
                code::TOO_MANY => Self::TooMany(w.message),
                code::TIMEOUT => Self::Timeout(w.message),
                code::BAD_REQUEST => Self::BadRequest(w.message),
                code::RESTART => Self::TransientTransport(w.message),
                _ => Self::Other(w.to_string()),
            },
            Error::Io(io_err) => match io_err.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
                    Self::BusStreamUnavailable(io_err.to_string())
                }
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
                    Self::Timeout(io_err.to_string())
                }
                std::io::ErrorKind::NotConnected
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::ConnectionReset => {
                    Self::TransientTransport(io_err.to_string())
                }
                _ => Self::Other(io_err.to_string()),
            },
            Error::Timeout { .. } => Self::Timeout(err.to_string()),
            Error::Disconnected {
                code: Some(ref c),
                ref message,
                ..
            } => match c.as_str() {
                code::NO_HOST => Self::NoHost(message.clone()),
                code::HOST_OFFLINE | code::NOT_READY => Self::HostOffline(message.clone()),
                code::BUS_DOWN => Self::BusDown(message.clone()),
                code::REFUSED | code::NOT_FOUND => Self::Refused(message.clone()),
                code::TOO_MANY => Self::TooMany(message.clone()),
                code::TIMEOUT => Self::Timeout(message.clone()),
                code::BAD_REQUEST | "local" => Self::BadRequest(message.clone()),
                code::RESTART => Self::TransientTransport(message.clone()),
                _ => Self::Other(message.clone()),
            },
            Error::Disconnected {
                code: None,
                ref message,
                ..
            } => Self::TransientTransport(message.clone()),
            other => Self::Other(other.to_string()),
        }
    }
}

impl fmt::Display for RemoteAttachError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BusStreamUnavailable(m) => write!(f, "bus stream unavailable: {m}"),
            Self::NoHost(m) => write!(f, "host not linked on bus: {m}"),
            Self::HostOffline(m) => write!(f, "host offline: {m}"),
            Self::BusDown(m) => write!(f, "local bus down: {m}"),
            Self::TransientTransport(m) => write!(f, "remote stream interrupted: {m}"),
            Self::Refused(m) => write!(f, "remote host refused stream: {m}"),
            Self::NoTerminal { message, .. } => write!(f, "remote terminal not found: {message}"),
            Self::TooMany(m) => write!(f, "too many remote streams: {m}"),
            Self::Timeout(m) => write!(f, "remote stream dial timed out: {m}"),
            Self::BadRequest(m) => write!(f, "invalid remote terminal request: {m}"),
            Self::Other(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for RemoteAttachError {}

/// Parses `<bus_dir>/stream.sock` from `agent bus status --json` output.
///
/// Prefers the explicit `"stream_socket"` field (Stage 1 `rmuxai`), falling back to a sibling
/// `stream.sock` beside `"client_url"` (`unixsock-stream/<path/to/bus.sock>`).
pub fn parse_stream_socket_from_bus_status(json: &str) -> Option<PathBuf> {
    let val: serde_json::Value = serde_json::from_str(json).ok()?;
    if let Some(s) = val
        .get("stream_socket")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(PathBuf::from(s));
    }
    let client_url = val
        .get("client_url")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())?;
    let bus_sock = client_url.strip_prefix("unixsock-stream/")?;
    let parent = Path::new(bus_sock).parent()?;
    Some(parent.join("stream.sock"))
}

/// Returns `Some(true)` if `agent bus status --json` reports `"stream": "serving"`, `Some(false)`
/// if `"stream"` is present with another state, or `None` if absent/unparseable.
pub fn bus_status_stream_serving(json: &str) -> Option<bool> {
    let val: serde_json::Value = serde_json::from_str(json).ok()?;
    val.get("stream")
        .and_then(serde_json::Value::as_str)
        .map(|s| s == "serving")
}

/// Conventional `<rmuxai data dir>/bus/stream.sock` path without spawning any subprocess.
pub fn default_stream_socket_path(agent_program: Option<&Path>) -> Option<PathBuf> {
    if let Some(prog) = agent_program {
        if let Some(dir) = prog.parent().filter(|p| !p.as_os_str().is_empty()) {
            return Some(dir.join(".rmuxai/bus/stream.sock"));
        }
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".local/bin/.rmuxai/bus/stream.sock"))
}

/// Discovers `<rmuxai data dir>/bus/stream.sock` by querying `<agent> bus status --json`, falling
/// back to [`default_stream_socket_path`].
pub fn discover_stream_socket(agent_program: Option<&Path>) -> Option<PathBuf> {
    let prog = agent_program.unwrap_or_else(|| Path::new("agent"));
    if let Ok(out) = Command::new(prog)
        .args(["bus", "status", "--json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            if let Ok(text) = std::str::from_utf8(&out.stdout) {
                if let Some(path) = parse_stream_socket_from_bus_status(text) {
                    return Some(path);
                }
            }
        }
    }
    default_stream_socket_path(agent_program)
}

/// Sends one short-lived `{"op":"probe","reason":reason}\n` command to `stream.sock`.
pub fn probe_bus_stream(socket_path: &Path, reason: &str) -> Result<(), String> {
    let uid = current_uid();
    check_socket_parent(socket_path, uid).map_err(|e| e.to_string())?;
    let mut sock = UnixStream::connect(socket_path).map_err(|e| e.to_string())?;
    if let Err(err) = verify_peer_uid(&sock, uid) {
        let _ = sock.shutdown(Shutdown::Both);
        return Err(err.to_string());
    }
    let _ = sock.set_read_timeout(Some(PROBE_TIMEOUT));
    let _ = sock.set_write_timeout(Some(PROBE_TIMEOUT));
    let wire_reason = match reason {
        "wake" | "network" | "manual" => reason,
        "retry" | "alive" => "manual",
        _ => "manual",
    };
    let line = format!("{{\"op\":\"probe\",\"reason\":\"{wire_reason}\"}}\n");
    sock.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(sock);
    let mut reply = String::new();
    reader.read_line(&mut reply).map_err(|e| e.to_string())?;
    Ok(())
}

/// Events produced by `BusLinkWatcher` onto the window-facing `Sessions::pump` loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BusLinkEvent {
    /// `stream.sock` could not be dialed (`ENOENT`, `ECONNREFUSED`, unsafe parent dir, UID
    /// mismatch, or closed before sending `watch_links` bus status).
    StreamUnavailable { detail: String },
    /// Local bus liveness line from `watch_links` (`{"ev":"bus","up":bool}`), or `up: false` on
    /// `stream.sock` EOF after previously serving (`was_serving == true`).
    Bus { up: bool, was_serving: bool },
    /// Monotonic peer host link event (`ver > seen_ver[host]` within a `watch_links` connection).
    HostLink {
        host: String,
        up: bool,
        reason: Option<String>,
        ver: u64,
    },
}

#[derive(Deserialize)]
#[serde(tag = "ev", rename_all = "snake_case")]
enum WireWatchEvent {
    Bus {
        up: bool,
    },
    Link {
        host: String,
        up: bool,
        #[serde(default)]
        reason: Option<String>,
        ver: u64,
    },
    #[serde(other)]
    Unknown,
}

/// Passive, zero-timer background watcher holding one `{"op":"watch_links"}\n` connection to
/// `<bus_dir>/stream.sock` and sleeping in kernel `inotify`/`kqueue` (`SocketWatcher`) whenever
/// `stream.sock` is absent or restarts.
pub(crate) struct BusLinkWatcher {
    socket_path: Arc<Mutex<PathBuf>>,
    events: Arc<Mutex<VecDeque<BusLinkEvent>>>,
    active_ctl: Arc<Mutex<Option<UnixStream>>>,
    watch_wake: Arc<Mutex<Option<WatchWake>>>,
    stopped: Arc<AtomicBool>,
    #[cfg(all(test, target_os = "linux"))]
    watcher_tid: Arc<std::sync::atomic::AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for BusLinkWatcher {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.active_ctl.lock() {
            if let Some(s) = guard.take() {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
        if let Ok(mut guard) = self.watch_wake.lock() {
            if let Some(w) = guard.take() {
                w.trigger();
            }
        }
        if let Some(join) = self.thread.take() {
            if join.thread().id() != thread::current().id() {
                let _ = join.join();
            }
        }
    }
}

impl BusLinkWatcher {
    pub(crate) fn start(socket_path: PathBuf, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let path_slot = Arc::new(Mutex::new(socket_path.clone()));
        let events = Arc::new(Mutex::new(VecDeque::new()));
        let active_ctl: Arc<Mutex<Option<UnixStream>>> = Arc::new(Mutex::new(None));
        let watch_wake: Arc<Mutex<Option<WatchWake>>> = Arc::new(Mutex::new(None));
        let stopped = Arc::new(AtomicBool::new(false));
        #[cfg(all(test, target_os = "linux"))]
        let watcher_tid = Arc::new(std::sync::atomic::AtomicU64::new(0));
        #[cfg(all(test, target_os = "linux"))]
        let t_tid = Arc::clone(&watcher_tid);

        let t_path = Arc::clone(&path_slot);
        let t_events = Arc::clone(&events);
        let t_ctl = Arc::clone(&active_ctl);
        let t_wwake = Arc::clone(&watch_wake);
        let t_stopped = Arc::clone(&stopped);

        let thread = thread::Builder::new()
            .name("term-bus-links".into())
            .spawn(move || {
                #[cfg(all(test, target_os = "linux"))]
                if let Ok(stat) = std::fs::read_to_string("/proc/thread-self/stat") {
                    if let Some(tid) = stat
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<u64>().ok())
                    {
                        t_tid.store(tid, Ordering::Release);
                    }
                }
                watch_links_loop(
                    socket_path,
                    t_path,
                    t_events,
                    t_ctl,
                    t_wwake,
                    t_stopped,
                    wake,
                );
            })
            .ok();

        Self {
            socket_path: path_slot,
            events,
            active_ctl,
            watch_wake,
            stopped,
            #[cfg(all(test, target_os = "linux"))]
            watcher_tid,
            thread,
        }
    }

    pub(crate) fn update_socket_path(&self, next: PathBuf) {
        let changed = {
            let mut guard = self
                .socket_path
                .lock()
                .expect("bus_links path mutex poisoned");
            if *guard == next {
                false
            } else {
                *guard = next;
                true
            }
        };
        if changed {
            if let Ok(mut guard) = self.active_ctl.lock() {
                if let Some(s) = guard.take() {
                    let _ = s.shutdown(Shutdown::Both);
                }
            }
            self.nudge();
        }
    }

    pub(crate) fn nudge(&self) {
        if let Ok(guard) = self.watch_wake.lock() {
            if let Some(w) = guard.as_ref() {
                w.trigger();
            }
        }
    }

    pub(crate) fn poll_events(&self) -> Vec<BusLinkEvent> {
        self.events
            .lock()
            .expect("bus_links events mutex poisoned")
            .drain(..)
            .collect()
    }
}

fn push_link_event(
    events: &Mutex<VecDeque<BusLinkEvent>>,
    wake: &(dyn Fn() + Send + Sync),
    ev: BusLinkEvent,
) {
    if let Ok(mut guard) = events.lock() {
        guard.push_back(ev);
    }
    wake();
}

#[cfg(unix)]
fn path_signature(path: &Path) -> Option<(u64, u64, i64, i64)> {
    use std::os::unix::fs::MetadataExt as _;
    let m = std::fs::metadata(path).ok()?;
    Some((m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
}

#[cfg(not(unix))]
fn path_signature(path: &Path) -> Option<(u64, u64, i64, i64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), 0, 0, 0))
}

fn connect_watch_links(socket_path: &Path) -> Result<UnixStream, (bool, String)> {
    let uid = current_uid();
    check_socket_parent(socket_path, uid).map_err(|e| (false, e.to_string()))?;
    let mut sock = UnixStream::connect(socket_path).map_err(|e| {
        (
            e.kind() == std::io::ErrorKind::ConnectionRefused,
            e.to_string(),
        )
    })?;
    if let Err(err) = verify_peer_uid(&sock, uid) {
        let _ = sock.shutdown(Shutdown::Both);
        return Err((false, err.to_string()));
    }
    sock.write_all(b"{\"op\":\"watch_links\"}\n")
        .map_err(|e| (false, e.to_string()))?;
    Ok(sock)
}

fn watch_links_loop(
    initial_path: PathBuf,
    path_slot: Arc<Mutex<PathBuf>>,
    events: Arc<Mutex<VecDeque<BusLinkEvent>>>,
    active_ctl: Arc<Mutex<Option<UnixStream>>>,
    watch_wake_slot: Arc<Mutex<Option<WatchWake>>>,
    stopped: Arc<AtomicBool>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let mut current_path = initial_path;
    let mut watcher = match SocketWatcher::new(current_path.clone(), None) {
        Ok((watcher, watch_wake)) => {
            if let Ok(mut guard) = watch_wake_slot.lock() {
                if stopped.load(Ordering::SeqCst) {
                    return;
                }
                *guard = Some(watch_wake);
            }
            watcher
        }
        Err(err) => {
            push_link_event(
                &events,
                wake.as_ref(),
                BusLinkEvent::StreamUnavailable {
                    detail: format!("stream.sock watcher: {err}"),
                },
            );
            return;
        }
    };

    let mut ever_served = false;
    let mut reported_unavailable = false;
    let mut immediate_redial_used = false;

    loop {
        if stopped.load(Ordering::SeqCst) {
            break;
        }
        if let Ok(guard) = path_slot.lock() {
            if *guard != current_path {
                let next_path = guard.clone();
                drop(guard);
                match SocketWatcher::new(next_path.clone(), None) {
                    Ok((next_w, next_wake)) => {
                        let mut wg = watch_wake_slot
                            .lock()
                            .expect("bus_links wake mutex poisoned");
                        if stopped.load(Ordering::SeqCst) {
                            break;
                        }
                        *wg = Some(next_wake);
                        watcher = next_w;
                    }
                    Err(err) => {
                        log::warn!(
                            "bus_links: failed to open watcher for {}: {err}",
                            next_path.display()
                        );
                    }
                }
                current_path = next_path;
                reported_unavailable = false;
                immediate_redial_used = false;
            }
        }

        // Arm directory watch BEFORE connecting so a concurrent bind stays queued.
        watcher.arm();
        let sock_sig = path_signature(&current_path);

        // Bridge the narrow scheduler window between a returning bus's `bind(2)` (which emits the
        // sole directory event) and `listen(2)` (which emits no filesystem event): while `connect`
        // returns `ConnectionRefused` on an existing socket, retry over a short bounded,
        // interruptible `wait_timeout` budget (~315 ms total) before sleeping in `watcher.wait()`.
        const BIND_TO_LISTEN_WAITS_MS: [u64; 6] = [5, 10, 20, 40, 80, 160];
        let mut bind_attempt = 0usize;
        let mut interrupted_by: Option<WatchEvent> = None;
        let connect_res = loop {
            let res = connect_watch_links(&current_path);
            match &res {
                Err((true, _))
                    if current_path.exists() && bind_attempt < BIND_TO_LISTEN_WAITS_MS.len() =>
                {
                    let wait_dur = Duration::from_millis(BIND_TO_LISTEN_WAITS_MS[bind_attempt]);
                    bind_attempt += 1;
                    if let Some(ev) = watcher.wait_timeout(wait_dur) {
                        match ev {
                            WatchEvent::Closed | WatchEvent::Woken => {
                                interrupted_by = Some(ev);
                                break res;
                            }
                            WatchEvent::Changed => {
                                if path_signature(&current_path) != sock_sig {
                                    interrupted_by = Some(ev);
                                    break res;
                                }
                            }
                        }
                    }
                    if stopped.load(Ordering::SeqCst) {
                        break res;
                    }
                    continue;
                }
                _ => break res,
            }
        };

        if let Some(ev) = interrupted_by {
            match ev {
                WatchEvent::Closed => {
                    if let Ok(mut guard) = watch_wake_slot.lock() {
                        *guard = None;
                    }
                    return;
                }
                WatchEvent::Woken => {
                    reported_unavailable = false;
                    immediate_redial_used = false;
                    continue;
                }
                WatchEvent::Changed => {
                    immediate_redial_used = false;
                    continue;
                }
            }
        }

        match connect_res {
            Ok(sock) => {
                if let Ok(ctl) = sock.try_clone() {
                    let mut guard = active_ctl.lock().expect("active_ctl mutex poisoned");
                    if stopped.load(Ordering::SeqCst) {
                        let _ = sock.shutdown(Shutdown::Both);
                        break;
                    }
                    *guard = Some(ctl);
                }

                let connected_at = Instant::now();
                let mut seen_ver: BTreeMap<String, u64> = BTreeMap::new();
                let mut conn_served = false;
                let mut reader = BufReader::new(sock);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) => {
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            match serde_json::from_str::<WireWatchEvent>(trimmed) {
                                Ok(WireWatchEvent::Bus { up }) => {
                                    conn_served = true;
                                    ever_served = true;
                                    reported_unavailable = false;
                                    push_link_event(
                                        &events,
                                        wake.as_ref(),
                                        BusLinkEvent::Bus {
                                            up,
                                            was_serving: true,
                                        },
                                    );
                                }
                                Ok(WireWatchEvent::Link {
                                    host,
                                    up,
                                    reason,
                                    ver,
                                }) => {
                                    conn_served = true;
                                    ever_served = true;
                                    reported_unavailable = false;
                                    let accept = seen_ver.get(&host).is_none_or(|&prev| ver > prev);
                                    if accept {
                                        seen_ver.insert(host.clone(), ver);
                                        push_link_event(
                                            &events,
                                            wake.as_ref(),
                                            BusLinkEvent::HostLink {
                                                host,
                                                up,
                                                reason,
                                                ver,
                                            },
                                        );
                                    }
                                }
                                Ok(WireWatchEvent::Unknown) | Err(_) => {}
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }

                if let Ok(mut guard) = active_ctl.lock() {
                    *guard = None;
                }
                if stopped.load(Ordering::SeqCst) {
                    break;
                }
                if conn_served || ever_served {
                    push_link_event(
                        &events,
                        wake.as_ref(),
                        BusLinkEvent::Bus {
                            up: false,
                            was_serving: true,
                        },
                    );
                } else if !reported_unavailable {
                    reported_unavailable = true;
                    push_link_event(
                        &events,
                        wake.as_ref(),
                        BusLinkEvent::StreamUnavailable {
                            detail: format!(
                                "{} closed before watch_links greeting",
                                current_path.display()
                            ),
                        },
                    );
                }
                // If the socket was already replaced (e.g. fast bus restart), redial immediately
                // without waiting for another fs event. Also attempt ONE immediate redial after an
                // EOF that followed serving while the socket inode stayed the same (covers
                // `rmuxai` dropping a slow watcher on queue overflow without a bus restart, R8),
                // restoring that one-shot budget only when the connection stayed healthy >= 1 s
                // (timestamp check, zero timers) so an overloaded server that greets and closes
                // immediately can never spin at 100% CPU.
                let new_sig = path_signature(&current_path);
                if new_sig.is_some() && new_sig != sock_sig {
                    immediate_redial_used = false;
                    continue;
                }
                if conn_served && connected_at.elapsed() >= Duration::from_secs(1) {
                    immediate_redial_used = false;
                }
                if new_sig.is_some() && conn_served && !immediate_redial_used {
                    immediate_redial_used = true;
                    continue;
                }
            }
            Err((_, detail)) => {
                if !reported_unavailable {
                    reported_unavailable = true;
                    push_link_event(
                        &events,
                        wake.as_ref(),
                        BusLinkEvent::StreamUnavailable {
                            detail: format!("{}: {detail}", current_path.display()),
                        },
                    );
                }
            }
        }

        // Sleep in kernel `inotify`/`kqueue` until `stream.sock` appears/changes or an explicit
        // wake/probe nudges us.
        loop {
            match watcher.wait() {
                WatchEvent::Closed => {
                    if let Ok(mut guard) = watch_wake_slot.lock() {
                        *guard = None;
                    }
                    return;
                }
                WatchEvent::Woken => {
                    reported_unavailable = false;
                    immediate_redial_used = false;
                    break;
                }
                WatchEvent::Changed => {
                    if sock_sig.is_none() && path_signature(&current_path).is_none() {
                        watcher.arm();
                        continue;
                    }
                    immediate_redial_used = false;
                    break;
                }
            }
        }
    }

    if let Ok(mut guard) = watch_wake_slot.lock() {
        *guard = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;

    #[test]
    fn parse_stream_socket_prefers_explicit_field_and_falls_back_to_client_url() {
        let full = r#"{"stream_socket":"/tmp/b/stream.sock","stream":"serving","client_url":"unixsock-stream//tmp/other/bus.sock"}"#;
        assert_eq!(
            parse_stream_socket_from_bus_status(full),
            Some(PathBuf::from("/tmp/b/stream.sock"))
        );
        assert_eq!(bus_status_stream_serving(full), Some(true));

        let fallback = r#"{"client_url":"unixsock-stream//tmp/b2/bus.sock","stream":"stopped"}"#;
        assert_eq!(
            parse_stream_socket_from_bus_status(fallback),
            Some(PathBuf::from("/tmp/b2/stream.sock"))
        );
        assert_eq!(bus_status_stream_serving(fallback), Some(false));
    }

    #[test]
    fn watch_links_enforces_monotonic_link_ver_and_recovers_after_socket_appears() {
        let dir = PathBuf::from(format!("/tmp/g3d-blw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        let sock_path = dir.join("stream.sock");

        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let watcher = BusLinkWatcher::start(
            sock_path.clone(),
            Arc::new(move || {
                let _ = wake_tx.send(());
            }),
        );

        // 1. Socket absent at boot -> fail loud `StreamUnavailable` ONCE, then park with 0 idle wakeups.
        let mut got_unavail = false;
        while !got_unavail {
            wake_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("watcher should report StreamUnavailable");
            for ev in watcher.poll_events() {
                if matches!(ev, BusLinkEvent::StreamUnavailable { .. }) {
                    got_unavail = true;
                }
            }
        }
        #[cfg(target_os = "linux")]
        {
            fn read_vol_ctxt(tid: u64) -> Option<u64> {
                let status =
                    std::fs::read_to_string(format!("/proc/self/task/{tid}/status")).ok()?;
                status.lines().find_map(|line| {
                    line.strip_prefix("voluntary_ctxt_switches:")?
                        .trim()
                        .parse::<u64>()
                        .ok()
                })
            }
            fn is_sleeping(tid: u64) -> bool {
                std::fs::read_to_string(format!("/proc/self/task/{tid}/stat"))
                    .ok()
                    .and_then(|s| {
                        s.rsplit_once(')')
                            .and_then(|(_, rest)| rest.split_whitespace().next())
                            .map(|st| st == "S")
                    })
                    .unwrap_or(false)
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let tid = loop {
                let tid = watcher.watcher_tid.load(Ordering::Acquire);
                if tid != 0 && is_sleeping(tid) {
                    break tid;
                }
                assert!(std::time::Instant::now() < deadline);
                thread::yield_now();
            };
            let gate = (Mutex::new(false), std::sync::Condvar::new());
            let before = read_vol_ctxt(tid).expect("voluntary_ctxt_switches before");
            let _ = gate
                .1
                .wait_timeout(gate.0.lock().unwrap(), Duration::from_millis(200));
            let after = read_vol_ctxt(tid).expect("voluntary_ctxt_switches after");
            assert_eq!(
                after - before,
                0,
                "absent-socket BusLinkWatcher must have 0 idle wakeups"
            );
        }

        // 2. Bind `stream.sock`: passive `SocketWatcher` detects creation with zero timer/poll.
        let listener = UnixListener::bind(&sock_path).unwrap();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut req = String::new();
            reader.read_line(&mut req).unwrap();
            assert_eq!(req.trim(), r#"{"op":"watch_links"}"#);

            s.write_all(
                concat!(
                    "{\"ev\":\"bus\",\"up\":true}\n",
                    "{\"ev\":\"link\",\"host\":\"peer-a\",\"up\":true,\"ver\":5}\n",
                    "{\"ev\":\"link\",\"host\":\"peer-a\",\"up\":false,\"reason\":\"host_offline\",\"ver\":3}\n",
                    "{\"ev\":\"link\",\"host\":\"peer-a\",\"up\":false,\"reason\":\"host_offline\",\"ver\":5}\n",
                    "{\"ev\":\"link\",\"host\":\"peer-a\",\"up\":false,\"reason\":\"host_offline\",\"ver\":6}\n",
                )
                .as_bytes(),
            )
            .unwrap();
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });

        let mut collected = Vec::new();
        while collected.len() < 3 {
            wake_rx
                .recv_timeout(Duration::from_secs(15))
                .expect("watch_links should deliver bus + monotonic host links");
            collected.extend(watcher.poll_events());
        }
        assert_eq!(
            collected,
            vec![
                BusLinkEvent::Bus {
                    up: true,
                    was_serving: true,
                },
                BusLinkEvent::HostLink {
                    host: "peer-a".into(),
                    up: true,
                    reason: None,
                    ver: 5,
                },
                // Stale ver=3 and duplicate ver=5 MUST be ignored; only ver=6 passes!
                BusLinkEvent::HostLink {
                    host: "peer-a".into(),
                    up: false,
                    reason: Some("host_offline".into()),
                    ver: 6,
                },
            ],
        );

        // Connected `watch_links` thread also parks in blocking `read()` with 0 idle wakeups!
        #[cfg(target_os = "linux")]
        {
            fn read_vol_ctxt(tid: u64) -> Option<u64> {
                let status =
                    std::fs::read_to_string(format!("/proc/self/task/{tid}/status")).ok()?;
                status.lines().find_map(|line| {
                    line.strip_prefix("voluntary_ctxt_switches:")?
                        .trim()
                        .parse::<u64>()
                        .ok()
                })
            }
            fn is_sleeping(tid: u64) -> bool {
                std::fs::read_to_string(format!("/proc/self/task/{tid}/stat"))
                    .ok()
                    .and_then(|s| {
                        s.rsplit_once(')')
                            .and_then(|(_, rest)| rest.split_whitespace().next())
                            .map(|st| st == "S")
                    })
                    .unwrap_or(false)
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let tid = loop {
                let tid = watcher.watcher_tid.load(Ordering::Acquire);
                if tid != 0 && is_sleeping(tid) {
                    break tid;
                }
                assert!(std::time::Instant::now() < deadline);
                thread::yield_now();
            };
            let gate = (Mutex::new(false), std::sync::Condvar::new());
            let before = read_vol_ctxt(tid).expect("voluntary_ctxt_switches before");
            let _ = gate
                .1
                .wait_timeout(gate.0.lock().unwrap(), Duration::from_millis(200));
            let after = read_vol_ctxt(tid).expect("voluntary_ctxt_switches after");
            assert_eq!(
                after - before,
                0,
                "connected BusLinkWatcher must have 0 idle wakeups"
            );
        }

        let _ = done_tx.send(());
        drop(watcher);
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn from_termd_error_distinguishes_bus_down_transient_and_non_link_errors() {
        use termd_client::{BusDialError, WireError};

        assert!(matches!(
            RemoteAttachError::from_termd_error(Error::Disconnected {
                restart: true,
                code: Some(code::RESTART.into()),
                message: "restarting".into(),
            }),
            RemoteAttachError::TransientTransport(_)
        ));
        assert!(matches!(
            RemoteAttachError::from_termd_error(Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "socket reconnecting"
            ))),
            RemoteAttachError::TransientTransport(_)
        ));
        assert!(matches!(
            RemoteAttachError::from_termd_error(Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "handshake timed out"
            ))),
            RemoteAttachError::Timeout(_)
        ));
        assert!(matches!(
            RemoteAttachError::from_termd_error(Error::BusDial(BusDialError {
                code: code::BUS_DOWN.into(),
                message: "bus down".into(),
            })),
            RemoteAttachError::BusDown(_)
        ));
        for non_stream_code in [
            code::BRAIN_FAILED,
            code::NAMESPACE_RESET,
            code::EXITING,
            code::HOLDER_LOST,
        ] {
            assert!(
                matches!(
                    RemoteAttachError::from_termd_error(Error::Disconnected {
                        restart: false,
                        code: Some(non_stream_code.into()),
                        message: "failed".into(),
                    }),
                    RemoteAttachError::Other(_)
                ),
                "{non_stream_code} must NOT be mislabelled as BusStreamUnavailable"
            );
        }
        assert!(matches!(
            RemoteAttachError::from_termd_error(Error::Wire(WireError::new(
                code::TOO_MANY,
                "cap reached"
            ))),
            RemoteAttachError::TooMany(_)
        ));
        assert!(matches!(
            RemoteAttachError::from_termd_error(Error::Wire(WireError::new(
                code::RESTART,
                "daemon restarting"
            ))),
            RemoteAttachError::TransientTransport(_)
        ));
    }

    #[test]
    fn watcher_redials_once_immediately_after_serving_eof_with_same_inode() {
        let dir = PathBuf::from(format!("/tmp/g3d-blw-r8-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        let sock_path = dir.join("stream.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let (drop_first_tx, drop_first_rx) = std::sync::mpsc::channel::<()>();
        let (hold_second_tx, hold_second_rx) = std::sync::mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut s1, _) = listener.accept().unwrap();
            let mut line = String::new();
            let _ = BufReader::new(&s1).read_line(&mut line);
            s1.write_all(b"{\"ev\":\"bus\",\"up\":true}\n").unwrap();
            let _ = drop_first_rx.recv_timeout(Duration::from_secs(5));
            drop(s1);

            let (mut s2, _) = listener.accept().unwrap();
            let mut line2 = String::new();
            let _ = BufReader::new(&s2).read_line(&mut line2);
            s2.write_all(b"{\"ev\":\"bus\",\"up\":true}\n{\"ev\":\"link\",\"host\":\"peer-a\",\"up\":true,\"ver\":1}\n").unwrap();
            let _ = hold_second_rx.recv_timeout(Duration::from_secs(5));
        });

        let wake_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wc = Arc::clone(&wake_count);
        let watcher = BusLinkWatcher::start(
            sock_path,
            Arc::new(move || {
                wc.fetch_add(1, Ordering::Release);
            }),
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut saw_first_up = false;
        while std::time::Instant::now() < deadline && !saw_first_up {
            for ev in watcher.poll_events() {
                if matches!(ev, BusLinkEvent::Bus { up: true, .. }) {
                    saw_first_up = true;
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_first_up, "first watch_links must connect");

        drop_first_tx.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut saw_down = false;
        let mut saw_recovered_link = false;
        while std::time::Instant::now() < deadline && !saw_recovered_link {
            for ev in watcher.poll_events() {
                match ev {
                    BusLinkEvent::Bus { up: false, .. } => saw_down = true,
                    BusLinkEvent::HostLink { host, up: true, .. } if host == "peer-a" => {
                        saw_recovered_link = true;
                    }
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_down, "EOF must emit Bus(up=false)");
        assert!(
            saw_recovered_link,
            "R8: watcher must redial once immediately after serving EOF even with unchanged inode"
        );

        let _ = hold_second_tx.send(());
        drop(watcher);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watcher_caps_immediate_redial_after_greeting_eof_without_spinning() {
        // H1 / R8 regression: if `stream.sock` on the SAME inode accepts `watch_links`, sends
        // `{"ev":"bus","up":true}\n`, and immediately closes repeatedly, `BusLinkWatcher` must
        // perform at most ONE immediate redial (2 dials total) and then park in `watcher.wait()`,
        // never resetting `immediate_redial_used` on the greeting line into a 100% CPU spin-loop.
        let dir = PathBuf::from(format!("/tmp/g3d-blw-h1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        let sock_path = dir.join("stream.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let dial_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dial_count_bg = Arc::clone(&dial_count);
        let (dial2_tx, dial2_rx) = std::sync::mpsc::channel::<()>();
        let (dial3_tx, dial3_rx) = std::sync::mpsc::channel::<()>();

        let server = thread::spawn(move || {
            let mut dial2_tx = Some(dial2_tx);
            let mut dial3_tx = Some(dial3_tx);
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let _ = s.set_nonblocking(false);
                        let mut line = String::new();
                        let _ = BufReader::new(&s).read_line(&mut line);
                        let n = dial_count_bg.fetch_add(1, Ordering::AcqRel) + 1;
                        let _ = s.write_all(b"{\"ev\":\"bus\",\"up\":true}\n");
                        drop(s);
                        if n == 2 {
                            if let Some(tx) = dial2_tx.take() {
                                let _ = tx.send(());
                            }
                        } else if n == 3 {
                            if let Some(tx) = dial3_tx.take() {
                                let _ = tx.send(());
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        let watcher = BusLinkWatcher::start(sock_path, Arc::new(|| {}));
        dial2_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("watcher should perform initial dial plus 1 immediate redial");

        // Confirm it parks cleanly in `watcher.wait()` with ZERO third dial before nudge!
        assert!(
            dial3_rx.recv_timeout(Duration::from_millis(120)).is_err(),
            "H1: watcher must NOT spin-redial past 2 dials on immediate greeting+EOF (dials={})",
            dial_count.load(Ordering::Acquire)
        );
        assert_eq!(dial_count.load(Ordering::Acquire), 2);

        // Explicit nudge wakes it out of `watcher.wait()` for a 3rd dial cleanly.
        watcher.nudge();
        dial3_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("explicit nudge must wake parked watcher");

        drop(watcher);
        stop.store(true, Ordering::Release);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
