//! Event-driven filesystem watchers (`inotify` on Linux, `kqueue` on macOS/BSD) with
//! self-pipe wake/stop triggers and zero polling timers.
//!
//! Two flavors share the same OS watch primitives:
//! - `SocketWatcher` (`pub(crate)`): blocking wait over a `g3d-termd` socket directory (and
//!   optional daemon log file for `brain_failed` recovery) with an explicit `WatchWake` trigger.
//! - [`PathWatcher`] (`pub`): background-thread watcher over one or more file paths (used for
//!   live wall config reload and `GLYPH_WALL_SHADER_DIR` WGSL hot reload), handling in-place
//!   saves, atomic-rename saves, late parent/file creation, symlink target replacement, and
//!   deletion while ignoring unrelated sibling-file churn.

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

/// Why [`SocketWatcher::wait`] returned.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatchEvent {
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
pub(crate) struct WatchWake {
    write_fd: Arc<OwnedFd>,
}

#[cfg(unix)]
impl WatchWake {
    /// Wakes the paired [`SocketWatcher`] without blocking.
    pub(crate) fn trigger(&self) {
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

/// Walks up from `target_dir` until an existing directory is found (falling back to `/`).
#[cfg(unix)]
fn nearest_existing_dir(target_dir: &Path) -> PathBuf {
    let mut cur = target_dir;
    loop {
        if cur.is_dir() {
            return cur.to_path_buf();
        }
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() && parent != cur => cur = parent,
            _ => return PathBuf::from("/"),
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

// ── SocketWatcher: Linux (`inotify` + `poll`) ────────────────────────────────

#[cfg(target_os = "linux")]
pub(crate) struct SocketWatcher {
    inotify_fd: OwnedFd,
    wake_r: OwnedFd,
    socket_dir_target: PathBuf,
    socket_name: Option<Vec<u8>>,
    extra_file: Option<PathBuf>,
    extra_file_name: Option<Vec<u8>>,
    extra_in_socket_dir: bool,
    /// Deduplicated watched directories (`(path, wd)`): Linux `inotify_add_watch` returns the
    /// same `wd` for identical paths, so keeping one deduplicated list avoids double-watching or
    /// removing a shared `wd`.
    dir_watches: Vec<(PathBuf, libc::c_int)>,
    extra_file_watch: Option<(PathBuf, libc::c_int)>,
}

#[cfg(target_os = "linux")]
impl SocketWatcher {
    pub(crate) fn new(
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
        let mut watcher = Self {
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
        watcher.arm();
        Ok((watcher, wake))
    }

    /// Ensures watches cover the socket's parent directory (or nearest existing ancestor) and
    /// optional extra file (e.g. daemon log). Call before probing the socket so no event between
    /// probe and [`Self::wait`] can be missed.
    pub(crate) fn arm(&mut self) {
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

        let mut want_dirs = vec![nearest_existing_dir(&self.socket_dir_target)];
        if let Some(extra) = self.extra_file.as_ref() {
            let extra_dir = nearest_existing_dir(&target_dir_of(extra));
            if !want_dirs.contains(&extra_dir) {
                want_dirs.push(extra_dir);
            }
        }

        // Remove watches for directories we no longer want before adding new ones, so a reused
        // kernel `wd` can never be removed right after being added.
        let old_watches = std::mem::take(&mut self.dir_watches);
        for (path, wd) in old_watches {
            if want_dirs.contains(&path) {
                self.dir_watches.push((path, wd));
            } else {
                inotify_rm_watch(self.inotify_fd.as_raw_fd(), wd);
            }
        }
        for dir in want_dirs {
            if !self.dir_watches.iter().any(|(p, _)| p == &dir) {
                if let Some(wd) = inotify_add_watch(self.inotify_fd.as_raw_fd(), &dir, DIR_MASK) {
                    self.dir_watches.push((dir, wd));
                }
            }
        }

        if let Some(extra) = self.extra_file.clone() {
            if extra.exists() {
                if self.extra_file_watch.as_ref().map(|(p, _)| p) != Some(&extra) {
                    if let Some((_, old_wd)) = self.extra_file_watch.take() {
                        inotify_rm_watch(self.inotify_fd.as_raw_fd(), old_wd);
                    }
                    if let Some(wd) =
                        inotify_add_watch(self.inotify_fd.as_raw_fd(), &extra, FILE_MASK)
                    {
                        self.extra_file_watch = Some((extra, wd));
                    }
                }
            } else if let Some((_, old_wd)) = self.extra_file_watch.take() {
                inotify_rm_watch(self.inotify_fd.as_raw_fd(), old_wd);
            }
        }
    }

    pub(crate) fn wait(&mut self) -> WatchEvent {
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
            fds[0].revents = 0;
            fds[1].revents = 0;
            // SAFETY: `fds` points to 2 valid `pollfd` entries; timeout -1 blocks until an event.
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            if rc < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return WatchEvent::Closed;
            }
            if fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
            {
                if drain_wake_pipe(self.wake_r.as_raw_fd()) {
                    return WatchEvent::Closed;
                }
                return WatchEvent::Woken;
            }
            if fds[0].revents & (libc::POLLIN | libc::POLLERR) != 0 {
                if self.drain_inotify() {
                    return WatchEvent::Changed;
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
            .find(|(p, _)| *p == self.socket_dir_target)
            .map(|(_, wd)| *wd);
        let extra_dir_wd = self
            .extra_file
            .as_ref()
            .filter(|_| !self.extra_in_socket_dir)
            .and_then(|p| {
                let target = target_dir_of(p);
                self.dir_watches
                    .iter()
                    .find(|(dir, _)| *dir == target)
                    .map(|(_, wd)| *wd)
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
        // Drop watches on deleted paths so the next `arm()` re-attaches cleanly.
        let prev_dirs = std::mem::take(&mut self.dir_watches);
        for (path, wd) in prev_dirs {
            if path.is_dir() {
                self.dir_watches.push((path, wd));
            } else {
                inotify_rm_watch(self.inotify_fd.as_raw_fd(), wd);
            }
        }
        if let Some((ref path, wd)) = self.extra_file_watch {
            if !path.exists() {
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
pub(crate) struct SocketWatcher {
    kq_fd: OwnedFd,
    wake_r: OwnedFd,
    socket_dir_target: PathBuf,
    extra_file: Option<PathBuf>,
    dir_watch: Option<(PathBuf, OwnedFd)>,
    extra_dir_watch: Option<(PathBuf, OwnedFd)>,
    extra_file_watch: Option<(PathBuf, OwnedFd)>,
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
    pub(crate) fn new(
        socket_path: PathBuf,
        extra_file: Option<PathBuf>,
    ) -> io::Result<(Self, WatchWake)> {
        let kq_fd = create_kqueue()?;
        let (wake_r, wake) = make_wake_pipe()?;
        kqueue_register_read(kq_fd.as_raw_fd(), wake_r.as_raw_fd())?;

        let socket_dir_target = target_dir_of(&socket_path);
        let mut watcher = Self {
            kq_fd,
            wake_r,
            socket_dir_target,
            extra_file,
            dir_watch: None,
            extra_dir_watch: None,
            extra_file_watch: None,
        };
        watcher.arm();
        Ok((watcher, wake))
    }

    pub(crate) fn arm(&mut self) {
        let want_dir = nearest_existing_dir(&self.socket_dir_target);
        if self.dir_watch.as_ref().map(|(p, _)| p) != Some(&want_dir) {
            self.dir_watch = None;
            if let Some(fd) = open_vnode(&want_dir) {
                if kqueue_register_vnode(self.kq_fd.as_raw_fd(), fd.as_raw_fd()) {
                    self.dir_watch = Some((want_dir.clone(), fd));
                }
            }
        }

        if let Some(extra) = self.extra_file.clone() {
            let extra_dir = nearest_existing_dir(&target_dir_of(&extra));
            if extra_dir != want_dir {
                if self.extra_dir_watch.as_ref().map(|(p, _)| p) != Some(&extra_dir) {
                    self.extra_dir_watch = None;
                    if let Some(fd) = open_vnode(&extra_dir) {
                        if kqueue_register_vnode(self.kq_fd.as_raw_fd(), fd.as_raw_fd()) {
                            self.extra_dir_watch = Some((extra_dir, fd));
                        }
                    }
                }
            } else {
                self.extra_dir_watch = None;
            }

            if extra.exists() {
                if self.extra_file_watch.as_ref().map(|(p, _)| p) != Some(&extra) {
                    self.extra_file_watch = None;
                    if let Some(fd) = open_vnode(&extra) {
                        if kqueue_register_vnode(self.kq_fd.as_raw_fd(), fd.as_raw_fd()) {
                            self.extra_file_watch = Some((extra, fd));
                        }
                    }
                }
            } else {
                self.extra_file_watch = None;
            }
        }
    }

    pub(crate) fn wait(&mut self) -> WatchEvent {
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
                return WatchEvent::Closed;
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
                        if self
                            .dir_watch
                            .as_ref()
                            .is_some_and(|(_, f)| f.as_raw_fd() as usize == ident)
                        {
                            self.dir_watch = None;
                        }
                        if self
                            .extra_dir_watch
                            .as_ref()
                            .is_some_and(|(_, f)| f.as_raw_fd() as usize == ident)
                        {
                            self.extra_dir_watch = None;
                        }
                        if self
                            .extra_file_watch
                            .as_ref()
                            .is_some_and(|(_, f)| f.as_raw_fd() as usize == ident)
                        {
                            self.extra_file_watch = None;
                        }
                    }
                }
            }
            if closed {
                return WatchEvent::Closed;
            }
            if woke {
                return WatchEvent::Woken;
            }
            if changed {
                return WatchEvent::Changed;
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
            let caller_snap = initial_snap.clone();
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

    fn snapshot_files(paths: &[PathBuf]) -> Vec<Option<Vec<u8>>> {
        paths
            .iter()
            .map(|p| {
                let meta = std::fs::metadata(p).ok()?;
                if !meta.is_file() || meta.len() > MAX_SNAPSHOT_BYTES {
                    return None;
                }
                std::fs::read(p).ok()
            })
            .collect()
    }

    // ── Linux (`inotify` + `poll`) ───────────────────────────────────────────

    #[cfg(target_os = "linux")]
    struct FileWatch {
        path: PathBuf,
        wd: libc::c_int,
        dev_ino: Option<(u64, u64)>,
    }

    #[cfg(target_os = "linux")]
    struct Backend {
        inotify_fd: OwnedFd,
        stop_rd: OwnedFd,
        targets: Vec<(PathBuf, PathBuf, Option<Vec<u8>>)>, // (file_path, target_dir, file_name)
        /// Canonical symlink-target parents `(canon_dir, canon_name)` when a watched path is a
        /// symlink pointing outside its own parent directory.
        canon_targets: Vec<(PathBuf, Option<Vec<u8>>)>,
        dir_watches: Vec<(PathBuf, libc::c_int)>,
        /// Tracked with `(dev, ino)` so an atomic replace of a symlinked target while another
        /// process holds the old inode open is detected and re-armed onto the new inode.
        file_watches: Vec<FileWatch>,
    }

    #[cfg(target_os = "linux")]
    impl Backend {
        fn new(paths: Vec<PathBuf>, stop_rd: OwnedFd) -> io::Result<Self> {
            let inotify_fd = create_inotify()?;
            let targets = paths
                .into_iter()
                .map(|p| {
                    let dir = target_dir_of(&p);
                    let name = p.file_name().map(|n| n.as_bytes().to_vec());
                    (p, dir, name)
                })
                .collect();
            Ok(Self {
                inotify_fd,
                stop_rd,
                targets,
                canon_targets: Vec::new(),
                dir_watches: Vec::new(),
                file_watches: Vec::new(),
            })
        }

        fn arm(&mut self) {
            const DIR_MASK: u32 = libc::IN_CLOSE_WRITE
                | libc::IN_MOVED_TO
                | libc::IN_MOVED_FROM
                | libc::IN_CREATE
                | libc::IN_DELETE
                | libc::IN_DELETE_SELF
                | libc::IN_MOVE_SELF;
            const FILE_MASK: u32 =
                libc::IN_CLOSE_WRITE | libc::IN_ATTRIB | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;

            let mut want_dirs: Vec<PathBuf> = Vec::new();
            let mut want_files: Vec<PathBuf> = Vec::new();
            self.canon_targets.clear();
            for (file_path, target_dir, _) in &self.targets {
                let dir = nearest_existing_dir(target_dir);
                if !want_dirs.contains(&dir) {
                    want_dirs.push(dir);
                }
                if let Ok(canon) = std::fs::canonicalize(file_path) {
                    if canon != *file_path {
                        let canon_dir = target_dir_of(&canon);
                        let canon_name = canon.file_name().map(|n| n.as_bytes().to_vec());
                        let watch_dir = nearest_existing_dir(&canon_dir);
                        if !want_dirs.contains(&watch_dir) {
                            want_dirs.push(watch_dir);
                        }
                        self.canon_targets.push((canon_dir, canon_name));
                    }
                }
                if file_path.is_file() && !want_files.contains(file_path) {
                    want_files.push(file_path.clone());
                }
            }

            let old_dirs = std::mem::take(&mut self.dir_watches);
            for (path, wd) in old_dirs {
                if want_dirs.contains(&path) && path.is_dir() {
                    self.dir_watches.push((path, wd));
                } else {
                    inotify_rm_watch(self.inotify_fd.as_raw_fd(), wd);
                }
            }
            for dir in want_dirs {
                if !self.dir_watches.iter().any(|(p, _)| p == &dir) {
                    if let Some(wd) = inotify_add_watch(self.inotify_fd.as_raw_fd(), &dir, DIR_MASK)
                    {
                        self.dir_watches.push((dir, wd));
                    }
                }
            }

            let old_files = std::mem::take(&mut self.file_watches);
            for fw in old_files {
                let cur_id = file_dev_ino(&fw.path);
                if want_files.contains(&fw.path) && cur_id.is_some() && cur_id == fw.dev_ino {
                    self.file_watches.push(fw);
                } else {
                    inotify_rm_watch(self.inotify_fd.as_raw_fd(), fw.wd);
                }
            }
            for file in want_files {
                if !self.file_watches.iter().any(|fw| fw.path == file) {
                    let dev_ino = file_dev_ino(&file);
                    if let Some(wd) =
                        inotify_add_watch(self.inotify_fd.as_raw_fd(), &file, FILE_MASK)
                    {
                        self.file_watches.push(FileWatch {
                            path: file,
                            wd,
                            dev_ino,
                        });
                    }
                }
            }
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

        fn drain_inotify(&mut self) -> bool {
            let mut buf = [0u8; 4096];
            let hdr_size = std::mem::size_of::<libc::inotify_event>();
            let mut relevant = false;
            let mut invalidated_wds: Vec<libc::c_int> = Vec::new();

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
                    // SAFETY: `offset + hdr_size <= len` and `read_unaligned` needs no alignment.
                    let ev: libc::inotify_event = unsafe {
                        std::ptr::read_unaligned(
                            buf.as_ptr().add(offset).cast::<libc::inotify_event>(),
                        )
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

                    if (ev.mask & (libc::IN_IGNORED | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF))
                        != 0
                    {
                        invalidated_wds.push(ev.wd);
                        relevant = true;
                    } else if (ev.mask & libc::IN_Q_OVERFLOW) != 0
                        || self.file_watches.iter().any(|fw| fw.wd == ev.wd)
                    {
                        relevant = true;
                    } else if let Some((dir_path, _)) =
                        self.dir_watches.iter().find(|(_, wd)| *wd == ev.wd)
                    {
                        let mut matched_exact_parent = false;
                        for (_, target_dir, target_name) in &self.targets {
                            if target_dir == dir_path {
                                matched_exact_parent = true;
                                if !name.is_empty() && target_name.as_deref() == Some(name) {
                                    relevant = true;
                                }
                            } else if target_dir.starts_with(dir_path)
                                && (ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO)) != 0
                            {
                                relevant = true;
                            }
                        }
                        for (canon_dir, canon_name) in &self.canon_targets {
                            if canon_dir == dir_path {
                                matched_exact_parent = true;
                                if !name.is_empty() && canon_name.as_deref() == Some(name) {
                                    relevant = true;
                                }
                            } else if canon_dir.starts_with(dir_path)
                                && (ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO)) != 0
                            {
                                relevant = true;
                            }
                        }
                        if !matched_exact_parent {
                            relevant = true;
                        }
                    }
                    offset = next_offset;
                }
            }

            if !invalidated_wds.is_empty() {
                self.dir_watches
                    .retain(|(_, wd)| !invalidated_wds.contains(wd));
                self.file_watches
                    .retain(|fw| !invalidated_wds.contains(&fw.wd));
            }
            relevant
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
    struct VnodeWatch {
        path: PathBuf,
        fd: OwnedFd,
        dev_ino: Option<(u64, u64)>,
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    ))]
    struct Backend {
        kq_fd: OwnedFd,
        stop_rd: OwnedFd,
        targets: Vec<(PathBuf, PathBuf)>, // (file_path, target_dir)
        watches: Vec<VnodeWatch>,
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
        fn new(paths: Vec<PathBuf>, stop_rd: OwnedFd) -> io::Result<Self> {
            let kq_fd = create_kqueue()?;
            kqueue_register_read(kq_fd.as_raw_fd(), stop_rd.as_raw_fd())?;
            let targets = paths
                .into_iter()
                .map(|p| {
                    let dir = target_dir_of(&p);
                    (p, dir)
                })
                .collect();
            Ok(Self {
                kq_fd,
                stop_rd,
                targets,
                watches: Vec::new(),
            })
        }

        fn arm(&mut self) {
            let mut want: Vec<(PathBuf, bool)> = Vec::new(); // (path, is_file)
            for (file_path, target_dir) in &self.targets {
                let dir = nearest_existing_dir(target_dir);
                if !want.iter().any(|(p, _)| p == &dir) {
                    want.push((dir, false));
                }
                if let Ok(canon) = std::fs::canonicalize(file_path) {
                    if canon != *file_path {
                        let canon_dir = nearest_existing_dir(&target_dir_of(&canon));
                        if !want.iter().any(|(p, _)| p == &canon_dir) {
                            want.push((canon_dir, false));
                        }
                    }
                }
                if file_path.is_file() && !want.iter().any(|(p, _)| p == file_path) {
                    want.push((file_path.clone(), true));
                }
            }
            self.watches.retain(|w| {
                let Some((_, is_file)) = want.iter().find(|(p, _)| p == &w.path) else {
                    return false;
                };
                if *is_file {
                    let cur = file_dev_ino(&w.path);
                    cur.is_some() && cur == w.dev_ino
                } else {
                    w.path.is_dir()
                }
            });
            for (path, is_file) in want {
                if !self.watches.iter().any(|w| w.path == path) {
                    let dev_ino = is_file.then(|| file_dev_ino(&path)).flatten();
                    if let Some(fd) = open_vnode(&path) {
                        if kqueue_register_vnode(self.kq_fd.as_raw_fd(), fd.as_raw_fd()) {
                            self.watches.push(VnodeWatch { path, fd, dev_ino });
                        }
                    }
                }
            }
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

        // Unrelated sibling churn + identical rewrite of target must produce zero wakeups.
        fs::write(&sibling, b"noise").unwrap();
        fs::remove_file(&sibling).unwrap();
        fs::write(&target, b"v1").unwrap();
        assert!(
            matches!(
                rx.recv_timeout(Duration::from_millis(250)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "idle/sibling/same-content writes must emit zero wakeups"
        );
        assert_eq!(wakes.load(Ordering::SeqCst), 0);

        // Real edit wakes immediately with exactly one callback.
        fs::write(&target, b"v2").unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("real content change must wake watcher");
        assert_eq!(wakes.load(Ordering::SeqCst), 1);

        // Dropping joins cleanly without extra wakes.
        drop(watcher);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
    }
}
