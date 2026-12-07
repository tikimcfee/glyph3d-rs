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
        // SAFETY: `inotify_init1` takes only flag bits.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let inotify_fd = OwnedFd(fd);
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
                self.rm_watch(wd);
            }
        }
        for dir in want_dirs {
            if !self.dir_watches.iter().any(|(p, _)| p == &dir) {
                if let Some(wd) = self.add_watch(&dir, DIR_MASK) {
                    self.dir_watches.push((dir, wd));
                }
            }
        }

        if let Some(extra) = self.extra_file.clone() {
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
                self.rm_watch(wd);
            }
        }
        if let Some((ref path, wd)) = self.extra_file_watch {
            if !path.exists() {
                self.rm_watch(wd);
                self.extra_file_watch = None;
            }
        }
        relevant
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
}
