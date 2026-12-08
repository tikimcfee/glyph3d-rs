//! Event-driven wall configuration file watcher (`inotify` on Linux, `kqueue` on macOS/BSD),
//! with zero timers and zero polling (`t120`).
//!
//! Watches one or more config paths (e.g. `~/.config/glyph3d/config.toml` and `launch_config.toml`),
//! handling in-place saves, atomic-rename saves (`vim` / editors), late creation of missing files
//! or parent directories, and file removal. Compares file contents against the last observed
//! snapshot so unrelated sibling-file churn never wakes the wall, and shuts down cleanly on
//! [`Drop`].

use std::path::PathBuf;
use std::sync::Arc;

/// Background event-driven watcher over one or more configuration file paths.
/// Dropping this handle wakes the kernel wait via a self-pipe and joins the watcher thread.
pub struct ConfigWatcher {
    #[cfg(unix)]
    _inner: unix::UnixConfigWatcher,
    #[cfg(not(unix))]
    _inner: (),
}

impl ConfigWatcher {
    /// Start watching `paths` and invoke `on_change` whenever any watched config file is created,
    /// modified, replaced, or removed. Returns `None` if `paths` is empty or the OS watcher could
    /// not be initialized (logging a single warning).
    pub fn start(paths: Vec<PathBuf>, on_change: Arc<dyn Fn() + Send + Sync>) -> Option<Self> {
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
            unix::UnixConfigWatcher::start(deduped, on_change).map(|inner| Self { _inner: inner })
        }
        #[cfg(not(unix))]
        {
            let _ = (deduped, on_change);
            None
        }
    }
}

#[cfg(unix)]
mod unix {
    use std::ffi::CString;
    use std::io;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};

    const MAX_SNAPSHOT_BYTES: u64 = 1024 * 1024;

    pub(super) struct UnixConfigWatcher {
        stop_wr: Option<OwnedFd>,
        thread: Option<JoinHandle<()>>,
    }

    impl Drop for UnixConfigWatcher {
        fn drop(&mut self) {
            // Closing the pipe write end immediately wakes `poll()` / `kevent()` with POLLHUP / EV_EOF.
            self.stop_wr.take();
            if let Some(h) = self.thread.take() {
                let _ = h.join();
            }
        }
    }

    impl UnixConfigWatcher {
        pub(super) fn start(
            paths: Vec<PathBuf>,
            on_change: Arc<dyn Fn() + Send + Sync>,
        ) -> Option<Self> {
            let (stop_rd, stop_wr) = match make_stop_pipe() {
                Ok(pair) => pair,
                Err(e) => {
                    log::warn!("wall config watcher stop pipe failed ({e}); live reload disabled");
                    return None;
                }
            };
            let mut backend = match Backend::new(paths.clone(), stop_rd) {
                Ok(b) => b,
                Err(e) => {
                    log::warn!("wall config watcher unavailable ({e}); live reload disabled");
                    return None;
                }
            };
            // Arm watches and capture the baseline snapshot BEFORE returning to the caller so
            // any edit written immediately after `ConfigWatcher::start` is guaranteed to fire.
            backend.arm();
            let path_count = paths.len();
            let initial_snap = snapshot_files(&paths);
            match thread::Builder::new()
                .name("wall-config-watch".into())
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
                    log::debug!("watching {path_count} wall config path(s) for live reload");
                    Some(Self {
                        stop_wr: Some(stop_wr),
                        thread: Some(handle),
                    })
                }
                Err(e) => {
                    log::warn!("spawning wall config watcher failed ({e}); live reload disabled");
                    None
                }
            }
        }
    }

    enum WaitResult {
        Changed,
        Closed,
    }

    fn make_stop_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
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
        // SAFETY: both descriptors are newly created and owned.
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }

    fn target_dir_of(path: &Path) -> PathBuf {
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }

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

    fn path_to_cstring(path: &Path) -> Option<CString> {
        CString::new(path.as_os_str().as_bytes()).ok()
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
    fn file_dev_ino(path: &Path) -> Option<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| (m.dev(), m.ino()))
    }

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
            // SAFETY: `inotify_init1` accepts only flag bits.
            let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if raw < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `raw` is a newly created owned inotify descriptor.
            let inotify_fd = unsafe { OwnedFd::from_raw_fd(raw) };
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

        fn add_watch(&self, path: &Path, mask: u32) -> Option<libc::c_int> {
            let cpath = path_to_cstring(path)?;
            // SAFETY: `inotify_fd` is valid and `cpath` is NUL-terminated.
            let wd = unsafe {
                libc::inotify_add_watch(self.inotify_fd.as_raw_fd(), cpath.as_ptr(), mask)
            };
            (wd >= 0).then_some(wd)
        }

        fn rm_watch(&self, wd: libc::c_int) {
            // SAFETY: `inotify_fd` is valid and `wd` came from `inotify_add_watch`.
            unsafe {
                let _ = libc::inotify_rm_watch(self.inotify_fd.as_raw_fd(), wd);
            }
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

            let old_files = std::mem::take(&mut self.file_watches);
            for fw in old_files {
                let cur_id = file_dev_ino(&fw.path);
                if want_files.contains(&fw.path) && cur_id.is_some() && cur_id == fw.dev_ino {
                    self.file_watches.push(fw);
                } else {
                    self.rm_watch(fw.wd);
                }
            }
            for file in want_files {
                if !self.file_watches.iter().any(|fw| fw.path == file) {
                    let dev_ino = file_dev_ino(&file);
                    if let Some(wd) = self.add_watch(&file, FILE_MASK) {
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
                        // Check if this directory is an exact parent of any target (or canonical
                        // symlink target) file to filter by filename, or an ancestor waiting for a
                        // missing subdirectory to appear.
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
    struct Backend {
        kq_fd: OwnedFd,
        stop_rd: OwnedFd,
        targets: Vec<(PathBuf, PathBuf)>, // (file_path, target_dir)
        watches: Vec<(PathBuf, OwnedFd)>,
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
            // SAFETY: `raw` is owned.
            let kq_fd = unsafe { OwnedFd::from_raw_fd(raw) };

            let change = libc::kevent {
                ident: stop_rd.as_raw_fd() as usize,
                filter: libc::EVFILT_READ,
                flags: libc::EV_ADD | libc::EV_CLEAR,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            // SAFETY: `kq_fd` is valid and `change` points to 1 initialized `kevent`.
            if unsafe {
                libc::kevent(
                    kq_fd.as_raw_fd(),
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

        fn register_vnode(&self, fd: libc::c_int) -> bool {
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
                    self.kq_fd.as_raw_fd(),
                    &change,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                ) >= 0
            }
        }

        fn arm(&mut self) {
            let mut want: Vec<PathBuf> = Vec::new();
            for (file_path, target_dir) in &self.targets {
                let dir = nearest_existing_dir(target_dir);
                if !want.contains(&dir) {
                    want.push(dir);
                }
                if file_path.is_file() && !want.contains(file_path) {
                    want.push(file_path.clone());
                }
            }
            self.watches.retain(|(p, _)| want.contains(p) && p.exists());
            for path in want {
                if !self.watches.iter().any(|(p, _)| p == &path) {
                    if let Some(fd) = Self::open_vnode(&path) {
                        if self.register_vnode(fd.as_raw_fd()) {
                            self.watches.push((path, fd));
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
                            self.watches
                                .retain(|(_, f)| f.as_raw_fd() as usize != ident);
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
    use std::sync::mpsc;
    use std::time::Duration;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("g3d-cfgwatch-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn config_watcher_fires_on_inplace_atomic_rename_delete_and_ignores_siblings() {
        let dir = Scratch::new("edits");
        let cfg = dir.0.join("config.toml");
        let sibling = dir.0.join("unrelated.tmp");
        fs::write(&cfg, "[wall]\nagent_teams = true\n").unwrap();

        let (tx, rx) = mpsc::channel::<()>();
        let watcher = ConfigWatcher::start(
            vec![cfg.clone()],
            Arc::new(move || {
                let _ = tx.send(());
            }),
        )
        .expect("config watcher should start");

        // 1. Sibling file churn must NOT trigger a reload.
        fs::write(&sibling, "noise\n").unwrap();
        fs::remove_file(&sibling).unwrap();

        // 2. In-place save triggers immediately.
        fs::write(&cfg, "[wall]\nagent_teams = false\n").unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("in-place save should wake watcher");
        assert!(
            rx.try_recv().is_err(),
            "sibling churn + single edit must emit only one event"
        );

        // 3. Atomic rename save (vim/editor style) triggers immediately.
        let staged = dir.0.join(".config.toml.swp");
        fs::write(&staged, "[wall]\ngroup_nest_depth = 5\n").unwrap();
        fs::rename(&staged, &cfg).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("atomic rename should wake watcher");

        // 4. Deleting the config file triggers immediately (so defaults restore).
        fs::remove_file(&cfg).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("delete should wake watcher");

        drop(watcher);
    }

    #[test]
    fn config_watcher_detects_late_directory_and_file_creation() {
        let dir = Scratch::new("late");
        let nested_cfg = dir.0.join("glyph3d/config.toml");

        let (tx, rx) = mpsc::channel::<()>();
        let watcher = ConfigWatcher::start(
            vec![nested_cfg.clone()],
            Arc::new(move || {
                let _ = tx.send(());
            }),
        )
        .expect("watcher should start even when parent dir does not exist");

        // Create parent dir and write config file while watcher is already running.
        fs::create_dir_all(nested_cfg.parent().unwrap()).unwrap();
        fs::write(&nested_cfg, "[wall]\nagent_teams = false\n").unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("late dir + file creation should wake watcher");

        // Subsequent in-place edit on the newly created file must also fire.
        fs::write(&nested_cfg, "[wall]\nagent_teams = true\n").unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("edit after late creation should wake watcher");

        drop(watcher);
    }

    #[test]
    fn config_watcher_rearms_on_symlink_atomic_replace_while_old_inode_is_held_open() {
        let dir = Scratch::new("symlink");
        let dotfiles = dir.0.join("dotfiles");
        let cfg_dir = dir.0.join("cfg");
        fs::create_dir_all(&dotfiles).unwrap();
        fs::create_dir_all(&cfg_dir).unwrap();

        let real_cfg = dotfiles.join("config.toml");
        let link_cfg = cfg_dir.join("config.toml");
        fs::write(&real_cfg, "[wall]\nagent_teams = true\n").unwrap();
        std::os::unix::fs::symlink(&real_cfg, &link_cfg).unwrap();

        let (tx, rx) = mpsc::channel::<()>();
        let watcher = ConfigWatcher::start(
            vec![link_cfg.clone()],
            Arc::new(move || {
                let _ = tx.send(());
            }),
        )
        .expect("config watcher should start on symlinked config");

        // Hold an open file descriptor on the original target inode so Linux keeps the old inode
        // alive across atomic rename (`IN_ATTRIB` rather than `IN_DELETE_SELF`/`IN_IGNORED`).
        let _held_old_inode = fs::File::open(&real_cfg).unwrap();

        // 1. Atomic replace of symlink target triggers reload AND re-arms onto the new inode.
        let staged1 = dotfiles.join(".config.toml.tmp1");
        fs::write(&staged1, "[wall]\nagent_teams = false\n").unwrap();
        fs::rename(&staged1, &real_cfg).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("first atomic replace of symlink target must wake watcher");

        // 2. Subsequent in-place edit on the NEW inode MUST still wake the watcher while the first
        //    old inode is still held open!
        fs::write(&real_cfg, "[wall]\ngroup_nest_depth = 6\n").unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("subsequent edit on replaced symlink target must still wake watcher");

        drop(_held_old_inode);
        drop(watcher);
    }
}
