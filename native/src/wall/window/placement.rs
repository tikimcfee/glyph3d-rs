//! Where the window opens: the saved `window-<ns>.json` (size, position, monitor,
//! maximised), written atomically and privately, and the placement resolved
//! against the monitors present now (clamped, centred, or the defaults).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use winit::monitor::MonitorHandle;

use super::sanitize_scale_factor;

/// Default window inner width in logical points on first open.
pub const DEFAULT_LOGICAL_WIDTH: f64 = 1600.0;

/// Default window inner height in logical points on first open.
pub const DEFAULT_LOGICAL_HEIGHT: f64 = 1000.0;

/// Minimum restored logical width so a corrupt or tiny save never opens unusable.
pub const MIN_LOGICAL_WIDTH: f64 = 400.0;

/// Minimum restored logical height.
pub const MIN_LOGICAL_HEIGHT: f64 = 300.0;

/// Fallback upper bound when the display server reports no monitor list (e.g. early Wayland).
const MAX_FALLBACK_LOGICAL_DIM: f64 = 8192.0;

/// Minimum horizontal strip of the window (physical px) kept inside the target monitor.
const MIN_VISIBLE_X_PX: i32 = 120;

/// Minimum vertical room from the monitor's bottom edge (physical px) so the title bar stays grab-able.
const MIN_VISIBLE_TOP_PX: i32 = 80;

/// Plain-data snapshot of a display monitor (`winit::monitor::MonitorHandle`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub name: Option<String>,
    /// Monitor top-left in desktop physical pixels.
    pub position: [i32; 2],
    /// Monitor dimensions in physical pixels.
    pub size: [u32; 2],
    pub scale_factor: f64,
}

impl MonitorInfo {
    /// Convert a live winit [`MonitorHandle`] into plain serializable data.
    pub fn from_handle(m: &MonitorHandle) -> Self {
        let pos = m.position();
        let size = m.size();
        Self {
            name: m.name(),
            position: [pos.x, pos.y],
            size: [size.width, size.height],
            scale_factor: sanitize_scale_factor(m.scale_factor()),
        }
    }

    /// Monitor width and height in logical points.
    pub fn logical_size(&self) -> (f64, f64) {
        let sf = sanitize_scale_factor(self.scale_factor);
        (f64::from(self.size[0]) / sf, f64::from(self.size[1]) / sf)
    }

    /// True if physical desktop point `(x, y)` lies inside this monitor's bounds.
    pub fn contains_physical(&self, x: i32, y: i32) -> bool {
        let max_x = self.position[0].saturating_add(self.size[0].min(i32::MAX as u32) as i32);
        let max_y = self.position[1].saturating_add(self.size[1].min(i32::MAX as u32) as i32);
        x >= self.position[0] && x < max_x && y >= self.position[1] && y < max_y
    }
}

/// Persisted window geometry (`window-<ns>.json` beside `wall-<ns>.json`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedWindow {
    /// Normal (non-fullscreen, non-maximized) inner width in logical points.
    pub width: f64,
    /// Normal (non-fullscreen, non-maximized) inner height in logical points.
    pub height: f64,
    /// Normal outer top-left position in desktop physical pixels (`None` on Wayland).
    pub position: Option<[i32; 2]>,
    /// Whether native OS window fullscreen (`Fullscreen::Borderless`) was active.
    pub fullscreen: bool,
    /// Whether OS window zoom / maximize was active.
    #[serde(default)]
    pub maximized: bool,
    /// Monitor the window occupied when last recorded.
    pub monitor: Option<MonitorInfo>,
}

impl Default for SavedWindow {
    fn default() -> Self {
        Self {
            width: DEFAULT_LOGICAL_WIDTH,
            height: DEFAULT_LOGICAL_HEIGHT,
            position: None,
            fullscreen: false,
            maximized: false,
            monitor: None,
        }
    }
}

/// Resolved startup geometry after matching [`SavedWindow`] against connected monitors.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowPlacement {
    pub width: f64,
    pub height: f64,
    pub position: Option<[i32; 2]>,
    pub fullscreen: bool,
    pub maximized: bool,
    /// True when the saved monitor was found among currently connected monitors.
    pub matched_saved_monitor: bool,
}

/// Path to `window-<ns>.json` inside `store_dir`, or `None` when the wall runs
/// without a namespace (`--wall-pattern`) or with an invalid path-traversal name.
pub fn window_store_path(store_dir: &Path, namespace: Option<&str>) -> Option<PathBuf> {
    let ns = namespace?.trim();
    if ns.is_empty()
        || ns == "."
        || ns == ".."
        || ns.contains('/')
        || ns.contains('\\')
        || ns.contains('\0')
    {
        return None;
    }
    Some(store_dir.join(format!("window-{ns}.json")))
}

/// Read `SavedWindow` from `path`, returning `None` if absent or unreadable.
pub fn load_saved_window(path: &Path) -> Option<SavedWindow> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            log::warn!("could not read saved window state {}: {e}", path.display());
            return None;
        }
    };
    match serde_json::from_str::<SavedWindow>(&raw) {
        Ok(saved) if saved.width.is_finite() && saved.height.is_finite() => Some(saved),
        Ok(_) => {
            log::warn!("ignoring non-finite dimensions in {}", path.display());
            None
        }
        Err(e) => {
            log::warn!(
                "ignoring malformed saved window state {}: {e}",
                path.display()
            );
            None
        }
    }
}

/// Atomically write `SavedWindow` to `path` (`0700` parent directory and `0600`
/// file permissions on Unix, matching `WallStore`).
pub fn save_window_atomic(path: &Path, saved: &SavedWindow) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(saved).map_err(std::io::Error::other)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_private_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("window.json");
    let tmp = path.with_file_name(format!(".{file_name}.tmp-{}", std::process::id()));
    write_private_file(&tmp, json.as_bytes())?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn create_private_dir_all(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    file.flush()
}

fn clamp_size_to_monitor(width: f64, height: f64, monitor: Option<&MonitorInfo>) -> (f64, f64) {
    let (max_w, max_h) = monitor
        .map(MonitorInfo::logical_size)
        .filter(|(w, h)| *w > 0.0 && *h > 0.0)
        .unwrap_or((MAX_FALLBACK_LOGICAL_DIM, MAX_FALLBACK_LOGICAL_DIM));
    let min_w = MIN_LOGICAL_WIDTH.min(max_w);
    let min_h = MIN_LOGICAL_HEIGHT.min(max_h);
    (width.clamp(min_w, max_w), height.clamp(min_h, max_h))
}

fn clamp_position_in_monitor(
    pos: [i32; 2],
    logical_w: f64,
    logical_h: f64,
    monitor: &MonitorInfo,
) -> [i32; 2] {
    let sf = sanitize_scale_factor(monitor.scale_factor);
    let win_w = (logical_w * sf).round().max(1.0) as i32;
    let _win_h = (logical_h * sf).round().max(1.0) as i32;
    let mon_x = monitor.position[0];
    let mon_y = monitor.position[1];
    let mon_w = monitor.size[0].min(i32::MAX as u32) as i32;
    let mon_h = monitor.size[1].min(i32::MAX as u32) as i32;

    let visible_x = MIN_VISIBLE_X_PX.min(win_w).min(mon_w);
    let min_x = mon_x.saturating_sub(win_w.saturating_sub(visible_x));
    let max_x = mon_x.saturating_add(mon_w.saturating_sub(visible_x));
    let min_y = mon_y;
    let max_y = mon_y.saturating_add((mon_h - MIN_VISIBLE_TOP_PX).max(0));

    [
        pos[0].clamp(min_x.min(max_x), min_x.max(max_x)),
        pos[1].clamp(min_y.min(max_y), min_y.max(max_y)),
    ]
}

fn center_on_monitor(logical_w: f64, logical_h: f64, monitor: &MonitorInfo) -> [i32; 2] {
    let sf = sanitize_scale_factor(monitor.scale_factor);
    let win_w = (logical_w * sf).round().max(1.0) as i32;
    let win_h = (logical_h * sf).round().max(1.0) as i32;
    let mon_w = monitor.size[0].min(i32::MAX as u32) as i32;
    let mon_h = monitor.size[1].min(i32::MAX as u32) as i32;
    let x = monitor.position[0].saturating_add((mon_w - win_w) / 2);
    let y = monitor.position[1].saturating_add((mon_h - win_h).max(0) / 2);
    clamp_position_in_monitor([x, y], logical_w, logical_h, monitor)
}

/// Resolve startup window placement from optional saved state and connected
/// monitors. Falls back cleanly to `primary` (or the first available monitor)
/// when the saved monitor was unplugged or the saved position is off-screen.
pub fn resolve_window_placement(
    saved: Option<&SavedWindow>,
    monitors: &[MonitorInfo],
    primary: Option<&MonitorInfo>,
) -> WindowPlacement {
    let fallback_monitor = primary.or_else(|| monitors.first());
    let Some(saved) = saved else {
        let (width, height) = clamp_size_to_monitor(
            DEFAULT_LOGICAL_WIDTH,
            DEFAULT_LOGICAL_HEIGHT,
            fallback_monitor,
        );
        return WindowPlacement {
            width,
            height,
            position: None,
            fullscreen: false,
            maximized: false,
            matched_saved_monitor: false,
        };
    };

    // 1. Exact monitor match (same name + desktop origin, or same origin + size when unnamed).
    let exact = saved.monitor.as_ref().and_then(|sm| {
        monitors.iter().find(|m| match (&sm.name, &m.name) {
            (Some(a), Some(b)) => a == b && m.position == sm.position,
            (None, None) => m.position == sm.position && m.size == sm.size,
            _ => false,
        })
    });

    // 2. Same monitor by name, rearranged or switched resolution/DPI in display settings.
    let by_name = exact.or_else(|| {
        let target_name = saved.monitor.as_ref()?.name.as_ref()?;
        monitors
            .iter()
            .find(|m| m.name.as_ref() == Some(target_name))
    });

    // 3. Any connected monitor containing the saved window's title-bar grab region.
    let by_pos = by_name.or_else(|| {
        let [px, py] = saved.position?;
        monitors
            .iter()
            .find(|m| m.contains_physical(px.saturating_add(60), py.saturating_add(20)))
    });

    if let Some(mon) = by_pos {
        let (width, height) = clamp_size_to_monitor(saved.width, saved.height, Some(mon));
        let position = match (saved.position, saved.monitor.as_ref()) {
            (Some(pos), Some(old_mon))
                if old_mon.position != mon.position
                    || (old_mon.scale_factor - mon.scale_factor).abs() > 1e-4 =>
            {
                let old_sf = sanitize_scale_factor(old_mon.scale_factor);
                let new_sf = sanitize_scale_factor(mon.scale_factor);
                let rel_logical_x = f64::from(pos[0] - old_mon.position[0]) / old_sf;
                let rel_logical_y = f64::from(pos[1] - old_mon.position[1]) / old_sf;
                let translated = [
                    mon.position[0] + (rel_logical_x * new_sf).round() as i32,
                    mon.position[1] + (rel_logical_y * new_sf).round() as i32,
                ];
                Some(clamp_position_in_monitor(translated, width, height, mon))
            }
            (Some(pos), _) => Some(clamp_position_in_monitor(pos, width, height, mon)),
            (None, _) => Some(center_on_monitor(width, height, mon)),
        };
        return WindowPlacement {
            width,
            height,
            position,
            fullscreen: saved.fullscreen,
            maximized: saved.maximized,
            matched_saved_monitor: true,
        };
    }

    // 4. Saved monitor is gone (or Wayland gave no monitor list): fall back cleanly.
    let (width, height) = clamp_size_to_monitor(saved.width, saved.height, fallback_monitor);
    let position = fallback_monitor.map(|mon| center_on_monitor(width, height, mon));
    WindowPlacement {
        width,
        height,
        position,
        fullscreen: saved.fullscreen,
        maximized: saved.maximized,
        matched_saved_monitor: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_window_round_trips_and_falls_back_when_monitor_is_unplugged() {
        let tmp = std::env::temp_dir().join(format!("glyph-win-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);

        assert!(window_store_path(&tmp, None).is_none());
        assert!(window_store_path(&tmp, Some("../escape")).is_none());
        let path = window_store_path(&tmp, Some("probe")).expect("valid namespace path");
        assert_eq!(path, tmp.join("window-probe.json"));

        let retina = MonitorInfo {
            name: Some("Built-in Retina Display".to_string()),
            position: [0, 0],
            size: [2880, 1800],
            scale_factor: 2.0,
        };
        let external = MonitorInfo {
            name: Some("DELL U2723QE".to_string()),
            position: [2880, 0],
            size: [3840, 2160],
            scale_factor: 2.0,
        };

        let saved = SavedWindow {
            width: 1700.0,
            height: 1020.0,
            position: Some([3100, 120]),
            fullscreen: true,
            maximized: false,
            monitor: Some(external.clone()),
        };
        save_window_atomic(&path, &saved).expect("atomic save");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let loaded = load_saved_window(&path).expect("round-tripped saved window");
        assert_eq!(loaded, saved);

        // Both monitors present: restores onto external monitor with pre-fullscreen size + fullscreen flag.
        let both = [retina.clone(), external.clone()];
        let placed_both = resolve_window_placement(Some(&loaded), &both, Some(&retina));
        assert!(placed_both.matched_saved_monitor);
        assert_eq!((placed_both.width, placed_both.height), (1700.0, 1020.0));
        assert_eq!(placed_both.position, Some([3100, 120]));
        assert!(placed_both.fullscreen);

        // External monitor unplugged: clamps 1700×1020 -> 1440×900 (Retina logical bounds)
        // and centers on [0, 0] instead of opening off-screen at x=3100.
        let single = [retina.clone()];
        let placed_fallback = resolve_window_placement(Some(&loaded), &single, Some(&retina));
        assert!(!placed_fallback.matched_saved_monitor);
        assert_eq!(
            (placed_fallback.width, placed_fallback.height),
            (1440.0, 900.0)
        );
        assert_eq!(placed_fallback.position, Some([0, 0]));
        assert!(placed_fallback.fullscreen);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
