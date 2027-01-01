//! Read-only live watcher for desktop base theme truth (`$XDG_CONFIG_HOME/glyph3d/stage.json`).
//!
//! Stage is the strict single writer of `stage.json`; `glyph-app` NEVER writes to it.
//!
//! Watches the **parent directory** via self-contained `libc` syscalls (`inotify` on Linux,
//! `kqueue` on macOS, poll fallback on other targets) so Stage's atomic `tmp + rename` updates
//! reload live with 0 idle wakeups, a strict `1 MiB` read cap, and raw-byte deduplication.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use glyph_ui::{resolve_desktop_theme_json, DesktopThemeBase};

/// Hard cap (`1 MiB`) on bytes read from a watched desktop theme file.
pub const MAX_WATCHED_FILE_BYTES: u64 = 1024 * 1024;

/// Read and parse a desktop `stage.json` file with a strict `1 MiB` cap.
///
/// # Errors
/// Returns an error string when the file cannot be read, exceeds [`MAX_WATCHED_FILE_BYTES`], is
/// not valid UTF-8 JSON, or fails [`resolve_desktop_theme_json`].
pub fn read_desktop_theme_file(path: &Path) -> Result<(Vec<u8>, DesktopThemeBase), String> {
    let file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_WATCHED_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if (bytes.len() as u64) > MAX_WATCHED_FILE_BYTES {
        return Err(format!(
            "{} exceeds {MAX_WATCHED_FILE_BYTES}-byte read cap",
            path.display()
        ));
    }
    let val: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("parse {}: {e}", path.display()))?;
    let base = resolve_desktop_theme_json(&val)?;
    Ok((bytes, base))
}

/// Load desktop base theme from `path` if present and valid, else return
/// [`DesktopThemeBase::builtin_dark`] with `None` initial bytes.
#[must_use]
pub fn load_desktop_theme_or_default(path: Option<&Path>) -> (Option<Vec<u8>>, DesktopThemeBase) {
    let Some(p) = path else {
        return (None, DesktopThemeBase::builtin_dark());
    };
    match read_desktop_theme_file(p) {
        Ok((bytes, base)) => (Some(bytes), base),
        Err(_) => (None, DesktopThemeBase::builtin_dark()),
    }
}

/// Background parent-directory watcher for read-only desktop theme hot-reloads.
pub struct DesktopThemeWatcher {
    stop: Arc<WatcherStop>,
    handle: Option<JoinHandle<()>>,
}

impl DesktopThemeWatcher {
    /// Start watching `path` (by monitoring its parent directory) and invoke `on_change` whenever
    /// the file's raw bytes change and parse cleanly via [`resolve_desktop_theme_json`].
    pub fn start<F>(path: PathBuf, initial_bytes: Option<Vec<u8>>, on_change: F) -> Self
    where
        F: FnMut(DesktopThemeBase) + Send + 'static,
    {
        let stop = Arc::new(WatcherStop::new());
        let stop_bg = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("glyph-theme-watch".to_owned())
            .spawn(move || {
                watch_loop(&path, initial_bytes, &stop_bg, on_change);
            })
            .ok();
        Self { stop, handle }
    }

    /// Signal the background watcher thread to exit and join it cleanly.
    pub fn shutdown(&mut self) {
        self.stop.signal();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    fn watch_attach_count(&self) -> usize {
        self.stop.attach_count.load(Ordering::Acquire)
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    fn error_backoff_count(&self) -> usize {
        self.stop.error_backoff_count.load(Ordering::Acquire)
    }
}

impl Drop for DesktopThemeWatcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn try_reload_if_changed<F>(path: &Path, last_bytes: &mut Option<Vec<u8>>, on_change: &mut F)
where
    F: FnMut(DesktopThemeBase),
{
    let file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return,
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_WATCHED_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return;
    }
    if (bytes.len() as u64) > MAX_WATCHED_FILE_BYTES {
        log::warn!(
            "glyph-app: ignoring {} (> {MAX_WATCHED_FILE_BYTES} bytes)",
            path.display()
        );
        return;
    }
    if last_bytes.as_deref() == Some(bytes.as_slice()) {
        return;
    }
    let val: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            log::debug!("glyph-app: skipping invalid desktop theme JSON: {e}");
            return;
        }
    };
    match resolve_desktop_theme_json(&val) {
        Ok(base) => {
            *last_bytes = Some(bytes);
            on_change(base);
        }
        Err(e) => {
            log::debug!("glyph-app: skipping desktop theme update: {e}");
        }
    }
}

/// Walk upward from `parent` to find the nearest existing directory to watch so missing config
/// directories still block at 0 idle wakeups (upgrading the watch as intermediate directories
/// appear). Returns `(watch_dir, is_exact_parent)`.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn nearest_existing_dir(parent: &Path) -> Option<(PathBuf, bool)> {
    let mut cur = parent;
    loop {
        if cur.is_dir() {
            return Some((cur.to_path_buf(), cur == parent));
        }
        cur = cur.parent()?;
    }
}

/// Interruptible backoff sleep on a stop wake descriptor (`wake_fd` on Linux, `pipe_read` on
/// macOS): returns immediately if shutdown is signaled, or after `timeout_ms` ms.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn wait_interruptible_ms(wake_fd: libc::c_int, timeout_ms: libc::c_int) {
    if wake_fd < 0 {
        thread::sleep(std::time::Duration::from_millis(timeout_ms.max(1) as u64));
        return;
    }
    let mut fds = [libc::pollfd {
        fd: wake_fd,
        events: libc::POLLIN,
        revents: 0,
    }];
    // SAFETY: `fds` points to 1 valid `pollfd` entry.
    let _ = unsafe { libc::poll(fds.as_mut_ptr(), 1, timeout_ms) };
}

// ── Linux: inotify + eventfd (0 idle wakeups) ───────────────────────────────

#[cfg(target_os = "linux")]
struct WatcherStop {
    flag: AtomicBool,
    wake_fd: libc::c_int,
    #[cfg(test)]
    attach_count: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    error_backoff_count: std::sync::atomic::AtomicUsize,
}

#[cfg(target_os = "linux")]
impl WatcherStop {
    fn new() -> Self {
        // SAFETY: `eventfd` with valid flags returns either a new fd or -1.
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        Self {
            flag: AtomicBool::new(false),
            wake_fd: fd,
            #[cfg(test)]
            attach_count: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            error_backoff_count: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn is_stopped(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    fn signal(&self) {
        self.flag.store(true, Ordering::Release);
        if self.wake_fd >= 0 {
            let one: u64 = 1;
            // SAFETY: `wake_fd` is a valid open eventfd owned by `self`; `one` is an 8-byte u64.
            let _ = unsafe {
                libc::write(
                    self.wake_fd,
                    (&raw const one).cast::<libc::c_void>(),
                    std::mem::size_of::<u64>(),
                )
            };
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for WatcherStop {
    fn drop(&mut self) {
        if self.wake_fd >= 0 {
            // SAFETY: `wake_fd` is exclusively owned by `self` and closed once on Drop.
            unsafe {
                libc::close(self.wake_fd);
            }
            self.wake_fd = -1;
        }
    }
}

#[cfg(target_os = "linux")]
struct OwnedFd(libc::c_int);

#[cfg(target_os = "linux")]
impl Drop for OwnedFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            // SAFETY: `self.0` is an exclusively owned valid fd.
            unsafe {
                libc::close(self.0);
            }
            self.0 = -1;
        }
    }
}

#[cfg(target_os = "linux")]
fn watch_loop<F>(path: &Path, mut last_bytes: Option<Vec<u8>>, stop: &WatcherStop, mut on_change: F)
where
    F: FnMut(DesktopThemeBase),
{
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let Some(target_name) = path.file_name().map(|n| n.as_bytes().to_vec()) else {
        return;
    };
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    // SAFETY: `inotify_init1` with standard flags returns an owned fd or -1.
    let ino_raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if ino_raw < 0 {
        watch_loop_poll_fallback(path, last_bytes, stop, on_change);
        return;
    }
    // Wrap immediately in RAII `OwnedFd` so an `eventfd` failure never leaks `ino_raw`.
    let ino_fd = OwnedFd(ino_raw);
    if stop.wake_fd < 0 {
        watch_loop_poll_fallback(path, last_bytes, stop, on_change);
        return;
    }

    let mask = libc::IN_MOVED_TO
        | libc::IN_CLOSE_WRITE
        | libc::IN_CREATE
        | libc::IN_MODIFY
        | libc::IN_DELETE
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF;

    let mut wd: libc::c_int = -1;
    let mut watched_dir: Option<PathBuf> = None;
    let mut watching_exact_parent = false;

    #[repr(align(8))]
    struct AlignedBuf([u8; 4096]);
    let mut buf = AlignedBuf([0u8; 4096]);

    while !stop.is_stopped() {
        if wd < 0 {
            let Some((dir_to_watch, exact)) = nearest_existing_dir(parent) else {
                break;
            };
            let Ok(dir_cstr) = CString::new(dir_to_watch.as_os_str().as_bytes()) else {
                break;
            };
            // SAFETY: `ino_fd.0` is open and `dir_cstr` is a valid NUL-terminated path.
            wd = unsafe { libc::inotify_add_watch(ino_fd.0, dir_cstr.as_ptr(), mask) };
            if wd >= 0 {
                #[cfg(test)]
                stop.attach_count.fetch_add(1, Ordering::Release);
                watched_dir = Some(dir_to_watch);
                watching_exact_parent = exact;
                if exact {
                    // Close startup/upgrade race between dir creation and watch registration.
                    try_reload_if_changed(path, &mut last_bytes, &mut on_change);
                } else if nearest_existing_dir(parent)
                    .is_some_and(|(next_dir, _)| watched_dir.as_ref() != Some(&next_dir))
                {
                    // A closer ancestor or target parent appeared before the watch attached:
                    // immediately upgrade so we never miss a fast `create_dir_all`.
                    // SAFETY: `ino_fd.0` is open and `wd` is a valid watch descriptor on it.
                    unsafe {
                        libc::inotify_rm_watch(ino_fd.0, wd);
                    }
                    wd = -1;
                    watched_dir = None;
                    continue;
                }
            } else {
                // Watch failed (e.g. ENOSPC / EACCES / transient race): back off interruptibly on
                // `wake_fd` so we never spin at 100% CPU while still exiting immediately on drop.
                #[cfg(test)]
                stop.error_backoff_count.fetch_add(1, Ordering::Release);
                log::debug!(
                    "glyph-app: inotify_add_watch failed on {}; backing off 1s",
                    dir_to_watch.display()
                );
                wait_interruptible_ms(stop.wake_fd, 1000);
                if stop.is_stopped() {
                    break;
                }
                try_reload_if_changed(path, &mut last_bytes, &mut on_change);
                continue;
            }
        }

        let mut fds = [
            libc::pollfd {
                fd: ino_fd.0,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stop.wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // Infinite timeout (-1) -> strict 0 idle wakeups even when target parent dir doesn't exist.
        // SAFETY: `fds` points to 2 valid `pollfd` entries.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if stop.is_stopped() {
            break;
        }
        if rc < 0 {
            continue;
        }
        if (fds[0].revents & libc::POLLIN) == 0 {
            continue;
        }

        let mut matched = false;
        let mut need_rewatch = false;
        let mut watch_removed_by_kernel = false;
        loop {
            // SAFETY: `ino_fd.0` is open and `buf.0` is a valid writable 4096-byte buffer.
            let n = unsafe {
                libc::read(
                    ino_fd.0,
                    buf.0.as_mut_ptr().cast::<libc::c_void>(),
                    buf.0.len(),
                )
            };
            if n <= 0 {
                break;
            }
            let total = n as usize;
            let hdr_size = std::mem::size_of::<libc::inotify_event>();
            let mut off = 0usize;
            while off + hdr_size <= total {
                // SAFETY: `off + hdr_size <= total <= buf.0.len()`, and `read_unaligned`
                // handles any alignment offset cleanly.
                let ev = unsafe {
                    std::ptr::read_unaligned(buf.0.as_ptr().add(off).cast::<libc::inotify_event>())
                };
                let name_len = ev.len as usize;
                let name_start = off + hdr_size;
                let name_end = (name_start + name_len).min(total);
                off = name_start.saturating_add(name_len);

                // Queue overflow uses `ev.wd == -1`; handle before filtering by active `wd`.
                if (ev.mask & libc::IN_Q_OVERFLOW) != 0 {
                    matched = true;
                    if !watching_exact_parent {
                        need_rewatch = true;
                    }
                    continue;
                }
                // Filter out stale events (especially `IN_IGNORED` queued by `inotify_rm_watch`
                // after an ancestor->parent upgrade) so they never invalidate the active watch.
                if ev.wd != wd {
                    continue;
                }

                if (ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_IGNORED)) != 0 {
                    need_rewatch = true;
                    matched = true;
                    if (ev.mask & libc::IN_IGNORED) != 0 {
                        watch_removed_by_kernel = true;
                    }
                } else if !watching_exact_parent {
                    // Watching an ancestor directory: check if a closer ancestor or target parent
                    // appeared so we can upgrade the watch cleanly.
                    if let Some((next_dir, _)) = nearest_existing_dir(parent) {
                        if watched_dir.as_ref() != Some(&next_dir) {
                            need_rewatch = true;
                        }
                    }
                } else if name_len > 0 && name_start < name_end {
                    let raw_name = &buf.0[name_start..name_end];
                    let nul = raw_name
                        .iter()
                        .position(|&b| b == 0)
                        .unwrap_or(raw_name.len());
                    if &raw_name[..nul] == target_name.as_slice() {
                        matched = true;
                    }
                }
            }
        }

        if need_rewatch {
            if wd >= 0 && !watch_removed_by_kernel {
                // SAFETY: `ino_fd.0` is open and `wd` is a valid watch descriptor on it.
                unsafe {
                    libc::inotify_rm_watch(ino_fd.0, wd);
                }
            }
            wd = -1;
            watched_dir = None;
            watching_exact_parent = false;
        }
        if matched && watching_exact_parent {
            try_reload_if_changed(path, &mut last_bytes, &mut on_change);
        }
    }
}

#[cfg(target_os = "linux")]
fn watch_loop_poll_fallback<F>(
    path: &Path,
    mut last_bytes: Option<Vec<u8>>,
    stop: &WatcherStop,
    mut on_change: F,
) where
    F: FnMut(DesktopThemeBase),
{
    while !stop.is_stopped() {
        try_reload_if_changed(path, &mut last_bytes, &mut on_change);
        wait_interruptible_ms(stop.wake_fd, 2000);
    }
}

// ── macOS: kqueue + wakeup pipe (0 idle wakeups) ────────────────────────────

#[cfg(target_os = "macos")]
struct WatcherStop {
    flag: AtomicBool,
    pipe_read: libc::c_int,
    pipe_write: libc::c_int,
    #[cfg(test)]
    attach_count: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    error_backoff_count: std::sync::atomic::AtomicUsize,
}

#[cfg(target_os = "macos")]
impl WatcherStop {
    fn new() -> Self {
        let mut fds = [-1 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-element array for `pipe`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } == 0 {
            for &fd in &fds {
                // SAFETY: `fd` is an open pipe descriptor returned by `pipe`.
                unsafe {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK);
                }
            }
        }
        Self {
            flag: AtomicBool::new(false),
            pipe_read: fds[0],
            pipe_write: fds[1],
            #[cfg(test)]
            attach_count: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            error_backoff_count: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn is_stopped(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    fn signal(&self) {
        self.flag.store(true, Ordering::Release);
        if self.pipe_write >= 0 {
            let b: u8 = 1;
            // SAFETY: `pipe_write` is an open non-blocking pipe owned by `self`.
            let _ =
                unsafe { libc::write(self.pipe_write, (&raw const b).cast::<libc::c_void>(), 1) };
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for WatcherStop {
    fn drop(&mut self) {
        if self.pipe_read >= 0 {
            // SAFETY: `pipe_read` is exclusively owned by `self`.
            unsafe {
                libc::close(self.pipe_read);
            }
            self.pipe_read = -1;
        }
        if self.pipe_write >= 0 {
            // SAFETY: `pipe_write` is exclusively owned by `self`.
            unsafe {
                libc::close(self.pipe_write);
            }
            self.pipe_write = -1;
        }
    }
}

#[cfg(target_os = "macos")]
struct OwnedFd(libc::c_int);

#[cfg(target_os = "macos")]
impl Drop for OwnedFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            // SAFETY: `self.0` is exclusively owned and closed once on Drop.
            unsafe {
                libc::close(self.0);
            }
            self.0 = -1;
        }
    }
}

#[cfg(target_os = "macos")]
fn watch_loop<F>(path: &Path, mut last_bytes: Option<Vec<u8>>, stop: &WatcherStop, mut on_change: F)
where
    F: FnMut(DesktopThemeBase),
{
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    // SAFETY: `kqueue()` returns an owned fd or -1.
    let kq_raw = unsafe { libc::kqueue() };
    if kq_raw < 0 {
        while !stop.is_stopped() {
            try_reload_if_changed(path, &mut last_bytes, &mut on_change);
            thread::sleep(std::time::Duration::from_secs(2));
        }
        return;
    }
    let kq = OwnedFd(kq_raw);
    if stop.pipe_read < 0 {
        while !stop.is_stopped() {
            try_reload_if_changed(path, &mut last_bytes, &mut on_change);
            thread::sleep(std::time::Duration::from_secs(2));
        }
        return;
    }
    // SAFETY: `kq.0` is a valid kqueue descriptor.
    unsafe {
        libc::fcntl(kq.0, libc::F_SETFD, libc::FD_CLOEXEC);
    }

    // Register wakeup pipe once on `kq`.
    let wake_ev = libc::kevent {
        ident: stop.pipe_read as libc::uintptr_t,
        filter: libc::EVFILT_READ,
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: `kq.0` is open and `wake_ev` is a single initialized `kevent`.
    let _ = unsafe { libc::kevent(kq.0, &wake_ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };

    let mut dir_fd: Option<OwnedFd> = None;
    let mut watched_dir: Option<PathBuf> = None;
    let mut watching_exact_parent = false;

    while !stop.is_stopped() {
        if dir_fd.is_none() {
            let Some((dir_to_watch, exact)) = nearest_existing_dir(parent) else {
                break;
            };
            let Ok(dir_cstr) = CString::new(dir_to_watch.as_os_str().as_bytes()) else {
                break;
            };
            // SAFETY: `dir_cstr` is a valid NUL-terminated path.
            let fd = unsafe { libc::open(dir_cstr.as_ptr(), libc::O_EVTONLY | libc::O_CLOEXEC) };
            if fd >= 0 {
                let vnode_ev = libc::kevent {
                    ident: fd as libc::uintptr_t,
                    filter: libc::EVFILT_VNODE,
                    flags: libc::EV_ADD | libc::EV_CLEAR,
                    fflags: libc::NOTE_WRITE
                        | libc::NOTE_RENAME
                        | libc::NOTE_DELETE
                        | libc::NOTE_EXTEND
                        | libc::NOTE_ATTRIB,
                    data: 0,
                    udata: std::ptr::null_mut(),
                };
                // SAFETY: `kq.0` is open and `vnode_ev` registers the valid `fd`.
                let rc = unsafe {
                    libc::kevent(
                        kq.0,
                        &vnode_ev,
                        1,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null(),
                    )
                };
                if rc >= 0 {
                    #[cfg(test)]
                    stop.attach_count.fetch_add(1, Ordering::Release);
                    dir_fd = Some(OwnedFd(fd));
                    watched_dir = Some(dir_to_watch);
                    watching_exact_parent = exact;
                    if exact {
                        try_reload_if_changed(path, &mut last_bytes, &mut on_change);
                    } else if nearest_existing_dir(parent)
                        .is_some_and(|(next_dir, _)| watched_dir.as_ref() != Some(&next_dir))
                    {
                        dir_fd = None;
                        watched_dir = None;
                        continue;
                    }
                } else {
                    // SAFETY: `fd` was just opened and failed to register.
                    unsafe {
                        libc::close(fd);
                    }
                    #[cfg(test)]
                    stop.error_backoff_count.fetch_add(1, Ordering::Release);
                    wait_interruptible_ms(stop.pipe_read, 1000);
                    if stop.is_stopped() {
                        break;
                    }
                    try_reload_if_changed(path, &mut last_bytes, &mut on_change);
                    continue;
                }
            } else {
                // `open(O_EVTONLY)` failed (e.g. EACCES / EMFILE): interruptible 1s backoff.
                #[cfg(test)]
                stop.error_backoff_count.fetch_add(1, Ordering::Release);
                wait_interruptible_ms(stop.pipe_read, 1000);
                if stop.is_stopped() {
                    break;
                }
                try_reload_if_changed(path, &mut last_bytes, &mut on_change);
                continue;
            }
        }

        // SAFETY: `libc::kevent` is a plain C POD struct where all-zero bytes are valid before `kevent()` fills it.
        let mut events: [libc::kevent; 4] = unsafe { std::mem::zeroed() };
        // Infinite timeout (null) -> strict 0 idle wakeups even while watching an ancestor dir.
        // SAFETY: `kq.0` is open and `events` has capacity 4.
        let n = unsafe {
            libc::kevent(
                kq.0,
                std::ptr::null(),
                0,
                events.as_mut_ptr(),
                events.len() as libc::c_int,
                std::ptr::null(),
            )
        };
        if stop.is_stopped() {
            break;
        }
        if n <= 0 {
            continue;
        }
        let mut dir_changed = false;
        let mut need_reopen = false;
        for ev in &events[..n as usize] {
            if ev.filter == libc::EVFILT_VNODE {
                dir_changed = true;
                if (ev.fflags & (libc::NOTE_DELETE | libc::NOTE_RENAME)) != 0 {
                    need_reopen = true;
                }
            }
        }
        if !watching_exact_parent && dir_changed {
            if let Some((next_dir, _)) = nearest_existing_dir(parent) {
                if watched_dir.as_ref() != Some(&next_dir) {
                    need_reopen = true;
                }
            }
        }
        if need_reopen {
            dir_fd = None;
            watched_dir = None;
            watching_exact_parent = false;
        } else if dir_changed && watching_exact_parent {
            try_reload_if_changed(path, &mut last_bytes, &mut on_change);
        }
    }
}

// ── Other targets: channel-based poll fallback ──────────────────────────────

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
struct WatcherStop {
    flag: AtomicBool,
    tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
    rx: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl WatcherStop {
    fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        Self {
            flag: AtomicBool::new(false),
            tx: std::sync::Mutex::new(Some(tx)),
            rx: std::sync::Mutex::new(Some(rx)),
        }
    }

    fn is_stopped(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    fn signal(&self) {
        self.flag.store(true, Ordering::Release);
        if let Ok(mut guard) = self.tx.lock() {
            if let Some(tx) = guard.take() {
                let _ = tx.send(());
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn watch_loop<F>(path: &Path, mut last_bytes: Option<Vec<u8>>, stop: &WatcherStop, mut on_change: F)
where
    F: FnMut(DesktopThemeBase),
{
    let rx = stop.rx.lock().ok().and_then(|mut g| g.take());
    while !stop.is_stopped() {
        try_reload_if_changed(path, &mut last_bytes, &mut on_change);
        if let Some(r) = &rx {
            let _ = r.recv_timeout(std::time::Duration::from_secs(2));
        } else {
            thread::sleep(std::time::Duration::from_secs(2));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::*;

    static WATCH_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let seq = WATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "glyph_app_watch_{tag}_{}_{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn read_desktop_theme_file_enforces_1mib_cap_and_parses_font() {
        let dir = temp_dir("cap");
        let path = dir.join("stage.json");

        std::fs::write(
            &path,
            r#"{"theme_preset":"tokyo_night","compose":{"font_family":"cousine","font_weight":450}}"#,
        )
        .unwrap();
        let (bytes, base) = read_desktop_theme_file(&path).unwrap();
        assert!(!bytes.is_empty());
        assert_eq!(base.preset_name, "tokyo_night");
        assert_eq!(base.font_family.as_deref(), Some("cousine"));
        assert_eq!(base.font_weight, Some(450.0));

        // Oversized (> 1 MiB) file must be rejected cleanly.
        let oversized = vec![b' '; (MAX_WATCHED_FILE_BYTES as usize) + 64];
        std::fs::write(&path, oversized).unwrap();
        let err = read_desktop_theme_file(&path).unwrap_err();
        assert!(err.contains("cap"), "expected cap error, got: {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parent_dir_watcher_survives_atomic_rename_and_deduplicates_bytes() {
        let dir = temp_dir("atomic");
        let stage_path = dir.join("stage.json");
        let initial = br#"{"theme_preset":"dark"}"#;
        std::fs::write(&stage_path, initial).unwrap();

        let (tx, rx) = mpsc::channel::<DesktopThemeBase>();
        let mut watcher =
            DesktopThemeWatcher::start(stage_path.clone(), Some(initial.to_vec()), move |base| {
                let _ = tx.send(base);
            });

        // Give the watcher thread a moment to attach its directory watch.
        thread::sleep(Duration::from_millis(60));

        // 1. Identical bytes rewrite must be deduplicated (0 notifications).
        let tmp0 = dir.join("stage.json.tmp.0");
        std::fs::write(&tmp0, initial).unwrap();
        std::fs::rename(&tmp0, &stage_path).unwrap();
        assert!(
            rx.recv_timeout(Duration::from_millis(120)).is_err(),
            "identical raw bytes must not trigger reload"
        );

        // 2. Malformed JSON must not crash or fire.
        let tmp_bad = dir.join("stage.json.tmp.bad");
        std::fs::write(&tmp_bad, b"{not valid json").unwrap();
        std::fs::rename(&tmp_bad, &stage_path).unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(120)).is_err());

        // 3. Valid atomic tmp + rename update must deliver live reload.
        let tmp1 = dir.join("stage.json.tmp.1");
        std::fs::write(
            &tmp1,
            br#"{"theme_preset":"nord","compose":{"font_family":"monaspace-argon","font_weight":500}}"#,
        )
        .unwrap();
        std::fs::rename(&tmp1, &stage_path).unwrap();

        let updated = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("atomic rename should deliver desktop theme update");
        assert_eq!(updated.preset_name, "nord");
        assert_eq!(updated.font_family.as_deref(), Some("monaspace-argon"));
        assert_eq!(updated.font_weight, Some(500.0));

        // 4. Shutdown joins promptly without waiting for a poll timer.
        let start = Instant::now();
        watcher.shutdown();
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "shutdown should wake and join immediately"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ancestor_watcher_upgrades_on_late_parent_dir_creation_and_delivers_reload() {
        let root = temp_dir("late_parent");
        let missing_parent = root.join("nested").join("glyph3d");
        let stage_path = missing_parent.join("stage.json");
        assert!(!missing_parent.exists());

        let (tx, rx) = mpsc::channel::<DesktopThemeBase>();
        let mut watcher = DesktopThemeWatcher::start(stage_path.clone(), None, move |base| {
            let _ = tx.send(base);
        });

        // Give watcher time to attach onto existing ancestor `root`.
        thread::sleep(Duration::from_millis(60));
        assert!(rx.try_recv().is_err());

        // Create nested parent dirs and atomically rename stage.json into place.
        std::fs::create_dir_all(&missing_parent).unwrap();
        let tmp = missing_parent.join("stage.json.tmp");
        std::fs::write(&tmp, br#"{"theme_preset":"dracula"}"#).unwrap();
        std::fs::rename(&tmp, &stage_path).unwrap();

        let loaded = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("watcher should upgrade from ancestor and deliver dracula theme");
        assert_eq!(loaded.preset_name, "dracula");

        // R1 regression guard: dwell 120ms after upgrading from ancestor -> target parent and
        // confirm stale `IN_IGNORED` events do NOT cause an add/rm ping-pong loop.
        thread::sleep(Duration::from_millis(120));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let attaches = watcher.watch_attach_count();
            assert!(
                attaches <= 3,
                "ancestor upgrade must not ping-pong watch attachments (got {attaches})"
            );
        }

        let t0 = Instant::now();
        watcher.shutdown();
        assert!(t0.elapsed() < Duration::from_millis(500));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn unwatchable_dir_backs_off_without_spinning_and_interruptible_shutdown_is_instant() {
        use std::os::unix::fs::PermissionsExt;

        // 1. Direct verification that `wait_interruptible_ms` wakes immediately on stop signal.
        let stop = Arc::new(WatcherStop::new());
        let stop_bg = Arc::clone(&stop);
        let t0 = Instant::now();
        let h = thread::spawn(move || {
            #[cfg(target_os = "linux")]
            wait_interruptible_ms(stop_bg.wake_fd, 5000);
            #[cfg(target_os = "macos")]
            wait_interruptible_ms(stop_bg.pipe_read, 5000);
        });
        thread::sleep(Duration::from_millis(25));
        stop.signal();
        h.join().unwrap();
        assert!(
            t0.elapsed() < Duration::from_millis(400),
            "interruptible backoff must wake immediately on stop signal"
        );

        // 2. When non-root, chmod 0o000 causes EACCES on inotify_add_watch/open(O_EVTONLY):
        // verify the watcher backs off cleanly (<= 2 retries in 120ms, zero CPU spin) and joins
        // promptly on shutdown.
        // SAFETY: `geteuid()` is a standard POSIX query with no preconditions.
        let is_root = unsafe { libc::geteuid() } == 0;
        if !is_root {
            let root = temp_dir("eacces_backoff");
            let locked = root.join("locked");
            std::fs::create_dir_all(&locked).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

            let mut watcher = DesktopThemeWatcher::start(locked.join("stage.json"), None, |_| {});
            thread::sleep(Duration::from_millis(120));
            let attaches = watcher.watch_attach_count();
            let backoffs = watcher.error_backoff_count();

            let t_stop = Instant::now();
            watcher.shutdown();
            let stop_elapsed = t_stop.elapsed();

            // Always restore permissions before asserting so cleanup succeeds even on failure.
            let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700));
            let _ = std::fs::remove_dir_all(&root);

            assert_eq!(attaches, 0, "0o000 dir should not attach successfully");
            assert!(
                (1..=2).contains(&backoffs),
                "watch error must back off 1s instead of spinning (got {backoffs} in 120ms)"
            );
            assert!(
                stop_elapsed < Duration::from_millis(300),
                "shutdown during error backoff must wake immediately (took {stop_elapsed:?})"
            );
        }
    }
}
