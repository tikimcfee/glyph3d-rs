//! Event-driven watcher over the `--stage-ui-plugin` artifact with Unix `(dev, ino)` atomic
//! publication filtering.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use term_session::fs_watch::PathWatcher;

/// Event-driven watcher over the `--stage-ui-plugin` artifact (no timers, no sleeps).
///
/// The OS watch runs on [`PathWatcher`]'s thread; on Unix it signals only when the file's
/// `(dev, ino)` identity changes (atomic rename / hardlink publication, matching Cargo's artifact
/// uplift) so in-place partial writes never trigger mid-write reloads.
pub struct PluginFileWatcher {
    changed: Arc<AtomicBool>,
    _watcher: PathWatcher,
}

#[cfg(unix)]
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::metadata(path).ok()?;
    meta.is_file().then_some((meta.dev(), meta.ino()))
}

/// Pure identity-transition filter for [`PluginFileWatcher`]: returns `true` only when `next`
/// names a live file whose `(dev, ino)` differs from the previously observed identity (resetting
/// to `None` when the file disappears so remove + hardlink uplift still fires).
#[cfg(unix)]
pub(super) fn identity_changed(prev: &mut Option<(u64, u64)>, next: Option<(u64, u64)>) -> bool {
    if next.is_some() && next != *prev {
        *prev = next;
        true
    } else {
        if next.is_none() {
            *prev = None;
        }
        false
    }
}

impl PluginFileWatcher {
    /// Watch `path` (when given), calling `wake` on atomic publication (inode change on Unix).
    /// Returns `None` when `path` is `None` or the OS watcher could not start.
    pub fn start(path: Option<&Path>, wake: impl Fn() + Send + Sync + 'static) -> Option<Self> {
        let path = path?.to_path_buf();
        let changed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&changed);
        #[cfg(unix)]
        let cb: Arc<dyn Fn() + Send + Sync> = {
            let watched_path = path.clone();
            let last_id = std::sync::Mutex::new(file_identity(&watched_path));
            Arc::new(move || {
                let next = file_identity(&watched_path);
                let fire = {
                    let mut guard = last_id
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    identity_changed(&mut guard, next)
                };
                if fire {
                    flag.store(true, Ordering::Release);
                    wake();
                }
            })
        };
        #[cfg(not(unix))]
        let cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            flag.store(true, Ordering::Release);
            wake();
        });
        let watcher = PathWatcher::start("stage-ui-plugin-watch", vec![path], cb)?;
        Some(Self {
            changed,
            _watcher: watcher,
        })
    }

    /// Whether the artifact changed since the last call (clears the flag).
    pub fn take_changed(&self) -> bool {
        self.changed.swap(false, Ordering::AcqRel)
    }
}
