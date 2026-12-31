//! Reusable background workers: focus-aware [`FocusPoller`] (0% CPU while paused) and
//! synchronous-mtime [`ConfigFileWatch`] for external config reload detection.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

use glyph_ui::kit::{EventSink, PollerControl};

/// Minimum active polling interval enforced by [`FocusPoller`] (`250 ms`).
pub const MIN_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// File identity stamp `(mtime, len)` tracked by [`ConfigFileWatch`].
pub type FileStamp = (SystemTime, u64);

enum PollerCmd {
    Nudge,
    Wake,
    Stop,
}

struct PollerState {
    tx: Mutex<mpsc::Sender<PollerCmd>>,
    paused: AtomicBool,
    interval_ms: AtomicU64,
}

impl PollerState {
    fn send(&self, cmd: PollerCmd) {
        if let Ok(guard) = self.tx.lock() {
            let _ = guard.send(cmd);
        }
    }

    fn interval(&self) -> Duration {
        Duration::from_millis(self.interval_ms.load(Ordering::Relaxed).max(1))
    }
}

impl PollerControl for PollerState {
    fn set_paused(&self, paused: bool) {
        let prev = self.paused.swap(paused, Ordering::AcqRel);
        if prev == paused {
            return;
        }
        if paused {
            // Wake from `recv_timeout` so the thread immediately parks on blocking `recv()`.
            self.send(PollerCmd::Wake);
        } else {
            // Resume with an immediate refresh.
            self.send(PollerCmd::Nudge);
        }
    }

    fn nudge(&self) {
        self.send(PollerCmd::Nudge);
    }
}

/// Focus-aware background polling thread implementing [`PollerControl`].
///
/// - When paused: blocks on `mpsc::Receiver::recv()` (0 timers, 0 wakeups, 0% CPU).
/// - When active: sleeps via `recv_timeout(interval)` and wakes immediately on [`Self::nudge`],
///   [`Self::set_paused`], [`Self::set_interval`], or [`Self::shutdown`].
/// - Joins cleanly on [`Self::shutdown`] and [`Drop`].
pub struct FocusPoller {
    state: Arc<PollerState>,
    handle: Option<JoinHandle<()>>,
}

impl FocusPoller {
    /// Spawn a background poller invoking `poll_fn(&sink)` on each active tick or explicit nudge.
    pub fn spawn<E, F>(
        thread_name: impl Into<String>,
        interval: Duration,
        initially_paused: bool,
        sink: EventSink<E>,
        poll_fn: F,
    ) -> Self
    where
        E: Send + 'static,
        F: FnMut(&EventSink<E>) + Send + 'static,
    {
        let clamped_ms = interval.max(MIN_POLL_INTERVAL).as_millis() as u64;
        Self::spawn_raw(thread_name, clamped_ms, initially_paused, sink, poll_fn)
    }

    /// Spawn a diff-only background poller that calls `fetch()` and sends `map_event(val)` into
    /// `sink` ONLY when the fetched value differs (`!=`) from the previous emission.
    pub fn spawn_diff<E, T, F, M>(
        thread_name: impl Into<String>,
        interval: Duration,
        initially_paused: bool,
        sink: EventSink<E>,
        mut fetch: F,
        mut map_event: M,
    ) -> Self
    where
        E: Send + 'static,
        T: PartialEq + Clone + Send + 'static,
        F: FnMut() -> T + Send + 'static,
        M: FnMut(T) -> E + Send + 'static,
    {
        let mut last: Option<T> = None;
        Self::spawn(thread_name, interval, initially_paused, sink, move |sink| {
            let next = fetch();
            if last.as_ref() != Some(&next) {
                last = Some(next.clone());
                let ev = map_event(next);
                let _ = sink.send(ev);
            }
        })
    }

    /// Internal spawner with explicit millisecond interval (used by tests needing fast intervals).
    fn spawn_raw<E, F>(
        thread_name: impl Into<String>,
        interval_ms: u64,
        initially_paused: bool,
        sink: EventSink<E>,
        mut poll_fn: F,
    ) -> Self
    where
        E: Send + 'static,
        F: FnMut(&EventSink<E>) + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<PollerCmd>();
        let state = Arc::new(PollerState {
            tx: Mutex::new(tx),
            paused: AtomicBool::new(initially_paused),
            interval_ms: AtomicU64::new(interval_ms.max(1)),
        });
        let bg_state = Arc::clone(&state);
        let name = thread_name.into();
        let handle = thread::Builder::new()
            .name(name)
            .spawn(move || {
                let mut run_immediately = !initially_paused;
                loop {
                    // Drain any queued commands before deciding whether to poll or sleep.
                    while let Ok(cmd) = rx.try_recv() {
                        match cmd {
                            PollerCmd::Stop => return,
                            PollerCmd::Nudge => run_immediately = true,
                            PollerCmd::Wake => {}
                        }
                    }

                    if run_immediately {
                        run_immediately = false;
                        poll_fn(&sink);
                    }

                    if bg_state.paused.load(Ordering::Acquire) {
                        // Strict 0% CPU wait while paused.
                        match rx.recv() {
                            Ok(PollerCmd::Stop) | Err(_) => return,
                            Ok(PollerCmd::Nudge) => run_immediately = true,
                            Ok(PollerCmd::Wake) => {}
                        }
                    } else {
                        match rx.recv_timeout(bg_state.interval()) {
                            Ok(PollerCmd::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                                return;
                            }
                            Ok(PollerCmd::Nudge) | Err(mpsc::RecvTimeoutError::Timeout) => {
                                run_immediately = true;
                            }
                            Ok(PollerCmd::Wake) => {}
                        }
                    }
                }
            })
            .ok();
        Self { state, handle }
    }

    /// Return a weak [`PollerControl`] handle suitable for `HostCtx::register_poller`.
    #[must_use]
    pub fn control_weak(&self) -> Weak<dyn PollerControl> {
        Arc::downgrade(&self.state) as Weak<dyn PollerControl>
    }

    /// Whether the poller is currently paused.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.state.paused.load(Ordering::Acquire)
    }

    /// Update the active polling interval (clamped to [`MIN_POLL_INTERVAL`]) and wake the sleeper.
    pub fn set_interval(&self, interval: Duration) {
        let clamped_ms = interval.max(MIN_POLL_INTERVAL).as_millis() as u64;
        self.state.interval_ms.store(clamped_ms, Ordering::Relaxed);
        self.state.send(PollerCmd::Wake);
    }

    /// Signal the background thread to exit and join it cleanly.
    pub fn shutdown(&mut self) {
        self.state.send(PollerCmd::Stop);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl PollerControl for FocusPoller {
    fn set_paused(&self, paused: bool) {
        self.state.set_paused(paused);
    }

    fn nudge(&self) {
        self.state.nudge();
    }
}

impl Drop for FocusPoller {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Synchronous `(mtime, len)` tracker preventing self-saves from triggering spurious external
/// reload events.
///
/// Cloning a [`ConfigFileWatch`] shares the same underlying `Arc<Mutex<Option<(SystemTime, u64)>>>`
/// guard so UI writes (`record_self_save`) and background polls (`check_external_change` +
/// `commit`) stay strictly synchronized.
#[derive(Clone, Debug)]
pub struct ConfigFileWatch {
    path: PathBuf,
    stamp: Arc<Mutex<Option<FileStamp>>>,
}

impl ConfigFileWatch {
    /// Create a watch rooted at `path`, recording its initial `(mtime, len)` stamp if present.
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        let initial = stat_file(&path);
        Self::from_stamp(path, initial)
    }

    /// Create a watch rooted at `path` with an explicit initial stamp.
    #[must_use]
    pub fn from_stamp(path: PathBuf, stamp: Option<FileStamp>) -> Self {
        Self {
            path,
            stamp: Arc::new(Mutex::new(stamp)),
        }
    }

    /// Watched file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Currently stored `(mtime, len)` stamp.
    #[must_use]
    pub fn current_stamp(&self) -> Option<FileStamp> {
        *self.stamp.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Call synchronously right after saving `self.path` atomically.
    ///
    /// If `stat()` succeeds, records the fresh `(mtime, len)` so the background poller will not
    /// treat our own save as an external edit. If `stat()` fails (`None`), preserves the existing
    /// stored stamp unchanged (never clobbering it with `None`).
    pub fn record_self_save(&self) -> bool {
        let Some(fresh) = stat_file(&self.path) else {
            return false;
        };
        *self.stamp.lock().unwrap_or_else(|e| e.into_inner()) = Some(fresh);
        true
    }

    /// Check whether the file on disk has a different `(mtime, len)` from the stored stamp.
    ///
    /// Returns `Some(new_stamp)` without mutating the stored stamp so the caller can parse the
    /// file first and call [`Self::commit`] only after parsing succeeds (mid-write partial files
    /// automatically retry on the next check).
    #[must_use]
    pub fn check_external_change(&self) -> Option<FileStamp> {
        let disk = stat_file(&self.path)?;
        let stored = *self.stamp.lock().unwrap_or_else(|e| e.into_inner());
        (stored != Some(disk)).then_some(disk)
    }

    /// Commit `stamp` after successfully loading/applying an external change.
    pub fn commit(&self, stamp: FileStamp) {
        *self.stamp.lock().unwrap_or_else(|e| e.into_inner()) = Some(stamp);
    }
}

fn stat_file(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?;
    Some((mtime, meta.len()))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    use super::*;

    #[test]
    fn focus_poller_stays_silent_when_paused_wakes_on_nudge_and_resume_and_joins() {
        let count = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel::<usize>();
        let c_bg = Arc::clone(&count);
        let sink = EventSink::new(move |n| tx.send(n).is_ok());

        let mut poller = FocusPoller::spawn_raw("test-poller", 40, true, sink, move |s| {
            let v = c_bg.fetch_add(1, Ordering::SeqCst) + 1;
            let _ = s.send(v);
        });

        // Paused on boot -> zero ticks.
        assert!(poller.is_paused());
        assert!(rx.recv_timeout(Duration::from_millis(90)).is_err());
        assert_eq!(count.load(Ordering::SeqCst), 0);

        // Explicit nudge runs once even while paused, then returns to 0% CPU sleep.
        poller.nudge();
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), 1);
        assert!(rx.recv_timeout(Duration::from_millis(90)).is_err());

        // Resume via PollerControl weak handle wakes immediately and keeps ticking.
        let weak = poller.control_weak();
        weak.upgrade().unwrap().set_paused(false);
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), 2);
        assert!(rx.recv_timeout(Duration::from_secs(1)).unwrap() >= 3);

        // Re-pause stops ticks cleanly.
        weak.upgrade().unwrap().set_paused(true);
        thread::sleep(Duration::from_millis(20));
        while rx.try_recv().is_ok() {}
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());

        // Shutdown joins immediately; dropping `poller` releases the control Arc.
        let t0 = Instant::now();
        poller.shutdown();
        assert!(t0.elapsed() < Duration::from_millis(300));
        drop(poller);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn focus_poller_spawn_diff_emits_only_on_change() {
        let state = Arc::new(AtomicUsize::new(1));
        let s_bg = Arc::clone(&state);
        let (tx, rx) = mpsc::channel::<usize>();
        let sink = EventSink::new(move |n| tx.send(n).is_ok());

        let mut poller = FocusPoller::spawn_diff(
            "test-diff",
            Duration::from_secs(60),
            true,
            sink,
            move || s_bg.load(Ordering::SeqCst),
            |v| v * 10,
        );

        poller.nudge();
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), 10);

        // Same value -> suppressed.
        poller.nudge();
        assert!(rx.recv_timeout(Duration::from_millis(80)).is_err());

        // Changed value -> emitted.
        state.store(2, Ordering::SeqCst);
        poller.nudge();
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), 20);

        poller.shutdown();
    }

    #[test]
    fn config_file_watch_suppresses_self_saves_and_preserves_stamp_on_failed_stat() {
        let dir = std::env::temp_dir().join(format!("glyph_app_cfg_watch_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "a = 1\n").unwrap();

        let watch = ConfigFileWatch::new(path.clone());
        let worker_watch = watch.clone();
        assert!(worker_watch.check_external_change().is_none());

        // Self-save changes file length (guaranteed stamp change even on coarse mtime FS).
        std::fs::write(&path, "a = 1\nb = 22222\n").unwrap();
        assert!(watch.record_self_save());
        assert!(
            worker_watch.check_external_change().is_none(),
            "self-save must not trigger external reload"
        );

        // External edit triggers detection until committed.
        std::fs::write(&path, "a = 1\nb = 22222\nc = 3333333\n").unwrap();
        let ext = worker_watch
            .check_external_change()
            .expect("external edit must be detected");
        // Before commit, still reports change (supports retry after mid-write parse failure).
        assert_eq!(worker_watch.check_external_change(), Some(ext));
        worker_watch.commit(ext);
        assert!(worker_watch.check_external_change().is_none());

        // Transient failure (missing file) must NOT clobber stored stamp with None.
        let before = watch.current_stamp();
        std::fs::remove_file(&path).unwrap();
        assert!(!watch.record_self_save());
        assert_eq!(
            watch.current_stamp(),
            before,
            "failed stat must preserve previous stamp"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
