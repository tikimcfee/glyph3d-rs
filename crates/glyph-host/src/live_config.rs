//! Live-patchable Stage configuration (`StageLiveConfig` / `StageConfigPatch`), atomic safe
//! persistence (`save_live_config`), and event-driven `PathWatcher` file watchers for
//! `--stage-shader-dir` and `--stage-config`.

use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use glyph_port::StageShaderKind;
use glyph_ui::{Color, ThemePatch, ThemeTokens};
use glyph_wm::{WmConfig, WmConfigPatch};
use serde::{Deserialize, Deserializer, Serialize};
use term_session::fs_watch::PathWatcher;

use crate::anim::{AnimConfig, AnimConfigPatch};
use crate::dock::{DockConfig, DockConfigPatch};
use crate::keybinds::{KeybindConfig, KeybindConfigPatch};

/// Default Stage clear color (sRGB RGBA, matching the compositor's slate canvas).
pub const DEFAULT_CLEAR_COLOR: [f32; 4] = [0.05, 0.06, 0.09, 1.0];
/// Default 3D Perspective landing yaw in degrees (`+16°`: eye to the right, looking left).
pub const DEFAULT_PERSPECTIVE_YAW_DEG: f32 = 16.0;
/// Default 3D Perspective landing pitch in degrees (`-19.5°`: eye above, looking down).
pub const DEFAULT_PERSPECTIVE_PITCH_DEG: f32 = -19.5;
/// Default number of workspace rows framed on 3D Perspective landing (~3–4 rows × ~2–3 columns).
pub const DEFAULT_PERSPECTIVE_ROWS: f32 = 3.2;
/// Default 2D Overview zoom (`Mod+O`).
pub const DEFAULT_OVERVIEW_ZOOM: f32 = 0.55;
/// Default minimum zoom floor for Fit-All / Fit-Most Overview (`Mod+G`).
pub const DEFAULT_FIT_ALL_MIN_ZOOM: f32 = 0.18;

/// Upper bound on live config or shader files read from disk (1 MiB, matching `PathWatcher`).
pub const MAX_WATCHED_FILE_BYTES: u64 = 1024 * 1024;
/// Upper bound on theme dimensional tokens (`bar_height`, `titlebar_height`, radii, spacing, border).
pub const MAX_THEME_DIM_PX: f32 = 1e4;
/// Upper bound on theme font size (`font_px`).
pub const MAX_THEME_FONT_PX: f32 = 1e3;

static CONFIG_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn deserialize_rgba<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[f32; 4], D::Error> {
    Color::deserialize(deserializer).map(|c| c.0)
}

fn deserialize_opt_rgba<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<[f32; 4]>, D::Error> {
    Option::<Color>::deserialize(deserializer).map(|opt| opt.map(|c| c.0))
}

/// Live-patchable compositor presentation and camera framing settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ComposeConfig {
    /// Background clear color as `[r, g, b, a]` in `0.0..=1.0` (accepts `#rrggbb`/`#rrggbbaa`
    /// hex strings or 4-float arrays on deserialize).
    #[serde(deserialize_with = "deserialize_rgba")]
    pub clear_color: [f32; 4],
    /// Whether the perspective-mode 3D floor grid is drawn.
    pub floor_grid: bool,
    /// Default 3D Perspective landing yaw in degrees (`[-75.0, 75.0]`; positive = eye right, looking left).
    pub perspective_yaw_deg: f32,
    /// Default 3D Perspective landing pitch in degrees (`[-75.0, 75.0]`; negative = eye above, looking down).
    pub perspective_pitch_deg: f32,
    /// Target workspace rows framed by default when jumping to 3D Perspective (`[1.0, 8.0]`).
    pub perspective_rows: f32,
    /// Zoom factor for local 2D Overview (`Mod+O`, `[0.15, 1.0]`).
    pub overview_zoom: f32,
    /// Minimum readability zoom floor for Fit-All / Fit-Most Overview (`Mod+G`, `[0.08, 0.8]`).
    pub fit_all_min_zoom: f32,
}

impl Default for ComposeConfig {
    fn default() -> Self {
        Self {
            clear_color: DEFAULT_CLEAR_COLOR,
            floor_grid: true,
            perspective_yaw_deg: DEFAULT_PERSPECTIVE_YAW_DEG,
            perspective_pitch_deg: DEFAULT_PERSPECTIVE_PITCH_DEG,
            perspective_rows: DEFAULT_PERSPECTIVE_ROWS,
            overview_zoom: DEFAULT_OVERVIEW_ZOOM,
            fit_all_min_zoom: DEFAULT_FIT_ALL_MIN_ZOOM,
        }
    }
}

impl ComposeConfig {
    /// Reject non-finite color channels, out-of-range colors, or invalid camera framing bounds.
    pub fn validate(&self) -> Result<(), String> {
        for (idx, ch) in self.clear_color.iter().copied().enumerate() {
            if !ch.is_finite() || !(0.0..=1.0).contains(&ch) {
                return Err(format!(
                    "compose.clear_color[{idx}] must be finite and in [0.0, 1.0] (got {ch})"
                ));
            }
        }
        if !self.perspective_yaw_deg.is_finite()
            || !(-75.0..=75.0).contains(&self.perspective_yaw_deg)
        {
            return Err(format!(
                "compose.perspective_yaw_deg must be finite and in [-75.0, 75.0] (got {})",
                self.perspective_yaw_deg
            ));
        }
        if !self.perspective_pitch_deg.is_finite()
            || !(-75.0..=75.0).contains(&self.perspective_pitch_deg)
        {
            return Err(format!(
                "compose.perspective_pitch_deg must be finite and in [-75.0, 75.0] (got {})",
                self.perspective_pitch_deg
            ));
        }
        if !self.perspective_rows.is_finite() || !(1.0..=8.0).contains(&self.perspective_rows) {
            return Err(format!(
                "compose.perspective_rows must be finite and in [1.0, 8.0] (got {})",
                self.perspective_rows
            ));
        }
        if !self.overview_zoom.is_finite() || !(0.15..=1.0).contains(&self.overview_zoom) {
            return Err(format!(
                "compose.overview_zoom must be finite and in [0.15, 1.0] (got {})",
                self.overview_zoom
            ));
        }
        if !self.fit_all_min_zoom.is_finite() || !(0.08..=0.8).contains(&self.fit_all_min_zoom) {
            return Err(format!(
                "compose.fit_all_min_zoom must be finite and in [0.08, 0.8] (got {})",
                self.fit_all_min_zoom
            ));
        }
        Ok(())
    }
}

/// Partial JSON patch for [`ComposeConfig`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ComposeConfigPatch {
    #[serde(default, deserialize_with = "deserialize_opt_rgba")]
    pub clear_color: Option<[f32; 4]>,
    pub floor_grid: Option<bool>,
    pub perspective_yaw_deg: Option<f32>,
    pub perspective_pitch_deg: Option<f32>,
    pub perspective_rows: Option<f32>,
    pub overview_zoom: Option<f32>,
    pub fit_all_min_zoom: Option<f32>,
}

impl ComposeConfigPatch {
    /// Merge present fields onto `base` and validate the resulting [`ComposeConfig`].
    pub fn apply_to(&self, base: &ComposeConfig) -> Result<ComposeConfig, String> {
        let mut next = base.clone();
        if let Some(color) = self.clear_color {
            next.clear_color = color;
        }
        if let Some(floor_grid) = self.floor_grid {
            next.floor_grid = floor_grid;
        }
        if let Some(yaw) = self.perspective_yaw_deg {
            next.perspective_yaw_deg = yaw;
        }
        if let Some(pitch) = self.perspective_pitch_deg {
            next.perspective_pitch_deg = pitch;
        }
        if let Some(rows) = self.perspective_rows {
            next.perspective_rows = rows;
        }
        if let Some(zoom) = self.overview_zoom {
            next.overview_zoom = zoom;
        }
        if let Some(min_zoom) = self.fit_all_min_zoom {
            next.fit_all_min_zoom = min_zoom;
        }
        next.validate()?;
        Ok(next)
    }
}

/// Resolve a named theme preset (`"dark"`, `"high_contrast"`, `"warm"`).
pub fn resolve_theme_preset(name: &str) -> Result<(&'static str, ThemeTokens), String> {
    match name.trim().to_ascii_lowercase().as_str() {
        "dark" => Ok(("dark", ThemeTokens::dark())),
        "high_contrast" => Ok(("high_contrast", ThemeTokens::high_contrast())),
        "warm" => Ok(("warm", ThemeTokens::warm())),
        other => Err(format!(
            "unknown theme_preset '{other}' (expected 'dark', 'high_contrast', or 'warm')"
        )),
    }
}

/// Validate all color channels and dimensional tokens in [`ThemeTokens`].
pub fn validate_theme_tokens(theme: &ThemeTokens) -> Result<(), String> {
    let colors = [
        ("bg_bar", theme.bg_bar),
        ("bg_panel", theme.bg_panel),
        ("bg_raised", theme.bg_raised),
        ("bg_selected", theme.bg_selected),
        ("bg_scrim", theme.bg_scrim),
        ("border_subtle", theme.border_subtle),
        ("border_focused", theme.border_focused),
        ("border_urgent", theme.border_urgent),
        ("text_primary", theme.text_primary),
        ("text_muted", theme.text_muted),
        ("accent", theme.accent),
    ];
    for (name, color) in colors {
        for (idx, ch) in color.0.iter().copied().enumerate() {
            if !ch.is_finite() || !(0.0..=1.0).contains(&ch) {
                return Err(format!(
                    "theme.{name}[{idx}] must be finite and in [0.0, 1.0] (got {ch})"
                ));
            }
        }
    }
    for (name, v) in [
        ("bar_height", theme.bar_height),
        ("titlebar_height", theme.titlebar_height),
    ] {
        if !v.is_finite() || v <= 0.0 || v > MAX_THEME_DIM_PX {
            return Err(format!(
                "theme.{name} must be finite and in (0, {MAX_THEME_DIM_PX}] (got {v})"
            ));
        }
    }
    if !theme.font_px.is_finite() || theme.font_px <= 0.0 || theme.font_px > MAX_THEME_FONT_PX {
        return Err(format!(
            "theme.font_px must be finite and in (0, {MAX_THEME_FONT_PX}] (got {})",
            theme.font_px
        ));
    }
    for (name, v) in [
        ("radius_sm", theme.radius_sm),
        ("radius_md", theme.radius_md),
        ("spacing", theme.spacing),
        ("border_width", theme.border_width),
    ] {
        if !v.is_finite() || v < 0.0 || v > MAX_THEME_DIM_PX {
            return Err(format!(
                "theme.{name} must be finite and in [0, {MAX_THEME_DIM_PX}] (got {v})"
            ));
        }
    }
    Ok(())
}

/// Complete authoritative live-patchable Stage configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StageLiveConfig {
    pub theme_preset: Option<String>,
    pub theme: ThemeTokens,
    pub wm: WmConfig,
    pub anim: AnimConfig,
    pub compose: ComposeConfig,
    pub dock: DockConfig,
    pub keybinds: KeybindConfig,
}

impl Default for StageLiveConfig {
    fn default() -> Self {
        Self {
            theme_preset: Some("dark".to_owned()),
            theme: ThemeTokens::dark(),
            wm: WmConfig::default(),
            anim: AnimConfig::default(),
            compose: ComposeConfig::default(),
            dock: DockConfig::default(),
            keybinds: KeybindConfig::default(),
        }
    }
}

impl StageLiveConfig {
    /// Validate every subsystem (`theme_preset`, `theme`, `wm`, `anim`, `compose`, `dock`, `keybinds`).
    pub fn validate(&self) -> Result<(), String> {
        if let Some(ref preset) = self.theme_preset {
            let _ = resolve_theme_preset(preset)?;
        }
        validate_theme_tokens(&self.theme)?;
        self.wm.validate()?;
        self.anim.validate()?;
        self.compose.validate()?;
        self.dock.validate()?;
        self.keybinds.validate()?;
        Ok(())
    }

    /// Parse a full or partial JSON config document layered over defaults, rejecting unknown
    /// fields and validating the resulting [`StageLiveConfig`].
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let patch = StageConfigPatch::from_json_str(raw)?;
        patch.apply_to(&Self::default())
    }
}

/// Partial JSON patch for [`StageLiveConfig`] (`ControlCommand::PatchConfig` and `--stage-config`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StageConfigPatch {
    pub theme_preset: Option<String>,
    pub theme: Option<ThemePatch>,
    pub wm: Option<WmConfigPatch>,
    pub anim: Option<AnimConfigPatch>,
    pub compose: Option<ComposeConfigPatch>,
    pub dock: Option<DockConfigPatch>,
    pub keybinds: Option<KeybindConfigPatch>,
}

impl StageConfigPatch {
    /// Deserialize a [`StageConfigPatch`] from a `serde_json::Value`, rejecting unknown keys.
    pub fn from_json_value(val: serde_json::Value) -> Result<Self, String> {
        serde_json::from_value(val).map_err(|e| format!("invalid stage config patch: {e}"))
    }

    /// Deserialize a [`StageConfigPatch`] from a JSON string, rejecting unknown keys.
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        serde_json::from_str(raw).map_err(|e| format!("invalid stage config patch JSON: {e}"))
    }

    /// Atomically apply this patch onto `base` and validate the full resulting config.
    ///
    /// When `theme_preset` is set, `theme` resets to that preset before applying any `theme`
    /// token overrides from this patch.
    pub fn apply_to(&self, base: &StageLiveConfig) -> Result<StageLiveConfig, String> {
        let mut next = base.clone();
        if let Some(ref preset) = self.theme_preset {
            let (canon, tokens) = resolve_theme_preset(preset)?;
            next.theme_preset = Some(canon.to_owned());
            next.theme = tokens;
        }
        if let Some(ref theme_patch) = self.theme {
            next.theme = next.theme.apply_patch(theme_patch);
        }
        if let Some(ref wm_patch) = self.wm {
            next.wm = wm_patch.apply_to(&next.wm)?;
        }
        if let Some(ref anim_patch) = self.anim {
            next.anim = anim_patch.apply_to(&next.anim)?;
        }
        if let Some(ref compose_patch) = self.compose {
            next.compose = compose_patch.apply_to(&next.compose)?;
        }
        if let Some(ref dock_patch) = self.dock {
            next.dock = dock_patch.apply_to(&next.dock)?;
        }
        if let Some(ref keybinds_patch) = self.keybinds {
            next.keybinds = keybinds_patch.apply_to(&next.keybinds)?;
        }
        next.validate()?;
        Ok(next)
    }
}

/// Read a bounded regular file from disk using `O_NONBLOCK` + `fstat` (`file.metadata()`) on
/// Unix so FIFOs, sockets, device nodes, directories, and files exceeding
/// [`MAX_WATCHED_FILE_BYTES`] are rejected immediately without blocking or path TOCTOU races.
pub(crate) fn read_bounded_regular_file(path: &Path) -> io::Result<Vec<u8>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    if meta.len() > MAX_WATCHED_FILE_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "{} exceeds maximum size of {} bytes",
                path.display(),
                MAX_WATCHED_FILE_BYTES
            ),
        ));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    let mut limited = file.take(MAX_WATCHED_FILE_BYTES + 1);
    limited.read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_WATCHED_FILE_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "{} exceeded maximum size of {} bytes during read",
                path.display(),
                MAX_WATCHED_FILE_BYTES
            ),
        ));
    }
    Ok(buf)
}

/// Load and validate a live config file from `path` (accepts full or partial JSON config).
pub fn load_live_config(path: &Path) -> Result<StageLiveConfig, String> {
    let bytes = read_bounded_regular_file(path)
        .map_err(|e| format!("failed reading stage config {}: {e}", path.display()))?;
    let raw = String::from_utf8(bytes)
        .map_err(|e| format!("stage config {} is not valid UTF-8: {e}", path.display()))?;
    StageLiveConfig::from_json_str(&raw)
}

/// Validate that `parent` (and every existing ancestor component) is a private `euid`-owned
/// directory (not group- or world-writable), creating missing subdirectories with `0o700` on
/// Unix via [`local_sock::ensure_private_dir`].
pub(crate) fn ensure_trusted_parent_dir(parent: &Path, label: &str) -> Result<(), String> {
    local_sock::ensure_private_dir(parent, label)
}

pub(crate) fn reject_symlink_leaf(path: &Path, label: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing to write {label} through symlink {}",
                    path.display()
                ));
            }
            if !meta.is_file() {
                return Err(format!(
                    "refusing to overwrite non-regular {label} path {}",
                    path.display()
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!(
            "failed inspecting {label} target {}: {e}",
            path.display()
        )),
    }
}

fn format_live_config_bytes(cfg: &StageLiveConfig) -> Result<Vec<u8>, String> {
    let mut payload = serde_json::to_string_pretty(cfg)
        .map_err(|e| format!("failed serializing stage config: {e}"))?;
    payload.push('\n');
    Ok(payload.into_bytes())
}

/// Atomically persist `cfg` to `path` via a unique sibling `.tmp.<pid>.<seq>` file created with
/// `0o600` + `O_NOFOLLOW`, `sync_all()`, and `rename()`.
///
/// Validates `cfg` first and refuses symlinked leaf files or untrusted symlinked parent directories.
pub fn save_live_config(path: &Path, cfg: &StageLiveConfig) -> Result<(), String> {
    cfg.validate()?;

    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("invalid stage config path {}", path.display()))?;

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_trusted_parent_dir(parent, "stage config")?;
    }
    reject_symlink_leaf(path, "stage config")?;

    let payload = format_live_config_bytes(cfg)?;

    let seq = CONFIG_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_file_name(format!("{base_name}.tmp.{}.{seq}", std::process::id()));

    let write_res: io::Result<()> = (|| {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(&payload)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed writing temporary stage config {}: {err}",
            tmp_path.display()
        ));
    }

    if let Err(err) = reject_symlink_leaf(path, "stage config") {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed committing stage config {} -> {}: {err}",
            tmp_path.display(),
            path.display()
        ));
    }

    #[cfg(unix)]
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        use std::os::unix::fs::OpenOptionsExt;
        let mut dir_opts = OpenOptions::new();
        dir_opts.read(true).custom_flags(libc::O_NOFOLLOW);
        if let Ok(dir) = dir_opts.open(parent) {
            let _ = dir.sync_all();
        }
    }

    Ok(())
}

// ── Event-driven zero-timer file watchers ────────────────────────────────────

/// Change event emitted by [`ShaderDirWatcher`] for one watched Stage WGSL file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShaderFileChange {
    /// Watched override file was created or modified with new UTF-8 WGSL text.
    Updated(String),
    /// Previously present override file was deleted (caller should reset to built-in WGSL).
    Removed,
}

/// Event-driven watcher over `--stage-shader-dir` for `stage_shapes.wgsl`, `stage_quad.wgsl`,
/// and `stage_cells.wgsl`.
///
/// Backed by [`PathWatcher`] (`inotify` / `kqueue` + self-pipe): ignores unrelated sibling files
/// and byte-identical saves, setting an atomic dirty flag and firing `wake()` only when one of
/// the 3 watched WGSL files actually changed bytes.
pub struct ShaderDirWatcher {
    dir: PathBuf,
    dirty: Arc<AtomicBool>,
    _watch: PathWatcher,
    last_bytes: [Option<Vec<u8>>; 3],
}

impl ShaderDirWatcher {
    /// Start watching `dir` for edits to the 3 Stage WGSL shaders.
    ///
    /// Captures the initial baseline snapshot atomically after arming OS watches so edits made
    /// immediately after `start` are never missed.
    pub fn start(dir: PathBuf, wake: Arc<dyn Fn() + Send + Sync>) -> Option<Self> {
        let paths: Vec<PathBuf> = StageShaderKind::ALL
            .iter()
            .map(|kind| dir.join(kind.file_name()))
            .collect();
        let dirty = Arc::new(AtomicBool::new(false));
        let dirty_cb = Arc::clone(&dirty);
        let on_change: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            dirty_cb.store(true, Ordering::Release);
            wake();
        });
        let (watch, snap) =
            PathWatcher::start_with_snapshot("stage-shader-watch", paths, on_change)?;
        let mut snap_iter = snap.into_iter();
        let last_bytes = [
            snap_iter.next().flatten(),
            snap_iter.next().flatten(),
            snap_iter.next().flatten(),
        ];
        Some(Self {
            dir,
            dirty,
            _watch: watch,
            last_bytes,
        })
    }

    /// Directory being watched.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether the watcher thread has signaled a pending change.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    /// Return any watched WGSL shaders that were already present when [`Self::start`] armed
    /// watches (useful for initial startup override loading).
    #[must_use]
    pub fn initial_shaders(&self) -> Vec<(StageShaderKind, String)> {
        let mut out = Vec::new();
        for (idx, kind) in StageShaderKind::ALL.into_iter().enumerate() {
            if let Some(ref bytes) = self.last_bytes[idx] {
                if let Ok(src) = String::from_utf8(bytes.clone()) {
                    out.push((kind, src));
                }
            }
        }
        out
    }

    /// Drain pending changes on the main thread and return every watched shader whose bytes
    /// actually changed or whose override file was removed since the previous baseline/read.
    pub fn take_changed(&mut self) -> Vec<(StageShaderKind, ShaderFileChange)> {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return Vec::new();
        }
        let mut changed = Vec::new();
        for (idx, kind) in StageShaderKind::ALL.into_iter().enumerate() {
            let path = self.dir.join(kind.file_name());
            match read_bounded_regular_file(&path) {
                Ok(bytes) => {
                    if self.last_bytes[idx].as_deref() == Some(bytes.as_slice()) {
                        continue;
                    }
                    self.last_bytes[idx] = Some(bytes.clone());
                    match String::from_utf8(bytes) {
                        Ok(src) => changed.push((kind, ShaderFileChange::Updated(src))),
                        Err(err) => {
                            log::warn!(
                                "stage shader watcher ignoring non-UTF-8 {}: {err}",
                                path.display()
                            );
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    if self.last_bytes[idx].take().is_some() {
                        changed.push((kind, ShaderFileChange::Removed));
                    }
                }
                Err(e) => {
                    log::warn!("stage shader watcher read failed ({}): {e}", path.display());
                }
            }
        }
        changed
    }
}

/// Event-driven watcher over `--stage-config` JSON file.
///
/// Backed by [`PathWatcher`]: handles in-place saves, editor atomic renames, late file/dir
/// creation, and byte-level deduplication so no-op saves and sibling churn emit zero wakes.
pub struct ConfigFileWatcher {
    path: PathBuf,
    dirty: Arc<AtomicBool>,
    _watch: PathWatcher,
    last_bytes: Option<Vec<u8>>,
}

impl ConfigFileWatcher {
    /// Start watching `path` for configuration changes.
    pub fn start(path: PathBuf, wake: Arc<dyn Fn() + Send + Sync>) -> Option<Self> {
        let dirty = Arc::new(AtomicBool::new(false));
        let dirty_cb = Arc::clone(&dirty);
        let on_change: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            dirty_cb.store(true, Ordering::Release);
            wake();
        });
        let (watch, snap) =
            PathWatcher::start_with_snapshot("stage-config-watch", vec![path.clone()], on_change)?;
        let last_bytes = snap.into_iter().next().flatten();
        Some(Self {
            path,
            dirty,
            _watch: watch,
            last_bytes,
        })
    }

    /// Watched config file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the watcher thread has signaled a pending change.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    /// Initial UTF-8 contents captured at watcher startup, if the file already existed.
    #[must_use]
    pub fn initial_contents(&self) -> Option<String> {
        self.last_bytes
            .as_ref()
            .and_then(|b| String::from_utf8(b.clone()).ok())
    }

    /// Update the baseline bytes after this process persists `self.path` itself (via
    /// [`save_live_config`]) so the self-triggered filesystem notification does not double-apply.
    pub fn record_written(&mut self, bytes: &[u8]) {
        self.last_bytes = Some(bytes.to_vec());
    }

    /// Update the baseline bytes to match what [`save_live_config`] writes for `cfg`.
    pub fn record_written_config(&mut self, cfg: &StageLiveConfig) {
        if let Ok(bytes) = format_live_config_bytes(cfg) {
            self.last_bytes = Some(bytes);
        }
    }

    /// Drain pending changes on the main thread and return the updated JSON text if the watched
    /// file's bytes actually changed.
    pub fn take_changed(&mut self) -> Option<String> {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return None;
        }
        match read_bounded_regular_file(&self.path) {
            Ok(bytes) => {
                if self.last_bytes.as_deref() == Some(bytes.as_slice()) {
                    return None;
                }
                self.last_bytes = Some(bytes.clone());
                match String::from_utf8(bytes) {
                    Ok(text) => Some(text),
                    Err(err) => {
                        log::warn!(
                            "stage config watcher ignoring non-UTF-8 {}: {err}",
                            self.path.display()
                        );
                        None
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.last_bytes = None;
                None
            }
            Err(e) => {
                log::warn!(
                    "stage config watcher read failed ({}): {e}",
                    self.path.display()
                );
                None
            }
        }
    }
}

/// Combined handle owning optional [`ShaderDirWatcher`] and [`ConfigFileWatcher`] instances.
#[derive(Default)]
pub struct StageWatchers {
    pub shaders: Option<ShaderDirWatcher>,
    pub config: Option<ConfigFileWatcher>,
}

impl StageWatchers {
    /// Start any requested event-driven watchers sharing a single main-loop `wake` callback.
    #[must_use]
    pub fn start(
        shader_dir: Option<PathBuf>,
        config_path: Option<PathBuf>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let shaders = shader_dir.and_then(|dir| ShaderDirWatcher::start(dir, Arc::clone(&wake)));
        let config = config_path.and_then(|path| ConfigFileWatcher::start(path, wake));
        Self { shaders, config }
    }

    /// Whether either watcher has signaled a pending change.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.shaders
            .as_ref()
            .is_some_and(ShaderDirWatcher::is_dirty)
            || self
                .config
                .as_ref()
                .is_some_and(ConfigFileWatcher::is_dirty)
    }

    /// Drain changed shaders from the shader directory watcher, if active.
    pub fn take_changed_shaders(&mut self) -> Vec<(StageShaderKind, ShaderFileChange)> {
        self.shaders
            .as_mut()
            .map_or_else(Vec::new, ShaderDirWatcher::take_changed)
    }

    /// Drain changed config text from the config file watcher, if active.
    pub fn take_changed_config(&mut self) -> Option<String> {
        self.config
            .as_mut()
            .and_then(ConfigFileWatcher::take_changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(tag: &str) -> Self {
            let seq = CONFIG_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "glyph-stage-livecfg-{tag}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create scratch dir");
            Self(dir)
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn live_config_validation_rejects_invalid_values_and_unknown_fields() {
        let base = StageLiveConfig::default();
        assert!(base.validate().is_ok());

        // Non-finite and negative WM/anim/theme/compose values must be rejected.
        let mut bad_gap = base.clone();
        bad_gap.wm.gap = -1.0;
        assert!(bad_gap.validate().is_err());

        let mut bad_pad = base.clone();
        bad_pad.wm.pad = f32::NAN;
        assert!(bad_pad.validate().is_err());

        let mut bad_bar = base.clone();
        bad_bar.theme.bar_height = 0.0;
        assert!(bad_bar.validate().is_err());

        let mut bad_title = base.clone();
        bad_title.theme.titlebar_height = -4.0;
        assert!(bad_title.validate().is_err());

        let mut bad_radius = base.clone();
        bad_radius.theme.radius_md = -0.5;
        assert!(bad_radius.validate().is_err());

        let mut bad_spacing = base.clone();
        bad_spacing.theme.spacing = -1.0;
        assert!(bad_spacing.validate().is_err());

        let mut bad_font = base.clone();
        bad_font.theme.font_px = 0.0;
        assert!(bad_font.validate().is_err());

        let mut huge_bar = base.clone();
        huge_bar.theme.bar_height = MAX_THEME_DIM_PX + 1.0;
        assert!(huge_bar.validate().is_err());

        let mut huge_font = base.clone();
        huge_font.theme.font_px = MAX_THEME_FONT_PX + 1.0;
        assert!(huge_font.validate().is_err());

        let mut huge_gap = base.clone();
        huge_gap.wm.gap = 3.0e38;
        assert!(huge_gap.validate().is_err());

        let mut bad_theme_color = base.clone();
        bad_theme_color.theme.accent = Color::rgba(1.5, 0.0, 0.0, 1.0);
        assert!(bad_theme_color.validate().is_err());

        let mut bad_pose_rate = base.clone();
        bad_pose_rate.anim.pose_ease_rate = 0.0;
        assert!(bad_pose_rate.validate().is_err());

        let mut bad_clear_nan = base.clone();
        bad_clear_nan.compose.clear_color = [f32::NAN, 0.0, 0.0, 1.0];
        assert!(bad_clear_nan.validate().is_err());

        let mut bad_clear_inf = base.clone();
        bad_clear_inf.compose.clear_color = [0.0, f32::INFINITY, 0.0, 1.0];
        assert!(bad_clear_inf.validate().is_err());

        let mut bad_clear_range = base.clone();
        bad_clear_range.compose.clear_color = [0.0, 0.0, 1.2, 1.0];
        assert!(bad_clear_range.validate().is_err());

        let mut bad_preset = base.clone();
        bad_preset.theme_preset = Some("neon_vapor".to_owned());
        assert!(bad_preset.validate().is_err());

        // Patch JSON rejects unknown top-level and nested keys (`deny_unknown_fields`).
        assert!(StageConfigPatch::from_json_str(r#"{"bogus": 1}"#).is_err());
        assert!(StageConfigPatch::from_json_str(r#"{"wm": {"bogus": 1}}"#).is_err());
        assert!(StageConfigPatch::from_json_str(r#"{"anim": {"bogus": 1}}"#).is_err());
        assert!(StageConfigPatch::from_json_str(r#"{"theme": {"bogus": 1}}"#).is_err());
        assert!(StageConfigPatch::from_json_str(r#"{"compose": {"bogus": 1}}"#).is_err());
        assert!(StageConfigPatch::from_json_str(r#"{"dock": {"bogus": 1}}"#).is_err());

        // Patch JSON rejecting invalid preset and invalid numeric values on apply.
        let invalid_preset = StageConfigPatch::from_json_str(r#"{"theme_preset": "nope"}"#)
            .expect("parses as patch");
        assert!(invalid_preset.apply_to(&base).is_err());

        let invalid_bar = StageConfigPatch::from_json_str(r#"{"theme": {"bar_height": 0.0}}"#)
            .expect("parses as patch");
        assert!(invalid_bar.apply_to(&base).is_err());

        let invalid_wm =
            StageConfigPatch::from_json_str(r#"{"wm": {"gap": -5.0}}"#).expect("parses as patch");
        assert!(invalid_wm.apply_to(&base).is_err());

        let invalid_anim = StageConfigPatch::from_json_str(r#"{"anim": {"pose_ease_rate": 0.0}}"#)
            .expect("parses as patch");
        assert!(invalid_anim.apply_to(&base).is_err());

        let invalid_dock = StageConfigPatch::from_json_str(r#"{"dock": {"width": 999.0}}"#)
            .expect("parses as patch");
        assert!(invalid_dock.apply_to(&base).is_err());
    }

    #[test]
    fn theme_preset_and_partial_overrides_merge_and_compose_accepts_hex_and_rgba() {
        let base = StageLiveConfig::default();
        let patch = StageConfigPatch::from_json_value(serde_json::json!({
            "theme_preset": "warm",
            "theme": {
                "accent": "#ff5500",
                "bar_height": 32.0
            },
            "wm": {
                "gap": 14.0,
                "pad": 10.0
            },
            "anim": {
                "pose_ease_rate": 24.0,
                "enabled": false
            },
            "compose": {
                "clear_color": "#101820",
                "floor_grid": false
            },
            "dock": {
                "side": "right",
                "width": 310.0,
                "collapsed": false,
                "minimap_visible": false
            }
        }))
        .expect("parse patch");

        let merged = patch.apply_to(&base).expect("apply patch");
        assert_eq!(merged.theme_preset.as_deref(), Some("warm"));
        assert_eq!(merged.theme.bg_bar, ThemeTokens::warm().bg_bar);
        assert_eq!(merged.theme.accent, Color::parse_hex("#ff5500").unwrap());
        assert_eq!(merged.theme.bar_height, 32.0);
        assert_eq!(merged.wm.gap, 14.0);
        assert_eq!(merged.wm.pad, 10.0);
        assert_eq!(merged.anim.pose_ease_rate, 24.0);
        assert!(!merged.anim.enabled);
        assert_eq!(
            merged.compose.clear_color,
            Color::parse_hex("#101820").unwrap().0
        );
        assert!(!merged.compose.floor_grid);
        assert_eq!(merged.dock.side, glyph_ui::DockSide::Right);
        assert_eq!(merged.dock.width, 310.0);
        assert!(!merged.dock.collapsed);
        assert!(!merged.dock.minimap_visible);

        // Subsequent partial theme patch preserves preset tokens and updates only specified key.
        let patch2 = StageConfigPatch::from_json_str(
            r#"{"theme": {"spacing": 12.0}, "compose": {"clear_color": [0.1, 0.2, 0.3, 1.0]}}"#,
        )
        .expect("parse patch2");
        let merged2 = patch2.apply_to(&merged).expect("apply patch2");
        assert_eq!(merged2.theme_preset.as_deref(), Some("warm"));
        assert_eq!(merged2.theme.accent, merged.theme.accent);
        assert_eq!(merged2.theme.spacing, 12.0);
        assert_eq!(merged2.compose.clear_color, [0.1, 0.2, 0.3, 1.0]);
    }

    #[test]
    fn save_live_config_writes_atomic_0600_roundtrips_and_rejects_symlinks() {
        let dir = ScratchDir::new("save");
        let cfg_path = dir.0.join("nested").join("stage.json");

        let patch = StageConfigPatch::from_json_str(
            r##"{"theme_preset": "high_contrast", "theme": {"accent": "#22ddff"}, "wm": {"gap": 12.0}}"##,
        )
        .expect("patch");
        let cfg = patch.apply_to(&StageLiveConfig::default()).expect("apply");

        save_live_config(&cfg_path, &cfg).expect("save_live_config");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::symlink_metadata(&cfg_path)
                .expect("stat saved config")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "saved config must have 0o600 permissions");
        }

        // No leftover temp files next to stage.json.
        let leftover_tmps: Vec<_> = fs::read_dir(cfg_path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "leftover tmp files: {leftover_tmps:?}"
        );

        let loaded = load_live_config(&cfg_path).expect("reload saved config");
        assert_eq!(loaded, cfg);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            // Symlink leaf target must be rejected without modifying the target file.
            let real_target = dir.0.join("real-target.json");
            fs::write(&real_target, "UNTOUCHED").unwrap();
            let leaf_link = dir.0.join("link-stage.json");
            std::os::unix::fs::symlink(&real_target, &leaf_link).unwrap();
            assert!(
                save_live_config(&leaf_link, &cfg).is_err(),
                "symlink leaf target must be rejected"
            );
            assert_eq!(fs::read_to_string(&real_target).unwrap(), "UNTOUCHED");

            // Symlinked immediate parent directory (user-owned) must be rejected.
            let real_dir = dir.0.join("real-dir");
            let real_nested = real_dir.join("existing-sub");
            fs::create_dir_all(&real_nested).unwrap();
            let dir_link = dir.0.join("link-dir");
            std::os::unix::fs::symlink(&real_dir, &dir_link).unwrap();
            assert!(
                save_live_config(&dir_link.join("stage.json"), &cfg).is_err(),
                "symlinked immediate parent dir must be rejected"
            );
            assert!(!real_dir.join("stage.json").exists());

            // Symlinked ancestor pointing to a group/world-writable target must be rejected.
            fs::set_permissions(&real_dir, fs::Permissions::from_mode(0o777)).unwrap();
            assert!(
                save_live_config(&dir_link.join("existing-sub").join("stage.json"), &cfg).is_err(),
                "symlinked ancestor targeting world-writable dir must be rejected"
            );
            assert!(!real_nested.join("stage.json").exists());

            // Symlinked ancestor owned by euid targeting a private 0o700 dir (e.g. dotfiles ~/.config)
            // is trusted and allowed.
            fs::set_permissions(&real_dir, fs::Permissions::from_mode(0o700)).unwrap();
            save_live_config(&dir_link.join("existing-sub").join("stage.json"), &cfg)
                .expect("private euid-owned symlinked ancestor should be allowed");
            assert!(real_nested.join("stage.json").exists());

            // Group-writable 0o770 leaf parent directory must be rejected.
            let gw_dir = dir.0.join("group-writable");
            fs::create_dir(&gw_dir).unwrap();
            fs::set_permissions(&gw_dir, fs::Permissions::from_mode(0o770)).unwrap();
            assert!(
                save_live_config(&gw_dir.join("stage.json"), &cfg).is_err(),
                "group-writable 0o770 parent dir must be rejected"
            );
            assert!(!gw_dir.join("stage.json").exists());

            // Non-blocking FIFO read guard must reject a FIFO immediately without blocking.
            let fifo = dir.0.join("block.fifo");
            let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            // SAFETY: valid nul-terminated path pointer for `mkfifo`.
            assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
            let err = read_bounded_regular_file(&fifo).expect_err("FIFO must be rejected");
            assert_eq!(err.kind(), ErrorKind::InvalidInput);
        }
    }

    #[cfg(unix)]
    #[test]
    fn shader_dir_watcher_zero_false_wakes_and_atomic_rename_delivery() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = ScratchDir::new("shader-watch");
        let shapes = dir.0.join(StageShaderKind::Shapes.file_name());
        let quad = dir.0.join(StageShaderKind::Quad.file_name());
        let sibling = dir.0.join("notes.txt");

        let shapes_v1 = "// stage_shapes v1\n";
        let shapes_v2 = "// stage_shapes v2\n";
        let quad_v1 = "// stage_quad v1\n";
        fs::write(&shapes, shapes_v1).unwrap();

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let (tx, rx) = mpsc::channel::<()>();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
            let _ = tx.send(());
        });

        let mut watcher =
            ShaderDirWatcher::start(dir.0.clone(), wake).expect("ShaderDirWatcher should start");
        assert!(!watcher.is_dirty());
        assert_eq!(
            watcher.initial_shaders(),
            vec![(StageShaderKind::Shapes, shapes_v1.to_owned())]
        );

        // 1. Sibling file churn + byte-identical atomic replace must emit 0 wakes.
        fs::write(&sibling, "unrelated notes\n").unwrap();
        fs::remove_file(&sibling).unwrap();
        let identical = dir.0.join(".stage_shapes.wgsl.same");
        fs::write(&identical, shapes_v1).unwrap();
        fs::rename(&identical, &shapes).unwrap();

        // 2. Atomic rename creating `stage_quad.wgsl` wakes immediately via OS event.
        //    Because kernel events are FIFO, receiving this single wake proves steps above emitted 0 wakes.
        let staged_quad = dir.0.join(".stage_quad.wgsl.tmp");
        fs::write(&staged_quad, quad_v1).unwrap();
        fs::rename(&staged_quad, &quad).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("atomic rename of stage_quad.wgsl must wake immediately");
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            1,
            "sibling file + identical save + 1 real edit must emit exactly 1 wake"
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(
            watcher.take_changed(),
            vec![(
                StageShaderKind::Quad,
                ShaderFileChange::Updated(quad_v1.to_owned())
            )]
        );
        assert!(watcher.take_changed().is_empty());

        // 3. Atomic rename updating `stage_shapes.wgsl` wakes immediately and delivers exact text.
        let staged_shapes = dir.0.join(".stage_shapes.wgsl.tmp");
        fs::write(&staged_shapes, shapes_v2).unwrap();
        fs::rename(&staged_shapes, &shapes).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("atomic rename of stage_shapes.wgsl must wake immediately");
        assert_eq!(
            watcher.take_changed(),
            vec![(
                StageShaderKind::Shapes,
                ShaderFileChange::Updated(shapes_v2.to_owned())
            )]
        );

        // 3b. Removing `stage_quad.wgsl` wakes immediately and reports `Removed` so host resets
        //     to the built-in shader.
        fs::remove_file(&quad).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("deleting stage_quad.wgsl must wake immediately");
        assert_eq!(
            watcher.take_changed(),
            vec![(StageShaderKind::Quad, ShaderFileChange::Removed)]
        );

        // 4. Drop joins cleanly and disconnects the wake sender.
        drop(watcher);
        while rx.try_recv().is_ok() {}
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[cfg(unix)]
    #[test]
    fn config_file_watcher_zero_false_wakes_and_handles_atomic_and_inplace_saves() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = ScratchDir::new("config-watch");
        let cfg = dir.0.join("stage.json");
        let sibling = dir.0.join("notes.txt");

        let v1 = r#"{"wm":{"gap":8.0}}"#;
        let v2 = r#"{"wm":{"gap":16.0}}"#;
        let v3 = r#"{"wm":{"gap":24.0}}"#;
        fs::write(&cfg, v1).unwrap();

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let (tx, rx) = mpsc::channel::<()>();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
            let _ = tx.send(());
        });

        let mut watcher =
            ConfigFileWatcher::start(cfg.clone(), wake).expect("ConfigFileWatcher should start");
        assert!(!watcher.is_dirty());
        assert_eq!(watcher.initial_contents().as_deref(), Some(v1));

        // 1. Sibling file churn + byte-identical atomic replace must emit 0 wakes.
        fs::write(&sibling, "ignored\n").unwrap();
        fs::remove_file(&sibling).unwrap();
        let same = dir.0.join(".stage.json.same");
        fs::write(&same, v1).unwrap();
        fs::rename(&same, &cfg).unwrap();

        // 2. Atomic rename with new JSON wakes immediately (proving step 1 emitted 0 wakes).
        let staged = dir.0.join(".stage.json.tmp");
        fs::write(&staged, v2).unwrap();
        fs::rename(&staged, &cfg).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("atomic rename of stage.json must wake immediately");
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            1,
            "sibling + identical save + 1 atomic rename must emit exactly 1 wake"
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(watcher.take_changed().as_deref(), Some(v2));
        assert_eq!(watcher.take_changed(), None);

        // 3. In-place save also wakes immediately and delivers updated contents.
        fs::write(&cfg, v3).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("in-place save of stage.json must wake immediately");
        while rx.try_recv().is_ok() {}
        assert_eq!(watcher.take_changed().as_deref(), Some(v3));

        // 4. Drop joins cleanly and disconnects the wake sender.
        drop(watcher);
        while rx.try_recv().is_ok() {}
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn keybinds_config_roundtrips_through_save_and_load_live_config() {
        use crate::keybinds::{KeyChord, KeybindAction};
        use crate::StageModKey;

        let dir = ScratchDir::new("kb-roundtrip");
        let path = dir.0.join("stage.json");
        let mut cfg = StageLiveConfig::default();
        cfg.keybinds.set_for(
            KeybindAction::ToggleSettings,
            KeyChord::parse("Ctrl+Alt+Shift+Super+S").unwrap(),
            StageModKey::Super,
        );
        cfg.keybinds
            .unbind(KeybindAction::ToggleMinimap, StageModKey::Super);
        save_live_config(&path, &cfg).expect("save config with keybinds");
        let loaded = load_live_config(&path).expect("reload config with keybinds");
        assert_eq!(loaded, cfg);
    }

    #[test]
    fn compose_camera_framing_knobs_patch_validate_and_default_for_legacy_json() {
        let base = StageLiveConfig::default();
        assert!((base.compose.perspective_yaw_deg - 16.0).abs() < 1e-4);
        assert!((base.compose.perspective_pitch_deg - (-19.5)).abs() < 1e-4);
        assert!((base.compose.perspective_rows - 3.2).abs() < 1e-4);
        assert!((base.compose.overview_zoom - 0.55).abs() < 1e-4);
        assert!((base.compose.fit_all_min_zoom - 0.18).abs() < 1e-4);

        // Older `stage.json` without the 5 new compose fields deserializes cleanly to defaults.
        let legacy: StageLiveConfig = serde_json::from_str(
            r#"{"compose":{"clear_color":[0.05,0.06,0.08,1.0],"floor_grid":true}}"#,
        )
        .expect("legacy stage.json without new compose fields must deserialize");
        assert!(legacy.validate().is_ok());
        assert_eq!(legacy.compose.perspective_yaw_deg, 16.0);
        assert_eq!(legacy.compose.perspective_pitch_deg, -19.5);
        assert_eq!(legacy.compose.perspective_rows, 3.2);
        assert_eq!(legacy.compose.overview_zoom, 0.55);
        assert_eq!(legacy.compose.fit_all_min_zoom, 0.18);

        // Valid patch updates all 5 fields cleanly (plus wm.navigation_mode).
        let patch = StageConfigPatch::from_json_value(serde_json::json!({
            "wm": {
                "navigation_mode": "row_slide"
            },
            "compose": {
                "perspective_yaw_deg": 22.0,
                "perspective_pitch_deg": -24.0,
                "perspective_rows": 3.8,
                "overview_zoom": 0.48,
                "fit_all_min_zoom": 0.14
            }
        }))
        .expect("valid compose framing patch");
        let merged = patch.apply_to(&base).expect("apply valid compose framing");
        assert_eq!(base.wm.navigation_mode, glyph_wm::NavigationMode::CameraPan);
        assert_eq!(
            legacy.wm.navigation_mode,
            glyph_wm::NavigationMode::CameraPan
        );
        assert_eq!(
            merged.wm.navigation_mode,
            glyph_wm::NavigationMode::RowSlide
        );
        assert_eq!(merged.compose.perspective_yaw_deg, 22.0);
        assert_eq!(merged.compose.perspective_pitch_deg, -24.0);
        assert_eq!(merged.compose.perspective_rows, 3.8);
        assert_eq!(merged.compose.overview_zoom, 0.48);
        assert_eq!(merged.compose.fit_all_min_zoom, 0.14);

        // Out-of-range values must fail validation.
        for bad in [
            r#"{"compose":{"perspective_yaw_deg":90.0}}"#,
            r#"{"compose":{"perspective_pitch_deg":-85.0}}"#,
            r#"{"compose":{"perspective_rows":0.5}}"#,
            r#"{"compose":{"perspective_rows":12.0}}"#,
            r#"{"compose":{"overview_zoom":0.05}}"#,
            r#"{"compose":{"overview_zoom":1.5}}"#,
            r#"{"compose":{"fit_all_min_zoom":0.02}}"#,
            r#"{"compose":{"fit_all_min_zoom":0.95}}"#,
        ] {
            let p = StageConfigPatch::from_json_str(bad).expect("parse bad patch");
            assert!(
                p.apply_to(&base).is_err(),
                "expected validation failure for {bad}"
            );
        }
    }
}
