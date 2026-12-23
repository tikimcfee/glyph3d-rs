//! The bus's `stream.sock` (`<bus_dir>/stream.sock`, rmuxai's generic byte stream): where it is,
//! and a passive `watch_links` watcher.
//!
//! `{"op":"watch_links"}\n` answers with NDJSON `{"ev":"bus","up":bool}` and
//! `{"ev":"link","host":"<H>","up":bool,"reason"?:...,"ver":u64}` (`ver` rises per host; `up`
//! means the host is alive and serves streams). Between connections the watcher sleeps in
//! `inotify`/`kqueue` on `stream.sock`: no timers, no polling.

use agent_dp_wire::{LinkFeedEvent, StreamSockReq, MAX_PREAMBLE_LINE};
use local_sock::sync::Locked;
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use local_sock::{check_socket_parent, current_euid, verify_peer_uid};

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

/// What `watch_links` reported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BusLinkEvent {
    /// The local bus is up or down (`up: false` also when a serving `stream.sock` closed).
    Bus { up: bool },
    /// A peer host's link, only when its `ver` is newer than the last one seen on this connection.
    HostLink { host: String, up: bool },
}

/// One background thread holding a `watch_links` connection to `stream.sock`, handing each
/// [`BusLinkEvent`] to `on_event`. Dropping it closes the connection and joins the thread.
pub(crate) struct BusLinkWatcher {
    active: Arc<Mutex<Option<UnixStream>>>,
    stopped: Arc<AtomicBool>,
    wake: Option<WatchWake>,
    thread: Option<JoinHandle<()>>,
    #[cfg(all(test, target_os = "linux"))]
    watcher_tid: Arc<std::sync::atomic::AtomicU64>,
}

impl Drop for BusLinkWatcher {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(s) = self.active.locked().take() {
            let _ = s.shutdown(Shutdown::Both);
        }
        if let Some(wake) = self.wake.take() {
            wake.trigger();
        }
        if let Some(join) = self.thread.take() {
            if join.thread().id() != thread::current().id() {
                let _ = join.join();
            }
        }
    }
}

impl BusLinkWatcher {
    pub(crate) fn start(
        socket_path: PathBuf,
        on_event: Arc<dyn Fn(BusLinkEvent) + Send + Sync>,
    ) -> io::Result<Self> {
        let (watcher, wake) = SocketWatcher::new(socket_path.clone(), None)?;
        let active: Arc<Mutex<Option<UnixStream>>> = Arc::new(Mutex::new(None));
        let stopped = Arc::new(AtomicBool::new(false));
        #[cfg(all(test, target_os = "linux"))]
        let watcher_tid = Arc::new(std::sync::atomic::AtomicU64::new(0));
        #[cfg(all(test, target_os = "linux"))]
        let t_tid = Arc::clone(&watcher_tid);
        let t_active = Arc::clone(&active);
        let t_stopped = Arc::clone(&stopped);
        let thread = thread::Builder::new()
            .name("term-bus-links".into())
            .spawn(move || {
                #[cfg(all(test, target_os = "linux"))]
                t_tid.store(test_thread_tid(), Ordering::Release);
                watch_links_loop(&socket_path, watcher, &t_active, &t_stopped, &*on_event);
            })?;
        Ok(Self {
            active,
            stopped,
            wake: Some(wake),
            thread: Some(thread),
            #[cfg(all(test, target_os = "linux"))]
            watcher_tid,
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
fn test_thread_tid() -> u64 {
    std::fs::read_to_string("/proc/thread-self/stat")
        .ok()
        .and_then(|stat| stat.split_whitespace().next()?.parse().ok())
        .unwrap_or(0)
}

#[cfg(unix)]
pub(crate) fn path_signature(path: &Path) -> Option<(u64, u64, i64, i64)> {
    use std::os::unix::fs::MetadataExt as _;
    let m = std::fs::metadata(path).ok()?;
    Some((m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
}

#[cfg(not(unix))]
pub(crate) fn path_signature(path: &Path) -> Option<(u64, u64, i64, i64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), 0, 0, 0))
}

fn connect_watch_links(socket_path: &Path) -> io::Result<UnixStream> {
    let uid = current_euid();
    check_socket_parent(socket_path, uid)?;
    let mut sock = UnixStream::connect(socket_path)?;
    if let Err(err) = verify_peer_uid(&sock, uid) {
        let _ = sock.shutdown(Shutdown::Both);
        return Err(err);
    }
    let mut req = serde_json::to_vec(&StreamSockReq::WatchLinks)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    req.push(b'\n');
    sock.write_all(&req)?;
    Ok(sock)
}

/// Reads one newline-terminated line capped at `max_bytes` (excluding `\n`) so an
/// unbounded or malformed `watch_links` line can never exhaust memory (`A-B6`).
fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<usize> {
    buf.clear();
    let limit = (max_bytes as u64).saturating_add(1);
    let mut limited = reader.take(limit);
    loop {
        match limited.read_until(b'\n', buf) {
            Ok(0) => return Ok(buf.len()),
            Ok(_) => {
                if buf.ends_with(b"\n") {
                    buf.pop();
                    return Ok(buf.len() + 1);
                }
                if buf.len() > max_bytes {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("watch_links line exceeded {max_bytes} bytes"),
                    ));
                }
                if limited.limit() == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("watch_links line exceeded {max_bytes} bytes"),
                    ));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

/// Reads `watch_links` lines until EOF or framing error, passing each on; returns whether any
/// line was served.
fn read_links(sock: UnixStream, on_event: &(dyn Fn(BusLinkEvent) + Send + Sync)) -> bool {
    let mut seen_ver: BTreeMap<String, u64> = BTreeMap::new();
    let mut served = false;
    let mut reader = BufReader::new(sock);
    let mut line = Vec::with_capacity(256);
    loop {
        match read_line_bounded(&mut reader, &mut line, MAX_PREAMBLE_LINE) {
            Ok(0) => return served,
            Ok(_) => {
                let Ok(text) = std::str::from_utf8(&line) else {
                    continue;
                };
                match serde_json::from_str::<LinkFeedEvent>(text.trim()) {
                    Ok(LinkFeedEvent::Bus { up }) => {
                        served = true;
                        on_event(BusLinkEvent::Bus { up });
                    }
                    Ok(LinkFeedEvent::Link { host, up, ver, .. }) => {
                        served = true;
                        if seen_ver.get(&host).is_none_or(|&prev| ver > prev) {
                            seen_ver.insert(host.clone(), ver);
                            on_event(BusLinkEvent::HostLink { host, up });
                        }
                    }
                    _ => {}
                }
            }
            Err(_) => return served,
        }
    }
}

fn watch_links_loop(
    path: &Path,
    mut watcher: SocketWatcher,
    active: &Mutex<Option<UnixStream>>,
    stopped: &AtomicBool,
    on_event: &(dyn Fn(BusLinkEvent) + Send + Sync),
) {
    // One immediate redial after a serving connection ends on the same socket (rmuxai drops a
    // slow watcher without restarting); the budget comes back only after a connection that
    // stayed up for a second (a timestamp compare), so a server that greets and closes at once
    // cannot spin us.
    let mut immediate_redial_used = false;
    loop {
        if stopped.load(Ordering::SeqCst) {
            return;
        }
        // Armed before connecting, so a bind racing the connect stays queued.
        watcher.arm();
        let sig = path_signature(path);
        if let Ok(sock) = connect_watch_links(path) {
            {
                let mut guard = active.locked();
                if stopped.load(Ordering::SeqCst) {
                    let _ = sock.shutdown(Shutdown::Both);
                    return;
                }
                *guard = sock.try_clone().ok();
            }
            let connected_at = Instant::now();
            let served = read_links(sock, on_event);
            *active.locked() = None;
            if stopped.load(Ordering::SeqCst) {
                return;
            }
            if served {
                on_event(BusLinkEvent::Bus { up: false });
            }
            let now_sig = path_signature(path);
            if now_sig.is_some() && now_sig != sig {
                immediate_redial_used = false;
                continue;
            }
            if served && connected_at.elapsed() >= Duration::from_secs(1) {
                immediate_redial_used = false;
            }
            if now_sig.is_some() && served && !immediate_redial_used {
                immediate_redial_used = true;
                continue;
            }
        }
        // A refused connect on a socket that exists is a bind not yet listening (rmuxai binds a
        // temporary name and renames it after `listen`) or a stale socket: either way the next
        // change to the path is what to wait for.
        loop {
            match watcher.wait() {
                WatchEvent::Closed | WatchEvent::Woken => return,
                WatchEvent::Changed if path_signature(path) != sig => {
                    immediate_redial_used = false;
                    break;
                }
                WatchEvent::Changed => watcher.arm(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;

    fn scratch(tag: &str) -> PathBuf {
        let dir = PathBuf::from(format!("/tmp/g3d-blw-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        dir
    }

    fn start(path: &Path) -> (BusLinkWatcher, mpsc::Receiver<BusLinkEvent>) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let watcher = BusLinkWatcher::start(
            path.to_path_buf(),
            Arc::new(move |ev| {
                let _ = tx.lock().unwrap().send(ev);
            }),
        )
        .unwrap();
        (watcher, rx)
    }

    fn read_request(s: &UnixStream) -> String {
        let mut line = String::new();
        let _ = BufReader::new(s).read_line(&mut line);
        line
    }

    /// Voluntary context switches of thread `tid` across a 200 ms window, once it is asleep.
    #[cfg(target_os = "linux")]
    fn idle_wakeups(watcher: &BusLinkWatcher) -> u64 {
        fn vol_ctxt(tid: u64) -> u64 {
            std::fs::read_to_string(format!("/proc/self/task/{tid}/status"))
                .unwrap()
                .lines()
                .find_map(|l| {
                    l.strip_prefix("voluntary_ctxt_switches:")?
                        .trim()
                        .parse()
                        .ok()
                })
                .unwrap()
        }
        fn sleeping(tid: u64) -> bool {
            std::fs::read_to_string(format!("/proc/self/task/{tid}/stat"))
                .ok()
                .and_then(|s| Some(s.rsplit_once(')')?.1.split_whitespace().next()? == "S"))
                .unwrap_or(false)
        }
        let tid = loop {
            let tid = watcher.watcher_tid.load(Ordering::Acquire);
            if tid != 0 && sleeping(tid) {
                break tid;
            }
            thread::yield_now();
        };
        let before = vol_ctxt(tid);
        let gate = (Mutex::new(()), std::sync::Condvar::new());
        let _ = gate
            .1
            .wait_timeout(gate.0.lock().unwrap(), Duration::from_millis(200));
        vol_ctxt(tid) - before
    }

    #[test]
    fn watch_links_enforces_monotonic_link_ver_and_recovers_after_socket_appears() {
        let dir = scratch("mono");
        let sock_path = dir.join("stream.sock");
        let (watcher, events) = start(&sock_path);

        // 1. No socket: the watcher parks in the kernel with no idle wakeups.
        #[cfg(target_os = "linux")]
        assert_eq!(idle_wakeups(&watcher), 0, "absent socket: no idle wakeups");

        // 2. The socket appears: the watcher connects without a timer.
        // Bound and listening before it appears, as rmuxai publishes it: a watcher refused
        // between bind and listen would have no later change to wait for.
        let unpublished = dir.join("stream.sock~");
        let listener = UnixListener::bind(&unpublished).unwrap();
        std::fs::rename(&unpublished, &sock_path).unwrap();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            assert_eq!(read_request(&s).trim(), r#"{"op":"watch_links"}"#);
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
            done_rx.recv().unwrap();
        });

        let collected: Vec<BusLinkEvent> = (0..3).map(|_| events.recv().unwrap()).collect();
        assert_eq!(
            collected,
            vec![
                BusLinkEvent::Bus { up: true },
                BusLinkEvent::HostLink {
                    host: "peer-a".into(),
                    up: true,
                },
                // The stale ver 3 and the repeated ver 5 are dropped.
                BusLinkEvent::HostLink {
                    host: "peer-a".into(),
                    up: false,
                },
            ],
        );

        // 3. Connected: parked in a blocking read, no idle wakeups.
        #[cfg(target_os = "linux")]
        assert_eq!(idle_wakeups(&watcher), 0, "connected: no idle wakeups");

        drop(watcher);
        done_tx.send(()).unwrap();
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watcher_redials_once_immediately_after_serving_eof_with_same_inode() {
        let dir = scratch("r8");
        let sock_path = dir.join("stream.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let (drop_first_tx, drop_first_rx) = mpsc::channel::<()>();
        let (hold_tx, hold_rx) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut s1, _) = listener.accept().unwrap();
            read_request(&s1);
            s1.write_all(b"{\"ev\":\"bus\",\"up\":true}\n").unwrap();
            drop_first_rx.recv().unwrap();
            drop(s1);
            let (mut s2, _) = listener.accept().unwrap();
            read_request(&s2);
            s2.write_all(
                b"{\"ev\":\"bus\",\"up\":true}\n{\"ev\":\"link\",\"host\":\"peer-a\",\"up\":true,\"ver\":1}\n",
            )
            .unwrap();
            hold_rx.recv().unwrap();
        });

        let (watcher, events) = start(&sock_path);
        assert_eq!(events.recv().unwrap(), BusLinkEvent::Bus { up: true });
        drop_first_tx.send(()).unwrap();
        assert_eq!(events.recv().unwrap(), BusLinkEvent::Bus { up: false });
        assert_eq!(events.recv().unwrap(), BusLinkEvent::Bus { up: true });
        assert!(matches!(
            events.recv().unwrap(),
            BusLinkEvent::HostLink { ref host, up: true, .. } if host == "peer-a"
        ));
        drop(watcher);
        hold_tx.send(()).unwrap();
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watcher_caps_immediate_redial_after_greeting_eof_without_spinning() {
        // A socket that greets and closes at once, over and over, gets one immediate redial
        // (two dials) and then the watcher parks until the socket changes.
        let dir = scratch("h1");
        let sock_path = dir.join("stream.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let (dial_tx, dial_rx) = mpsc::channel::<usize>();
        let server = thread::spawn(move || {
            for n in 1.. {
                let (mut s, _) = listener.accept().unwrap();
                if read_request(&s).is_empty() {
                    return; // the test's own wake-up connection
                }
                let _ = s.write_all(b"{\"ev\":\"bus\",\"up\":true}\n");
                drop(s);
                let _ = dial_tx.send(n);
            }
        });

        let (watcher, _events) = start(&sock_path);
        assert_eq!(dial_rx.recv().unwrap(), 1);
        assert_eq!(dial_rx.recv().unwrap(), 2);
        #[cfg(target_os = "linux")]
        assert_eq!(idle_wakeups(&watcher), 0, "parked after two dials");
        assert_eq!(dial_rx.try_recv(), Err(mpsc::TryRecvError::Empty));

        drop(watcher);
        drop(UnixStream::connect(&sock_path).unwrap());
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watch_links_rejects_oversized_line_without_unbounded_allocation() {
        let mut buf = Vec::new();
        let exact = format!("{}\n", "a".repeat(MAX_PREAMBLE_LINE));
        let mut cursor = io::Cursor::new(exact.as_bytes());
        assert_eq!(
            read_line_bounded(&mut cursor, &mut buf, MAX_PREAMBLE_LINE).unwrap(),
            MAX_PREAMBLE_LINE + 1
        );
        assert_eq!(buf.len(), MAX_PREAMBLE_LINE);

        let too_big = format!("{}\n", "b".repeat(MAX_PREAMBLE_LINE + 1));
        let mut cursor2 = io::Cursor::new(too_big.as_bytes());
        let err = read_line_bounded(&mut cursor2, &mut buf, MAX_PREAMBLE_LINE)
            .expect_err("oversized line must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
