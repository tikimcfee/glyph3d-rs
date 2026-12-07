//! Event-driven filesystem watcher (`inotify` on Linux, `kqueue` on macOS/BSD) with an
//! instant self-pipe wake trigger.
//!
//! Replaces the 300 ms `PASSIVE_RECONNECT_POLL` loop: watching the `g3d-termd` socket directory
//! (and optional daemon log file for `brain_failed` recovery) blocks in the kernel with zero
//! timer wakeups until a socket appears, the daemon writes a recovery event, or the host calls
//! [`WatchWake::trigger`] (on OS wake, network change, `Sessions::revive`, or drop).

use std::ffi::CString;
use std::io;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Why [`SocketWatcher::wait`] returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatchEvent {
    /// A watched directory or file changed on disk.
    Changed,
    /// [`WatchWake::trigger`] woke the watcher explicitly.
    Woken,
    /// All [`WatchWake`] handles were dropped (watcher should exit).
    Closed,
}

struct OwnedFd(RawFd);

impl Drop for OwnedFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            // SAFETY: `self.0` is an owned open descriptor.
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

/// Thread-safe handle that wakes a blocked [`SocketWatcher::wait`] immediately.
#[derive(Clone)]
pub(crate) struct WatchWake {
    write_fd: Arc<OwnedFd>,
}

impl WatchWake {
    /// Wakes the paired [`SocketWatcher`] without blocking.
    pub(crate) fn trigger(&self) {
        let byte: u8 = 1;
        // SAFETY: `write_fd` is a valid non-blocking pipe write end and `&byte` is 1 readable byte.
        unsafe {
            let _ = libc::write(
                self.write_fd.0,
                (&byte as *const u8).cast::<libc::c_void>(),
                1,
            );
        }
    }
}

fn make_wake_pipe() -> io::Result<(OwnedFd, WatchWake)> {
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
    Ok((
        OwnedFd(fds[0]),
        WatchWake {
            write_fd: Arc::new(OwnedFd(fds[1])),
        },
    ))
}

/// Drains all currently buffered bytes from a non-blocking wake pipe read end.
/// Returns `true` if EOF was reached (all writers closed) with no pending bytes left.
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

fn target_dir_of(path: &Path) -> PathBuf {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn path_to_cstring(path: &Path) -> Option<CString> {
    CString::new(path.as_os_str().as_bytes()).ok()
}

// ── Linux (`inotify` + `poll`) ───────────────────────────────────────────────

#[cfg(target_os = "linux")]
pub(crate) struct SocketWatcher {
    inotify_fd: OwnedFd,
    wake_r: OwnedFd,
    socket_dir_target: PathBuf,
    extra_file: Option<PathBuf>,
    dir_watch: Option<(PathBuf, libc::c_int)>,
    extra_dir_watch: Option<(PathBuf, libc::c_int)>,
    extra_file_watch: Option<(PathBuf, libc::c_int)>,
}

#[cfg(target_os = "linux")]
impl SocketWatcher {
    pub(crate) fn new(
        socket_path: PathBuf,
        extra_file: Option<PathBuf>,
    ) -> io::Result<(Self, WatchWake)> {
        // SAFETY: `inotify_init1` takes only flag bits.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let inotify_fd = OwnedFd(fd);
        let (wake_r, wake) = make_wake_pipe()?;
        let socket_dir_target = target_dir_of(&socket_path);
        let mut watcher = Self {
            inotify_fd,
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

    fn add_watch(&self, path: &Path, mask: u32) -> Option<libc::c_int> {
        let cpath = path_to_cstring(path)?;
        // SAFETY: `inotify_fd` is valid and `cpath` is NUL-terminated.
        let wd = unsafe { libc::inotify_add_watch(self.inotify_fd.0, cpath.as_ptr(), mask) };
        (wd >= 0).then_some(wd)
    }

    fn rm_watch(&self, wd: libc::c_int) {
        // SAFETY: `inotify_fd` is valid and `wd` came from `inotify_add_watch`.
        unsafe {
            let _ = libc::inotify_rm_watch(self.inotify_fd.0, wd);
        }
    }

    /// Ensures watches cover the socket's parent directory (or nearest existing ancestor) and
    /// optional extra file (e.g. daemon log). Call before probing the socket so no event between
    /// probe and [`Self::wait`] can be missed.
    pub(crate) fn arm(&mut self) {
        const DIR_MASK: u32 = libc::IN_CREATE
            | libc::IN_MOVED_TO
            | libc::IN_ATTRIB
            | libc::IN_MODIFY
            | libc::IN_DELETE_SELF
            | libc::IN_MOVE_SELF;
        const FILE_MASK: u32 =
            libc::IN_MODIFY | libc::IN_ATTRIB | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;

        let want_dir = nearest_existing_dir(&self.socket_dir_target);
        if self.dir_watch.as_ref().map(|(p, _)| p) != Some(&want_dir) {
            if let Some((_, old_wd)) = self.dir_watch.take() {
                self.rm_watch(old_wd);
            }
            if let Some(wd) = self.add_watch(&want_dir, DIR_MASK) {
                self.dir_watch = Some((want_dir.clone(), wd));
            }
        }

        if let Some(extra) = self.extra_file.clone() {
            let extra_dir = nearest_existing_dir(&target_dir_of(&extra));
            if extra_dir != want_dir {
                if self.extra_dir_watch.as_ref().map(|(p, _)| p) != Some(&extra_dir) {
                    if let Some((_, old_wd)) = self.extra_dir_watch.take() {
                        self.rm_watch(old_wd);
                    }
                    if let Some(wd) = self.add_watch(&extra_dir, DIR_MASK) {
                        self.extra_dir_watch = Some((extra_dir, wd));
                    }
                }
            } else if let Some((_, old_wd)) = self.extra_dir_watch.take() {
                self.rm_watch(old_wd);
            }

            if extra.exists() {
                if self.extra_file_watch.as_ref().map(|(p, _)| p) != Some(&extra) {
                    if let Some((_, old_wd)) = self.extra_file_watch.take() {
                        self.rm_watch(old_wd);
                    }
                    if let Some(wd) = self.add_watch(&extra, FILE_MASK) {
                        self.extra_file_watch = Some((extra, wd));
                    }
                }
            } else if let Some((_, old_wd)) = self.extra_file_watch.take() {
                self.rm_watch(old_wd);
            }
        }
    }

    pub(crate) fn wait(&mut self) -> WatchEvent {
        let mut fds = [
            libc::pollfd {
                fd: self.inotify_fd.0,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: self.wake_r.0,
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
                if drain_wake_pipe(self.wake_r.0) {
                    return WatchEvent::Closed;
                }
                return WatchEvent::Woken;
            }
            if fds[0].revents & (libc::POLLIN | libc::POLLERR) != 0 {
                self.drain_inotify();
                return WatchEvent::Changed;
            }
        }
    }

    fn drain_inotify(&mut self) {
        let mut buf = [0u8; 4096];
        loop {
            // SAFETY: `inotify_fd` is non-blocking and `buf` is writable.
            let n = unsafe {
                libc::read(
                    self.inotify_fd.0,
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
        }
        // Drop watches on deleted paths so the next `arm()` re-attaches cleanly.
        if let Some((ref path, wd)) = self.dir_watch {
            if !path.is_dir() {
                self.rm_watch(wd);
                self.dir_watch = None;
            }
        }
        if let Some((ref path, wd)) = self.extra_dir_watch {
            if !path.is_dir() {
                self.rm_watch(wd);
                self.extra_dir_watch = None;
            }
        }
        if let Some((ref path, wd)) = self.extra_file_watch {
            if !path.exists() {
                self.rm_watch(wd);
                self.extra_file_watch = None;
            }
        }
    }
}

// ── macOS / BSD (`kqueue` + `EVFILT_VNODE`) ──────────────────────────────────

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
        // SAFETY: `kqueue` takes no arguments.
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a valid kqueue descriptor.
        unsafe {
            let fd_flags = libc::fcntl(fd, libc::F_GETFD);
            if fd_flags >= 0 {
                let _ = libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
            }
        }
        let kq_fd = OwnedFd(fd);
        let (wake_r, wake) = make_wake_pipe()?;

        let change = libc::kevent {
            ident: wake_r.0 as usize,
            filter: libc::EVFILT_READ,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: `kq_fd` is valid and `change` points to 1 initialized `kevent`.
        if unsafe {
            libc::kevent(
                kq_fd.0,
                &change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }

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

    fn open_vnode(path: &Path) -> Option<OwnedFd> {
        let cpath = path_to_cstring(path)?;
        #[cfg(target_os = "macos")]
        let flags = libc::O_EVTONLY | libc::O_CLOEXEC;
        #[cfg(not(target_os = "macos"))]
        let flags = libc::O_RDONLY | libc::O_CLOEXEC;
        // SAFETY: `cpath` is NUL-terminated.
        let fd = unsafe { libc::open(cpath.as_ptr(), flags) };
        (fd >= 0).then_some(OwnedFd(fd))
    }

    fn register_vnode(&self, fd: RawFd) -> bool {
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
        unsafe {
            libc::kevent(
                self.kq_fd.0,
                &change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            ) >= 0
        }
    }

    pub(crate) fn arm(&mut self) {
        let want_dir = nearest_existing_dir(&self.socket_dir_target);
        if self.dir_watch.as_ref().map(|(p, _)| p) != Some(&want_dir) {
            self.dir_watch = None;
            if let Some(fd) = Self::open_vnode(&want_dir) {
                if self.register_vnode(fd.0) {
                    self.dir_watch = Some((want_dir.clone(), fd));
                }
            }
        }

        if let Some(extra) = self.extra_file.clone() {
            let extra_dir = nearest_existing_dir(&target_dir_of(&extra));
            if extra_dir != want_dir {
                if self.extra_dir_watch.as_ref().map(|(p, _)| p) != Some(&extra_dir) {
                    self.extra_dir_watch = None;
                    if let Some(fd) = Self::open_vnode(&extra_dir) {
                        if self.register_vnode(fd.0) {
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
                    if let Some(fd) = Self::open_vnode(&extra) {
                        if self.register_vnode(fd.0) {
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
                    self.kq_fd.0,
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
                if ev.filter == libc::EVFILT_READ && ev.ident == self.wake_r.0 as usize {
                    if drain_wake_pipe(self.wake_r.0) || (ev.flags & libc::EV_EOF) != 0 {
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
                            .is_some_and(|(_, f)| f.0 as usize == ident)
                        {
                            self.dir_watch = None;
                        }
                        if self
                            .extra_dir_watch
                            .as_ref()
                            .is_some_and(|(_, f)| f.0 as usize == ident)
                        {
                            self.extra_dir_watch = None;
                        }
                        if self
                            .extra_file_watch
                            .as_ref()
                            .is_some_and(|(_, f)| f.0 as usize == ident)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::DirBuilderExt;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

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
        let t0 = Instant::now();
        wake.trigger();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            WatchEvent::Woken
        );
        assert!(t0.elapsed() < Duration::from_millis(500));

        // 2. Creating the socket file in the watched directory wakes immediately.
        let t1 = Instant::now();
        fs::write(&sock, b"").unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            WatchEvent::Changed
        );
        assert!(t1.elapsed() < Duration::from_millis(500));

        // 3. Appending to the watched log file wakes immediately (brain_failed SIGHUP recovery).
        let t2 = Instant::now();
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&log).unwrap();
        f.write_all(b"brain started\n").unwrap();
        drop(f);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            WatchEvent::Changed
        );
        assert!(t2.elapsed() < Duration::from_millis(500));

        // 4. Dropping the last `WatchWake` closes the pipe and exits the watcher cleanly.
        drop(wake);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            WatchEvent::Closed
        );
        handle.join().unwrap();
    }
}
