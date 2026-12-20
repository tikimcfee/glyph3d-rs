//! Advisory socket locks, `(dev, ino)`-guarded Unix socket binding, and an event-driven
//! EMFILE-safe `poll(2)` accept loop.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use crate::creds::{current_euid, verify_peer_uid};
use crate::dir::ensure_socket_parent;
use crate::pipe::{drain_fd, signal_fd, SelfPipe};

/// Error returned while acquiring a lock or binding a private Unix-domain socket.
#[derive(Debug)]
pub enum BindError {
    /// The socket path's parent directory failed private-directory validation or creation.
    UnsafeParent(io::Error),
    /// An existing non-socket file or symlink occupies the target socket path.
    NotASocket(PathBuf),
    /// Another live server already holds the lock or answers on the socket.
    AlreadyRunning { path: PathBuf },
    /// Opening or locking `<socket>.lock` failed.
    Lock { path: PathBuf, source: io::Error },
    /// Underlying filesystem or socket I/O error.
    Io(io::Error),
}

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsafeParent(e) => write!(f, "unsafe socket parent directory: {e}"),
            Self::NotASocket(p) => write!(f, "refusing to replace non-socket path {}", p.display()),
            Self::AlreadyRunning { path } => {
                write!(
                    f,
                    "socket already has an active listener at {}",
                    path.display()
                )
            }
            Self::Lock { path, source } => {
                write!(f, "failed locking {}: {source}", path.display())
            }
            Self::Io(e) => write!(f, "socket I/O error: {e}"),
        }
    }
}

impl std::error::Error for BindError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::UnsafeParent(e) | Self::Io(e) | Self::Lock { source: e, .. } => Some(e),
            Self::NotASocket(_) | Self::AlreadyRunning { .. } => None,
        }
    }
}

/// Computes the advisory lock file path `<socket>.lock` beside `socket_path`.
#[must_use]
pub fn lock_file_path(socket_path: &Path) -> PathBuf {
    let mut os = socket_path.as_os_str().to_owned();
    os.push(".lock");
    PathBuf::from(os)
}

/// Advisory exclusive `flock(2)` guard on `<socket>.lock`.
///
/// The lock file itself is never unlinked on drop so concurrent binders always contend on the
/// same inode.
#[derive(Debug)]
pub struct SocketLock {
    _file: File,
}

impl SocketLock {
    /// Acquires an exclusive non-blocking `flock(2)` on `<socket_path>.lock`, creating it `0o600`.
    ///
    /// Always passes `O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK` and verifies `is_file()` before
    /// locking, so symlinks, FIFOs, and directories at `<socket>.lock` are refused without
    /// blocking and child processes do not inherit the lock descriptor across `exec`.
    pub fn acquire(socket_path: &Path) -> Result<Self, BindError> {
        let lock_path = lock_file_path(socket_path);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&lock_path)
            .map_err(|source| BindError::Lock {
                path: lock_path.clone(),
                source,
            })?;

        let meta = file.metadata().map_err(|source| BindError::Lock {
            path: lock_path.clone(),
            source,
        })?;
        if !meta.file_type().is_file() {
            return Err(BindError::Lock {
                path: lock_path,
                source: io::Error::new(ErrorKind::InvalidInput, "lock path is not a regular file"),
            });
        }
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));

        loop {
            // SAFETY: `file` owns an open descriptor and `LOCK_EX | LOCK_NB` is a valid `flock` op.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(Self { _file: file });
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                ErrorKind::Interrupted => continue,
                ErrorKind::WouldBlock => {
                    return Err(BindError::AlreadyRunning {
                        path: socket_path.to_path_buf(),
                    })
                }
                _ => {
                    return Err(BindError::Lock {
                        path: lock_path,
                        source: err,
                    })
                }
            }
        }
    }
}

/// Options controlling [`BoundSocket::bind_private`].
#[derive(Clone, Copy, Debug)]
pub struct BindOptions {
    /// UID required to own the socket's `0700` parent directory.
    pub owner_uid: u32,
    /// Maximum wait when probing an existing pre-lock socket for liveness.
    pub probe_timeout: Duration,
}

impl Default for BindOptions {
    fn default() -> Self {
        Self {
            owner_uid: current_euid(),
            probe_timeout: Duration::from_secs(1),
        }
    }
}

/// Result of probing an existing socket file whose lock was not held.
enum Probe {
    Live,
    Dead,
    Unanswered,
    Failed(io::Error),
}

static PROBING: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

fn claim_probe(path: &Path) -> bool {
    PROBING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(path.to_path_buf())
}

fn release_probe(path: &Path) {
    PROBING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(path);
}

fn probe_socket(socket_path: &Path, wait: Duration) -> Probe {
    if !claim_probe(socket_path) {
        return Probe::Unanswered;
    }
    let (tx, rx) = mpsc::channel();
    let path = socket_path.to_path_buf();
    let spawned = thread::Builder::new()
        .name("local-sock-probe".into())
        .spawn(move || {
            let _ = tx.send(UnixStream::connect(&path));
            release_probe(&path);
        });
    if spawned.is_err() {
        release_probe(socket_path);
        return Probe::Unanswered;
    }
    match rx.recv_timeout(wait) {
        Ok(Ok(_live)) => Probe::Live,
        Ok(Err(err))
            if matches!(
                err.kind(),
                ErrorKind::ConnectionRefused | ErrorKind::NotFound
            ) =>
        {
            Probe::Dead
        }
        Ok(Err(err)) => Probe::Failed(err),
        Err(_) => Probe::Unanswered,
    }
}

struct BindUnlinkGuard<'a> {
    path: &'a Path,
    armed: bool,
}

impl Drop for BindUnlinkGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(self.path);
        }
    }
}

/// A bound private (`0o600`) Unix-domain socket paired with its advisory lock and `(dev, ino)`
/// unlink guard.
///
/// Dropping [`BoundSocket`] unlinks `path` **only** if the file at `path` is still a socket with
/// the exact `(dev, ino)` bound here, and only releases `<socket>.lock` afterwards (so a
/// successor server cannot observe a race window while the old socket is being removed).
#[derive(Debug)]
pub struct BoundSocket {
    listener: Option<UnixListener>,
    path: PathBuf,
    bound_dev_ino: (u64, u64),
    // Declared last so `Drop::drop` unlinks `path` BEFORE `_lock` releases `flock`.
    _lock: SocketLock,
}

impl BoundSocket {
    /// Validates/creates the private `0700` parent directory, rejects any non-socket at
    /// `socket_path`, acquires `<socket>.lock`, safely cleans up a dead stale socket (never
    /// clobbering a live or unanswered listener), binds `socket_path` with mode `0o600`, and
    /// records its `(dev, ino)`.
    pub fn bind_private(
        socket_path: impl AsRef<Path>,
        opts: BindOptions,
    ) -> Result<Self, BindError> {
        let socket_path = socket_path.as_ref().to_path_buf();
        ensure_socket_parent(&socket_path, opts.owner_uid).map_err(BindError::UnsafeParent)?;

        // Reject an existing non-socket before touching `<socket>.lock` so we do not create a
        // lock file beside an unrelated regular file or symlink.
        if let Ok(meta) = fs::symlink_metadata(&socket_path) {
            if !meta.file_type().is_socket() {
                return Err(BindError::NotASocket(socket_path));
            }
        }

        let lock = SocketLock::acquire(&socket_path)?;

        match fs::symlink_metadata(&socket_path) {
            Ok(meta) => {
                if !meta.file_type().is_socket() {
                    return Err(BindError::NotASocket(socket_path));
                }
                match probe_socket(&socket_path, opts.probe_timeout) {
                    Probe::Live | Probe::Unanswered => {
                        return Err(BindError::AlreadyRunning { path: socket_path });
                    }
                    Probe::Dead => match fs::remove_file(&socket_path) {
                        Ok(()) => {}
                        Err(e) if e.kind() == ErrorKind::NotFound => {}
                        Err(e) => return Err(BindError::Io(e)),
                    },
                    Probe::Failed(err) => return Err(BindError::Io(err)),
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(BindError::Io(e)),
        }

        let listener = UnixListener::bind(&socket_path).map_err(BindError::Io)?;
        let mut guard = BindUnlinkGuard {
            path: &socket_path,
            armed: true,
        };
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))
            .map_err(BindError::Io)?;
        let meta = fs::symlink_metadata(&socket_path).map_err(BindError::Io)?;
        let bound_dev_ino = (meta.dev(), meta.ino());
        guard.armed = false;
        drop(guard);

        Ok(Self {
            listener: Some(listener),
            path: socket_path,
            bound_dev_ino,
            _lock: lock,
        })
    }

    /// Returns the socket path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the `(dev, ino)` recorded when this socket was bound.
    #[must_use]
    pub const fn dev_ino(&self) -> (u64, u64) {
        self.bound_dev_ino
    }

    /// Takes ownership of the [`UnixListener`] (e.g. to move into an accept thread) while
    /// keeping the `(dev, ino)` unlink guard and advisory lock owned by this [`BoundSocket`].
    pub fn take_listener(&mut self) -> Option<UnixListener> {
        self.listener.take()
    }

    /// Borrows the [`UnixListener`] if it has not been taken.
    #[must_use]
    pub fn listener(&self) -> Option<&UnixListener> {
        self.listener.as_ref()
    }
}

impl Drop for BoundSocket {
    fn drop(&mut self) {
        // Drop the listener first so the listening socket fd is closed before unlinking.
        drop(self.listener.take());
        if let Ok(meta) = fs::symlink_metadata(&self.path) {
            if meta.file_type().is_socket() && (meta.dev(), meta.ino()) == self.bound_dev_ino {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

/// RAII slot token handed to each accepted client handler. Dropping it decrements `active_clients`
/// and signals the accept loop's rearm pipe so an EMFILE-paused listener wakes immediately.
#[derive(Debug)]
pub struct ClientSlotGuard {
    active_clients: Arc<AtomicUsize>,
    rearm_wr: Arc<OwnedFd>,
}

impl Drop for ClientSlotGuard {
    fn drop(&mut self) {
        self.active_clients.fetch_sub(1, Ordering::AcqRel);
        signal_fd(self.rearm_wr.as_raw_fd());
    }
}

/// Control handle kept by the owning server to stop, inspect, or rearm [`run_accept_loop`].
#[derive(Debug)]
pub struct AcceptLoopHandle {
    shutdown: Arc<AtomicBool>,
    shutdown_wr: OwnedFd,
    shutdown_rd: Arc<OwnedFd>,
    rearm_wr: Arc<OwnedFd>,
    accept_alive: Arc<AtomicBool>,
    accept_paused: Arc<AtomicBool>,
    rearm_seq: Arc<AtomicU64>,
    active_clients: Arc<AtomicUsize>,
}

/// Half of the self-pipes moved into [`run_accept_loop`].
#[derive(Debug)]
pub struct AcceptLoopState {
    shutdown: Arc<AtomicBool>,
    shutdown_rd: Arc<OwnedFd>,
    rearm_rd: OwnedFd,
    rearm_wr: Arc<OwnedFd>,
    accept_alive: Arc<AtomicBool>,
    accept_paused: Arc<AtomicBool>,
    rearm_seq: Arc<AtomicU64>,
    active_clients: Arc<AtomicUsize>,
}

impl AcceptLoopHandle {
    /// Creates a matched `(AcceptLoopHandle, AcceptLoopState)` backed by two non-blocking
    /// `O_CLOEXEC` self-pipes (shutdown + client-done/rearm).
    pub fn pair() -> io::Result<(Self, AcceptLoopState)> {
        let (shutdown_rd, shutdown_wr) = SelfPipe::new()?.into_parts();
        let (rearm_rd, rearm_wr) = SelfPipe::new()?.into_parts();
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_rd = Arc::new(shutdown_rd);
        let rearm_wr = Arc::new(rearm_wr);
        let accept_alive = Arc::new(AtomicBool::new(true));
        let accept_paused = Arc::new(AtomicBool::new(false));
        let rearm_seq = Arc::new(AtomicU64::new(0));
        let active_clients = Arc::new(AtomicUsize::new(0));

        let handle = Self {
            shutdown: Arc::clone(&shutdown),
            shutdown_wr,
            shutdown_rd: Arc::clone(&shutdown_rd),
            rearm_wr: Arc::clone(&rearm_wr),
            accept_alive: Arc::clone(&accept_alive),
            accept_paused: Arc::clone(&accept_paused),
            rearm_seq: Arc::clone(&rearm_seq),
            active_clients: Arc::clone(&active_clients),
        };
        let state = AcceptLoopState {
            shutdown,
            shutdown_rd,
            rearm_rd,
            rearm_wr,
            accept_alive,
            accept_paused,
            rearm_seq,
            active_clients,
        };
        Ok((handle, state))
    }

    /// Signals shutdown and wakes both the accept loop and any client polling `shutdown_rd`.
    pub fn signal_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        signal_fd(self.shutdown_wr.as_raw_fd());
    }

    /// Wakes a listener that paused after descriptor/memory exhaustion so it retries `accept(2)`.
    ///
    /// Uses a `SeqCst` generation handshake with [`run_accept_loop`] so a rearm issued while the
    /// accept thread is transitioning into a paused state is never lost.
    pub fn rearm_if_paused(&self) {
        self.rearm_seq.fetch_add(1, Ordering::SeqCst);
        if self.accept_paused.load(Ordering::SeqCst) {
            signal_fd(self.rearm_wr.as_raw_fd());
        }
    }

    /// Shared shutdown atomic flag for client handler threads.
    #[must_use]
    pub fn shutdown_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutdown)
    }

    /// Shared shutdown pipe read end so client handlers can `poll(2)` on shutdown without timers.
    #[must_use]
    pub fn shutdown_rd(&self) -> Arc<OwnedFd> {
        Arc::clone(&self.shutdown_rd)
    }

    /// Returns `true` while [`run_accept_loop`] has not exited.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.accept_alive.load(Ordering::Acquire)
    }

    /// Current number of active accepted clients holding a [`ClientSlotGuard`].
    #[must_use]
    pub fn active_clients(&self) -> usize {
        self.active_clients.load(Ordering::Acquire)
    }
}

/// Configuration for [`run_accept_loop`].
#[derive(Clone, Copy, Debug)]
pub struct AcceptConfig {
    /// Required peer effective UID (checked via [`verify_peer_uid`] before invoking callbacks).
    pub expected_uid: u32,
    /// Optional cap on concurrent clients holding a [`ClientSlotGuard`].
    pub max_clients: Option<usize>,
    /// When `true`, each accepted stream is switched to non-blocking mode before `on_accept`.
    pub nonblocking_streams: bool,
}

impl Default for AcceptConfig {
    fn default() -> Self {
        Self {
            expected_uid: current_euid(),
            max_clients: Some(32),
            nonblocking_streams: true,
        }
    }
}

fn open_reserve_fd() -> Option<OwnedFd> {
    // SAFETY: `"/dev/null\0"` is a static NUL-terminated C path and `O_RDONLY | O_CLOEXEC` is
    // valid for `open(2)`.
    let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        None
    } else {
        // SAFETY: `fd >= 0` is newly opened and uniquely owned here.
        Some(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

/// Returns `true` for per-peer transient `accept(2)` errors that should be skipped immediately.
#[must_use]
pub fn is_transient_peer_accept_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
    ) || matches!(
        err.raw_os_error(),
        Some(libc::ECONNABORTED | libc::ECONNRESET | libc::EPROTO)
    )
}

/// Returns `true` for fatal listener errors where retrying `accept(2)` can never succeed.
#[must_use]
pub fn is_fatal_listener_error(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK | libc::EOPNOTSUPP)
    )
}

/// Callbacks invoked by [`run_accept_loop`] on the accept thread.
pub trait AcceptHandler {
    /// Handles an authenticated peer that acquired a [`ClientSlotGuard`].
    fn on_accept(&mut self, stream: UnixStream, slot: ClientSlotGuard);

    /// `max_clients` is reached and another peer waits: the handler may end one of its clients
    /// to make room. Return `true` only once that client's [`ClientSlotGuard`] is dropped; the
    /// waiting peer is then given the slot. The default ends nobody, and the peer goes to
    /// [`AcceptHandler::on_overflow`]: connections that sit idle then hold their slots for as
    /// long as they like, and a server whose clients can do that should make room.
    fn make_room(&mut self) -> bool {
        false
    }

    /// Handles a peer rejected because `max_clients` is already reached.
    fn on_overflow(&mut self, stream: UnixStream) {
        let _ = stream.shutdown(Shutdown::Both);
    }

    /// Handles a peer rejected by [`verify_peer_uid`].
    fn on_reject(&mut self, stream: UnixStream, _err: io::Error) {
        let _ = stream.shutdown(Shutdown::Both);
    }

    /// Reaps finished client thread handles when woken or before accepting a new client.
    fn on_reap(&mut self) {}

    /// Emits a diagnostic warning (e.g. descriptor exhaustion or fatal listener error).
    fn on_warn(&mut self, _msg: &str) {}
}

enum ReserveFd {
    DevNull { _fd: OwnedFd },
    ClosedSocket { _fd: OwnedFd },
}

impl ReserveFd {
    fn open_devnull() -> Option<Self> {
        open_reserve_fd().map(|_fd| Self::DevNull { _fd })
    }

    /// Restores `/dev/null` when no reserve is held OR when an emergency `ClosedSocket` reserve
    /// was temporarily retained during `EMFILE` so the closed client socket is not pinned forever.
    fn restore_devnull(slot: &mut Option<Self>) {
        match slot {
            Some(Self::DevNull { .. }) => {}
            None => *slot = Self::open_devnull(),
            Some(Self::ClosedSocket { .. }) => {
                if let Some(devnull) = Self::open_devnull() {
                    *slot = Some(devnull);
                } else {
                    // Drop the closed socket first to free its slot, then immediately try `/dev/null`.
                    *slot = None;
                    *slot = Self::open_devnull();
                }
            }
        }
    }
}

/// Event-driven Unix-domain socket accept loop with zero timers and EMFILE reserve-FD protection.
///
/// - Sleeps in `poll(2)` with `timeout = -1` (zero idle wakeups).
/// - Holds a `/dev/null` reserve FD; on `EMFILE`/`ENFILE`, drops the reserve FD to accept and
///   cleanly shut down one queued connection (retaining that shut-down socket as an emergency
///   reserve only until `/dev/null` can be reopened), and pauses listener `POLLIN` until a
///   client exits (`ClientSlotGuard::drop`) or [`AcceptLoopHandle::rearm_if_paused`] fires (note:
///   when zero clients are active, caller-side `rearm_if_paused` is the wake signal because no
///   kernel event notifies when an unrelated descriptor closes elsewhere in the process).
/// - Verifies peer UID via [`verify_peer_uid`]; unauthorized peers go to [`AcceptHandler::on_reject`].
/// - Enforces `config.max_clients` atomically; a peer past it is given the slot the handler frees
///   in [`AcceptHandler::make_room`], or goes to [`AcceptHandler::on_overflow`].
pub fn run_accept_loop(
    listener: UnixListener,
    state: AcceptLoopState,
    config: AcceptConfig,
    handler: &mut dyn AcceptHandler,
) {
    if let Err(err) = listener.set_nonblocking(true) {
        handler.on_warn(&format!("failed setting listener non-blocking: {err}"));
        state.accept_alive.store(false, Ordering::Release);
        return;
    }

    let mut reserve_fd: Option<ReserveFd> = ReserveFd::open_devnull();
    let mut resource_warned = false;
    let mut listener_paused = false;
    let mut fds = [
        libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: state.shutdown_rd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: state.rearm_rd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];

    loop {
        if state.shutdown.load(Ordering::Acquire) {
            break;
        }
        fds[0].events = if listener_paused { 0 } else { libc::POLLIN };
        fds[0].revents = 0;
        fds[1].revents = 0;
        fds[2].revents = 0;

        // SAFETY: `fds` points to 3 valid `pollfd` structs holding live file descriptors;
        // timeout `-1` sleeps in the kernel with zero timer wakeups.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 3, -1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            handler.on_warn(&format!("accept thread exiting on poll error: {err}"));
            break;
        }
        if fds[1].revents != 0 || state.shutdown.load(Ordering::Acquire) {
            break;
        }
        if fds[2].revents != 0 {
            drain_fd(state.rearm_rd.as_raw_fd());
            handler.on_reap();
            ReserveFd::restore_devnull(&mut reserve_fd);
            if listener_paused {
                listener_paused = false;
                state.accept_paused.store(false, Ordering::SeqCst);
                resource_warned = false;
            }
        }
        if fds[0].revents & (libc::POLLERR | libc::POLLNVAL | libc::POLLHUP) != 0 {
            handler.on_warn(&format!(
                "accept thread exiting on listener revents=0x{:x}",
                fds[0].revents
            ));
            break;
        }
        if listener_paused || (fds[0].revents & libc::POLLIN) == 0 {
            continue;
        }

        let mut fatal_listener = false;
        loop {
            if state.shutdown.load(Ordering::Acquire) {
                break;
            }
            let seq_before = state.rearm_seq.load(Ordering::SeqCst);
            match listener.accept() {
                Ok((stream, _)) => {
                    resource_warned = false;
                    ReserveFd::restore_devnull(&mut reserve_fd);
                    if state.shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    if let Err(err) = verify_peer_uid(&stream, config.expected_uid) {
                        handler.on_reject(stream, err);
                        continue;
                    }
                    if config.nonblocking_streams && stream.set_nonblocking(true).is_err() {
                        let _ = stream.shutdown(Shutdown::Both);
                        continue;
                    }
                    handler.on_reap();
                    if let Some(cap) = config.max_clients {
                        let take_slot = || {
                            let taken = state.active_clients.fetch_add(1, Ordering::AcqRel) < cap;
                            if !taken {
                                state.active_clients.fetch_sub(1, Ordering::AcqRel);
                            }
                            taken
                        };
                        if !take_slot() && !(handler.make_room() && take_slot()) {
                            handler.on_overflow(stream);
                            continue;
                        }
                    } else {
                        state.active_clients.fetch_add(1, Ordering::AcqRel);
                    }
                    let slot = ClientSlotGuard {
                        active_clients: Arc::clone(&state.active_clients),
                        rearm_wr: Arc::clone(&state.rearm_wr),
                    };
                    handler.on_accept(stream, slot);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if is_transient_peer_accept_error(&e) => continue,
                Err(e) if matches!(e.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) => {
                    handler.on_reap();
                    if let Some(spare) = reserve_fd.take() {
                        drop(spare);
                        match listener.accept() {
                            Ok((s, _)) => {
                                let _ = s.shutdown(Shutdown::Both);
                                reserve_fd = Some(ReserveFd::open_devnull().unwrap_or_else(|| {
                                    ReserveFd::ClosedSocket {
                                        _fd: OwnedFd::from(s),
                                    }
                                }));
                            }
                            Err(_) => {
                                reserve_fd = ReserveFd::open_devnull();
                            }
                        }
                    }
                    // Publish `accept_paused = true` BEFORE `handler.on_warn` and check the
                    // `SeqCst` rearm sequence to prevent any lost wakeup race with callers calling
                    // `rearm_if_paused()` concurrently.
                    state.accept_paused.store(true, Ordering::SeqCst);
                    if state.rearm_seq.load(Ordering::SeqCst) != seq_before {
                        state.accept_paused.store(false, Ordering::SeqCst);
                    } else {
                        listener_paused = true;
                    }
                    if !resource_warned {
                        handler.on_warn(&format!("accept descriptor exhaustion ({e})"));
                        resource_warned = true;
                    }
                    break;
                }
                Err(e) if is_fatal_listener_error(&e) => {
                    if !state.shutdown.load(Ordering::Acquire) {
                        handler
                            .on_warn(&format!("listener fatal error ({e}); stopping accept loop"));
                    }
                    fatal_listener = true;
                    break;
                }
                Err(e) => {
                    if state.shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    state.accept_paused.store(true, Ordering::SeqCst);
                    if state.rearm_seq.load(Ordering::SeqCst) != seq_before {
                        state.accept_paused.store(false, Ordering::SeqCst);
                    } else {
                        listener_paused = true;
                    }
                    if !resource_warned {
                        handler.on_warn(&format!("transient accept error ({e})"));
                        resource_warned = true;
                    }
                    break;
                }
            }
        }
        if fatal_listener {
            break;
        }
    }

    state.accept_alive.store(false, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::Locked;
    use std::io::{Read, Write};
    use std::sync::atomic::AtomicU64;
    use std::sync::Mutex;

    /// A child being spawned holds a copy of every descriptor this process has open until it
    /// execs, a held lock file or a listening socket among them. A test that spawns holds this
    /// while it does, and a test whose outcome depends on nobody else holding its descriptors
    /// holds it meanwhile: run together without it, the stale-socket takeover found its lock
    /// still held in 9 runs of 80.
    static DESCRIPTORS: Mutex<()> = Mutex::new(());

    #[cfg(target_os = "linux")]
    impl AcceptLoopHandle {
        /// Returns `true` while the accept loop has paused listener `POLLIN` due to resource pressure.
        pub(crate) fn is_paused(&self) -> bool {
            self.accept_paused.load(Ordering::Acquire)
        }
    }

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "lsock-srv-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create scratch");
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn bound_socket_rejects_regular_file_symlink_and_active_listener_and_guards_dev_ino() {
        let _descriptors = DESCRIPTORS.locked();
        let scratch = Scratch::new("bind");
        let reg = scratch.0.join("reg.sock");
        fs::write(&reg, b"keep").expect("write reg");
        assert!(matches!(
            BoundSocket::bind_private(&reg, BindOptions::default()),
            Err(BindError::NotASocket(_))
        ));
        assert_eq!(fs::read(&reg).unwrap(), b"keep");
        assert!(
            !lock_file_path(&reg).exists(),
            "must not create lock beside non-socket"
        );

        let sock = scratch.0.join("live.sock");
        let bound = BoundSocket::bind_private(&sock, BindOptions::default()).expect("bind live");
        assert_eq!(
            fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(matches!(
            BoundSocket::bind_private(&sock, BindOptions::default()),
            Err(BindError::AlreadyRunning { .. })
        ));
        drop(bound);
        assert!(!sock.exists(), "Drop must unlink owned socket");

        // Stale socket without a holder is taken over cleanly.
        let stale = UnixListener::bind(&sock).expect("bind stale");
        drop(stale);
        assert!(sock.exists());
        let bound2 = BoundSocket::bind_private(&sock, BindOptions::default()).expect("take stale");
        let original_ino = bound2.dev_ino();
        // If another file replaces the path externally, Drop must NOT unlink the replacement.
        fs::remove_file(&sock).expect("remove");
        let replacement = UnixListener::bind(&sock).expect("bind replacement");
        let rep_meta = fs::symlink_metadata(&sock).expect("stat replacement");
        assert_ne!((rep_meta.dev(), rep_meta.ino()), original_ino);
        drop(bound2);
        assert!(sock.exists(), "Drop must not unlink a different inode");
        drop(replacement);
    }

    #[test]
    fn accept_loop_enforces_uid_max_clients_and_clean_shutdown() {
        let scratch = Scratch::new("accept");
        let sock = scratch.0.join("srv.sock");
        let mut bound = BoundSocket::bind_private(&sock, BindOptions::default()).expect("bind");
        let listener = bound.take_listener().expect("listener");
        let (handle, state) = AcceptLoopHandle::pair().expect("pair");
        let (accepted_tx, accepted_rx) = mpsc::channel();
        let (overflow_tx, overflow_rx) = mpsc::channel();

        struct TestHandler {
            accepted_tx: mpsc::Sender<(UnixStream, ClientSlotGuard)>,
            overflow_tx: mpsc::Sender<()>,
        }
        impl AcceptHandler for TestHandler {
            fn on_accept(&mut self, mut s: UnixStream, slot: ClientSlotGuard) {
                let _ = s.write_all(b"OK");
                let _ = self.accepted_tx.send((s, slot));
            }
            fn on_overflow(&mut self, mut s: UnixStream) {
                let _ = s.write_all(b"FULL");
                let _ = s.shutdown(Shutdown::Both);
                let _ = self.overflow_tx.send(());
            }
        }

        let thread = thread::spawn(move || {
            let mut h = TestHandler {
                accepted_tx,
                overflow_tx,
            };
            run_accept_loop(
                listener,
                state,
                AcceptConfig {
                    expected_uid: current_euid(),
                    max_clients: Some(1),
                    nonblocking_streams: false,
                },
                &mut h,
            );
        });

        let mut c1 = UnixStream::connect(&sock).expect("connect c1");
        let mut buf = [0u8; 2];
        c1.read_exact(&mut buf).expect("read OK");
        assert_eq!(&buf, b"OK");
        let (srv_c1, slot1) = accepted_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("receive slot1");
        assert_eq!(handle.active_clients(), 1);

        // Second concurrent client hits max_clients=1 overflow path.
        let mut c2 = UnixStream::connect(&sock).expect("connect c2");
        let mut ov = [0u8; 4];
        c2.read_exact(&mut ov).expect("read FULL");
        assert_eq!(&ov, b"FULL");
        overflow_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("overflow event");

        drop(srv_c1);
        drop(slot1);
        drop(c1);

        // Third client succeeds once slot1 is freed.
        let mut c3 = UnixStream::connect(&sock).expect("connect c3");
        c3.read_exact(&mut buf).expect("read OK after release");
        assert_eq!(&buf, b"OK");
        let (_srv_c3, _slot3) = accepted_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("receive slot3");

        handle.signal_shutdown();
        thread.join().expect("join accept thread");
        assert!(!handle.is_alive());
    }

    #[test]
    fn a_handler_that_makes_room_has_the_waiting_peer_take_the_freed_slot() {
        let scratch = Scratch::new("room");
        let sock = scratch.0.join("srv.sock");
        let mut bound = BoundSocket::bind_private(&sock, BindOptions::default()).expect("bind");
        let listener = bound.take_listener().expect("listener");
        let (handle, state) = AcceptLoopHandle::pair().expect("pair");
        let (overflow_tx, overflow_rx) = mpsc::channel();

        /// Holds its clients itself, greets each with its number, and ends the oldest for a
        /// newcomer unless told not to.
        struct Evicting {
            held: std::collections::VecDeque<(UnixStream, ClientSlotGuard)>,
            accepted: u8,
            make_room: Arc<AtomicBool>,
            overflow_tx: mpsc::Sender<()>,
        }
        impl AcceptHandler for Evicting {
            fn on_accept(&mut self, mut s: UnixStream, slot: ClientSlotGuard) {
                self.accepted += 1;
                let _ = s.write_all(&[b'0' + self.accepted]);
                self.held.push_back((s, slot));
            }
            fn make_room(&mut self) -> bool {
                if !self.make_room.load(Ordering::Acquire) {
                    return false;
                }
                match self.held.pop_front() {
                    Some((s, slot)) => {
                        let _ = s.shutdown(Shutdown::Both);
                        drop(slot);
                        true
                    }
                    None => false,
                }
            }
            fn on_overflow(&mut self, mut s: UnixStream) {
                let _ = s.write_all(b"F");
                let _ = s.shutdown(Shutdown::Both);
                let _ = self.overflow_tx.send(());
            }
        }

        let make_room = Arc::new(AtomicBool::new(true));
        let switch = Arc::clone(&make_room);
        let thread = thread::spawn(move || {
            let mut h = Evicting {
                held: std::collections::VecDeque::new(),
                accepted: 0,
                make_room: switch,
                overflow_tx,
            };
            run_accept_loop(
                listener,
                state,
                AcceptConfig {
                    expected_uid: current_euid(),
                    max_clients: Some(2),
                    nonblocking_streams: false,
                },
                &mut h,
            );
        });
        let connect = || {
            let mut c = UnixStream::connect(&sock).expect("connect");
            c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut greeting = [0u8; 1];
            c.read_exact(&mut greeting).expect("a greeting");
            (c, greeting[0])
        };

        let (mut c1, g1) = connect();
        let (_c2, g2) = connect();
        assert_eq!((g1, g2), (b'1', b'2'));
        // Both slots are taken: the third is let in, and the first is the one that ends.
        let (_c3, g3) = connect();
        assert_eq!(
            g3, b'3',
            "the waiting peer was refused although room was made"
        );
        let mut rest = [0u8; 1];
        assert_eq!(c1.read(&mut rest).expect("end of stream"), 0);
        assert_eq!(
            handle.active_clients(),
            2,
            "the freed slot was not the one taken"
        );
        assert!(overflow_rx.try_recv().is_err());

        // A handler that makes no room: the peer overflows, as before.
        make_room.store(false, Ordering::Release);
        let (_c4, g4) = connect();
        assert_eq!(g4, b'F');
        overflow_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("overflow event");
        assert_eq!(handle.active_clients(), 2);

        handle.signal_shutdown();
        thread.join().expect("join accept thread");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn accept_loop_survives_emfile_without_exiting_or_spinning() {
        const CHILD_ENV: &str = "LOCAL_SOCK_EMFILE_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            run_emfile_child();
            return;
        }
        let exe = std::env::current_exe().expect("current_exe");
        let child = {
            let _spawning = DESCRIPTORS.locked();
            std::process::Command::new(exe)
                .env(CHILD_ENV, "1")
                .arg("--exact")
                .arg("server::tests::accept_loop_survives_emfile_without_exiting_or_spinning")
                .arg("--nocapture")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("spawn EMFILE child")
        };
        let output = child.wait_with_output().expect("EMFILE child's output");
        assert!(
            output.status.success(),
            "EMFILE child failed (status {:?})\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn socket_lock_rejects_directory_and_fifo_without_blocking() {
        let scratch = Scratch::new("badlock");

        // A directory at `<sock>.lock` must be rejected.
        let sock_dir = scratch.0.join("dir.sock");
        fs::create_dir(lock_file_path(&sock_dir)).expect("mkdir lock");
        let err = SocketLock::acquire(&sock_dir).expect_err("dir lock must fail");
        assert!(matches!(err, BindError::Lock { .. }), "got {err:?}");

        // FIFO at `<sock>.lock` must be rejected immediately without blocking on O_RDONLY.
        let sock_fifo = scratch.0.join("fifo.sock");
        let fifo_path = lock_file_path(&sock_fifo);
        let c_fifo = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(
            fifo_path.as_os_str(),
        ))
        .expect("cstring");
        // SAFETY: `c_fifo` is a valid NUL-terminated path for `mkfifo(3)`.
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", io::Error::last_os_error());
        let err = SocketLock::acquire(&sock_fifo).expect_err("fifo lock must fail");
        assert!(matches!(err, BindError::Lock { .. }), "got {err:?}");
    }

    #[cfg(target_os = "linux")]
    fn run_emfile_child() {
        // Each wait below returns as soon as what it waits for happens.
        const WAIT: Duration = Duration::from_secs(60);
        let scratch = Scratch::new("emfile");
        let sock = scratch.0.join("emfile.sock");
        let mut bound = BoundSocket::bind_private(&sock, BindOptions::default()).expect("bind");
        let listener = bound.take_listener().expect("listener");
        let (handle, state) = AcceptLoopHandle::pair().expect("pair");
        let (warn_tx, warn_rx) = mpsc::channel::<String>();
        let (ok_tx, ok_rx) = mpsc::channel::<()>();

        struct EmfileHandler {
            ok_tx: mpsc::Sender<()>,
            warn_tx: mpsc::Sender<String>,
        }
        impl AcceptHandler for EmfileHandler {
            fn on_accept(&mut self, mut s: UnixStream, slot: ClientSlotGuard) {
                let _ = s.write_all(b"HI");
                // Closed before the test hears of the accept. The test fills the descriptor
                // table next and leaves room for one: a connection still open here would be
                // closed a moment later, and the accept that is meant to find no descriptor
                // would find that one ("accept loop must report EMFILE exhaustion: Timeout",
                // 2026-12-16 and twice on 2026-12-20, whatever the wait).
                drop(s);
                drop(slot);
                let _ = self.ok_tx.send(());
            }
            fn on_warn(&mut self, msg: &str) {
                let _ = self.warn_tx.send(msg.to_owned());
            }
        }

        let thread = thread::spawn(move || {
            let mut h = EmfileHandler { ok_tx, warn_tx };
            run_accept_loop(
                listener,
                state,
                AcceptConfig {
                    expected_uid: current_euid(),
                    max_clients: Some(8),
                    nonblocking_streams: false,
                },
                &mut h,
            );
        });

        // Handshake once BEFORE lowering RLIMIT_NOFILE so we prove the accept thread has already
        // opened its `/dev/null` reserve fd and entered `poll(2)`.
        {
            let mut warmup = UnixStream::connect(&sock).expect("warmup connect");
            warmup.set_read_timeout(Some(WAIT)).expect("warmup timeout");
            let mut buf = [0u8; 2];
            warmup.read_exact(&mut buf).expect("warmup HI");
            assert_eq!(&buf, b"HI");
            ok_rx.recv_timeout(WAIT).expect("warmup accepted");
        }

        // Lower RLIMIT_NOFILE in this dedicated child process and fill remaining descriptors so
        // `listener.accept()` hits real kernel EMFILE.
        let mut rlim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `&mut rlim` is valid writable storage for `getrlimit`.
        let get_rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) };
        assert_eq!(get_rc, 0);
        let target_limit = 64u64.min(rlim.rlim_max);
        let new_rlim = libc::rlimit {
            rlim_cur: target_limit,
            rlim_max: rlim.rlim_max,
        };
        // SAFETY: `&new_rlim` is valid readable storage for `setrlimit`.
        let set_rc = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &new_rlim) };
        assert_eq!(set_rc, 0);

        let mut fillers: Vec<File> = Vec::new();
        while let Ok(f) = File::open("/dev/null") {
            fillers.push(f);
        }
        assert!(
            !fillers.is_empty(),
            "expected to fill descriptor table before triggering EMFILE"
        );

        // Free exactly 1 fd so `UnixStream::connect` succeeds on the client side while the
        // server's `accept(2)` hits EMFILE immediately.
        let client_fd_slot = fillers.pop();
        drop(client_fd_slot);
        let mut probe = UnixStream::connect(&sock).expect("client connect under EMFILE");
        probe.set_read_timeout(Some(WAIT)).expect("probe timeout");

        let warn = warn_rx
            .recv_timeout(WAIT)
            .expect("accept loop must report EMFILE exhaustion");
        assert!(
            warn.contains("exhaustion"),
            "unexpected warning message: {warn:?}"
        );
        // `accept_paused` is published BEFORE `on_warn`, so it must already be true here.
        assert!(
            handle.is_paused(),
            "accept loop must pause listener POLLIN after EMFILE"
        );
        assert!(
            handle.is_alive(),
            "accept loop must stay alive after EMFILE"
        );

        // Reserve fd drained the queued connection and shut it down cleanly (EOF, not hang).
        let mut eof_buf = [0u8; 4];
        assert_eq!(
            probe.read(&mut eof_buf).expect("probe EOF read"),
            0,
            "reserve fd must shut down queued EMFILE client cleanly"
        );

        // Release our filler descriptors and rearm; a subsequent client must connect cleanly and
        // unpause the listener.
        drop(probe);
        fillers.clear();
        handle.rearm_if_paused();

        let mut recovered = UnixStream::connect(&sock).expect("connect after FD recovery");
        recovered
            .set_read_timeout(Some(WAIT))
            .expect("recovered timeout");
        let mut buf = [0u8; 2];
        recovered
            .read_exact(&mut buf)
            .expect("read HI after EMFILE recovery");
        assert_eq!(&buf, b"HI");
        ok_rx
            .recv_timeout(WAIT)
            .expect("accepted callback after recovery");
        assert!(
            !handle.is_paused(),
            "listener must be unpaused after recovery"
        );

        handle.signal_shutdown();
        thread.join().expect("join accept thread");
        assert!(!handle.is_alive());
    }
}
