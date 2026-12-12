//! Background Unix-socket newline-delimited JSON `ControlPort` server.
//!
//! Routes [`ControlRequest`]s into the host event loop via channel + wake callback,
//! streams [`WmEvent`]s to `SubscribeEvents` clients, and cleans up its socket path on drop.
//!
//! All I/O waits use `poll(2)` with a non-blocking `O_CLOEXEC` self-pipe for instant shutdown
//! and subscriber notification (zero polling timers, zero sleep loops). Every incoming peer is
//! verified against the expected UID (`SO_PEERCRED` on Linux, `getpeereid` on macOS/BSD), and
//! binding is serialized by an advisory `flock` on `<socket>.lock`.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use glyph_port::{
    decode_request, encode_line, ControlCommand, ControlRequest, ControlResponse, WmEvent,
    CONTROL_VERSION,
};
use glyph_wm::WmState;

const REQUEST_REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound on a stalled socket write into a non-reading client (syscall bound, not a timer).
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum inbound NDJSON line length (1 MiB, accommodating inline WGSL shaders and config patches).
pub const MAX_LINE_BYTES: usize = 1024 * 1024;
/// Maximum outbound serialized NDJSON reply length (16 MiB).
pub const MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;
const SUB_QUEUE_CAP: usize = 256;
const MAX_CONCURRENT_CLIENTS: usize = 32;

static NEXT_SUBSCRIBER_ID: AtomicU64 = AtomicU64::new(1);

/// One decoded [`ControlRequest`] awaiting execution on the host event loop.
pub struct PendingControlRequest {
    pub request: ControlRequest,
    pub reply_tx: mpsc::Sender<ControlResponse>,
}

impl PendingControlRequest {
    /// Send the completed [`ControlResponse`] back to the waiting client thread.
    pub fn respond(self, response: ControlResponse) {
        let _ = self.reply_tx.send(response);
    }
}

struct SubscriberEntry {
    id: u64,
    tx: mpsc::SyncSender<String>,
    wake_wr: OwnedFd,
}

/// Removes a `SubscribeEvents` entry immediately when its client thread exits (even while idle
/// with zero `broadcast_event` calls) so `OwnedFd`s never leak.
struct SubscriberGuard {
    id: u64,
    subscribers: Arc<Mutex<Vec<SubscriberEntry>>>,
    #[cfg(test)]
    on_prune: Option<mpsc::Sender<()>>,
}

impl Drop for SubscriberGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.subscribers.lock() {
            guard.retain(|sub| sub.id != self.id);
        }
        #[cfg(test)]
        if let Some(tx) = &self.on_prune {
            let _ = tx.send(());
        }
    }
}

/// Releases a `MAX_CONCURRENT_CLIENTS` slot unconditionally on thread exit or unwind and wakes
/// `accept_loop` via `client_done_wr` so paused EMFILE listeners re-arm without timers.
struct ClientSlotGuard {
    active_clients: Arc<AtomicUsize>,
    client_done_wr: Arc<OwnedFd>,
}

impl Drop for ClientSlotGuard {
    fn drop(&mut self) {
        self.active_clients.fetch_sub(1, Ordering::AcqRel);
        signal_pipe(self.client_done_wr.as_raw_fd());
    }
}

/// Unlinks a freshly bound socket path if setup fails before `ControlServer` takes ownership.
struct BindUnlinkGuard<'a> {
    path: &'a Path,
    armed: bool,
}

impl Drop for BindUnlinkGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(self.path);
        }
    }
}

/// Threaded Unix-socket `ControlPort` server with automatic socket cleanup on drop.
pub struct ControlServer {
    socket_path: PathBuf,
    bound_inode: Option<(u64, u64)>,
    shutdown: Arc<AtomicBool>,
    accept_alive: Arc<AtomicBool>,
    accept_paused: Arc<AtomicBool>,
    shutdown_wr: Option<OwnedFd>,
    rearm_wr: Arc<OwnedFd>,
    requests_rx: Option<mpsc::Receiver<PendingControlRequest>>,
    subscribers: Arc<Mutex<Vec<SubscriberEntry>>>,
    #[cfg(test)]
    sub_prune_tx: Arc<Mutex<Option<mpsc::Sender<()>>>>,
    accept_thread: Option<JoinHandle<()>>,
    /// Advisory exclusive `flock` on `<socket>.lock`, held until after `Drop` unlinks `socket_path`.
    _lock_file: File,
}

fn current_euid() -> u32 {
    // SAFETY: POSIX `geteuid` takes no arguments, reads kernel credentials, and cannot fail.
    unsafe { libc::geteuid() }
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> std::io::Result<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `stream` owns an open Unix domain socket fd, `cred` is writable storage of
    // `len` bytes, and `len` is validated after `getsockopt` returns 0.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast::<libc::c_void>(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if len as usize != std::mem::size_of::<libc::ucred>() {
        return Err(std::io::Error::other("unexpected SO_PEERCRED length"));
    }
    Ok(cred.uid)
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
))]
fn peer_uid(stream: &UnixStream) -> std::io::Result<u32> {
    let mut euid: libc::uid_t = 0;
    let mut egid: libc::gid_t = 0;
    // SAFETY: `stream` owns an open Unix domain socket fd, and `&mut euid`/`&mut egid` are
    // valid aligned out-pointers for `getpeereid`.
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(euid)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
)))]
fn peer_uid(_stream: &UnixStream) -> std::io::Result<u32> {
    Err(std::io::Error::new(
        ErrorKind::Unsupported,
        "peer UID verification is not supported on this platform",
    ))
}

fn verify_peer_uid(stream: &UnixStream, expected_uid: u32) -> std::io::Result<()> {
    let actual = peer_uid(stream)?;
    if actual != expected_uid {
        return Err(std::io::Error::new(
            ErrorKind::PermissionDenied,
            format!("control peer uid {actual} does not match expected uid {expected_uid}"),
        ));
    }
    Ok(())
}

fn make_nonblocking_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `fds` is a valid 2-element `c_int` array for atomic `pipe2(2)`.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: Both descriptors are newly created and uniquely owned here.
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: `fds` is a valid 2-element `c_int` array for `pipe(2)`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `fds[0]` is a newly created pipe descriptor uniquely owned here.
        let rd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: `fds[1]` is a newly created pipe descriptor uniquely owned here.
        let wr = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        for fd in [rd.as_raw_fd(), wr.as_raw_fd()] {
            // SAFETY: `fd` is a live descriptor owned by `rd`/`wr`.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `fd` is live and `F_SETFL` sets `O_NONBLOCK`.
            if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `fd` is live and `F_GETFD` reads descriptor flags.
            let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if fd_flags < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `fd` is live and `F_SETFD` sets `FD_CLOEXEC`.
            if unsafe { libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) } < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok((rd, wr))
    }
}

fn signal_pipe(fd: RawFd) {
    let byte: u8 = 1;
    // SAFETY: `fd` is a live non-blocking pipe write descriptor and `&byte` is 1 readable byte.
    unsafe {
        let _ = libc::write(fd, (&byte as *const u8).cast::<libc::c_void>(), 1);
    }
}

fn drain_pipe(fd: RawFd) {
    let mut buf = [0u8; 64];
    loop {
        // SAFETY: `fd` is a live non-blocking pipe read descriptor and `buf` is writable.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n > 0 {
            continue;
        }
        if n < 0 && std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
            continue;
        }
        break;
    }
}

fn lock_file_path(socket_path: &Path) -> PathBuf {
    let mut os = socket_path.as_os_str().to_owned();
    os.push(".lock");
    PathBuf::from(os)
}

fn acquire_socket_lock(socket_path: &Path) -> Result<File, String> {
    let lock_path = lock_file_path(socket_path);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(&lock_path)
        .map_err(|e| format!("failed opening control lock {}: {e}", lock_path.display()))?;
    let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));

    loop {
        // SAFETY: `file` owns an open descriptor and `LOCK_EX | LOCK_NB` is a valid `flock` op.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(file);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == ErrorKind::Interrupted {
            continue;
        }
        if err.kind() == ErrorKind::WouldBlock {
            return Err(format!(
                "control socket already has an active listener (lock held at {})",
                lock_path.display()
            ));
        }
        return Err(format!("failed locking {}: {err}", lock_path.display()));
    }
}

impl ControlServer {
    /// Bind a Unix-domain socket at `socket_path` and start accepting NDJSON control clients
    /// belonging to the current effective UID (`geteuid()`).
    pub fn bind(
        socket_path: impl AsRef<Path>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        Self::bind_with_expected_uid(socket_path, wake, current_euid())
    }

    /// Bind a Unix-domain socket at `socket_path` requiring every peer's UID to match
    /// `expected_uid` (crate-internal so unit tests can verify foreign-UID rejection without root).
    pub(crate) fn bind_with_expected_uid(
        socket_path: impl AsRef<Path>,
        wake: Arc<dyn Fn() + Send + Sync>,
        expected_uid: u32,
    ) -> Result<Self, String> {
        let socket_path = socket_path.as_ref().to_path_buf();
        if let Some(parent) = socket_path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    format!(
                        "failed creating control socket parent dir {}: {e}",
                        parent.display()
                    )
                })?;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }

        // Reject an existing non-socket before touching `<socket>.lock` so we do not create a
        // lock file beside an unrelated regular file or symlink.
        if let Ok(meta) = std::fs::symlink_metadata(&socket_path) {
            if !meta.file_type().is_socket() {
                return Err(format!(
                    "refusing to replace non-socket path at {}",
                    socket_path.display()
                ));
            }
        }

        let lock_file = acquire_socket_lock(&socket_path)?;

        match std::fs::symlink_metadata(&socket_path) {
            Ok(meta) => {
                if !meta.file_type().is_socket() {
                    return Err(format!(
                        "refusing to replace non-socket path at {}",
                        socket_path.display()
                    ));
                }
                match UnixStream::connect(&socket_path) {
                    Ok(_) => {
                        return Err(format!(
                            "control socket already has an active listener at {}",
                            socket_path.display()
                        ));
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::ConnectionRefused | ErrorKind::NotFound
                        ) =>
                    {
                        std::fs::remove_file(&socket_path).map_err(|rm| {
                            format!(
                                "failed removing stale control socket {}: {rm}",
                                socket_path.display()
                            )
                        })?;
                    }
                    Err(e) => {
                        return Err(format!(
                            "refusing to unlink control socket {} (probe error: {e})",
                            socket_path.display()
                        ));
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "failed inspecting control socket path {}: {e}",
                    socket_path.display()
                ));
            }
        }

        let listener = UnixListener::bind(&socket_path).map_err(|e| {
            format!(
                "failed binding control socket {}: {e}",
                socket_path.display()
            )
        })?;
        let mut unlink_guard = BindUnlinkGuard {
            path: &socket_path,
            armed: true,
        };
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600)).map_err(
            |e| {
                format!(
                    "failed setting 0o600 permissions on control socket {}: {e}",
                    socket_path.display()
                )
            },
        )?;
        let bound_inode = std::fs::symlink_metadata(&socket_path)
            .ok()
            .map(|m| (m.dev(), m.ino()));
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("failed setting control listener nonblocking: {e}"))?;

        let (shutdown_rd, shutdown_wr) = make_nonblocking_pipe()
            .map_err(|e| format!("failed creating control shutdown pipe: {e}"))?;
        let shutdown_rd = Arc::new(shutdown_rd);
        let (client_done_rd, client_done_wr) = make_nonblocking_pipe()
            .map_err(|e| format!("failed creating control client-done pipe: {e}"))?;
        let client_done_wr = Arc::new(client_done_wr);

        let shutdown = Arc::new(AtomicBool::new(false));
        let accept_alive = Arc::new(AtomicBool::new(true));
        let accept_paused = Arc::new(AtomicBool::new(false));
        let active_clients = Arc::new(AtomicUsize::new(0));
        let (requests_tx, requests_rx) = mpsc::channel::<PendingControlRequest>();
        let subscribers: Arc<Mutex<Vec<SubscriberEntry>>> = Arc::new(Mutex::new(Vec::new()));
        #[cfg(test)]
        let sub_prune_tx: Arc<Mutex<Option<mpsc::Sender<()>>>> = Arc::new(Mutex::new(None));

        let shutdown_bg = Arc::clone(&shutdown);
        let alive_bg = Arc::clone(&accept_alive);
        let paused_bg = Arc::clone(&accept_paused);
        let rearm_wr = Arc::clone(&client_done_wr);
        let subs_bg = Arc::clone(&subscribers);
        #[cfg(test)]
        let prune_bg = Arc::clone(&sub_prune_tx);
        let accept_thread = thread::Builder::new()
            .name("glyph-host-control-accept".to_owned())
            .spawn(move || {
                accept_loop(
                    listener,
                    shutdown_rd,
                    client_done_rd,
                    client_done_wr,
                    shutdown_bg,
                    alive_bg,
                    paused_bg,
                    expected_uid,
                    active_clients,
                    requests_tx,
                    subs_bg,
                    #[cfg(test)]
                    prune_bg,
                    wake,
                );
            })
            .map_err(|e| format!("failed spawning control accept thread: {e}"))?;

        unlink_guard.armed = false;
        drop(unlink_guard);
        log::info!(
            "glyph-host: ControlPort listening on {}",
            socket_path.display()
        );

        Ok(Self {
            socket_path,
            bound_inode,
            shutdown,
            accept_alive,
            accept_paused,
            shutdown_wr: Some(shutdown_wr),
            rearm_wr,
            requests_rx: Some(requests_rx),
            subscribers,
            #[cfg(test)]
            sub_prune_tx,
            accept_thread: Some(accept_thread),
            _lock_file: lock_file,
        })
    }

    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Whether the background accept thread is still running.
    #[must_use]
    pub fn is_accepting(&self) -> bool {
        self.accept_alive.load(Ordering::Acquire)
    }

    fn rearm_if_paused(&self) {
        if self.accept_paused.swap(false, Ordering::AcqRel) {
            signal_pipe(self.rearm_wr.as_raw_fd());
        }
    }

    #[cfg(test)]
    fn subscriber_count(&self) -> usize {
        self.subscribers.lock().map(|g| g.len()).unwrap_or(0)
    }

    #[cfg(test)]
    fn install_sub_prune_notifier(&self) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel();
        if let Ok(mut g) = self.sub_prune_tx.lock() {
            *g = Some(tx);
        }
        rx
    }

    /// Non-blockingly drain all pending control requests queued since the last drain.
    pub fn drain_requests(&self) -> Vec<PendingControlRequest> {
        self.rearm_if_paused();
        let mut out = Vec::new();
        if let Some(rx) = self.requests_rx.as_ref() {
            while let Ok(req) = rx.try_recv() {
                out.push(req);
            }
        }
        out
    }

    /// Block for one pending request (useful for dedicated responders and unit tests).
    pub fn recv_request(&self) -> Result<PendingControlRequest, mpsc::RecvError> {
        self.rearm_if_paused();
        self.requests_rx
            .as_ref()
            .ok_or(mpsc::RecvError)
            .and_then(mpsc::Receiver::recv)
    }

    /// Broadcast one [`WmEvent`] to all active `SubscribeEvents` clients, waking each client's
    /// `poll(2)` loop immediately and pruning closed or full streams.
    pub fn broadcast_event(&self, event: &WmEvent) {
        self.rearm_if_paused();
        let Ok(line) = encode_line(event) else {
            return;
        };
        let Ok(mut subs) = self.subscribers.lock() else {
            return;
        };
        subs.retain(|sub| {
            if sub.tx.try_send(line.clone()).is_ok() {
                signal_pipe(sub.wake_wr.as_raw_fd());
                true
            } else {
                false
            }
        });
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        // Write 1 byte and close the write end without draining `shutdown_rd` so every thread
        // polling `shutdown_rd` wakes immediately (level-triggered POLLIN | POLLHUP).
        if let Some(wr) = self.shutdown_wr.take() {
            signal_pipe(wr.as_raw_fd());
            drop(wr);
        }
        // Wake and drop all event subscriber channels so streaming client threads exit promptly.
        if let Ok(mut subs) = self.subscribers.lock() {
            for sub in subs.drain(..) {
                signal_pipe(sub.wake_wr.as_raw_fd());
            }
        }
        // Drop `requests_rx` BEFORE joining `accept_thread` so any client thread that just sent a
        // request (or attempts to send one) observes `Disconnected` immediately instead of waiting
        // up to `REQUEST_REPLY_TIMEOUT` (10 s).
        drop(self.requests_rx.take());
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        if let Some(expected) = self.bound_inode {
            if let Ok(meta) = std::fs::symlink_metadata(&self.socket_path) {
                if (meta.dev(), meta.ino()) == expected {
                    let _ = std::fs::remove_file(&self.socket_path);
                }
            }
        }
    }
}

fn open_reserve_fd() -> Option<OwnedFd> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC)
        .open("/dev/null")
        .ok()
        .map(OwnedFd::from)
}

fn is_fatal_listener_error(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK)
    )
}

fn is_transient_peer_accept_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
    ) || matches!(
        err.raw_os_error(),
        Some(libc::ECONNABORTED | libc::ECONNRESET | libc::EPROTO)
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "accept_loop owns the listener, shutdown/client-done pipes, credentials policy, and shared channels"
)]
fn accept_loop(
    listener: UnixListener,
    shutdown_rd: Arc<OwnedFd>,
    client_done_rd: OwnedFd,
    client_done_wr: Arc<OwnedFd>,
    shutdown: Arc<AtomicBool>,
    accept_alive: Arc<AtomicBool>,
    accept_paused: Arc<AtomicBool>,
    expected_uid: u32,
    active_clients: Arc<AtomicUsize>,
    requests_tx: mpsc::Sender<PendingControlRequest>,
    subscribers: Arc<Mutex<Vec<SubscriberEntry>>>,
    #[cfg(test)] sub_prune_tx: Arc<Mutex<Option<mpsc::Sender<()>>>>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let mut clients: Vec<JoinHandle<()>> = Vec::new();
    let mut reserve_fd: Option<OwnedFd> = open_reserve_fd();
    let mut resource_warned = false;
    let mut listener_paused = false;
    let mut fds = [
        libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: shutdown_rd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: client_done_rd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];

    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        // When FDs/buffers are temporarily exhausted and no reserve FD could be reopened, pause
        // polling the listener (0 events) instead of exiting or busy-spinning; `client_done_rd`
        // wakes this loop as soon as any client exits and frees FDs.
        fds[0].events = if listener_paused { 0 } else { libc::POLLIN };
        fds[0].revents = 0;
        fds[1].revents = 0;
        fds[2].revents = 0;
        // SAFETY: `fds` points to 3 valid `pollfd` structs holding live file descriptors;
        // timeout `-1` sleeps in the kernel with zero timer wakeups.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 3, -1) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            log::error!("glyph-host: control accept thread exiting on poll error: {err}");
            break;
        }
        if fds[1].revents != 0 || shutdown.load(Ordering::Acquire) {
            break;
        }
        if fds[2].revents != 0 {
            drain_pipe(client_done_rd.as_raw_fd());
            clients.retain(|h| !h.is_finished());
            if reserve_fd.is_none() {
                reserve_fd = open_reserve_fd();
            }
            if listener_paused {
                listener_paused = false;
                accept_paused.store(false, Ordering::Release);
                resource_warned = false;
            }
        }
        if fds[0].revents & (libc::POLLERR | libc::POLLNVAL | libc::POLLHUP) != 0 {
            log::error!(
                "glyph-host: control accept thread exiting on listener revents=0x{:x}",
                fds[0].revents
            );
            break;
        }
        if listener_paused || fds[0].revents & libc::POLLIN == 0 {
            continue;
        }

        // Drain all queued incoming connections until EAGAIN / WouldBlock.
        let mut fatal_listener = false;
        loop {
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    resource_warned = false;
                    if reserve_fd.is_none() {
                        reserve_fd = open_reserve_fd();
                    }
                    if shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    if let Err(err) = verify_peer_uid(&stream, expected_uid) {
                        log::warn!("glyph-host: rejecting unauthorized control peer: {err}");
                        let _ = stream.shutdown(Shutdown::Both);
                        continue;
                    }
                    if stream.set_nonblocking(true).is_err() {
                        let _ = stream.shutdown(Shutdown::Both);
                        continue;
                    }
                    if active_clients.fetch_add(1, Ordering::AcqRel) >= MAX_CONCURRENT_CLIENTS {
                        active_clients.fetch_sub(1, Ordering::AcqRel);
                        let mut s = stream;
                        let _ = write_response(
                            &mut s,
                            shutdown_rd.as_raw_fd(),
                            &shutdown,
                            &ControlResponse::err(0, "too many concurrent control clients"),
                        );
                        let _ = s.shutdown(Shutdown::Both);
                        continue;
                    }

                    // Reap finished client threads so handles never accumulate.
                    clients.retain(|h| !h.is_finished());

                    let req_tx = requests_tx.clone();
                    let subs = Arc::clone(&subscribers);
                    let wake_client = Arc::clone(&wake);
                    let shutdown_client = Arc::clone(&shutdown);
                    let shutdown_rd_client = Arc::clone(&shutdown_rd);
                    let slot_guard = ClientSlotGuard {
                        active_clients: Arc::clone(&active_clients),
                        client_done_wr: Arc::clone(&client_done_wr),
                    };
                    #[cfg(test)]
                    let prune_client = Arc::clone(&sub_prune_tx);
                    match thread::Builder::new()
                        .name("glyph-host-control-client".to_owned())
                        .spawn(move || {
                            let _slot_guard = slot_guard;
                            handle_client(
                                stream,
                                shutdown_rd_client,
                                shutdown_client,
                                req_tx,
                                subs,
                                #[cfg(test)]
                                prune_client,
                                wake_client,
                            );
                        }) {
                        Ok(handle) => clients.push(handle),
                        Err(_) => {
                            // `slot_guard` was not moved into a thread; its Drop releases the slot.
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if is_transient_peer_accept_error(&e) => continue,
                Err(e) if matches!(e.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) => {
                    clients.retain(|h| !h.is_finished());
                    if !resource_warned {
                        log::warn!("glyph-host: control accept descriptor exhaustion ({e})");
                        resource_warned = true;
                    }
                    // Reserve-fd pattern: drop our spare fd, accept and shut down one queued
                    // connection, then try opening `/dev/null` while still holding `s`. If FDs
                    // are still exhausted, keep the already-owned shut-down socket `s` as our
                    // spare fd so concurrent threads cannot steal the reserve slot. If no spare
                    // fd exists at all, unconditionally pause listener POLLIN until a client exits
                    // or the main loop wakes (`rearm_if_paused`), preventing any 100% CPU spin.
                    if let Some(spare) = reserve_fd.take() {
                        drop(spare);
                        match listener.accept() {
                            Ok((s, _)) => {
                                let _ = s.shutdown(Shutdown::Both);
                                reserve_fd =
                                    Some(open_reserve_fd().unwrap_or_else(|| OwnedFd::from(s)));
                            }
                            Err(_) => {
                                reserve_fd = open_reserve_fd();
                            }
                        }
                    }
                    if reserve_fd.is_none() {
                        listener_paused = true;
                        accept_paused.store(true, Ordering::Release);
                    }
                    break;
                }
                Err(e) if is_fatal_listener_error(&e) => {
                    if !shutdown.load(Ordering::Acquire) {
                        log::error!(
                            "glyph-host: control listener fatal error ({e}); stopping accept loop"
                        );
                    }
                    fatal_listener = true;
                    break;
                }
                Err(e) => {
                    // Transient resource/policy errors (e.g. ENOMEM/ENOBUFS/EPERM): log once and
                    // pause listener POLLIN until a client exits or the main loop wakes, rather
                    // than spinning at 100% CPU or permanently killing the control port.
                    if shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    if !resource_warned {
                        log::warn!("glyph-host: transient control accept error ({e})");
                        resource_warned = true;
                    }
                    listener_paused = true;
                    accept_paused.store(true, Ordering::Release);
                    break;
                }
            }
        }
        if fatal_listener {
            break;
        }
    }

    accept_alive.store(false, Ordering::Release);
    // Only join client threads when `ControlServer::drop` has signalled shutdown (so a fatal
    // listener error never blocks inside `join()` waiting on long-lived subscribers).
    if shutdown.load(Ordering::Acquire) {
        for handle in clients.drain(..) {
            let _ = handle.join();
        }
    }
}

enum LineRead {
    Line(String),
    Eof,
    Shutdown,
    TooLong,
    Err,
}

fn read_line_nonblocking(
    stream: &mut UnixStream,
    shutdown_rd: RawFd,
    shutdown: &AtomicBool,
    pending: &mut Vec<u8>,
    max_bytes: usize,
) -> LineRead {
    let mut chunk = [0u8; 8192];
    let mut scanned = 0usize;
    loop {
        if let Some(rel) = pending[scanned..].iter().position(|&b| b == b'\n') {
            let take = scanned + rel + 1;
            if take > max_bytes {
                pending.clear();
                return LineRead::TooLong;
            }
            let raw: Vec<u8> = pending.drain(..take).collect();
            return match String::from_utf8(raw) {
                Ok(s) => LineRead::Line(s),
                Err(_) => LineRead::Err,
            };
        }
        scanned = pending.len();
        if pending.len() > max_bytes {
            pending.clear();
            return LineRead::TooLong;
        }
        if shutdown.load(Ordering::Acquire) {
            return LineRead::Shutdown;
        }

        let mut fds = [
            libc::pollfd {
                fd: stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: shutdown_rd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `fds` points to 2 valid `pollfd` structs holding live file descriptors.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            return LineRead::Err;
        }
        if fds[1].revents != 0 || shutdown.load(Ordering::Acquire) {
            return LineRead::Shutdown;
        }
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            match stream.read(&mut chunk) {
                Ok(0) => {
                    if pending.is_empty() {
                        return LineRead::Eof;
                    }
                    if pending.len() > max_bytes {
                        pending.clear();
                        return LineRead::TooLong;
                    }
                    let raw = std::mem::take(pending);
                    return match String::from_utf8(raw) {
                        Ok(s) => LineRead::Line(s),
                        Err(_) => LineRead::Err,
                    };
                }
                Ok(n) => {
                    pending.extend_from_slice(&chunk[..n]);
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                    continue;
                }
                Err(_) => return LineRead::Err,
            }
        } else if fds[0].revents & libc::POLLNVAL != 0 {
            return LineRead::Err;
        }
    }
}

fn write_all_interruptible(
    stream: &mut UnixStream,
    shutdown_rd: RawFd,
    shutdown: &AtomicBool,
    mut bytes: &[u8],
) -> std::io::Result<()> {
    let deadline = Instant::now() + CLIENT_WRITE_TIMEOUT;
    while !bytes.is_empty() {
        if shutdown.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                ErrorKind::BrokenPipe,
                "control server shutting down",
            ));
        }
        match stream.write(bytes) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    ErrorKind::WriteZero,
                    "short zero write to control client",
                ));
            }
            Ok(n) => {
                bytes = &bytes[n..];
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(std::io::Error::new(
                        ErrorKind::TimedOut,
                        "control client write timed out",
                    ));
                }
                let rem_ms = deadline
                    .saturating_duration_since(now)
                    .as_millis()
                    .clamp(1, i32::MAX as u128) as libc::c_int;
                let mut fds = [
                    libc::pollfd {
                        fd: stream.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: shutdown_rd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                // SAFETY: `fds` points to 2 valid `pollfd` structs holding live file descriptors.
                let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, rem_ms) };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                if rc == 0 {
                    return Err(std::io::Error::new(
                        ErrorKind::TimedOut,
                        "control client write timed out",
                    ));
                }
                if fds[1].revents != 0 || shutdown.load(Ordering::Acquire) {
                    return Err(std::io::Error::new(
                        ErrorKind::BrokenPipe,
                        "control server shutting down",
                    ));
                }
                if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                    return Err(std::io::Error::new(
                        ErrorKind::BrokenPipe,
                        "control client disconnected during write",
                    ));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn handle_client(
    mut stream: UnixStream,
    shutdown_rd: Arc<OwnedFd>,
    shutdown: Arc<AtomicBool>,
    requests_tx: mpsc::Sender<PendingControlRequest>,
    subscribers: Arc<Mutex<Vec<SubscriberEntry>>>,
    #[cfg(test)] sub_prune_tx: Arc<Mutex<Option<mpsc::Sender<()>>>>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let mut pending: Vec<u8> = Vec::new();

    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let line = match read_line_nonblocking(
            &mut stream,
            shutdown_rd.as_raw_fd(),
            &shutdown,
            &mut pending,
            MAX_LINE_BYTES,
        ) {
            LineRead::Line(s) => s,
            LineRead::Eof | LineRead::Shutdown | LineRead::Err => break,
            LineRead::TooLong => {
                let _ = write_response(
                    &mut stream,
                    shutdown_rd.as_raw_fd(),
                    &shutdown,
                    &ControlResponse::err(0, "control request exceeds maximum line length"),
                );
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }

        let request = match decode_request(&line) {
            Ok(req) => req,
            Err(err) => {
                let resp = ControlResponse::err(0, format!("invalid control request: {err}"));
                if write_response(&mut stream, shutdown_rd.as_raw_fd(), &shutdown, &resp).is_err() {
                    break;
                }
                continue;
            }
        };

        if matches!(request.command, ControlCommand::SubscribeEvents) {
            let Ok((sub_wake_rd, sub_wake_wr)) = make_nonblocking_pipe() else {
                break;
            };
            let (ev_tx, ev_rx) = mpsc::sync_channel::<String>(SUB_QUEUE_CAP);
            let sub_id = NEXT_SUBSCRIBER_ID.fetch_add(1, Ordering::Relaxed);
            {
                let Ok(mut guard) = subscribers.lock() else {
                    break;
                };
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                guard.push(SubscriberEntry {
                    id: sub_id,
                    tx: ev_tx,
                    wake_wr: sub_wake_wr,
                });
            }
            // Ensures this subscriber's entry + `OwnedFd` are removed immediately on disconnect
            // even while the compositor is idle with zero `broadcast_event` calls.
            #[cfg(test)]
            let on_prune = sub_prune_tx.lock().ok().and_then(|g| g.clone());
            let _sub_guard = SubscriberGuard {
                id: sub_id,
                subscribers,
                #[cfg(test)]
                on_prune,
            };

            // Register BEFORE writing the ack so any event broadcast immediately after the client
            // receives `{"subscribed": true}` is guaranteed to be captured in `ev_rx`.
            let ack = ControlResponse::ok(
                request.id,
                serde_json::json!({
                    "subscribed": true,
                    "version": CONTROL_VERSION,
                }),
            );
            if write_response(&mut stream, shutdown_rd.as_raw_fd(), &shutdown, &ack).is_err() {
                break;
            }

            run_subscriber_loop(&mut stream, &shutdown_rd, &shutdown, &sub_wake_rd, ev_rx);
            break;
        }

        let req_id = request.id;
        let (reply_tx, reply_rx) = mpsc::channel::<ControlResponse>();
        if requests_tx
            .send(PendingControlRequest { request, reply_tx })
            .is_err()
        {
            let _ = write_response(
                &mut stream,
                shutdown_rd.as_raw_fd(),
                &shutdown,
                &ControlResponse::err(req_id, "host shutting down"),
            );
            break;
        }
        wake();

        let response = match reply_rx.recv_timeout(REQUEST_REPLY_TIMEOUT) {
            Ok(resp) => resp,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                ControlResponse::err(req_id, "host shutting down")
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                ControlResponse::err(req_id, "host timed out handling control request")
            }
        };
        if write_response(&mut stream, shutdown_rd.as_raw_fd(), &shutdown, &response).is_err() {
            break;
        }
    }
}

fn run_subscriber_loop(
    stream: &mut UnixStream,
    shutdown_rd: &OwnedFd,
    shutdown: &AtomicBool,
    sub_wake_rd: &OwnedFd,
    ev_rx: mpsc::Receiver<String>,
) {
    let mut fds = [
        libc::pollfd {
            fd: sub_wake_rd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: shutdown_rd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];

    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let mut done = false;
        loop {
            if shutdown.load(Ordering::Acquire) {
                done = true;
                break;
            }
            match ev_rx.try_recv() {
                Ok(ev_line) => {
                    if write_all_interruptible(
                        stream,
                        shutdown_rd.as_raw_fd(),
                        shutdown,
                        ev_line.as_bytes(),
                    )
                    .is_err()
                    {
                        done = true;
                        break;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    done = true;
                    break;
                }
            }
        }
        if done {
            break;
        }

        fds[0].revents = 0;
        fds[1].revents = 0;
        fds[2].revents = 0;
        // SAFETY: `fds` points to 3 valid `pollfd` structs holding live file descriptors;
        // timeout `-1` sleeps without timers until an event, peer disconnect, or shutdown fires.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 3, -1) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if fds[1].revents != 0 || shutdown.load(Ordering::Acquire) {
            break;
        }
        if fds[0].revents != 0 {
            drain_pipe(sub_wake_rd.as_raw_fd());
        }
        if fds[2].revents != 0 {
            if fds[2].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                break;
            }
            let mut discard = [0u8; 256];
            match stream.read(&mut discard) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(_) => break,
            }
        }
    }
}

fn write_response(
    stream: &mut UnixStream,
    shutdown_rd: RawFd,
    shutdown: &AtomicBool,
    resp: &ControlResponse,
) -> std::io::Result<()> {
    let encoded = encode_line(resp).map_err(std::io::Error::other)?;
    let payload = if encoded.len() > MAX_REPLY_BYTES {
        encode_line(&ControlResponse::err(
            resp.id,
            format!("control response exceeds {MAX_REPLY_BYTES}-byte limit"),
        ))
        .map_err(std::io::Error::other)?
    } else {
        encoded
    };
    write_all_interruptible(stream, shutdown_rd, shutdown, payload.as_bytes())
}

/// Handle pure-WM `ControlCommand`s (`Ping`, `Snapshot`, `Dispatch`) against `wm`.
/// Returns `None` for host-level commands (`SpawnTerminal`, `SpawnRepoScene`, `SubscribeEvents`, etc.).
pub fn handle_wm_control(wm: &mut WmState, req: &ControlRequest) -> Option<ControlResponse> {
    match &req.command {
        ControlCommand::Ping => Some(ControlResponse::ok(
            req.id,
            serde_json::json!({
                "pong": true,
                "version": CONTROL_VERSION,
            }),
        )),
        ControlCommand::Snapshot => match serde_json::to_value(wm.snapshot()) {
            Ok(val) => Some(ControlResponse::ok(req.id, val)),
            Err(e) => Some(ControlResponse::err(
                req.id,
                format!("snapshot serialize failed: {e}"),
            )),
        },
        ControlCommand::Dispatch { action } => {
            wm.dispatch(action.clone());
            Some(ControlResponse::ok(
                req.id,
                serde_json::json!({
                    "dispatched": true,
                    "projection": wm.projection,
                }),
            ))
        }
        ControlCommand::SpawnTerminal { .. }
        | ControlCommand::SpawnRepoScene { .. }
        | ControlCommand::ListPorts
        | ControlCommand::SpawnApp { .. }
        | ControlCommand::SpawnRemoteTty { .. }
        | ControlCommand::ConnectRemoteStream { .. }
        | ControlCommand::Inspect
        | ControlCommand::ListApps
        | ControlCommand::KillApp { .. }
        | ControlCommand::RefreshAppCache
        | ControlCommand::QueryAdapter { .. }
        | ControlCommand::SampleFrames { .. }
        | ControlCommand::SurfaceTree
        | ControlCommand::DumpScene { .. }
        | ControlCommand::CaptureOutput { .. }
        | ControlCommand::SetDebugOverlay { .. }
        | ControlCommand::ReloadShader { .. }
        | ControlCommand::GetConfig
        | ControlCommand::PatchConfig { .. }
        | ControlCommand::SubscribeEvents => None,
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::sync::atomic::AtomicUsize;

    use glyph_port::{decode_response, ShaderSource, StageShaderKind};
    use glyph_wm::{CameraProjection, OutputId, WmAction, WmSnapshot};

    use super::*;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(1);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = PathBuf::from(format!("/tmp/ghcs-{label}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn send_and_read(
        writer: &mut UnixStream,
        reader: &mut BufReader<UnixStream>,
        req: &ControlRequest,
    ) -> ControlResponse {
        let line = encode_line(req).expect("encode request");
        writer.write_all(line.as_bytes()).expect("write request");
        writer.flush().expect("flush request");

        let mut resp_line = String::new();
        reader.read_line(&mut resp_line).expect("read response");
        decode_response(&resp_line).expect("decode response")
    }

    #[test]
    fn control_server_ping_snapshot_dispatch_events_and_cleanup() {
        let tmp = TempDir::new("full");
        let sock_path = tmp.join("ctrl.sock");
        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake_count_bg = Arc::clone(&wake_count);
        let wake = Arc::new(move || {
            wake_count_bg.fetch_add(1, Ordering::SeqCst);
        });

        let server = ControlServer::bind(&sock_path, wake).expect("bind control socket");
        assert!(sock_path.exists(), "socket file must exist while bound");

        let responder = thread::spawn(move || {
            let mut wm = WmState::new();
            let (out_id, _ws_id) = wm.add_output("test-out", (1600.0, 1000.0), 1.0);
            for _ in 0..4 {
                let pending = server.recv_request().expect("receive control request");
                let resp = handle_wm_control(&mut wm, &pending.request)
                    .unwrap_or_else(|| ControlResponse::err(pending.request.id, "unhandled"));
                let projection_after = wm.projection;
                let was_dispatch =
                    matches!(pending.request.command, ControlCommand::Dispatch { .. });
                pending.respond(resp);
                if was_dispatch {
                    server.broadcast_event(&WmEvent::ProjectionChanged {
                        output: out_id,
                        projection: projection_after,
                    });
                }
            }
            server
        });

        // Event subscriber connection
        let mut sub_stream = UnixStream::connect(&sock_path).expect("connect subscriber");
        let mut sub_reader = BufReader::new(sub_stream.try_clone().expect("clone sub stream"));
        let sub_resp = send_and_read(
            &mut sub_stream,
            &mut sub_reader,
            &ControlRequest {
                id: 100,
                command: ControlCommand::SubscribeEvents,
            },
        );
        assert!(sub_resp.ok);

        // Request/response client connection
        let mut client = UnixStream::connect(&sock_path).expect("connect client");
        let mut reader = BufReader::new(client.try_clone().expect("clone client stream"));

        // 1. Ping
        let ping_resp = send_and_read(
            &mut client,
            &mut reader,
            &ControlRequest {
                id: 1,
                command: ControlCommand::Ping,
            },
        );
        assert!(ping_resp.ok);
        assert_eq!(
            ping_resp.result.as_ref().and_then(|v| v.get("pong")),
            Some(&serde_json::Value::Bool(true))
        );

        // 2. Snapshot (initial Ortho)
        let snap1 = send_and_read(
            &mut client,
            &mut reader,
            &ControlRequest {
                id: 2,
                command: ControlCommand::Snapshot,
            },
        );
        assert!(snap1.ok);
        let parsed1: WmSnapshot =
            serde_json::from_value(snap1.result.expect("snapshot payload")).expect("WmSnapshot");
        assert_eq!(parsed1.projection, CameraProjection::Ortho);
        assert_eq!(parsed1.outputs.len(), 1);

        // 3. Dispatch ToggleProjection
        let disp = send_and_read(
            &mut client,
            &mut reader,
            &ControlRequest {
                id: 3,
                command: ControlCommand::Dispatch {
                    action: WmAction::ToggleProjection,
                },
            },
        );
        assert!(disp.ok);

        // Subscriber receives ProjectionChanged event pushed by broadcast_event.
        let mut ev_line = String::new();
        sub_reader.read_line(&mut ev_line).expect("read WmEvent");
        let ev: WmEvent = serde_json::from_str(ev_line.trim()).expect("parse WmEvent");
        assert_eq!(
            ev,
            WmEvent::ProjectionChanged {
                output: OutputId(1),
                projection: CameraProjection::Perspective,
            }
        );

        // 4. Snapshot reflects Perspective after Dispatch
        let snap2 = send_and_read(
            &mut client,
            &mut reader,
            &ControlRequest {
                id: 4,
                command: ControlCommand::Snapshot,
            },
        );
        assert!(snap2.ok);
        let parsed2: WmSnapshot =
            serde_json::from_value(snap2.result.expect("snapshot2")).expect("WmSnapshot");
        assert_eq!(parsed2.projection, CameraProjection::Perspective);

        // Invalid JSON yields clean error response without dropping connection.
        client
            .write_all(b"{malformed json}\n")
            .expect("write malformed");
        client.flush().expect("flush malformed");
        let mut err_line = String::new();
        reader.read_line(&mut err_line).expect("read err");
        let err_resp = decode_response(&err_line).expect("decode err");
        assert!(!err_resp.ok);
        assert!(err_resp.error.is_some());

        assert!(wake_count.load(Ordering::SeqCst) >= 4);

        drop(client);
        drop(reader);
        drop(sub_stream);
        drop(sub_reader);
        let server = responder.join().expect("responder join");

        // Dropping ControlServer removes its Unix socket path cleanly.
        drop(server);
        assert!(
            !sock_path.exists(),
            "socket path {} must be removed on Drop",
            sock_path.display()
        );
    }

    #[test]
    fn bind_refuses_regular_file_and_active_socket_and_enforces_0600_mode_and_stale_takeover() {
        let tmp = TempDir::new("bind");
        let reg = tmp.join("not-a-socket.txt");
        std::fs::write(&reg, b"keep me").expect("write");
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        assert!(
            ControlServer::bind(&reg, Arc::clone(&wake)).is_err(),
            "must refuse to overwrite a regular file"
        );
        assert_eq!(std::fs::read(&reg).expect("still there"), b"keep me");
        assert!(
            !lock_file_path(&reg).exists(),
            "rejecting a regular file must not leave a lock file behind"
        );

        let sock = tmp.join("live.sock");
        let s1 = ControlServer::bind(&sock, Arc::clone(&wake)).expect("bind s1");
        let mode = std::fs::symlink_metadata(&sock)
            .expect("stat")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "socket must be 0600");
        let lock_mode = std::fs::symlink_metadata(lock_file_path(&sock))
            .expect("stat lock")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(lock_mode, 0o600, "lock file must be 0600");
        assert!(
            ControlServer::bind(&sock, Arc::clone(&wake)).is_err(),
            "must refuse to steal an active socket"
        );
        drop(s1);
        assert!(!sock.exists());

        // Stale socket left on disk with no active listener is replaced cleanly under flock.
        let stale_listener = UnixListener::bind(&sock).expect("create stale socket");
        drop(stale_listener);
        assert!(sock.exists());
        let s2 = ControlServer::bind(&sock, Arc::clone(&wake)).expect("take over stale socket");
        drop(s2);
        assert!(!sock.exists());
    }

    #[test]
    fn foreign_uid_peer_is_rejected_immediately_while_same_uid_succeeds() {
        let tmp = TempDir::new("uid");
        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake_bg = Arc::clone(&wake_count);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wake_bg.fetch_add(1, Ordering::SeqCst);
        });

        // 1. Mismatched expected UID rejects our own process immediately on accept.
        let foreign_sock = tmp.join("foreign.sock");
        let mismatched_uid = current_euid().wrapping_add(1);
        let foreign_server =
            ControlServer::bind_with_expected_uid(&foreign_sock, Arc::clone(&wake), mismatched_uid)
                .expect("bind foreign server");

        let mut peer = UnixStream::connect(&foreign_sock).expect("connect to foreign server");
        peer.set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set timeout");
        let _ = peer.write_all(b"{\"id\":1,\"command\":{\"type\":\"ping\"}}\n");
        let mut resp = String::new();
        let mut reader = BufReader::new(peer);
        let read_res = reader.read_line(&mut resp);
        assert!(
            matches!(read_res, Ok(0))
                || matches!(
                    &read_res,
                    Err(e) if matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::BrokenPipe)
                ),
            "foreign-UID peer must be closed immediately (not timed out), got {read_res:?} ({resp:?})"
        );
        assert!(
            foreign_server.drain_requests().is_empty(),
            "rejected peer must never enqueue a control request"
        );
        assert_eq!(wake_count.load(Ordering::SeqCst), 0);
        drop(foreign_server);

        // 2. Same-UID server accepts and serves Ping cleanly.
        let same_sock = tmp.join("same.sock");
        let same_server = ControlServer::bind_with_expected_uid(&same_sock, wake, current_euid())
            .expect("bind same-uid server");
        let responder = thread::spawn(move || {
            let pending = same_server.recv_request().expect("recv ping");
            let mut wm = WmState::new();
            let resp = handle_wm_control(&mut wm, &pending.request).expect("ping handled");
            pending.respond(resp);
            same_server
        });
        let mut client = UnixStream::connect(&same_sock).expect("connect same-uid");
        let mut client_reader = BufReader::new(client.try_clone().expect("clone"));
        let pong = send_and_read(
            &mut client,
            &mut client_reader,
            &ControlRequest {
                id: 7,
                command: ControlCommand::Ping,
            },
        );
        assert!(pong.ok);
        assert_eq!(pong.id, 7);
        drop(client);
        drop(client_reader);
        drop(responder.join().expect("join responder"));
    }

    #[test]
    fn large_200kib_line_succeeds_and_over_1mib_line_and_over_16mib_reply_are_rejected() {
        let tmp = TempDir::new("limits");
        let sock = tmp.join("limits.sock");
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let server = ControlServer::bind(&sock, wake).expect("bind limits server");

        let responder = thread::spawn(move || {
            // Request 1: 200 KiB inline WGSL ReloadShader -> ok.
            let p1 = server.recv_request().expect("recv 200 KiB request");
            let id1 = p1.request.id;
            let wgsl_len = match &p1.request.command {
                ControlCommand::ReloadShader {
                    shader: StageShaderKind::Shapes,
                    source: ShaderSource::Inline(src),
                } => src.len(),
                other => panic!("unexpected command: {other:?}"),
            };
            p1.respond(ControlResponse::ok(
                id1,
                serde_json::json!({ "bytes": wgsl_len }),
            ));

            // Request 2: Ping answered with an oversized >16 MiB payload -> server clamps to err.
            let p2 = server.recv_request().expect("recv oversized-reply request");
            let id2 = p2.request.id;
            let huge = "x".repeat(MAX_REPLY_BYTES + 1024);
            p2.respond(ControlResponse::ok(
                id2,
                serde_json::json!({ "blob": huge }),
            ));
            server
        });

        let mut client = UnixStream::connect(&sock).expect("connect");
        let mut reader = BufReader::new(client.try_clone().expect("clone"));

        // 1. 200 KiB request (> old 64 KiB cap, < 1 MiB cap) succeeds.
        let wgsl = "// ".to_owned() + &"a".repeat(200 * 1024);
        let r1 = send_and_read(
            &mut client,
            &mut reader,
            &ControlRequest {
                id: 11,
                command: ControlCommand::ReloadShader {
                    shader: StageShaderKind::Shapes,
                    source: ShaderSource::Inline(wgsl.clone()),
                },
            },
        );
        assert!(r1.ok, "200 KiB line must succeed: {r1:?}");
        assert_eq!(r1.result.unwrap()["bytes"], wgsl.len());

        // 2. Reply exceeding 16 MiB is converted to a clean ControlResponse::err.
        let r2 = send_and_read(
            &mut client,
            &mut reader,
            &ControlRequest {
                id: 12,
                command: ControlCommand::Ping,
            },
        );
        assert!(!r2.ok, "oversized reply must become an error response");
        assert_eq!(r2.id, 12);
        assert!(
            r2.error.as_deref().is_some_and(|m| m.contains("limit")),
            "{r2:?}"
        );

        // 3. Oversized >1 MiB inbound line is rejected cleanly with ControlResponse::err.
        let oversized = format!(
            "{{\"id\":13,\"command\":{{\"type\":\"query_adapter\",\"name\":\"{}\"}}}}\n",
            "z".repeat(MAX_LINE_BYTES + 1024)
        );
        let _ = client.write_all(oversized.as_bytes());
        let _ = client.flush();
        let mut err_line = String::new();
        reader.read_line(&mut err_line).expect("read too-long err");
        let err_resp = decode_response(&err_line).expect("decode too-long err");
        assert!(!err_resp.ok);
        assert!(
            err_resp
                .error
                .as_deref()
                .is_some_and(|m| m.contains("maximum line length")),
            "{err_resp:?}"
        );

        drop(client);
        drop(reader);
        drop(responder.join().expect("join"));
    }

    #[test]
    fn drop_wakes_and_joins_instantly_and_closes_live_subscribers() {
        let tmp = TempDir::new("dropfast");
        let sock = tmp.join("fast.sock");
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let server = ControlServer::bind(&sock, wake).expect("bind fast server");

        // Open an idle client AND a live SubscribeEvents client and keep both open during Drop.
        let mut idle_client = UnixStream::connect(&sock).expect("connect idle");
        idle_client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set idle timeout");
        let mut sub_stream = UnixStream::connect(&sock).expect("connect sub");
        sub_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set timeout");
        let mut sub_reader = BufReader::new(sub_stream.try_clone().expect("clone sub"));
        let ack = send_and_read(
            &mut sub_stream,
            &mut sub_reader,
            &ControlRequest {
                id: 1,
                command: ControlCommand::SubscribeEvents,
            },
        );
        assert!(ack.ok);

        // Verify live event delivery works immediately before Drop.
        server.broadcast_event(&WmEvent::ConfigReloaded { gen: 3 });
        let mut ev_line = String::new();
        sub_reader.read_line(&mut ev_line).expect("read live event");
        let ev: WmEvent = serde_json::from_str(ev_line.trim()).expect("parse event");
        assert_eq!(ev, WmEvent::ConfigReloaded { gen: 3 });

        // Drop wakes accept_loop and every client thread via self-pipe, joins them deterministically,
        // and unlinks the socket.
        drop(server);
        assert!(!sock.exists());

        // Both the subscriber and the idle client must observe immediate EOF on Drop.
        let mut eof_line = String::new();
        let n = sub_reader
            .read_line(&mut eof_line)
            .expect("subscriber should see clean EOF");
        assert_eq!(n, 0, "expected EOF after server Drop, got {eof_line:?}");
        let mut idle_buf = [0u8; 16];
        let idle_n = idle_client
            .read(&mut idle_buf)
            .expect("idle client should see clean EOF");
        assert_eq!(idle_n, 0, "expected idle client EOF after server Drop");
    }

    #[test]
    fn disconnected_subscribers_are_pruned_immediately_while_idle() {
        let tmp = TempDir::new("subprune");
        let sock = tmp.join("prune.sock");
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let server = ControlServer::bind(&sock, wake).expect("bind prune server");
        let pruned_rx = server.install_sub_prune_notifier();

        // Subscribe and disconnect 8 clients with ZERO broadcast_event() calls.
        for i in 1..=8u64 {
            let mut sub_stream = UnixStream::connect(&sock).expect("connect sub");
            let mut sub_reader = BufReader::new(sub_stream.try_clone().expect("clone sub"));
            let ack = send_and_read(
                &mut sub_stream,
                &mut sub_reader,
                &ControlRequest {
                    id: i,
                    command: ControlCommand::SubscribeEvents,
                },
            );
            assert!(ack.ok);
            drop(sub_reader);
            let _ = sub_stream.shutdown(Shutdown::Both);
            drop(sub_stream);
            pruned_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("disconnected subscriber must trigger SubscriberGuard::drop while idle");
        }

        assert_eq!(
            server.subscriber_count(),
            0,
            "disconnected subscribers must be pruned immediately without needing broadcasts"
        );
        drop(server);
    }
}
