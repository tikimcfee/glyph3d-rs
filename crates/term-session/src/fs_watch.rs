//! Event-driven filesystem watchers (`inotify` on Linux, `kqueue` on macOS/BSD) with
//! self-pipe wake/stop triggers and zero polling timers.
//!
//! Two flavors share the same OS watch primitives:
//! - [`SocketWatcher`]: blocking wait over a `g3d-termd` socket directory (and
//!   optional daemon log file for `brain_failed` recovery) with an explicit `WatchWake` trigger.
//! - [`PathWatcher`] (`pub`): background-thread watcher over one or more file paths (used for
//!   live wall config reload and `GLYPH_WALL_SHADER_DIR` WGSL hot reload), handling in-place
//!   saves, atomic-rename saves, late parent/file creation, symlink target replacement, and
//!   deletion while ignoring unrelated sibling-file churn. Files up to 1 MiB compare by content
//!   (same-content rewrites stay silent); larger ones by `(dev, ino, len, mtime)`.

use std::path::PathBuf;
use std::sync::Arc;

#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt as _;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::time::{Duration, Instant};

/// Why [`SocketWatcher::wait`] returned.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchEvent {
    /// A watched directory or file changed on disk.
    Changed,
    /// [`WatchWake::trigger`] woke the watcher explicitly.
    Woken,
    /// All [`WatchWake`] handles were dropped (watcher should exit).
    Closed,
}

/// Thread-safe handle that wakes a blocked [`SocketWatcher::wait`] immediately.
#[cfg(unix)]
#[derive(Clone)]
pub struct WatchWake {
    write_fd: Arc<OwnedFd>,
}

#[cfg(unix)]
impl WatchWake {
    /// Wakes the paired [`SocketWatcher`] without blocking.
    pub fn trigger(&self) {
        let byte: u8 = 1;
        // SAFETY: `write_fd` is a valid non-blocking pipe write end and `&byte` is 1 readable byte.
        unsafe {
            let _ = libc::write(
                self.write_fd.as_raw_fd(),
                (&byte as *const u8).cast::<libc::c_void>(),
                1,
            );
        }
    }
}

/// Background event-driven watcher over one or more file paths.
///
/// Dropping this handle closes its self-pipe to wake the kernel wait immediately and joins the
/// background thread cleanly.
pub struct PathWatcher {
    #[cfg(unix)]
    _inner: path_watch::UnixPathWatcher,
    #[cfg(not(unix))]
    _inner: (),
}

impl PathWatcher {
    /// Start watching `paths` on a background thread named `thread_name`, invoking `on_change`
    /// whenever any watched file's content changes (created, edited in place, atomically renamed,
    /// symlink-replaced, or removed). Returns `None` if `paths` is empty or the OS watcher could
    /// not be initialized.
    pub fn start(
        thread_name: &str,
        paths: Vec<PathBuf>,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Option<Self> {
        Self::start_with_snapshot(thread_name, paths, on_change).map(|(watcher, _)| watcher)
    }

    /// Like [`Self::start`], also returning the baseline file-content snapshot captured
    /// immediately after arming the kernel watches (matching the deduplicated `paths` order).
    ///
    /// Using the returned snapshot as the caller's baseline eliminates any race window between
    /// arming OS watches and inspecting initial disk contents.
    pub fn start_with_snapshot(
        thread_name: &str,
        paths: Vec<PathBuf>,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Option<(Self, Vec<Option<Vec<u8>>>)> {
        let mut deduped = Vec::new();
        for p in paths {
            if !p.as_os_str().is_empty() && !deduped.contains(&p) {
                deduped.push(p);
            }
        }
        if deduped.is_empty() {
            return None;
        }
        #[cfg(unix)]
        {
            path_watch::UnixPathWatcher::start(thread_name, deduped, on_change)
                .map(|(inner, snap)| (Self { _inner: inner }, snap))
        }
        #[cfg(not(unix))]
        {
            let _ = (thread_name, deduped, on_change);
            None
        }
    }
}

// ── Shared Unix pipe, path, inotify, and kqueue primitives ───────────────────

#[cfg(unix)]
fn make_nonblocking_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-element array for `pipe`.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for fd in fds {
        // SAFETY: `fd` is a valid freshly opened pipe descriptor.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
            let fd_flags = libc::fcntl(fd, libc::F_GETFD);
            if fd_flags >= 0 {
                let _ = libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
            }
        }
    }
    // SAFETY: both descriptors are newly created and uniquely owned.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

#[cfg(unix)]
fn make_wake_pipe() -> io::Result<(OwnedFd, WatchWake)> {
    let (rd, wr) = make_nonblocking_pipe()?;
    Ok((
        rd,
        WatchWake {
            write_fd: Arc::new(wr),
        },
    ))
}

/// Drains all currently buffered bytes from a non-blocking wake pipe read end.
/// Returns `true` if EOF was reached (all writers closed) with no pending bytes left.
#[cfg(unix)]
fn drain_wake_pipe(fd: RawFd) -> bool {
    let mut buf = [0u8; 64];
    let mut read_any = false;
    loop {
        // SAFETY: `fd` is a valid non-blocking pipe read end and `buf` is writable.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n > 0 {
            read_any = true;
            continue;
        }
        if n == 0 {
            return !read_any;
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return false;
    }
}

/// Walks up from `target_dir` until an existing directory is found (falling back to `.` for
/// relative paths and `/` for absolute paths).
#[cfg(unix)]
fn nearest_existing_dir(target_dir: &Path) -> PathBuf {
    let mut cur = target_dir;
    loop {
        if cur.is_dir() {
            return cur.to_path_buf();
        }
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() && parent != cur => cur = parent,
            _ => {
                return if target_dir.is_relative() {
                    PathBuf::from(".")
                } else {
                    PathBuf::from("/")
                };
            }
        }
    }
}

#[cfg(unix)]
fn target_dir_of(path: &Path) -> PathBuf {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(unix)]
fn path_to_cstring(path: &Path) -> Option<CString> {
    CString::new(path.as_os_str().as_bytes()).ok()
}

#[cfg(unix)]
fn file_dev_ino(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| (m.dev(), m.ino()))
}

#[cfg(unix)]
fn dir_dev_ino(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path)
        .ok()
        .filter(|m| m.is_dir())
        .map(|m| (m.dev(), m.ino()))
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
))]
fn fd_dev_ino(fd: RawFd) -> Option<(u64, u64)> {
    // SAFETY: `libc::stat` is a plain C struct; zero-initialization and `fstat` on a valid fd are safe.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) == 0 {
            Some((st.st_dev as u64, st.st_ino as u64))
        } else {
            None
        }
    }
}

#[cfg(target_os = "linux")]
fn create_inotify() -> io::Result<OwnedFd> {
    // SAFETY: `inotify_init1` accepts only flag bits.
    let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly created owned inotify descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

#[cfg(target_os = "linux")]
fn inotify_add_watch(inotify_fd: RawFd, path: &Path, mask: u32) -> Option<libc::c_int> {
    let cpath = path_to_cstring(path)?;
    // SAFETY: `inotify_fd` is valid and `cpath` is NUL-terminated.
    let wd = unsafe { libc::inotify_add_watch(inotify_fd, cpath.as_ptr(), mask) };
    (wd >= 0).then_some(wd)
}

#[cfg(target_os = "linux")]
fn inotify_rm_watch(inotify_fd: RawFd, wd: libc::c_int) {
    // SAFETY: `inotify_fd` is valid and `wd` came from `inotify_add_watch`.
    unsafe {
        let _ = libc::inotify_rm_watch(inotify_fd, wd);
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
))]
fn create_kqueue() -> io::Result<OwnedFd> {
    // SAFETY: `kqueue` takes no arguments.
    let raw = unsafe { libc::kqueue() };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly created kqueue descriptor.
    unsafe {
        let fd_flags = libc::fcntl(raw, libc::F_GETFD);
        if fd_flags >= 0 {
            let _ = libc::fcntl(raw, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
        }
    }
    // SAFETY: `raw` is uniquely owned.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
))]
fn kqueue_register_read(kq_fd: RawFd, fd: RawFd) -> io::Result<()> {
    let change = libc::kevent {
        ident: fd as usize,
        filter: libc::EVFILT_READ,
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: `kq_fd` is valid and `change` points to 1 initialized `kevent`.
    if unsafe { libc::kevent(kq_fd, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
))]
fn open_vnode(path: &Path) -> Option<OwnedFd> {
    let cpath = path_to_cstring(path)?;
    #[cfg(target_os = "macos")]
    let flags = libc::O_EVTONLY | libc::O_CLOEXEC;
    #[cfg(not(target_os = "macos"))]
    let flags = libc::O_RDONLY | libc::O_CLOEXEC;
    // SAFETY: `cpath` is NUL-terminated.
    let fd = unsafe { libc::open(cpath.as_ptr(), flags) };
    // SAFETY: `fd >= 0` is a freshly opened owned descriptor.
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
))]
fn kqueue_register_vnode(kq_fd: RawFd, fd: RawFd) -> bool {
    let fflags = libc::NOTE_WRITE
        | libc::NOTE_EXTEND
        | libc::NOTE_ATTRIB
        | libc::NOTE_RENAME
        | libc::NOTE_LINK
        | libc::NOTE_DELETE;
    let change = libc::kevent {
        ident: fd as usize,
        filter: libc::EVFILT_VNODE,
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: `kq_fd` is valid and `change` points to 1 initialized `kevent`.
    unsafe { libc::kevent(kq_fd, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) >= 0 }
}

// ── SocketWatcher: shared fixed-point plan helper ────────────────────────────

#[cfg(unix)]
const MAX_SOCKET_ARM_PASSES: usize = 8;

#[cfg(unix)]
struct SocketWatchPlan {
    dirs: Vec<(PathBuf, (u64, u64))>,
    extra_file: Option<(PathBuf, (u64, u64))>,
}

#[cfg(unix)]
fn collect_socket_watch_plan(
    socket_dir_target: &Path,
    extra_file: Option<&Path>,
) -> SocketWatchPlan {
    let mut dirs: Vec<(PathBuf, (u64, u64))> = Vec::new();
    let sock_dir = nearest_existing_dir(socket_dir_target);
    if let Some(id) = dir_dev_ino(&sock_dir) {
        dirs.push((sock_dir, id));
    }
    let mut extra_entry = None;
    if let Some(extra) = extra_file {
        let extra_dir = nearest_existing_dir(&target_dir_of(extra));
        if let Some(id) = dir_dev_ino(&extra_dir) {
            if !dirs.iter().any(|(_, existing)| *existing == id) {
                dirs.push((extra_dir, id));
            }
        }
        if let Some(id) = file_dev_ino(extra) {
            extra_entry = Some((extra.to_path_buf(), id));
        }
    }
    SocketWatchPlan {
        dirs,
        extra_file: extra_entry,
    }
}

// ── SocketWatcher: Linux (`inotify` + `poll`) ────────────────────────────────

#[cfg(target_os = "linux")]
/// Kernel-event wait over one socket path's directory (plus an optional extra file): wakes on
/// creation, replacement, `chmod` (the post-`listen` signal) or removal of that socket, on
/// [`WatchWake::trigger`], or when every [`WatchWake`] is dropped. Zero timers.
pub struct SocketWatcher {
    inotify_fd: OwnedFd,
    wake_r: OwnedFd,
    socket_dir_target: PathBuf,
    socket_name: Option<Vec<u8>>,
    extra_file: Option<PathBuf>,
    extra_file_name: Option<Vec<u8>>,
    extra_in_socket_dir: bool,
    /// Deduplicated watched directories keyed by `(dev, ino)` so replaced directories at the same
    /// path are detected and re-armed onto the new inode (`(path, dev_ino, wd)`).
    dir_watches: Vec<(PathBuf, (u64, u64), libc::c_int)>,
    extra_file_watch: Option<(PathBuf, (u64, u64), libc::c_int)>,
}

#[cfg(target_os = "linux")]
impl SocketWatcher {
    /// Creates an armed watcher for `socket_path` (and `extra_file`) with its wake handle.
    pub fn new(socket_path: PathBuf, extra_file: Option<PathBuf>) -> io::Result<(Self, WatchWake)> {
        let (mut watcher, wake) = Self::new_unarmed(socket_path, extra_file)?;
        watcher.arm();
        Ok((watcher, wake))
    }

    fn new_unarmed(
        socket_path: PathBuf,
        extra_file: Option<PathBuf>,
    ) -> io::Result<(Self, WatchWake)> {
        let inotify_fd = create_inotify()?;
        let (wake_r, wake) = make_wake_pipe()?;
        let socket_dir_target = target_dir_of(&socket_path);
        let socket_name = socket_path.file_name().map(|n| n.as_bytes().to_vec());
        let extra_file_name = extra_file
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.as_bytes().to_vec());
        let extra_in_socket_dir = extra_file
            .as_ref()
            .is_some_and(|p| target_dir_of(p) == socket_dir_target);
        let watcher = Self {
            inotify_fd,
            wake_r,
            socket_dir_target,
            socket_name,
            extra_file,
            extra_file_name,
            extra_in_socket_dir,
            dir_watches: Vec::new(),
            extra_file_watch: None,
        };
        Ok((watcher, wake))
    }

    /// Re-plans and applies kernel watches until a post-registration re-stat reaches a fixed point
    /// (bounded by `MAX_SOCKET_ARM_PASSES`), closing any race window where the socket directory
    /// or extra log file is created or replaced between planning and `inotify_add_watch`.
    pub fn arm(&mut self) {
        self.arm_with_hook(|_| {});
    }

    pub(crate) fn arm_with_hook(&mut self, mut after_plan: impl FnMut(usize)) {
        for pass in 0..MAX_SOCKET_ARM_PASSES {
            let plan =
                collect_socket_watch_plan(&self.socket_dir_target, self.extra_file.as_deref());
            after_plan(pass);
            if !self.apply_watch_plan(plan) {
                break;
            }
        }
    }

    fn apply_watch_plan(&mut self, plan: SocketWatchPlan) -> bool {
        // Socket directory watches creation/replacement/removal of the socket (not `IN_MODIFY`
        // on unrelated files in the same directory such as daemon logs).
        const DIR_MASK: u32 = libc::IN_CREATE
            | libc::IN_MOVED_TO
            | libc::IN_ATTRIB
            | libc::IN_DELETE
            | libc::IN_DELETE_SELF
            | libc::IN_MOVE_SELF;
        const FILE_MASK: u32 =
            libc::IN_MODIFY | libc::IN_ATTRIB | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;

        let mut changed = false;

        // Remove watches for directories we no longer want (or whose inode changed) before adding
        // new ones, so a reused kernel `wd` can never be removed right after being added.
        let old_watches = std::mem::take(&mut self.dir_watches);
        for (path, dev_ino, wd) in old_watches {
            if plan.dirs.iter().any(|(_, id)| *id == dev_ino) {
                self.dir_watches.push((path, dev_ino, wd));
            } else {
                inotify_rm_watch(self.inotify_fd.as_raw_fd(), wd);
                changed = true;
            }
        }
        for (dir, dev_ino) in plan.dirs {
            if !self.dir_watches.iter().any(|(_, id, _)| *id == dev_ino) {
                changed = true;
                if let Some(wd) = inotify_add_watch(self.inotify_fd.as_raw_fd(), &dir, DIR_MASK) {
                    self.dir_watches.push((dir, dev_ino, wd));
                }
            }
        }

        match plan.extra_file {
            Some((extra, dev_ino)) => {
                if self.extra_file_watch.as_ref().map(|(_, id, _)| *id) != Some(dev_ino) {
                    changed = true;
                    if let Some((_, _, old_wd)) = self.extra_file_watch.take() {
                        inotify_rm_watch(self.inotify_fd.as_raw_fd(), old_wd);
                    }
                    if let Some(wd) =
                        inotify_add_watch(self.inotify_fd.as_raw_fd(), &extra, FILE_MASK)
                    {
                        self.extra_file_watch = Some((extra, dev_ino, wd));
                    }
                }
            }
            None => {
                if let Some((_, _, old_wd)) = self.extra_file_watch.take() {
                    inotify_rm_watch(self.inotify_fd.as_raw_fd(), old_wd);
                    changed = true;
                }
            }
        }

        changed
    }

    /// Blocks until a watched path changes, a [`WatchWake`] fires, or every wake handle is gone.
    pub fn wait(&mut self) -> WatchEvent {
        self.wait_inner(None).unwrap_or(WatchEvent::Closed)
    }

    /// Blocks up to `timeout` for a filesystem event, explicit wake, or closure, returning `None`
    /// if `timeout` elapses with no event. Used solely to bridge the narrow `bind(2)`-to-`listen(2)`
    /// scheduler window while staying immediately interruptible by `WatchWake` / `Drop`.
    pub fn wait_timeout(&mut self, timeout: Duration) -> Option<WatchEvent> {
        self.wait_inner(Some(timeout))
    }

    fn wait_inner(&mut self, timeout: Option<Duration>) -> Option<WatchEvent> {
        let deadline = timeout.map(|d| Instant::now() + d);
        let mut fds = [
            libc::pollfd {
                fd: self.inotify_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: self.wake_r.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        loop {
            let timeout_ms: libc::c_int = match deadline {
                None => -1,
                Some(end) => {
                    let rem = end.checked_duration_since(Instant::now())?;
                    if rem.is_zero() {
                        return None;
                    }
                    rem.as_millis().clamp(1, i32::MAX as u128) as libc::c_int
                }
            };
            fds[0].revents = 0;
            fds[1].revents = 0;
            // SAFETY: `fds` points to 2 valid `pollfd` entries.
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
            if rc == 0 {
                return None;
            }
            if rc < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Some(WatchEvent::Closed);
            }
            if fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
            {
                if drain_wake_pipe(self.wake_r.as_raw_fd()) {
                    return Some(WatchEvent::Closed);
                }
                return Some(WatchEvent::Woken);
            }
            if fds[0].revents & (libc::POLLIN | libc::POLLERR) != 0 {
                if self.drain_inotify() {
                    return Some(WatchEvent::Changed);
                }
                // Only unrelated sibling files changed in the directory (e.g. `bus.log` or
                // `bus.sock` beside `mux.sock`): re-arm any dropped watches and keep sleeping.
                self.arm();
            }
        }
    }

    fn drain_inotify(&mut self) -> bool {
        let mut buf = [0u8; 4096];
        let socket_dir_wd = self
            .dir_watches
            .iter()
            .find(|(p, _, _)| *p == self.socket_dir_target)
            .map(|(_, _, wd)| *wd);
        let extra_dir_wd = self
            .extra_file
            .as_ref()
            .filter(|_| !self.extra_in_socket_dir)
            .and_then(|p| {
                let target = target_dir_of(p);
                self.dir_watches
                    .iter()
                    .find(|(dir, _, _)| *dir == target)
                    .map(|(_, _, wd)| *wd)
            });
        let hdr_size = std::mem::size_of::<libc::inotify_event>();
        let mut relevant = false;
        loop {
            // SAFETY: `inotify_fd` is non-blocking and `buf` is writable.
            let n = unsafe {
                libc::read(
                    self.inotify_fd.as_raw_fd(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if n <= 0 {
                if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            let len = n as usize;
            let mut offset = 0usize;
            while offset + hdr_size <= len {
                // SAFETY: `offset + hdr_size <= len` and `read_unaligned` has no alignment requirement.
                let ev: libc::inotify_event = unsafe {
                    std::ptr::read_unaligned(buf.as_ptr().add(offset).cast::<libc::inotify_event>())
                };
                let name_len = ev.len as usize;
                let next_offset = offset.saturating_add(hdr_size).saturating_add(name_len);
                if next_offset > len {
                    relevant = true;
                    break;
                }
                let name = if name_len > 0 {
                    let raw = &buf[offset + hdr_size..next_offset];
                    raw.split(|&b| b == 0).next().unwrap_or(&[])
                } else {
                    &[]
                };
                if (ev.mask & (libc::IN_Q_OVERFLOW | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF))
                    != 0
                {
                    relevant = true;
                } else if Some(ev.wd) == socket_dir_wd && !name.is_empty() {
                    if self.socket_name.as_deref() == Some(name)
                        || (self.extra_in_socket_dir
                            && self.extra_file_name.as_deref() == Some(name))
                    {
                        relevant = true;
                    }
                } else if Some(ev.wd) == extra_dir_wd && !name.is_empty() {
                    if self.extra_file_name.as_deref() == Some(name) {
                        relevant = true;
                    }
                } else {
                    // Event on `extra_file_watch` itself or an ancestor directory while waiting
                    // for `socket_dir_target` to be created.
                    relevant = true;
                }
                offset = next_offset;
            }
        }
        // Drop watches on deleted or replaced paths (by `(dev, ino)`) so the next `arm()`
        // re-attaches cleanly onto any replacement inode.
        let prev_dirs = std::mem::take(&mut self.dir_watches);
        for (path, dev_ino, wd) in prev_dirs {
            if dir_dev_ino(&path) == Some(dev_ino) {
                self.dir_watches.push((path, dev_ino, wd));
            } else {
                inotify_rm_watch(self.inotify_fd.as_raw_fd(), wd);
            }
        }
        if let Some((ref path, dev_ino, wd)) = self.extra_file_watch {
            if file_dev_ino(path) != Some(dev_ino) {
                inotify_rm_watch(self.inotify_fd.as_raw_fd(), wd);
                self.extra_file_watch = None;
            }
        }
        relevant
    }
}

// ── SocketWatcher: macOS / BSD (`kqueue` + `EVFILT_VNODE`) ───────────────────

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
))]
/// The `kqueue` form of the Linux `SocketWatcher`, with the same contract.
pub struct SocketWatcher {
    kq_fd: OwnedFd,
    wake_r: OwnedFd,
    socket_dir_target: PathBuf,
    extra_file: Option<PathBuf>,
    /// Deduplicated `EVFILT_VNODE` watches keyed by `(dev, ino)` so late-created or replaced
    /// directories and log files are detected and re-armed across fixed-point passes.
    watches: Vec<((u64, u64), OwnedFd)>,
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
))]
impl SocketWatcher {
    /// Creates an armed watcher for `socket_path` (and `extra_file`) with its wake handle.
    pub fn new(socket_path: PathBuf, extra_file: Option<PathBuf>) -> io::Result<(Self, WatchWake)> {
        let (mut watcher, wake) = Self::new_unarmed(socket_path, extra_file)?;
        watcher.arm();
        Ok((watcher, wake))
    }

    fn new_unarmed(
        socket_path: PathBuf,
        extra_file: Option<PathBuf>,
    ) -> io::Result<(Self, WatchWake)> {
        let kq_fd = create_kqueue()?;
        let (wake_r, wake) = make_wake_pipe()?;
        kqueue_register_read(kq_fd.as_raw_fd(), wake_r.as_raw_fd())?;

        let socket_dir_target = target_dir_of(&socket_path);
        let watcher = Self {
            kq_fd,
            wake_r,
            socket_dir_target,
            extra_file,
            watches: Vec::new(),
        };
        Ok((watcher, wake))
    }

    /// Re-plans and applies `EVFILT_VNODE` watches until a post-registration re-stat reaches a
    /// fixed point (bounded by `MAX_SOCKET_ARM_PASSES`), closing any plan-to-register window.
    pub fn arm(&mut self) {
        self.arm_with_hook(|_| {});
    }

    pub(crate) fn arm_with_hook(&mut self, mut after_plan: impl FnMut(usize)) {
        for pass in 0..MAX_SOCKET_ARM_PASSES {
            let plan =
                collect_socket_watch_plan(&self.socket_dir_target, self.extra_file.as_deref());
            after_plan(pass);
            if !self.apply_watch_plan(plan) {
                break;
            }
        }
    }

    fn apply_watch_plan(&mut self, plan: SocketWatchPlan) -> bool {
        let mut want: Vec<(PathBuf, (u64, u64))> =
            Vec::with_capacity(plan.dirs.len() + usize::from(plan.extra_file.is_some()));
        for (path, id) in plan.dirs {
            if !want.iter().any(|(_, existing)| *existing == id) {
                want.push((path, id));
            }
        }
        if let Some((path, id)) = plan.extra_file {
            if !want.iter().any(|(_, existing)| *existing == id) {
                want.push((path, id));
            }
        }
        let mut changed = false;
        let before = self.watches.len();
        self.watches
            .retain(|(id, _)| want.iter().any(|(_, want_id)| *want_id == *id));
        if self.watches.len() != before {
            changed = true;
        }
        for (path, want_id) in want {
            if !self.watches.iter().any(|(id, _)| *id == want_id) {
                changed = true;
                if let Some(fd) = open_vnode(&path) {
                    let actual_id = fd_dev_ino(fd.as_raw_fd()).unwrap_or(want_id);
                    if !self.watches.iter().any(|(id, _)| *id == actual_id)
                        && kqueue_register_vnode(self.kq_fd.as_raw_fd(), fd.as_raw_fd())
                    {
                        self.watches.push((actual_id, fd));
                    }
                }
            }
        }
        changed
    }

    /// Blocks until a watched path changes, a [`WatchWake`] fires, or every wake handle is gone.
    pub fn wait(&mut self) -> WatchEvent {
        self.wait_inner(None).unwrap_or(WatchEvent::Closed)
    }

    /// Blocks up to `timeout` for a `kevent`, explicit wake, or closure, returning `None` if
    /// `timeout` elapses with no event. Used solely to bridge the narrow `bind(2)`-to-`listen(2)`
    /// scheduler window while staying immediately interruptible by `WatchWake` / `Drop`.
    pub fn wait_timeout(&mut self, timeout: Duration) -> Option<WatchEvent> {
        self.wait_inner(Some(timeout))
    }

    fn wait_inner(&mut self, timeout: Option<Duration>) -> Option<WatchEvent> {
        let deadline = timeout.map(|d| Instant::now() + d);
        // SAFETY: `libc::kevent` is a plain C struct; zero-initialization is valid.
        let mut events: [libc::kevent; 8] = unsafe { std::mem::zeroed() };
        loop {
            let ts_storage = match deadline {
                None => None,
                Some(end) => {
                    let rem = end.checked_duration_since(Instant::now())?;
                    if rem.is_zero() {
                        return None;
                    }
                    Some(libc::timespec {
                        tv_sec: rem.as_secs() as libc::time_t,
                        tv_nsec: rem.subsec_nanos() as libc::c_long,
                    })
                }
            };
            let ts_ptr = ts_storage
                .as_ref()
                .map_or(std::ptr::null(), std::ptr::from_ref);
            // SAFETY: `kq_fd` is valid, `events` has room for 8 entries, and `ts_ptr` is null or
            // points to the initialized `ts_storage` on this stack frame.
            let n = unsafe {
                libc::kevent(
                    self.kq_fd.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    ts_ptr,
                )
            };
            if n == 0 {
                return None;
            }
            if n < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Some(WatchEvent::Closed);
            }
            let count = n as usize;
            let mut woke = false;
            let mut closed = false;
            let mut changed = false;
            for ev in &events[..count] {
                if ev.filter == libc::EVFILT_READ && ev.ident == self.wake_r.as_raw_fd() as usize {
                    if drain_wake_pipe(self.wake_r.as_raw_fd()) || (ev.flags & libc::EV_EOF) != 0 {
                        closed = true;
                    } else {
                        woke = true;
                    }
                } else if ev.filter == libc::EVFILT_VNODE {
                    changed = true;
                    if (ev.fflags & (libc::NOTE_DELETE | libc::NOTE_RENAME)) != 0 {
                        let ident = ev.ident;
                        self.watches
                            .retain(|(_, f)| f.as_raw_fd() as usize != ident);
                    }
                }
            }
            if closed {
                return Some(WatchEvent::Closed);
            }
            if woke {
                return Some(WatchEvent::Woken);
            }
            if changed {
                return Some(WatchEvent::Changed);
            }
        }
    }
}

// ── PathWatcher: multi-path background watcher (config & shaders) ────────────

#[cfg(unix)]
mod path_watch {
    use super::*;
    use std::thread::{self, JoinHandle};

    const MAX_SNAPSHOT_BYTES: u64 = 1024 * 1024;

    pub(super) struct UnixPathWatcher {
        stop_wr: Option<OwnedFd>,
        thread: Option<JoinHandle<()>>,
    }

    impl Drop for UnixPathWatcher {
        fn drop(&mut self) {
            // Closing the pipe write end immediately wakes `poll()` / `kevent()` with POLLHUP / EV_EOF.
            self.stop_wr.take();
            if let Some(h) = self.thread.take() {
                let _ = h.join();
            }
        }
    }

    impl UnixPathWatcher {
        pub(super) fn start(
            thread_name: &str,
            paths: Vec<PathBuf>,
            on_change: Arc<dyn Fn() + Send + Sync>,
        ) -> Option<(Self, Vec<Option<Vec<u8>>>)> {
            let (stop_rd, stop_wr) = match make_nonblocking_pipe() {
                Ok(pair) => pair,
                Err(e) => {
                    log::warn!("{thread_name}: stop pipe failed ({e}); live watch disabled");
                    return None;
                }
            };
            let mut backend = match Backend::new(paths.clone(), stop_rd) {
                Ok(b) => b,
                Err(e) => {
                    log::warn!("{thread_name}: OS watcher unavailable ({e}); live watch disabled");
                    return None;
                }
            };
            // Arm watches and capture the baseline snapshot BEFORE returning to the caller so
            // any edit written immediately after start is guaranteed to fire.
            backend.arm();
            let path_count = paths.len();
            let initial_snap = snapshot_files(&paths);
            let caller_snap: Vec<Option<Vec<u8>>> = initial_snap
                .iter()
                .cloned()
                .map(FileSnap::into_content)
                .collect();
            match thread::Builder::new()
                .name(thread_name.to_owned())
                .spawn(move || {
                    let mut last_snap = initial_snap;
                    loop {
                        match backend.wait() {
                            WaitResult::Closed => break,
                            WaitResult::Changed => {
                                backend.arm();
                                let next_snap = snapshot_files(&paths);
                                if next_snap != last_snap {
                                    last_snap = next_snap;
                                    on_change();
                                }
                            }
                        }
                    }
                }) {
                Ok(handle) => {
                    log::debug!("{thread_name}: watching {path_count} path(s)");
                    Some((
                        Self {
                            stop_wr: Some(stop_wr),
                            thread: Some(handle),
                        },
                        caller_snap,
                    ))
                }
                Err(e) => {
                    log::warn!(
                        "{thread_name}: spawning watcher thread failed ({e}); live watch disabled"
                    );
                    None
                }
            }
        }
    }

    enum WaitResult {
        Changed,
        Closed,
    }

    /// One watched path's change-detection baseline.
    ///
    /// Files up to [`MAX_SNAPSHOT_BYTES`] compare by content, so same-content rewrites stay
    /// silent. Larger files (e.g. a multi-MiB `cdylib` plugin) compare by identity and
    /// modification time instead of being ignored.
    #[derive(Clone, Debug, PartialEq, Eq)]
    enum FileSnap {
        /// Missing, unreadable, or not a regular file.
        Missing,
        Bytes(Vec<u8>),
        LargeMeta {
            dev: u64,
            ino: u64,
            len: u64,
            mtime_sec: i64,
            mtime_nsec: i64,
        },
    }

    impl FileSnap {
        fn of(path: &Path) -> Self {
            use std::os::unix::fs::MetadataExt as _;
            let Ok(meta) = std::fs::metadata(path) else {
                return Self::Missing;
            };
            if !meta.is_file() {
                return Self::Missing;
            }
            if meta.len() > MAX_SNAPSHOT_BYTES {
                return Self::LargeMeta {
                    dev: meta.dev(),
                    ino: meta.ino(),
                    len: meta.len(),
                    mtime_sec: meta.mtime(),
                    mtime_nsec: meta.mtime_nsec(),
                };
            }
            std::fs::read(path).map_or(Self::Missing, Self::Bytes)
        }

        /// The caller-facing baseline: content for small files, `None` otherwise.
        fn into_content(self) -> Option<Vec<u8>> {
            match self {
                Self::Bytes(bytes) => Some(bytes),
                Self::Missing | Self::LargeMeta { .. } => None,
            }
        }
    }

    fn snapshot_files(paths: &[PathBuf]) -> Vec<FileSnap> {
        paths.iter().map(|p| FileSnap::of(p)).collect()
    }

    type DevIno = (u64, u64);

    const MAX_ARM_PASSES: usize = 8;

    /// Deduplicated directory watch plan keyed by `(dev, ino)` so relative paths and symlinked
    /// directories share a single OS watch descriptor / vnode fd.
    struct WantedDir {
        dev_ino: DevIno,
        path: PathBuf,
        #[cfg(target_os = "linux")]
        exact_names: Vec<Vec<u8>>,
        #[cfg(target_os = "linux")]
        watch_ancestor_create: bool,
    }

    struct WatchPlan {
        dirs: Vec<WantedDir>,
        files: Vec<(PathBuf, DevIno)>,
    }

    fn register_dir_interest(
        wanted_dirs: &mut Vec<WantedDir>,
        target_dir: &Path,
        entry_name: Option<&[u8]>,
    ) {
        if let Some(id) = dir_dev_ino(target_dir) {
            if let Some(existing) = wanted_dirs.iter_mut().find(|d| d.dev_ino == id) {
                #[cfg(target_os = "linux")]
                match entry_name {
                    Some(name) if !name.is_empty() => {
                        if !existing.exact_names.iter().any(|n| n.as_slice() == name) {
                            existing.exact_names.push(name.to_vec());
                        }
                    }
                    _ => existing.watch_ancestor_create = true,
                }
                #[cfg(not(target_os = "linux"))]
                let _ = (existing, entry_name);
            } else {
                #[cfg(target_os = "linux")]
                let (exact_names, watch_ancestor_create) = match entry_name {
                    Some(name) if !name.is_empty() => (vec![name.to_vec()], false),
                    _ => (Vec::new(), true),
                };
                #[cfg(not(target_os = "linux"))]
                let _ = entry_name;
                wanted_dirs.push(WantedDir {
                    dev_ino: id,
                    path: target_dir.to_path_buf(),
                    #[cfg(target_os = "linux")]
                    exact_names,
                    #[cfg(target_os = "linux")]
                    watch_ancestor_create,
                });
            }
        } else {
            let anc = nearest_existing_dir(target_dir);
            if let Some(id) = dir_dev_ino(&anc) {
                if let Some(existing) = wanted_dirs.iter_mut().find(|d| d.dev_ino == id) {
                    #[cfg(target_os = "linux")]
                    {
                        existing.watch_ancestor_create = true;
                    }
                    #[cfg(not(target_os = "linux"))]
                    let _ = existing;
                } else {
                    wanted_dirs.push(WantedDir {
                        dev_ino: id,
                        path: anc,
                        #[cfg(target_os = "linux")]
                        exact_names: Vec::new(),
                        #[cfg(target_os = "linux")]
                        watch_ancestor_create: true,
                    });
                }
            }
        }
    }

    /// Walks all ancestor components of `dir` without following symlinks so any symlinked
    /// directory component (including nested or dangling dir symlinks) registers a watch on its
    /// parent directory filtered by the symlink's name.
    fn collect_symlink_dir_components(dir: &Path, wanted_dirs: &mut Vec<WantedDir>) {
        let mut cur = dir;
        loop {
            if let Some(name) = cur.file_name() {
                if let Ok(meta) = std::fs::symlink_metadata(cur) {
                    if meta.file_type().is_symlink() {
                        let parent = target_dir_of(cur);
                        register_dir_interest(wanted_dirs, &parent, Some(name.as_bytes()));
                        // If the symlinked directory is currently dangling, also watch the nearest
                        // existing ancestor of its target chain so creating the target wakes us.
                        if dir_dev_ino(cur).is_none() {
                            let mut target_cur = cur.to_path_buf();
                            for _ in 0..16 {
                                let Ok(link) = std::fs::read_link(&target_cur) else {
                                    break;
                                };
                                let base_dir = target_dir_of(&target_cur);
                                let base = std::fs::canonicalize(&base_dir).unwrap_or(base_dir);
                                let next = if link.is_absolute() {
                                    link
                                } else {
                                    base.join(link)
                                };
                                register_dir_interest(wanted_dirs, &next, None);
                                if std::fs::symlink_metadata(&next)
                                    .is_ok_and(|m| m.file_type().is_symlink())
                                {
                                    target_cur = next;
                                } else {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            match cur.parent() {
                Some(parent) if !parent.as_os_str().is_empty() && parent != cur => cur = parent,
                _ => break,
            }
        }
    }

    fn collect_watch_plan(targets: &[PathBuf]) -> WatchPlan {
        let mut wanted_dirs: Vec<WantedDir> = Vec::new();
        let mut wanted_files: Vec<(PathBuf, DevIno)> = Vec::new();

        for file_path in targets {
            let mut cur = file_path.clone();
            for _ in 0..16 {
                let cur_dir = target_dir_of(&cur);
                collect_symlink_dir_components(&cur_dir, &mut wanted_dirs);
                register_dir_interest(
                    &mut wanted_dirs,
                    &cur_dir,
                    cur.file_name().map(|n| n.as_bytes()),
                );
                if let Ok(meta) = std::fs::symlink_metadata(&cur) {
                    if meta.file_type().is_symlink() {
                        if let Ok(link) = std::fs::read_link(&cur) {
                            let base = std::fs::canonicalize(&cur_dir).unwrap_or(cur_dir);
                            cur = if link.is_absolute() {
                                link
                            } else {
                                base.join(link)
                            };
                            continue;
                        }
                    }
                }
                if let Ok(canon) = std::fs::canonicalize(&cur) {
                    let canon_dir = target_dir_of(&canon);
                    register_dir_interest(
                        &mut wanted_dirs,
                        &canon_dir,
                        canon.file_name().map(|n| n.as_bytes()),
                    );
                }
                break;
            }
            if let Some(id) = file_dev_ino(file_path) {
                if !wanted_files.iter().any(|(_, existing)| *existing == id) {
                    wanted_files.push((file_path.clone(), id));
                }
            }
        }

        WatchPlan {
            dirs: wanted_dirs,
            files: wanted_files,
        }
    }

    // ── Linux (`inotify` + `poll`) ───────────────────────────────────────────

    #[cfg(target_os = "linux")]
    pub(super) struct DirWatch {
        pub(super) dev_ino: (u64, u64),
        pub(super) wd: libc::c_int,
        pub(super) exact_names: Vec<Vec<u8>>,
        pub(super) watch_ancestor_create: bool,
    }

    #[cfg(target_os = "linux")]
    pub(super) struct FileWatch {
        pub(super) dev_ino: (u64, u64),
        pub(super) wd: libc::c_int,
    }

    #[cfg(target_os = "linux")]
    pub(super) struct Backend {
        pub(super) inotify_fd: OwnedFd,
        stop_rd: OwnedFd,
        targets: Vec<PathBuf>,
        /// Deduplicated by `(dev, ino)` so relative paths and symlinked directories never share
        /// duplicate `wd` entries and replaced directories (even while an old fd is held open)
        /// are detected and re-armed onto the new inode.
        pub(super) dir_watches: Vec<DirWatch>,
        /// Deduplicated by `(dev, ino)` so atomic replaces (including symlink targets while an
        /// old inode is held open) are detected and re-armed onto the new inode.
        pub(super) file_watches: Vec<FileWatch>,
    }

    #[cfg(target_os = "linux")]
    impl Backend {
        pub(super) fn new(paths: Vec<PathBuf>, stop_rd: OwnedFd) -> io::Result<Self> {
            let inotify_fd = create_inotify()?;
            Ok(Self {
                inotify_fd,
                stop_rd,
                targets: paths,
                dir_watches: Vec::new(),
                file_watches: Vec::new(),
            })
        }

        pub(super) fn arm(&mut self) {
            self.arm_with_hook(|_| {});
        }

        /// Re-plans and applies kernel watches until a post-registration re-stat reaches a fixed
        /// point (bounded by `MAX_ARM_PASSES`). Any directory or file created in the window
        /// between planning and `inotify_add_watch` is caught on the next pass, and anything
        /// created after the final re-stat hits an already-registered watch.
        pub(super) fn arm_with_hook(&mut self, mut after_plan: impl FnMut(usize)) {
            for pass in 0..MAX_ARM_PASSES {
                let plan = collect_watch_plan(&self.targets);
                after_plan(pass);
                if !self.apply_watch_plan(plan) {
                    break;
                }
            }
        }

        fn apply_watch_plan(&mut self, plan: WatchPlan) -> bool {
            const DIR_MASK: u32 = libc::IN_CLOSE_WRITE
                | libc::IN_MOVED_TO
                | libc::IN_MOVED_FROM
                | libc::IN_CREATE
                | libc::IN_DELETE
                | libc::IN_DELETE_SELF
                | libc::IN_MOVE_SELF;
            const FILE_MASK: u32 =
                libc::IN_CLOSE_WRITE | libc::IN_ATTRIB | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;

            let WatchPlan {
                dirs: wanted_dirs,
                files: wanted_files,
            } = plan;
            let mut changed = false;

            let old_dirs = std::mem::take(&mut self.dir_watches);
            for mut dw in old_dirs {
                if let Some(wanted) = wanted_dirs.iter().find(|w| w.dev_ino == dw.dev_ino) {
                    if dw.exact_names != wanted.exact_names
                        || dw.watch_ancestor_create != wanted.watch_ancestor_create
                    {
                        dw.exact_names = wanted.exact_names.clone();
                        dw.watch_ancestor_create = wanted.watch_ancestor_create;
                        changed = true;
                    }
                    self.dir_watches.push(dw);
                } else {
                    inotify_rm_watch(self.inotify_fd.as_raw_fd(), dw.wd);
                    changed = true;
                }
            }
            for wanted in wanted_dirs {
                if !self
                    .dir_watches
                    .iter()
                    .any(|dw| dw.dev_ino == wanted.dev_ino)
                {
                    changed = true;
                    if let Some(wd) =
                        inotify_add_watch(self.inotify_fd.as_raw_fd(), &wanted.path, DIR_MASK)
                    {
                        if let Some(existing) = self.dir_watches.iter_mut().find(|d| d.wd == wd) {
                            for name in wanted.exact_names {
                                if !existing.exact_names.contains(&name) {
                                    existing.exact_names.push(name);
                                }
                            }
                            existing.watch_ancestor_create |= wanted.watch_ancestor_create;
                        } else {
                            self.dir_watches.push(DirWatch {
                                dev_ino: wanted.dev_ino,
                                wd,
                                exact_names: wanted.exact_names,
                                watch_ancestor_create: wanted.watch_ancestor_create,
                            });
                        }
                    }
                }
            }

            let old_files = std::mem::take(&mut self.file_watches);
            for fw in old_files {
                if wanted_files.iter().any(|(_, id)| *id == fw.dev_ino) {
                    self.file_watches.push(fw);
                } else {
                    inotify_rm_watch(self.inotify_fd.as_raw_fd(), fw.wd);
                    changed = true;
                }
            }
            for (file, dev_ino) in wanted_files {
                if !self.file_watches.iter().any(|fw| fw.dev_ino == dev_ino) {
                    changed = true;
                    if let Some(wd) =
                        inotify_add_watch(self.inotify_fd.as_raw_fd(), &file, FILE_MASK)
                    {
                        if !self.file_watches.iter().any(|fw| fw.wd == wd) {
                            self.file_watches.push(FileWatch { dev_ino, wd });
                        }
                    }
                }
            }
            changed
        }

        fn wait(&mut self) -> WaitResult {
            let mut pfds = [
                libc::pollfd {
                    fd: self.inotify_fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.stop_rd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            loop {
                pfds[0].revents = 0;
                pfds[1].revents = 0;
                // SAFETY: `pfds` holds two valid open fds; timeout -1 blocks without polling.
                let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
                if rc < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return WaitResult::Closed;
                }
                if pfds[1].revents != 0 {
                    return WaitResult::Closed;
                }
                if pfds[0].revents & (libc::POLLIN | libc::POLLERR) != 0 {
                    if self.drain_inotify() {
                        return WaitResult::Changed;
                    }
                    self.arm();
                }
            }
        }

        pub(super) fn drain_inotify(&mut self) -> bool {
            let mut buf = [0u8; 4096];
            let mut relevant = false;
            let mut overflow = false;
            let mut ignored_wds: Vec<libc::c_int> = Vec::new();
            let mut rm_wds: Vec<libc::c_int> = Vec::new();

            loop {
                // SAFETY: `inotify_fd` is non-blocking and `buf` is writable.
                let n = unsafe {
                    libc::read(
                        self.inotify_fd.as_raw_fd(),
                        buf.as_mut_ptr().cast::<libc::c_void>(),
                        buf.len(),
                    )
                };
                if n <= 0 {
                    if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                self.parse_inotify_bytes(
                    &buf[..n as usize],
                    &mut relevant,
                    &mut overflow,
                    &mut ignored_wds,
                    &mut rm_wds,
                );
            }

            self.finalize_inotify_batch(overflow, &ignored_wds, &mut rm_wds);
            relevant
        }

        #[cfg(test)]
        pub(super) fn process_raw_events(&mut self, data: &[u8]) -> bool {
            let mut relevant = false;
            let mut overflow = false;
            let mut ignored_wds: Vec<libc::c_int> = Vec::new();
            let mut rm_wds: Vec<libc::c_int> = Vec::new();
            self.parse_inotify_bytes(
                data,
                &mut relevant,
                &mut overflow,
                &mut ignored_wds,
                &mut rm_wds,
            );
            self.finalize_inotify_batch(overflow, &ignored_wds, &mut rm_wds);
            relevant
        }

        fn parse_inotify_bytes(
            &self,
            data: &[u8],
            relevant: &mut bool,
            overflow: &mut bool,
            ignored_wds: &mut Vec<libc::c_int>,
            rm_wds: &mut Vec<libc::c_int>,
        ) {
            let hdr_size = std::mem::size_of::<libc::inotify_event>();
            let len = data.len();
            let mut offset = 0usize;
            while offset + hdr_size <= len {
                // SAFETY: `offset + hdr_size <= len` and `read_unaligned` needs no alignment.
                let ev: libc::inotify_event = unsafe {
                    std::ptr::read_unaligned(
                        data.as_ptr().add(offset).cast::<libc::inotify_event>(),
                    )
                };
                let name_len = ev.len as usize;
                let next_offset = offset.saturating_add(hdr_size).saturating_add(name_len);
                if next_offset > len {
                    *relevant = true;
                    break;
                }
                let name = if name_len > 0 {
                    let raw = &data[offset + hdr_size..next_offset];
                    raw.split(|&b| b == 0).next().unwrap_or(&[])
                } else {
                    &[]
                };

                if (ev.mask & libc::IN_Q_OVERFLOW) != 0 {
                    *overflow = true;
                    *relevant = true;
                } else if (ev.mask & (libc::IN_IGNORED | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF))
                    != 0
                {
                    let is_known = self.dir_watches.iter().any(|d| d.wd == ev.wd)
                        || self.file_watches.iter().any(|f| f.wd == ev.wd);
                    if (ev.mask & libc::IN_IGNORED) != 0 {
                        ignored_wds.push(ev.wd);
                        if is_known {
                            *relevant = true;
                        }
                    } else {
                        // Unlike `IN_IGNORED`, `IN_MOVE_SELF` (and `IN_DELETE_SELF` while another
                        // fd is open) does NOT remove the kernel watch; explicitly `rm_watch` it.
                        rm_wds.push(ev.wd);
                        *relevant = true;
                    }
                } else if self.file_watches.iter().any(|fw| fw.wd == ev.wd) {
                    *relevant = true;
                } else if let Some(dw) = self.dir_watches.iter().find(|dw| dw.wd == ev.wd) {
                    let matched_exact =
                        !name.is_empty() && dw.exact_names.iter().any(|n| n.as_slice() == name);
                    let matched_ancestor = dw.watch_ancestor_create
                        && (ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO)) != 0;
                    if matched_exact || matched_ancestor {
                        *relevant = true;
                    }
                }
                offset = next_offset;
            }
        }

        fn finalize_inotify_batch(
            &mut self,
            overflow: bool,
            ignored_wds: &[libc::c_int],
            rm_wds: &mut Vec<libc::c_int>,
        ) {
            if overflow {
                // `IN_Q_OVERFLOW` may have dropped `IN_DELETE_SELF`/`IN_MOVE_SELF`/`IN_IGNORED`;
                // tear down every watch so the following `arm()` rebuilds from scratch.
                let mut wds: Vec<libc::c_int> = self
                    .dir_watches
                    .drain(..)
                    .map(|d| d.wd)
                    .chain(self.file_watches.drain(..).map(|f| f.wd))
                    .collect();
                wds.sort_unstable();
                wds.dedup();
                for wd in wds {
                    if !ignored_wds.contains(&wd) {
                        inotify_rm_watch(self.inotify_fd.as_raw_fd(), wd);
                    }
                }
                return;
            }

            rm_wds.sort_unstable();
            rm_wds.dedup();
            for &wd in rm_wds.iter() {
                if !ignored_wds.contains(&wd) {
                    inotify_rm_watch(self.inotify_fd.as_raw_fd(), wd);
                }
            }
            if !ignored_wds.is_empty() || !rm_wds.is_empty() {
                self.dir_watches
                    .retain(|d| !ignored_wds.contains(&d.wd) && !rm_wds.contains(&d.wd));
                self.file_watches
                    .retain(|f| !ignored_wds.contains(&f.wd) && !rm_wds.contains(&f.wd));
            }
        }
    }

    // ── macOS / BSD (`kqueue` + `EVFILT_VNODE`) ──────────────────────────────

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    ))]
    pub(super) struct VnodeWatch {
        pub(super) dev_ino: (u64, u64),
        fd: OwnedFd,
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    ))]
    pub(super) struct Backend {
        kq_fd: OwnedFd,
        stop_rd: OwnedFd,
        targets: Vec<PathBuf>,
        pub(super) watches: Vec<VnodeWatch>,
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    ))]
    impl Backend {
        pub(super) fn new(paths: Vec<PathBuf>, stop_rd: OwnedFd) -> io::Result<Self> {
            let kq_fd = create_kqueue()?;
            kqueue_register_read(kq_fd.as_raw_fd(), stop_rd.as_raw_fd())?;
            Ok(Self {
                kq_fd,
                stop_rd,
                targets: paths,
                watches: Vec::new(),
            })
        }

        pub(super) fn arm(&mut self) {
            self.arm_with_hook(|_| {});
        }

        /// Re-plans and applies `EVFILT_VNODE` watches until a post-registration re-stat reaches a
        /// fixed point (bounded by `MAX_ARM_PASSES`). Any directory or file created in the window
        /// between planning and `kevent(EV_ADD)` is caught on the next pass, and anything created
        /// after the final re-stat hits an already-registered watch.
        pub(super) fn arm_with_hook(&mut self, mut after_plan: impl FnMut(usize)) {
            for pass in 0..MAX_ARM_PASSES {
                let plan = collect_watch_plan(&self.targets);
                after_plan(pass);
                if !self.apply_watch_plan(plan) {
                    break;
                }
            }
        }

        fn apply_watch_plan(&mut self, plan: WatchPlan) -> bool {
            let WatchPlan {
                dirs: wanted_dirs,
                files: wanted_files,
            } = plan;
            let mut want: Vec<(PathBuf, DevIno)> =
                Vec::with_capacity(wanted_dirs.len() + wanted_files.len());
            for d in wanted_dirs {
                if !want.iter().any(|(_, id)| *id == d.dev_ino) {
                    want.push((d.path, d.dev_ino));
                }
            }
            for (path, dev_ino) in wanted_files {
                if !want.iter().any(|(_, id)| *id == dev_ino) {
                    want.push((path, dev_ino));
                }
            }
            let mut changed = false;
            let before = self.watches.len();
            self.watches
                .retain(|w| want.iter().any(|(_, id)| *id == w.dev_ino));
            if self.watches.len() != before {
                changed = true;
            }
            for (path, want_id) in want {
                if !self.watches.iter().any(|w| w.dev_ino == want_id) {
                    changed = true;
                    if let Some(fd) = open_vnode(&path) {
                        let actual_id = fd_dev_ino(fd.as_raw_fd()).unwrap_or(want_id);
                        if !self.watches.iter().any(|w| w.dev_ino == actual_id)
                            && kqueue_register_vnode(self.kq_fd.as_raw_fd(), fd.as_raw_fd())
                        {
                            self.watches.push(VnodeWatch {
                                dev_ino: actual_id,
                                fd,
                            });
                        }
                    }
                }
            }
            changed
        }

        fn wait(&mut self) -> WaitResult {
            // SAFETY: `libc::kevent` is a plain C struct; zero-initialization is valid.
            let mut events: [libc::kevent; 8] = unsafe { std::mem::zeroed() };
            loop {
                // SAFETY: `kq_fd` is valid and `events` has room for 8 entries; null timeout blocks.
                let n = unsafe {
                    libc::kevent(
                        self.kq_fd.as_raw_fd(),
                        std::ptr::null(),
                        0,
                        events.as_mut_ptr(),
                        events.len() as libc::c_int,
                        std::ptr::null(),
                    )
                };
                if n < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return WaitResult::Closed;
                }
                let mut changed = false;
                for ev in &events[..n as usize] {
                    if ev.filter == libc::EVFILT_READ
                        && ev.ident == self.stop_rd.as_raw_fd() as usize
                    {
                        return WaitResult::Closed;
                    }
                    if ev.filter == libc::EVFILT_VNODE {
                        changed = true;
                        if (ev.fflags & (libc::NOTE_DELETE | libc::NOTE_RENAME)) != 0 {
                            let ident = ev.ident;
                            self.watches.retain(|w| w.fd.as_raw_fd() as usize != ident);
                        }
                    }
                }
                if changed {
                    return WaitResult::Changed;
                }
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::DirBuilderExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    struct TmpDir(PathBuf);

    impl TmpDir {
        fn new(tag: &str) -> Self {
            let path = PathBuf::from(format!("/tmp/g3d-fsw-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&path)
                .unwrap();
            Self(path)
        }
    }

    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn fs_watch_wakes_immediately_on_file_create_modify_and_explicit_wake() {
        let dir = TmpDir::new("basic");
        let sock = dir.0.join("termd-test.sock");
        let log = dir.0.join("termd-test.log");
        fs::write(&log, b"boot\n").unwrap();

        let (mut watcher, wake) = SocketWatcher::new(sock.clone(), Some(log.clone())).unwrap();
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            for _ in 0..4 {
                watcher.arm();
                let ev = watcher.wait();
                let stop = ev == WatchEvent::Closed;
                let _ = tx.send(ev);
                if stop {
                    break;
                }
            }
        });

        // 1. Explicit wake via self-pipe.
        wake.trigger();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            WatchEvent::Woken
        );

        // 2. Creating the socket file in the watched directory wakes cleanly.
        fs::write(&sock, b"").unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            WatchEvent::Changed
        );

        // 3. Appending to the watched log file wakes cleanly (brain_failed SIGHUP recovery).
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&log).unwrap();
        f.write_all(b"brain started\n").unwrap();
        drop(f);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            WatchEvent::Changed
        );

        // 4. Dropping the last `WatchWake` closes the pipe and exits the watcher cleanly.
        drop(wake);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            WatchEvent::Closed
        );
        handle.join().unwrap();
    }

    #[test]
    fn socket_watcher_arm_reaches_fixed_point_across_plan_to_register_create_and_replace() {
        // Reproduces the plan-then-register window on `SocketWatcher` (both Linux `inotify` and
        // macOS `kqueue`):
        // - Pass 0 plans the parent dir while `sub` does not yet exist; `sub` is created before
        //   registration.
        // - Pass 1 plans `sub` while `termd.log` does not yet exist; `termd.log` is created before
        //   registration.
        // Fixed-point `arm_with_hook` must re-plan until BOTH `sub` and `termd.log` are armed, and
        // replacing `termd.log` at the same path must re-arm onto its new `(dev, ino)`.
        let dir = TmpDir::new("sock-arm-fp");
        let sub = dir.0.join("g3d");
        let sock = sub.join("termd-ret.sock");
        let log = sub.join("termd-ret.log");

        let (mut watcher, _wake) =
            SocketWatcher::new_unarmed(sock.clone(), Some(log.clone())).unwrap();
        let mut passes = 0usize;
        watcher.arm_with_hook(|pass| {
            passes += 1;
            if pass == 0 {
                fs::create_dir(&sub).unwrap();
            } else if pass == 1 {
                fs::write(&log, b"boot\n").unwrap();
            }
        });
        assert!(
            passes >= 3,
            "SocketWatcher fixed-point arm must re-plan after raced creates (passes={passes})"
        );
        let sub_id = dir_dev_ino(&sub).unwrap();
        let log_id = file_dev_ino(&log).unwrap();

        #[cfg(target_os = "linux")]
        {
            assert!(
                watcher.dir_watches.iter().any(|(_, id, _)| *id == sub_id),
                "socket subdir created between plan and inotify_add_watch must be armed"
            );
            assert_eq!(
                watcher.extra_file_watch.as_ref().map(|(_, id, _)| *id),
                Some(log_id),
                "extra log created between plan and inotify_add_watch must be armed"
            );
        }
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly",
        ))]
        {
            assert!(
                watcher.watches.iter().any(|(id, _)| *id == sub_id),
                "socket subdir created between plan and kevent(EV_ADD) must be armed"
            );
            assert!(
                watcher.watches.iter().any(|(id, _)| *id == log_id),
                "extra log created between plan and kevent(EV_ADD) must be armed"
            );
        }

        // Replacing `log` at the same path (new inode) must re-arm onto the new `(dev, ino)`.
        let tmp_log = sub.join("termd-ret.log.new");
        fs::write(&tmp_log, b"rotated\n").unwrap();
        fs::rename(&tmp_log, &log).unwrap();
        let new_log_id = file_dev_ino(&log).unwrap();
        watcher.arm();
        #[cfg(target_os = "linux")]
        assert_eq!(
            watcher.extra_file_watch.as_ref().map(|(_, id, _)| *id),
            Some(new_log_id),
        );
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly",
        ))]
        assert!(watcher.watches.iter().any(|(id, _)| *id == new_log_id));

        // Creating the socket file now wakes `wait_timeout` cleanly as `Some(WatchEvent::Changed)`.
        let _ = watcher.wait_timeout(Duration::from_millis(1));
        fs::write(&sock, b"").unwrap();
        assert_eq!(
            watcher.wait_timeout(Duration::from_secs(5)),
            Some(WatchEvent::Changed)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fs_watch_ignores_unrelated_sibling_files_in_socket_dir() {
        let dir = TmpDir::new("sibling-filter");
        let sock = dir.0.join("mux.sock");
        let unrelated = dir.0.join("bus.log");

        let (mut watcher, wake) = SocketWatcher::new(sock.clone(), None).unwrap();
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || loop {
            watcher.arm();
            let ev = watcher.wait();
            let stop = ev == WatchEvent::Closed;
            let _ = tx.send(ev);
            if stop {
                break;
            }
        });

        // Creating, modifying, and deleting sibling files beside `mux.sock` must NOT wake
        // `SocketWatcher::wait()`, so bus log churn never triggers spurious dials.
        fs::write(&unrelated, b"line 1\n").unwrap();
        fs::remove_file(&unrelated).unwrap();
        // Prove the watcher processed those events silently by triggering an explicit wake
        // afterwards: `Woken` arrives first (zero `Changed` events queued ahead of it!).
        wake.trigger();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            WatchEvent::Woken
        );

        // Creating the target `mux.sock` itself MUST wake with `Changed` immediately.
        fs::write(&sock, b"").unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            WatchEvent::Changed
        );

        drop(wake);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            WatchEvent::Closed
        );
        handle.join().unwrap();
    }

    #[test]
    fn path_watcher_wakes_on_changes_to_files_over_the_content_snapshot_cap() {
        use std::os::unix::fs::MetadataExt as _;

        let dir = TmpDir::new("path-large");
        let target = dir.0.join("libplugin.so");
        let sibling = dir.0.join("libother.so");
        let big = vec![0xA5_u8; 2 * 1024 * 1024];
        fs::write(&target, &big).unwrap();
        let old_ino = fs::metadata(&target).unwrap().ino();

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let target_cb = target.clone();
        let (tx, rx) = mpsc::channel::<u64>();
        let (watcher, snap) = PathWatcher::start_with_snapshot(
            "test-path-watch-large",
            vec![target.clone()],
            Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::SeqCst);
                let ino = fs::metadata(&target_cb).map(|m| m.ino()).unwrap_or(0);
                let _ = tx.send(ino);
            }),
        )
        .expect("path watcher should start");
        // Over the cap the caller-facing baseline carries no content.
        assert_eq!(snap, vec![None]);

        // Sibling churn stays silent: record the target inode seen by each wake. If sibling churn
        // spuriously woke the watcher, the first wake carries `old_ino != new_ino` and fails.
        fs::write(&sibling, &big).unwrap();
        fs::remove_file(&sibling).unwrap();

        // An atomic rename of a new large build wakes (new inode).
        let staged = dir.0.join(".libplugin.so.new");
        let mut next = big.clone();
        next[0] = 0x5A;
        fs::write(&staged, &next).unwrap();
        let new_ino = fs::metadata(&staged).unwrap().ino();
        assert_ne!(old_ino, new_ino);
        fs::rename(&staged, &target).unwrap();
        let first_wake_ino = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("atomic replace of a >1 MiB file must wake watcher");
        assert_eq!(
            first_wake_ino, new_ino,
            "first wake must observe the renamed inode (sibling churn would have reported old_ino)"
        );
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            1,
            "sibling churn must emit zero wakeups before the atomic rename"
        );
        while rx.try_recv().is_ok() {}

        // An in-place append (same inode, new length and mtime) wakes too.
        let before = wakes.load(Ordering::SeqCst);
        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new().append(true).open(&target).unwrap();
            f.write_all(b"tail").unwrap();
        }
        rx.recv_timeout(Duration::from_secs(5))
            .expect("in-place growth of a >1 MiB file must wake watcher");
        assert!(wakes.load(Ordering::SeqCst) > before);
        drop(watcher);
    }

    #[test]
    fn path_watcher_emits_zero_idle_or_sibling_wakes_and_wakes_on_real_edit() {
        let dir = TmpDir::new("path-zero-idle");
        let target = dir.0.join("wall_cells.wgsl");
        let sibling = dir.0.join("unrelated.wgsl");
        fs::write(&target, b"v1").unwrap();

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let (tx, rx) = mpsc::channel::<()>();
        let (watcher, snap) = PathWatcher::start_with_snapshot(
            "test-path-watch",
            vec![target.clone()],
            Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::SeqCst);
                let _ = tx.send(());
            }),
        )
        .expect("path watcher should start");
        assert_eq!(snap, vec![Some(b"v1".to_vec())]);

        // Unrelated sibling churn + identical atomic replace of target must produce zero wakeups.
        // Atomic rename avoids a transient 0-byte `O_TRUNC` window on macOS `kqueue`.
        fs::write(&sibling, b"noise").unwrap();
        fs::remove_file(&sibling).unwrap();
        let identical = dir.0.join(".wall_cells.wgsl.same");
        fs::write(&identical, b"v1").unwrap();
        fs::rename(&identical, &target).unwrap();
        assert!(
            matches!(
                rx.recv_timeout(Duration::from_millis(250)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "idle/sibling/same-content writes must emit zero wakeups"
        );
        assert_eq!(wakes.load(Ordering::SeqCst), 0);

        // Real edit wakes immediately (`>= 1`: macOS kqueue can fire on both O_TRUNC and write).
        fs::write(&target, b"v2").unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("real content change must wake watcher");
        while rx.try_recv().is_ok() {}
        assert!(wakes.load(Ordering::SeqCst) >= 1);

        // Dropping joins cleanly, drops the wake sender, and stops further wakes.
        drop(watcher);
        while rx.try_recv().is_ok() {}
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        let wakes_after_drop = wakes.load(Ordering::SeqCst);
        fs::write(&target, b"v3").unwrap();
        assert_eq!(wakes.load(Ordering::SeqCst), wakes_after_drop);
    }

    #[test]
    fn path_watcher_recovers_after_watched_dir_delete_and_recreate_while_fd_held() {
        let dir = TmpDir::new("dir-recreate-held-fd");
        let sub = dir.0.join("sub");
        let cfg = sub.join("config.toml");
        fs::create_dir(&sub).unwrap();
        fs::write(&cfg, b"v1").unwrap();
        let old_sub_id = dir_dev_ino(&sub).unwrap();

        // 1. Drive `Backend` directly (zero thread scheduling race between `remove_file` and
        //    `remove_dir`): hold an open directory fd on `sub` so Linux emits no
        //    `IN_DELETE_SELF`/`IN_IGNORED` on `rmdir`, then delete + recreate `sub` before `arm()`.
        let (stop_rd, _stop_wr) = make_nonblocking_pipe().unwrap();
        let mut backend = path_watch::Backend::new(vec![cfg.clone()], stop_rd).unwrap();
        backend.arm();

        let _held_dir = fs::File::open(&sub).unwrap();
        fs::remove_file(&cfg).unwrap();
        fs::remove_dir(&sub).unwrap();
        fs::create_dir(&sub).unwrap();
        let new_sub_id = dir_dev_ino(&sub).unwrap();
        assert_ne!(new_sub_id, old_sub_id, "recreated dir must get a new inode");

        #[cfg(target_os = "linux")]
        {
            // Drain the file-deletion event first: `old_sub_id` is still in `dir_watches` because
            // `_held_dir` suppressed `IN_DELETE_SELF`/`IN_IGNORED` on the unlinked directory.
            assert!(poll_readable(backend.inotify_fd.as_raw_fd(), 1000));
            assert!(backend.drain_inotify());
            assert!(
                backend.dir_watches.iter().any(|d| d.dev_ino == old_sub_id),
                "unlinked dir with held fd should still be tracked until arm() checks (dev, ino)"
            );
        }

        // `arm()` must detect the `(dev, ino)` change, drop the stale unlinked dir watch, and
        // attach a fresh watch onto `new_sub_id`.
        backend.arm();

        #[cfg(target_os = "linux")]
        {
            assert!(
                !backend.dir_watches.iter().any(|d| d.dev_ino == old_sub_id),
                "stale watch on unlinked dir inode must be removed"
            );
            assert!(
                backend.dir_watches.iter().any(|d| d.dev_ino == new_sub_id),
                "fresh watch on recreated dir inode must be armed"
            );
            // Drain any `IN_IGNORED` echo from removing the stale watch, then verify writing a
            // new file in the recreated dir wakes the fresh kernel watch while `_held_dir` is open.
            let _ = backend.drain_inotify();
            fs::write(&cfg, b"v2").unwrap();
            assert!(poll_readable(backend.inotify_fd.as_raw_fd(), 1000));
            assert!(
                backend.drain_inotify(),
                "fresh watch on recreated dir must detect new file while old dir fd is held"
            );
        }
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly",
        ))]
        {
            assert!(
                !backend.watches.iter().any(|w| w.dev_ino == old_sub_id),
                "stale kqueue vnode watch on unlinked dir inode must be removed"
            );
            assert!(
                backend.watches.iter().any(|w| w.dev_ino == new_sub_id),
                "fresh kqueue vnode watch on recreated dir inode must be armed"
            );
        }
        drop(_held_dir);
        drop(backend);

        // 2. End-to-end race-free `PathWatcher` test using atomic `rename` + `create_dir`
        //    (no separate `remove_file` window before the directory swap).
        let sub2 = dir.0.join("sub2");
        let moved_sub2 = dir.0.join("sub2.old");
        let cfg2 = sub2.join("config.toml");
        fs::create_dir(&sub2).unwrap();
        fs::write(&cfg2, b"v1").unwrap();

        let (tx, rx) = mpsc::channel::<()>();
        let watcher = PathWatcher::start(
            "test-dir-recreate",
            vec![cfg2.clone()],
            Arc::new(move || {
                let _ = tx.send(());
            }),
        )
        .expect("path watcher should start");

        let _held_dir2 = fs::File::open(&sub2).unwrap();
        fs::rename(&sub2, &moved_sub2).unwrap();
        fs::create_dir(&sub2).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("renaming watched dir aside must wake watcher");
        while rx.try_recv().is_ok() {}

        fs::write(&cfg2, b"v2").unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("writing file in recreated dir while old dir fd is held must wake watcher");

        drop(_held_dir2);
        drop(watcher);
    }

    #[test]
    fn path_watcher_detects_dangling_symlink_creation_and_transient_target_unlink() {
        let dir = TmpDir::new("dangling-symlink");
        let dotfiles = dir.0.join("dotfiles");
        let cfg_dir = dir.0.join("cfg");
        fs::create_dir(&dotfiles).unwrap();
        fs::create_dir(&cfg_dir).unwrap();

        let real_cfg = dotfiles.join("real.toml");
        let link_cfg = cfg_dir.join("config.toml");
        // Symlink starts dangling (`real.toml` does not exist yet).
        std::os::unix::fs::symlink(&real_cfg, &link_cfg).unwrap();

        let (tx, rx) = mpsc::channel::<()>();
        let watcher = PathWatcher::start(
            "test-dangling-link",
            vec![link_cfg.clone()],
            Arc::new(move || {
                let _ = tx.send(());
            }),
        )
        .expect("path watcher should start on dangling symlink");

        // 1. Creating the target file behind the dangling symlink must wake watcher.
        fs::write(&real_cfg, b"v1").unwrap();
        rx.recv_timeout(Duration::from_secs(2))
            .expect("creating target of dangling symlink must wake watcher");
        while rx.try_recv().is_ok() {}

        // 2. Unlinking the target (making symlink dangling again) and recreating it must both wake.
        fs::remove_file(&real_cfg).unwrap();
        rx.recv_timeout(Duration::from_secs(2))
            .expect("unlinking symlink target must wake watcher");
        while rx.try_recv().is_ok() {}

        fs::write(&real_cfg, b"v2").unwrap();
        rx.recv_timeout(Duration::from_secs(2))
            .expect("recreating transiently unlinked symlink target must wake watcher");

        drop(watcher);
    }

    #[test]
    fn path_watcher_detects_symlinked_parent_dir_retarget() {
        let dir = TmpDir::new("symlink-dir-retarget");
        let v1 = dir.0.join("v1");
        let v2 = dir.0.join("v2");
        fs::create_dir(&v1).unwrap();
        fs::create_dir(&v2).unwrap();
        fs::write(v1.join("config.toml"), b"from-v1").unwrap();
        fs::write(v2.join("config.toml"), b"from-v2").unwrap();

        let link_dir = dir.0.join("cfg");
        std::os::unix::fs::symlink(&v1, &link_dir).unwrap();
        let watched = link_dir.join("config.toml");

        let (tx, rx) = mpsc::channel::<()>();
        let watcher = PathWatcher::start(
            "test-dir-retarget",
            vec![watched],
            Arc::new(move || {
                let _ = tx.send(());
            }),
        )
        .expect("path watcher should start through symlinked parent dir");

        // Atomically retarget `cfg` from `v1` to `v2`.
        let staged = dir.0.join("cfg.new");
        std::os::unix::fs::symlink(&v2, &staged).unwrap();
        fs::rename(&staged, &link_dir).unwrap();
        rx.recv_timeout(Duration::from_secs(2))
            .expect("retargeting symlinked parent dir must wake watcher");
        while rx.try_recv().is_ok() {}

        // Subsequent edits inside the new target dir `v2` must also wake watcher.
        fs::write(v2.join("config.toml"), b"from-v2-edit").unwrap();
        rx.recv_timeout(Duration::from_secs(2))
            .expect("edit inside retargeted parent dir must wake watcher");

        drop(watcher);
    }

    #[test]
    fn path_watcher_deduplicates_relative_and_symlinked_dirs_and_watches_canon_target() {
        let dir = TmpDir::new("dedup-rel-symlink");
        let real_dir = dir.0.join("real");
        let link_dir = dir.0.join("link");
        fs::create_dir(&real_dir).unwrap();
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

        let real_b = real_dir.join("b.toml");
        let link_a = real_dir.join("a.toml");
        fs::write(&real_b, b"v1").unwrap();
        std::os::unix::fs::symlink("b.toml", &link_a).unwrap();

        // Build a relative path to `real_dir/b.toml` without mutating process-wide cwd.
        let cwd = std::env::current_dir().unwrap();
        let mut rel_b = PathBuf::new();
        for _ in 0..cwd.components().count() {
            rel_b.push("..");
        }
        rel_b.push(real_b.strip_prefix("/").unwrap());
        assert!(rel_b.is_relative());
        assert!(rel_b.is_file());

        // 1. White-box Backend check: relative path + symlinked dir produce ZERO duplicate
        //    kernel watches (`wd` on Linux, `O_EVTONLY` fd on macOS/BSD).
        let (stop_rd, _stop_wr) = make_nonblocking_pipe().unwrap();
        let mut backend =
            path_watch::Backend::new(vec![rel_b, link_dir.join("a.toml")], stop_rd).unwrap();
        backend.arm();

        #[cfg(target_os = "linux")]
        {
            let mut wds: Vec<libc::c_int> = backend.dir_watches.iter().map(|d| d.wd).collect();
            wds.sort_unstable();
            let before = wds.len();
            wds.dedup();
            assert_eq!(
                wds.len(),
                before,
                "dir_watches must never hold duplicate wds"
            );

            let real_id = dir_dev_ino(&real_dir).unwrap();
            let matching: Vec<_> = backend
                .dir_watches
                .iter()
                .filter(|d| d.dev_ino == real_id)
                .collect();
            assert_eq!(
                matching.len(),
                1,
                "real_dir and link_dir must share one DirWatch"
            );
            assert!(matching[0].exact_names.iter().any(|n| n == b"a.toml"));
            assert!(matching[0].exact_names.iter().any(|n| n == b"b.toml"));
            assert_eq!(
                backend.file_watches.len(),
                1,
                "same target file via relative and symlink paths must share one FileWatch"
            );
        }
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly",
        ))]
        {
            let mut ids: Vec<(u64, u64)> = backend.watches.iter().map(|w| w.dev_ino).collect();
            ids.sort_unstable();
            let before = ids.len();
            ids.dedup();
            assert_eq!(
                ids.len(),
                before,
                "kqueue watches must never open duplicate vnode fds for the same inode"
            );
        }

        // 2. Black-box check: watching `link_dir/a.toml` (where `link_dir -> real_dir` and
        //    `a.toml -> b.toml`) must wake when `real_dir/b.toml` is atomically replaced while the
        //    old inode is held open (so only the directory watch delivers `IN_MOVED_TO` for `b.toml`).
        let _held_b = fs::File::open(&real_b).unwrap();
        let (tx, rx) = mpsc::channel::<()>();
        let watcher = PathWatcher::start(
            "test-symlink-dir-canon-name",
            vec![link_dir.join("a.toml")],
            Arc::new(move || {
                let _ = tx.send(());
            }),
        )
        .expect("path watcher should start");

        let staged = real_dir.join(".b.toml.tmp");
        fs::write(&staged, b"v2").unwrap();
        fs::rename(&staged, &real_b).unwrap();
        rx.recv_timeout(Duration::from_secs(2))
            .expect("atomic replace of b.toml behind link_dir/a.toml must wake watcher");

        drop(_held_b);
        drop(watcher);
    }

    #[cfg(target_os = "linux")]
    fn poll_readable(fd: RawFd, timeout_ms: libc::c_int) -> bool {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to 1 valid `pollfd`.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        rc > 0 && (pfd.revents & libc::POLLIN) != 0
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_path_watcher_in_move_self_removes_kernel_watch_without_leaking_wd() {
        let dir = TmpDir::new("move-self-wd");
        let watched_dir = dir.0.join("watched");
        let outside_dir = dir.0.join("outside");
        fs::create_dir(&watched_dir).unwrap();
        fs::create_dir(&outside_dir).unwrap();
        let target = watched_dir.join("config.toml");
        fs::write(&target, b"v1").unwrap();

        let (stop_rd, _stop_wr) = make_nonblocking_pipe().unwrap();
        let mut backend = path_watch::Backend::new(vec![target.clone()], stop_rd).unwrap();
        backend.arm();
        assert_eq!(backend.file_watches.len(), 1);
        assert_eq!(backend.dir_watches.len(), 1);

        // 1. Move watched file outside watched_dir -> kernel emits IN_MOVE_SELF without IN_IGNORED.
        let moved_file = outside_dir.join("config.toml.bak");
        fs::rename(&target, &moved_file).unwrap();
        assert!(poll_readable(backend.inotify_fd.as_raw_fd(), 1000));
        assert!(backend.drain_inotify());
        assert!(
            backend.file_watches.is_empty(),
            "moved file watch must be removed"
        );
        // Drain any synchronous IN_IGNORED echo produced by our `inotify_rm_watch`.
        let _ = backend.drain_inotify();

        // Writing to the moved backup outside watched_dir must deliver ZERO kernel inotify events.
        fs::write(&moved_file, b"backup-edit").unwrap();
        assert!(
            !poll_readable(backend.inotify_fd.as_raw_fd(), 80),
            "moved file wd leaked in kernel: edit to backup woke inotify_fd"
        );

        // 2. Move watched_dir itself outside -> kernel emits IN_MOVE_SELF on dir wd without IN_IGNORED.
        let moved_dir = outside_dir.join("watched.old");
        fs::rename(&watched_dir, &moved_dir).unwrap();
        assert!(poll_readable(backend.inotify_fd.as_raw_fd(), 1000));
        assert!(backend.drain_inotify());
        assert!(
            backend.dir_watches.is_empty(),
            "moved dir watch must be removed"
        );
        let _ = backend.drain_inotify();

        // Creating/writing a file inside the moved directory must deliver ZERO kernel events.
        fs::write(moved_dir.join("noise.txt"), b"x").unwrap();
        assert!(
            !poll_readable(backend.inotify_fd.as_raw_fd(), 80),
            "moved dir wd leaked in kernel: activity in moved dir woke inotify_fd"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_path_watcher_in_q_overflow_resets_all_watches_and_rearms() {
        let dir = TmpDir::new("q-overflow");
        let target = dir.0.join("config.toml");
        fs::write(&target, b"v1").unwrap();

        let (stop_rd, _stop_wr) = make_nonblocking_pipe().unwrap();
        let mut backend = path_watch::Backend::new(vec![target.clone()], stop_rd).unwrap();
        backend.arm();
        assert_eq!(backend.dir_watches.len(), 1);
        assert_eq!(backend.file_watches.len(), 1);

        // Feed a synthetic `IN_Q_OVERFLOW` event (`wd = -1`, `mask = IN_Q_OVERFLOW`).
        let ev = libc::inotify_event {
            wd: -1,
            mask: libc::IN_Q_OVERFLOW,
            cookie: 0,
            len: 0,
        };
        // SAFETY: `inotify_event` is a plain C struct with no padding invariants for byte reading.
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&ev as *const libc::inotify_event).cast::<u8>(),
                std::mem::size_of::<libc::inotify_event>(),
            )
        };
        assert!(backend.process_raw_events(bytes));
        assert!(
            backend.dir_watches.is_empty(),
            "IN_Q_OVERFLOW must clear all dir_watches"
        );
        assert!(
            backend.file_watches.is_empty(),
            "IN_Q_OVERFLOW must clear all file_watches"
        );
        // Drain `IN_IGNORED` echoes from teardown, then confirm no orphaned kernel watches remain.
        let _ = backend.drain_inotify();
        fs::write(&target, b"during-reset").unwrap();
        assert!(
            !poll_readable(backend.inotify_fd.as_raw_fd(), 60),
            "IN_Q_OVERFLOW must remove existing kernel wds before re-arming"
        );

        // Re-arming rebuilds fresh watches and catches subsequent edits immediately.
        backend.arm();
        assert_eq!(backend.dir_watches.len(), 1);
        assert_eq!(backend.file_watches.len(), 1);
        fs::write(&target, b"after-rearm").unwrap();
        assert!(poll_readable(backend.inotify_fd.as_raw_fd(), 1000));
        assert!(backend.drain_inotify());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_path_watcher_ancestor_dir_ignores_unrelated_close_and_delete() {
        let dir = TmpDir::new("ancestor-filter");
        let missing_sub = dir.0.join("missing_sub");
        let target = missing_sub.join("config.toml");
        let unrelated = dir.0.join("unrelated.txt");
        // Create `unrelated.txt` before arming so only close-write and delete happen after arm.
        fs::write(&unrelated, b"init").unwrap();

        let (stop_rd, _stop_wr) = make_nonblocking_pipe().unwrap();
        let mut backend = path_watch::Backend::new(vec![target], stop_rd).unwrap();
        backend.arm();
        assert_eq!(backend.dir_watches.len(), 1);
        assert!(backend.dir_watches[0].watch_ancestor_create);
        assert!(backend.dir_watches[0].exact_names.is_empty());

        // Modifying (IN_CLOSE_WRITE) and deleting (IN_DELETE) an unrelated sibling in the ancestor
        // directory must NOT mark the batch relevant.
        fs::write(&unrelated, b"edited").unwrap();
        fs::remove_file(&unrelated).unwrap();
        assert!(poll_readable(backend.inotify_fd.as_raw_fd(), 1000));
        assert!(
            !backend.drain_inotify(),
            "ancestor dir watch must ignore unrelated IN_CLOSE_WRITE and IN_DELETE"
        );

        // Creating a subdirectory (IN_CREATE) in the ancestor directory MUST mark relevant.
        fs::create_dir(&missing_sub).unwrap();
        assert!(poll_readable(backend.inotify_fd.as_raw_fd(), 1000));
        assert!(
            backend.drain_inotify(),
            "ancestor dir watch must wake on IN_CREATE"
        );
    }

    #[test]
    fn path_watcher_arm_reaches_fixed_point_across_plan_to_register_create() {
        // Scenario 1: missing subdirectory is created between Pass 0's `collect_watch_plan`
        // (which plans the parent dir) and OS watch registration, and the target file is then
        // created between Pass 1's plan (which plans the subdir) and its registration.
        // Without fixed-point re-arming, the backend stays stuck on the parent dir and misses
        // subsequent in-place writes to the file.
        let dir = TmpDir::new("arm-fixed-point");
        let sub = dir.0.join("glyph3d");
        let cfg = sub.join("config.toml");

        let (stop_rd, _stop_wr) = make_nonblocking_pipe().unwrap();
        let mut backend = path_watch::Backend::new(vec![cfg.clone()], stop_rd).unwrap();
        let mut passes = 0usize;
        backend.arm_with_hook(|pass| {
            passes += 1;
            if pass == 0 {
                fs::create_dir(&sub).unwrap();
            } else if pass == 1 {
                fs::write(&cfg, b"v1").unwrap();
            }
        });
        assert!(
            passes >= 3,
            "fixed-point arm must re-plan after registrations that raced creates (passes={passes})"
        );
        let sub_id = dir_dev_ino(&sub).unwrap();
        let cfg_id = file_dev_ino(&cfg).unwrap();

        #[cfg(target_os = "linux")]
        {
            assert!(
                backend.dir_watches.iter().any(|d| d.dev_ino == sub_id),
                "subdir created between plan and inotify_add_watch must be armed"
            );
            assert!(
                backend.file_watches.iter().any(|f| f.dev_ino == cfg_id),
                "file created between plan and inotify_add_watch must be armed"
            );
            let _ = backend.drain_inotify();
            fs::write(&cfg, b"v2").unwrap();
            assert!(poll_readable(backend.inotify_fd.as_raw_fd(), 1000));
            assert!(
                backend.drain_inotify(),
                "subsequent in-place edit must wake the fixed-point watch"
            );
        }
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly",
        ))]
        {
            assert!(
                backend.watches.iter().any(|w| w.dev_ino == sub_id),
                "subdir created between plan and kevent(EV_ADD) must be armed"
            );
            assert!(
                backend.watches.iter().any(|w| w.dev_ino == cfg_id),
                "file created between plan and kevent(EV_ADD) must be armed"
            );
        }

        // Scenario 2: parent dir is already armed, subdir appears, and the target file is
        // created between `arm()`'s plan of the subdir and its registration (the exact
        // `config_watcher_detects_late_directory_and_file_creation` race).
        let sub2 = dir.0.join("glyph3d_b");
        let cfg2 = sub2.join("config.toml");
        let (stop_rd2, _stop_wr2) = make_nonblocking_pipe().unwrap();
        let mut backend2 = path_watch::Backend::new(vec![cfg2.clone()], stop_rd2).unwrap();
        backend2.arm();

        fs::create_dir(&sub2).unwrap();
        backend2.arm_with_hook(|pass| {
            if pass == 0 {
                fs::write(&cfg2, b"v1").unwrap();
            }
        });
        let sub2_id = dir_dev_ino(&sub2).unwrap();
        let cfg2_id = file_dev_ino(&cfg2).unwrap();

        #[cfg(target_os = "linux")]
        {
            assert!(backend2.dir_watches.iter().any(|d| d.dev_ino == sub2_id));
            assert!(backend2.file_watches.iter().any(|f| f.dev_ino == cfg2_id));
            let _ = backend2.drain_inotify();
            fs::write(&cfg2, b"v2").unwrap();
            assert!(poll_readable(backend2.inotify_fd.as_raw_fd(), 1000));
            assert!(backend2.drain_inotify());
        }
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly",
        ))]
        {
            assert!(backend2.watches.iter().any(|w| w.dev_ino == sub2_id));
            assert!(backend2.watches.iter().any(|w| w.dev_ino == cfg2_id));
        }
    }
}
