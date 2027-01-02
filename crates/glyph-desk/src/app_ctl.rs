//! Zero-idle remote single-app control protocol (`stage.app.ctl/v1`) and client CLI (`g3d-desk app`).
//!
//! Wire format over `<bus_dir>/data.sock` (`reliable_stream`, `paired_control = false`):
//! - One `\n`-delimited JSON [`AppCtlRequest`] (`<= 64 KiB`) from client -> host `g3d-desk serve`.
//! - One `\n`-delimited JSON [`AppCtlReply`] (`<= 64 KiB`) from host -> client, then stream closes.
//!
//! The host supervisor keeps `0 MiB` VRAM idle and spawns one ephemeral `g3d-desk worker --mode app`
//! process per launched app; process exit reclaims 100% of NVIDIA VRAM and PipeWire null-sink state.

#[cfg(any(target_os = "linux", test))]
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
#[cfg(any(target_os = "linux", test))]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(any(target_os = "linux", test))]
use std::sync::Mutex;
use std::time::Duration;

use glyph_media::CAP_APP_CTL;
#[cfg(any(target_os = "linux", test))]
use glyph_media::CAP_APP_PREFIX;
use serde::{Deserialize, Serialize};

use crate::data_sock::open_reliable_stream;

/// Hard cap on one control request or reply JSON line (`64 KiB`).
pub const MAX_APP_CTL_LINE_BYTES: usize = 64 * 1024;
/// Bounded read/write timeout for client control RPC handshakes.
pub const APP_CTL_IO_TIMEOUT: Duration = Duration::from_secs(15);
/// Shorter supervisor-to-worker readiness timeout (`< APP_CTL_IO_TIMEOUT`) so a slow worker fails
/// server-side before the client gives up.
#[cfg(target_os = "linux")]
pub const APP_WORKER_READY_TIMEOUT: Duration = Duration::from_secs(10);
/// Hard cap on simultaneous remote GPU app workers per `g3d-desk serve` instance (guards NVENC
/// sessions and VRAM).
#[cfg(any(target_os = "linux", test))]
pub const MAX_CONCURRENT_APP_SESSIONS: usize = 8;

const fn default_app_width() -> u16 {
    1280
}
const fn default_app_height() -> u16 {
    720
}
const fn default_app_fps() -> u16 {
    60
}
const fn default_app_bitrate_kbps() -> u32 {
    20_000
}
const fn default_true() -> bool {
    true
}

/// Launch specification for one remote GPU-accelerated single-app session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppLaunchSpec {
    /// Command and arguments to run inside the private Wayland compositor.
    pub argv: Vec<String>,
    /// Wrap the command in `gamescope --backend wayland` (for X11/Steam/LWJGL/Proton games).
    #[serde(default)]
    pub gamescope: bool,
    /// Initial window/canvas width in pixels (even-aligned, clamped to `320..=7680`).
    #[serde(default = "default_app_width")]
    pub width: u16,
    /// Initial window/canvas height in pixels (even-aligned, clamped to `240..=4320`).
    #[serde(default = "default_app_height")]
    pub height: u16,
    /// Target frame rate in Hz (`1..=240`).
    #[serde(default = "default_app_fps")]
    pub fps: u16,
    /// Initial target video bitrate in kbps (`500..=100_000`).
    #[serde(default = "default_app_bitrate_kbps")]
    pub bitrate_kbps: u32,
    /// Isolate the app's audio into a client-scoped PipeWire null sink streamed over
    /// `stage.app.<id>.rt/v1` (host physical speakers stay silent).
    #[serde(default = "default_true")]
    pub audio: bool,
    /// Optional pane title override (defaults to the executable basename).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Optional working directory on the remote host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Additional environment variables (`KEY=VALUE`) for the launched app.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<(String, String)>,
    /// Remap macOS Command (`MetaLeft`/`MetaRight`) to Linux Control (`KEY_LEFTCTRL`/`KEY_RIGHTCTRL`).
    #[serde(default)]
    pub remap_super_to_ctrl: bool,
}

impl AppLaunchSpec {
    /// Validate and normalize bounds before launching a worker.
    ///
    /// # Errors
    /// Returns an error if `argv` is empty or any string contains NUL bytes.
    pub fn validate_and_normalize(&mut self) -> Result<(), String> {
        if self.argv.is_empty() || self.argv[0].trim().is_empty() {
            return Err("app argv must be non-empty".to_owned());
        }
        if self.argv.iter().any(|a| a.contains('\0')) {
            return Err("app argv must not contain NUL bytes".to_owned());
        }
        if let Some(ref cwd) = self.cwd {
            if cwd.contains('\0') {
                return Err("app cwd must not contain NUL bytes".to_owned());
            }
        }
        if let Some(ref title) = self.title {
            if title.contains('\0') {
                return Err("app title must not contain NUL bytes".to_owned());
            }
        }
        for (k, v) in &self.env {
            if k.is_empty() || k.contains('=') || k.contains('\0') || v.contains('\0') {
                return Err(format!("invalid environment entry {k:?}"));
            }
        }
        self.width = self.width.clamp(320, 7680) & !1;
        self.height = self.height.clamp(240, 4320) & !1;
        self.fps = self.fps.clamp(1, 240);
        self.bitrate_kbps = self.bitrate_kbps.clamp(500, 100_000);
        Ok(())
    }

    /// Display title for the pane (`self.title` or the basename of `argv[0]`).
    #[cfg(any(target_os = "linux", test))]
    #[must_use]
    pub fn display_title(&self) -> String {
        if let Some(ref t) = self.title {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        self.argv
            .first()
            .and_then(|p| Path::new(p).file_name())
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("remote-app")
            .to_owned()
    }
}

/// Metadata describing one active remote single-app session on a host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSessionInfo {
    pub id: String,
    pub video_cap: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_cap: Option<String>,
    pub title: String,
    pub argv: Vec<String>,
    pub pid: u32,
}

/// Private initialization envelope sent from `g3d-desk serve` to `g3d-desk worker --mode app`
/// over an anonymous kernel `UnixStream::pair()` (keeps env/argv out of `/proc/pid/cmdline`).
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppWorkerInit {
    pub id: String,
    pub video_cap: String,
    pub audio_cap: Option<String>,
    pub spec: AppLaunchSpec,
}

/// One-line readiness handshake written by the app worker back to `g3d-desk serve` once its
/// `data.sock` listener(s) and isolated PipeWire sink are bound.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AppWorkerReady {
    Ready,
    Error { message: String },
}

/// Client -> host request on `stage.app.ctl/v1`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AppCtlRequest {
    Launch(AppLaunchSpec),
    List,
    Stop { id: String },
}

/// Host -> client reply on `stage.app.ctl/v1`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AppCtlReply {
    Launched(AppSessionInfo),
    Sessions { sessions: Vec<AppSessionInfo> },
    Stopped { id: String },
    Error { message: String },
}

#[cfg(any(target_os = "linux", test))]
struct TrackedAppSession {
    caller: String,
    info: AppSessionInfo,
}

/// Thread-safe registry of live remote app workers owned by `g3d-desk serve`, strictly scoped by
/// authenticated fleet caller so one peer cannot list or stop another peer's sessions.
#[cfg(any(target_os = "linux", test))]
#[derive(Default)]
pub struct AppRegistry {
    next_seq: AtomicU64,
    sessions: Mutex<HashMap<String, TrackedAppSession>>,
}

#[cfg(any(target_os = "linux", test))]
impl AppRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Check whether a new remote app worker can be admitted under [`MAX_CONCURRENT_APP_SESSIONS`].
    ///
    /// # Errors
    /// Returns an error if the session cap has been reached.
    pub fn check_capacity(&self) -> Result<(), String> {
        let len = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        if len >= MAX_CONCURRENT_APP_SESSIONS {
            return Err(format!(
                "remote app session limit ({MAX_CONCURRENT_APP_SESSIONS}) reached"
            ));
        }
        Ok(())
    }

    /// Allocate a short, collision-free ASCII session ID and matching `stage.app.*` capabilities.
    #[must_use]
    pub fn allocate_caps(&self, with_audio: bool) -> (String, String, Option<String>) {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let id = format!("p{}-{seq}", std::process::id());
        let video_cap = format!("{CAP_APP_PREFIX}{id}/v1");
        let audio_cap = with_audio.then(|| format!("{CAP_APP_PREFIX}{id}.rt/v1"));
        (id, video_cap, audio_cap)
    }

    pub fn insert(&self, caller: String, info: AppSessionInfo) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(info.id.clone(), TrackedAppSession { caller, info });
    }

    pub fn remove(&self, id: &str) -> Option<AppSessionInfo> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
            .map(|t| t.info)
    }

    /// Send `SIGTERM` to `id` ONLY if owned by `caller`, holding the registry lock across
    /// `kill(2)` so the reaper (which removes `id` under the same lock before reaping the zombie)
    /// can never expose a stale/recycled PID.
    ///
    /// # Errors
    /// Returns an error if `id` does not exist for `caller` or signaling fails.
    pub fn stop_for_caller(&self, id: &str, caller: &str) -> Result<(), String> {
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.get(id) else {
            return Err(format!("unknown remote app session {id:?}"));
        };
        if entry.caller != caller {
            return Err(format!(
                "remote app session {id:?} is owned by another peer"
            ));
        }
        let pid = entry.info.pid;
        let raw = libc::pid_t::try_from(pid)
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| format!("invalid tracked pid {pid} for app worker {id}"))?;
        // SAFETY: `pid` is our own tracked child worker, still unreaped because the reaper removes
        // `id` under this same mutex BEFORE calling `wait()` to reap the zombie.
        if unsafe { libc::kill(raw, libc::SIGTERM) } == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        Err(format!(
            "failed to signal app worker {id} (pid {pid}): {err}"
        ))
    }

    /// List only sessions owned by `caller`.
    #[must_use]
    pub fn list_for_caller(&self, caller: &str) -> Vec<AppSessionInfo> {
        let mut out: Vec<AppSessionInfo> = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|t| t.caller == caller)
            .map(|t| t.info.clone())
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }
}

/// Write one `\n`-delimited JSON line bounded by [`MAX_APP_CTL_LINE_BYTES`].
///
/// # Errors
/// Returns an error if serialization fails, the payload exceeds the cap, or I/O fails.
pub fn write_json_line<T: Serialize, W: Write>(w: &mut W, value: &T) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(value).map_err(|e| format!("encode json line: {e}"))?;
    if bytes.len() >= MAX_APP_CTL_LINE_BYTES {
        return Err(format!(
            "json line {} bytes exceeds cap {MAX_APP_CTL_LINE_BYTES}",
            bytes.len()
        ));
    }
    bytes.push(b'\n');
    w.write_all(&bytes)
        .and_then(|()| w.flush())
        .map_err(|e| format!("write json line: {e}"))
}

/// Read one `\n`-delimited JSON line capped strictly at [`MAX_APP_CTL_LINE_BYTES`].
///
/// # Errors
/// Returns an error on EOF, oversized line, I/O error, or malformed JSON.
pub fn read_json_line<T: for<'de> Deserialize<'de>, R: Read>(r: R) -> Result<T, String> {
    let mut reader = BufReader::new(r.take((MAX_APP_CTL_LINE_BYTES + 1) as u64));
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| format!("read json line: {e}"))?;
    if n == 0 {
        return Err("unexpected EOF reading json line".to_owned());
    }
    if line.len() > MAX_APP_CTL_LINE_BYTES || !line.ends_with('\n') {
        return Err(format!(
            "json line exceeded cap of {MAX_APP_CTL_LINE_BYTES} bytes or lacked newline"
        ));
    }
    serde_json::from_str(line.trim_end()).map_err(|e| format!("decode json line: {e}"))
}

/// Send one [`AppCtlRequest`] to `host` over `<bus_dir>/data.sock` (`stage.app.ctl/v1`).
///
/// # Errors
/// Returns an error if `data.sock` is unreachable, times out, or the remote host returns an error.
pub fn send_app_ctl_request(
    data_sock: &Path,
    host: &str,
    req: &AppCtlRequest,
) -> Result<AppCtlReply, String> {
    let mut stream: UnixStream = open_reliable_stream(data_sock, host, CAP_APP_CTL)?;
    let _ = stream.set_read_timeout(Some(APP_CTL_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(APP_CTL_IO_TIMEOUT));
    write_json_line(&mut stream, req)?;
    read_json_line(&mut stream)
}

/// Parse a `KEY=VALUE` environment flag into `(key, value)`.
///
/// # Errors
/// Returns an error if `raw` lacks `=` or has an empty key.
pub fn parse_env_pair(raw: &str) -> Result<(String, String), String> {
    let (k, v) = raw
        .split_once('=')
        .ok_or_else(|| format!("--env {raw:?}: expected KEY=VALUE"))?;
    if k.is_empty() || k.contains('\0') || v.contains('\0') {
        return Err(format!("--env {raw:?}: invalid KEY=VALUE"));
    }
    Ok((k.to_owned(), v.to_owned()))
}

/// Ask local Stage (`stagectl spawn stream <uri>`) to open the newly launched remote app pane.
fn open_in_local_stage(uri: &str) -> Result<(), String> {
    let try_bin = |bin: &Path| -> std::io::Result<std::process::Output> {
        Command::new(bin).args(["spawn", "stream", uri]).output()
    };

    let output = match try_bin(Path::new("stagectl")) {
        Ok(out) => out,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if let Ok(home) = std::env::var("HOME") {
                let fallback = Path::new(&home).join(".local/bin/stagectl");
                try_bin(&fallback)
                    .map_err(|e| format!("spawn {} failed: {e}", fallback.display()))?
            } else {
                return Err(format!("stagectl not found on PATH: {err}"));
            }
        }
        Err(err) => return Err(format!("spawn stagectl failed: {err}")),
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "stagectl spawn stream {uri} exited with {}: {}{}",
            output.status,
            stderr.trim(),
            if stdout.trim().is_empty() {
                String::new()
            } else {
                format!(" ({})", stdout.trim())
            }
        ));
    }
    Ok(())
}

/// CLI handler for `g3d-desk app run`.
///
/// # Errors
/// Returns an error if validation, remote RPC, or optional local Stage spawn fails.
pub fn run_app_launch_cli(
    data_sock: &Path,
    host: &str,
    mut spec: AppLaunchSpec,
    no_open: bool,
    json_out: bool,
) -> Result<(), String> {
    spec.validate_and_normalize()?;
    let reply = send_app_ctl_request(data_sock, host, &AppCtlRequest::Launch(spec))?;
    match reply {
        AppCtlReply::Launched(info) => {
            let uri = format!("media://{host}/{}", info.video_cap);
            if !no_open {
                open_in_local_stage(&uri)?;
            }
            if json_out {
                let payload = serde_json::json!({
                    "host": host,
                    "uri": uri,
                    "session": info,
                    "opened_in_stage": !no_open,
                });
                println!(
                    "{}",
                    serde_json::to_string(&payload).expect("serialize launch summary")
                );
            } else {
                let audio = info.audio_cap.as_deref().unwrap_or("disabled");
                println!(
                    "launched {} ({}) on {host}\n  uri:   {uri}\n  audio: {audio}\n  pid:   {}",
                    info.id, info.title, info.pid
                );
            }
            Ok(())
        }
        AppCtlReply::Error { message } => Err(format!("{host}: {message}")),
        other => Err(format!("{host}: unexpected reply {other:?}")),
    }
}

/// CLI handler for `g3d-desk app list`.
///
/// # Errors
/// Returns an error if the remote RPC fails.
pub fn run_app_list_cli(data_sock: &Path, host: &str, json_out: bool) -> Result<(), String> {
    let reply = send_app_ctl_request(data_sock, host, &AppCtlRequest::List)?;
    match reply {
        AppCtlReply::Sessions { sessions } => {
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string(&sessions).expect("serialize sessions")
                );
            } else if sessions.is_empty() {
                println!("{host}: no active remote app sessions");
            } else {
                for s in sessions {
                    let audio = s.audio_cap.as_deref().unwrap_or("-");
                    println!(
                        "{}  pid={}  title={:?}  uri=media://{host}/{}  audio={audio}",
                        s.id, s.pid, s.title, s.video_cap
                    );
                }
            }
            Ok(())
        }
        AppCtlReply::Error { message } => Err(format!("{host}: {message}")),
        other => Err(format!("{host}: unexpected reply {other:?}")),
    }
}

/// CLI handler for `g3d-desk app stop`.
///
/// # Errors
/// Returns an error if the remote RPC fails.
pub fn run_app_stop_cli(
    data_sock: &Path,
    host: &str,
    id: &str,
    json_out: bool,
) -> Result<(), String> {
    let reply = send_app_ctl_request(data_sock, host, &AppCtlRequest::Stop { id: id.to_owned() })?;
    match reply {
        AppCtlReply::Stopped { id } => {
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string(&serde_json::json!({ "host": host, "stopped": id }))
                        .expect("serialize stop reply")
                );
            } else {
                println!("{host}: stopped {id}");
            }
            Ok(())
        }
        AppCtlReply::Error { message } => Err(format!("{host}: {message}")),
        other => Err(format!("{host}: unexpected reply {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_spec_validates_and_normalizes_even_dimensions() {
        let mut spec = AppLaunchSpec {
            argv: vec!["/usr/bin/vkcube".to_owned()],
            gamescope: false,
            width: 1919,
            height: 1079,
            fps: 500,
            bitrate_kbps: 200,
            audio: true,
            title: None,
            cwd: None,
            env: vec![],
            remap_super_to_ctrl: false,
        };
        spec.validate_and_normalize().expect("valid");
        assert_eq!((spec.width, spec.height), (1918, 1078));
        assert_eq!(spec.fps, 240);
        assert_eq!(spec.bitrate_kbps, 500);
        assert_eq!(spec.display_title(), "vkcube");
    }

    #[test]
    fn launch_spec_rejects_empty_argv_and_nul_bytes() {
        let mut empty = AppLaunchSpec {
            argv: vec![],
            gamescope: false,
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 20_000,
            audio: true,
            title: None,
            cwd: None,
            env: vec![],
            remap_super_to_ctrl: false,
        };
        assert!(empty.validate_and_normalize().is_err());

        empty.argv = vec!["bad\0arg".to_owned()];
        assert!(empty.validate_and_normalize().is_err());
    }

    #[test]
    fn json_line_roundtrips_and_enforces_size_cap() {
        let req = AppCtlRequest::Launch(AppLaunchSpec {
            argv: vec!["glxgears".to_owned()],
            gamescope: true,
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 20_000,
            audio: true,
            title: Some("Gears".to_owned()),
            cwd: None,
            env: vec![("FOO".to_owned(), "bar".to_owned())],
            remap_super_to_ctrl: false,
        });
        let mut buf = Vec::new();
        write_json_line(&mut buf, &req).expect("write");
        let parsed: AppCtlRequest = read_json_line(buf.as_slice()).expect("read");
        assert_eq!(parsed, req);

        let oversized = vec![b'a'; MAX_APP_CTL_LINE_BYTES + 16];
        assert!(read_json_line::<AppCtlRequest, _>(oversized.as_slice()).is_err());
    }

    #[test]
    fn app_registry_allocates_unique_stage_app_caps() {
        let reg = AppRegistry::new();
        let (id1, v1, a1) = reg.allocate_caps(true);
        let (id2, v2, a2) = reg.allocate_caps(false);
        assert_ne!(id1, id2);
        assert!(v1.starts_with(CAP_APP_PREFIX) && v1.ends_with("/v1"));
        assert_eq!(
            a1.as_deref(),
            Some(format!("{CAP_APP_PREFIX}{id1}.rt/v1").as_str())
        );
        assert!(v2.starts_with(CAP_APP_PREFIX));
        assert!(a2.is_none());

        let info = AppSessionInfo {
            id: id1.clone(),
            video_cap: v1,
            audio_cap: a1,
            title: "Spire".to_owned(),
            argv: vec!["SlayTheSpire".to_owned()],
            pid: 4242,
        };
        reg.insert("peer-a".to_owned(), info.clone());
        assert_eq!(reg.list_for_caller("peer-a"), vec![info.clone()]);
        assert!(reg.list_for_caller("peer-b").is_empty());
        assert!(reg
            .stop_for_caller(&id1, "peer-b")
            .unwrap_err()
            .contains("another peer"));
        assert_eq!(reg.remove(&id1), Some(info));
        assert!(reg.list_for_caller("peer-a").is_empty());

        for i in 0..MAX_CONCURRENT_APP_SESSIONS {
            let (id, v, a) = reg.allocate_caps(false);
            reg.insert(
                "peer-a".to_owned(),
                AppSessionInfo {
                    id,
                    video_cap: v,
                    audio_cap: a,
                    title: format!("app-{i}"),
                    argv: vec!["true".to_owned()],
                    pid: 1000 + i as u32,
                },
            );
        }
        assert!(reg.check_capacity().is_err());
    }
}
