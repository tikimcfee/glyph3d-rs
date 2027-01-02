//! Minimal-diff KDE Plasma (`kscreen-doctor`) implementation of [`DisplayBackend`].
//!
//! Replaces the old per-worker `KscreenVirtualGuard` with a stateless, minimal-diff backend owned
//! exclusively by the supervisor's [`crate::display::DisplayController`]:
//! - `snapshot()` parses `kscreen-doctor -j` including KScreen connector `type` (`0` + `Virtual-*`
//!   -> [`OutputKind::Virtual`]; non-zero connector type -> [`OutputKind::Physical`]) and derives
//!   `can_disable` from KWin's rule that the sole remaining enabled physical output cannot be
//!   disabled.
//! - `apply()` emits ONLY `output.<name>.*` arguments for changed fields, and skips spawning
//!   `kscreen-doctor` completely when the rendered argument list is empty.

use std::io::Read as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde::Deserialize;

pub use crate::display::is_virtual_output_name;
use crate::display::{CompositorOutput, DisplayBackend, OutputKind, OutputPatch};

const KSCREEN_CMD_TIMEOUT: Duration = Duration::from_secs(5);

/// Format a percentage scale (`100` = `"1"`, `150` = `"1.5"`, `200` = `"2"`) for `kscreen-doctor`.
#[must_use]
pub fn format_scale_arg(scale_pct: u16) -> String {
    let clamped = scale_pct.clamp(100, 300);
    if clamped.is_multiple_of(100) {
        format!("{}", clamped / 100)
    } else if clamped.is_multiple_of(10) {
        format!("{}.{}", clamped / 100, (clamped % 100) / 10)
    } else {
        format!("{}.{:02}", clamped / 100, clamped % 100)
    }
}

/// Classify a KScreen output from its `KScreen::Output::Type` integer and connector name.
///
/// KScreen assigns `type == 0` (`Unknown`) to portal virtual outputs (`Virtual-*`), and non-zero
/// connector types (`1..=14`, e.g. `HDMI = 6`, `DisplayPort = 14`) to physical connectors.
#[must_use]
pub fn classify_output_kind(kscreen_type: u32, name: &str) -> OutputKind {
    if kscreen_type == 0 && is_virtual_output_name(name) {
        OutputKind::Virtual
    } else {
        OutputKind::Physical
    }
}

/// Render minimal-diff [`OutputPatch`]es into `kscreen-doctor` CLI arguments.
///
/// Only emits arguments for `Some(...)` fields; an empty slice or empty patches yield an empty
/// `Vec` so callers can skip spawning `kscreen-doctor` altogether.
#[must_use]
pub fn render_kscreen_args(patches: &[OutputPatch]) -> Vec<String> {
    let mut args = Vec::new();
    for patch in patches {
        if let Some(enable) = patch.enable {
            if enable {
                args.push(format!("output.{}.enable", patch.name));
            } else {
                args.push(format!("output.{}.disable", patch.name));
            }
        }
        if let Some((x, y)) = patch.pos {
            args.push(format!("output.{}.position.{x},{y}", patch.name));
        }
        if let Some(scale_pct) = patch.scale_pct {
            let scale_str = format_scale_arg(scale_pct);
            args.push(format!("output.{}.scale.{scale_str}", patch.name));
        }
    }
    args
}

#[derive(Deserialize)]
struct RawKscreenDoc {
    outputs: Vec<RawKscreenOutput>,
}

#[derive(Deserialize)]
struct RawKscreenOutput {
    name: String,
    #[serde(default)]
    connected: bool,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    pos: RawPos,
    #[serde(default)]
    size: RawSize,
    #[serde(default = "default_scale")]
    scale: f64,
    #[serde(rename = "type", default)]
    output_type: u32,
}

#[derive(Default, Deserialize)]
struct RawPos {
    x: i32,
    y: i32,
}

#[derive(Default, Deserialize)]
struct RawSize {
    width: u32,
    height: u32,
}

const fn default_scale() -> f64 {
    1.0
}

fn scale_f64_to_pct(scale: f64) -> u16 {
    if scale.is_finite() && scale >= 0.25 {
        (scale * 100.0).round().clamp(25.0, f64::from(u16::MAX)) as u16
    } else {
        100
    }
}

/// Parse `kscreen-doctor -j` JSON output into platform-neutral [`CompositorOutput`] records.
///
/// # Errors
/// Returns an error if the JSON payload is malformed.
pub fn parse_kscreen_json(raw: &[u8]) -> Result<Vec<CompositorOutput>, String> {
    let doc: RawKscreenDoc =
        serde_json::from_slice(raw).map_err(|e| format!("parse kscreen-doctor -j: {e}"))?;

    let mut outputs: Vec<CompositorOutput> = doc
        .outputs
        .into_iter()
        .map(|o| {
            let kind = classify_output_kind(o.output_type, &o.name);
            CompositorOutput {
                name: o.name,
                kind,
                connected: o.connected,
                enabled: o.enabled,
                pos: (o.pos.x, o.pos.y),
                physical_size: (o.size.width, o.size.height),
                scale_pct: scale_f64_to_pct(o.scale),
                can_disable: true,
            }
        })
        .collect();

    let enabled_physical_count = outputs
        .iter()
        .filter(|o| o.kind == OutputKind::Physical && o.connected && o.enabled)
        .count();

    for out in &mut outputs {
        let is_enabled_physical = out.kind == OutputKind::Physical && out.connected && out.enabled;
        out.can_disable = !(enabled_physical_count <= 1 && is_enabled_physical);
    }

    Ok(outputs)
}

fn executable_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if let Ok(meta) = std::fs::metadata(&candidate) {
            if meta.is_file() && (meta.permissions().mode() & 0o111) != 0 {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_explicitly_non_kde_desktop() -> bool {
    let Ok(desktop) = std::env::var("XDG_CURRENT_DESKTOP") else {
        return false;
    };
    let trimmed = desktop.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    !(lower.contains("kde") || lower.contains("plasma"))
}

fn set_nonblocking(fd: i32) {
    // SAFETY: `fd` is an open pipe descriptor owned by `ChildStdout`/`ChildStderr`.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags >= 0 {
        // SAFETY: sets `O_NONBLOCK` on the owned pipe descriptor.
        let _ = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }
}

/// Run `kscreen-doctor` with a bounded wall-clock timeout while draining stdout and stderr
/// concurrently via `poll(2)` so neither pipe can fill and deadlock the child.
fn run_kscreen_doctor_bounded(args: &[String], timeout: Duration) -> Result<Output, String> {
    let mut child = Command::new("kscreen-doctor")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn kscreen-doctor: {e}"))?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    if let Some(ref p) = stdout_pipe {
        set_nonblocking(p.as_raw_fd());
    }
    if let Some(ref p) = stderr_pipe {
        set_nonblocking(p.as_raw_fd());
    }

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut chunk = [0u8; 8192];
    let deadline = Instant::now() + timeout;

    while stdout_pipe.is_some() || stderr_pipe.is_some() {
        let now = Instant::now();
        if now >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "kscreen-doctor timed out after {} ms",
                timeout.as_millis()
            ));
        }
        let rem_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .clamp(1, i32::MAX as u128) as i32;

        let mut pfds = [
            libc::pollfd {
                fd: stdout_pipe.as_ref().map_or(-1, |p| p.as_raw_fd()),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stderr_pipe.as_ref().map_or(-1, |p| p.as_raw_fd()),
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        // SAFETY: `pfds` is a valid 2-element `pollfd` array; `-1` entries are ignored by `poll(2)`.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, rem_ms) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "poll kscreen-doctor pipes: {}",
                std::io::Error::last_os_error()
            ));
        }
        if rc == 0 {
            continue;
        }

        if pfds[0].revents != 0 {
            let mut eof = false;
            if let Some(ref mut pipe) = stdout_pipe {
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) => {
                            eof = true;
                            break;
                        }
                        Ok(n) => stdout.extend_from_slice(&chunk[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            eof = true;
                            break;
                        }
                    }
                }
            }
            if eof {
                stdout_pipe = None;
            }
        }

        if pfds[1].revents != 0 {
            let mut eof = false;
            if let Some(ref mut pipe) = stderr_pipe {
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) => {
                            eof = true;
                            break;
                        }
                        Ok(n) => stderr.extend_from_slice(&chunk[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            eof = true;
                            break;
                        }
                    }
                }
            }
            if eof {
                stderr_pipe = None;
            }
        }
    }

    let status = child
        .wait()
        .map_err(|e| format!("wait kscreen-doctor: {e}"))?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// KDE Plasma [`DisplayBackend`] backed by minimal-diff `kscreen-doctor` invocations.
pub struct KdeOutputBackend;

impl KdeOutputBackend {
    /// Construct a new zero-VRAM KDE output backend.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl DisplayBackend for KdeOutputBackend {
    fn is_available(&self) -> bool {
        let has_display =
            std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_some();
        has_display
            && !is_explicitly_non_kde_desktop()
            && executable_in_path("kscreen-doctor").is_some()
    }

    fn snapshot(&self) -> Result<Vec<CompositorOutput>, String> {
        let out = run_kscreen_doctor_bounded(&["-j".to_owned()], KSCREEN_CMD_TIMEOUT)?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(format!(
                "kscreen-doctor -j exited {}: {}",
                out.status,
                stderr.trim()
            ));
        }
        parse_kscreen_json(&out.stdout)
    }

    fn apply(&self, patches: &[OutputPatch]) -> Result<(), String> {
        let args = render_kscreen_args(patches);
        if args.is_empty() {
            return Ok(());
        }
        log::info!(
            "g3d-desk kde: applying minimal-diff layout ({})",
            args.join(" ")
        );
        let out = run_kscreen_doctor_bounded(&args, KSCREEN_CMD_TIMEOUT)?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(format!(
                "kscreen-doctor exited {}: {}",
                out.status,
                stderr.trim()
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_kscreen_json_types_fractional_scale_and_sole_physical_can_disable() {
        let json = br#"{
            "outputs": [
                {
                    "id": 1,
                    "name": "DP-5",
                    "type": 14,
                    "connected": true,
                    "enabled": true,
                    "pos": {"x": 0, "y": 0},
                    "size": {"width": 3840, "height": 2160},
                    "scale": 1.5
                },
                {
                    "id": 2,
                    "name": "HDMI-A-2",
                    "type": 6,
                    "connected": true,
                    "enabled": false,
                    "pos": {"x": -1920, "y": 0},
                    "size": {"width": 1920, "height": 1080},
                    "scale": 1
                },
                {
                    "id": 3,
                    "name": "Virtual-virtual-xdp-kde-",
                    "type": 0,
                    "connected": true,
                    "enabled": true,
                    "pos": {"x": 2560, "y": 0},
                    "size": {"width": 3808, "height": 2328},
                    "scale": 2
                }
            ]
        }"#;
        let parsed = parse_kscreen_json(json).expect("parse kscreen json");
        assert_eq!(parsed.len(), 3);

        assert_eq!(parsed[0].name, "DP-5");
        assert_eq!(parsed[0].kind, OutputKind::Physical);
        assert_eq!(parsed[0].scale_pct, 150);
        assert_eq!(parsed[0].logical_size(), (2560, 1440));
        assert!(
            !parsed[0].can_disable,
            "sole enabled physical monitor must have can_disable=false"
        );

        assert_eq!(parsed[1].name, "HDMI-A-2");
        assert_eq!(parsed[1].kind, OutputKind::Physical);
        assert!(!parsed[1].enabled);
        assert!(parsed[1].can_disable);

        assert_eq!(parsed[2].name, "Virtual-virtual-xdp-kde-");
        assert_eq!(parsed[2].kind, OutputKind::Virtual);
        assert_eq!(parsed[2].scale_pct, 200);
        assert_eq!(parsed[2].logical_size(), (1904, 1164));
        assert!(parsed[2].can_disable);

        // When TWO physical monitors are enabled, both have can_disable = true.
        let two_enabled = br#"{
            "outputs": [
                {"name": "DP-5", "type": 14, "connected": true, "enabled": true, "pos": {"x": 0, "y": 0}, "size": {"width": 1920, "height": 1080}, "scale": 1},
                {"name": "HDMI-A-2", "type": 6, "connected": true, "enabled": true, "pos": {"x": 1920, "y": 0}, "size": {"width": 1920, "height": 1080}, "scale": 1}
            ]
        }"#;
        let parsed_two = parse_kscreen_json(two_enabled).expect("parse two enabled");
        assert!(parsed_two.iter().all(|o| o.can_disable));
    }

    #[test]
    fn renders_minimal_diff_kscreen_args_only_for_some_fields() {
        let empty_patch = OutputPatch {
            name: "DP-5".to_owned(),
            enable: None,
            pos: None,
            scale_pct: None,
        };
        assert!(render_kscreen_args(&[empty_patch]).is_empty());

        let patches = vec![
            OutputPatch {
                name: "HDMI-A-2".to_owned(),
                enable: Some(false),
                pos: None,
                scale_pct: None,
            },
            OutputPatch {
                name: "Virtual-1".to_owned(),
                enable: Some(true),
                pos: Some((1920, 0)),
                scale_pct: Some(200),
            },
            OutputPatch {
                name: "Virtual-2".to_owned(),
                enable: None,
                pos: Some((3840, 0)),
                scale_pct: Some(150),
            },
        ];
        assert_eq!(
            render_kscreen_args(&patches),
            vec![
                "output.HDMI-A-2.disable",
                "output.Virtual-1.enable",
                "output.Virtual-1.position.1920,0",
                "output.Virtual-1.scale.2",
                "output.Virtual-2.position.3840,0",
                "output.Virtual-2.scale.1.5",
            ]
        );
    }

    #[test]
    fn format_scale_arg_trims_trailing_zeroes_and_clamps() {
        assert_eq!(format_scale_arg(100), "1");
        assert_eq!(format_scale_arg(150), "1.5");
        assert_eq!(format_scale_arg(125), "1.25");
        assert_eq!(format_scale_arg(200), "2");
        assert_eq!(format_scale_arg(50), "1");
        assert_eq!(format_scale_arg(400), "3");
    }
}
