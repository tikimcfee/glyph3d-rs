//! `GLYPH_WALL_SHADER_DIR` hot reload: polling the wall shaders on disk, validating
//! an edit with naga and swapping its pipelines.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use super::pipelines::{build_cell_pipelines, build_paper_pipeline, build_shape_pipelines};
use super::WallRenderer;

pub(super) const SHADER_POLL_INTERVAL: Duration = Duration::from_millis(150);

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
    last_stamp: Option<(SystemTime, u64)>,
    last_error: Option<String>,
    notice: Option<String>,
}

pub(super) struct ShaderWatcher {
    dir: PathBuf,
    poll_interval: Duration,
    next_poll: Instant,
    files: [WatchedShader; 3],
    active_notice: Option<String>,
}

impl ShaderWatcher {
    fn from_dir(dir: PathBuf, now: Instant) -> Self {
        let make = |kind: WatchedShaderKind| {
            let stamp = file_stamp(&dir.join(kind.file_name()));
            WatchedShader {
                kind,
                last_stamp: stamp,
                last_error: None,
                notice: None,
            }
        };
        Self {
            files: [
                make(WatchedShaderKind::Paper),
                make(WatchedShaderKind::Shapes),
                make(WatchedShaderKind::Cells),
            ],
            dir,
            poll_interval: SHADER_POLL_INTERVAL,
            next_poll: now + SHADER_POLL_INTERVAL,
            active_notice: None,
        }
    }

    pub(super) fn from_env(now: Instant) -> Option<Self> {
        let dir = std::env::var_os("GLYPH_WALL_SHADER_DIR")?;
        if dir.is_empty() {
            return None;
        }
        Some(Self::from_dir(PathBuf::from(dir), now))
    }

    fn refresh_notice(&mut self) -> bool {
        let next = self.files.iter().find_map(|f| f.notice.clone());
        let changed = next != self.active_notice;
        self.active_notice = next;
        changed
    }
}

fn file_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?;
    Some((mtime, meta.len()))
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
    pub(crate) fn set_shader_watch_dir(&mut self, dir: Option<PathBuf>) {
        self.shader_watcher = dir.map(|d| {
            let mut w = ShaderWatcher::from_dir(d, Instant::now());
            w.next_poll = Instant::now();
            w
        });
    }

    /// Poll `GLYPH_WALL_SHADER_DIR` for modified wall WGSL files, validate changed source with
    /// `naga`, rebuild only the affected pipeline(s), and swap them in atomically.
    ///
    /// Returns `(needs_redraw, next_poll_deadline)`. When `GLYPH_WALL_SHADER_DIR` is unset,
    /// returns `(false, None)` immediately without touching the filesystem or scheduling timers.
    pub fn poll_shaders(&mut self, device: &wgpu::Device, now: Instant) -> (bool, Option<Instant>) {
        let Some(watcher) = self.shader_watcher.as_mut() else {
            return (false, None);
        };
        if now < watcher.next_poll {
            return (false, Some(watcher.next_poll));
        }
        watcher.next_poll = now + watcher.poll_interval;
        let next_deadline = Some(watcher.next_poll);

        let mut dirty = false;
        let dir = watcher.dir.clone();
        let mut to_reload: Vec<(usize, WatchedShaderKind, String)> = Vec::new();

        for (idx, entry) in watcher.files.iter_mut().enumerate() {
            let path = dir.join(entry.kind.file_name());
            let stamp = file_stamp(&path);
            if stamp.is_none() || stamp == entry.last_stamp {
                continue;
            }
            entry.last_stamp = stamp;
            match std::fs::read_to_string(&path) {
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
                    dirty = true;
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
                dirty = true;
            }
        }
        (dirty, next_deadline)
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
