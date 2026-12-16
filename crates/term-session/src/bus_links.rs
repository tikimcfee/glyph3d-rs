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
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Deserialize;
use termd_client::paths::{check_socket_parent, current_uid, verify_peer_uid};

use crate::fs_watch::{SocketWatcher, WatchEvent, WatchWake};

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
