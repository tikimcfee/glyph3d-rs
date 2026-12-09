//! `GLYPH_WALL_SHADER_DIR` hot reload: event-driven OS file watching (`inotify`/`kqueue`
//! via [`term_session::fs_watch::PathWatcher`]), waking the event loop on changes, validating
//! edits with `naga`, and swapping pipelines atomically without polling timers.

use std::borrow::Cow;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use term_session::fs_watch::PathWatcher;

use super::pipelines::{build_cell_pipelines, build_paper_pipeline, build_shape_pipelines};
use super::WallRenderer;

const PAPER_ENTRY_POINTS: &[&str] = &["vs_paper", "fs_paper"];
const SHAPE_ENTRY_POINTS: &[&str] = &["vs_shape", "fs_shape"];
const CELL_ENTRY_POINTS: &[&str] = &[
    "vs_panel",
    "fs_panel",
    "vs_fill",
    "fs_fill",
    "vs_ink",
    "fs_ink",
    "vs_cursor",
    "fs_cursor",
    "vs_label",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchedShaderKind {
    Paper,
    Shapes,
    Cells,
}

const WATCHED_KINDS: [WatchedShaderKind; 3] = [
    WatchedShaderKind::Paper,
    WatchedShaderKind::Shapes,
    WatchedShaderKind::Cells,
];

impl WatchedShaderKind {
    const fn file_name(self) -> &'static str {
        match self {
            Self::Paper => "wall_paper.wgsl",
            Self::Shapes => "wall_shapes.wgsl",
            Self::Cells => "wall_cells.wgsl",
        }
    }

    const fn entry_points(self) -> &'static [&'static str] {
        match self {
            Self::Paper => PAPER_ENTRY_POINTS,
            Self::Shapes => SHAPE_ENTRY_POINTS,
            Self::Cells => CELL_ENTRY_POINTS,
        }
    }
}

struct WatchedShader {
    kind: WatchedShaderKind,
    last_bytes: Option<Vec<u8>>,
    last_error: Option<String>,
    notice: Option<String>,
}

pub(super) struct ShaderWatcher {
    dir: PathBuf,
    dirty: Arc<AtomicBool>,
    _watch: PathWatcher,
    files: [WatchedShader; 3],
    active_notice: Option<String>,
}

impl ShaderWatcher {
    fn from_dir(dir: PathBuf, wake: Option<Arc<dyn Fn() + Send + Sync>>) -> Option<Self> {
        let paths: Vec<PathBuf> = WATCHED_KINDS
            .iter()
            .map(|kind| dir.join(kind.file_name()))
            .collect();
        let dirty = Arc::new(AtomicBool::new(false));
        let dirty_cb = Arc::clone(&dirty);
        let on_change: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            dirty_cb.store(true, Ordering::Release);
            if let Some(wake) = &wake {
                wake();
            }
        });
        let (watch, snap) =
            PathWatcher::start_with_snapshot("wall-shader-watch", paths, on_change)?;
        let mut snap_iter = snap.into_iter();
        let files = WATCHED_KINDS.map(|kind| WatchedShader {
            kind,
            last_bytes: snap_iter.next().flatten(),
            last_error: None,
            notice: None,
        });
        Some(Self {
            dir,
            dirty,
            _watch: watch,
            files,
            active_notice: None,
        })
    }

    pub(super) fn from_env(wake: Option<Arc<dyn Fn() + Send + Sync>>) -> Option<Self> {
        let dir = std::env::var_os("GLYPH_WALL_SHADER_DIR")?;
        if dir.is_empty() {
            return None;
        }
        Self::from_dir(PathBuf::from(dir), wake)
    }

    fn refresh_notice(&mut self) -> bool {
        let next = self.files.iter().find_map(|f| f.notice.clone());
        let changed = next != self.active_notice;
        self.active_notice = next;
        changed
    }
}

/// Parse and validate WGSL source with `naga` and verify every required entry point exists.
fn validate_wall_wgsl(name: &str, src: &str, required_entries: &[&str]) -> Result<(), String> {
    let module = wgpu::naga::front::wgsl::parse_str(src)
        .map_err(|e| format!("{name}: {}", e.emit_to_string(src)))?;
    let mut validator = wgpu::naga::valid::Validator::new(
        wgpu::naga::valid::ValidationFlags::all(),
        wgpu::naga::valid::Capabilities::all(),
    );
    validator
        .validate(&module)
        .map_err(|e| format!("{name}: {}", e.emit_to_string(src)))?;
    for &entry in required_entries {
        if !module.entry_points.iter().any(|ep| ep.name == entry) {
            return Err(format!("{name}: missing entry point `{entry}`"));
        }
    }
    Ok(())
}

/// First non-empty line of a multi-line error, truncated for the wall's one-line notice bar.
fn compact_shader_error(name: &str, full: &str) -> String {
    let line = full
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("invalid WGSL");
    let stripped = line
        .strip_prefix(name)
        .and_then(|s| s.strip_prefix(':'))
        .map(str::trim)
        .unwrap_or(line);
    let mut out = format!("shader {name}: {stripped}");
    if out.len() > 140 {
        let mut end = 137;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out.push_str("...");
    }
    out
}

impl WallRenderer {
    /// Active one-line shader reload error notice, if the latest disk reload failed validation.
    pub fn shader_error_notice(&self) -> Option<&str> {
        self.shader_watcher
            .as_ref()
            .and_then(|w| w.active_notice.as_deref())
    }

    /// Override the watched shader directory (for tests; production reads `GLYPH_WALL_SHADER_DIR`).
    #[cfg(test)]
    pub(crate) fn set_shader_watch_dir(
        &mut self,
        dir: Option<PathBuf>,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        self.shader_watcher = None;
        self.shader_watcher = dir.and_then(|d| ShaderWatcher::from_dir(d, wake));
    }

    /// Process any `GLYPH_WALL_SHADER_DIR` changes signaled by the event-driven filesystem
    /// watcher, validate changed WGSL with `naga`, rebuild only the affected pipeline(s), and
    /// swap them in atomically.
    ///
    /// Returns `true` when a pipeline swap or error-notice transition requires a redraw. When
    /// `GLYPH_WALL_SHADER_DIR` is unset or no watched file has changed since the last check,
    /// returns `false` immediately without touching the filesystem or scheduling timers.
    pub fn poll_shaders(&mut self, device: &wgpu::Device) -> bool {
        let Some(watcher) = self.shader_watcher.as_mut() else {
            return false;
        };
        if !watcher.dirty.swap(false, Ordering::AcqRel) {
            return false;
        }

        let mut redrew = false;
        let dir = watcher.dir.clone();
        let mut to_reload: Vec<(usize, WatchedShaderKind, String)> = Vec::new();

        for (idx, entry) in watcher.files.iter_mut().enumerate() {
            let path = dir.join(entry.kind.file_name());
            match std::fs::read(&path) {
                Ok(bytes) => {
                    if entry.last_bytes.as_deref() == Some(bytes.as_slice()) {
                        continue;
                    }
                    entry.last_bytes = Some(bytes.clone());
                    match String::from_utf8(bytes) {
                        Ok(src) => to_reload.push((idx, entry.kind, src)),
                        Err(e) => {
                            let msg = format!("{}: {e}", entry.kind.file_name());
                            if entry.last_error.as_deref() != Some(msg.as_str()) {
                                log::error!("wall shader reload failed: {msg}");
                                entry.last_error = Some(msg.clone());
                            }
                            entry.notice = Some(compact_shader_error(entry.kind.file_name(), &msg));
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    entry.last_bytes = None;
                }
                Err(e) => {
                    entry.last_bytes = None;
                    let msg = format!("{}: {e}", entry.kind.file_name());
                    if entry.last_error.as_deref() != Some(msg.as_str()) {
                        log::error!("wall shader reload failed: {msg}");
                        entry.last_error = Some(msg.clone());
                    }
                    entry.notice = Some(compact_shader_error(entry.kind.file_name(), &msg));
                }
            }
        }

        for (idx, kind, src) in to_reload {
            let name = kind.file_name();
            let t0 = Instant::now();
            match self.try_reload_shader(device, kind, &src) {
                Ok(()) => {
                    log::info!(
                        "wall shader reloaded: {name} ({:.1} ms)",
                        t0.elapsed().as_secs_f64() * 1e3
                    );
                    if let Some(w) = self.shader_watcher.as_mut() {
                        w.files[idx].last_error = None;
                        w.files[idx].notice = None;
                    }
                    redrew = true;
                }
                Err(err) => {
                    if let Some(w) = self.shader_watcher.as_mut() {
                        if w.files[idx].last_error.as_deref() != Some(err.as_str()) {
                            log::error!("wall shader reload failed ({name}):\n{err}");
                            w.files[idx].last_error = Some(err.clone());
                        }
                        w.files[idx].notice = Some(compact_shader_error(name, &err));
                    }
                }
            }
        }

        if let Some(w) = self.shader_watcher.as_mut() {
            if w.refresh_notice() {
                redrew = true;
            }
        }
        redrew
    }

    fn try_reload_shader(
        &mut self,
        device: &wgpu::Device,
        kind: WatchedShaderKind,
        src: &str,
    ) -> Result<(), String> {
        let name = kind.file_name();
        validate_wall_wgsl(name, src, kind.entry_points())?;

        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(name),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(src)),
        });

        let cache_ref = self.pipeline_cache.as_ref().map(|(c, _)| c.as_ref());
        match kind {
            WatchedShaderKind::Paper => {
                let paper = build_paper_pipeline(
                    device,
                    &self.paper_pl,
                    &module,
                    self.color_format,
                    cache_ref,
                );
                if let Some(err) = pollster::block_on(scope.pop()) {
                    return Err(format!("{name}: wgpu validation error: {err}"));
                }
                self.paper_pipeline = paper;
            }
            WatchedShaderKind::Shapes => {
                let pipes = build_shape_pipelines(
                    device,
                    &self.shape_pl,
                    &module,
                    self.color_format,
                    cache_ref,
                );
                if let Some(err) = pollster::block_on(scope.pop()) {
                    return Err(format!("{name}: wgpu validation error: {err}"));
                }
                self.pending_shapes = None;
                self.shape_pipelines = Some(pipes);
            }
            WatchedShaderKind::Cells => {
                let pipes = build_cell_pipelines(
                    device,
                    &self.cell_pl,
                    &self.label_pl,
                    &module,
                    self.color_format,
                    cache_ref,
                );
                if let Some(err) = pollster::block_on(scope.pop()) {
                    return Err(format!("{name}: wgpu validation error: {err}"));
                }
                self.pending_cells = None;
                self.cell_pipelines = Some(pipes);
            }
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::time::Duration;

    struct TmpShaderDir(PathBuf);

    impl TmpShaderDir {
        fn new(tag: &str) -> Self {
            let path = PathBuf::from(format!(
                "/tmp/glyph3d-shader-watch-{tag}-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp shader watch dir");
            Self(path)
        }
    }

    impl Drop for TmpShaderDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn shader_watcher_emits_zero_idle_wakeups_and_wakes_only_on_shader_edits() {
        let dir = TmpShaderDir::new("zero-idle");
        let cells = dir.0.join("wall_cells.wgsl");
        let shapes = dir.0.join("wall_shapes.wgsl");
        let sibling = dir.0.join("wall_ui_composite.wgsl");
        fs::write(&cells, b"// cells v1\n").unwrap();

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let (tx, rx) = mpsc::channel::<()>();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
            let _ = tx.send(());
        });

        let watcher = ShaderWatcher::from_dir(dir.0.clone(), Some(wake))
            .expect("shader watcher should start on unix");
        assert!(!watcher.dirty.load(Ordering::Acquire));

        // Sibling churn + identical-content atomic replace + >2x old 150ms interval must produce zero wakeups.
        // Atomic rename avoids a transient 0-byte `O_TRUNC` window on macOS `kqueue`.
        fs::write(&sibling, b"// unrelated shader\n").unwrap();
        fs::remove_file(&sibling).unwrap();
        let identical = dir.0.join(".wall_cells.wgsl.same");
        fs::write(&identical, b"// cells v1\n").unwrap();
        fs::rename(&identical, &cells).unwrap();
        assert!(
            matches!(
                rx.recv_timeout(Duration::from_millis(350)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "idle watcher and sibling churn must emit zero wakeups"
        );
        assert_eq!(wakes.load(Ordering::SeqCst), 0);
        assert!(!watcher.dirty.load(Ordering::Acquire));

        // 1. In-place edit wakes immediately and sets dirty (`>= 1`: macOS kqueue can fire on both O_TRUNC and write).
        fs::write(&cells, b"// cells v2\n").unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("in-place shader edit must wake event loop");
        while rx.try_recv().is_ok() {}
        let wakes_after_edit = wakes.load(Ordering::SeqCst);
        assert!(wakes_after_edit >= 1);
        assert!(watcher.dirty.swap(false, Ordering::AcqRel));

        // 2. Late atomic-rename creation of another watched shader wakes immediately.
        let staged = dir.0.join(".wall_shapes.wgsl.tmp");
        fs::write(&staged, b"// shapes v1\n").unwrap();
        fs::rename(&staged, &shapes).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("atomic-rename shader save must wake event loop");
        assert!(wakes.load(Ordering::SeqCst) > wakes_after_edit);
        assert!(watcher.dirty.swap(false, Ordering::AcqRel));

        // 3. Dropping the watcher joins cleanly, drops the wake callback, and stops all wakes.
        drop(watcher);
        while rx.try_recv().is_ok() {}
        assert_eq!(
            rx.try_recv(),
            Err(mpsc::TryRecvError::Disconnected),
            "dropped watcher must join and drop its wake sender"
        );
        let wakes_after_drop = wakes.load(Ordering::SeqCst);
        fs::write(&cells, b"// cells v3\n").unwrap();
        assert_eq!(wakes.load(Ordering::SeqCst), wakes_after_drop);
    }
}
